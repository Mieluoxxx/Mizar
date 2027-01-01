use std::borrow::Cow;

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::editor::{char_width, display_width};
use crate::hyperlink::LineLink;

use super::code::TableCell;
use super::wrap::{append_line_link, wrap_rich_spans_with_prefixes};
use super::{CopySource, InlineCtx, LinkMeta, RenderedLine, RichSpan};

pub(super) fn is_table_pair(header: &str, delim: &str) -> bool {
    if !header.contains('|') {
        return false;
    }
    let t = delim.trim();
    if t.is_empty() || !t.contains('-') {
        return false;
    }
    let cells = split_table_row(t);
    !cells.is_empty()
        && cells.iter().all(|c| {
            let c = c.trim();
            !c.is_empty() && c.chars().all(|ch| matches!(ch, '-' | ':'))
        })
}

fn split_table_row(line: &str) -> Vec<&str> {
    let mut s = line.trim();
    if let Some(stripped) = s.strip_prefix('|') {
        s = stripped;
    }
    if let Some(stripped) = s.strip_suffix('|') {
        s = stripped;
    }
    s.split('|').map(str::trim).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ColAlign {
    Left,
    Center,
    Right,
}

fn parse_col_align(cell: &str) -> ColAlign {
    let t = cell.trim();
    let left = t.starts_with(':');
    let right = t.ends_with(':');
    match (left, right) {
        (true, true) => ColAlign::Center,
        (false, true) => ColAlign::Right,
        _ => ColAlign::Left,
    }
}

pub(crate) fn spans_display_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(|s| display_width(&s.content)).sum()
}

pub(super) fn rich_spans_display_width(spans: &[RichSpan]) -> usize {
    spans.iter().map(|s| display_width(&s.span.content)).sum()
}

fn clip_spans_iter<'a>(
    spans: impl IntoIterator<Item = (&'a Span<'static>, Option<&'a LinkMeta>)>,
    max_w: usize,
    add_ellipsis: bool,
) -> (Vec<Span<'static>>, Vec<LineLink>, usize) {
    let limit = if add_ellipsis && max_w >= 2 {
        max_w.saturating_sub(1)
    } else {
        max_w
    };
    let mut used = 0usize;
    let mut out = Vec::new();
    let mut links = Vec::new();
    let mut last_style = Style::default();
    'outer: for (sp, link) in spans {
        last_style = sp.style;
        let start_col = used;
        let mut part = String::new();
        for ch in sp.content.chars() {
            let cw = char_width(ch);
            if cw > 0 && used + cw > limit {
                if !part.is_empty() {
                    if let Some(link) = link {
                        append_line_link(&mut links, start_col, used, link);
                    }
                    out.push(Span::styled(part, sp.style));
                }
                break 'outer;
            }
            part.push(ch);
            used += cw;
        }
        if !part.is_empty() {
            if let Some(link) = link {
                append_line_link(&mut links, start_col, used, link);
            }
            out.push(Span::styled(part, sp.style));
        }
    }
    if add_ellipsis && max_w >= 2 {
        out.push(Span::styled("…", last_style));
        used += 1;
    }
    (out, links, used)
}

pub(crate) fn clip_spans_to_width(
    spans: &[Span<'static>],
    max_w: usize,
    add_ellipsis: bool,
) -> (Vec<Span<'static>>, usize) {
    let total = spans_display_width(spans);
    if total <= max_w {
        return (spans.to_vec(), total);
    }
    let (out, _, used) = clip_spans_iter(spans.iter().map(|s| (s, None)), max_w, add_ellipsis);
    (out, used)
}

fn clip_rich_spans_to_width(
    spans: &[RichSpan],
    max_w: usize,
    add_ellipsis: bool,
) -> (Vec<Span<'static>>, Vec<LineLink>, usize) {
    let total = rich_spans_display_width(spans);
    if total <= max_w {
        let mut links = Vec::new();
        let mut col = 0usize;
        let mut out = Vec::with_capacity(spans.len());
        for rs in spans {
            let w = display_width(&rs.span.content);
            if let Some(link) = &rs.link {
                append_line_link(&mut links, col, col + w, link);
            }
            col += w;
            out.push(rs.span.clone());
        }
        return (out, links, total);
    }
    clip_spans_iter(
        spans.iter().map(|rs| (&rs.span, rs.link.as_ref())),
        max_w,
        add_ellipsis,
    )
}

fn parse_table_row_spans(
    cells: &[&str],
    cols: usize,
    base_style: Style,
    ctx: &mut InlineCtx<'_>,
) -> Vec<Vec<RichSpan>> {
    (0..cols)
        .map(|i| {
            let raw = cells.get(i).copied().unwrap_or("");
            let normalized: Cow<'_, str> = if raw.contains('\t') {
                Cow::Owned(raw.replace('\t', " "))
            } else {
                Cow::Borrowed(raw)
            };
            ctx.parse(&normalized, base_style, false, false)
        })
        .collect()
}

fn water_fill_clamped(mins: &[usize], maxs: &[usize], target: usize) -> Vec<usize> {
    let cols = mins.len();
    if cols == 0 {
        return Vec::new();
    }
    let min_sum: usize = mins.iter().sum();
    if target <= min_sum {
        return mins.to_vec();
    }
    let max_sum: usize = maxs.iter().sum();
    if target >= max_sum {
        return maxs.to_vec();
    }

    let mut lo = 0usize;
    let mut hi = *maxs.iter().max().unwrap_or(&0);
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        let s: usize = (0..cols).map(|c| mid.clamp(mins[c], maxs[c])).sum();
        if s <= target {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }

    let mut widths: Vec<usize> = (0..cols).map(|c| lo.clamp(mins[c], maxs[c])).collect();
    let rem = target.saturating_sub(widths.iter().sum::<usize>());
    if rem > 0 {
        let mut candidates: Vec<usize> = (0..cols)
            .filter(|&c| widths[c] < maxs[c] && lo >= mins[c])
            .collect();
        candidates.sort_by(|&a, &b| maxs[b].cmp(&maxs[a]).then_with(|| a.cmp(&b)));
        for c in candidates.into_iter().take(rem) {
            widths[c] += 1;
        }
    }
    widths
}

fn allocate_table_col_widths(
    nat_widths: &[usize],
    header_widths: &[usize],
    avail: usize,
) -> Vec<usize> {
    let cols = nat_widths.len();
    if cols == 0 {
        return Vec::new();
    }
    let desired: Vec<usize> = nat_widths.iter().map(|&w| w.max(1)).collect();
    if desired.iter().map(|&w| w.max(3)).sum::<usize>() <= avail {
        return desired.into_iter().map(|w| w.max(3)).collect();
    }
    if desired.iter().sum::<usize>() <= avail {
        return desired;
    }

    const SHORT_COL_PROTECT: usize = 12;
    const HEADER_PROTECT_MAX: usize = 10;
    let floors: Vec<usize> = (0..cols)
        .map(|c| {
            if desired[c] <= SHORT_COL_PROTECT {
                desired[c]
            } else {
                header_widths[c]
                    .clamp(4, HEADER_PROTECT_MAX)
                    .min(desired[c])
            }
        })
        .collect();

    if floors.iter().sum::<usize>() <= avail {
        water_fill_clamped(&floors, &desired, avail)
    } else {
        let min_bounds = vec![usize::from(avail >= cols); cols];
        water_fill_clamped(&min_bounds, &floors, avail)
    }
}

type WrappedCellLine = (Vec<Span<'static>>, Vec<LineLink>, usize, usize);

fn clip_rendered_line(rl: RenderedLine, max_w: usize) -> (RenderedLine, usize) {
    let cw = spans_display_width(&rl.line.spans);
    if cw <= max_w {
        return (rl, cw);
    }
    let (clipped, used) = clip_spans_to_width(&rl.line.spans, max_w, false);
    let links = rl
        .links
        .iter()
        .filter_map(|l| l.clipped(used.min(u16::MAX as usize) as u16))
        .collect();
    (
        RenderedLine {
            diagram: None,
            diagram_continuation: false,
            formulas: Vec::new(),
            copy: Default::default(),
            line: Line::from(clipped),
            soft_wrapped: rl.soft_wrapped,
            links,
        },
        used,
    )
}

fn wrap_table_cell(cell_spans: &[RichSpan], col_w: usize) -> Vec<WrappedCellLine> {
    if col_w == 0 {
        return vec![(Vec::new(), Vec::new(), 0, 0)];
    }
    let nat_w = rich_spans_display_width(cell_spans);
    if nat_w <= col_w || col_w < 4 {
        let (spans, links, width) = clip_rich_spans_to_width(cell_spans, col_w, nat_w > col_w);
        return vec![(spans, links, width, 0)];
    }

    let wrapped = wrap_rich_spans_with_prefixes(cell_spans.to_vec(), &[], &[], col_w);
    if wrapped.is_empty() {
        return vec![(Vec::new(), Vec::new(), 0, 0)];
    }
    wrapped
        .into_iter()
        .map(|rl| {
            let gap = match rl.copy {
                CopySource::Wrapped { gap, .. } => gap,
                _ => 0,
            };
            let (clipped, cw) = clip_rendered_line(rl, col_w);
            (clipped.line.spans, clipped.links, cw, gap)
        })
        .collect()
}

fn render_table_fallback_plain(
    parsed_rows: &[Vec<Vec<RichSpan>>],
    max_width: usize,
    border_style: Style,
    header: bool,
) -> Vec<RenderedLine> {
    let mut out = Vec::new();
    for (r_idx, row_spans) in parsed_rows.iter().enumerate() {
        let mut joined = Vec::new();
        let mut ranges = Vec::with_capacity(row_spans.len());
        let mut cursor = 0;
        for (c_idx, cell) in row_spans.iter().enumerate() {
            if c_idx > 0 {
                joined.push(RichSpan::plain(Span::styled(" │ ", border_style)));
                cursor += 3;
            }
            let end = cursor + rich_spans_display_width(cell);
            ranges.push(cursor..end);
            cursor = end;
            joined.extend(cell.iter().cloned());
        }
        // The plain renderer wraps the joined text. Keep just the cells that
        // intersect each display line, including the source gap before it.
        let mut offset = 0;
        let mut first = 0;
        let lines = if max_width < 2 {
            let (clipped, links, _) = clip_rich_spans_to_width(&joined, max_width, false);
            vec![RenderedLine {
                line: Line::from(clipped),
                links,
                ..Default::default()
            }]
        } else {
            wrap_rich_spans_with_prefixes(joined, &[], &[], max_width)
        };
        for (sub_row, rl) in lines.into_iter().enumerate() {
            let gap = match rl.copy {
                CopySource::Wrapped { gap, .. } => gap,
                _ => 0,
            };
            offset += gap;
            let source_width = rl.line.width();
            let (mut line, width) = clip_rendered_line(rl, max_width);
            let end = offset + width;
            while first < ranges.len() && ranges[first].end <= offset {
                first += 1;
            }
            let mut cells = Vec::new();
            for (index, range) in ranges.iter().enumerate().skip(first) {
                if range.start >= end {
                    break;
                }
                let left = range.start.max(offset);
                let right = range.end.min(end);
                if left < right {
                    cells.push(TableCell {
                        index,
                        start: (left - offset) as u16,
                        width: (right - left) as u16,
                        offset: left - range.start,
                    });
                }
            }
            line.copy = CopySource::Table {
                sub_row,
                gap,
                prefix: 0,
                cells: cells.into_boxed_slice(),
            };
            out.push(line);
            offset += source_width;
        }
        if header && r_idx == 0 {
            out.push(RenderedLine::hard(Line::from(Span::styled(
                "─".repeat(max_width),
                border_style,
            ))));
        }
    }
    out
}

pub(super) fn render_table_block(
    rows: &[&str],
    max_width: usize,
    ctx: &mut InlineCtx<'_>,
) -> Vec<RenderedLine> {
    let mut table = TableRows::new(rows[0], rows[1], ctx);
    for raw in &rows[2..] {
        table.append(raw, ctx);
    }
    let mut out = Vec::new();
    table.render(max_width, ctx, &mut out);
    out
}

#[derive(Debug, Clone, Default)]
struct TableRows {
    aligns: Vec<ColAlign>,
    parsed: Vec<Vec<Vec<RichSpan>>>,
    natural: Vec<usize>,
    widths: Vec<usize>,
    painted: usize,
    before_last: usize,
}

impl TableRows {
    fn new(header: &str, delim: &str, ctx: &mut InlineCtx<'_>) -> Self {
        let header = split_table_row(header);
        let delim = split_table_row(delim);
        let cols = header.len().max(delim.len()).max(1);
        let aligns: Vec<ColAlign> = (0..cols)
            .map(|i| {
                delim
                    .get(i)
                    .map(|s| parse_col_align(s))
                    .unwrap_or(ColAlign::Left)
            })
            .collect();
        let header_style = Style::default()
            .fg(ctx.theme.accent)
            .add_modifier(Modifier::BOLD);
        let first = parse_table_row_spans(&header, cols, header_style, ctx);
        let natural = first
            .iter()
            .map(|spans| rich_spans_display_width(spans).max(1))
            .collect();
        Self {
            aligns,
            parsed: vec![first],
            natural,
            ..Default::default()
        }
    }

    fn append(&mut self, raw: &str, ctx: &mut InlineCtx<'_>) {
        let cells = split_table_row(raw);
        let row = parse_table_row_spans(
            &cells,
            self.aligns.len(),
            Style::default().fg(ctx.theme.text),
            ctx,
        );
        for (natural, cell) in self.natural.iter_mut().zip(&row) {
            *natural = (*natural).max(rich_spans_display_width(cell));
        }
        self.parsed.push(row);
    }

    fn render(
        &mut self,
        max_width: usize,
        ctx: &InlineCtx<'_>,
        out: &mut Vec<RenderedLine>,
    ) -> usize {
        let parsed_rows = &self.parsed;
        let aligns = &self.aligns;
        let cols = aligns.len();
        let border_style = Style::default().fg(ctx.theme.border);
        let padded_chrome = cols * 3 + 1;
        let compact_chrome = cols + 1;
        let pad_x = if max_width >= padded_chrome + cols {
            1usize
        } else if max_width >= compact_chrome + cols {
            0usize
        } else {
            let start = out.len();
            for (idx, row) in parsed_rows.iter().enumerate().skip(self.painted) {
                self.before_last = out.len();
                out.extend(render_table_fallback_plain(
                    std::slice::from_ref(row),
                    max_width,
                    border_style,
                    idx == 0,
                ));
            }
            self.painted = parsed_rows.len();
            return start;
        };

        let chrome = cols + 1 + cols * pad_x * 2;
        let avail = max_width.saturating_sub(chrome);

        let header_widths: Vec<usize> = (0..cols)
            .map(|c| rich_spans_display_width(&parsed_rows[0][c]).max(1))
            .collect();
        let col_widths = allocate_table_col_widths(&self.natural, &header_widths, avail);
        if self.widths != col_widths {
            self.widths.clone_from(&col_widths);
            out.clear();
            self.painted = 0;
        }
        let start = out.len();
        let make_border = |left: &str, mid: &str, right: &str, copy| -> RenderedLine {
            let mut s = String::from(left);
            for (i, w) in col_widths.iter().enumerate() {
                if i > 0 {
                    s.push_str(mid);
                }
                s.push_str(&"─".repeat(*w + pad_x * 2));
            }
            s.push_str(right);
            let mut line = RenderedLine::hard(Line::from(Span::styled(s, border_style)));
            line.copy = copy;
            line
        };
        if self.painted == 0 {
            out.push(make_border("┌", "┬", "┐", CopySource::TableOuterBorder));
        }
        for (r_idx, row_spans) in parsed_rows.iter().enumerate().skip(self.painted) {
            self.before_last = out.len();
            let is_header = r_idx == 0;
            let wrapped_cells: Vec<Vec<WrappedCellLine>> = (0..cols)
                .map(|c_idx| wrap_table_cell(&row_spans[c_idx], col_widths[c_idx]))
                .collect();
            let row_height = wrapped_cells.iter().map(Vec::len).max().unwrap_or(1).max(1);

            let mut offsets = vec![0usize; cols];
            for sub_row in 0..row_height {
                let mut spans = vec![Span::styled("│", border_style)];
                let mut row_links: Vec<LineLink> = Vec::new();
                let mut cells = Vec::new();
                let mut col_cursor = 1usize;
                for c_idx in 0..cols {
                    let w = col_widths[c_idx];
                    if let Some((cell_line_spans, cell_links, cw, gap)) =
                        wrapped_cells[c_idx].get(sub_row)
                    {
                        let pad = w.saturating_sub(*cw);
                        let (left_pad, right_pad) = match aligns[c_idx] {
                            ColAlign::Left => (0, pad),
                            ColAlign::Right => (pad, 0),
                            ColAlign::Center => (pad / 2, pad - pad / 2),
                        };
                        if pad_x + left_pad > 0 {
                            spans.push(Span::raw(" ".repeat(pad_x + left_pad)));
                        }
                        let cell_col_offset =
                            (col_cursor + pad_x + left_pad).min(u16::MAX as usize) as u16;
                        // A compact cell can contain only padding or an ellipsis.
                        // Keep its position without treating either as source text.
                        let ellipsis =
                            (2..4).contains(&w) && rich_spans_display_width(&row_spans[c_idx]) > w;
                        let visible = cw.saturating_sub(usize::from(ellipsis));
                        cells.push(TableCell {
                            start: cell_col_offset
                                .saturating_sub(u16::from(*cw == 0 && left_pad > 0)),
                            width: visible.min(u16::MAX as usize) as u16,
                            offset: offsets[c_idx] + gap,
                            index: c_idx,
                        });
                        offsets[c_idx] += gap + cw;
                        for link in cell_links {
                            row_links.push(link.shifted(cell_col_offset));
                        }
                        spans.extend(cell_line_spans.iter().cloned());
                        if right_pad + pad_x > 0 {
                            spans.push(Span::raw(" ".repeat(right_pad + pad_x)));
                        }
                    } else {
                        spans.push(Span::raw(" ".repeat(pad_x + w + pad_x)));
                    }
                    spans.push(Span::styled("│", border_style));
                    col_cursor += pad_x + w + pad_x + 1;
                }
                out.push(RenderedLine {
                    diagram: None,
                    diagram_continuation: false,
                    formulas: Vec::new(),
                    copy: CopySource::Table {
                        sub_row,
                        prefix: 0,
                        gap: 0,
                        cells: cells.into_boxed_slice(),
                    },
                    line: Line::from(spans),
                    soft_wrapped: false,
                    links: row_links,
                });
            }

            if is_header {
                out.push(make_border("├", "┼", "┤", CopySource::Rendered));
            }
        }
        self.painted = parsed_rows.len();
        out.push(make_border("└", "┴", "┘", CopySource::TableOuterBorder));
        start
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct StreamingTable {
    rows: TableRows,
    consumed: usize,
    next_group: u32,
    stable_height: usize,
}

impl StreamingTable {
    pub fn update(
        &mut self,
        text: &str,
        width: usize,
        theme: &crate::theme::Theme,
        emphasis: &crate::emphasis::EmphasisConfig,
        out: &mut Vec<RenderedLine>,
        view: super::MarkdownView<'_>,
    ) -> Option<usize> {
        let mut ctx = InlineCtx {
            math: true,
            theme,
            emphasis,
            next_link_group: &mut self.next_group,
        };
        if self.consumed == 0 {
            let (header, rest) = text.split_once('\n')?;
            let (delim, rest) = rest.split_once('\n')?;
            if !is_table_pair(header, delim) {
                return None;
            }
            self.rows = TableRows::new(header, delim, &mut ctx);
            self.consumed = text.len() - rest.len();
        }
        while let Some((line, _)) = text[self.consumed..].split_once('\n') {
            if !line.contains('|') {
                return None;
            }
            self.rows.append(line, &mut ctx);
            self.consumed += line.len() + 1;
        }
        out.truncate(self.stable_height);
        let pending = &text[self.consumed..];
        let pending_row = pending.contains('|');
        let natural = self.rows.natural.clone();
        let group = *ctx.next_link_group;
        if pending_row {
            self.rows.append(pending, &mut ctx);
        }
        let dirty = self.rows.render(width, &ctx, out);
        if pending_row {
            self.stable_height = self.rows.before_last;
            self.rows.parsed.pop();
            self.rows.painted -= 1;
            self.rows.natural = natural;
            *ctx.next_link_group = group;
        } else {
            self.stable_height = out.len() - usize::from(!self.rows.widths.is_empty());
            let mut suffix = super::block::render_with_view(
                pending,
                width,
                theme,
                emphasis,
                super::MarkdownView {
                    offset: view.offset + self.consumed,
                    ..view
                },
            );
            super::shift_rendered_lines_links(&mut suffix, group);
            out.extend(suffix);
        }
        Some(dirty)
    }
}
