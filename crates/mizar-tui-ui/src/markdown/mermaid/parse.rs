//! Strict subset: consume the entire block or leave it as source.

#[derive(Default)]
pub(super) struct Graph<'a> {
    pub nodes: Vec<Node<'a>>,
    pub edges: Vec<Edge<'a>>,
}

pub(super) struct Node<'a> {
    pub id: &'a str,
    pub label: &'a str,
    pub decision: bool,
}

pub(super) struct Edge<'a> {
    pub from: usize,
    pub to: usize,
    pub label: &'a str,
    pub dotted: bool,
}

fn label(text: &str) -> Option<&str> {
    let text = text.trim();
    let text = if let Some(quoted) = text.strip_prefix('"') {
        quoted.strip_suffix('"')?
    } else {
        if text.contains(['[', ']', '{', '}', '(', ')', '|']) {
            return None;
        }
        text
    };
    (!text.is_empty() && !text.contains(['"', '<', '>', '`']) && !text.contains(char::is_control))
        .then_some(text)
}

impl<'a> Graph<'a> {
    fn node(&mut self, input: &mut &'a str) -> Option<usize> {
        let text = input.trim_start();
        let len = text
            .find(|c: char| !c.is_alphanumeric() && c != '_')
            .unwrap_or(text.len());
        let (id, rest) = text.split_at(len);
        if matches!(
            id,
            "" | "end" | "subgraph" | "direction" | "style" | "classDef" | "linkStyle" | "click"
        ) {
            return None;
        }
        let index = self
            .nodes
            .iter()
            .position(|n| n.id == id)
            .unwrap_or(self.nodes.len());
        if index == self.nodes.len() {
            if index >= 64 {
                return None;
            }
            self.nodes.push(Node {
                id,
                label: id,
                decision: false,
            });
        }
        *input = rest.trim_start();
        let (close, decision) = match input.as_bytes().first() {
            Some(b'[') => (']', false),
            Some(b'{') => ('}', true),
            _ => return Some(index),
        };
        let (title, rest) = input[1..].split_once(close)?;
        if !decision && title.starts_with(['/', '\\']) {
            return None;
        }
        self.nodes[index] = Node {
            id,
            label: label(title)?,
            decision,
        };
        *input = rest.trim_start();
        Some(index)
    }

    pub fn parse(source: &'a str) -> Option<Self> {
        // Bound work when rendering model output, including repeated references to long labels.
        if source.len() > 16 * 1024 {
            return None;
        }
        let mut lines = source
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty() && (!s.starts_with("%%") || s.starts_with("%%{")));
        let header = lines.next()?;
        let header = header.strip_suffix(';').unwrap_or(header);
        if !header.split_whitespace().eq(["flowchart", "TD"]) {
            return None;
        }
        let mut graph = Self::default();
        for line in lines {
            let mut rest = line.strip_suffix(';').unwrap_or(line).trim_end();
            let mut from = graph.node(&mut rest)?;
            while !rest.is_empty() {
                if graph.edges.len() >= 128 {
                    return None;
                }
                let dotted = rest.starts_with("-.->");
                rest = rest
                    .strip_prefix(if dotted { "-.->" } else { "-->" })?
                    .trim_start();
                let mut condition = "";
                if let Some(tail) = rest.strip_prefix('|') {
                    let (value, tail) = tail.split_once('|')?;
                    condition = label(value)?;
                    rest = tail;
                }
                let to = graph.node(&mut rest)?;
                graph.edges.push(Edge {
                    from,
                    to,
                    label: condition,
                    dotted,
                });
                from = to;
            }
        }
        // A compact preview repeats the destination on every incoming edge.
        let repeated: usize = graph
            .edges
            .iter()
            .map(|e| {
                let node = &graph.nodes[e.to];
                node.id.len() + node.label.len()
            })
            .sum();
        (!graph.nodes.is_empty() && repeated <= 32 * 1024).then_some(graph)
    }
}
