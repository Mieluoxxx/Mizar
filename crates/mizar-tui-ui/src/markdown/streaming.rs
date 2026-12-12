//! 围栏代码块状态机与流式增量 Markdown 渲染器。

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::emphasis::EmphasisConfig;
use crate::theme::Theme;

use super::block::{parse_ordered_list, render_markdown_rich, strip_unordered_bullet};
use super::highlight::highlight_code_line;
use super::table::is_table_pair;
use super::wrap::wrap_styled_spans_rich;
use super::{RenderedLine, shift_rendered_lines_links};

pub(super) fn fence_opener(trimmed: &str) -> Option<char> {
    if trimmed.starts_with("```") {
        Some('`')
    } else if trimmed.starts_with("~~~") {
        Some('~')
    } else {
        None
    }
}

#[derive(Debug, Clone)]
pub(super) struct Fence {
    marker: u8,
    len: usize,
    language: String,
}

impl Fence {
    pub(super) fn open(trimmed: &str) -> Option<Self> {
        let marker = fence_opener(trimmed)? as u8;
        let len = trimmed.bytes().take_while(|&b| b == marker).count();
        Some(Self {
            marker,
            len,
            language: trimmed[len..].trim().to_owned(),
        })
    }

    pub(super) fn header(&self, width: usize, theme: &Theme) -> Vec<RenderedLine> {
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

    pub(super) fn render_line(
        &self,
        line: &str,
        width: usize,
        theme: &Theme,
    ) -> (Vec<RenderedLine>, bool) {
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
    tail_start: usize,
    table: Option<super::table::StreamingTable>,
    // 临时分块预览的字节位置、已绘制行数和链接组号。
    preview: (usize, usize, u32),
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

    /// 未闭合的长列表、树或超长单行只重算尾块；闭合或回合结束后走完整语义排版。
    fn update_tail(
        &mut self,
        text: &str,
        width: usize,
        theme: &Theme,
        emphasis: &EmphasisConfig,
    ) -> usize {
        let tail = &text[self.committed..];
        if self.tail_start != self.committed {
            self.table = None;
            self.preview = (0, 0, 0);
            self.tail_start = self.committed;
        }
        if self.in_table && self.fence.is_none() {
            let table = self.table.get_or_insert_with(Default::default);
            if let Some(dirty) = table.update(tail, width, theme, emphasis, &mut self.tail) {
                self.preview = (0, 0, 0);
                shift_rendered_lines_links(&mut self.tail[dirty..], self.committed_max_group);
                return dirty;
            }
        }
        self.table = None;
        let (mut start, keep, mut group) = self.preview;
        self.tail.truncate(keep);
        group = group.max(self.committed_max_group);
        while tail.len() - start > 8192 {
            let edge = tail.floor_char_boundary(start + 4096);
            let end = tail[start..edge]
                .rfind('\n')
                .map_or(edge, |i| start + i + 1);
            let mut rows = self.render_tail_chunk(
                tail[start..end]
                    .strip_suffix('\n')
                    .unwrap_or(&tail[start..end]),
                width,
                theme,
                emphasis,
            );
            group = shift_rendered_lines_links(&mut rows, group);
            self.tail.extend(rows);
            start = end;
            self.preview = (start, self.tail.len(), group);
        }
        let mut rows = self.render_tail_chunk(&tail[start..], width, theme, emphasis);
        shift_rendered_lines_links(&mut rows, group);
        self.tail.extend(rows);
        keep
    }

    fn render_tail_chunk(
        &self,
        tail: &str,
        width: usize,
        theme: &Theme,
        emphasis: &EmphasisConfig,
    ) -> Vec<RenderedLine> {
        match &self.fence {
            Some(fence) => fence.render_line(tail, width, theme).0,
            None => render_markdown_rich(tail, width, theme, emphasis),
        }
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

        if !rows.is_empty() {
            self.committed_max_group =
                shift_rendered_lines_links(&mut rows, self.committed_max_group);
        }
        let dirty = self.update_tail(text, width, theme, emphasis);
        if thinking {
            for row in rows.iter_mut().chain(&mut self.tail[dirty..]) {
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
