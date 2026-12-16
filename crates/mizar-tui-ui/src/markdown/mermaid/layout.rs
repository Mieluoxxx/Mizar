//! Layered flowchart layout (horizontal for LR/RL, vertical for TD/TB/BT) with graceful fallback.
//! Only draw a connector if its endpoints are unambiguous.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::parse::{Direction, Edge, Graph, Node, NodeShape};
use crate::editor::display_width;
use crate::markdown::{RenderedLine, wrap_styled_spans_rich};
use crate::theme::Theme;

impl Node<'_> {
    fn title(&self) -> String {
        match self.shape {
            NodeShape::Decision => format!("◇ {}", self.label),
            NodeShape::Circle => format!("◎ {}", self.label),
            NodeShape::Database => format!("≡ {}", self.label),
            NodeShape::Rect | NodeShape::Rounded | NodeShape::Subroutine => self.label.to_string(),
        }
    }

    fn box_chars(&self) -> (char, char, char, char, &'static str) {
        match self.shape {
            NodeShape::Rounded | NodeShape::Circle | NodeShape::Decision => {
                ('╭', '╮', '╰', '╯', "│")
            }
            NodeShape::Subroutine => ('┌', '┐', '└', '┘', "║"),
            NodeShape::Rect | NodeShape::Database => ('┌', '┐', '└', '┘', "│"),
        }
    }
}

fn subgraph_title(graph: &Graph<'_>, sg_idx: usize) -> String {
    let mut parts = Vec::new();
    let mut cur = Some(sg_idx);
    while let Some(idx) = cur {
        parts.push(graph.subgraphs[idx].title.as_ref());
        cur = graph.subgraphs[idx].parent;
    }
    parts.reverse();
    parts.join(" / ")
}

/// 当每一层最多只属于一个子图、且同一子图仅占据一段连续层时，返回连续层段 `(start..=end, sg_idx)`。
fn contiguous_subgraph_bands(
    graph: &Graph<'_>,
    levels: &[Vec<usize>],
) -> Vec<(usize, usize, usize)> {
    if graph.subgraphs.is_empty() {
        return Vec::new();
    }
    let mut level_sg: Vec<Option<usize>> = Vec::with_capacity(levels.len());
    for level in levels {
        let first = level.first().and_then(|&id| graph.nodes[id].subgraph);
        if level.iter().all(|&id| graph.nodes[id].subgraph == first) {
            level_sg.push(first);
        } else {
            level_sg.push(None);
        }
    }
    let mut bands: Vec<(usize, usize, usize)> = Vec::new();
    let mut seen = vec![false; graph.subgraphs.len()];
    let mut i = 0;
    while i < level_sg.len() {
        let Some(sg) = level_sg[i] else {
            i += 1;
            continue;
        };
        if seen[sg] {
            return Vec::new();
        }
        seen[sg] = true;
        let start = i;
        while i + 1 < level_sg.len() && level_sg[i + 1] == Some(sg) {
            i += 1;
        }
        bands.push((start, i, sg));
        i += 1;
    }
    bands
}

pub(super) fn render(graph: &Graph<'_>, width: usize, theme: &Theme) -> Vec<RenderedLine> {
    let mut rows = Vec::new();
    if let Some(title) = &graph.title {
        let title_style = Style::default()
            .fg(theme.accent)
            .add_modifier(Modifier::BOLD);
        rows.extend(wrap_styled_spans_rich(
            vec![Span::styled(title.to_string(), title_style)],
            None,
            None,
            width,
        ));
    }
    let body = match graph.direction {
        Direction::LeftRight | Direction::RightLeft => layered_horizontal(graph, width, theme)
            .or_else(|| layered_vertical(graph, width, theme))
            .unwrap_or_else(|| compact(graph, width, theme)),
        Direction::TopDown | Direction::BottomTop => {
            layered_vertical(graph, width, theme).unwrap_or_else(|| compact(graph, width, theme))
        }
    };
    rows.extend(body);
    rows
}

/// A narrow view also covers graphs whose joins or cycles would cross other nodes.
/// Keep IDs here so nodes with identical labels can still be distinguished.
pub(super) fn compact(graph: &Graph<'_>, width: usize, theme: &Theme) -> Vec<RenderedLine> {
    let mut rows = Vec::new();
    let accent = Style::default().fg(theme.accent);
    let text = Style::default().fg(theme.text);
    let dim = Style::default().fg(theme.text_dim);
    for (id, node) in graph.nodes.iter().enumerate() {
        let title = |n: &Node<'_>| {
            if n.id == n.label || n.id.starts_with("__") {
                n.title()
            } else {
                format!("{} · {}", n.id, n.title())
            }
        };
        let mut head = vec![Span::styled(title(node), accent)];
        if let Some(sg) = node.subgraph {
            head.push(Span::styled(
                format!("  [{}]", subgraph_title(graph, sg)),
                dim,
            ));
        }
        rows.extend(wrap_styled_spans_rich(head, None, None, width));
        let mut edges = graph.edges.iter().filter(|e| e.from == id).peekable();
        while let Some(edge) = edges.next() {
            let mut spans = Vec::new();
            if !edge.label.is_empty() {
                spans.push(Span::styled(
                    format!("[{}] ", edge.label),
                    Style::default().fg(theme.warning),
                ));
            }
            spans.push(Span::styled(
                if edge.dotted {
                    "┄┄▶ "
                } else {
                    "──▶ "
                },
                accent,
            ));
            spans.push(Span::styled(title(&graph.nodes[edge.to]), text));
            let (start, cont) = if edges.peek().is_some() {
                ("├ ", "│ ")
            } else {
                ("└ ", "  ")
            };
            rows.extend(wrap_styled_spans_rich(
                spans,
                Some(Span::styled(start, accent)),
                Some(Span::styled(cont, accent)),
                width,
            ));
        }
    }
    rows
}

fn layers(graph: &Graph<'_>) -> Option<Vec<Vec<usize>>> {
    let mut roots: Vec<_> = (0..graph.nodes.len())
        .filter(|&id| !graph.edges.iter().any(|e| e.to == id))
        .collect();
    if roots.is_empty() {
        roots.push(0);
    }
    let mut seen = vec![false; graph.nodes.len()];
    for &id in &roots {
        seen[id] = true;
    }
    let mut levels = vec![roots];
    loop {
        let mut next = Vec::new();
        for &id in levels.last()? {
            for edge in graph.edges.iter().filter(|e| e.from == id) {
                if !seen[edge.to] {
                    seen[edge.to] = true;
                    next.push(edge.to);
                }
            }
        }
        if next.is_empty() {
            break;
        }
        levels.push(next);
    }
    seen.into_iter().all(|v| v).then_some(levels)
}

// Coordinates are terminal columns. Never overwrite an existing span, including
// the second cell of a wide character.
fn put(line: &mut Line<'static>, col: usize, value: impl Into<String>, style: Style) -> Option<()> {
    let pad = col.checked_sub(line.width())?;
    if pad > 0 {
        line.push_span(" ".repeat(pad));
    }
    line.push_span(Span::styled(value.into(), style));
    Some(())
}

/// 在指定宽度内渲染一段带标题的横向边框栏 `╭─ title ───╮`（或窄时裁剪）。
fn render_band_header(
    line: &mut Line<'static>,
    left: usize,
    seg_w: usize,
    title: &str,
    border: Style,
    label_style: Style,
) -> Option<()> {
    if seg_w < 4 {
        return Some(());
    }
    let max_title = seg_w.saturating_sub(5);
    let mut clipped = String::new();
    let mut w = 0;
    let mut truncated = false;
    for ch in title.chars() {
        let cw = display_width(&ch.to_string());
        if w + cw > max_title {
            truncated = true;
            break;
        }
        clipped.push(ch);
        w += cw;
    }
    if truncated && max_title >= 1 {
        while w + 1 > max_title && !clipped.is_empty() {
            if let Some(last) = clipped.pop() {
                w -= display_width(&last.to_string());
            }
        }
        clipped.push('…');
        w += 1;
    }
    put(line, left, "╭─ ", border)?;
    put(line, left + 3, clipped, label_style)?;
    let used = 3 + w;
    let trail = seg_w.saturating_sub(used + 1);
    if trail > 0 {
        put(
            line,
            left + used,
            format!(" {}", "─".repeat(trail - 1)),
            border,
        )?;
    }
    put(line, left + seg_w - 1, "╮", border)?;
    Some(())
}

/// 水平分层布局（用于 `LR` 与 `RL`）。宽屏展示横向流程图，宽度不足或含回边/交叉边时返回 `None` 优雅降级。
fn layered_horizontal(graph: &Graph<'_>, width: usize, theme: &Theme) -> Option<Vec<RenderedLine>> {
    let mut levels = layers(graph)?;
    let reversed = graph.direction == Direction::RightLeft;
    if reversed {
        levels.reverse();
    }
    let num_cols = levels.len();
    let mut col_of = vec![0usize; graph.nodes.len()];
    let mut row_of = vec![0usize; graph.nodes.len()];
    for (c, level) in levels.iter().enumerate() {
        for (i, &id) in level.iter().enumerate() {
            col_of[id] = c;
            row_of[id] = i;
        }
    }

    // 仅处理相邻列单向推进的边；含跨列跳边或回边交由纵向/紧凑布局处理。
    for edge in &graph.edges {
        let ok = if reversed {
            col_of[edge.from] == col_of[edge.to] + 1
        } else {
            col_of[edge.to] == col_of[edge.from] + 1
        };
        if !ok {
            return None;
        }
    }

    let titles: Vec<String> = graph.nodes.iter().map(Node::title).collect();
    let col_w: Vec<usize> = levels
        .iter()
        .map(|level| {
            level
                .iter()
                .map(|&id| display_width(&titles[id]) + 4)
                .max()
                .unwrap_or(6)
                .max(6)
                .next_multiple_of(2)
        })
        .collect();

    // 预计算每个列隙（连接左列 g 与右列 g + 1）的边集合、拓扑模式和所需宽度。
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum GapKind {
        Parallel,
        LeftHub,
        RightHub,
    }
    let mut gap_edges: Vec<Vec<&Edge<'_>>> = Vec::with_capacity(num_cols.saturating_sub(1));
    let mut gap_kinds: Vec<GapKind> = Vec::with_capacity(num_cols.saturating_sub(1));
    let mut gap_w: Vec<usize> = Vec::with_capacity(num_cols.saturating_sub(1));

    for g in 0..num_cols.saturating_sub(1) {
        let edges: Vec<&Edge<'_>> = graph
            .edges
            .iter()
            .filter(|e| {
                if reversed {
                    col_of[e.from] == g + 1 && col_of[e.to] == g
                } else {
                    col_of[e.from] == g && col_of[e.to] == g + 1
                }
            })
            .collect();
        if edges.is_empty() {
            gap_edges.push(edges);
            gap_kinds.push(GapKind::Parallel);
            gap_w.push(2);
            continue;
        }
        let left_node = |e: &Edge<'_>| if reversed { e.to } else { e.from };
        let right_node = |e: &Edge<'_>| if reversed { e.from } else { e.to };
        let all_parallel = edges
            .iter()
            .all(|e| row_of[left_node(e)] == row_of[right_node(e)]);
        let first_left = left_node(edges[0]);
        let first_right = right_node(edges[0]);
        let left_hub = edges.iter().all(|e| left_node(e) == first_left);
        let right_hub = edges.iter().all(|e| right_node(e) == first_right);

        let kind = if all_parallel {
            GapKind::Parallel
        } else if left_hub {
            GapKind::LeftHub
        } else if right_hub {
            GapKind::RightHub
        } else {
            return None;
        };

        // 同列隙里不允许两条不同边落到同一行入口造成重叠。
        if kind == GapKind::Parallel {
            let mut used = Vec::new();
            for e in &edges {
                let r = row_of[left_node(e)];
                if used.contains(&r) {
                    return None;
                }
                used.push(r);
            }
        } else if kind == GapKind::LeftHub {
            let mut used = Vec::new();
            for e in &edges {
                let r = row_of[right_node(e)];
                if used.contains(&r) {
                    return None;
                }
                used.push(r);
            }
        } else {
            let mut used = Vec::new();
            for e in &edges {
                let r = row_of[left_node(e)];
                if used.contains(&r) {
                    return None;
                }
                used.push(r);
            }
        }

        let max_lbl = edges
            .iter()
            .map(|e| display_width(e.label.as_ref()))
            .max()
            .unwrap_or(0);
        let w = match kind {
            GapKind::Parallel => {
                if max_lbl == 0 {
                    4
                } else {
                    max_lbl + 4
                }
            }
            GapKind::LeftHub | GapKind::RightHub => {
                if max_lbl == 0 {
                    5
                } else {
                    max_lbl + 6
                }
            }
        };
        gap_edges.push(edges);
        gap_kinds.push(kind);
        gap_w.push(w);
    }

    let mut col_x = Vec::with_capacity(num_cols);
    let mut cur_x = 0usize;
    for c in 0..num_cols {
        col_x.push(cur_x);
        cur_x += col_w[c];
        if c < gap_w.len() {
            cur_x += gap_w[c];
        }
    }
    let total_w = cur_x;
    if total_w > width {
        return None;
    }

    let max_rows = levels.iter().map(Vec::len).max()?;
    let total_h = max_rows * 4 - 1;
    let mut canvas: Vec<Line<'static>> = vec![Line::default(); total_h];

    let stroke = Style::default().fg(theme.accent);
    let text_style = Style::default().fg(theme.text);
    let warn_style = Style::default().fg(theme.warning);
    let dim_style = Style::default().fg(theme.text_dim);

    // 严格按从左到右顺序填充：列 c -> 列隙 c -> 列 c+1，保证 put 列号单调递增。
    for c in 0..num_cols {
        let x = col_x[c];
        let w = col_w[c];
        let bar = "─".repeat(w - 2);
        for (i, &id) in levels[c].iter().enumerate() {
            let y = i * 4;
            let (tl, tr, bl, br, side) = graph.nodes[id].box_chars();
            let title = &titles[id];
            let tw = display_width(title);
            let title_x = x + (w - tw) / 2;
            put(&mut canvas[y], x, format!("{tl}{bar}{tr}"), stroke)?;
            put(&mut canvas[y + 1], x, side, stroke)?;
            put(&mut canvas[y + 1], title_x, title, text_style)?;
            put(&mut canvas[y + 1], x + w - 1, side, stroke)?;
            put(&mut canvas[y + 2], x, format!("{bl}{bar}{br}"), stroke)?;
        }

        if c >= gap_edges.len() {
            continue;
        }
        let gx = x + w;
        let gw = gap_w[c];
        let edges = &gap_edges[c];
        if edges.is_empty() {
            continue;
        }
        let kind = gap_kinds[c];
        let left_node = |e: &Edge<'_>| if reversed { e.to } else { e.from };
        let right_node = |e: &Edge<'_>| if reversed { e.from } else { e.to };

        match kind {
            GapKind::Parallel => {
                for &edge in edges {
                    let y = row_of[left_node(edge)] * 4 + 1;
                    draw_horizontal_segment(
                        &mut canvas[y],
                        gx,
                        gw,
                        edge.label.as_ref(),
                        edge.dotted,
                        reversed,
                        stroke,
                        warn_style,
                    )?;
                }
            }
            GapKind::LeftHub => {
                let hub_y = row_of[left_node(edges[0])] * 4 + 1;
                let trunk_x = gx + 1;
                let all_dotted = edges.iter().all(|e| e.dotted);
                let h_stub = if all_dotted { "┄" } else { "─" };
                let v_stem = if all_dotted { "┊" } else { "│" };
                let mut target_ys: Vec<usize> = edges
                    .iter()
                    .map(|e| row_of[right_node(e)] * 4 + 1)
                    .collect();
                target_ys.sort_unstable();
                let min_y = (*target_ys.first()?).min(hub_y);
                let max_y = (*target_ys.last()?).max(hub_y);

                for (y, row) in canvas.iter_mut().enumerate().take(max_y + 1).skip(min_y) {
                    let edge_here = edges
                        .iter()
                        .copied()
                        .find(|e| row_of[right_node(e)] * 4 + 1 == y);
                    let is_hub = y == hub_y;
                    let up = y > min_y;
                    let down = y < max_y;

                    if is_hub {
                        put(row, gx, h_stub, stroke)?;
                    }
                    let glyph = match (is_hub, edge_here.is_some(), up, down) {
                        (true, true, true, true) => "┼",
                        (true, true, true, false) => "┴",
                        (true, true, false, true) => "┬",
                        (true, true, false, false) => h_stub,
                        (true, false, true, true) => "┤",
                        (true, false, true, false) => "╯",
                        (true, false, false, true) => "╮",
                        (false, true, true, true) => "├",
                        (false, true, true, false) => "╰",
                        (false, true, false, true) => "╭",
                        (false, false, true, true) => v_stem,
                        _ => continue,
                    };
                    put(row, trunk_x, glyph, stroke)?;
                    if let Some(edge) = edge_here {
                        let rem_x = trunk_x + 1;
                        let rem_w = (gx + gw).checked_sub(rem_x)?;
                        if reversed {
                            // RL 模式下 LeftHub 实为合流：主箭头在 hub_y 左侧指向左列
                            draw_horizontal_plain(
                                row,
                                rem_x,
                                rem_w,
                                edge.label.as_ref(),
                                edge.dotted,
                                stroke,
                                warn_style,
                            )?;
                        } else {
                            draw_horizontal_segment(
                                row,
                                rem_x,
                                rem_w,
                                edge.label.as_ref(),
                                edge.dotted,
                                false,
                                stroke,
                                warn_style,
                            )?;
                        }
                    }
                }
                if reversed {
                    // 替换 hub_y 的左端为左箭头 `◀`
                    canvas[hub_y] = replace_left_arrow(&canvas[hub_y], gx, stroke);
                }
            }
            GapKind::RightHub => {
                let hub_y = row_of[right_node(edges[0])] * 4 + 1;
                let trunk_x = gx + gw - 2;
                let all_dotted = edges.iter().all(|e| e.dotted);
                let h_stub = if all_dotted { "┄" } else { "─" };
                let v_stem = if all_dotted { "┊" } else { "│" };
                let mut source_ys: Vec<usize> =
                    edges.iter().map(|e| row_of[left_node(e)] * 4 + 1).collect();
                source_ys.sort_unstable();
                let min_y = (*source_ys.first()?).min(hub_y);
                let max_y = (*source_ys.last()?).max(hub_y);

                for (y, row) in canvas.iter_mut().enumerate().take(max_y + 1).skip(min_y) {
                    let edge_here = edges
                        .iter()
                        .copied()
                        .find(|e| row_of[left_node(e)] * 4 + 1 == y);
                    let is_hub = y == hub_y;
                    let up = y > min_y;
                    let down = y < max_y;

                    if let Some(edge) = edge_here {
                        let arm_w = trunk_x.checked_sub(gx)?;
                        if reversed {
                            draw_horizontal_segment(
                                row,
                                gx,
                                arm_w,
                                edge.label.as_ref(),
                                edge.dotted,
                                true,
                                stroke,
                                warn_style,
                            )?;
                        } else {
                            draw_horizontal_plain(
                                row,
                                gx,
                                arm_w,
                                edge.label.as_ref(),
                                edge.dotted,
                                stroke,
                                warn_style,
                            )?;
                        }
                    }
                    let glyph = match (edge_here.is_some(), is_hub, up, down) {
                        (true, true, true, true) => "┼",
                        (true, true, true, false) => "┴",
                        (true, true, false, true) => "┬",
                        (true, true, false, false) => h_stub,
                        (true, false, true, true) => "┤",
                        (true, false, true, false) => "╯",
                        (true, false, false, true) => "╮",
                        (false, true, true, true) => "├",
                        (false, true, true, false) => "╰",
                        (false, true, false, true) => "╭",
                        (false, false, true, true) => v_stem,
                        _ => continue,
                    };
                    put(row, trunk_x, glyph, stroke)?;
                    if is_hub {
                        put(
                            row,
                            trunk_x + 1,
                            if reversed { h_stub } else { "▶" },
                            stroke,
                        )?;
                    }
                }
            }
        }
    }

    let bands = contiguous_subgraph_bands(graph, &levels);
    let mut out = Vec::with_capacity(canvas.len() + usize::from(!bands.is_empty()));
    if !bands.is_empty() {
        let mut header = Line::default();
        for (start, end, sg) in bands {
            let left = col_x[start];
            let right = col_x[end] + col_w[end];
            let title = subgraph_title(graph, sg);
            render_band_header(
                &mut header,
                left,
                right - left,
                &title,
                dim_style,
                dim_style,
            )?;
        }
        out.push(header);
    }
    out.extend(canvas);

    out.iter()
        .all(|r| r.width() <= width)
        .then(|| out.into_iter().map(RenderedLine::hard).collect())
}

#[allow(clippy::too_many_arguments)]
fn draw_horizontal_segment(
    line: &mut Line<'static>,
    x: usize,
    w: usize,
    label: &str,
    dotted: bool,
    left_arrow: bool,
    stroke: Style,
    label_style: Style,
) -> Option<()> {
    if w < 2 {
        return None;
    }
    let ch = if dotted { "┄" } else { "─" };
    let lw = display_width(label);
    if lw == 0 {
        if left_arrow {
            put(line, x, format!("◀{}", ch.repeat(w - 1)), stroke)?;
        } else {
            put(line, x, format!("{}▶", ch.repeat(w - 1)), stroke)?;
        }
        return Some(());
    }
    let rem = w.checked_sub(lw + 1)?;
    let lead = rem / 2;
    let trail = rem - lead;
    if left_arrow {
        put(line, x, format!("◀{}", ch.repeat(lead)), stroke)?;
        put(line, x + 1 + lead, label, label_style)?;
        if trail > 0 {
            put(line, x + 1 + lead + lw, ch.repeat(trail), stroke)?;
        }
    } else {
        if lead > 0 {
            put(line, x, ch.repeat(lead), stroke)?;
        }
        put(line, x + lead, label, label_style)?;
        put(
            line,
            x + lead + lw,
            format!("{}▶", ch.repeat(trail)),
            stroke,
        )?;
    }
    Some(())
}

fn draw_horizontal_plain(
    line: &mut Line<'static>,
    x: usize,
    w: usize,
    label: &str,
    dotted: bool,
    stroke: Style,
    label_style: Style,
) -> Option<()> {
    if w == 0 {
        return Some(());
    }
    let ch = if dotted { "┄" } else { "─" };
    let lw = display_width(label);
    if lw == 0 {
        put(line, x, ch.repeat(w), stroke)?;
        return Some(());
    }
    let rem = w.checked_sub(lw)?;
    let lead = rem / 2;
    let trail = rem - lead;
    if lead > 0 {
        put(line, x, ch.repeat(lead), stroke)?;
    }
    put(line, x + lead, label, label_style)?;
    if trail > 0 {
        put(line, x + lead + lw, ch.repeat(trail), stroke)?;
    }
    Some(())
}

/// 将已写入列 `gx` 处 1 格线替换为左箭头 `◀`（用于 RL 模式合流口）。
fn replace_left_arrow(line: &Line<'static>, gx: usize, stroke: Style) -> Line<'static> {
    let mut out = Line::default();
    let mut col = 0;
    for span in &line.spans {
        let sw = span.width();
        if col == gx && sw == 1 {
            out.push_span(Span::styled("◀", stroke));
        } else {
            out.push_span(span.clone());
        }
        col += sw;
    }
    out
}

fn connectors(
    edges: &[&Edge<'_>],
    centers: &[usize],
    upward: bool,
    theme: &Theme,
) -> Option<Vec<Line<'static>>> {
    let stroke = Style::default().fg(theme.accent);
    let mut trunk = Line::default();
    let mut labels = Line::default();
    let mut arrows = Line::default();
    let mut branches = Vec::new();
    // A single fork or join can share a horizontal stroke. Independent vertical
    // edges need no shared stroke. More complex crossings use the compact view.
    let first = edges.first()?;
    let top_node = |e: &Edge<'_>| if upward { e.to } else { e.from };
    let bot_node = |e: &Edge<'_>| if upward { e.from } else { e.to };
    let fork = edges.iter().all(|e| top_node(e) == top_node(first));
    let join = edges.iter().all(|e| bot_node(e) == bot_node(first));
    let dotted = edges.iter().all(|e| e.dotted);
    let mut stems = Line::default();
    let needs_stems = edges.iter().any(|e| e.dotted && !e.label.is_empty());
    let mut ports = Vec::new();
    let arrow_glyph = if upward { "▲" } else { "▼" };
    for edge in edges {
        let (x, y) = (centers[top_node(edge)], centers[bot_node(edge)]);
        if x != y && !fork && !join {
            return None;
        }
        ports.extend([x, y]);
        let col = if join { x } else { y };
        let stem = if edge.dotted { "┊" } else { "│" };
        if needs_stems {
            put(&mut stems, col, stem, stroke)?;
        }
        if edge.label.is_empty() {
            put(&mut labels, col, stem, stroke)?;
        } else {
            put(
                &mut labels,
                col.checked_sub(display_width(edge.label.as_ref()) / 2)?,
                edge.label.as_ref(),
                Style::default().fg(theme.warning),
            )?;
        }
        let arrow_col = if upward { x } else { y };
        let single_arrow = if upward { fork } else { join };
        if !single_arrow || arrows.width() == 0 {
            put(&mut arrows, arrow_col, arrow_glyph, stroke)?;
        }
    }
    ports.sort_unstable();
    ports.dedup();
    if (fork || join) && ports.len() > 1 {
        let mut rail = Line::default();
        for &x in &ports {
            let up = edges.iter().any(|e| centers[top_node(e)] == x);
            let down = edges.iter().any(|e| centers[bot_node(e)] == x);
            let glyph = match (x == ports[0], x == *ports.last()?, up, down) {
                (true, _, true, true) => "├",
                (_, true, true, true) => "┤",
                (true, _, true, _) => "╰",
                (_, true, true, _) => "╯",
                (true, _, _, _) => "╭",
                (_, true, _, _) => "╮",
                (_, _, true, true) => "┼",
                (_, _, true, _) => "┴",
                _ => "┬",
            };
            if rail.width() > 0 {
                let line = if dotted { "┄" } else { "─" };
                rail.push_span(Span::styled(line.repeat(x - rail.width()), stroke));
            }
            put(&mut rail, x, glyph, stroke)?;
        }
        if join {
            if needs_stems {
                branches.push(stems);
            }
            branches.extend([labels, rail]);
        } else {
            put(
                &mut trunk,
                centers[top_node(first)],
                if dotted { "┊" } else { "│" },
                stroke,
            )?;
            branches.extend([trunk, rail, labels]);
            if needs_stems {
                branches.push(stems);
            }
        }
    } else {
        if needs_stems {
            branches.push(stems);
        }
        branches.push(labels);
    }
    if upward {
        branches.insert(0, arrows);
    } else {
        branches.push(arrows);
    }
    Some(branches)
}

fn layered_vertical(graph: &Graph<'_>, width: usize, theme: &Theme) -> Option<Vec<RenderedLine>> {
    let mut levels = layers(graph)?;
    let upward = graph.direction == Direction::BottomTop;
    if upward {
        levels.reverse();
    }
    // 预计算层级后，将存在回边出发的节点排到本层最右侧，让右侧回边通道尽可能避免被同层节点阻挡。
    let mut initial_rank = vec![0; graph.nodes.len()];
    for (r, level) in levels.iter().enumerate() {
        for &id in level {
            initial_rank[id] = r;
        }
    }
    let mut has_back_out = vec![false; graph.nodes.len()];
    for edge in &graph.edges {
        let (from, to) = (initial_rank[edge.from], initial_rank[edge.to]);
        let is_back = if upward { to > from } else { to < from };
        if is_back {
            has_back_out[edge.from] = true;
        }
    }
    for level in &mut levels {
        if level.len() > 1 && level.iter().filter(|&&id| has_back_out[id]).count() == 1 {
            level.sort_by_key(|&id| usize::from(has_back_out[id]));
        }
    }
    let titles: Vec<_> = graph.nodes.iter().map(Node::title).collect();
    let mut rank = vec![0; titles.len()];
    let mut centers = vec![0; titles.len()];
    let columns = levels.iter().map(Vec::len).max()?;
    let cell = titles
        .iter()
        .map(|s| display_width(s) + 4)
        .chain(
            graph
                .edges
                .iter()
                .map(|e| display_width(e.label.as_ref()) + 2),
        )
        .max()?
        .next_multiple_of(2);
    let span = (cell + 2) * columns - 2;
    if span > width {
        return None;
    }
    for (r, level) in levels.iter().enumerate() {
        for (i, &id) in level.iter().enumerate() {
            rank[id] = r;
            centers[id] = (columns - level.len()) * (cell + 2) / 2 + i * (cell + 2) + cell / 2;
        }
    }
    let bands = contiguous_subgraph_bands(graph, &levels);
    let stroke = Style::default().fg(theme.accent);
    let dim_style = Style::default().fg(theme.text_dim);
    let mut rows = Vec::new();
    let mut middle = Vec::new();
    let bar = "─".repeat(cell - 2);
    for (r, level) in levels.iter().enumerate() {
        if r > 0 {
            let mut edges: Vec<_> = graph
                .edges
                .iter()
                .filter(|e| {
                    if upward {
                        rank[e.to] + 1 == r && rank[e.from] == r
                    } else {
                        rank[e.from] + 1 == r && rank[e.to] == r
                    }
                })
                .collect();
            edges.sort_by_key(|e| {
                if upward {
                    (centers[e.to], centers[e.from])
                } else {
                    (centers[e.from], centers[e.to])
                }
            });
            rows.extend(connectors(&edges, &centers, upward, theme)?);
        }
        if let Some(&(_, _, sg)) = bands.iter().find(|&&(start, _, _)| start == r) {
            let title = subgraph_title(graph, sg);
            let mut sep = Line::default();
            let prefix = format!("┄┄ {title} ");
            let pw = display_width(&prefix);
            put(&mut sep, 0, prefix, dim_style)?;
            if span > pw {
                put(&mut sep, pw, "┄".repeat(span - pw), dim_style)?;
            }
            rows.push(sep);
        }
        middle.push(rows.len() + 1);
        let mut top = Line::default();
        let mut body = Line::default();
        let mut bottom = Line::default();
        for &id in level {
            let left = centers[id] - cell / 2;
            let (a, b, c, d, side) = graph.nodes[id].box_chars();
            put(&mut top, left, format!("{a}{bar}{b}"), stroke)?;
            put(&mut bottom, left, format!("{c}{bar}{d}"), stroke)?;
            put(&mut body, left, side, stroke)?;
            put(
                &mut body,
                centers[id] - display_width(&titles[id]).div_ceil(2),
                &titles[id],
                Style::default().fg(theme.text),
            )?;
            put(&mut body, left + cell - 1, side, stroke)?;
        }
        rows.extend([top, body, bottom]);
    }
    // Route return edges and non-adjacent forward skip-edges outside the rightmost nodes,
    // placing the arrowhead at the destination row.
    for edge in &graph.edges {
        let (from, to) = (rank[edge.from], rank[edge.to]);
        let is_forward_adj = if upward {
            from == to + 1
        } else {
            to == from + 1
        };
        if is_forward_adj {
            continue;
        }
        let label_extra = if edge.label.is_empty() {
            0
        } else {
            display_width(edge.label.as_ref()) + 1
        };
        if from == to
            || levels[from].last()? != &edge.from
            || levels[to].last()? != &edge.to
            || span + 4 + label_extra > width
        {
            return None;
        }
        let from_y = middle[from];
        let to_y = middle[to];
        let (start, end) = if from_y < to_y {
            (from_y, to_y)
        } else {
            (to_y, from_y)
        };
        let arrow_at_start = to_y == start;
        let (h, v) = if edge.dotted {
            ("┄", "┊")
        } else {
            ("─", "│")
        };
        let lane = span + 3;
        let mid_y = usize::midpoint(start, end);
        for (y, row) in rows.iter_mut().enumerate().take(end + 1).skip(start) {
            let x = row.width();
            if x > span {
                return None;
            }
            if y == start {
                let tail = if arrow_at_start {
                    format!("◀{}╮", h.repeat(lane - x - 1))
                } else {
                    format!("{}╮", h.repeat(lane - x))
                };
                put(row, x, tail, stroke)?;
            } else if y == end {
                let tail = if arrow_at_start {
                    format!("{}╯", h.repeat(lane - x))
                } else {
                    format!("◀{}╯", h.repeat(lane - x - 1))
                };
                put(row, x, tail, stroke)?;
            } else {
                put(row, lane, v, stroke)?;
            }
            if !edge.label.is_empty() && y == mid_y {
                put(
                    row,
                    lane + 2,
                    edge.label.as_ref(),
                    Style::default().fg(theme.warning),
                )?;
            }
        }
    }
    rows.iter()
        .all(|r| r.width() <= width)
        .then(|| rows.into_iter().map(RenderedLine::hard).collect())
}
