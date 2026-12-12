//! 行内富文本解析：反引号代码、CJK 修正粗斜体、`[[Pill]]`、动作引导词图标与裸链接包装。

use ratatui::style::{Modifier, Style};
use ratatui::text::Span;

use crate::emphasis::{
    EmphasisConfig, decorate_action_lead_in, decorate_label_with_icon, pill_matches_label,
    render_pill_spans,
};
use crate::theme::Theme;

use super::block::skip_ascii_spaces;
use super::links::{make_direct_link_span, try_parse_bare_url};
use super::tree::{match_tree_branch_token, split_tree_prefix_raw};
use super::wrap::wrap_rich_spans_with_prefixes;
use super::{InlineCtx, RenderedLine, RichSpan};

/// 判断字符是否属于“无空格分隔的东亚文字”（用于 CJK 加粗闭合修正，对齐 `dsh-TUI` `cjk-emphasis.ts`）。
pub(super) fn is_cjk_char(ch: char) -> bool {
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
pub(super) fn try_parse_strong(
    line: &str,
    byte_idx: usize,
    delim: &str,
) -> Option<(String, usize)> {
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

pub(super) fn try_parse_inline_code(line: &str, byte_idx: usize) -> Option<(&str, usize)> {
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

pub(super) fn try_parse_pill(line: &str, byte_idx: usize) -> Option<(&str, usize)> {
    let rest = line.get(byte_idx..)?.strip_prefix("[[")?;
    let rel_end = rest.find("]]")?;
    let inner = &rest[..rel_end];
    if inner.is_empty() || inner.contains('[') || inner.contains(']') || inner.chars().count() > 32
    {
        return None;
    }
    Some((inner, byte_idx + 2 + rel_end + 2))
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
    let mut ctx = InlineCtx {
        theme,
        emphasis,
        next_link_group: &mut next_group,
    };
    ctx.parse(line, base, allow_lead_label_icon, false)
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
    let mut ctx = InlineCtx {
        theme,
        emphasis,
        next_link_group: &mut next_group,
    };
    let spans = ctx.parse(line, base, allow_lead_label_icon, false);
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

fn inline_code_style(theme: &Theme, in_link: bool, bold: bool) -> Style {
    let mut style = Style::default().fg(theme.code_fg).bg(theme.code_bg);
    if bold {
        style = style.add_modifier(Modifier::BOLD);
    }
    if in_link {
        style = style.fg(theme.link).add_modifier(Modifier::UNDERLINED);
    }
    style
}

pub(super) fn parse_inline_segments(
    line: &str,
    base: Style,
    ctx: &mut InlineCtx<'_>,
    allow_lead_label_icon: bool,
    in_link: bool,
) -> Vec<RichSpan> {
    let theme = ctx.theme;
    let emphasis = ctx.emphasis;
    let mut spans = Vec::new();
    let mut buf = String::new();
    let mut pos = 0usize;
    let mut is_line_lead = allow_lead_label_icon;

    let flush_buf = |buf: &mut String, spans: &mut Vec<RichSpan>| {
        if !buf.is_empty() {
            spans.push(RichSpan::plain(Span::styled(std::mem::take(buf), base)));
        }
    };

    while pos < line.len() {
        let tail = &line[pos..];
        let Some(ch) = tail.chars().next() else {
            break;
        };

        // 1. 转义字符（\* \[ 等）
        if ch == '\\'
            && let Some(next_ch) = tail[1..].chars().next()
            && matches!(next_ch, '*' | '_' | '[' | ']' | '`' | '\\')
        {
            buf.push(next_ch);
            pos += 1 + next_ch.len_utf8();
            is_line_lead = false;
            continue;
        }

        // 2. 行内代码
        if ch == '`'
            && let Some((code, next_byte)) = try_parse_inline_code(line, pos)
        {
            flush_buf(&mut buf, &mut spans);
            spans.push(RichSpan::plain(Span::styled(
                code.to_string(),
                inline_code_style(theme, in_link, false),
            )));
            pos = next_byte;
            is_line_lead = false;
            continue;
        }

        // 3. pi-emphasis 状态胶囊 [[Word]]
        if tail.starts_with("[[")
            && let Some((pill_label, next_byte)) = try_parse_pill(line, pos)
        {
            flush_buf(&mut buf, &mut spans);
            spans.extend(
                render_pill_spans(pill_label, theme, emphasis)
                    .into_iter()
                    .map(RichSpan::plain),
            );
            pos = next_byte;
            is_line_lead = false;
            continue;
        }

        // 4. 粗体（含 CJK 邻接修正、同词胶囊去重、内部 `code`/`[[Pill]]`/链接、行首标签与行动引导词图标）
        if let Some((inner, next_byte)) =
            try_parse_strong(line, pos, "**").or_else(|| try_parse_strong(line, pos, "__"))
        {
            flush_buf(&mut buf, &mut spans);
            // 若紧跟同词 `[[Pill]]`（例如 `**Investigate** [[Investigate]]`），跳过冗余粗体避免双份图标/标签
            if !in_link && !inner.contains("[[") && !inner.contains('`') {
                let after_ws = skip_ascii_spaces(line, next_byte);
                if let Some((pill_label, _)) = try_parse_pill(line, after_ws)
                    && pill_matches_label(pill_label, &inner)
                {
                    pos = after_ws;
                    continue;
                }
            }

            let preserve_base_color = in_link || base.add_modifier.contains(Modifier::BOLD);
            let strong_style = base.add_modifier(Modifier::BOLD);
            spans.extend(render_strong_inner_spans(
                &inner,
                strong_style,
                preserve_base_color,
                ctx,
                is_line_lead,
                in_link,
            ));
            pos = next_byte;
            is_line_lead = false;
            continue;
        }

        // 4.5 行内斜体 `*...*`
        if ch == '*'
            && let Some((inner, next_byte)) = try_parse_italic(line, pos)
        {
            flush_buf(&mut buf, &mut spans);
            let italic_style = base.add_modifier(Modifier::ITALIC);
            spans.extend(ctx.parse(&inner, italic_style, false, in_link));
            pos = next_byte;
            is_line_lead = false;
            continue;
        }

        // 5. Markdown 链接 [label](url)、尖括号自动链接 <url> 与裸 URL
        if !in_link && let Some((link_spans, next_byte)) = ctx.try_parse_any_link(line, pos, base) {
            flush_buf(&mut buf, &mut spans);
            spans.extend(link_spans);
            pos = next_byte;
            is_line_lead = false;
            continue;
        }

        // 6. 树线连接符 ├── / └── / ├─ / └─ 降暗（排除表格框线续接符，必须位于字符索引）
        if emphasis.enabled
            && !in_link
            && let Some((tok_len, _)) = match_tree_branch_token(tail)
        {
            flush_buf(&mut buf, &mut spans);
            spans.push(RichSpan::plain(Span::styled(
                tail[..tok_len].to_string(),
                Style::default().fg(theme.text_dim),
            )));
            pos += tok_len;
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
            pos += ch.len_utf8();
            is_line_lead = false;
            continue;
        }

        if !ch.is_whitespace() {
            is_line_lead = false;
        }
        buf.push(ch);
        pos += ch.len_utf8();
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
fn render_strong_inner_spans(
    inner: &str,
    strong_style: Style,
    preserve_base_color: bool,
    ctx: &mut InlineCtx<'_>,
    is_line_lead: bool,
    in_link: bool,
) -> Vec<RichSpan> {
    let theme = ctx.theme;
    let emphasis = ctx.emphasis;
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
            out.push(RichSpan::plain(Span::styled(
                code.to_string(),
                inline_code_style(theme, in_link, true),
            )));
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
        if !in_link
            && let Some((link_spans, next_byte)) = ctx.try_parse_any_link(inner, pos, strong_style)
        {
            flush_seg(&mut out, &inner[text_start..pos], &mut lead);
            out.extend(link_spans);
            lead = false;
            pos = next_byte;
            text_start = pos;
            continue;
        }
        pos += tail.chars().next().map(char::len_utf8).unwrap_or(1);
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
