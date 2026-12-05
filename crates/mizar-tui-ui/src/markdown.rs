//! 增强型流式 Markdown、CJK 强强调修正、`pi-emphasis` 行内渲染与词级 Diff 引擎。

use std::borrow::Cow;
use std::sync::Arc;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use similar::{ChangeTag, TextDiff};

use crate::editor::{char_width, display_width};
use crate::emphasis::{
    EmphasisConfig, decorate_action_lead_in, decorate_label_with_icon, is_mode_pill,
    pill_matches_label, render_pill_spans,
};
use crate::hyperlink::{LineLink, find_bare_url_end, sanitize_link_url};
use crate::theme::Theme;

/// 带软换行与超链接元信息的渲染行，供选区复制、OSC 8 发射与鼠标点击命中复用。
#[derive(Debug, Clone, Default)]
pub struct RenderedLine {
    pub line: Line<'static>,
    pub soft_wrapped: bool,
    pub links: Vec<LineLink>,
}

impl RenderedLine {
    pub fn hard(line: Line<'static>) -> Self {
        Self {
            line,
            soft_wrapped: false,
            links: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LinkMeta {
    url: Arc<str>,
    group_id: u32,
}

#[derive(Debug, Clone)]
struct RichSpan {
    span: Span<'static>,
    link: Option<LinkMeta>,
}

impl RichSpan {
    fn plain(span: Span<'static>) -> Self {
        Self { span, link: None }
    }

    fn linked(span: Span<'static>, link: LinkMeta) -> Self {
        Self {
            span,
            link: Some(link),
        }
    }
}

fn shift_rendered_lines_links(lines: &mut [RenderedLine], base: u32) -> u32 {
    let mut max_group = base;
    for rl in lines {
        for link in &mut rl.links {
            if base > 0 {
                link.group_id = link.group_id.saturating_add(base);
            }
            if link.group_id > max_group {
                max_group = link.group_id;
            }
        }
    }
    max_group
}

/// 在调用方维护 `max_group` 的前提下，O(|src|) 将 `src` 追加至 `dst` 并平移链接组号，避免重复扫描旧行。
pub fn extend_rendered_lines_with_base(
    dst: &mut Vec<RenderedLine>,
    mut src: Vec<RenderedLine>,
    max_group: &mut u32,
) {
    *max_group = shift_rendered_lines_links(&mut src, *max_group);
    dst.extend(src);
}

/// 将 `src` 追加至 `dst` 并平移 `group_id`，防止多段拼接（流式前缀/思考/正文）产生同消息内链接组号冲突。
pub fn extend_rendered_lines_reindexed(dst: &mut Vec<RenderedLine>, src: Vec<RenderedLine>) {
    let mut base = dst
        .iter()
        .flat_map(|rl| rl.links.iter().map(|l| l.group_id))
        .max()
        .unwrap_or(0);
    extend_rendered_lines_with_base(dst, src, &mut base);
}

/// 兼容旧接口：使用默认主题与关闭胶囊装饰的简化渲染。
pub fn render_markdown_lines(
    text: &str,
    max_width: usize,
    base_style: Style,
    accent_color: Color,
) -> Vec<Line<'static>> {
    let mut theme = Theme::ansi16();
    theme.accent = accent_color;
    theme.link = accent_color;
    if let Some(fg) = base_style.fg {
        theme.text = fg;
    }
    let cfg = EmphasisConfig {
        enabled: false,
        round_caps: false,
        icons: false,
        guidance: false,
    };
    render_markdown_rich(text, max_width, &theme, &cfg)
        .into_iter()
        .map(|r| r.line)
        .collect()
}

/// 完整富文本 Markdown 渲染（支持表格、语法着色代码块、CJK 加粗修正与 `pi-emphasis` 胶囊/图标）。
pub fn render_markdown_rich(
    text: &str,
    max_width: usize,
    theme: &Theme,
    emphasis: &EmphasisConfig,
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

    while idx < lines.len() {
        let raw_line = lines[idx];
        let trimmed = raw_line.trim_start();

        // 1. 围栏代码块（``` 或 ~~~）
        if let Some(fence) = Fence::open(trimmed) {
            tree_rails.clear();
            out.extend(fence.header(width, theme));
            idx += 1;
            while idx < lines.len() {
                let (rows, closed) = fence.render_line(lines[idx], width, theme);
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
            out.extend(render_table_block(
                &lines[start..idx],
                width,
                theme,
                emphasis,
                &mut next_link_group,
            ));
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
            let spans = parse_inline_segments(
                &decorated,
                style,
                theme,
                emphasis,
                false,
                false,
                &mut next_link_group,
            );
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
                        parse_inline_segments(
                            rest,
                            base_style,
                            theme,
                            emphasis,
                            false,
                            false,
                            &mut next_link_group,
                        )
                    };
                    out.extend(wrap_rich_spans_with_prefixes(
                        spans,
                        &[pref],
                        &[cont],
                        width,
                    ));
                    idx += 1;
                    continue;
                }
                TreeKind::RailLine => {
                    let rail_span = Span::styled(tree_line.prefix.clone(), dim_style);
                    let rest = tree_line.rest.trim_start();
                    if let Some(bullet_rest) = strip_unordered_bullet(rest) {
                        if idx >= key_align_end {
                            let (end, align_w) = compute_key_desc_align_run(
                                &lines,
                                idx,
                                &tree_rails,
                                width,
                                base_style,
                                theme,
                                emphasis,
                            );
                            key_align_end = end;
                            key_align_width = align_w;
                        }
                        let target_w = if idx < key_align_end {
                            key_align_width
                        } else {
                            None
                        };
                        out.extend(render_bullet_item(
                            bullet_rest,
                            Some(rail_span),
                            "",
                            target_w,
                            width,
                            base_style,
                            theme,
                            emphasis,
                            &mut next_link_group,
                        ));
                        idx += 1;
                        continue;
                    }
                    if let Some((num_prefix, ord_rest)) = parse_ordered_list(rest) {
                        let first = Span::styled(
                            format!("{num_prefix} "),
                            Style::default().fg(theme.text_muted),
                        );
                        let cont = Span::raw(" ".repeat(display_width(&format!("{num_prefix} "))));
                        let spans = parse_inline_segments(
                            ord_rest,
                            base_style,
                            theme,
                            emphasis,
                            true,
                            false,
                            &mut next_link_group,
                        );
                        out.extend(wrap_rich_spans_with_prefixes(
                            spans,
                            &[rail_span.clone(), first],
                            &[rail_span, cont],
                            width,
                        ));
                        idx += 1;
                        continue;
                    }
                    let spans = if rest.is_empty() {
                        vec![RichSpan::plain(Span::raw(""))]
                    } else {
                        parse_inline_segments(
                            rest,
                            base_style,
                            theme,
                            emphasis,
                            true,
                            false,
                            &mut next_link_group,
                        )
                    };
                    out.extend(wrap_rich_spans_with_prefixes(
                        spans,
                        std::slice::from_ref(&rail_span),
                        std::slice::from_ref(&rail_span),
                        width,
                    ));
                    idx += 1;
                    continue;
                }
            }
        }

        // 6. 无序列表（若处于活跃树作用域内，自动补齐外层 `│  ` 竖脊并对齐所属层级；成组 `key — desc` 对齐）
        if let Some(rest) = strip_unordered_bullet(trimmed) {
            let indent_cols = raw_line.len() - trimmed.len();
            let rail_span = if !tree_rails.is_empty() {
                Some(Span::styled(tree_child_guide(&tree_rails), dim_style))
            } else {
                None
            };
            let pad_cols = if !tree_rails.is_empty() {
                if indent_cols >= 4 { 2 } else { 0 }
            } else {
                indent_cols.min(8)
            };
            let pad = " ".repeat(pad_cols);
            if idx >= key_align_end {
                let (end, align_w) = compute_key_desc_align_run(
                    &lines,
                    idx,
                    &tree_rails,
                    width,
                    base_style,
                    theme,
                    emphasis,
                );
                key_align_end = end;
                key_align_width = align_w;
            }
            let target_w = if idx < key_align_end {
                key_align_width
            } else {
                None
            };
            out.extend(render_bullet_item(
                rest,
                rail_span,
                &pad,
                target_w,
                width,
                base_style,
                theme,
                emphasis,
                &mut next_link_group,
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
            let spans = parse_inline_segments(
                rest,
                base_style,
                theme,
                emphasis,
                true,
                false,
                &mut next_link_group,
            );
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
            let spans = parse_inline_segments(
                quoted,
                quote_style,
                theme,
                emphasis,
                false,
                false,
                &mut next_link_group,
            );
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
                let spans = parse_inline_segments(
                    trimmed,
                    base_style,
                    theme,
                    emphasis,
                    true,
                    false,
                    &mut next_link_group,
                );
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

        if let Some((pill_spans, rest_spans)) = split_leading_mode_pill_paragraph(
            raw_line,
            base_style,
            theme,
            emphasis,
            width,
            &mut next_link_group,
        ) {
            out.extend(wrap_styled_spans_rich(pill_spans, None, None, width));
            if !rest_spans.is_empty() {
                out.extend(wrap_rich_spans_with_prefixes(rest_spans, &[], &[], width));
            }
        } else {
            let spans = parse_inline_segments(
                raw_line,
                base_style,
                theme,
                emphasis,
                true,
                false,
                &mut next_link_group,
            );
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
    theme: &Theme,
    emphasis: &EmphasisConfig,
    width: usize,
    next_link_group: &mut u32,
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
    let pill_spans = render_pill_spans(pill_label, theme, emphasis);
    let saved_group = *next_link_group;
    let rest_spans =
        parse_inline_segments(tail, base, theme, emphasis, true, false, next_link_group);
    let rest_w = rich_spans_display_width(&rest_spans);
    let combined_w = spans_display_width(&pill_spans) + 1 + rest_w;
    if combined_w <= width && rest_w <= 24 {
        *next_link_group = saved_group;
        return None;
    }
    Some((pill_spans, rest_spans))
}

fn skip_ascii_spaces(s: &str, mut byte_idx: usize) -> usize {
    let bytes = s.as_bytes();
    while byte_idx < bytes.len() && bytes[byte_idx] == b' ' {
        byte_idx += 1;
    }
    byte_idx
}

fn strip_unordered_bullet(trimmed: &str) -> Option<&str> {
    trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TreeKind {
    Branch { depth: usize, is_open: bool },
    RailLine,
}

struct ParsedTreeLine {
    prefix: String,
    rest: String,
    kind: TreeKind,
    ancestor_rails: Vec<bool>,
}

fn is_box_border_continuation(ch: char) -> bool {
    matches!(ch, '─' | '┼' | '┬' | '┴' | '┤' | '┐' | '┘' | '═')
}

fn match_tree_branch_token(s: &str) -> Option<(usize, bool)> {
    for (tok, is_open) in [("├──", true), ("└──", false), ("├─", true), ("└─", false)]
    {
        if let Some(after) = s.strip_prefix(tok) {
            if after.chars().next().is_some_and(is_box_border_continuation) {
                return None;
            }
            return Some((tok.len(), is_open));
        }
    }
    None
}

/// 解析行首树线前缀（支持 `├──` / `└──` / `├─` / `└─` 及嵌套 `│  `）。
fn split_tree_prefix_raw(s: &str) -> Option<(usize, Vec<bool>, TreeKind, usize)> {
    let mut pos = 0usize;
    let mut ancestor_rails: Vec<bool> = Vec::new();

    loop {
        let sp_start = pos;
        while pos < s.len() && s.as_bytes()[pos] == b' ' {
            pos += 1;
        }
        let spaces = pos - sp_start;
        let push_closed_gap = |rails: &mut Vec<bool>, sp: usize| {
            let count = if rails.is_empty() && sp >= 2 {
                (sp + 1) / 3
            } else if !rails.is_empty() && sp >= 5 {
                (sp - 2) / 3
            } else {
                0
            };
            rails.extend(std::iter::repeat_n(false, count));
        };

        if let Some(after_bar) = s[pos..].strip_prefix('│') {
            push_closed_gap(&mut ancestor_rails, spaces);
            ancestor_rails.push(true);
            pos += '│'.len_utf8();
            let trailing_start = pos;
            while pos < s.len() && s.as_bytes()[pos] == b' ' {
                pos += 1;
            }
            let after_spaces = pos - trailing_start;
            let rest_preview = after_bar.trim_start_matches(' ');
            if !rest_preview.starts_with('│') && match_tree_branch_token(rest_preview).is_none() {
                return Some((pos, ancestor_rails, TreeKind::RailLine, pos));
            }
            // 若紧跟的是另一层 `│` 或 `├──`/`└──`，把多出的空白组折算为闭合层
            push_closed_gap(&mut ancestor_rails, after_spaces);
            continue;
        }

        if let Some((tok_len, is_open)) = match_tree_branch_token(&s[pos..]) {
            push_closed_gap(&mut ancestor_rails, spaces);
            pos += tok_len;
            while pos < s.len() && s.as_bytes()[pos] == b' ' {
                pos += 1;
            }
            let depth = ancestor_rails.len();
            return Some((
                pos,
                ancestor_rails,
                TreeKind::Branch { depth, is_open },
                pos,
            ));
        }

        return None;
    }
}

/// 识别树形行（兼容模型习惯性把整行写成 `**├── ...**` 或 `**│  ├── ...**` 的情况）。
fn parse_tree_line(raw_line: &str) -> Option<ParsedTreeLine> {
    if let Some((pref_end, rails, kind, rest_start)) = split_tree_prefix_raw(raw_line) {
        return Some(ParsedTreeLine {
            prefix: raw_line[..pref_end].to_string(),
            rest: raw_line[rest_start..].to_string(),
            kind,
            ancestor_rails: rails,
        });
    }

    let leading_ws = raw_line.len() - raw_line.trim_start_matches(' ').len();
    let after_ws = &raw_line[leading_ws..];
    for delim in ["**", "__"] {
        if after_ws.starts_with(delim)
            && let Some((inner, close_end)) = try_parse_strong(after_ws, 0, delim)
            && let Some((pref_end, rails, kind, rest_start)) = split_tree_prefix_raw(&inner)
        {
            let prefix = format!("{}{}", &raw_line[..leading_ws], &inner[..pref_end]);
            let inner_rest = &inner[rest_start..];
            let after_strong = &after_ws[close_end..];
            let rest = if inner_rest.is_empty() {
                after_strong.trim_start().to_string()
            } else {
                format!("{delim}{inner_rest}{delim}{after_strong}")
            };
            return Some(ParsedTreeLine {
                prefix,
                rest,
                kind,
                ancestor_rails: rails,
            });
        }
    }

    None
}

fn update_tree_rails(
    tree_rails: &mut Vec<bool>,
    depth: usize,
    ancestor_rails: &[bool],
    is_open: bool,
) {
    let mut next = Vec::with_capacity(depth + 1);
    for d in 0..depth {
        let open = ancestor_rails.get(d).copied() == Some(true)
            || tree_rails.get(d).copied().unwrap_or(false);
        next.push(open);
    }
    next.push(is_open);
    *tree_rails = next;
}

fn tree_child_guide(rails: &[bool]) -> String {
    let mut s = String::with_capacity(rails.len() * 3);
    for &open in rails {
        s.push_str(if open { "│  " } else { "   " });
    }
    s
}

fn tree_branch_cont_guide(rails: &[bool], prefix: &str) -> String {
    let outer_count = rails.len().saturating_sub(1);
    let mut s = tree_child_guide(&rails[..outer_count]);
    let used = display_width(&s);
    let target = display_width(prefix);
    if target > used {
        s.push_str(&" ".repeat(target - used));
    }
    s
}

fn active_tree_blank_guide(lines: &[&str], j: usize, tree_rails: &[bool]) -> Option<String> {
    let next = lines.get(j)?;
    let next_trimmed = next.trim_start();
    if fence_opener(next_trimmed).is_some()
        || (j + 1 < lines.len() && is_table_pair(next, lines[j + 1]))
        || is_horizontal_rule(next_trimmed)
        || parse_heading_level(next_trimmed).is_some()
        || next_trimmed.starts_with("> ")
    {
        return None;
    }
    if let Some(next_tree) = parse_tree_line(next) {
        let limit = match next_tree.kind {
            TreeKind::Branch { depth, .. } => (depth + 1).min(tree_rails.len()),
            TreeKind::RailLine => tree_rails.len(),
        };
        let guide = tree_child_guide(&tree_rails[..limit]);
        return Some(guide.trim_end().to_string());
    }
    let has_open_rail = tree_rails.iter().any(|&o| o);
    if has_open_rail
        && (strip_unordered_bullet(next_trimmed).is_some()
            || parse_ordered_list(next_trimmed).is_some()
            || next.len() - next_trimmed.len() >= 2)
    {
        return Some(tree_child_guide(tree_rails).trim_end().to_string());
    }
    None
}

fn compute_key_desc_align_run(
    lines: &[&str],
    start: usize,
    tree_rails: &[bool],
    max_width: usize,
    base_style: Style,
    theme: &Theme,
    emphasis: &EmphasisConfig,
) -> (usize, Option<usize>) {
    let Some(first_raw) = lines.get(start) else {
        return (start, None);
    };
    let first_tree = parse_tree_line(first_raw);
    let first_is_rail = first_tree
        .as_ref()
        .is_some_and(|t| matches!(t.kind, TreeKind::RailLine));
    let first_indent = first_raw.len() - first_raw.trim_start().len();
    let first_rail_prefix = first_tree.as_ref().map(|t| t.prefix.as_str()).unwrap_or("");

    let mut end = start;
    let (mut min_w, mut max_w) = (usize::MAX, 0);
    while end < lines.len() {
        let line = lines[end];
        if line.trim().is_empty() {
            break;
        }
        let tree_opt = parse_tree_line(line);
        let rest_opt = match (&tree_opt, first_is_rail) {
            (Some(t), true)
                if matches!(t.kind, TreeKind::RailLine) && t.prefix == first_rail_prefix =>
            {
                strip_unordered_bullet(t.rest.trim_start())
            }
            (None, false) => {
                let tr = line.trim_start();
                if line.len() - tr.len() == first_indent {
                    strip_unordered_bullet(tr)
                } else {
                    None
                }
            }
            _ => None,
        };
        let Some(rest) = rest_opt else {
            break;
        };
        let Some((key_raw, tail_raw)) = rest.split_once(" — ") else {
            return (end + 1, None);
        };
        if tail_raw.trim().is_empty() {
            return (end + 1, None);
        }
        let key_spans = parse_inline_rich(key_raw, base_style, theme, emphasis, true);
        let kw = spans_display_width(&key_spans);
        if kw == 0 || kw > 24 {
            return (end + 1, None);
        }
        min_w = min_w.min(kw);
        max_w = max_w.max(kw);
        end += 1;
    }

    if end - start < 2 {
        return (start + 1, None);
    }
    let guide_w = if first_is_rail {
        display_width(first_rail_prefix)
    } else if !tree_rails.is_empty() {
        tree_rails.len() * 3
    } else {
        first_indent.min(8)
    };
    if max_w - min_w > 20 || guide_w + 2 + max_w + 6 > max_width {
        return (end, None);
    }
    (end, Some(max_w))
}

#[allow(clippy::too_many_arguments)]
fn render_bullet_item(
    rest: &str,
    rail_span: Option<Span<'static>>,
    pad: &str,
    align_key_width: Option<usize>,
    width: usize,
    base_style: Style,
    theme: &Theme,
    emphasis: &EmphasisConfig,
    next_link_group: &mut u32,
) -> Vec<RenderedLine> {
    let mut first_prefixes = Vec::new();
    let mut cont_prefixes = Vec::new();
    if let Some(rail) = rail_span {
        first_prefixes.push(rail.clone());
        cont_prefixes.push(rail);
    }
    first_prefixes.push(Span::styled(
        format!("{pad}• "),
        Style::default().fg(theme.text_muted),
    ));
    cont_prefixes.push(Span::raw(format!("{pad}  ")));

    let spans = if let Some(target_w) = align_key_width
        && let Some((key_raw, tail_raw)) = rest.split_once(" — ")
    {
        let mut combined = parse_inline_segments(
            key_raw,
            base_style,
            theme,
            emphasis,
            true,
            false,
            next_link_group,
        );
        let kw = rich_spans_display_width(&combined);
        let gap = target_w.saturating_sub(kw) + 1;
        combined.push(RichSpan::plain(Span::styled(
            format!("{}— ", " ".repeat(gap)),
            base_style,
        )));
        combined.extend(parse_inline_segments(
            tail_raw,
            base_style,
            theme,
            emphasis,
            false,
            false,
            next_link_group,
        ));
        combined
    } else {
        parse_inline_segments(
            rest,
            base_style,
            theme,
            emphasis,
            true,
            false,
            next_link_group,
        )
    };

    wrap_rich_spans_with_prefixes(spans, &first_prefixes, &cont_prefixes, width)
}

fn fence_opener(trimmed: &str) -> Option<char> {
    if trimmed.starts_with("```") {
        Some('`')
    } else if trimmed.starts_with("~~~") {
        Some('~')
    } else {
        None
    }
}

#[derive(Debug, Clone)]
struct Fence {
    marker: u8,
    len: usize,
    language: String,
}

impl Fence {
    fn open(trimmed: &str) -> Option<Self> {
        let marker = fence_opener(trimmed)? as u8;
        let len = trimmed.bytes().take_while(|&b| b == marker).count();
        Some(Self {
            marker,
            len,
            language: trimmed[len..].trim().to_owned(),
        })
    }

    fn header(&self, width: usize, theme: &Theme) -> Vec<RenderedLine> {
        let lang = if self.language.is_empty() {
            "code"
        } else {
            &self.language
        };
        wrap_styled_spans_rich(
            vec![Span::styled(
                format!("┌─ {lang}"),
                Style::default().fg(theme.text_dim),
            )],
            None,
            None,
            width,
        )
    }

    fn render_line(&self, line: &str, width: usize, theme: &Theme) -> (Vec<RenderedLine>, bool) {
        let trimmed = line.trim_start();
        let n = trimmed.bytes().take_while(|&b| b == self.marker).count();
        let dim = Style::default().fg(theme.text_dim);
        if n >= self.len && trimmed[n..].trim().is_empty() {
            return (
                vec![RenderedLine::hard(Line::from(Span::styled("└─", dim)))],
                true,
            );
        }
        let bar = Span::styled("│ ", dim);
        (
            wrap_styled_spans_rich(
                highlight_code_line(line, &self.language, theme),
                Some(bar.clone()),
                Some(bar),
                width,
            ),
            false,
        )
    }
}

/// Complete rows are immutable. Only the undecided Markdown block or partial code line is reparsed.
#[derive(Debug, Default, Clone)]
pub(crate) struct StreamingMarkdown {
    scanned: usize,
    line_start: usize,
    committed: usize,
    fence: Option<Fence>,
    pending_header: Option<std::ops::Range<usize>>,
    in_table: bool,
    tree: bool,
    committed_max_group: u32,
    blocks: Vec<(usize, Box<[RenderedLine]>)>,
    tail: Vec<RenderedLine>,
}

impl StreamingMarkdown {
    pub(crate) fn len(&self) -> usize {
        self.blocks.last().map_or(0, |b| b.0) + self.tail.len()
    }

    pub(crate) fn row(&self, row: usize) -> &RenderedLine {
        let i = self.blocks.partition_point(|(end, _)| *end <= row);
        let start = i.checked_sub(1).map_or(0, |j| self.blocks[j].0);
        self.blocks
            .get(i)
            .map_or_else(|| &self.tail[row - start], |(_, rows)| &rows[row - start])
    }

    pub(crate) fn update(
        &mut self,
        text: &str,
        width: usize,
        theme: &Theme,
        emphasis: &EmphasisConfig,
        thinking: bool,
    ) {
        if text.len() < self.scanned {
            *self = Self::default();
        }
        if text.len() == self.scanned {
            return;
        }
        let width = width.max(4);
        let mut rows = Vec::new();
        let mut safe = self.committed;
        let old_end = self.scanned;
        for (offset, _) in text[old_end..].match_indices('\n') {
            let end = old_end + offset;
            let start = self.line_start;
            self.line_start = end + 1;
            let line = &text[start..end];
            if let Some(fence) = &self.fence {
                let (code, closed) = fence.render_line(line, width, theme);
                rows.extend(code);
                if closed {
                    self.fence = None;
                }
                self.committed = end + 1;
                safe = self.committed;
                continue;
            }
            if self.in_table && line.contains('|') {
                continue;
            }
            self.in_table = self
                .pending_header
                .take()
                .is_some_and(|r| is_table_pair(&text[r], line));
            if self.in_table {
                self.tree = false;
                continue;
            }
            let trimmed = line.trim_start();
            if let Some(fence) = Fence::open(trimmed) {
                if self.committed < start {
                    rows.extend(render_markdown_rich(
                        &text[self.committed..start - 1],
                        width,
                        theme,
                        emphasis,
                    ));
                }
                rows.extend(fence.header(width, theme));
                self.fence = Some(fence);
                self.tree = false;
                self.committed = end + 1;
                safe = self.committed;
                continue;
            }
            self.pending_header = line.contains('|').then_some(start..end);
            let bullet = strip_unordered_bullet(trimmed).is_some();
            if line.contains(['├', '└', '│']) {
                self.tree = true;
            } else if !trimmed.is_empty()
                && !bullet
                && parse_ordered_list(trimmed).is_none()
                && line.len() - trimmed.len() < 2
            {
                self.tree = false;
            }
            // A later row can still supply a table delimiter, align a list, or continue tree rails.
            if self.pending_header.is_none() && !bullet && !self.tree {
                safe = end + 1;
            }
        }
        if self.committed < safe {
            rows.extend(render_markdown_rich(
                &text[self.committed..safe - 1],
                width,
                theme,
                emphasis,
            ));
            self.committed = safe;
        }
        let tail = &text[self.committed..];
        self.tail = match &self.fence {
            Some(fence) => fence.render_line(tail, width, theme).0,
            None => render_markdown_rich(tail, width, theme, emphasis),
        };
        if !rows.is_empty() {
            self.committed_max_group =
                shift_rendered_lines_links(&mut rows, self.committed_max_group);
        }
        let _ = shift_rendered_lines_links(&mut self.tail, self.committed_max_group);
        if thinking {
            for row in rows.iter_mut().chain(&mut self.tail) {
                for span in &mut row.line.spans {
                    span.style = span.style.fg(theme.text_dim).add_modifier(Modifier::ITALIC);
                }
                row.line
                    .spans
                    .insert(0, Span::styled("┆ ", Style::default().fg(theme.text_dim)));
                for link in &mut row.links {
                    *link = link.shifted(2);
                }
            }
        }
        if !rows.is_empty() {
            let end = self.blocks.last().map_or(0, |b| b.0) + rows.len();
            self.blocks.push((end, rows.into_boxed_slice()));
        }
        self.scanned = text.len();
    }
}

fn is_horizontal_rule(trimmed: &str) -> bool {
    let mut chars = trimmed.chars().filter(|c| !c.is_whitespace());
    let Some(first @ ('-' | '*' | '_')) = chars.next() else {
        return false;
    };
    chars.next() == Some(first) && chars.next() == Some(first) && chars.all(|c| c == first)
}

fn parse_heading_level(line: &str) -> Option<(usize, &str)> {
    let hashes = line.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes) {
        line[hashes..].strip_prefix(' ').map(|rest| (hashes, rest))
    } else {
        None
    }
}

fn parse_ordered_list(trimmed: &str) -> Option<(&str, &str)> {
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

fn is_table_pair(header: &str, delim: &str) -> bool {
    if !header.contains('|') {
        return false;
    }
    let t = delim.trim();
    if t.is_empty() || !t.contains('-') {
        return false;
    }
    let cells = split_table_row(t);
    !cells.is_empty()
        && cells.iter().all(|c| {
            let c = c.trim();
            !c.is_empty() && c.chars().all(|ch| matches!(ch, '-' | ':'))
        })
}

fn split_table_row(line: &str) -> Vec<&str> {
    let mut s = line.trim();
    if let Some(stripped) = s.strip_prefix('|') {
        s = stripped;
    }
    if let Some(stripped) = s.strip_suffix('|') {
        s = stripped;
    }
    s.split('|').map(str::trim).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ColAlign {
    Left,
    Center,
    Right,
}

fn parse_col_align(cell: &str) -> ColAlign {
    let t = cell.trim();
    let left = t.starts_with(':');
    let right = t.ends_with(':');
    match (left, right) {
        (true, true) => ColAlign::Center,
        (false, true) => ColAlign::Right,
        _ => ColAlign::Left,
    }
}

fn spans_display_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(|s| display_width(&s.content)).sum()
}

fn rich_spans_display_width(spans: &[RichSpan]) -> usize {
    spans.iter().map(|s| display_width(&s.span.content)).sum()
}

/// 按终端显示列宽裁剪 `Span` 列表，返回裁剪后的 spans 与真实显示宽度（供表格对齐与分栏 Diff 共用）。
fn clip_spans_to_width(
    spans: &[Span<'static>],
    max_w: usize,
    add_ellipsis: bool,
) -> (Vec<Span<'static>>, usize) {
    let total = spans_display_width(spans);
    if total <= max_w {
        return (spans.to_vec(), total);
    }
    let limit = if add_ellipsis && max_w >= 2 {
        max_w.saturating_sub(1)
    } else {
        max_w
    };
    let mut used = 0usize;
    let mut out = Vec::new();
    let mut last_style = Style::default();
    'outer: for sp in spans {
        last_style = sp.style;
        let mut part = String::new();
        for ch in sp.content.chars() {
            let cw = char_width(ch);
            if cw > 0 && used + cw > limit {
                if !part.is_empty() {
                    out.push(Span::styled(part, sp.style));
                }
                break 'outer;
            }
            part.push(ch);
            used += cw;
        }
        if !part.is_empty() {
            out.push(Span::styled(part, sp.style));
        }
    }
    if add_ellipsis && max_w >= 2 {
        out.push(Span::styled("…", last_style));
        used += 1;
    }
    (out, used)
}

fn clip_rich_spans_to_width(
    spans: &[RichSpan],
    max_w: usize,
    add_ellipsis: bool,
) -> (Vec<Span<'static>>, Vec<LineLink>, usize) {
    let mut links = Vec::new();
    let total = rich_spans_display_width(spans);
    if total <= max_w {
        let mut col = 0usize;
        let mut out = Vec::with_capacity(spans.len());
        for rs in spans {
            let w = display_width(&rs.span.content);
            if let Some(link) = &rs.link {
                append_line_link(&mut links, col, col + w, link);
            }
            col += w;
            out.push(rs.span.clone());
        }
        return (out, links, total);
    }
    let limit = if add_ellipsis && max_w >= 2 {
        max_w.saturating_sub(1)
    } else {
        max_w
    };
    let mut used = 0usize;
    let mut out = Vec::new();
    let mut last_style = Style::default();
    'outer: for rs in spans {
        last_style = rs.span.style;
        let start_col = used;
        let mut part = String::new();
        for ch in rs.span.content.chars() {
            let cw = char_width(ch);
            if cw > 0 && used + cw > limit {
                if !part.is_empty() {
                    if let Some(link) = &rs.link {
                        append_line_link(&mut links, start_col, used, link);
                    }
                    out.push(Span::styled(part, rs.span.style));
                }
                break 'outer;
            }
            part.push(ch);
            used += cw;
        }
        if !part.is_empty() {
            if let Some(link) = &rs.link {
                append_line_link(&mut links, start_col, used, link);
            }
            out.push(Span::styled(part, rs.span.style));
        }
    }
    if add_ellipsis && max_w >= 2 {
        out.push(Span::styled("…", last_style));
        used += 1;
    }
    (out, links, used)
}

fn parse_table_row_spans(
    cells: &[&str],
    cols: usize,
    base_style: Style,
    theme: &Theme,
    emphasis: &EmphasisConfig,
    next_link_group: &mut u32,
) -> Vec<Vec<RichSpan>> {
    (0..cols)
        .map(|i| {
            let raw = cells.get(i).copied().unwrap_or("");
            let normalized: Cow<'_, str> = if raw.contains('\t') {
                Cow::Owned(raw.replace('\t', " "))
            } else {
                Cow::Borrowed(raw)
            };
            parse_inline_segments(
                &normalized,
                base_style,
                theme,
                emphasis,
                false,
                false,
                next_link_group,
            )
        })
        .collect()
}

/// 在 `[mins[c], maxs[c]]` 区间内按 Water-filling（削峰填谷）分配总宽 `target`。
fn water_fill_clamped(mins: &[usize], maxs: &[usize], target: usize) -> Vec<usize> {
    let cols = mins.len();
    if cols == 0 {
        return Vec::new();
    }
    let min_sum: usize = mins.iter().sum();
    if target <= min_sum {
        return mins.to_vec();
    }
    let max_sum: usize = maxs.iter().sum();
    if target >= max_sum {
        return maxs.to_vec();
    }

    let mut lo = 0usize;
    let mut hi = *maxs.iter().max().unwrap_or(&0);
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        let s: usize = (0..cols).map(|c| mid.clamp(mins[c], maxs[c])).sum();
        if s <= target {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }

    let mut widths: Vec<usize> = (0..cols).map(|c| lo.clamp(mins[c], maxs[c])).collect();
    let rem = target.saturating_sub(widths.iter().sum::<usize>());
    if rem > 0 {
        // 只向 `lo + 1` 时实际可扩张的列派发余数，优先补给自然宽更大的列
        let mut candidates: Vec<usize> = (0..cols)
            .filter(|&c| widths[c] < maxs[c] && lo >= mins[c])
            .collect();
        candidates.sort_by(|&a, &b| maxs[b].cmp(&maxs[a]).then_with(|| a.cmp(&b)));
        for c in candidates.into_iter().take(rem) {
            widths[c] += 1;
        }
    }
    widths
}

/// 按 Water-filling（「保短缩长」）计算表格各列显示宽度，优先保护短列与表头完整。
fn allocate_table_col_widths(
    nat_widths: &[usize],
    header_widths: &[usize],
    avail: usize,
) -> Vec<usize> {
    let cols = nat_widths.len();
    if cols == 0 {
        return Vec::new();
    }
    let desired: Vec<usize> = nat_widths.iter().map(|&w| w.max(1)).collect();
    if desired.iter().map(|&w| w.max(3)).sum::<usize>() <= avail {
        return desired.into_iter().map(|w| w.max(3)).collect();
    }
    if desired.iter().sum::<usize>() <= avail {
        return desired;
    }

    // 短列（<= 12）全量保护；宽列按表头宽度适度保护（4..=10），避免被极端长列误伤
    const SHORT_COL_PROTECT: usize = 12;
    const HEADER_PROTECT_MAX: usize = 10;
    let floors: Vec<usize> = (0..cols)
        .map(|c| {
            if desired[c] <= SHORT_COL_PROTECT {
                desired[c]
            } else {
                header_widths[c]
                    .clamp(4, HEADER_PROTECT_MAX)
                    .min(desired[c])
            }
        })
        .collect();

    if floors.iter().sum::<usize>() <= avail {
        water_fill_clamped(&floors, &desired, avail)
    } else {
        // 极窄终端连保护底线都超出时，从保底宽度起用 water-filling 退让
        let min_bounds = vec![usize::from(avail >= cols); cols];
        water_fill_clamped(&min_bounds, &floors, avail)
    }
}

type WrappedCellLine = (Vec<Span<'static>>, Vec<LineLink>, usize);

/// 将单元格富文本折行到指定列宽；极窄列（`< 4`）安全降级为单行裁剪加省略号。
fn wrap_table_cell(cell_spans: &[RichSpan], col_w: usize) -> Vec<WrappedCellLine> {
    if col_w == 0 {
        return vec![(Vec::new(), Vec::new(), 0)];
    }
    let nat_w = rich_spans_display_width(cell_spans);
    if nat_w <= col_w {
        return vec![clip_rich_spans_to_width(cell_spans, col_w, false)];
    }
    if col_w < 4 {
        return vec![clip_rich_spans_to_width(cell_spans, col_w, true)];
    }

    let wrapped = wrap_rich_spans_with_prefixes(cell_spans.to_vec(), &[], &[], col_w);
    if wrapped.is_empty() {
        return vec![(Vec::new(), Vec::new(), 0)];
    }
    wrapped
        .into_iter()
        .map(|rl| {
            let cw = spans_display_width(&rl.line.spans);
            if cw > col_w {
                let (clipped, used) = clip_spans_to_width(&rl.line.spans, col_w, false);
                let links = rl
                    .links
                    .iter()
                    .filter_map(|l| l.clipped(used.min(u16::MAX as usize) as u16))
                    .collect();
                (clipped, links, used)
            } else {
                (rl.line.spans, rl.links, cw)
            }
        })
        .collect()
}

fn render_table_fallback_plain(
    parsed_rows: &[Vec<Vec<RichSpan>>],
    max_width: usize,
    border_style: Style,
) -> Vec<RenderedLine> {
    let mut out = Vec::new();
    for (r_idx, row_spans) in parsed_rows.iter().enumerate() {
        let mut joined = Vec::new();
        for (c_idx, cell) in row_spans.iter().enumerate() {
            if c_idx > 0 {
                joined.push(RichSpan::plain(Span::styled(" │ ", border_style)));
            }
            joined.extend(cell.iter().cloned());
        }
        if max_width < 2 {
            let (clipped, links, _) = clip_rich_spans_to_width(&joined, max_width, false);
            out.push(RenderedLine {
                line: Line::from(clipped),
                soft_wrapped: false,
                links,
            });
        } else {
            for rl in wrap_rich_spans_with_prefixes(joined, &[], &[], max_width) {
                let cw = spans_display_width(&rl.line.spans);
                if cw > max_width {
                    let (clipped, used) = clip_spans_to_width(&rl.line.spans, max_width, false);
                    let links = rl
                        .links
                        .iter()
                        .filter_map(|l| l.clipped(used.min(u16::MAX as usize) as u16))
                        .collect();
                    out.push(RenderedLine {
                        line: Line::from(clipped),
                        soft_wrapped: rl.soft_wrapped,
                        links,
                    });
                } else {
                    out.push(rl);
                }
            }
        }
        if r_idx == 0 {
            out.push(RenderedLine::hard(Line::from(Span::styled(
                "─".repeat(max_width),
                border_style,
            ))));
        }
    }
    out
}

fn render_table_block(
    rows: &[&str],
    max_width: usize,
    theme: &Theme,
    emphasis: &EmphasisConfig,
    next_link_group: &mut u32,
) -> Vec<RenderedLine> {
    let header = split_table_row(rows[0]);
    let delim = split_table_row(rows[1]);
    let cols = header.len().max(delim.len()).max(1);
    let aligns: Vec<ColAlign> = (0..cols)
        .map(|i| {
            delim
                .get(i)
                .map(|s| parse_col_align(s))
                .unwrap_or(ColAlign::Left)
        })
        .collect();

    // 先解析每一格的富文本 Span，再基于真实渲染宽度计算列宽与对齐填充，
    // 防止剥除 `` ` `` / `**` 或展开 `[[Pill]]` 后破坏右侧 `│` 边框对齐。
    let mut parsed_rows: Vec<Vec<Vec<RichSpan>>> = Vec::with_capacity(rows.len() - 1);
    let header_style = Style::default()
        .fg(theme.accent)
        .add_modifier(Modifier::BOLD);
    parsed_rows.push(parse_table_row_spans(
        &header,
        cols,
        header_style,
        theme,
        emphasis,
        next_link_group,
    ));
    let body_style = Style::default().fg(theme.text);
    for raw in &rows[2..] {
        let cells = split_table_row(raw);
        parsed_rows.push(parse_table_row_spans(
            &cells,
            cols,
            body_style,
            theme,
            emphasis,
            next_link_group,
        ));
    }

    let border_style = Style::default().fg(theme.border);
    let padded_chrome = cols * 3 + 1;
    let compact_chrome = cols + 1;
    let pad_x = if max_width >= padded_chrome + cols {
        1usize
    } else if max_width >= compact_chrome + cols {
        0usize
    } else {
        return render_table_fallback_plain(&parsed_rows, max_width, border_style);
    };

    let chrome = cols + 1 + cols * pad_x * 2;
    let avail = max_width.saturating_sub(chrome);

    let header_widths: Vec<usize> = (0..cols)
        .map(|c| rich_spans_display_width(&parsed_rows[0][c]).max(1))
        .collect();
    let mut nat_widths = vec![1usize; cols];
    for r in &parsed_rows {
        for (c, cell_spans) in r.iter().enumerate() {
            nat_widths[c] = nat_widths[c].max(rich_spans_display_width(cell_spans));
        }
    }
    let col_widths = allocate_table_col_widths(&nat_widths, &header_widths, avail);

    let make_border = |left: &str, mid: &str, right: &str| -> RenderedLine {
        let mut s = String::from(left);
        for (i, w) in col_widths.iter().enumerate() {
            if i > 0 {
                s.push_str(mid);
            }
            s.push_str(&"─".repeat(*w + pad_x * 2));
        }
        s.push_str(right);
        RenderedLine::hard(Line::from(Span::styled(s, border_style)))
    };

    let mut out = Vec::new();
    out.push(make_border("┌", "┬", "┐"));

    for (r_idx, row_spans) in parsed_rows.iter().enumerate() {
        let is_header = r_idx == 0;
        let wrapped_cells: Vec<Vec<WrappedCellLine>> = (0..cols)
            .map(|c_idx| wrap_table_cell(&row_spans[c_idx], col_widths[c_idx]))
            .collect();
        let row_height = wrapped_cells.iter().map(Vec::len).max().unwrap_or(1).max(1);

        for sub_row in 0..row_height {
            let mut spans = vec![Span::styled("│", border_style)];
            let mut row_links: Vec<LineLink> = Vec::new();
            let mut col_cursor = 1usize;
            for c_idx in 0..cols {
                let w = col_widths[c_idx];
                if let Some((cell_line_spans, cell_links, cw)) = wrapped_cells[c_idx].get(sub_row) {
                    let pad = w.saturating_sub(*cw);
                    let (left_pad, right_pad) = match aligns[c_idx] {
                        ColAlign::Left => (0, pad),
                        ColAlign::Right => (pad, 0),
                        ColAlign::Center => (pad / 2, pad - pad / 2),
                    };
                    if pad_x + left_pad > 0 {
                        spans.push(Span::raw(" ".repeat(pad_x + left_pad)));
                    }
                    let cell_col_offset =
                        (col_cursor + pad_x + left_pad).min(u16::MAX as usize) as u16;
                    for link in cell_links {
                        row_links.push(link.shifted(cell_col_offset));
                    }
                    spans.extend(cell_line_spans.iter().cloned());
                    if right_pad + pad_x > 0 {
                        spans.push(Span::raw(" ".repeat(right_pad + pad_x)));
                    }
                } else {
                    spans.push(Span::raw(" ".repeat(pad_x + w + pad_x)));
                }
                spans.push(Span::styled("│", border_style));
                col_cursor += pad_x + w + pad_x + 1;
            }
            out.push(RenderedLine {
                line: Line::from(spans),
                soft_wrapped: false,
                links: row_links,
            });
        }

        if is_header {
            out.push(make_border("├", "┼", "┤"));
        }
    }

    out.push(make_border("└", "┴", "┘"));
    out
}

fn truncate_cell(s: &str, max_w: usize) -> String {
    if display_width(s) <= max_w {
        return s.to_string();
    }
    let mut out = String::new();
    let mut w = 0usize;
    let limit = max_w.saturating_sub(1);
    for ch in s.chars() {
        let cw = char_width(ch);
        if w + cw > limit {
            out.push('…');
            return out;
        }
        out.push(ch);
        w += cw;
    }
    out
}

/// 轻量关键词/字符串/注释着色（覆盖 Rust/TS/JS/Python/Shell/JSON 常见语法）。
fn highlight_code_line(line: &str, lang: &str, theme: &Theme) -> Vec<Span<'static>> {
    let trimmed = line.trim_start();
    if trimmed.starts_with("//")
        || (trimmed.starts_with('#')
            && matches!(
                lang.to_ascii_lowercase().as_str(),
                "py" | "python" | "sh" | "bash" | "zsh" | "yaml" | "yml" | "toml" | ""
            ))
    {
        return vec![Span::styled(
            line.to_string(),
            Style::default().fg(theme.syntax_comment),
        )];
    }

    let mut spans = Vec::new();
    let bytes = line.as_bytes();
    let mut i = 0usize;
    let mut plain_start = 0usize;
    let base_style = Style::default().fg(theme.code_fg);

    while i < bytes.len() {
        let b = bytes[i];
        // 行尾注释
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            if i > plain_start {
                spans.push(Span::styled(line[plain_start..i].to_string(), base_style));
            }
            spans.push(Span::styled(
                line[i..].to_string(),
                Style::default().fg(theme.syntax_comment),
            ));
            return spans;
        }
        // 字符串字面量
        if b == b'"' || b == b'\'' {
            if i > plain_start {
                spans.push(Span::styled(line[plain_start..i].to_string(), base_style));
            }
            let quote = b;
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            spans.push(Span::styled(
                line[start..i].to_string(),
                Style::default().fg(theme.syntax_string),
            ));
            plain_start = i;
            continue;
        }
        // 标识符 / 关键词 / 数字
        if b.is_ascii_alphanumeric() || b == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let token = &line[start..i];
            let token_color = if token.bytes().all(|c| c.is_ascii_digit() || c == b'_') {
                Some(theme.syntax_number)
            } else if is_code_keyword(token) {
                Some(theme.syntax_keyword)
            } else if token.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
                Some(theme.syntax_type)
            } else {
                None
            };
            if let Some(color) = token_color {
                if start > plain_start {
                    spans.push(Span::styled(
                        line[plain_start..start].to_string(),
                        base_style,
                    ));
                }
                spans.push(Span::styled(token.to_string(), Style::default().fg(color)));
                plain_start = i;
            }
            continue;
        }
        // UTF-8 多字节字符安全步进
        let ch_len = line[i..].chars().next().map(char::len_utf8).unwrap_or(1);
        i += ch_len;
    }

    if plain_start < line.len() {
        spans.push(Span::styled(line[plain_start..].to_string(), base_style));
    }
    if spans.is_empty() {
        spans.push(Span::styled(String::new(), base_style));
    }
    spans
}

fn is_code_keyword(token: &str) -> bool {
    matches!(
        token,
        "fn" | "let"
            | "mut"
            | "pub"
            | "struct"
            | "enum"
            | "impl"
            | "trait"
            | "for"
            | "in"
            | "while"
            | "loop"
            | "match"
            | "if"
            | "else"
            | "return"
            | "async"
            | "await"
            | "use"
            | "mod"
            | "crate"
            | "self"
            | "Self"
            | "const"
            | "type"
            | "where"
            | "true"
            | "false"
            | "None"
            | "Some"
            | "Ok"
            | "Err"
            | "function"
            | "import"
            | "export"
            | "from"
            | "def"
            | "class"
    )
}

/// 判断字符是否属于“无空格分隔的东亚文字”（用于 CJK 加粗闭合修正，对齐 `dsh-TUI` `cjk-emphasis.ts`）。
fn is_cjk_char(ch: char) -> bool {
    let cp = ch as u32;
    (0x3040..=0x30FF).contains(&cp)
        || (0x3400..=0x4DBF).contains(&cp)
        || (0x4E00..=0x9FFF).contains(&cp)
        || (0xAC00..=0xD7AF).contains(&cp)
        || (0xFF00..=0xFFEF).contains(&cp)
}

fn is_unicode_punct(ch: char) -> bool {
    ch.is_ascii_punctuation()
        || matches!(
            ch,
            '，' | '。'
                | '：'
                | '；'
                | '！'
                | '？'
                | '（'
                | '）'
                | '【'
                | '】'
                | '《'
                | '》'
                | '「'
                | '」'
                | '『'
                | '』'
                | '〔'
                | '〕'
                | '〈'
                | '〉'
                | '“'
                | '”'
                | '‘'
                | '’'
                | '、'
                | '…'
                | '—'
                | '–'
                | '～'
                | '·'
                | '・'
                | '°'
                | '％'
                | '￥'
        )
}

/// 匹配 `**...**` 或 `__...__`，跳过内部平衡反引号代码，并包含针对 `**证据与影响：**源码中` 的 CJK 标点闭合修正。
fn try_parse_strong(line: &str, byte_idx: usize, delim: &str) -> Option<(String, usize)> {
    let rest = line.get(byte_idx..)?.strip_prefix(delim)?;
    if rest.is_empty() || rest.starts_with(char::is_whitespace) || rest.starts_with(delim) {
        return None;
    }
    let delim_ch = delim.chars().next()?;
    let mut pos = 0usize;
    while pos < rest.len() {
        let tail = &rest[pos..];
        if tail.starts_with('\n') {
            return None;
        }
        if tail.starts_with('`') {
            if let Some((_, next_rel)) = try_parse_inline_code(rest, pos) {
                pos = next_rel;
                continue;
            }
            pos += 1;
            continue;
        }
        if tail.starts_with(delim) {
            let abs_end = pos;
            let inner = &rest[..abs_end];
            if inner.is_empty() {
                return None;
            }
            let prev_ch = inner.chars().next_back()?;
            let after = &rest[abs_end + delim.len()..];
            let next_ch = after.chars().next();
            if next_ch == Some(delim_ch) && inner.starts_with(delim_ch) {
                pos += 1;
                continue;
            }

            let valid_standard = !prev_ch.is_whitespace()
                && (!is_unicode_punct(prev_ch)
                    || next_ch.is_none_or(|c| c.is_whitespace() || is_unicode_punct(c)));
            let valid_cjk_adjacent = is_unicode_punct(prev_ch) && next_ch.is_some_and(is_cjk_char);

            if valid_standard || valid_cjk_adjacent {
                let next_byte = byte_idx + delim.len() + abs_end + delim.len();
                return Some((inner.to_string(), next_byte));
            }
            pos += delim.len();
            continue;
        }
        let ch_len = tail.chars().next().map(char::len_utf8).unwrap_or(1);
        pos += ch_len;
    }
    None
}

/// 匹配轻量行内斜体 `*...*`（排除 `**`、`crates/*/src` 与 `2 * 3` 等非强调星号）。
fn try_parse_italic(line: &str, byte_idx: usize) -> Option<(String, usize)> {
    let rest = line.get(byte_idx..)?.strip_prefix('*')?;
    if rest.is_empty() || rest.starts_with('*') || rest.starts_with(char::is_whitespace) {
        return None;
    }
    if byte_idx > 0
        && line[..byte_idx]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_alphanumeric())
    {
        return None;
    }
    let mut pos = 0usize;
    while pos < rest.len() {
        let tail = &rest[pos..];
        if tail.starts_with('\n') {
            return None;
        }
        if tail.starts_with('`') {
            if let Some((_, next_rel)) = try_parse_inline_code(rest, pos) {
                pos = next_rel;
                continue;
            }
            pos += 1;
            continue;
        }
        if tail.starts_with("**") {
            pos += 2;
            continue;
        }
        if tail.starts_with('*') {
            let inner = &rest[..pos];
            if inner.is_empty() {
                return None;
            }
            let prev_ch = inner.chars().next_back()?;
            let next_ch = rest[pos + 1..].chars().next();
            if !prev_ch.is_whitespace() && !next_ch.is_some_and(|c| c.is_ascii_alphanumeric()) {
                return Some((inner.to_string(), byte_idx + 1 + pos + 1));
            }
            pos += 1;
            continue;
        }
        let ch_len = tail.chars().next().map(char::len_utf8).unwrap_or(1);
        pos += ch_len;
    }
    None
}

fn try_parse_inline_code(line: &str, byte_idx: usize) -> Option<(&str, usize)> {
    let rest = line.get(byte_idx..)?;
    if !rest.starts_with('`') {
        return None;
    }
    let ticks = rest.bytes().take_while(|&b| b == b'`').count();
    let body = &rest[ticks..];
    let fence = "`".repeat(ticks);
    let mut pos = 0usize;
    while let Some(rel) = body[pos..].find(&fence) {
        let abs = pos + rel;
        let after = &body[abs + ticks..];
        if !after.starts_with('`') {
            let inner = body[..abs].trim();
            return Some((inner, byte_idx + ticks + abs + ticks));
        }
        pos = abs + ticks;
    }
    None
}

fn try_parse_pill(line: &str, byte_idx: usize) -> Option<(&str, usize)> {
    let rest = line.get(byte_idx..)?.strip_prefix("[[")?;
    let rel_end = rest.find("]]")?;
    let inner = &rest[..rel_end];
    if inner.is_empty() || inner.contains('[') || inner.contains(']') || inner.chars().count() > 32
    {
        return None;
    }
    Some((inner, byte_idx + 2 + rel_end + 2))
}

fn skip_optional_link_title_to_close_paren(after_dest: &str) -> Option<usize> {
    let bytes = after_dest.as_bytes();
    let mut pos = 0usize;
    while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t') {
        pos += 1;
    }
    if pos < bytes.len() && bytes[pos] == b')' {
        return Some(pos);
    }
    if pos < bytes.len() && matches!(bytes[pos], b'"' | b'\'') {
        let quote = bytes[pos];
        pos += 1;
        while pos < bytes.len() {
            let b = bytes[pos];
            if b == b'\n' {
                return None;
            }
            if b == b'\\' && pos + 1 < bytes.len() {
                pos += 2;
                continue;
            }
            if b == quote {
                pos += 1;
                while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t') {
                    pos += 1;
                }
                if pos < bytes.len() && bytes[pos] == b')' {
                    return Some(pos);
                }
                return None;
            }
            pos += 1;
        }
    }
    None
}

fn try_parse_link(line: &str, byte_idx: usize) -> Option<(&str, &str, usize)> {
    let rest = line.get(byte_idx..)?.strip_prefix('[')?;
    if rest.starts_with('[') {
        return None;
    }

    // 扫描 label：支持内部行内代码、转义字符与平衡方括号。
    let mut pos = 0usize;
    let mut bracket_depth = 0usize;
    let mut close_bracket = None;
    while pos < rest.len() {
        let tail = &rest[pos..];
        if tail.starts_with('\n') {
            return None;
        }
        if tail.starts_with('\\') && tail.len() >= 2 {
            let next_len = tail[1..].chars().next().map(char::len_utf8).unwrap_or(1);
            pos += 1 + next_len;
            continue;
        }
        if tail.starts_with('`') {
            if let Some((_, next_rel)) = try_parse_inline_code(rest, pos) {
                pos = next_rel;
                continue;
            }
            pos += 1;
            continue;
        }
        if tail.starts_with('[') {
            bracket_depth += 1;
            pos += 1;
            continue;
        }
        if tail.starts_with(']') {
            if bracket_depth == 0 {
                close_bracket = Some(pos);
                break;
            }
            bracket_depth -= 1;
            pos += 1;
            continue;
        }
        pos += tail.chars().next().map(char::len_utf8).unwrap_or(1);
    }

    let close_bracket = close_bracket?;
    let label = &rest[..close_bracket];
    if label.is_empty() {
        return None;
    }
    let after_open = rest.get(close_bracket + 1..)?.strip_prefix('(')?;
    let leading_ws = after_open
        .bytes()
        .take_while(|b| matches!(b, b' ' | b'\t'))
        .count();
    let dest_area = &after_open[leading_ws..];

    if let Some(angle_rest) = dest_area.strip_prefix('<') {
        let end_angle = angle_rest.find('>')?;
        let url = &angle_rest[..end_angle];
        if url.is_empty() || url.contains('\n') || url.contains('<') {
            return None;
        }
        let after_angle = &angle_rest[end_angle + 1..];
        let close_paren_rel = skip_optional_link_title_to_close_paren(after_angle)?;
        let consumed = 1 + close_bracket + 2 + leading_ws + 1 + end_angle + 1 + close_paren_rel + 1;
        return Some((label, url, byte_idx + consumed));
    }

    let mut dpos = 0usize;
    let mut paren_depth = 0usize;
    let mut dest_end = None;
    let mut close_paren_abs = None;
    while dpos < dest_area.len() {
        let b = dest_area.as_bytes()[dpos];
        if b == b'\n' {
            return None;
        }
        if b == b'(' {
            paren_depth += 1;
            dpos += 1;
            continue;
        }
        if b == b')' {
            if paren_depth == 0 {
                dest_end = Some(dpos);
                close_paren_abs = Some(dpos);
                break;
            }
            paren_depth -= 1;
            dpos += 1;
            continue;
        }
        if matches!(b, b' ' | b'\t') {
            dest_end = Some(dpos);
            let close_rel = skip_optional_link_title_to_close_paren(&dest_area[dpos..])?;
            close_paren_abs = Some(dpos + close_rel);
            break;
        }
        dpos += dest_area[dpos..]
            .chars()
            .next()
            .map(char::len_utf8)
            .unwrap_or(1);
    }

    let dest_end = dest_end?;
    let close_paren_abs = close_paren_abs?;
    let url = &dest_area[..dest_end];
    if url.is_empty() {
        return None;
    }
    let consumed = 1 + close_bracket + 2 + leading_ws + close_paren_abs + 1;
    Some((label, url, byte_idx + consumed))
}

fn try_parse_angle_autolink(line: &str, byte_idx: usize) -> Option<(&str, usize)> {
    let rest = line.get(byte_idx..)?.strip_prefix('<')?;
    let end = rest.find('>')?;
    let inner = &rest[..end];
    if inner.is_empty() || inner.contains('<') || inner.chars().any(char::is_whitespace) {
        return None;
    }
    sanitize_link_url(inner)?;
    Some((inner, byte_idx + 1 + end + 1))
}

fn try_parse_bare_url(line: &str, byte_idx: usize) -> Option<(&str, usize)> {
    let rest = line.get(byte_idx..)?;
    let has_scheme = rest
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("http://"))
        || rest
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("https://"));
    if !has_scheme {
        return None;
    }
    if byte_idx > 0
        && line[..byte_idx]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return None;
    }
    let end = find_bare_url_end(rest);
    if end == 0 {
        return None;
    }
    let cand = &rest[..end];
    sanitize_link_url(cand)?;
    Some((cand, byte_idx + end))
}

#[allow(clippy::too_many_arguments)]
fn render_link_rich_spans(
    label: &str,
    raw_url: &str,
    base: Style,
    theme: &Theme,
    emphasis: &EmphasisConfig,
    next_link_group: &mut u32,
) -> Option<Vec<RichSpan>> {
    let clean_url = sanitize_link_url(raw_url)?;
    *next_link_group = next_link_group.saturating_add(1);
    let meta = LinkMeta {
        url: Arc::from(clean_url),
        group_id: *next_link_group,
    };
    let link_style = base.fg(theme.link).add_modifier(Modifier::UNDERLINED);
    let mut inner = parse_inline_segments(
        label,
        link_style,
        theme,
        emphasis,
        false,
        true,
        next_link_group,
    );
    for rs in &mut inner {
        rs.span.style = rs.span.style.add_modifier(Modifier::UNDERLINED);
        rs.link = Some(meta.clone());
    }
    Some(inner)
}

fn make_direct_link_span(
    display: &str,
    raw_url: &str,
    base: Style,
    theme: &Theme,
    next_link_group: &mut u32,
) -> Option<RichSpan> {
    let clean_url = sanitize_link_url(raw_url)?;
    *next_link_group = next_link_group.saturating_add(1);
    let meta = LinkMeta {
        url: Arc::from(clean_url),
        group_id: *next_link_group,
    };
    let link_style = base.fg(theme.link).add_modifier(Modifier::UNDERLINED);
    Some(RichSpan::linked(
        Span::styled(display.to_string(), link_style),
        meta,
    ))
}

/// 富文本行内解析：支持反引号代码、CJK 修正粗体、`[[Pill]]`、动作引导词图标、`✓/✗/→/├──` 着色与超链接。
pub fn parse_inline_rich(
    line: &str,
    base: Style,
    theme: &Theme,
    emphasis: &EmphasisConfig,
    allow_lead_label_icon: bool,
) -> Vec<Span<'static>> {
    let mut next_group = 0u32;
    parse_inline_segments(
        line,
        base,
        theme,
        emphasis,
        allow_lead_label_icon,
        false,
        &mut next_group,
    )
    .into_iter()
    .map(|rs| rs.span)
    .collect()
}

/// 解析单行富文本并按列宽折行，保留所有链接元数据与软换行标志（供 Notice 等单行富文本调用）。
#[allow(clippy::too_many_arguments)]
pub fn render_inline_line_rich(
    line: &str,
    base: Style,
    prefix_first: Option<Span<'static>>,
    prefix_cont: Option<Span<'static>>,
    max_width: usize,
    theme: &Theme,
    emphasis: &EmphasisConfig,
    allow_lead_label_icon: bool,
) -> Vec<RenderedLine> {
    let mut next_group = 0u32;
    let spans = parse_inline_segments(
        line,
        base,
        theme,
        emphasis,
        allow_lead_label_icon,
        false,
        &mut next_group,
    );
    wrap_rich_spans_with_prefixes(
        spans,
        prefix_first.as_slice(),
        prefix_cont.as_slice(),
        max_width,
    )
}

/// 在已着色的纯文本 `Span` 列表（例如用户输入行）中识别裸 URL 并按列宽折行，保留链接可点击能力。
pub fn wrap_spans_with_bare_links(
    spans: Vec<Span<'static>>,
    prefix_first: Option<Span<'static>>,
    prefix_cont: Option<Span<'static>>,
    max_width: usize,
    theme: &Theme,
) -> Vec<RenderedLine> {
    let mut rich = Vec::with_capacity(spans.len());
    let mut next_group = 0u32;

    for sp in spans {
        let text = sp.content.as_ref();
        if !text.contains("://") {
            rich.push(RichSpan::plain(sp));
            continue;
        }
        let style = sp.style;
        let mut pos = 0usize;
        let mut plain_start = 0usize;
        while pos < text.len() {
            if let Some((url, next_byte)) = try_parse_bare_url(text, pos)
                && let Some(link_span) =
                    make_direct_link_span(url, url, style, theme, &mut next_group)
            {
                if pos > plain_start {
                    rich.push(RichSpan::plain(Span::styled(
                        text[plain_start..pos].to_string(),
                        style,
                    )));
                }
                rich.push(link_span);
                pos = next_byte;
                plain_start = pos;
                continue;
            }
            pos += text[pos..].chars().next().map(char::len_utf8).unwrap_or(1);
        }
        if plain_start < text.len() {
            rich.push(RichSpan::plain(Span::styled(
                text[plain_start..].to_string(),
                style,
            )));
        }
    }

    wrap_rich_spans_with_prefixes(
        rich,
        prefix_first.as_slice(),
        prefix_cont.as_slice(),
        max_width,
    )
}

#[allow(clippy::too_many_arguments)]
fn parse_inline_segments(
    line: &str,
    base: Style,
    theme: &Theme,
    emphasis: &EmphasisConfig,
    allow_lead_label_icon: bool,
    in_link: bool,
    next_link_group: &mut u32,
) -> Vec<RichSpan> {
    let mut spans = Vec::new();
    let mut buf = String::new();
    let chars: Vec<(usize, char)> = line.char_indices().collect();
    let mut i = 0usize;
    let mut is_line_lead = allow_lead_label_icon;

    let flush_buf = |buf: &mut String, spans: &mut Vec<RichSpan>| {
        if !buf.is_empty() {
            spans.push(RichSpan::plain(Span::styled(std::mem::take(buf), base)));
        }
    };

    while i < chars.len() {
        let (byte_idx, ch) = chars[i];

        // 1. 转义字符（\* \[ 等）
        if ch == '\\'
            && let Some(&(_, next_ch)) = chars.get(i + 1)
            && matches!(next_ch, '*' | '_' | '[' | ']' | '`' | '\\')
        {
            buf.push(next_ch);
            i += 2;
            is_line_lead = false;
            continue;
        }

        // 2. 行内代码
        if let Some((code, next_byte)) = try_parse_inline_code(line, byte_idx) {
            flush_buf(&mut buf, &mut spans);
            let mut code_style = Style::default().fg(theme.code_fg).bg(theme.code_bg);
            if in_link {
                code_style = code_style.fg(theme.link).add_modifier(Modifier::UNDERLINED);
            }
            spans.push(RichSpan::plain(Span::styled(code.to_string(), code_style)));
            while i < chars.len() && chars[i].0 < next_byte {
                i += 1;
            }
            is_line_lead = false;
            continue;
        }

        // 3. pi-emphasis 状态胶囊 [[Word]]
        if let Some((pill_label, next_byte)) = try_parse_pill(line, byte_idx) {
            flush_buf(&mut buf, &mut spans);
            spans.extend(
                render_pill_spans(pill_label, theme, emphasis)
                    .into_iter()
                    .map(RichSpan::plain),
            );
            while i < chars.len() && chars[i].0 < next_byte {
                i += 1;
            }
            is_line_lead = false;
            continue;
        }

        // 4. 粗体（含 CJK 邻接修正、同词胶囊去重、内部 `code`/`[[Pill]]`/链接、行首标签与行动引导词图标）
        if let Some((inner, next_byte)) = try_parse_strong(line, byte_idx, "**")
            .or_else(|| try_parse_strong(line, byte_idx, "__"))
        {
            flush_buf(&mut buf, &mut spans);
            // 若紧跟同词 `[[Pill]]`（例如 `**Investigate** [[Investigate]]`），跳过冗余粗体避免双份图标/标签
            if !in_link && !inner.contains("[[") && !inner.contains('`') {
                let after_ws = skip_ascii_spaces(line, next_byte);
                if let Some((pill_label, _)) = try_parse_pill(line, after_ws)
                    && pill_matches_label(pill_label, &inner)
                {
                    while i < chars.len() && chars[i].0 < after_ws {
                        i += 1;
                    }
                    continue;
                }
            }

            let preserve_base_color = in_link || base.add_modifier.contains(Modifier::BOLD);
            let strong_style = base.add_modifier(Modifier::BOLD);
            spans.extend(render_strong_inner_spans(
                &inner,
                strong_style,
                preserve_base_color,
                theme,
                emphasis,
                is_line_lead,
                in_link,
                next_link_group,
            ));
            while i < chars.len() && chars[i].0 < next_byte {
                i += 1;
            }
            is_line_lead = false;
            continue;
        }

        // 4.5 行内斜体 `*...*`
        if let Some((inner, next_byte)) = try_parse_italic(line, byte_idx) {
            flush_buf(&mut buf, &mut spans);
            let italic_style = base.add_modifier(Modifier::ITALIC);
            let inner_spans = parse_inline_segments(
                &inner,
                italic_style,
                theme,
                emphasis,
                false,
                in_link,
                next_link_group,
            );
            spans.extend(inner_spans);
            while i < chars.len() && chars[i].0 < next_byte {
                i += 1;
            }
            is_line_lead = false;
            continue;
        }

        // 5. Markdown 链接 [label](url)、尖括号自动链接 <url> 与裸 URL
        if !in_link {
            if let Some((label, url, next_byte)) = try_parse_link(line, byte_idx)
                && let Some(link_spans) =
                    render_link_rich_spans(label, url, base, theme, emphasis, next_link_group)
            {
                flush_buf(&mut buf, &mut spans);
                spans.extend(link_spans);
                while i < chars.len() && chars[i].0 < next_byte {
                    i += 1;
                }
                is_line_lead = false;
                continue;
            }
            if ch == '<'
                && let Some((url, next_byte)) = try_parse_angle_autolink(line, byte_idx)
                && let Some(link_span) =
                    make_direct_link_span(url, url, base, theme, next_link_group)
            {
                flush_buf(&mut buf, &mut spans);
                spans.push(link_span);
                while i < chars.len() && chars[i].0 < next_byte {
                    i += 1;
                }
                is_line_lead = false;
                continue;
            }
            if matches!(ch, 'h' | 'H')
                && let Some((url, next_byte)) = try_parse_bare_url(line, byte_idx)
                && let Some(link_span) =
                    make_direct_link_span(url, url, base, theme, next_link_group)
            {
                flush_buf(&mut buf, &mut spans);
                spans.push(link_span);
                while i < chars.len() && chars[i].0 < next_byte {
                    i += 1;
                }
                is_line_lead = false;
                continue;
            }
        }

        // 6. 树线连接符 ├── / └── / ├─ / └─ 降暗（排除表格框线续接符，必须位于字符索引）
        if emphasis.enabled
            && !in_link
            && let Some((tok_len, _)) = match_tree_branch_token(&line[byte_idx..])
        {
            flush_buf(&mut buf, &mut spans);
            let connector = &line[byte_idx..byte_idx + tok_len];
            let char_count = connector.chars().count();
            spans.push(RichSpan::plain(Span::styled(
                connector.to_string(),
                Style::default().fg(theme.text_dim),
            )));
            i += char_count;
            continue;
        }

        // 7. ✓ / ✗ / → 语义着色
        if emphasis.enabled && !in_link && matches!(ch, '✓' | '✔' | '✗' | '✘' | '→') {
            flush_buf(&mut buf, &mut spans);
            let col = match ch {
                '✓' | '✔' => theme.success,
                '✗' | '✘' => theme.error,
                _ => theme.accent,
            };
            spans.push(RichSpan::plain(Span::styled(
                ch.to_string(),
                Style::default().fg(col),
            )));
            i += 1;
            is_line_lead = false;
            continue;
        }

        if !ch.is_whitespace() {
            is_line_lead = false;
        }
        buf.push(ch);
        i += 1;
    }

    flush_buf(&mut buf, &mut spans);
    if spans.is_empty() {
        spans.push(RichSpan::plain(Span::styled(String::new(), base)));
    }
    spans
}

fn push_strong_segment(
    out: &mut Vec<RichSpan>,
    seg: &str,
    strong_style: Style,
    preserve_base_color: bool,
    theme: &Theme,
    emphasis: &EmphasisConfig,
    lead: bool,
) {
    let dim_style = Style::default().fg(theme.text_dim);
    let body = if lead && let Some((pref_end, _, _, rest_start)) = split_tree_prefix_raw(seg) {
        out.push(RichSpan::plain(Span::styled(
            seg[..pref_end].to_string(),
            dim_style,
        )));
        &seg[rest_start..]
    } else {
        seg
    };
    if body.is_empty() {
        return;
    }
    let decorated = if lead {
        decorate_label_with_icon(body, emphasis)
    } else {
        decorate_action_lead_in(body, emphasis)
    };
    let span_style = if !preserve_base_color && emphasis.enabled && decorated != body {
        strong_style.fg(theme.accent)
    } else {
        strong_style
    };
    out.push(RichSpan::plain(Span::styled(decorated, span_style)));
}

/// 渲染粗体内部文本：支持内联代码 `` `code` ``、嵌套胶囊 `**[[Passed]]**`、嵌套链接 `**[label](url)**`、自动链接、树线前缀或混排。
#[allow(clippy::too_many_arguments)]
fn render_strong_inner_spans(
    inner: &str,
    strong_style: Style,
    preserve_base_color: bool,
    theme: &Theme,
    emphasis: &EmphasisConfig,
    is_line_lead: bool,
    in_link: bool,
    next_link_group: &mut u32,
) -> Vec<RichSpan> {
    let has_nested_syntax = inner.contains("[[")
        || inner.contains('`')
        || (!in_link
            && (inner.contains("](") || inner.contains("://") || inner.contains("mailto:")));
    if !has_nested_syntax {
        let mut out = Vec::new();
        push_strong_segment(
            &mut out,
            inner,
            strong_style,
            preserve_base_color,
            theme,
            emphasis,
            is_line_lead,
        );
        if out.is_empty() {
            out.push(RichSpan::plain(Span::styled(String::new(), strong_style)));
        }
        return out;
    }

    let mut out = Vec::new();
    let mut pos = 0usize;
    let mut text_start = 0usize;
    let mut lead = is_line_lead;
    let flush_seg = |out: &mut Vec<RichSpan>, seg: &str, lead_flag: &mut bool| {
        if !seg.is_empty() {
            push_strong_segment(
                out,
                seg,
                strong_style,
                preserve_base_color,
                theme,
                emphasis,
                *lead_flag,
            );
            *lead_flag = false;
        }
    };

    while pos < inner.len() {
        let tail = &inner[pos..];
        if tail.starts_with('`')
            && let Some((code, next_byte)) = try_parse_inline_code(inner, pos)
        {
            flush_seg(&mut out, &inner[text_start..pos], &mut lead);
            let mut code_style = Style::default()
                .fg(theme.code_fg)
                .bg(theme.code_bg)
                .add_modifier(Modifier::BOLD);
            if in_link {
                code_style = code_style.fg(theme.link).add_modifier(Modifier::UNDERLINED);
            }
            out.push(RichSpan::plain(Span::styled(code.to_string(), code_style)));
            lead = false;
            pos = next_byte;
            text_start = pos;
            continue;
        }
        if tail.starts_with("[[")
            && let Some((pill_label, next_byte)) = try_parse_pill(inner, pos)
        {
            flush_seg(&mut out, &inner[text_start..pos], &mut lead);
            out.extend(
                render_pill_spans(pill_label, theme, emphasis)
                    .into_iter()
                    .map(RichSpan::plain),
            );
            lead = false;
            pos = next_byte;
            text_start = pos;
            continue;
        }
        if !in_link {
            if tail.starts_with('[')
                && let Some((label, url, next_byte)) = try_parse_link(inner, pos)
                && let Some(link_spans) = render_link_rich_spans(
                    label,
                    url,
                    strong_style,
                    theme,
                    emphasis,
                    next_link_group,
                )
            {
                flush_seg(&mut out, &inner[text_start..pos], &mut lead);
                out.extend(link_spans);
                lead = false;
                pos = next_byte;
                text_start = pos;
                continue;
            }
            if tail.starts_with('<')
                && let Some((url, next_byte)) = try_parse_angle_autolink(inner, pos)
                && let Some(link_span) =
                    make_direct_link_span(url, url, strong_style, theme, next_link_group)
            {
                flush_seg(&mut out, &inner[text_start..pos], &mut lead);
                out.push(link_span);
                lead = false;
                pos = next_byte;
                text_start = pos;
                continue;
            }
            if tail.starts_with(['h', 'H'])
                && let Some((url, next_byte)) = try_parse_bare_url(inner, pos)
                && let Some(link_span) =
                    make_direct_link_span(url, url, strong_style, theme, next_link_group)
            {
                flush_seg(&mut out, &inner[text_start..pos], &mut lead);
                out.push(link_span);
                lead = false;
                pos = next_byte;
                text_start = pos;
                continue;
            }
        }
        let ch_len = tail.chars().next().map(char::len_utf8).unwrap_or(1);
        pos += ch_len;
    }
    flush_seg(&mut out, &inner[text_start..], &mut lead);

    if out.is_empty() {
        out.push(RichSpan::plain(Span::styled(
            inner.to_string(),
            strong_style,
        )));
    }
    out
}

/// 兼容旧签名的折行封装。
pub fn wrap_styled_spans(
    spans: Vec<Span<'static>>,
    prefix_first: Option<Span<'static>>,
    prefix_cont: Option<Span<'static>>,
    max_width: usize,
) -> Vec<Line<'static>> {
    wrap_styled_spans_rich(spans, prefix_first, prefix_cont, max_width)
        .into_iter()
        .map(|r| r.line)
        .collect()
}

/// 按终端显示列宽对富文本 `Span` 折行，并准确记录每一行是否为软换行续行。
pub fn wrap_styled_spans_rich(
    spans: Vec<Span<'static>>,
    prefix_first: Option<Span<'static>>,
    prefix_cont: Option<Span<'static>>,
    max_width: usize,
) -> Vec<RenderedLine> {
    wrap_styled_spans_with_prefixes(
        spans,
        prefix_first.as_slice(),
        prefix_cont.as_slice(),
        max_width,
    )
}

fn is_kinsoku_no_line_start(ch: char) -> bool {
    matches!(
        ch,
        '。' | '，'
            | '、'
            | '；'
            | '：'
            | '！'
            | '？'
            | '）'
            | '】'
            | '》'
            | '」'
            | '』'
            | '”'
            | '’'
            | '…'
            | '—'
            | '–'
            | '～'
            | '·'
            | '・'
            | '％'
            | '°'
            | '.'
            | ','
            | ';'
            | ':'
            | '!'
            | '?'
            | ')'
            | ']'
            | '}'
    )
}

fn is_kinsoku_no_line_end(ch: char) -> bool {
    matches!(
        ch,
        '（' | '【' | '《' | '「' | '『' | '“' | '‘' | '(' | '[' | '{'
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TokenKind {
    Space,
    Open,
    Close,
    Atom,
}

struct WrapItem {
    pieces: std::ops::Range<usize>,
    width: usize,
    kind: TokenKind,
}

type Piece<'a> = (&'a str, Style, Option<&'a LinkMeta>);

fn wrap_items<'a>(spans: &'a [RichSpan], avail_w: usize) -> (Vec<Piece<'a>>, Vec<WrapItem>) {
    let mut pieces = Vec::new();
    let mut items: Vec<WrapItem> = Vec::new();
    let mut emit = |kind, range: std::ops::Range<usize>, width| {
        if let Some(prev) = items.last_mut() {
            // Opening punctuation binds to the next atom. Closing punctuation binds backwards.
            if (prev.kind == TokenKind::Open && kind != TokenKind::Space)
                || (kind == TokenKind::Close
                    && prev.kind != TokenKind::Space
                    && prev.width + width <= avail_w)
            {
                prev.pieces.end = range.end;
                prev.width += width;
                if kind != TokenKind::Open {
                    prev.kind = TokenKind::Atom;
                }
                return;
            }
            if prev.kind == TokenKind::Open {
                prev.kind = TokenKind::Atom;
            }
        }
        items.push(WrapItem {
            pieces: range,
            width,
            kind,
        });
    };
    let mut seen_non_space = false;
    let mut i = 0;
    while i < spans.len() {
        let rs = &spans[i];
        let text = rs.span.content.as_ref();
        let start_piece = pieces.len();
        if text == "\u{e0b6}"
            && let Some(end) =
                (i + 1..spans.len().min(i + 5)).find(|&j| spans[j].span.content == "\u{e0b4}")
        {
            let mut width = 0;
            for sp in &spans[i..=end] {
                pieces.push((sp.span.content.as_ref(), sp.span.style, sp.link.as_ref()));
                width += display_width(&sp.span.content);
            }
            emit(TokenKind::Atom, start_piece..pieces.len(), width);
            seen_non_space = true;
            i = end + 1;
            continue;
        }
        i += 1;
        if rs.span.style.bg.is_some_and(|c| c != Color::Reset)
            && !text.starts_with(' ')
            && !text.contains('\t')
        {
            let width = display_width(text);
            if (1..=avail_w.min(28)).contains(&width) {
                pieces.push((text, rs.span.style, rs.link.as_ref()));
                emit(TokenKind::Atom, start_piece..pieces.len(), width);
                seen_non_space = true;
                continue;
            }
        }
        let mut chars = text.char_indices().peekable();
        while let Some((start, ch)) = chars.next() {
            let mut width = char_width(ch);
            let kind = if ch == ' ' {
                while chars.next_if(|&(_, c)| c == ' ').is_some() {
                    width += 1;
                }
                if seen_non_space {
                    TokenKind::Space
                } else {
                    TokenKind::Atom
                }
            } else {
                seen_non_space = true;
                if is_kinsoku_no_line_end(ch) {
                    TokenKind::Open
                } else if is_kinsoku_no_line_start(ch) {
                    TokenKind::Close
                } else {
                    if !is_cjk_char(ch) && width < 2 {
                        while let Some((_, c)) = chars.next_if(|&(_, c)| c != ' ' && c.is_ascii()) {
                            width += char_width(c);
                        }
                    }
                    TokenKind::Atom
                }
            };
            let end = chars.peek().map_or(text.len(), |&(n, _)| n);
            let slot = pieces.len();
            pieces.push((&text[start..end], rs.span.style, rs.link.as_ref()));
            emit(kind, slot..slot + 1, width);
        }
    }
    (pieces, items)
}

fn push_styled_piece(cur_spans: &mut Vec<Span<'static>>, text: &str, style: Style) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = cur_spans.last_mut()
        && last.style == style
    {
        last.content.to_mut().push_str(text);
    } else {
        let mut content = String::with_capacity(text.len().max(64));
        content.push_str(text);
        cur_spans.push(Span::styled(content, style));
    }
}

fn append_line_link(
    cur_links: &mut Vec<LineLink>,
    col_start: usize,
    col_end: usize,
    link: &LinkMeta,
) {
    if col_end <= col_start {
        return;
    }
    let start = col_start.min(u16::MAX as usize) as u16;
    let end = col_end.min(u16::MAX as usize) as u16;
    if end <= start {
        return;
    }
    if let Some(last) = cur_links.last_mut()
        && last.group_id == link.group_id
        && last.col_end == start
    {
        last.col_end = end;
        return;
    }
    cur_links.push(LineLink {
        col_start: start,
        col_end: end,
        url: Arc::clone(&link.url),
        group_id: link.group_id,
    });
}

fn push_pieces_with_width(
    cur_spans: &mut Vec<Span<'static>>,
    cur_links: &mut Vec<LineLink>,
    cur_col: &mut usize,
    pieces: &[Piece<'_>],
    known_width: usize,
) {
    if pieces.iter().all(|p| p.2.is_none()) {
        for &(t, st, _) in pieces {
            push_styled_piece(cur_spans, t, st);
        }
        *cur_col += known_width;
        return;
    }
    for &(t, st, link) in pieces {
        if t.is_empty() {
            continue;
        }
        let pw = display_width(t);
        let start_col = *cur_col;
        push_styled_piece(cur_spans, t, st);
        *cur_col += pw;
        if let Some(lm) = link {
            append_line_link(cur_links, start_col, *cur_col, lm);
        }
    }
}

fn is_preferred_atom_break(ch: char) -> bool {
    matches!(
        ch,
        '/' | '\\' | '-' | '_' | '.' | ',' | ';' | ':' | ' ' | '(' | '&' | '?' | '='
    )
}

fn split_pieces_at_separators<'a>(pieces: &[Piece<'a>]) -> Vec<(Vec<Piece<'a>>, usize)> {
    let mut chunks = Vec::new();
    let mut part = Vec::new();
    let mut width = 0;
    for &(text, style, link) in pieces {
        let mut start = 0;
        let mut chars = text.char_indices().peekable();
        while let Some((i, ch)) = chars.next() {
            width += char_width(ch);
            if is_preferred_atom_break(ch)
                && !(matches!(ch, ':' | '.') && chars.peek().is_some_and(|&(_, c)| c == ch))
            {
                let end = i + ch.len_utf8();
                part.push((&text[start..end], style, link));
                chunks.push((std::mem::take(&mut part), std::mem::take(&mut width)));
                start = end;
            }
        }
        if start < text.len() {
            part.push((&text[start..], style, link));
        }
    }
    if !part.is_empty() {
        chunks.push((part, width));
    }
    chunks
}

fn wrap_styled_spans_with_prefixes(
    spans: Vec<Span<'static>>,
    prefix_first: &[Span<'static>],
    prefix_cont: &[Span<'static>],
    max_width: usize,
) -> Vec<RenderedLine> {
    wrap_rich_spans_with_prefixes(
        spans.into_iter().map(RichSpan::plain).collect(),
        prefix_first,
        prefix_cont,
        max_width,
    )
}

fn wrap_rich_spans_with_prefixes(
    spans: Vec<RichSpan>,
    prefix_first: &[Span<'static>],
    prefix_cont: &[Span<'static>],
    max_width: usize,
) -> Vec<RenderedLine> {
    let width = max_width.max(2);
    let cont_prefix_w: usize = prefix_cont.iter().map(|p| display_width(&p.content)).sum();
    let avail_w = width.saturating_sub(cont_prefix_w).max(1);

    let (source, items) = wrap_items(&spans, avail_w);

    let mut lines: Vec<RenderedLine> = Vec::new();
    let mut cur_spans: Vec<Span<'static>> = Vec::new();
    let mut cur_links: Vec<LineLink> = Vec::new();
    let mut cur_col = 0usize;
    let mut is_first_visual_line = true;
    let mut line_has_content = false;
    let mut pending_space: Vec<Piece<'_>> = Vec::new();
    let mut pending_space_w = 0usize;

    let push_prefixes =
        |target: &mut Vec<Span<'static>>, col: &mut usize, prefs: &[Span<'static>]| {
            for p in prefs {
                let pw: usize = p.content.chars().map(char_width).sum();
                *col += pw;
                target.push(p.clone());
            }
        };

    let flush_line = |lines: &mut Vec<RenderedLine>,
                      cur_spans: &mut Vec<Span<'static>>,
                      cur_links: &mut Vec<LineLink>,
                      cur_col: &mut usize,
                      is_first: &mut bool,
                      has_content: &mut bool| {
        lines.push(RenderedLine {
            line: Line::from(std::mem::take(cur_spans)),
            soft_wrapped: !*is_first,
            links: std::mem::take(cur_links),
        });
        *is_first = false;
        *cur_col = 0;
        *has_content = false;
        push_prefixes(cur_spans, cur_col, prefix_cont);
    };

    push_prefixes(&mut cur_spans, &mut cur_col, prefix_first);

    for item in items {
        let pieces = &source[item.pieces];
        if item.kind == TokenKind::Space {
            pending_space.extend_from_slice(pieces);
            pending_space_w += item.width;
        } else {
            let aw = item.width;
            if cur_col + pending_space_w + aw <= width {
                if !pending_space.is_empty() {
                    let sw = std::mem::take(&mut pending_space_w);
                    push_pieces_with_width(
                        &mut cur_spans,
                        &mut cur_links,
                        &mut cur_col,
                        &pending_space,
                        sw,
                    );
                    pending_space.clear();
                }
                push_pieces_with_width(&mut cur_spans, &mut cur_links, &mut cur_col, pieces, aw);
                line_has_content = true;
            } else if aw <= avail_w && (line_has_content || cur_col > 0) {
                pending_space.clear();
                pending_space_w = 0;
                flush_line(
                    &mut lines,
                    &mut cur_spans,
                    &mut cur_links,
                    &mut cur_col,
                    &mut is_first_visual_line,
                    &mut line_has_content,
                );
                push_pieces_with_width(&mut cur_spans, &mut cur_links, &mut cur_col, pieces, aw);
                line_has_content = true;
            } else {
                // 单个原子词块本身超过续行可用宽度：若当前行已有内容先整块换行，再按分隔符/字符安全切分
                if line_has_content {
                    pending_space.clear();
                    pending_space_w = 0;
                    flush_line(
                        &mut lines,
                        &mut cur_spans,
                        &mut cur_links,
                        &mut cur_col,
                        &mut is_first_visual_line,
                        &mut line_has_content,
                    );
                } else if cur_col + pending_space_w <= width {
                    if !pending_space.is_empty() {
                        let sw = std::mem::take(&mut pending_space_w);
                        push_pieces_with_width(
                            &mut cur_spans,
                            &mut cur_links,
                            &mut cur_col,
                            &pending_space,
                            sw,
                        );
                        pending_space.clear();
                    }
                } else {
                    pending_space.clear();
                    pending_space_w = 0;
                }

                for (sub_pieces, sub_w) in split_pieces_at_separators(pieces) {
                    if sub_w <= avail_w && cur_col + sub_w <= width {
                        push_pieces_with_width(
                            &mut cur_spans,
                            &mut cur_links,
                            &mut cur_col,
                            &sub_pieces,
                            sub_w,
                        );
                        line_has_content = true;
                        continue;
                    }
                    if sub_w <= avail_w && line_has_content {
                        flush_line(
                            &mut lines,
                            &mut cur_spans,
                            &mut cur_links,
                            &mut cur_col,
                            &mut is_first_visual_line,
                            &mut line_has_content,
                        );
                        push_pieces_with_width(
                            &mut cur_spans,
                            &mut cur_links,
                            &mut cur_col,
                            &sub_pieces,
                            sub_w,
                        );
                        line_has_content = true;
                        continue;
                    }
                    for (t, st, link) in sub_pieces {
                        let mut start = 0;
                        let mut chunk_start_col = cur_col;
                        for (i, ch) in t.char_indices() {
                            let cw = char_width(ch);
                            if cw > 0 && cur_col + cw > width && cur_col > 0 {
                                if start < i {
                                    push_styled_piece(&mut cur_spans, &t[start..i], st);
                                    if let Some(lm) = link {
                                        append_line_link(
                                            &mut cur_links,
                                            chunk_start_col,
                                            cur_col,
                                            lm,
                                        );
                                    }
                                }
                                start = i;
                                flush_line(
                                    &mut lines,
                                    &mut cur_spans,
                                    &mut cur_links,
                                    &mut cur_col,
                                    &mut is_first_visual_line,
                                    &mut line_has_content,
                                );
                                chunk_start_col = cur_col;
                            }
                            cur_col += cw;
                            line_has_content = true;
                        }
                        if start < t.len() {
                            push_styled_piece(&mut cur_spans, &t[start..], st);
                            if let Some(lm) = link {
                                append_line_link(&mut cur_links, chunk_start_col, cur_col, lm);
                            }
                        }
                    }
                }
            }
        }
    }

    if !pending_space.is_empty() && cur_col + pending_space_w <= width {
        let sw = std::mem::take(&mut pending_space_w);
        push_pieces_with_width(
            &mut cur_spans,
            &mut cur_links,
            &mut cur_col,
            &pending_space,
            sw,
        );
    }

    lines.push(RenderedLine {
        line: Line::from(cur_spans),
        soft_wrapped: !is_first_visual_line,
        links: cur_links,
    });
    lines
}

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

fn render_unified_word_diff(
    lines: &[&str],
    max_width: usize,
    theme: &Theme,
    limit: usize,
) -> DiffPreview {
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
        if let Some(removed_body) = line.strip_prefix('-') {
            let mut removed = vec![removed_body];
            let mut j = i + 1;
            while j < lines.len() {
                if let Some(b) = lines[j].strip_prefix('-') {
                    removed.push(b);
                    j += 1;
                } else {
                    break;
                }
            }
            let mut added = Vec::new();
            while j < lines.len() {
                if let Some(b) = lines[j].strip_prefix('+') {
                    added.push(b);
                    j += 1;
                } else {
                    break;
                }
            }

            if removed.len() == 1 && added.len() == 1 {
                let (del_spans, add_spans) =
                    intra_line_word_diff_spans(removed[0], added[0], theme);
                let del_pref = Span::styled(
                    "- ",
                    Style::default()
                        .fg(theme.diff_del_fg)
                        .bg(theme.diff_del_bg)
                        .add_modifier(Modifier::BOLD),
                );
                let add_pref = Span::styled(
                    "+ ",
                    Style::default()
                        .fg(theme.diff_add_fg)
                        .bg(theme.diff_add_bg)
                        .add_modifier(Modifier::BOLD),
                );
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
                    let s = Style::default().fg(theme.diff_del_fg).bg(theme.diff_del_bg);
                    append(wrap_styled_spans_rich(
                        vec![Span::styled(format!("- {}", expand_tabs(r)), s)],
                        None,
                        None,
                        max_width,
                    ));
                }
                for a in added {
                    let s = Style::default().fg(theme.diff_add_fg).bg(theme.diff_add_bg);
                    append(wrap_styled_spans_rich(
                        vec![Span::styled(format!("+ {}", expand_tabs(a)), s)],
                        None,
                        None,
                        max_width,
                    ));
                }
            }
            i = j;
            continue;
        }

        if let Some(added_body) = line.strip_prefix('+') {
            let s = Style::default().fg(theme.diff_add_fg).bg(theme.diff_add_bg);
            append(wrap_styled_spans_rich(
                vec![Span::styled(format!("+ {}", expand_tabs(added_body)), s)],
                None,
                None,
                max_width,
            ));
        } else if line.starts_with("@@") {
            append(wrap_styled_spans_rich(
                vec![Span::styled(
                    line.to_string(),
                    Style::default().fg(theme.accent),
                )],
                None,
                None,
                max_width,
            ));
        } else {
            append(wrap_styled_spans_rich(
                vec![Span::styled(
                    expand_tabs(line),
                    Style::default().fg(theme.text_muted),
                )],
                None,
                None,
                max_width,
            ));
        }
        i += 1;
    }
    out
}

/// 宽屏双栏 Split Diff（对齐 `dsh-TUI` `SplitDiffView.tsx`：纯增删块保留单栏全宽，普通修改左右双栏词级高亮）。
fn render_split_diff(lines: &[&str], max_width: usize, theme: &Theme, limit: usize) -> DiffPreview {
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
            if out.len() == limit {
                i += 1;
                continue;
            }
            out.push(RenderedLine::hard(Line::from(Span::styled(
                truncate_cell(line, max_width),
                Style::default().fg(theme.accent),
            ))));
            i += 1;
            continue;
        }
        if line.starts_with('-') || line.starts_with('+') {
            let start = i;
            while i < lines.len() && lines[i].starts_with('-') {
                i += 1;
            }
            let middle = i;
            while i < lines.len() && lines[i].starts_with('+') {
                i += 1;
            }
            let dels = &lines[start..middle];
            let adds = &lines[middle..i];
            let rows = dels.len().max(adds.len());
            total_visual_rows += rows;
            for r in 0..rows.min(limit - out.len()) {
                let left_opt = dels.get(r).map(|s| &s[1..]);
                let right_opt = adds.get(r).map(|s| &s[1..]);
                let (left_spans, left_bg, right_spans, right_bg) = match (left_opt, right_opt) {
                    (Some(l), Some(ri)) => {
                        let (ls, rs) = intra_line_word_diff_spans(l, ri, theme);
                        let mut full_l = vec![Span::styled(
                            "- ",
                            Style::default().fg(theme.diff_del_fg).bg(theme.diff_del_bg),
                        )];
                        full_l.extend(ls);
                        let mut full_r = vec![Span::styled(
                            "+ ",
                            Style::default().fg(theme.diff_add_fg).bg(theme.diff_add_bg),
                        )];
                        full_r.extend(rs);
                        (full_l, theme.diff_del_bg, full_r, theme.diff_add_bg)
                    }
                    (Some(l), None) => (
                        vec![Span::styled(
                            format!("- {}", expand_tabs(l)),
                            Style::default().fg(theme.diff_del_fg).bg(theme.diff_del_bg),
                        )],
                        theme.diff_del_bg,
                        Vec::new(),
                        theme.card_bg,
                    ),
                    (None, Some(ri)) => (
                        Vec::new(),
                        theme.card_bg,
                        vec![Span::styled(
                            format!("+ {}", expand_tabs(ri)),
                            Style::default().fg(theme.diff_add_fg).bg(theme.diff_add_bg),
                        )],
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
        if out.len() == limit {
            i += 1;
            continue;
        }
        let ctx_text = expand_tabs(line.strip_prefix(' ').unwrap_or(line));
        let left_ctx = vec![Span::styled(
            ctx_text.clone(),
            Style::default().fg(theme.text_muted),
        )];
        let right_ctx = vec![Span::styled(
            ctx_text,
            Style::default().fg(theme.text_muted),
        )];
        let mut combined = pad_spans_to(left_ctx, Color::Reset, pane_w);
        combined.push(sep.clone());
        combined.extend(pad_spans_to(right_ctx, Color::Reset, pane_w));
        out.push(RenderedLine::hard(Line::from(combined)));
        i += 1;
    }

    DiffPreview {
        lines: out,
        total_visual_rows,
    }
}
