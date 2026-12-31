use std::ops::Range;

use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::RenderedLine;

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct TableCell {
    pub start: u16,
    pub width: u16,
    pub offset: usize,
    pub index: usize,
}

#[derive(Debug, Clone, Default)]
pub(crate) enum CopySource {
    #[default]
    Rendered,
    Table {
        sub_row: usize,
        gap: usize,
        prefix: u16,
        cells: Box<[TableCell]>,
    },
    TableOuterBorder,
    Wrapped {
        prefix: u16,
        cells: u16,
        gap: usize,
    },
    Decoration,
    Code {
        range: Range<usize>,
        thinking: bool,
    },
}

impl CopySource {
    pub(crate) fn table_cell(&self, index: Option<usize>) -> Option<TableCell> {
        let Self::Table { cells, .. } = self else {
            return None;
        };
        let i = cells
            .binary_search_by_key(&index?, |cell| cell.index)
            .ok()?;
        Some(cells[i])
    }

    pub(crate) fn indent(&mut self, width: u16) {
        match self {
            Self::Wrapped { prefix, .. } => *prefix = prefix.saturating_add(width),
            Self::Table { cells, prefix, .. } => {
                *prefix = prefix.saturating_add(width);
                for cell in cells {
                    cell.start = cell.start.saturating_add(width);
                }
            }
            _ => {}
        }
    }
}

fn columns(symbol: &str) -> usize {
    if symbol == "\t" { 4 } else { symbol.width() }
}

pub(super) fn wrap_code(
    source: &str,
    spans: Vec<Span<'static>>,
    offset: usize,
    width: usize,
    thinking: bool,
) -> Vec<RenderedLine> {
    let mut rows = Vec::new();
    let mut line = Line::default();
    let mut start = 0;
    let mut col = 0;
    let mut style = Default::default();
    let mut span_end = 0;
    let row = |line, start, end| RenderedLine {
        line,
        soft_wrapped: start != 0,
        copy: CopySource::Code {
            range: offset + start..offset + end,
            thinking,
        },
        ..Default::default()
    };
    if source.len() <= width && source.bytes().all(|b| matches!(b, b' '..=b'~')) {
        return vec![row(Line::from(spans), 0, source.len())];
    }
    let mut spans = spans.iter();
    for (at, symbol) in source.grapheme_indices(true) {
        let w = columns(symbol);
        if col > 0 && col + w > width {
            rows.push(row(std::mem::take(&mut line), start, at));
            start = at;
            col = 0;
        }
        while at >= span_end {
            let Some(span) = spans.next() else { break };
            style = span.style;
            span_end += span.content.len();
        }
        let display = match symbol {
            "\t" => "    ",
            _ if symbol.contains(char::is_control) => continue,
            _ => symbol,
        };
        if let Some(last) = line.spans.last_mut().filter(|span| span.style == style) {
            last.content.to_mut().push_str(display);
        } else {
            line.push_span(Span::styled(display.to_owned(), style));
        }
        col += w;
    }
    rows.push(row(line, start, source.len()));
    rows
}

pub(crate) fn selected_code(source: &str, lo: u16, hi: u16) -> String {
    let mut out = String::new();
    let mut col = 0;
    for symbol in source.graphemes(true) {
        if col > usize::from(hi) {
            break;
        }
        if symbol != "\t" && symbol.contains(char::is_control) {
            continue;
        }
        col += columns(symbol);
        if col > usize::from(lo) {
            out.push_str(symbol);
        }
    }
    out
}
