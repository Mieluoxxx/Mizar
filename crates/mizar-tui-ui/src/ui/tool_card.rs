//! 工具调用卡片渲染、组上下文计算与窄宽度路径省略。

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::app::{
    ChatItem, ToolExtraMeta, ToolState, abbreviate_home_path, count_diff_stats,
    extract_inline_meta, format_diff_stat, format_expanded_tool_args, is_path_arg_tool,
    is_read_only_compact_tool, truncate_display,
};
use crate::editor::{char_width, display_width};
use crate::markdown::{RenderedLine, render_diff_preview, wrap_styled_spans_rich};
use crate::theme::Theme;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ToolGroupCtx {
    pub is_group_end: bool,
}

pub(super) fn compute_tool_group_ctx(items: &[ChatItem], idx: usize) -> ToolGroupCtx {
    let is_group_end =
        idx + 1 >= items.len() || !matches!(items[idx + 1], ChatItem::ToolCall { .. });
    ToolGroupCtx { is_group_end }
}

fn tool_status_glyph(status: ToolState, theme: &Theme) -> (&'static str, Color) {
    match status {
        ToolState::Drafting => ("○", theme.text_muted),
        ToolState::Running => ("●", theme.warning),
        ToolState::Done => ("●", theme.success),
        ToolState::Error | ToolState::Blocked => ("●", theme.error),
    }
}

fn truncate_tail_display(s: &str, max_cols: usize) -> String {
    if display_width(s) <= max_cols {
        return s.to_string();
    }
    if max_cols == 0 {
        return String::new();
    }
    if max_cols == 1 {
        return "…".to_string();
    }
    let budget = max_cols - 1;
    let mut rev_chars = Vec::new();
    let mut used = 0usize;
    for ch in s.chars().rev() {
        let w = char_width(ch);
        if used + w > budget {
            break;
        }
        used += w;
        rev_chars.push(ch);
    }
    let mut out = String::with_capacity(max_cols);
    out.push('…');
    for ch in rev_chars.into_iter().rev() {
        out.push(ch);
    }
    out
}

/// 对文件路径优先保留根目录/家目录前缀与尾部文件名（如 `~/…/crates/mizar-tui-ui/src/ui.rs`）。
fn truncate_path_middle(path: &str, max_cols: usize) -> String {
    if display_width(path) <= max_cols {
        return path.to_string();
    }
    if max_cols <= 4 {
        return truncate_display(path, max_cols);
    }

    let (prefix, rest) = if let Some(r) = path.strip_prefix("~/") {
        ("~/", r)
    } else if let Some(r) = path.strip_prefix('/') {
        ("/", r)
    } else if let Some(r) = path.strip_prefix("./") {
        ("./", r)
    } else {
        ("", path)
    };

    let segments: Vec<&str> = rest.split('/').filter(|s| !s.is_empty()).collect();
    if segments.len() >= 2 {
        let marker = format!("{prefix}…/");
        let marker_w = display_width(&marker);
        if marker_w >= max_cols {
            return truncate_display(path, max_cols);
        }
        let tail_budget = max_cols - marker_w;
        let last = segments[segments.len() - 1];
        if display_width(last) > tail_budget {
            let prefix_w = display_width(prefix);
            let avail = max_cols.saturating_sub(prefix_w);
            return format!("{prefix}{}", truncate_tail_display(last, avail));
        }

        let mut kept: Vec<&str> = vec![last];
        let mut cur_w = display_width(last);
        for seg in segments[..segments.len() - 1].iter().rev() {
            let seg_w = display_width(seg);
            if cur_w + 1 + seg_w > tail_budget {
                break;
            }
            cur_w += 1 + seg_w;
            kept.push(seg);
        }
        kept.reverse();
        return format!("{marker}{}", kept.join("/"));
    }

    let prefix_w = display_width(prefix);
    if prefix_w + 2 < max_cols {
        return format!("{prefix}{}", truncate_display(rest, max_cols - prefix_w));
    }
    truncate_display(path, max_cols)
}

fn fit_collapsed_tool_args(name: &str, args: &str, max_cols: usize) -> String {
    if max_cols == 0 || args.is_empty() {
        return String::new();
    }
    if display_width(args) <= max_cols {
        return args.to_string();
    }
    let single_path_like = !args.contains(' ') && !args.contains('\t') && args.contains('/');
    if is_path_arg_tool(name) || single_path_like {
        truncate_path_middle(args, max_cols)
    } else {
        truncate_display(args, max_cols)
    }
}

fn tool_body<'a>(output_preview: &'a str, extra: Option<&'a ToolExtraMeta>) -> &'a str {
    extra
        .filter(|e| !e.full_content.is_empty())
        .map_or(output_preview, |e| e.full_content.as_str())
}

fn resolve_inline_meta(
    name: &str,
    status: ToolState,
    output_preview: &str,
    extra: Option<&ToolExtraMeta>,
) -> Option<String> {
    if let Some(meta) = extra.and_then(|e| e.inline_meta.as_ref()) {
        return Some(meta.clone());
    }
    if matches!(status, ToolState::Drafting | ToolState::Running) {
        return None;
    }
    if name == "edit"
        && !matches!(status, ToolState::Error | ToolState::Blocked)
        && let Some(diff) = extra.and_then(|e| e.diff_raw.as_deref())
    {
        let (adds, dels) = count_diff_stats(diff);
        return format_diff_stat(adds, dels);
    }

    let full_text = tool_body(output_preview, extra);

    if matches!(status, ToolState::Done) && is_read_only_compact_tool(name) {
        let trimmed = full_text.trim();
        if trimmed.is_empty() {
            return None;
        }
        return match name {
            "get_time" if !trimmed.contains('\n') => Some(trimmed.to_string()),
            "find" => {
                if trimmed.starts_with("No files found") {
                    Some("0 files".to_string())
                } else {
                    let n = full_text.lines().filter(|l| !l.trim().is_empty()).count();
                    Some(if n == 1 {
                        "1 file".to_string()
                    } else {
                        format!("{n} files")
                    })
                }
            }
            "list_dir" | "ls" => {
                if trimmed == "（空目录）" {
                    Some("empty".to_string())
                } else {
                    let n = full_text.lines().filter(|l| !l.trim().is_empty()).count();
                    Some(if n == 1 {
                        "1 item".to_string()
                    } else {
                        format!("{n} items")
                    })
                }
            }
            _ => {
                if trimmed == "(empty file)" {
                    Some("empty".to_string())
                } else {
                    let n = full_text.lines().count();
                    Some(if n == 1 {
                        "1 line".to_string()
                    } else {
                        format!("{n} lines")
                    })
                }
            }
        };
    }

    if name == "bash" && matches!(status, ToolState::Done) {
        return extract_inline_meta(name, full_text, None, false);
    }
    None
}

fn collapsed_header_budget(
    glyph: &str,
    name: &str,
    abbr_args: &str,
    inline_meta: Option<&str>,
    width: usize,
) -> (bool, usize) {
    let fixed_w = display_width(glyph) + 1 + display_width(name) + 2;
    let meta_w = inline_meta.map_or(0, |m| 3 + display_width(m));
    let full_args_w = display_width(abbr_args);

    if full_args_w == 0 {
        let rem = width.saturating_sub(fixed_w);
        return (inline_meta.is_some() && meta_w <= rem, 0);
    }

    if fixed_w + full_args_w + meta_w <= width {
        return (inline_meta.is_some(), full_args_w);
    }
    if width.saturating_sub(fixed_w + meta_w) >= 12 {
        return (inline_meta.is_some(), width - fixed_w - meta_w);
    }
    (false, width.saturating_sub(fixed_w))
}

struct ToolHeaderSpec<'a> {
    name: &'a str,
    args: &'a str,
    status: ToolState,
    inline_meta: Option<&'a str>,
    width: usize,
    theme: &'a Theme,
}

fn build_tool_header_base_spans(
    glyph: &'static str,
    glyph_color: Color,
    name: &str,
    fitted_args: &str,
    inline_meta: Option<&str>,
    theme: &Theme,
) -> Vec<Span<'static>> {
    let mut spans = vec![
        Span::styled(
            format!("{glyph} "),
            Style::default()
                .fg(glyph_color)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            name.to_string(),
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("({fitted_args})"),
            Style::default().fg(theme.text_muted),
        ),
    ];
    if let Some(meta) = inline_meta {
        spans.push(Span::styled(
            format!(" · {meta}"),
            Style::default().fg(theme.text_dim),
        ));
    }
    spans
}

fn build_collapsed_tool_header(spec: &ToolHeaderSpec<'_>) -> RenderedLine {
    let (glyph, glyph_color) = tool_status_glyph(spec.status, spec.theme);
    let abbr_args = abbreviate_home_path(spec.args);
    let (use_meta, args_budget) =
        collapsed_header_budget(glyph, spec.name, &abbr_args, spec.inline_meta, spec.width);
    let fitted_args = fit_collapsed_tool_args(spec.name, &abbr_args, args_budget);
    let visible_meta = use_meta.then_some(spec.inline_meta).flatten();
    let spans = build_tool_header_base_spans(
        glyph,
        glyph_color,
        spec.name,
        &fitted_args,
        visible_meta,
        spec.theme,
    );

    RenderedLine::hard(Line::from(spans))
}

fn build_expanded_tool_header(spec: &ToolHeaderSpec<'_>) -> Vec<RenderedLine> {
    let (glyph, glyph_color) = tool_status_glyph(spec.status, spec.theme);
    let abbr_args = abbreviate_home_path(spec.args);
    let spans = build_tool_header_base_spans(
        glyph,
        glyph_color,
        spec.name,
        &abbr_args,
        spec.inline_meta,
        spec.theme,
    );
    wrap_styled_spans_rich(spans, None, None, spec.width)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolExpandKind {
    ReadOnly,
    FileChange,
    Command,
    Other,
}

fn classify_tool_expand(name: &str) -> ToolExpandKind {
    if is_read_only_compact_tool(name) {
        ToolExpandKind::ReadOnly
    } else if matches!(name, "edit" | "write") {
        ToolExpandKind::FileChange
    } else if matches!(name, "bash" | "shell" | "exec" | "run_command") {
        ToolExpandKind::Command
    } else {
        ToolExpandKind::Other
    }
}

fn push_wrapped_detail_line(
    dst: &mut Vec<RenderedLine>,
    text: String,
    style: Style,
    body_w: usize,
) {
    dst.extend(wrap_styled_spans_rich(
        vec![Span::styled(text, style)],
        None,
        None,
        body_w,
    ));
}

fn preview_tool_args(
    name: &str,
    summary: &str,
    extra: Option<&ToolExtraMeta>,
    limit: usize,
) -> (String, Vec<String>, usize) {
    if matches!(name, "write" | "codemode")
        && let Some(raw) = extra
        && let Ok(serde_json::Value::Object(map)) = serde_json::from_str(&raw.full_args)
    {
        let (field, shown): (_, &[&str]) = if name == "write" {
            ("content", &["path", "content"])
        } else {
            ("code", &["code"])
        };
        let body = map.get(field).and_then(serde_json::Value::as_str);
        let headline = if name == "write" {
            map.get("path")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        } else {
            body.map(|c| format!("{} lines", c.lines().count().max(1)))
        };
        if let Some(headline) = headline {
            let body = body.unwrap_or_default();
            let others = map.iter().filter(|(key, _)| !shown.contains(&key.as_str()));
            let total = body.lines().count() + others.clone().count();
            let lines = body
                .lines()
                .map(str::to_owned)
                .chain(others.map(|(k, v)| format!("{k}={v}")))
                .take(limit)
                .collect();
            return (headline, lines, total);
        }
    }
    let (head, lines) = format_expanded_tool_args(name, summary, extra);
    let total = lines.len();
    (head, lines, total)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_tool_lines(
    name: &str,
    args_summary: &str,
    status: ToolState,
    output_preview: &str,
    extra: Option<&ToolExtraMeta>,
    expanded: bool,
    group_ctx: ToolGroupCtx,
    width: usize,
    theme: &Theme,
) -> Vec<RenderedLine> {
    let mut out = Vec::new();
    let inline_meta = resolve_inline_meta(name, status, output_preview, extra);
    let header = ToolHeaderSpec {
        name,
        args: args_summary,
        status,
        inline_meta: inline_meta.as_deref(),
        width,
        theme,
    };
    if !expanded {
        out.push(build_collapsed_tool_header(&header));
        if group_ctx.is_group_end {
            out.push(RenderedLine::hard(Line::raw("")));
        }
        return out;
    }

    let body_w = width.saturating_sub(4).max(4);
    let arg_limit = if name == "write" { 8 } else { 12 };
    let (expanded_args, extra_arg_lines, total) =
        preview_tool_args(name, args_summary, extra, arg_limit);
    out.extend(build_expanded_tool_header(&ToolHeaderSpec {
        args: &expanded_args,
        ..header
    }));

    let mut detail_lines: Vec<RenderedLine> = Vec::new();
    let kind = classify_tool_expand(name);
    let is_err = matches!(status, ToolState::Error | ToolState::Blocked);
    let diff_opt = extra
        .and_then(|e| e.diff_raw.as_deref())
        .filter(|diff| !diff.trim().is_empty());

    // `write` 在已有彩色 diff 时不再重复展开整段文件内容
    if !extra_arg_lines.is_empty() && !(name == "write" && diff_opt.is_some()) {
        for raw in extra_arg_lines.into_iter().take(arg_limit) {
            push_wrapped_detail_line(
                &mut detail_lines,
                raw,
                Style::default().fg(theme.text_dim),
                body_w,
            );
        }
        if total > arg_limit {
            push_wrapped_detail_line(
                &mut detail_lines,
                format!("⋯ 其余 {} 行已折叠", total - arg_limit),
                Style::default().fg(theme.text_dim),
                body_w,
            );
        }
    }

    let mut body = tool_body(output_preview, extra);
    if let Some(diff) = diff_opt {
        const MAX_DIFF_LINES: usize = 24;
        let preview = render_diff_preview(diff, body_w, theme, MAX_DIFF_LINES);
        let total_diff = preview.total_visual_rows;
        detail_lines.extend(preview.lines);
        if total_diff > MAX_DIFF_LINES {
            push_wrapped_detail_line(
                &mut detail_lines,
                format!("⋯ 其余 {} 行差异已省略", total_diff - MAX_DIFF_LINES),
                Style::default().fg(theme.text_dim),
                body_w,
            );
        }
        // 部分回执把同一份差异附在正文末尾，保留说明即可；正常变更回执直接抑制冗余正文。
        body = body
            .trim_end()
            .strip_suffix(diff.trim_end())
            .unwrap_or(body);
        if !is_err && matches!(name, "edit" | "write") {
            body = "";
        }
    }

    if !body.trim().is_empty() {
        let color = if is_err {
            theme.error
        } else {
            theme.text_muted
        };
        let style = Style::default().fg(color);
        let total = body.lines().count();
        match kind {
            ToolExpandKind::Command => {
                let limit = if is_err { 16 } else { 8 };
                if total > limit {
                    push_wrapped_detail_line(
                        &mut detail_lines,
                        format!("⋯ 已省略前 {} 行输出", total - limit),
                        Style::default().fg(theme.text_dim),
                        body_w,
                    );
                }
                let tail: Vec<_> = body.lines().rev().take(limit).collect();
                for raw in tail.into_iter().rev() {
                    push_wrapped_detail_line(&mut detail_lines, raw.to_string(), style, body_w);
                }
            }
            ToolExpandKind::ReadOnly => {
                let limit = if is_err { 16 } else { 6 };
                for raw in body.lines().take(limit) {
                    push_wrapped_detail_line(&mut detail_lines, raw.to_string(), style, body_w);
                }
                if total > limit {
                    push_wrapped_detail_line(
                        &mut detail_lines,
                        format!("⋯ 其余 {} 行已折叠", total - limit),
                        Style::default().fg(theme.text_dim),
                        body_w,
                    );
                }
            }
            ToolExpandKind::FileChange | ToolExpandKind::Other => {
                let limit = if is_err { 16 } else { 10 };
                for raw in body.lines().take(limit) {
                    push_wrapped_detail_line(&mut detail_lines, raw.to_string(), style, body_w);
                }
                if total > limit {
                    push_wrapped_detail_line(
                        &mut detail_lines,
                        format!("⋯ 其余 {} 行已折叠", total - limit),
                        Style::default().fg(theme.text_dim),
                        body_w,
                    );
                }
            }
        }
    }

    let detail_count = detail_lines.len();
    for (idx, rl) in detail_lines.into_iter().enumerate() {
        let glyph = if idx + 1 == detail_count {
            "  ╰ "
        } else {
            "  │ "
        };
        let mut spans = vec![Span::styled(glyph, Style::default().fg(theme.border))];
        spans.extend(rl.line.spans);
        out.push(RenderedLine {
            line: Line::from(spans),
            soft_wrapped: rl.soft_wrapped,
            links: rl.links.iter().map(|l| l.shifted(4)).collect(),
        });
    }

    out.push(RenderedLine::hard(Line::raw("")));
    out
}
