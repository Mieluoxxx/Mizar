use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::emphasis::EmphasisConfig;
use crate::theme::Theme;

use super::block::{parse_ordered_list, render_with_view, strip_unordered_bullet};
use super::highlight::highlight_code_line;
use super::table::is_table_pair;
use super::wrap::wrap_styled_spans_rich;
use super::{MarkdownView, RenderedLine, shift_rendered_lines_links};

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
    pub(super) friendly: bool,
    thinking: bool,
}

pub(super) fn mark_chrome(friendly: bool, rows: &mut [RenderedLine]) {
    if friendly {
        for row in rows {
            row.copy = super::CopySource::Decoration;
        }
    }
}

pub(super) fn footer(friendly: bool, theme: &Theme) -> RenderedLine {
    let mut row = RenderedLine::hard(Line::styled("└─", Style::default().fg(theme.text_dim)));
    mark_chrome(friendly, std::slice::from_mut(&mut row));
    row
}

impl Fence {
    pub(super) fn open(trimmed: &str, view: MarkdownView<'_>) -> Option<Self> {
        let marker = fence_opener(trimmed)? as u8;
        let len = trimmed.bytes().take_while(|&b| b == marker).count();
        Some(Self {
            friendly: view.mode == mizar_client_core::InteractionMode::CopyFriendly,
            thinking: view.thinking,
            marker,
            len,
            language: trimmed[len..].trim().to_owned(),
        })
    }

    pub(super) fn is_mermaid(&self) -> bool {
        self.language.eq_ignore_ascii_case("mermaid")
    }

    pub(super) fn closes(&self, line: &str) -> bool {
        let trimmed = line.trim_start();
        let n = trimmed.bytes().take_while(|&b| b == self.marker).count();
        n >= self.len && trimmed[n..].trim().is_empty()
    }

    pub(super) fn header(&self, width: usize, theme: &Theme) -> Vec<RenderedLine> {
        let lang = if self.language.is_empty() {
            "code"
        } else {
            &self.language
        };
        let mut rows = wrap_styled_spans_rich(
            vec![Span::styled(
                format!("┌─ {lang}"),
                Style::default().fg(theme.text_dim),
            )],
            None,
            None,
            width,
        );
        mark_chrome(self.friendly, &mut rows);
        rows
    }

    pub(super) fn render_line(
        &self,
        line: &str,
        offset: usize,
        width: usize,
        theme: &Theme,
    ) -> (Vec<RenderedLine>, bool) {
        if self.closes(line) {
            return (vec![footer(self.friendly, theme)], true);
        }
        if self.friendly {
            let line = line.strip_suffix('\r').unwrap_or(line);
            let spans = highlight_code_line(line, &self.language, theme);
            return (
                super::code::wrap_code(line, spans, offset, width, self.thinking),
                false,
            );
        }
        let dim = Style::default().fg(theme.text_dim);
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

#[derive(Debug, Default, Clone)]
pub(crate) struct StreamingMarkdown {
    scanned: usize,
    line_start: usize,
    committed: usize,
    fence: Option<Fence>,
    math_end: Option<(&'static str, usize)>,
    mermaid_start: Option<(usize, usize)>,
    pending_header: Option<std::ops::Range<usize>>,
    in_table: bool,
    tree: bool,
    committed_max_group: u32,
    blocks: Vec<(usize, Box<[RenderedLine]>)>,
    tail: Vec<RenderedLine>,
    tail_start: usize,
    table: Option<super::table::StreamingTable>,
    preview: (usize, usize, u32),
}

impl StreamingMarkdown {
    pub(crate) fn committed_rows(&self) -> usize {
        self.blocks.last().map_or(0, |b| b.0)
    }

    pub(crate) fn len(&self) -> usize {
        self.committed_rows() + self.tail.len()
    }

    pub(crate) fn row(&self, row: usize) -> &RenderedLine {
        let i = self.blocks.partition_point(|(end, _)| *end <= row);
        let start = i.checked_sub(1).map_or(0, |j| self.blocks[j].0);
        self.blocks
            .get(i)
            .map_or_else(|| &self.tail[row - start], |(_, rows)| &rows[row - start])
    }

    fn truncate_rows(&mut self, rows: &mut Vec<RenderedLine>, keep: usize) {
        let committed = self.committed_rows();
        if keep >= committed {
            rows.truncate(keep - committed);
            return;
        }
        rows.clear();
        let block = self.blocks.partition_point(|(end, _)| *end <= keep);
        self.blocks.truncate(block + 1);
        if let Some((_, lines)) = self.blocks.pop() {
            let prefix = keep - self.blocks.last().map_or(0, |b| b.0);
            if prefix > 0 {
                let mut lines = lines.into_vec();
                lines.truncate(prefix);
                self.blocks.push((keep, lines.into_boxed_slice()));
            }
        }
    }

    fn update_tail(
        &mut self,
        text: &str,
        width: usize,
        theme: &Theme,
        emphasis: &EmphasisConfig,
        view: MarkdownView<'_>,
    ) -> usize {
        let tail = &text[self.committed..];
        if self.tail_start != self.committed {
            self.table = None;
            self.preview = (0, 0, 0);
            self.tail_start = self.committed;
        }
        if self.in_table && self.fence.is_none() {
            let table = self.table.get_or_insert_with(Default::default);
            if let Some(dirty) = table.update(
                tail,
                width,
                theme,
                emphasis,
                &mut self.tail,
                MarkdownView {
                    offset: self.committed,
                    ..view
                },
            ) {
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
                start,
                width,
                theme,
                emphasis,
                view,
            );
            group = shift_rendered_lines_links(&mut rows, group);
            self.tail.extend(rows);
            start = end;
            self.preview = (start, self.tail.len(), group);
        }
        let mut rows = self.render_tail_chunk(&tail[start..], start, width, theme, emphasis, view);
        shift_rendered_lines_links(&mut rows, group);
        self.tail.extend(rows);
        keep
    }

    fn render_tail_chunk(
        &self,
        tail: &str,
        start: usize,
        width: usize,
        theme: &Theme,
        emphasis: &EmphasisConfig,
        view: MarkdownView<'_>,
    ) -> Vec<RenderedLine> {
        match &self.fence {
            Some(fence) => {
                let mut rows = fence
                    .render_line(tail, self.committed + start, width, theme)
                    .0;
                if start > 0
                    && let Some(first) = rows.first_mut()
                {
                    first.soft_wrapped = true;
                }
                rows
            }
            None => render_with_view(
                tail,
                width,
                theme,
                emphasis,
                MarkdownView {
                    offset: self.committed + start,
                    ..view
                },
            ),
        }
    }

    pub(crate) fn update(
        &mut self,
        text: &str,
        width: usize,
        theme: &Theme,
        emphasis: &EmphasisConfig,
        view: MarkdownView<'_>,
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
                let (code, closed) = fence.render_line(line, start, width, theme);
                if closed && let Some((body, first)) = self.mermaid_start.take() {
                    let preview = fence.mermaid_rows(text, body..start, view, width, theme);
                    self.truncate_rows(&mut rows, first);
                    rows.extend(preview);
                } else {
                    rows.extend(code);
                }
                if closed {
                    self.fence = None;
                }
                self.committed = end + 1;
                safe = self.committed;
                continue;
            }
            if let Some((close, opener)) = self.math_end {
                if line.trim() == close {
                    self.math_end = None;
                    safe = end + 1;
                    continue;
                }
                if !super::math::boundary(line) && start - opener <= super::math::MAX_BODY {
                    continue;
                }
                self.math_end = None;
            }
            if let Some(close) = super::math::closer(line) {
                self.math_end = Some((close, start));
                self.pending_header = None;
                self.in_table = false;
                self.tree = false;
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
            if let Some(fence) = Fence::open(trimmed, view) {
                if self.committed < start {
                    rows.extend(render_with_view(
                        &text[self.committed..start - 1],
                        width,
                        theme,
                        emphasis,
                        MarkdownView {
                            offset: self.committed,
                            ..view
                        },
                    ));
                }
                if fence.is_mermaid() {
                    self.mermaid_start =
                        Some((end + 1, self.blocks.last().map_or(0, |b| b.0) + rows.len()));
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
            if self.pending_header.is_none() && !bullet && !self.tree {
                safe = end + 1;
            }
        }
        if self.committed < safe {
            rows.extend(render_with_view(
                &text[self.committed..safe - 1],
                width,
                theme,
                emphasis,
                MarkdownView {
                    offset: self.committed,
                    ..view
                },
            ));
            self.committed = safe;
        }

        if !rows.is_empty() {
            self.committed_max_group =
                shift_rendered_lines_links(&mut rows, self.committed_max_group);
        }
        let dirty = self.update_tail(text, width, theme, emphasis, view);
        if view.thinking {
            for row in rows.iter_mut().chain(&mut self.tail[dirty..]) {
                row.style_reasoning(theme);
            }
        }
        if !rows.is_empty() {
            let end = self.blocks.last().map_or(0, |b| b.0) + rows.len();
            self.blocks.push((end, rows.into_boxed_slice()));
        }
        self.scanned = text.len();
    }
}
