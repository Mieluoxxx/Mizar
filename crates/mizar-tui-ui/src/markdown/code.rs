//! 代码按显示列断行，保留每行在原消息里的字节范围。复制时不经过屏幕缓冲区。

use std::ops::Range;

use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::RenderedLine;

#[derive(Debug, Clone, Default)]
pub(crate) enum CopySource {
    #[default]
    Rendered,
    Decoration,
    Code {
        range: Range<usize>,
        thinking: bool,
    },
}

fn columns(symbol: &str) -> usize {
    if symbol == "\t" { 4 } else { symbol.width() }
}

/// 避免段落折行时丢掉词间空格。高亮只提供样式，位置以原文的字素为准。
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
    // 常见短行直接复用高亮结果，不必重新拼接每个字素。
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

/// 首尾行只取选中的列。宽字符与制表符按完整字素复制。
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
