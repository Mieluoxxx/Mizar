//! GFM 表格解析、水位线列宽分配与多行单元格排版。

use std::borrow::Cow;

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::editor::{char_width, display_width};
use crate::hyperlink::LineLink;

use super::wrap::{append_line_link, wrap_rich_spans_with_prefixes};
use super::{InlineCtx, LinkMeta, RenderedLine, RichSpan};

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

/// 按终端显示列宽裁剪 `Span` 列表，返回裁剪后的 spans 与真实显示宽度（供表格对齐与分栏 Diff 共用）。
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

/// 在 `[mins[c], maxs[c]]` 区间内按 Water-filling（削峰填谷）分配总宽 `target`。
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
        // 只向 `lo + 1` 时实际可扩张的列派发余数，优先补给自然宽更大的列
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

/// 按 Water-filling（「保短缩长」）计算表格各列显示宽度，优先保护短列与表头完整。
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

    // 短列（<= 12）全量保护；宽列按表头宽度适度保护（4..=10），避免被极端长列误伤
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
        // 极窄终端连保护底线都超出时，从保底宽度起用 water-filling 退让
        let min_bounds = vec![usize::from(avail >= cols); cols];
        water_fill_clamped(&min_bounds, &floors, avail)
    }
}

type WrappedCellLine = (Vec<Span<'static>>, Vec<LineLink>, usize);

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
            line: Line::from(clipped),
            soft_wrapped: rl.soft_wrapped,
            links,
        },
        used,
    )
}

/// 将单元格富文本折行到指定列宽；极窄列（`< 4`）安全降级为单行裁剪加省略号。
fn wrap_table_cell(cell_spans: &[RichSpan], col_w: usize) -> Vec<WrappedCellLine> {
    if col_w == 0 {
        return vec![(Vec::new(), Vec::new(), 0)];
    }
    let nat_w = rich_spans_display_width(cell_spans);
    if nat_w <= col_w {
        return vec![clip_rich_spans_to_width(cell_spans, col_w, false)];
    }
    if col_w < 4 {
        return vec![clip_rich_spans_to_width(cell_spans, col_w, true)];
    }

    let wrapped = wrap_rich_spans_with_prefixes(cell_spans.to_vec(), &[], &[], col_w);
    if wrapped.is_empty() {
        return vec![(Vec::new(), Vec::new(), 0)];
    }
    wrapped
        .into_iter()
        .map(|rl| {
            let (clipped, cw) = clip_rendered_line(rl, col_w);
            (clipped.line.spans, clipped.links, cw)
        })
        .collect()
}

fn render_table_fallback_plain(
    parsed_rows: &[Vec<Vec<RichSpan>>],
    max_width: usize,
    border_style: Style,
) -> Vec<RenderedLine> {
    let mut out = Vec::new();
    for (r_idx, row_spans) in parsed_rows.iter().enumerate() {
        let mut joined = Vec::new();
        for (c_idx, cell) in row_spans.iter().enumerate() {
            if c_idx > 0 {
                joined.push(RichSpan::plain(Span::styled(" │ ", border_style)));
            }
            joined.extend(cell.iter().cloned());
        }
        if max_width < 2 {
            let (clipped, links, _) = clip_rich_spans_to_width(&joined, max_width, false);
            out.push(RenderedLine {
                line: Line::from(clipped),
                soft_wrapped: false,
                links,
            });
        } else {
            for rl in wrap_rich_spans_with_prefixes(joined, &[], &[], max_width) {
                out.push(clip_rendered_line(rl, max_width).0);
            }
        }
        if r_idx == 0 {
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
    let header = split_table_row(rows[0]);
    let delim = split_table_row(rows[1]);
    let cols = header.len().max(delim.len()).max(1);
    let aligns: Vec<ColAlign> = (0..cols)
        .map(|i| {
            delim
                .get(i)
                .map(|s| parse_col_align(s))
                .unwrap_or(ColAlign::Left)
        })
        .collect();

    // 先解析每一格的富文本 Span，再基于真实渲染宽度计算列宽与对齐填充，
    // 防止剥除 `` ` `` / `**` 或展开 `[[Pill]]` 后破坏右侧 `│` 边框对齐。
    let mut parsed_rows: Vec<Vec<Vec<RichSpan>>> = Vec::with_capacity(rows.len() - 1);
    let header_style = Style::default()
        .fg(ctx.theme.accent)
        .add_modifier(Modifier::BOLD);
    parsed_rows.push(parse_table_row_spans(&header, cols, header_style, ctx));
    let body_style = Style::default().fg(ctx.theme.text);
    for raw in &rows[2..] {
        let cells = split_table_row(raw);
        parsed_rows.push(parse_table_row_spans(&cells, cols, body_style, ctx));
    }

    let border_style = Style::default().fg(ctx.theme.border);
    let padded_chrome = cols * 3 + 1;
    let compact_chrome = cols + 1;
    let pad_x = if max_width >= padded_chrome + cols {
        1usize
    } else if max_width >= compact_chrome + cols {
        0usize
    } else {
        return render_table_fallback_plain(&parsed_rows, max_width, border_style);
    };

    let chrome = cols + 1 + cols * pad_x * 2;
    let avail = max_width.saturating_sub(chrome);

    let header_widths: Vec<usize> = (0..cols)
        .map(|c| rich_spans_display_width(&parsed_rows[0][c]).max(1))
        .collect();
    let mut nat_widths = vec![1usize; cols];
    for r in &parsed_rows {
        for (c, cell_spans) in r.iter().enumerate() {
            nat_widths[c] = nat_widths[c].max(rich_spans_display_width(cell_spans));
        }
    }
    let col_widths = allocate_table_col_widths(&nat_widths, &header_widths, avail);

    let make_border = |left: &str, mid: &str, right: &str| -> RenderedLine {
        let mut s = String::from(left);
        for (i, w) in col_widths.iter().enumerate() {
            if i > 0 {
                s.push_str(mid);
            }
            s.push_str(&"─".repeat(*w + pad_x * 2));
        }
        s.push_str(right);
        RenderedLine::hard(Line::from(Span::styled(s, border_style)))
    };

    let mut out = Vec::new();
    out.push(make_border("┌", "┬", "┐"));

    for (r_idx, row_spans) in parsed_rows.iter().enumerate() {
        let is_header = r_idx == 0;
        let wrapped_cells: Vec<Vec<WrappedCellLine>> = (0..cols)
            .map(|c_idx| wrap_table_cell(&row_spans[c_idx], col_widths[c_idx]))
            .collect();
        let row_height = wrapped_cells.iter().map(Vec::len).max().unwrap_or(1).max(1);

        for sub_row in 0..row_height {
            let mut spans = vec![Span::styled("│", border_style)];
            let mut row_links: Vec<LineLink> = Vec::new();
            let mut col_cursor = 1usize;
            for c_idx in 0..cols {
                let w = col_widths[c_idx];
                if let Some((cell_line_spans, cell_links, cw)) = wrapped_cells[c_idx].get(sub_row) {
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
                line: Line::from(spans),
                soft_wrapped: false,
                links: row_links,
            });
        }

        if is_header {
            out.push(make_border("├", "┼", "┤"));
        }
    }

    out.push(make_border("└", "┴", "┘"));
    out
}
