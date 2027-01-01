mod table;
pub(crate) use table::TableSelection;

use super::{AssistantRows, TranscriptRenderCache};
use crate::markdown::{CopySource, RenderedLine};
use crate::selection::{LogicalPoint, LogicalRow};

#[derive(Clone, Copy, Debug)]
pub(crate) struct TextAnchor {
    pub item: usize,
    generation: u64,
    paragraph: usize,
    offset: usize,
    user: bool,
    outer_border: bool,
    cell: Option<usize>,
    table_layout_row: Option<usize>,
}

enum Rows<'a> {
    Fixed(&'a [RenderedLine]),
    Stream(&'a AssistantRows),
}

impl Rows<'_> {
    fn len(&self) -> usize {
        match self {
            Self::Fixed(rows) => rows.len(),
            Self::Stream(rows) => rows.len(),
        }
    }

    fn at(&self, i: usize) -> &RenderedLine {
        match self {
            Self::Fixed(rows) => &rows[i],
            Self::Stream(rows) => rows.row_with_part(i).0,
        }
    }
}

fn continuation(row: &RenderedLine) -> bool {
    row.diagram_continuation
        || row.soft_wrapped
        || matches!(row.copy, CopySource::Table { sub_row: 1.., .. })
}

fn outer_border(row: &RenderedLine) -> bool {
    matches!(row.copy, CopySource::TableOuterBorder)
}

fn metrics(row: &RenderedLine, user: bool) -> (u16, usize, usize) {
    match row.copy {
        CopySource::Wrapped { prefix, cells, gap } => {
            let start = row.copy_start(user);
            (start, usize::from(cells) + usize::from(prefix - start), gap)
        }
        _ => (0, row.line.width(), 0),
    }
}

impl TranscriptRenderCache {
    pub(crate) fn current_columns(&self) -> (usize, bool) {
        (self.columns.width, self.columns.has_gutter)
    }

    fn rows(&self, item: usize, generation: u64) -> Option<Rows<'_>> {
        if let Some(stream) = &self.stream
            && stream.generation == generation
        {
            return Some(Rows::Stream(stream));
        }
        let (entry, _) = self.entries.get(&(item, self.columns))?;
        Some(Rows::Fixed(&entry.lines))
    }

    pub(crate) fn capture(
        &self,
        point: LogicalPoint,
        generation: u64,
        user: bool,
    ) -> Option<TextAnchor> {
        let LogicalRow::ChatItem { item, line } = point.row else {
            return None;
        };
        let rows = self.rows(item, generation)?;
        if line >= rows.len() {
            return None;
        }
        let mut first = line;
        while first > 0 && continuation(rows.at(first)) {
            first -= 1;
        }
        let paragraph = (0..first)
            .filter(|&i| !continuation(rows.at(i)) && !outer_border(rows.at(i)))
            .count();
        // Parallel cells wrap independently. Borders and padding have only a
        // display position, so never add other columns to a cell's offset.
        let mut cell = None;
        let mut table_layout_row = None;
        if let CopySource::Table { cells, sub_row, .. } = &rows.at(line).copy {
            cell = cells
                .iter()
                .find(|c| (c.start..c.start.saturating_add(c.width)).contains(&point.col))
                .map(|c| c.index);
            if cell.is_none() {
                table_layout_row = Some(*sub_row);
                first = line;
            }
        }
        let offset = if let Some(c) = rows.at(line).copy.table_cell(cell) {
            c.offset + usize::from(point.col - c.start)
        } else {
            let (prefix, cells, gap) = metrics(rows.at(line), user);
            let mut offset =
                gap + usize::from(point.col.saturating_sub(prefix)).min(cells.saturating_sub(1));
            for i in first..line {
                let (_, cells, gap) = metrics(rows.at(i), user);
                offset += gap + cells;
            }
            offset
        };
        Some(TextAnchor {
            item,
            generation,
            paragraph,
            offset,
            user,
            outer_border: outer_border(rows.at(first)),
            cell,
            table_layout_row,
        })
    }

    pub(crate) fn resolve(
        &self,
        anchor: TextAnchor,
        generation: u64,
        inclusive_end: bool,
    ) -> Option<(LogicalPoint, usize)> {
        if generation != anchor.generation {
            return None;
        }
        let item = anchor.item;
        let rows = self.rows(item, generation)?;
        // The plain table layout omits the two outer borders. Neither border
        // nor extra cell lines may change the ordinal of the following text.
        let mut paragraph = 0;
        let first = (0..rows.len()).find(|&i| {
            if continuation(rows.at(i)) {
                return false;
            }
            let border = outer_border(rows.at(i));
            let found = paragraph == anchor.paragraph && (!border || anchor.outer_border);
            paragraph += usize::from(!border);
            found
        })?;
        if let Some(sub_row) = anchor.table_layout_row {
            let line = (first..rows.len())
                .take(sub_row + 1)
                .take_while(|&i| i == first || continuation(rows.at(i)))
                .last()?;
            let col = anchor
                .offset
                .min(rows.at(line).line.width().saturating_sub(1)) as u16;
            return Some((
                LogicalPoint {
                    row: LogicalRow::ChatItem { item, line },
                    col,
                },
                0,
            ));
        }
        if anchor.cell.is_some() {
            let mut previous = None;
            for line in first..rows.len() {
                let row = rows.at(line);
                if line != first && !continuation(row) {
                    break;
                }
                let Some(cell) = row.copy.table_cell(anchor.cell) else {
                    continue;
                };
                let point = |col| LogicalPoint {
                    row: LogicalRow::ChatItem { item, line },
                    col,
                };
                // A wide character can disappear entirely in a one-column cell.
                // Keep the anchor until it is visible again. Projection skips empty ranges.
                if cell.width == 0 {
                    return Some((point(cell.start), 0));
                }
                if anchor.offset < cell.offset && inclusive_end && previous.is_some() {
                    return previous;
                }
                let offset = anchor.offset.saturating_sub(cell.offset);
                if offset < usize::from(cell.width) {
                    return Some((
                        point(cell.start + offset as u16),
                        cell.offset.saturating_sub(anchor.offset),
                    ));
                }
                previous = Some((point(cell.start + cell.width - 1), 0));
            }
            return previous;
        }
        let mut offset = anchor.offset;
        for line in first..rows.len() {
            let (prefix, cells, gap) = metrics(rows.at(line), anchor.user);
            let leading_spaces = gap.saturating_sub(offset);
            offset = offset.saturating_sub(gap);
            let last = line + 1 == rows.len() || !continuation(rows.at(line + 1));
            // An inclusive end inside a hidden gap belongs before the next word.
            let before_gap = inclusive_end
                && offset >= cells
                && !last
                && offset < cells + metrics(rows.at(line + 1), anchor.user).2;
            if offset < cells || last || before_gap {
                let col = prefix.saturating_add(offset.min(cells.saturating_sub(1)) as u16);
                return Some((
                    LogicalPoint {
                        row: LogicalRow::ChatItem { item, line },
                        col,
                    },
                    leading_spaces,
                ));
            }
            offset -= cells;
        }
        None
    }
}
