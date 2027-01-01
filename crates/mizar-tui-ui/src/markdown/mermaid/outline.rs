use super::{MAX_SOURCE_BYTES, RenderedLine, Theme};
use merman_model::semantic::SemanticDiagramModel;

// A failed graph search can exhaust the renderer's budget before it
// reaches its own fallback. List each label once, then reference IDs.
pub(super) fn render(
    model: &SemanticDiagramModel,
    width: usize,
    theme: &Theme,
) -> Option<Vec<RenderedLine>> {
    use merman_model::families::flowchart::{FlowEdgeMarker, FlowEdgeStroke, FlowEdgeVisibility};
    use std::fmt::Write;

    let SemanticDiagramModel::Flowchart(flow) = model else {
        return None;
    };
    if flow.nodes.is_empty() {
        return None;
    }
    let mut text = String::new();
    for group in &flow.subgraphs {
        writeln!(
            text,
            "[{}] {} · {}",
            group.id,
            group.title,
            group.nodes.join(", ")
        )
        .ok()?;
        if text.len() > MAX_SOURCE_BYTES {
            return None;
        }
    }
    for node in &flow.nodes {
        write!(text, "• {}", node.id).ok()?;
        if let Some(label) = &node.label
            && label != &node.id
        {
            write!(text, " · {label}").ok()?;
        }
        text.push('\n');
        if text.len() > MAX_SOURCE_BYTES {
            return None;
        }
    }
    let marker = |m, point| match m {
        FlowEdgeMarker::Point => point,
        FlowEdgeMarker::Cross => "x",
        FlowEdgeMarker::Circle => "o",
        FlowEdgeMarker::None => "",
    };
    for edge in &flow.edges {
        if edge.visibility == FlowEdgeVisibility::Invisible {
            continue;
        }
        let stroke = match edge.stroke_kind {
            FlowEdgeStroke::Dotted => "┄┄",
            FlowEdgeStroke::Thick => "━━",
            FlowEdgeStroke::Normal => "──",
        };
        write!(
            text,
            "{} {}{}{} {}",
            edge.from,
            marker(edge.start_marker, "◀"),
            stroke,
            marker(edge.end_marker, "▶"),
            edge.to
        )
        .ok()?;
        if let Some(label) = edge.label.as_deref().filter(|s| !s.is_empty()) {
            write!(text, " · {label}").ok()?;
        }
        text.push('\n');
        if text.len() > MAX_SOURCE_BYTES {
            return None;
        }
    }
    Some(super::plain_rows(
        &merman_ascii::normalize_terminal_text(&text),
        width,
        theme,
    ))
}
