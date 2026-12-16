//! `pie` 饼图解析与终端水平占比条渲染。

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::editor::display_width;
use crate::markdown::RenderedLine;
use crate::theme::Theme;

pub(super) struct PieDiagram<'a> {
    pub title: Option<&'a str>,
    pub show_data: bool,
    pub slices: Vec<(&'a str, f64)>,
}

impl<'a> PieDiagram<'a> {
    pub fn parse(source: &'a str) -> Option<Self> {
        if source.len() > 8 * 1024 {
            return None;
        }
        let mut lines = source
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.starts_with("%%"));
        let header = lines.next()?;
        let header = header.strip_suffix(';').unwrap_or(header).trim();
        let mut parts = header.split_whitespace();
        if parts.next()? != "pie" {
            return None;
        }
        let mut show_data = false;
        let mut title: Option<&'a str> = None;
        let rest_after_pie = header.strip_prefix("pie")?.trim();
        let rest_after_show = if let Some(after) = rest_after_pie.strip_prefix("showData")
            && (after.is_empty() || after.starts_with(char::is_whitespace))
        {
            show_data = true;
            after.trim()
        } else {
            rest_after_pie
        };
        if let Some(after_title) = rest_after_show.strip_prefix("title")
            && after_title.starts_with(char::is_whitespace)
        {
            let t = after_title.trim();
            if !t.is_empty() && !t.contains(char::is_control) {
                title = Some(t);
            }
        } else if !rest_after_show.is_empty() {
            return None;
        }

        let mut slices = Vec::new();
        for raw_line in lines {
            let line = raw_line.strip_suffix(';').unwrap_or(raw_line).trim();
            if line.is_empty() {
                continue;
            }
            if let Some(after_title) = line.strip_prefix("title")
                && after_title.starts_with(char::is_whitespace)
            {
                let t = after_title.trim();
                if t.is_empty() || t.contains(char::is_control) {
                    return None;
                }
                title = Some(t);
                continue;
            }
            let (raw_label, raw_val) = line.split_once(':')?;
            let lbl = raw_label
                .trim()
                .strip_prefix('"')?
                .strip_suffix('"')?
                .trim();
            if lbl.is_empty() || lbl.contains(char::is_control) {
                return None;
            }
            let val: f64 = raw_val.trim().parse().ok()?;
            if !val.is_finite() || val < 0.0 || slices.len() >= 32 {
                return None;
            }
            slices.push((lbl, val));
        }

        let total: f64 = slices.iter().map(|(_, v)| *v).sum();
        if slices.is_empty() || total <= 0.0 {
            return None;
        }
        Some(Self {
            title,
            show_data,
            slices,
        })
    }
}

pub(super) fn render(diagram: &PieDiagram<'_>, width: usize, theme: &Theme) -> Vec<RenderedLine> {
    let mut rows = Vec::new();
    let accent = Style::default().fg(theme.accent);
    let title_style = Style::default()
        .fg(theme.accent)
        .add_modifier(Modifier::BOLD);
    let text_style = Style::default().fg(theme.text);
    let dim = Style::default().fg(theme.text_dim);
    let palette = [
        Style::default().fg(theme.accent),
        Style::default().fg(theme.warning),
        Style::default().fg(theme.success),
        Style::default().fg(theme.link),
        Style::default().fg(theme.error),
    ];

    if let Some(title) = diagram.title {
        rows.push(RenderedLine::hard(Line::from(Span::styled(
            title.to_owned(),
            title_style,
        ))));
    }

    let total: f64 = diagram.slices.iter().map(|(_, v)| *v).sum();
    let max_lbl = diagram
        .slices
        .iter()
        .map(|(l, _)| display_width(l))
        .max()
        .unwrap_or(0)
        .min((width / 2).max(4));

    let suffix_budget = if diagram.show_data { 18 } else { 10 };
    let bar_w = width
        .saturating_sub(max_lbl + 2 + suffix_budget)
        .clamp(4, 24);

    for (idx, &(lbl, val)) in diagram.slices.iter().enumerate() {
        let pct = (val / total) * 100.0;
        let filled = ((val / total) * bar_w as f64).round() as usize;
        let filled = filled.min(bar_w);
        let empty = bar_w - filled;
        let bar_style = palette[idx % palette.len()];

        let lbl_shown = clip_to_width(lbl, max_lbl);
        let lbl_pad = max_lbl.saturating_sub(display_width(&lbl_shown));
        let mut line = Line::default();
        line.push_span(Span::styled(lbl_shown, text_style));
        if lbl_pad > 0 {
            line.push_span(" ".repeat(lbl_pad));
        }
        line.push_span("  ");
        line.push_span(Span::styled("█".repeat(filled), bar_style));
        if empty > 0 {
            line.push_span(Span::styled("░".repeat(empty), dim));
        }
        let suffix = if diagram.show_data {
            if (val - val.round()).abs() < 1e-9 {
                format!("  {pct:5.1}% ({:.0})", val)
            } else {
                format!("  {pct:5.1}% ({val})")
            }
        } else {
            format!("  {pct:5.1}%")
        };
        line.push_span(Span::styled(suffix, accent));
        rows.push(RenderedLine::hard(line));
    }
    rows
}

fn clip_to_width(s: &str, max_w: usize) -> String {
    if display_width(s) <= max_w {
        return s.to_owned();
    }
    if max_w <= 1 {
        return "…".to_owned();
    }
    let mut out = String::new();
    let mut used = 0usize;
    for ch in s.chars() {
        let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + cw + 1 > max_w {
            break;
        }
        out.push(ch);
        used += cw;
    }
    out.push('…');
    out
}
