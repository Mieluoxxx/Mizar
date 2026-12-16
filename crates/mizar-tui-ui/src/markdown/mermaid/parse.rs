//! Strict subset: consume the entire block or leave it as source.

use std::borrow::Cow;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Direction {
    #[default]
    TopDown,
    BottomTop,
    LeftRight,
    RightLeft,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum NodeShape {
    #[default]
    Rect,
    Rounded,
    Circle,
    Decision,
    Subroutine,
    Database,
}

#[derive(Default)]
pub(super) struct Graph<'a> {
    pub title: Option<Cow<'a, str>>,
    pub direction: Direction,
    pub nodes: Vec<Node<'a>>,
    pub edges: Vec<Edge<'a>>,
    pub subgraphs: Vec<Subgraph<'a>>,
}

pub(super) struct Subgraph<'a> {
    pub title: Cow<'a, str>,
    pub parent: Option<usize>,
}

pub(super) struct Node<'a> {
    pub id: &'a str,
    pub label: Cow<'a, str>,
    pub shape: NodeShape,
    pub subgraph: Option<usize>,
}

pub(super) struct Edge<'a> {
    pub from: usize,
    pub to: usize,
    pub label: Cow<'a, str>,
    pub dotted: bool,
}

fn parse_direction(token: &str) -> Option<Direction> {
    match token {
        "TD" | "TB" => Some(Direction::TopDown),
        "BT" => Some(Direction::BottomTop),
        "LR" => Some(Direction::LeftRight),
        "RL" => Some(Direction::RightLeft),
        _ => None,
    }
}

fn normalize_label_breaks<'a>(text: &'a str) -> Cow<'a, str> {
    if !text.contains("<br")
        && !text.contains("<BR")
        && !text.contains("\\n")
        && !text.contains("&lt;")
        && !text.contains("&gt;")
        && !text.contains("&amp;")
    {
        return Cow::Borrowed(text);
    }
    let mut s = text
        .replace("<br/>", " · ")
        .replace("<br />", " · ")
        .replace("<br>", " · ")
        .replace("<BR/>", " · ")
        .replace("<BR />", " · ")
        .replace("<BR>", " · ")
        .replace("\\n", " · ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&");
    while s.contains("  ") {
        s = s.replace("  ", " ");
    }
    Cow::Owned(s.trim().to_owned())
}

fn label<'a>(text: &'a str) -> Option<Cow<'a, str>> {
    let text = text.trim();
    let body = if let Some(inner) = text.strip_prefix('"') {
        inner.strip_suffix('"')?
    } else {
        if text.contains(['[', ']', '{', '}', '(', ')', '|']) {
            return None;
        }
        text
    };
    let body = body.trim();
    if body.is_empty() || body.contains(char::is_control) {
        return None;
    }
    if body.contains('"') {
        return None;
    }
    let normalized = normalize_label_breaks(body);
    (!normalized.is_empty()).then_some(normalized)
}

/// 剥离可选的 YAML frontmatter（`---\ntitle: ...\n---`），返回 `(title, body)`。
fn strip_frontmatter<'a>(source: &'a str) -> (Option<Cow<'a, str>>, &'a str) {
    let trimmed = source.trim_start_matches(['\u{feff}', ' ', '\t', '\r', '\n']);
    let Some(after_open) = trimmed
        .strip_prefix("---\r\n")
        .or_else(|| trimmed.strip_prefix("---\n"))
    else {
        return (None, source);
    };
    let mut title = None;
    let mut offset = 0usize;
    for line in after_open.split_inclusive('\n') {
        let stripped = line.trim();
        offset += line.len();
        if stripped == "---" {
            return (title, &after_open[offset..]);
        }
        if let Some(rest) = stripped.strip_prefix("title:") {
            let raw = rest.trim();
            let raw = raw
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .or_else(|| raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
                .unwrap_or(raw)
                .trim();
            if !raw.is_empty() && !raw.contains(char::is_control) {
                title = Some(normalize_label_breaks(raw));
            }
        }
    }
    (None, source)
}

/// 在忽略双引号 `"..."` 内部字符的前提下定位闭合定界符。
fn find_closing_delim<'a>(input: &'a str, close: &str) -> Option<(&'a str, &'a str)> {
    let bytes = input.as_bytes();
    let close_bytes = close.as_bytes();
    let mut in_quotes = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' {
            in_quotes = !in_quotes;
            i += 1;
            continue;
        }
        if !in_quotes && bytes[i..].starts_with(close_bytes) {
            return Some((&input[..i], &input[i + close.len()..]));
        }
        i += 1;
    }
    None
}

/// 扫描节点或子图 ID：允许字母/数字/`_`，以及不构成边操作符起始的单个 `-`。
fn scan_id(text: &str) -> (&str, &str) {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < text.len() {
        let ch = text[i..].chars().next().unwrap();
        if ch.is_alphanumeric() || ch == '_' {
            i += ch.len_utf8();
            continue;
        }
        if ch == '-' {
            let next = bytes.get(i + 1).copied();
            // 停在边操作符起始（`--`, `-.`, `->`）或尾随 `-` 前，避免吞掉箭头。
            if i > 0
                && let Some(b) = next
                && b != b'-'
                && b != b'.'
                && b != b'>'
                && !b.is_ascii_whitespace()
                && !matches!(b, b'[' | b'{' | b'(')
            {
                i += 1;
                continue;
            }
        }
        break;
    }
    text.split_at(i)
}

/// 解析紧跟在节点 ID 后的形状与标签，返回 `(shape, label, rest)`。
fn parse_node_shape<'a>(input: &'a str) -> Option<(NodeShape, Cow<'a, str>, &'a str)> {
    // 先匹配多字符定界符，避免被单字符 `[` / `(` / `{` 抢先吃掉。
    let candidates: &[(&str, &str, NodeShape)] = &[
        ("(((", ")))", NodeShape::Circle),
        ("((", "))", NodeShape::Circle),
        ("([", "])", NodeShape::Rounded),
        ("[[", "]]", NodeShape::Subroutine),
        ("[(", ")]", NodeShape::Database),
        ("{{", "}}", NodeShape::Decision),
        ("[/", "/]", NodeShape::Rect),
        ("[\\", "\\]", NodeShape::Rect),
        ("[/", "\\]", NodeShape::Rect),
        ("[\\", "/]", NodeShape::Rect),
        (">", "]", NodeShape::Rounded),
        ("[", "]", NodeShape::Rect),
        ("(", ")", NodeShape::Rounded),
        ("{", "}", NodeShape::Decision),
    ];
    for &(open, close, shape) in candidates {
        if let Some(after_open) = input.strip_prefix(open) {
            let (raw_title, rest) = find_closing_delim(after_open, close)?;
            return Some((shape, label(raw_title)?, rest.trim_start()));
        }
    }
    None
}

/// 解析一条边操作符与可选标签，返回 `(dotted, label, rest)`。
fn parse_edge_op<'a>(input: &'a str) -> Option<(bool, Cow<'a, str>, &'a str)> {
    // 1. 内联标签：`-- 标签 -->` / `-- 标签 ---` / `-. 标签 .->` / `-. 标签 .-` / `== 标签 ==>`
    if let Some(after) = input.strip_prefix("-.")
        && !after.starts_with("->")
        && !after.starts_with(".->")
        && !after.starts_with('-')
    {
        if let Some((raw_label, rest)) = after.split_once(".->") {
            return Some((true, label(raw_label)?, rest.trim_start()));
        }
        if let Some((raw_label, rest)) = after.split_once(".-") {
            return Some((true, label(raw_label)?, rest.trim_start()));
        }
    }
    if let Some(after) = input.strip_prefix("--")
        && !after.starts_with('>')
        && !after.starts_with('-')
    {
        if let Some((raw_label, rest)) = after.split_once("-->") {
            return Some((false, label(raw_label)?, rest.trim_start()));
        }
        if let Some((raw_label, rest)) = after.split_once("---") {
            return Some((false, label(raw_label)?, rest.trim_start()));
        }
    }
    if let Some(after) = input.strip_prefix("==")
        && !after.starts_with('>')
        && !after.starts_with('=')
        && let Some((raw_label, rest)) = after.split_once("==>")
    {
        return Some((false, label(raw_label)?, rest.trim_start()));
    }

    // 2. 标准箭头与连线（含虚线、加粗、双向与无箭头线）
    let (dotted, mut rest) = if let Some(r) = input
        .strip_prefix("<-..->")
        .or_else(|| input.strip_prefix("<-.->"))
        .or_else(|| input.strip_prefix("-..->"))
        .or_else(|| input.strip_prefix("-.->"))
        .or_else(|| input.strip_prefix("-.-"))
    {
        (true, r.trim_start())
    } else {
        let r = input
            .strip_prefix("<--->")
            .or_else(|| input.strip_prefix("<-->"))
            .or_else(|| input.strip_prefix("<==>"))
            .or_else(|| input.strip_prefix("--->"))
            .or_else(|| input.strip_prefix("-->"))
            .or_else(|| input.strip_prefix("==>"))
            .or_else(|| input.strip_prefix("---"))
            .or_else(|| input.strip_prefix("==="))?;
        (false, r.trim_start())
    };

    // 3. 可选管道标签：`|标签|`
    let mut condition = Cow::Borrowed("");
    if let Some(tail) = rest.strip_prefix('|') {
        let (value, tail) = find_closing_delim(tail, "|")?;
        condition = label(value)?;
        rest = tail.trim_start();
    }
    Some((dotted, condition, rest))
}

/// 识别合法的 Mermaid 视觉/交互修饰指令（仅跳过配色，不把未知语句误放过）。
fn is_style_directive(line: &str) -> bool {
    if line.contains(char::is_control) {
        return false;
    }
    let mut parts = line.split_whitespace();
    let Some(kw) = parts.next() else {
        return false;
    };
    matches!(kw, "classDef" | "class" | "style" | "linkStyle" | "click")
        && parts.next().is_some()
        && parts.next().is_some()
}

fn parse_subgraph_header<'a>(rest: &'a str) -> Option<Cow<'a, str>> {
    let rest = rest.trim();
    if rest.is_empty() {
        return None;
    }
    if rest.starts_with('"') {
        return label(rest);
    }
    let (id, tail) = scan_id(rest);
    if !id.is_empty() {
        let tail = tail.trim_start();
        if tail.is_empty() {
            return Some(Cow::Borrowed(id));
        }
        if let Some(bracketed) = tail.strip_prefix('[') {
            let (raw_title, after) = find_closing_delim(bracketed, "]")?;
            if !after.trim().is_empty() {
                return None;
            }
            return label(raw_title);
        }
    }
    // 裸标题（如 `subgraph Phase 1`）
    label(rest)
}

impl<'a> Graph<'a> {
    fn node(&mut self, input: &mut &'a str, active_subgraph: Option<usize>) -> Option<usize> {
        let text = input.trim_start();
        let (id, rest) = scan_id(text);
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
            if index >= 96 {
                return None;
            }
            self.nodes.push(Node {
                id,
                label: Cow::Borrowed(id),
                shape: NodeShape::Rect,
                subgraph: active_subgraph,
            });
        } else if self.nodes[index].subgraph.is_none() && active_subgraph.is_some() {
            self.nodes[index].subgraph = active_subgraph;
        }
        *input = rest.trim_start();
        if matches!(input.as_bytes().first(), Some(b'[' | b'{' | b'(' | b'>')) {
            let (shape, title, next) = parse_node_shape(input)?;
            self.nodes[index].label = title;
            self.nodes[index].shape = shape;
            *input = next;
        }
        // 支持节点尾部 `:::className` 样式后缀（忽略配色，不阻断流程图解析）。
        if let Some(after_cls) = input.strip_prefix(":::") {
            let (cls, rest) = scan_id(after_cls);
            if cls.is_empty() {
                return None;
            }
            *input = rest.trim_start();
        }
        Some(index)
    }

    fn node_group(
        &mut self,
        input: &mut &'a str,
        active_subgraph: Option<usize>,
    ) -> Option<Vec<usize>> {
        let mut group = vec![self.node(input, active_subgraph)?];
        while let Some(after_amp) = input.strip_prefix('&') {
            *input = after_amp.trim_start();
            group.push(self.node(input, active_subgraph)?);
        }
        Some(group)
    }

    pub fn parse(source: &'a str) -> Option<Self> {
        // Bound work when rendering model output, including repeated references to long labels.
        if source.len() > 24 * 1024 {
            return None;
        }
        let (title, body) = strip_frontmatter(source);
        let mut lines = body
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.starts_with("%%"));
        let header = lines.next()?;
        let header = header.strip_suffix(';').unwrap_or(header);
        let mut header_parts = header.split_whitespace();
        let kind = header_parts.next()?;
        if !matches!(kind, "flowchart" | "graph") {
            return None;
        }
        let direction = match header_parts.next() {
            Some(dir_tok) => {
                if header_parts.next().is_some() {
                    return None;
                }
                parse_direction(dir_tok)?
            }
            None => Direction::TopDown,
        };

        let mut graph = Self {
            title,
            direction,
            ..Self::default()
        };
        let mut subgraph_stack: Vec<usize> = Vec::new();

        for line in lines {
            let mut rest = line.strip_suffix(';').unwrap_or(line).trim_end();
            if rest == "end" {
                subgraph_stack.pop()?;
                continue;
            }
            if let Some(after) = rest.strip_prefix("subgraph")
                && (after.is_empty() || after.starts_with(char::is_whitespace))
            {
                if graph.subgraphs.len() >= 16 {
                    return None;
                }
                let title = parse_subgraph_header(after)?;
                let parent = subgraph_stack.last().copied();
                let sg_idx = graph.subgraphs.len();
                graph.subgraphs.push(Subgraph { title, parent });
                subgraph_stack.push(sg_idx);
                continue;
            }
            if let Some(after) = rest.strip_prefix("direction")
                && after.starts_with(char::is_whitespace)
            {
                let mut parts = after.split_whitespace();
                let d = parts.next().and_then(parse_direction)?;
                if parts.next().is_some() {
                    return None;
                }
                if subgraph_stack.is_empty() {
                    graph.direction = d;
                }
                continue;
            }
            if is_style_directive(rest) {
                continue;
            }

            let active_sg = subgraph_stack.last().copied();
            let mut from_group = graph.node_group(&mut rest, active_sg)?;
            while !rest.is_empty() {
                let (dotted, condition, next_rest) = parse_edge_op(rest)?;
                rest = next_rest;
                let to_group = graph.node_group(&mut rest, active_sg)?;
                for &from in &from_group {
                    for &to in &to_group {
                        if graph.edges.len() >= 192 {
                            return None;
                        }
                        graph.edges.push(Edge {
                            from,
                            to,
                            label: condition.clone(),
                            dotted,
                        });
                    }
                }
                from_group = to_group;
            }
        }

        if !subgraph_stack.is_empty() {
            return None;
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

    fn ensure_state_node(
        &mut self,
        raw: &'a str,
        is_source: bool,
        active_subgraph: Option<usize>,
    ) -> Option<usize> {
        let token = raw.trim();
        if token == "[*]" {
            let (id, title) = if is_source {
                ("__start__", "开始")
            } else {
                ("__end__", "结束")
            };
            if let Some(pos) = self.nodes.iter().position(|n| n.id == id) {
                return Some(pos);
            }
            if self.nodes.len() >= 64 {
                return None;
            }
            let idx = self.nodes.len();
            self.nodes.push(Node {
                id,
                label: Cow::Borrowed(title),
                shape: NodeShape::Circle,
                subgraph: active_subgraph,
            });
            return Some(idx);
        }
        let (id, rest) = scan_id(token);
        if id.is_empty() || !rest.trim().is_empty() {
            return None;
        }
        if let Some(pos) = self.nodes.iter().position(|n| n.id == id) {
            if self.nodes[pos].subgraph.is_none() && active_subgraph.is_some() {
                self.nodes[pos].subgraph = active_subgraph;
            }
            return Some(pos);
        }
        if self.nodes.len() >= 96 {
            return None;
        }
        let idx = self.nodes.len();
        self.nodes.push(Node {
            id,
            label: Cow::Borrowed(id),
            shape: NodeShape::Rounded,
            subgraph: active_subgraph,
        });
        Some(idx)
    }

    /// 解析 `stateDiagram-v2` / `stateDiagram` 为共享 `Graph`，直接复用横向/纵向/紧凑布局。
    pub fn parse_state_diagram(source: &'a str) -> Option<Self> {
        if source.len() > 24 * 1024 {
            return None;
        }
        let (title, body) = strip_frontmatter(source);
        let mut lines = body
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.starts_with("%%"));
        let header = lines.next()?;
        let header = header.strip_suffix(';').unwrap_or(header).trim();
        if !matches!(header, "stateDiagram-v2" | "stateDiagram") {
            return None;
        }

        let mut graph = Self {
            title,
            ..Self::default()
        };
        let mut subgraph_stack: Vec<usize> = Vec::new();

        for raw_line in lines {
            let line = raw_line.strip_suffix(';').unwrap_or(raw_line).trim();
            if line.is_empty() {
                continue;
            }
            if line == "}" {
                subgraph_stack.pop()?;
                continue;
            }
            if let Some(after) = line.strip_prefix("direction")
                && after.starts_with(char::is_whitespace)
            {
                let mut parts = after.split_whitespace();
                let d = parts.next().and_then(parse_direction)?;
                if parts.next().is_some() {
                    return None;
                }
                if subgraph_stack.is_empty() {
                    graph.direction = d;
                }
                continue;
            }
            if is_style_directive(line) {
                continue;
            }
            if let Some(after_state) = line.strip_prefix("state")
                && after_state.starts_with(char::is_whitespace)
            {
                let rest = after_state.trim();
                if let Some(before_brace) = rest.strip_suffix('{') {
                    if graph.subgraphs.len() >= 16 {
                        return None;
                    }
                    let title = parse_state_decl_title(before_brace.trim())?;
                    let parent = subgraph_stack.last().copied();
                    let sg_idx = graph.subgraphs.len();
                    graph.subgraphs.push(Subgraph { title, parent });
                    subgraph_stack.push(sg_idx);
                    continue;
                }
                // `state "描述" as S1`
                let (title, id) = parse_state_alias(rest)?;
                let idx = graph.ensure_state_node(id, false, subgraph_stack.last().copied())?;
                graph.nodes[idx].label = title;
                continue;
            }

            let active_sg = subgraph_stack.last().copied();
            if let Some((lhs, rhs)) = line.split_once("-->") {
                if graph.edges.len() >= 128 {
                    return None;
                }
                let (to_raw, edge_label) = match rhs.split_once(':') {
                    Some((t, l)) => (t.trim(), label(l)?),
                    None => (rhs.trim(), Cow::Borrowed("")),
                };
                let from = graph.ensure_state_node(lhs, true, active_sg)?;
                let to = graph.ensure_state_node(to_raw, false, active_sg)?;
                graph.edges.push(Edge {
                    from,
                    to,
                    label: edge_label,
                    dotted: false,
                });
                continue;
            }

            // `S1 : 状态描述`
            if let Some((lhs, rhs)) = line.split_once(':') {
                let idx = graph.ensure_state_node(lhs, false, active_sg)?;
                graph.nodes[idx].label = label(rhs)?;
                continue;
            }

            return None;
        }

        if !subgraph_stack.is_empty() || graph.nodes.is_empty() {
            return None;
        }
        let repeated: usize = graph
            .edges
            .iter()
            .map(|e| {
                let node = &graph.nodes[e.to];
                node.id.len() + node.label.len()
            })
            .sum();
        (repeated <= 32 * 1024).then_some(graph)
    }
}

fn parse_state_alias<'a>(rest: &'a str) -> Option<(Cow<'a, str>, &'a str)> {
    let bytes = rest.as_bytes();
    for i in 0..bytes.len().saturating_sub(3) {
        if bytes[i].is_ascii_whitespace()
            && bytes[i + 1].eq_ignore_ascii_case(&b'a')
            && bytes[i + 2].eq_ignore_ascii_case(&b's')
            && bytes[i + 3].is_ascii_whitespace()
        {
            let title = label(rest[..i].trim())?;
            let id = rest[i + 4..].trim();
            return (!id.is_empty()).then_some((title, id));
        }
    }
    None
}

fn parse_state_decl_title<'a>(rest: &'a str) -> Option<Cow<'a, str>> {
    if let Some((title, _id)) = parse_state_alias(rest) {
        return Some(title);
    }
    label(rest)
}
