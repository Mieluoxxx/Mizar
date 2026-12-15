//! Top-down layers. Only draw a connector if its endpoints are unambiguous.

use ratatui::style::Style;
use ratatui::text::{Line, Span};

use super::parse::{Edge, Graph, Node};
use crate::editor::display_width;
use crate::markdown::{RenderedLine, wrap_styled_spans_rich};
use crate::theme::Theme;

impl Node<'_> {
    fn title(&self) -> String {
        if self.decision {
            format!("◇ {}", self.label)
        } else {
            self.label.to_owned()
        }
    }
}

/// A narrow view also covers graphs whose joins or cycles would cross other nodes.
/// Keep IDs here so nodes with identical labels can still be distinguished.
pub(super) fn compact(graph: &Graph<'_>, width: usize, theme: &Theme) -> Vec<RenderedLine> {
    let mut rows = Vec::new();
    let accent = Style::default().fg(theme.accent);
    let text = Style::default().fg(theme.text);
    for (id, node) in graph.nodes.iter().enumerate() {
        let title = |n: &Node<'_>| {
            if n.id == n.label {
                n.title()
            } else {
                format!("{} · {}", n.id, n.title())
            }
        };
        rows.extend(wrap_styled_spans_rich(
            vec![Span::styled(title(node), accent)],
            None,
            None,
            width,
        ));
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

fn connectors(edges: &[&Edge<'_>], centers: &[usize], theme: &Theme) -> Option<Vec<Line<'static>>> {
    let stroke = Style::default().fg(theme.accent);
    let mut trunk = Line::default();
    let mut labels = Line::default();
    let mut arrows = Line::default();
    let mut branches = Vec::new();
    // A single fork or join can share a horizontal stroke. Independent vertical
    // edges need no shared stroke. More complex crossings use the compact view.
    let first = edges.first()?;
    let fork = edges.iter().all(|e| e.from == first.from);
    let join = edges.iter().all(|e| e.to == first.to);
    let dotted = edges.iter().all(|e| e.dotted);
    let mut stems = Line::default();
    let needs_stems = edges.iter().any(|e| e.dotted && !e.label.is_empty());
    let mut ports = Vec::new();
    for edge in edges {
        let (x, y) = (centers[edge.from], centers[edge.to]);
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
                col.checked_sub(display_width(edge.label) / 2)?,
                edge.label,
                Style::default().fg(theme.warning),
            )?;
        }
        if !join || arrows.width() == 0 {
            put(&mut arrows, y, "▼", stroke)?;
        }
    }
    ports.sort_unstable();
    ports.dedup();
    if (fork || join) && ports.len() > 1 {
        let mut rail = Line::default();
        for &x in &ports {
            let up = edges.iter().any(|e| centers[e.from] == x);
            let down = edges.iter().any(|e| centers[e.to] == x);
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
                centers[first.from],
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
    branches.push(arrows);
    Some(branches)
}

pub(super) fn layered(graph: &Graph<'_>, width: usize, theme: &Theme) -> Option<Vec<RenderedLine>> {
    let levels = layers(graph)?;
    let titles: Vec<_> = graph.nodes.iter().map(Node::title).collect();
    let mut rank = vec![0; titles.len()];
    let mut centers = vec![0; titles.len()];
    let columns = levels.iter().map(Vec::len).max()?;
    let cell = titles
        .iter()
        .map(|s| display_width(s) + 4)
        .chain(graph.edges.iter().map(|e| display_width(e.label) + 2))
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
    let stroke = Style::default().fg(theme.accent);
    let mut rows = Vec::new();
    let mut middle = Vec::new();
    let bar = "─".repeat(cell - 2);
    for (r, level) in levels.iter().enumerate() {
        if r > 0 {
            let mut edges: Vec<_> = graph
                .edges
                .iter()
                .filter(|e| rank[e.from] + 1 == r && rank[e.to] == r)
                .collect();
            edges.sort_by_key(|e| (centers[e.from], centers[e.to]));
            rows.extend(connectors(&edges, &centers, theme)?);
        }
        middle.push(rows.len() + 1);
        let mut top = Line::default();
        let mut body = Line::default();
        let mut bottom = Line::default();
        for &id in level {
            let left = centers[id] - cell / 2;
            let (a, b, c, d) = if graph.nodes[id].decision {
                ('╭', '╮', '╰', '╯')
            } else {
                ('┌', '┐', '└', '┘')
            };
            put(&mut top, left, format!("{a}{bar}{b}"), stroke)?;
            put(&mut bottom, left, format!("{c}{bar}{d}"), stroke)?;
            put(&mut body, left, "│", stroke)?;
            put(
                &mut body,
                centers[id] - display_width(&titles[id]).div_ceil(2),
                &titles[id],
                Style::default().fg(theme.text),
            )?;
            put(&mut body, left + cell - 1, "│", stroke)?;
        }
        rows.extend([top, body, bottom]);
    }
    // Route a return edge outside the rightmost nodes, with the arrow at the target.
    for edge in &graph.edges {
        let (from, to) = (rank[edge.from], rank[edge.to]);
        if to == from + 1 {
            continue;
        }
        if to >= from
            || !edge.label.is_empty()
            || levels[from].last()? != &edge.from
            || levels[to].last()? != &edge.to
            || span + 4 > width
        {
            return None;
        }
        let (start, end) = (middle[to], middle[from]);
        let (h, v) = if edge.dotted {
            ("┄", "┊")
        } else {
            ("─", "│")
        };
        let lane = span + 3;
        for (y, row) in rows.iter_mut().enumerate().take(end + 1).skip(start) {
            let x = row.width();
            if x > span {
                return None;
            }
            if y == start {
                put(row, x, format!("◀{}╮", h.repeat(lane - x - 1)), stroke)?;
            } else if y == end {
                put(row, x, format!("{}╯", h.repeat(lane - x)), stroke)?;
            } else {
                put(row, lane, v, stroke)?;
            }
        }
    }
    rows.iter()
        .all(|r| r.width() <= width)
        .then(|| rows.into_iter().map(RenderedLine::hard).collect())
}
