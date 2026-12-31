use super::{AssistantRows, TranscriptRenderCache};
use crate::markdown::{CopySource, RenderedLine};
use crate::selection::{LogicalPoint, LogicalRow};

#[derive(Clone, Copy, Debug)]
pub(crate) struct TextAnchor {
    pub item: usize,
    generation: u64,
    paragraph: usize,
    offset: usize,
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

fn metrics(row: &RenderedLine) -> (u16, usize, usize) {
    match row.copy {
        CopySource::Wrapped { prefix, cells, gap } => (prefix, usize::from(cells), gap),
        _ => (0, row.line.width(), 0),
    }
}

impl TranscriptRenderCache {
    fn rows(&self, item: usize, generation: u64) -> Option<Rows<'_>> {
        if let Some(stream) = &self.stream
            && stream.generation == generation
        {
            return Some(Rows::Stream(stream));
        }
        let (entry, _) = self.entries.get(&(item, self.columns))?;
        Some(Rows::Fixed(&entry.lines))
    }

    pub(crate) fn capture(&self, point: LogicalPoint, generation: u64) -> Option<TextAnchor> {
        let LogicalRow::ChatItem { item, line } = point.row else {
            return None;
        };
        let rows = self.rows(item, generation)?;
        if line >= rows.len() {
            return None;
        }
        let mut first = line;
        while first > 0 && rows.at(first).soft_wrapped {
            first -= 1;
        }
        let paragraph = (0..first).filter(|&i| !rows.at(i).soft_wrapped).count();
        let (prefix, cells, gap) = metrics(rows.at(line));
        let mut offset =
            gap + usize::from(point.col.saturating_sub(prefix)).min(cells.saturating_sub(1));
        for i in first..line {
            let (_, cells, gap) = metrics(rows.at(i));
            offset += gap + cells;
        }
        Some(TextAnchor {
            item,
            generation,
            paragraph,
            offset,
        })
    }

    pub(crate) fn resolve(&self, anchor: TextAnchor, generation: u64) -> Option<LogicalPoint> {
        if generation != anchor.generation {
            return None;
        }
        let item = anchor.item;
        let rows = self.rows(item, generation)?;
        let first = (0..rows.len())
            .filter(|&i| !rows.at(i).soft_wrapped)
            .nth(anchor.paragraph)?;
        let mut offset = anchor.offset;
        for line in first..rows.len() {
            let (prefix, cells, gap) = metrics(rows.at(line));
            offset = offset.saturating_sub(gap);
            if offset < cells || line + 1 == rows.len() || !rows.at(line + 1).soft_wrapped {
                let col = prefix.saturating_add(offset.min(cells.saturating_sub(1)) as u16);
                return Some(LogicalPoint {
                    row: LogicalRow::ChatItem { item, line },
                    col,
                });
            }
            offset -= cells;
        }
        None
    }
}
