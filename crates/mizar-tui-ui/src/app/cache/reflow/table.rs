use std::collections::BTreeMap;
use std::ops::Range;

use ratatui::{buffer::Buffer, layout::Rect};

use super::{CopySource, LogicalPoint, LogicalRow, TextAnchor, TranscriptRenderCache};
use crate::selection::extract_line_slice;

// A selection within one logical table row may become disjoint on screen.
// Keep the original copy order (including separators) and project each cell
// independently, even if the left endpoint now appears below the right one.
#[derive(Debug, Clone)]
pub(crate) struct TableSelection {
    pub text: String,
    ranges: BTreeMap<usize, Range<usize>>,
    pub highlights: BTreeMap<LogicalRow, Vec<Range<u16>>>,
}

impl TranscriptRenderCache {
    pub(crate) fn capture_table(
        &self,
        start: TextAnchor,
        end: TextAnchor,
        from: LogicalPoint,
        to: LogicalPoint,
    ) -> Option<Box<TableSelection>> {
        if start.item != end.item || start.paragraph != end.paragraph {
            return None;
        }
        let (LogicalRow::ChatItem { item, line: lo }, LogicalRow::ChatItem { line: hi, .. }) =
            (from.row, to.row)
        else {
            return None;
        };
        let rows = self.rows(item, start.generation)?;
        let CopySource::Table { .. } = &rows.at(lo).copy else {
            return None;
        };
        let width = self.columns.width as u16;
        let mut scratch = Buffer::empty(Rect::new(0, 0, width, 1));
        let mut text = String::new();
        let mut ranges = BTreeMap::new();
        for line in lo..=hi {
            let row = rows.at(line);
            let CopySource::Table { cells, gap, .. } = &row.copy else {
                return None;
            };
            let left = (if line == lo { from.col } else { 0 }).max(row.copy_start(false));
            let right = if line == hi {
                to.col.saturating_add(1)
            } else {
                width
            };
            let clean = extract_line_slice(&mut scratch, &row.line, width, left, right - 1);
            if line != lo {
                if !row.soft_wrapped {
                    text.push('\n');
                } else if !clean.is_empty() {
                    text.extend(std::iter::repeat_n(' ', *gap));
                }
            }
            text.push_str(&clean);
            for cell in cells {
                let a = left.saturating_sub(cell.start);
                let b = right.saturating_sub(cell.start).min(cell.width);
                if a < b {
                    let start = cell.offset + usize::from(a);
                    ranges.entry(cell.index).or_insert(start..start).end =
                        cell.offset + usize::from(b);
                }
            }
        }
        // Whitespace alone uses the ordinary hidden-gap selection semantics.
        if text.trim().is_empty() {
            return None;
        }
        (!ranges.is_empty()).then(|| {
            Box::new(TableSelection {
                text,
                ranges,
                highlights: BTreeMap::new(),
            })
        })
    }

    pub(crate) fn project_table(
        &self,
        table: &mut TableSelection,
        anchor: TextAnchor,
        point: LogicalPoint,
    ) {
        table.highlights.clear();
        let LogicalRow::ChatItem { item, line } = point.row else {
            return;
        };
        let Some(rows) = self.rows(item, anchor.generation) else {
            return;
        };
        let CopySource::Table { sub_row, .. } = rows.at(line).copy else {
            return;
        };
        let first = line - sub_row;
        for line in first..rows.len() {
            let CopySource::Table { sub_row, cells, .. } = &rows.at(line).copy else {
                break;
            };
            if *sub_row != line - first {
                break;
            }
            for cell in cells {
                let Some(range) = table.ranges.get(&cell.index) else {
                    continue;
                };
                let a = range.start.saturating_sub(cell.offset);
                let b = range
                    .end
                    .saturating_sub(cell.offset)
                    .min(usize::from(cell.width));
                if a < b {
                    table
                        .highlights
                        .entry(LogicalRow::ChatItem { item, line })
                        .or_default()
                        .push(cell.start + a as u16..cell.start + b as u16);
                }
            }
        }
    }
}
