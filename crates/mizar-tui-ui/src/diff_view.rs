//! 行内词级 Diff 与宽屏双栏 Diff 预览引擎。

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use similar::{ChangeTag, TextDiff};

use crate::editor::truncate_right_display;
use crate::markdown::{RenderedLine, clip_spans_to_width, wrap_styled_spans_rich};
use crate::theme::Theme;

/// 使用 `similar` 进行行内词级 Diff 渲染（隔离共同前导缩进，宽屏可切分双栏）。
pub fn render_diff_rich(diff_text: &str, max_width: usize, theme: &Theme) -> Vec<RenderedLine> {
    render_diff_preview(diff_text, max_width, theme, usize::MAX).lines
}

pub struct DiffPreview {
    pub lines: Vec<RenderedLine>,
    pub total_visual_rows: usize,
}

pub fn render_diff_preview(
    diff_text: &str,
    max_width: usize,
    theme: &Theme,
    limit: usize,
) -> DiffPreview {
    let lines: Vec<_> = diff_text
        .lines()
        .filter(|l| !l.starts_with("--- ") && !l.starts_with("+++ "))
        .collect();
    if max_width >= 96
        && lines.iter().any(|l| l.starts_with('-'))
        && lines.iter().any(|l| l.starts_with('+'))
    {
        return render_split_diff(&lines, max_width, theme, limit);
    }
    render_unified_word_diff(&lines, max_width, theme, limit)
}

fn expand_tabs(s: &str) -> String {
    s.replace('\t', "   ")
}

/// 隔离共同前导缩进后再做词级 Diff（借鉴 `pi` `renderIntraLineDiff`）。
fn intra_line_word_diff_spans(
    old_line: &str,
    new_line: &str,
    theme: &Theme,
) -> (Vec<Span<'static>>, Vec<Span<'static>>) {
    let old_exp = expand_tabs(old_line);
    let new_exp = expand_tabs(new_line);
    let common_indent_bytes = old_exp
        .char_indices()
        .zip(new_exp.char_indices())
        .take_while(|((_, a), (_, b))| a == b && a.is_whitespace())
        .map(|((idx, ch), _)| idx + ch.len_utf8())
        .last()
        .unwrap_or(0);

    let indent = &old_exp[..common_indent_bytes];
    let old_rest = &old_exp[common_indent_bytes..];
    let new_rest = &new_exp[common_indent_bytes..];

    let base_del = Style::default().fg(theme.diff_del_fg).bg(theme.diff_del_bg);
    let base_add = Style::default().fg(theme.diff_add_fg).bg(theme.diff_add_bg);
    let word_del = base_del
        .bg(theme.diff_del_word_bg)
        .add_modifier(Modifier::BOLD);
    let word_add = base_add
        .bg(theme.diff_add_word_bg)
        .add_modifier(Modifier::BOLD);

    let mut del_spans = Vec::new();
    let mut add_spans = Vec::new();
    if !indent.is_empty() {
        del_spans.push(Span::styled(indent.to_string(), base_del));
        add_spans.push(Span::styled(indent.to_string(), base_add));
    }

    let diff = TextDiff::from_words(old_rest, new_rest);
    for change in diff.iter_all_changes() {
        let val = change.value().to_string();
        match change.tag() {
            ChangeTag::Equal => {
                del_spans.push(Span::styled(val.clone(), base_del));
                add_spans.push(Span::styled(val, base_add));
            }
            ChangeTag::Delete => del_spans.push(Span::styled(val, word_del)),
            ChangeTag::Insert => add_spans.push(Span::styled(val, word_add)),
        }
    }

    (del_spans, add_spans)
}

fn split_diff_hunk<'a, 'b>(
    lines: &'a [&'b str],
    start: usize,
) -> (&'a [&'b str], &'a [&'b str], usize) {
    let mut i = start;
    while i < lines.len() && lines[i].starts_with('-') {
        i += 1;
    }
    let middle = i;
    while i < lines.len() && lines[i].starts_with('+') {
        i += 1;
    }
    (&lines[start..middle], &lines[middle..i], i)
}

fn render_unified_word_diff(
    lines: &[&str],
    max_width: usize,
    theme: &Theme,
    limit: usize,
) -> DiffPreview {
    let del_style = Style::default().fg(theme.diff_del_fg).bg(theme.diff_del_bg);
    let add_style = Style::default().fg(theme.diff_add_fg).bg(theme.diff_add_bg);
    let mut out = DiffPreview {
        lines: Vec::new(),
        total_visual_rows: 0,
    };
    let mut append = |rows: Vec<RenderedLine>| {
        out.total_visual_rows += rows.len();
        out.lines
            .extend(rows.into_iter().take(limit - out.lines.len()));
    };
    let mut i = 0usize;
    while i < lines.len() {
        let line = lines[i];
        if line.starts_with('-') {
            let (removed, added, next) = split_diff_hunk(lines, i);
            if removed.len() == 1 && added.len() == 1 {
                let (del_spans, add_spans) =
                    intra_line_word_diff_spans(&removed[0][1..], &added[0][1..], theme);
                let del_pref = Span::styled("- ", del_style.add_modifier(Modifier::BOLD));
                let add_pref = Span::styled("+ ", add_style.add_modifier(Modifier::BOLD));
                append(wrap_styled_spans_rich(
                    del_spans,
                    Some(del_pref),
                    Some(Span::raw("  ")),
                    max_width,
                ));
                append(wrap_styled_spans_rich(
                    add_spans,
                    Some(add_pref),
                    Some(Span::raw("  ")),
                    max_width,
                ));
            } else {
                for r in removed {
                    let span = Span::styled(format!("- {}", expand_tabs(&r[1..])), del_style);
                    append(wrap_styled_spans_rich(vec![span], None, None, max_width));
                }
                for a in added {
                    let span = Span::styled(format!("+ {}", expand_tabs(&a[1..])), add_style);
                    append(wrap_styled_spans_rich(vec![span], None, None, max_width));
                }
            }
            i = next;
            continue;
        }

        let span = if let Some(added_body) = line.strip_prefix('+') {
            Span::styled(format!("+ {}", expand_tabs(added_body)), add_style)
        } else if line.starts_with("@@") {
            Span::styled(line.to_string(), Style::default().fg(theme.accent))
        } else {
            Span::styled(expand_tabs(line), Style::default().fg(theme.text_muted))
        };
        append(wrap_styled_spans_rich(vec![span], None, None, max_width));
        i += 1;
    }
    out
}

/// 宽屏双栏 Split Diff（对齐 `dsh-TUI` `SplitDiffView.tsx`：纯增删块保留单栏全宽，普通修改左右双栏词级高亮）。
fn render_split_diff(lines: &[&str], max_width: usize, theme: &Theme, limit: usize) -> DiffPreview {
    let del_style = Style::default().fg(theme.diff_del_fg).bg(theme.diff_del_bg);
    let add_style = Style::default().fg(theme.diff_add_fg).bg(theme.diff_add_bg);
    let mut total_visual_rows = 0;
    let pane_w = (max_width.saturating_sub(3)) / 2;
    let sep = Span::styled(" │ ", Style::default().fg(theme.border));
    let mut out = Vec::new();
    let mut i = 0usize;

    let pad_spans_to =
        |spans: Vec<Span<'static>>, bg: Color, target_w: usize| -> Vec<Span<'static>> {
            let (mut clipped, used) = clip_spans_to_width(&spans, target_w, false);
            if used < target_w {
                clipped.push(Span::styled(
                    " ".repeat(target_w - used),
                    Style::default().bg(bg),
                ));
            }
            clipped
        };

    while i < lines.len() {
        let line = lines[i];
        if line.starts_with("@@") {
            total_visual_rows += 1;
            if out.len() < limit {
                out.push(RenderedLine::hard(Line::from(Span::styled(
                    truncate_right_display(line, max_width),
                    Style::default().fg(theme.accent),
                ))));
            }
            i += 1;
            continue;
        }
        if line.starts_with('-') || line.starts_with('+') {
            let (dels, adds, next) = split_diff_hunk(lines, i);
            i = next;
            let rows = dels.len().max(adds.len());
            total_visual_rows += rows;
            for r in 0..rows.min(limit - out.len()) {
                let (left_spans, left_bg, right_spans, right_bg) =
                    match (dels.get(r).map(|s| &s[1..]), adds.get(r).map(|s| &s[1..])) {
                        (Some(l), Some(ri)) => {
                            let (ls, rs) = intra_line_word_diff_spans(l, ri, theme);
                            let mut full_l = vec![Span::styled("- ", del_style)];
                            full_l.extend(ls);
                            let mut full_r = vec![Span::styled("+ ", add_style)];
                            full_r.extend(rs);
                            (full_l, theme.diff_del_bg, full_r, theme.diff_add_bg)
                        }
                        (Some(l), None) => (
                            vec![Span::styled(format!("- {}", expand_tabs(l)), del_style)],
                            theme.diff_del_bg,
                            Vec::new(),
                            theme.card_bg,
                        ),
                        (None, Some(ri)) => (
                            Vec::new(),
                            theme.card_bg,
                            vec![Span::styled(format!("+ {}", expand_tabs(ri)), add_style)],
                            theme.diff_add_bg,
                        ),
                        (None, None) => unreachable!(),
                    };
                let mut combined = pad_spans_to(left_spans, left_bg, pane_w);
                combined.push(sep.clone());
                combined.extend(pad_spans_to(right_spans, right_bg, pane_w));
                out.push(RenderedLine::hard(Line::from(combined)));
            }
            continue;
        }

        total_visual_rows += 1;
        if out.len() < limit {
            let ctx_text = expand_tabs(line.strip_prefix(' ').unwrap_or(line));
            let ctx_style = Style::default().fg(theme.text_muted);
            let mut combined = pad_spans_to(
                vec![Span::styled(ctx_text.clone(), ctx_style)],
                Color::Reset,
                pane_w,
            );
            combined.push(sep.clone());
            combined.extend(pad_spans_to(
                vec![Span::styled(ctx_text, ctx_style)],
                Color::Reset,
                pane_w,
            ));
            out.push(RenderedLine::hard(Line::from(combined)));
        }
        i += 1;
    }

    DiffPreview {
        lines: out,
        total_visual_rows,
    }
}
