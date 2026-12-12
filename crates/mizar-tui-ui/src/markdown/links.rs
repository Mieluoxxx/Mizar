//! 行内 Markdown 链接、尖括号自动链接与裸 URL 解析。

use std::sync::Arc;

use ratatui::style::{Modifier, Style};
use ratatui::text::Span;

use crate::hyperlink::{find_bare_url_end, sanitize_link_url};
use crate::theme::Theme;

use super::inline::try_parse_inline_code;
use super::{LinkMeta, RichSpan};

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

pub(super) fn try_parse_link(line: &str, byte_idx: usize) -> Option<(&str, &str, usize)> {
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

pub(super) fn try_parse_angle_autolink(line: &str, byte_idx: usize) -> Option<(&str, usize)> {
    let rest = line.get(byte_idx..)?.strip_prefix('<')?;
    let end = rest.find('>')?;
    let inner = &rest[..end];
    if inner.is_empty() || inner.contains('<') || inner.chars().any(char::is_whitespace) {
        return None;
    }
    sanitize_link_url(inner)?;
    Some((inner, byte_idx + 1 + end + 1))
}

pub(super) fn try_parse_bare_url(line: &str, byte_idx: usize) -> Option<(&str, usize)> {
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

pub(super) fn make_direct_link_span(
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
