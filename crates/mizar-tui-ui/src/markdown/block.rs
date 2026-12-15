//! Markdown 块级渲染主循环（标题、列表、引用、围栏代码块、树形导轨、表格与段落）。

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::editor::display_width;
use crate::emphasis::{
    EmphasisConfig, decorate_label_with_icon, is_mode_pill, pill_matches_label, render_pill_spans,
};
use crate::theme::Theme;

use super::inline::{try_parse_pill, try_parse_strong};
use super::streaming::Fence;
use super::table::{
    is_table_pair, render_table_block, rich_spans_display_width, spans_display_width,
};
use super::tree::{
    TreeKind, active_tree_blank_guide, compute_key_desc_align_run, parse_tree_line,
    tree_branch_cont_guide, tree_child_guide, update_tree_rails,
};
use super::wrap::{wrap_rich_spans_with_prefixes, wrap_styled_spans_rich};
use super::{InlineCtx, MarkdownView, RenderedLine, RichSpan};

/// 完整富文本 Markdown 渲染（支持表格、语法着色代码块、CJK 加粗修正与 `pi-emphasis` 胶囊/图标）。
pub fn render_markdown_rich(
    text: &str,
    max_width: usize,
    theme: &Theme,
    emphasis: &EmphasisConfig,
) -> Vec<RenderedLine> {
    render_with_view(text, max_width, theme, emphasis, MarkdownView::default())
}

pub(crate) fn render_with_view(
    text: &str,
    max_width: usize,
    theme: &Theme,
    emphasis: &EmphasisConfig,
    view: MarkdownView<'_>,
) -> Vec<RenderedLine> {
    let width = max_width.max(4);
    let base_style = Style::default().fg(theme.text);
    let dim_style = Style::default().fg(theme.text_dim);
    let mut out = Vec::new();
    let lines: Vec<&str> = text.split('\n').collect();
    let mut idx = 0usize;
    let mut tree_rails: Vec<bool> = Vec::new();
    let mut key_align_end = 0usize;
    let mut key_align_width: Option<usize> = None;
    let mut next_link_group = 0u32;
    let mut ctx = InlineCtx {
        theme,
        emphasis,
        next_link_group: &mut next_link_group,
    };

    let align_target = |idx: usize,
                        tree_rails: &[bool],
                        key_align_end: &mut usize,
                        key_align_width: &mut Option<usize>|
     -> Option<usize> {
        if idx >= *key_align_end {
            let (end, align_w) = compute_key_desc_align_run(
                &lines, idx, tree_rails, width, base_style, theme, emphasis,
            );
            *key_align_end = end;
            *key_align_width = align_w;
        }
        if idx < *key_align_end {
            *key_align_width
        } else {
            None
        }
    };

    while idx < lines.len() {
        let raw_line = lines[idx];
        let trimmed = raw_line.trim_start();

        // 1. 围栏代码块（``` 或 ~~~）
        if let Some(fence) = Fence::open(trimmed, view) {
            tree_rails.clear();
            let offset = |i: usize| lines[i].as_ptr() as usize - text.as_ptr() as usize;
            if fence.is_mermaid()
                && let Some(count) = lines[idx + 1..].iter().position(|line| fence.closes(line))
            {
                let end = idx + 1 + count;
                out.extend(fence.mermaid_rows(
                    text,
                    offset(idx + 1)..offset(end),
                    view,
                    width,
                    theme,
                ));
                idx = end + 1;
                continue;
            }
            out.extend(fence.header(width, theme));
            idx += 1;
            while idx < lines.len() {
                let (rows, closed) = fence.render_line(lines[idx], offset(idx), width, theme);
                out.extend(rows);
                idx += 1;
                if closed {
                    break;
                }
            }
            continue;
        }

        // 2. GFM 表格（表头含 `|` 且下一行匹配分割线）
        if idx + 1 < lines.len() && is_table_pair(lines[idx], lines[idx + 1]) {
            tree_rails.clear();
            let start = idx;
            idx += 2;
            while idx < lines.len()
                && lines[idx].trim().contains('|')
                && !lines[idx].trim().is_empty()
            {
                idx += 1;
            }
            out.extend(render_table_block(&lines[start..idx], width, &mut ctx));
            continue;
        }

        // 3. 空行（若处于未闭合的树分支作用域中，按前瞻行决定是否续画竖脊）
        if raw_line.trim().is_empty() {
            let mut end = idx + 1;
            while end < lines.len() && lines[end].trim().is_empty() {
                end += 1;
            }
            let guide = (!tree_rails.is_empty())
                .then(|| active_tree_blank_guide(&lines, end, &tree_rails))
                .flatten();
            if guide.is_none() {
                tree_rails.clear();
            }
            let line = match guide {
                Some(g) if !g.is_empty() => Line::from(Span::styled(g, dim_style)),
                _ => Line::default(),
            };
            out.extend((idx..end).map(|_| RenderedLine::hard(line.clone())));
            idx = end;
            continue;
        }

        // 4. 分割线
        if is_horizontal_rule(trimmed) {
            tree_rails.clear();
            let rule = "─".repeat(width.min(48));
            out.push(RenderedLine::hard(Line::from(Span::styled(
                rule, dim_style,
            ))));
            idx += 1;
            continue;
        }

        // 5. 标题
        if let Some((level, heading)) = parse_heading_level(trimmed) {
            tree_rails.clear();
            let unwrapped = heading
                .strip_prefix("**")
                .and_then(|s| s.strip_suffix("**"))
                .filter(|s| !s.is_empty() && !s.contains("**"))
                .unwrap_or(heading);
            let decorated = if level == 2 {
                decorate_label_with_icon(unwrapped, emphasis)
            } else {
                unwrapped.to_string()
            };
            let style = Style::default()
                .fg(if level <= 2 {
                    theme.accent
                } else {
                    theme.warning
                })
                .add_modifier(Modifier::BOLD);
            let spans = ctx.parse(&decorated, style, false, false);
            out.extend(wrap_rich_spans_with_prefixes(spans, &[], &[], width));
            idx += 1;
            continue;
        }

        // 5.5 树形行与带 `│` 前缀行（支持 `**├── ...**` 外层粗体剥离、状态栈维护及子列表归位）
        if let Some(tree_line) = parse_tree_line(raw_line) {
            match tree_line.kind {
                TreeKind::Branch { depth, is_open } => {
                    update_tree_rails(&mut tree_rails, depth, &tree_line.ancestor_rails, is_open);
                    let rest = tree_line.rest.trim_end();
                    let pref = Span::styled(tree_line.prefix.clone(), dim_style);
                    let cont = Span::styled(
                        tree_branch_cont_guide(&tree_rails, &tree_line.prefix),
                        dim_style,
                    );
                    let spans = if rest.is_empty() {
                        vec![RichSpan::plain(Span::raw(""))]
                    } else {
                        ctx.parse(rest, base_style, false, false)
                    };
                    out.extend(wrap_rich_spans_with_prefixes(
                        spans,
                        &[pref],
                        &[cont],
                        width,
                    ));
                }
                TreeKind::RailLine => {
                    let rail_span = Span::styled(tree_line.prefix.clone(), dim_style);
                    let rest = tree_line.rest.trim_start();
                    if let Some(bullet_rest) = strip_unordered_bullet(rest) {
                        let target_w = align_target(
                            idx,
                            &tree_rails,
                            &mut key_align_end,
                            &mut key_align_width,
                        );
                        out.extend(render_bullet_item(
                            bullet_rest,
                            Some(rail_span),
                            "",
                            target_w,
                            width,
                            base_style,
                            &mut ctx,
                        ));
                    } else if let Some((num_prefix, ord_rest)) = parse_ordered_list(rest) {
                        let first_str = format!("{num_prefix} ");
                        let cont = Span::raw(" ".repeat(display_width(&first_str)));
                        let first = Span::styled(first_str, Style::default().fg(theme.text_muted));
                        let spans = ctx.parse(ord_rest, base_style, true, false);
                        out.extend(wrap_rich_spans_with_prefixes(
                            spans,
                            &[rail_span.clone(), first],
                            &[rail_span, cont],
                            width,
                        ));
                    } else {
                        let spans = if rest.is_empty() {
                            vec![RichSpan::plain(Span::raw(""))]
                        } else {
                            ctx.parse(rest, base_style, true, false)
                        };
                        out.extend(wrap_rich_spans_with_prefixes(
                            spans,
                            std::slice::from_ref(&rail_span),
                            std::slice::from_ref(&rail_span),
                            width,
                        ));
                    }
                }
            }
            idx += 1;
            continue;
        }

        // 6. 无序列表（若处于活跃树作用域内，自动补齐外层 `│  ` 竖脊并对齐所属层级；成组 `key — desc` 对齐）
        if let Some(rest) = strip_unordered_bullet(trimmed) {
            let indent_cols = raw_line.len() - trimmed.len();
            let rail_span = (!tree_rails.is_empty())
                .then(|| Span::styled(tree_child_guide(&tree_rails), dim_style));
            let pad_cols = if !tree_rails.is_empty() {
                if indent_cols >= 4 { 2 } else { 0 }
            } else {
                indent_cols.min(8)
            };
            let pad = " ".repeat(pad_cols);
            let target_w = align_target(idx, &tree_rails, &mut key_align_end, &mut key_align_width);
            out.extend(render_bullet_item(
                rest, rail_span, &pad, target_w, width, base_style, &mut ctx,
            ));
            idx += 1;
            continue;
        }

        // 7. 有序列表
        if let Some((num_prefix, rest)) = parse_ordered_list(trimmed) {
            let indent_cols = raw_line.len() - trimmed.len();
            let mut first_prefixes = Vec::new();
            let mut cont_prefixes = Vec::new();
            let pad = if !tree_rails.is_empty() {
                let g = Span::styled(tree_child_guide(&tree_rails), dim_style);
                first_prefixes.push(g.clone());
                cont_prefixes.push(g);
                " ".repeat(if indent_cols >= 4 { 2 } else { 0 })
            } else {
                " ".repeat(indent_cols.min(8))
            };
            let first_str = format!("{pad}{num_prefix} ");
            let cont_str = " ".repeat(display_width(&first_str));
            first_prefixes.push(Span::styled(
                first_str,
                Style::default().fg(theme.text_muted),
            ));
            cont_prefixes.push(Span::raw(cont_str));
            let spans = ctx.parse(rest, base_style, true, false);
            out.extend(wrap_rich_spans_with_prefixes(
                spans,
                &first_prefixes,
                &cont_prefixes,
                width,
            ));
            idx += 1;
            continue;
        }

        // 8. 引用行
        if let Some(quoted) = trimmed.strip_prefix("> ") {
            tree_rails.clear();
            let bar = Span::styled("▎ ", dim_style);
            let quote_style = Style::default().fg(theme.text_muted);
            let spans = ctx.parse(quoted, quote_style, false, false);
            out.extend(wrap_rich_spans_with_prefixes(
                spans,
                std::slice::from_ref(&bar),
                std::slice::from_ref(&bar),
                width,
            ));
            idx += 1;
            continue;
        }

        // 9. 普通段落（树作用域下缩进≥2格的纯文本视为无短横线树子行，否则退出树作用域）
        if !tree_rails.is_empty() {
            let indent_cols = raw_line.len() - trimmed.len();
            if indent_cols >= 2 {
                let guide = Span::styled(tree_child_guide(&tree_rails), dim_style);
                let spans = ctx.parse(trimmed, base_style, true, false);
                out.extend(wrap_rich_spans_with_prefixes(
                    spans,
                    std::slice::from_ref(&guide),
                    std::slice::from_ref(&guide),
                    width,
                ));
                idx += 1;
                continue;
            }
            tree_rails.clear();
        }

        if let Some((pill_spans, rest_spans)) =
            split_leading_mode_pill_paragraph(raw_line, base_style, width, &mut ctx)
        {
            out.extend(wrap_styled_spans_rich(pill_spans, None, None, width));
            if !rest_spans.is_empty() {
                out.extend(wrap_rich_spans_with_prefixes(rest_spans, &[], &[], width));
            }
        } else {
            let spans = ctx.parse(raw_line, base_style, true, false);
            out.extend(wrap_rich_spans_with_prefixes(spans, &[], &[], width));
        }
        idx += 1;
    }

    out
}

/// 若顶级段落以工作模式胶囊（如 `[[Investigate]]` 或去重后的 `**Investigate** [[Investigate]]`）开头
/// 且后续正文超出单行宽度，将模式胶囊独立成标题行，避免长段中文/英文正文粘连在胶囊末尾。
fn split_leading_mode_pill_paragraph(
    raw_line: &str,
    base: Style,
    width: usize,
    ctx: &mut InlineCtx<'_>,
) -> Option<(Vec<Span<'static>>, Vec<RichSpan>)> {
    let trimmed = raw_line.trim_start();
    let mut scan_pos = raw_line.len() - trimmed.len();
    if let Some((inner, strong_end)) = try_parse_strong(raw_line, scan_pos, "**")
        .or_else(|| try_parse_strong(raw_line, scan_pos, "__"))
    {
        let after_ws = skip_ascii_spaces(raw_line, strong_end);
        if let Some((pill_label, _)) = try_parse_pill(raw_line, after_ws)
            && pill_matches_label(pill_label, &inner)
        {
            scan_pos = after_ws;
        }
    }
    let (pill_label, pill_end) = try_parse_pill(raw_line, scan_pos)?;
    if !is_mode_pill(pill_label) {
        return None;
    }
    let tail = raw_line[pill_end..]
        .trim_start()
        .trim_start_matches([':', '：'])
        .trim_start();
    if tail.is_empty() {
        return None;
    }
    let pill_spans = render_pill_spans(pill_label, ctx.theme, ctx.emphasis);
    let saved_group = *ctx.next_link_group;
    let rest_spans = ctx.parse(tail, base, true, false);
    let rest_w = rich_spans_display_width(&rest_spans);
    let combined_w = spans_display_width(&pill_spans) + 1 + rest_w;
    if combined_w <= width && rest_w <= 24 {
        *ctx.next_link_group = saved_group;
        return None;
    }
    Some((pill_spans, rest_spans))
}

pub(super) fn skip_ascii_spaces(s: &str, mut byte_idx: usize) -> usize {
    let bytes = s.as_bytes();
    while byte_idx < bytes.len() && bytes[byte_idx] == b' ' {
        byte_idx += 1;
    }
    byte_idx
}

pub(super) fn strip_unordered_bullet(trimmed: &str) -> Option<&str> {
    trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
}

#[allow(clippy::too_many_arguments)]
fn render_bullet_item(
    rest: &str,
    rail_span: Option<Span<'static>>,
    pad: &str,
    align_key_width: Option<usize>,
    width: usize,
    base_style: Style,
    ctx: &mut InlineCtx<'_>,
) -> Vec<RenderedLine> {
    let mut first_prefixes = Vec::new();
    let mut cont_prefixes = Vec::new();
    if let Some(rail) = rail_span {
        first_prefixes.push(rail.clone());
        cont_prefixes.push(rail);
    }
    first_prefixes.push(Span::styled(
        format!("{pad}• "),
        Style::default().fg(ctx.theme.text_muted),
    ));
    cont_prefixes.push(Span::raw(format!("{pad}  ")));

    let spans = if let Some(target_w) = align_key_width
        && let Some((key_raw, tail_raw)) = rest.split_once(" — ")
    {
        let mut combined = ctx.parse(key_raw, base_style, true, false);
        let kw = rich_spans_display_width(&combined);
        let gap = target_w.saturating_sub(kw) + 1;
        combined.push(RichSpan::plain(Span::styled(
            format!("{}— ", " ".repeat(gap)),
            base_style,
        )));
        combined.extend(ctx.parse(tail_raw, base_style, false, false));
        combined
    } else {
        ctx.parse(rest, base_style, true, false)
    };

    wrap_rich_spans_with_prefixes(spans, &first_prefixes, &cont_prefixes, width)
}

pub(super) fn is_horizontal_rule(trimmed: &str) -> bool {
    let mut chars = trimmed.chars().filter(|c| !c.is_whitespace());
    let Some(first @ ('-' | '*' | '_')) = chars.next() else {
        return false;
    };
    chars.next() == Some(first) && chars.next() == Some(first) && chars.all(|c| c == first)
}

pub(super) fn parse_heading_level(line: &str) -> Option<(usize, &str)> {
    let hashes = line.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes) {
        line[hashes..].strip_prefix(' ').map(|rest| (hashes, rest))
    } else {
        None
    }
}

pub(super) fn parse_ordered_list(trimmed: &str) -> Option<(&str, &str)> {
    let dot = trimmed.find(". ")?;
    if dot == 0 || dot > 4 {
        return None;
    }
    if trimmed[..dot].bytes().all(|b| b.is_ascii_digit()) {
        Some((&trimmed[..dot + 1], &trimmed[dot + 2..]))
    } else {
        None
    }
}
