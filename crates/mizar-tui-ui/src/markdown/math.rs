use std::ops::Range;
use std::sync::{Arc, LazyLock};

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::{
    DiagramHeader, MarkdownView, RenderedLine, RichSpan, streaming::mark_chrome,
    wrap_styled_spans_rich,
};
use crate::editor::display_width;
use crate::theme::Theme;

pub(super) const MAX_BODY: usize = 2048;
static TEXT_MATH: LazyLock<bool> = LazyLock::new(|| {
    !crate::terminal::is_linux_console() && std::env::var_os("TERM").is_none_or(|t| t != "dumb")
});

// Both parsers descend recursively. Bound work before feeding them model output,
// including commands with unbraced arguments and long chains of scripts.
fn bounded(tex: &str) -> bool {
    if tex.trim().is_empty() || tex.len() > MAX_BODY || tex.starts_with("<math") {
        return false;
    }
    let mut depth = 0usize;
    let mut operators = 0;
    for c in tex.chars() {
        match c {
            '{' | '(' | '[' => depth += 1,
            '}' | ')' | ']' => depth = depth.saturating_sub(1),
            '\\' | '^' | '_' | '/' => operators += 1,
            c if c.is_control() && !matches!(c, '\n' | '\r' | '\t') => return false,
            _ => {}
        }
        if depth > 24 || operators > 96 {
            return false;
        }
    }
    true
}

fn options(display: bool) -> mathra::Options {
    mathra::Options {
        strict: true,
        display,
        ..Default::default()
    }
}

fn grid(tex: &str) -> Option<String> {
    // The terminal parser consumes the space following a named operator.
    let input = tex.replace('\n', " ").replace(r"\exp ", r"\exp\,");
    let block = term_maths::render(&input);
    if block.is_empty() || block.height() > 32 {
        return None;
    }
    let rendered = block.to_string();
    (!rendered.contains('\\')).then_some(rendered)
}

#[derive(Debug, Clone)]
pub(crate) struct InlineFormula {
    pub col: u16,
    pub width: u16,
    pub source: Arc<str>,
}

// Mathra linearizes scripts as "_i" or "_(i + 1)". Only shorten a
// complete group when every symbol can be represented on the baseline.
fn script(index: &str, superscript: bool) -> Option<String> {
    let (plain, shifted) = if superscript {
        ("0123456789+-−=in", "⁰¹²³⁴⁵⁶⁷⁸⁹⁺⁻⁻⁼ⁱⁿ")
    } else {
        (
            "0123456789+-−=aehijklmnoprstuvxβγρφχ",
            "₀₁₂₃₄₅₆₇₈₉₊₋₋₌ₐₑₕᵢⱼₖₗₘₙₒₚᵣₛₜᵤᵥₓᵦᵧᵨᵩᵪ",
        )
    };
    let mut text = String::new();
    let index = index.trim();
    let comparison = !superscript && index.starts_with(['<', '>']);
    if comparison {
        text.push('₍');
        text.push(index.chars().next()?);
    }
    let body = if comparison { &index[1..] } else { index };
    for c in body.chars().filter(|c| !c.is_whitespace()) {
        if c == ',' && !superscript {
            text.push(c);
        } else {
            let pos = plain.chars().position(|v| v == c)?;
            text.push(shifted.chars().nth(pos)?);
        }
    }
    if comparison {
        text.push('₎');
    }
    (!body.trim().is_empty()).then_some(text)
}

fn compact_scripts(mut text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    while let Some(pos) = text.find(['_', '^']) {
        out.push_str(&text[..pos]);
        let marker = text.as_bytes()[pos] as char;
        text = &text[pos + 1..];
        let index = if let Some(group) = text.strip_prefix('(') {
            group.split_once(')')
        } else {
            text.chars().next().map(|c| text.split_at(c.len_utf8()))
        };
        if let Some((body, rest)) = index
            && let Some(converted) = script(body, marker == '^')
        {
            out.push_str(&converted);
            text = rest;
        } else {
            out.push(marker);
        }
    }
    out.push_str(text);
    out
}

fn inline_text(tex: &str) -> Option<String> {
    if !*TEXT_MATH || !bounded(tex) {
        return None;
    }
    let opts = options(false);
    mathra::typeset(tex, &opts).ok()?;
    if let Some(text) = grid(tex)
        && !text.contains('\n')
    {
        return Some(text);
    }
    let mut text = mathra::convert(tex, &opts).ok()?.text;
    if !tex.contains(r"\text") && !tex.contains(r"\_") {
        if tex.contains(r"\mid") {
            text = text.replace(" ∣ ", "∣");
        }
        text = compact_scripts(&text);
    }
    (!text.is_empty() && !text.contains('\n')).then_some(text)
}

fn escaped(line: &str, at: usize) -> bool {
    line[..at].bytes().rev().take_while(|&b| b == b'\\').count() % 2 == 1
}

fn looks_like_price(tex: &str) -> bool {
    // A URL between a price and the next formula can contain math operators.
    // Brackets alone are ambiguous: [A,B](x) is also a valid expression.
    tex.starts_with(|c: char| c.is_ascii_digit())
        && (!tex.contains(['^', '_', '\\', '+', '=', '*', '/'])
            || tex.contains("://")
            || (tex.contains(':')
                && tex.match_indices(['[', '<']).any(|(start, opener)| {
                    if opener == "<" {
                        super::links::try_parse_angle_autolink(tex, start).is_some()
                    } else {
                        super::links::try_parse_link(tex, start)
                            .and_then(|(_, url, _)| crate::hyperlink::sanitize_link_url(url))
                            .is_some()
                    }
                })))
}

pub(super) fn inline(line: &str, pos: usize, style: Style) -> Option<(RichSpan, usize)> {
    let tail = &line[pos..];
    let (open, close) = if tail.starts_with('$') {
        if tail.starts_with("$$") || line[..pos].ends_with('$') {
            return None;
        }
        ("$", "$")
    } else if tail.starts_with(r"\(") {
        (r"\(", r"\)")
    } else {
        return None;
    };
    if escaped(line, pos) {
        return None;
    }
    let body = &tail[open.len()..];
    let end = body[..body.floor_char_boundary((MAX_BODY + 2).min(body.len()))]
        .match_indices(close)
        .find(|(i, _)| !escaped(body, *i))?
        .0;
    let tex = &body[..end];
    let len = open.len() + end + close.len();
    if tex.is_empty()
        || tex.contains(['\n', '`'])
        || (open == "$"
            && (tex.trim() != tex
                || tail[len..].starts_with('$')
                || tail[len..].starts_with(|c: char| c.is_ascii_digit())
                || looks_like_price(tex)))
    {
        return None;
    }
    let span = match std::panic::catch_unwind(|| inline_text(tex)).ok().flatten() {
        Some(text) => RichSpan {
            span: Span::styled(text, style.add_modifier(Modifier::ITALIC)),
            link: None,
            math: Some(Arc::from(tex)),
        },
        None => RichSpan::plain(Span::styled(tail[..len].to_owned(), style)),
    };
    Some((span, pos + len))
}

pub(super) fn closer(line: &str) -> Option<&'static str> {
    match line.trim() {
        "$$" => Some("$$"),
        r"\[" => Some(r"\]"),
        _ => None,
    }
}

pub(super) fn boundary(line: &str) -> bool {
    line.trim().is_empty() || super::streaming::fence_opener(line.trim_start()).is_some()
}

// Keep byte ranges in the original message, including indentation and CRLFs.
pub(super) fn display(lines: &[&str], start: usize, text: &str) -> Option<(Range<usize>, usize)> {
    let line = lines[start].trim();
    let offset = |s: &str| s.as_ptr() as usize - text.as_ptr() as usize;
    if let Some(close) = closer(line) {
        let body = lines.get(start + 1)?;
        for (i, next) in lines.iter().enumerate().skip(start + 1) {
            if next.trim() == close {
                if i == start + 1 {
                    return None;
                }
                let raw = &text[offset(body)..offset(next)];
                let source = raw
                    .strip_suffix("\r\n")
                    .or_else(|| raw.strip_suffix('\n'))?;
                return Some((offset(body)..offset(body) + source.len(), i + 1));
            }
            if boundary(next) || offset(next) - offset(body) > MAX_BODY {
                break;
            }
        }
        return None;
    }
    let source = line
        .strip_prefix("$$")
        .and_then(|s| s.strip_suffix("$$"))
        .or_else(|| line.strip_prefix(r"\[")?.strip_suffix(r"\]"))?;
    if source.trim().is_empty() || source.contains("$$") {
        return None;
    }
    Some((offset(source)..offset(source) + source.len(), start + 1))
}

fn preview(tex: &str, width: usize, graphics: bool, theme: &Theme) -> Option<Vec<RenderedLine>> {
    if !*TEXT_MATH || !bounded(tex) {
        return None;
    }
    let (layout, _) = mathra::typeset(tex, &options(true)).ok()?;
    let em = mathra::font::font().units_per_em();
    let height = (layout.height + layout.depth) / em;
    if !(0.0..=200.0).contains(&(layout.width / em)) || !(0.0..=32.0).contains(&height) {
        return None;
    }
    let mut lines = match grid(tex).and_then(|grid| centered_grid(&grid, width, theme)) {
        Some(lines) => lines,
        None if graphics => source_rows(tex, width, theme),
        None => return None,
    };
    if graphics {
        if lines.len() > 32 {
            return None;
        }
        let rows = (height * 1.25).ceil() as usize + 1;
        lines.resize_with(lines.len().max(rows.min(32)), RenderedLine::default);
    }
    Some(lines)
}

fn centered_grid(grid: &str, width: usize, theme: &Theme) -> Option<Vec<RenderedLine>> {
    // Keep a single origin for the grid so that limits and fraction bars stay aligned.
    let columns = grid.lines().map(|l| display_width(l.trim_end())).max()?;
    let margin = " ".repeat(width.checked_sub(columns)? / 2);
    let style = Style::default().fg(theme.text);
    Some(
        grid.lines()
            .map(|line| {
                let content = format!("{margin}{}", line.trim_end());
                RenderedLine::hard(Line::styled(content, style))
            })
            .collect(),
    )
}

fn source_rows(tex: &str, width: usize, theme: &Theme) -> Vec<RenderedLine> {
    tex.lines()
        .flat_map(|l| {
            wrap_styled_spans_rich(
                vec![Span::styled(l.to_owned(), Style::default().fg(theme.text))],
                None,
                None,
                width,
            )
        })
        .collect()
}

pub(super) fn rows(
    text: &str,
    range: Range<usize>,
    view: MarkdownView<'_>,
    width: usize,
    theme: &Theme,
) -> Vec<RenderedLine> {
    let source = &text[range.clone()];
    let start = range.start + view.offset;
    let show_source = view.show_source.contains(&(view.thinking, start));
    let preview = std::panic::catch_unwind(|| preview(source, width, view.graphics, theme))
        .ok()
        .flatten();
    let can_toggle = preview.is_some();
    let preview = preview.filter(|_| !show_source);
    let mut rows = DiagramHeader {
        warning: None,
        source: start..start + source.len(),
        thinking: view.thinking,
        can_toggle,
        math_rows: Some(preview.as_ref().map_or(0, |r| r.len() as u16)),
        toggle: 0..0,
        copy: 0..0,
    }
    .rows(preview.is_some(), width, theme);
    let friendly = view.mode == mizar_client_core::InteractionMode::CopyFriendly;
    mark_chrome(friendly, &mut rows);
    let mut rule = RenderedLine::hard(Line::styled(
        "─".repeat(width),
        Style::default().fg(theme.border),
    ));
    mark_chrome(friendly, std::slice::from_mut(&mut rule));
    if let Some(lines) = preview {
        let mut gap = RenderedLine::default();
        mark_chrome(friendly, std::slice::from_mut(&mut gap));
        rows.push(gap.clone());
        rows.extend(lines);
        rows.push(gap);
    } else {
        rows.extend(source_rows(source, width, theme));
    }
    rows.push(rule);
    rows
}

// Align the math baseline to the text cell. Prefer the linear text when
// fitting tall fractions or limits into a single row would make them tiny.
pub(crate) fn inline_raster(
    tex: &str,
    ink: String,
    width: u32,
    height: u32,
) -> Option<image::DynamicImage> {
    if !(14..=128).contains(&height) || !(1..=4096).contains(&width) {
        return None;
    }
    let (layout, _) = mathra::typeset(tex, &options(false)).ok()?;
    let font = mathra::font::font();
    let (x0, y0, x1, y1) = layout.ink(font)?;
    let top = layout.height.max(y1);
    let depth = layout.depth.max(-y0);
    let w = layout.width.max(x1) - x0.min(0.0);
    let h = height as f32;
    // Leave a fraction of a pixel for SVG dimension rounding.
    let scale = (h * 0.95 / font.units_per_em())
        .min((h - 0.1) / (top + depth))
        .min((width as f32 - 0.1) / w);
    if scale * font.units_per_em() < h * 0.64 {
        return None;
    }
    // Mathra sets a 12 pt body at 72 points per inch.
    let glyphs = raster(tex, ink, scale * font.units_per_em() * 6.0, false)?;
    let x = width.checked_sub(glyphs.width())? / 2;
    let y = ((h * 0.77 - top * scale).round() as u32).min(height.checked_sub(glyphs.height())?);
    let mut cell = image::DynamicImage::new_rgba8(width, height);
    image::imageops::overlay(&mut cell, &glyphs, x.into(), y.into());
    Some(cell)
}

pub(crate) fn raster(
    tex: &str,
    ink: String,
    dpi: f32,
    display: bool,
) -> Option<image::DynamicImage> {
    let eq = mathra::convert(tex, &options(display)).ok()?;
    let png = eq
        .png(&mathra::PngOptions {
            color: ink,
            dpi,
            ..Default::default()
        })
        .ok()?;
    image::load_from_memory(&png).ok()
}
