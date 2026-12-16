//! `classDiagram` 与 `erDiagram` 的共享卡片网格 + 关系渲染。

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::editor::display_width;
use crate::markdown::{RenderedLine, wrap_styled_spans_rich};
use crate::theme::Theme;

pub(super) struct CardDiagram {
    pub cards: Vec<Card>,
    pub relations: Vec<Relation>,
}

pub(super) struct Card {
    pub name: String,
    pub stereotype: Option<String>,
    pub fields: Vec<String>,
    pub methods: Vec<String>,
}

pub(super) struct Relation {
    pub from: String,
    pub connector: String,
    pub to: String,
    pub label: String,
}

fn valid_ident(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '~' | '.'))
}

fn unquote(s: &str) -> &str {
    let s = s.trim();
    if let Some(inner) = s.strip_prefix('"').and_then(|t| t.strip_suffix('"')) {
        inner.trim()
    } else {
        s
    }
}

impl CardDiagram {
    fn ensure_card(&mut self, name: &str) -> Option<usize> {
        if !valid_ident(name) {
            return None;
        }
        if let Some(pos) = self.cards.iter().position(|c| c.name == name) {
            return Some(pos);
        }
        if self.cards.len() >= 32 {
            return None;
        }
        let idx = self.cards.len();
        self.cards.push(Card {
            name: name.to_owned(),
            stereotype: None,
            fields: Vec::new(),
            methods: Vec::new(),
        });
        Some(idx)
    }

    pub fn parse_class_diagram(source: &str) -> Option<Self> {
        if source.len() > 16 * 1024 {
            return None;
        }
        let mut lines = source
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.starts_with("%%"));
        let header = lines.next()?;
        let header = header.strip_suffix(';').unwrap_or(header).trim();
        if header != "classDiagram" {
            return None;
        }

        let mut diagram = Self {
            cards: Vec::new(),
            relations: Vec::new(),
        };
        let mut open_class: Option<usize> = None;

        for raw_line in lines {
            let line = raw_line.strip_suffix(';').unwrap_or(raw_line).trim();
            if line.is_empty() || line.contains(char::is_control) {
                continue;
            }
            if let Some(idx) = open_class {
                if line == "}" {
                    open_class = None;
                    continue;
                }
                push_class_member(&mut diagram.cards[idx], line);
                continue;
            }

            if line.starts_with("direction ") || line.starts_with("note ") {
                continue;
            }
            if let Some(rest) = line.strip_prefix("class ") {
                let rest = rest.trim();
                if let Some(before_brace) = rest.strip_suffix('{') {
                    let name = before_brace.split_whitespace().next()?;
                    let idx = diagram.ensure_card(name)?;
                    open_class = Some(idx);
                    continue;
                }
                let name = rest.split_whitespace().next()?;
                diagram.ensure_card(name)?;
                continue;
            }

            if let Some(rel) = parse_class_relation(line) {
                if diagram.relations.len() >= 64 {
                    return None;
                }
                diagram.ensure_card(&rel.from)?;
                diagram.ensure_card(&rel.to)?;
                diagram.relations.push(rel);
                continue;
            }

            // `ClassName : +member`
            if let Some((lhs, rhs)) = line.split_once(':') {
                let name = lhs.trim();
                let member = rhs.trim();
                if valid_ident(name) && !member.is_empty() {
                    let idx = diagram.ensure_card(name)?;
                    push_class_member(&mut diagram.cards[idx], member);
                    continue;
                }
            }

            return None;
        }

        if open_class.is_some() || diagram.cards.is_empty() {
            return None;
        }
        Some(diagram)
    }

    pub fn parse_er_diagram(source: &str) -> Option<Self> {
        if source.len() > 16 * 1024 {
            return None;
        }
        let mut lines = source
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.starts_with("%%"));
        let header = lines.next()?;
        let header = header.strip_suffix(';').unwrap_or(header).trim();
        if header != "erDiagram" {
            return None;
        }

        let mut diagram = Self {
            cards: Vec::new(),
            relations: Vec::new(),
        };
        let mut open_entity: Option<usize> = None;

        for raw_line in lines {
            let line = raw_line.strip_suffix(';').unwrap_or(raw_line).trim();
            if line.is_empty() || line.contains(char::is_control) {
                continue;
            }
            if let Some(idx) = open_entity {
                if line == "}" {
                    open_entity = None;
                    continue;
                }
                if diagram.cards[idx].fields.len() < 32 {
                    diagram.cards[idx].fields.push(line.to_owned());
                }
                continue;
            }

            if line.starts_with("direction ") {
                continue;
            }
            if let Some(before_brace) = line.strip_suffix('{') {
                let name = before_brace.trim();
                let idx = diagram.ensure_card(name)?;
                open_entity = Some(idx);
                continue;
            }
            if let Some(rel) = parse_er_relation(line) {
                if diagram.relations.len() >= 64 {
                    return None;
                }
                diagram.ensure_card(&rel.from)?;
                diagram.ensure_card(&rel.to)?;
                diagram.relations.push(rel);
                continue;
            }
            if valid_ident(line) {
                diagram.ensure_card(line)?;
                continue;
            }
            return None;
        }

        if open_entity.is_some() || diagram.cards.is_empty() {
            return None;
        }
        Some(diagram)
    }
}

fn push_class_member(card: &mut Card, member: &str) {
    if member.starts_with("<<") && member.ends_with(">>") {
        card.stereotype = Some(member.to_owned());
        return;
    }
    if member.contains('(') && member.contains(')') {
        if card.methods.len() < 24 {
            card.methods.push(member.to_owned());
        }
    } else if card.fields.len() < 24 {
        card.fields.push(member.to_owned());
    }
}

fn parse_class_relation(line: &str) -> Option<Relation> {
    let (lhs_part, label) = match line.split_once(':') {
        Some((l, r)) => (l.trim(), unquote(r).to_owned()),
        None => (line, String::new()),
    };
    const OPS: &[(&str, &str)] = &[
        ("<|--", "◀──"),
        ("--|>", "──▶"),
        ("<|..", "◀┄┄"),
        ("..|>", "┄┄▶"),
        ("*--", "◆──"),
        ("--*", "──◆"),
        ("o--", "◇──"),
        ("--o", "──◇"),
        ("-->", "──▶"),
        ("<--", "◀──"),
        ("..>", "┄┄▶"),
        ("<..", "◀┄┄"),
        ("--", "───"),
        ("..", "┄┄┄"),
    ];
    for &(op, glyph) in OPS {
        if let Some((left, right)) = lhs_part.split_once(op) {
            let mut left_parts = left.split_whitespace();
            let from = left_parts.next()?;
            let left_card = left_parts.next().map(unquote).unwrap_or("");
            let right_tokens: Vec<&str> = right.split_whitespace().collect();
            let (right_card, to) = match right_tokens.as_slice() {
                [to] => ("", *to),
                [card, to] => (unquote(card), *to),
                _ => return None,
            };
            if !valid_ident(from) || !valid_ident(to) {
                return None;
            }
            let connector = match (left_card.is_empty(), right_card.is_empty()) {
                (true, true) => glyph.to_owned(),
                (false, true) => format!("{left_card} {glyph}"),
                (true, false) => format!("{glyph} {right_card}"),
                (false, false) => format!("{left_card} {glyph} {right_card}"),
            };
            return Some(Relation {
                from: from.to_owned(),
                connector,
                to: to.to_owned(),
                label,
            });
        }
    }
    None
}

fn er_left_card(sym: &str) -> Option<&'static str> {
    match sym {
        "||" | "|1" => Some("1"),
        "|o" | "o|" => Some("0..1"),
        "}|" | "|{" => Some("1..*"),
        "}o" | "o{" => Some("0..*"),
        _ => None,
    }
}

fn er_right_card(sym: &str) -> Option<&'static str> {
    er_left_card(sym)
}

fn parse_er_relation(line: &str) -> Option<Relation> {
    let (lhs_part, label) = match line.split_once(':') {
        Some((l, r)) => (l.trim(), unquote(r).to_owned()),
        None => return None,
    };
    let tokens: Vec<&str> = lhs_part.split_whitespace().collect();
    if tokens.len() != 3 {
        return None;
    }
    let (from, op, to) = (tokens[0], tokens[1], tokens[2]);
    if !valid_ident(from) || !valid_ident(to) {
        return None;
    }
    let (mid, dotted) = if let Some((l, r)) = op.split_once("--") {
        ((l, r), false)
    } else if let Some((l, r)) = op.split_once("..") {
        ((l, r), true)
    } else {
        return None;
    };
    let lc = er_left_card(mid.0)?;
    let rc = er_right_card(mid.1)?;
    let link = if dotted { "┄┄" } else { "──" };
    Some(Relation {
        from: from.to_owned(),
        connector: format!("{lc} {link} {rc}"),
        to: to.to_owned(),
        label,
    })
}

fn clip_to_width(text: &str, max_w: usize) -> String {
    if display_width(text) <= max_w {
        return text.to_owned();
    }
    let mut out = String::new();
    let mut w = 0;
    for ch in text.chars() {
        let cw = display_width(&ch.to_string());
        if w + cw + 1 > max_w {
            break;
        }
        out.push(ch);
        w += cw;
    }
    if max_w >= 1 {
        out.push('…');
    }
    out
}

fn render_card_box(card: &Card, max_w: usize, theme: &Theme) -> Vec<Line<'static>> {
    let inner_cap = max_w.saturating_sub(4).max(4);
    let mut content_w = display_width(&card.name);
    if let Some(st) = &card.stereotype {
        content_w = content_w.max(display_width(st));
    }
    for s in card.fields.iter().chain(&card.methods) {
        content_w = content_w.max(display_width(s));
    }
    let inner_w = content_w.min(inner_cap).max(4);
    let box_w = inner_w + 4;
    let bar = "─".repeat(box_w - 2);

    let border = Style::default().fg(theme.accent);
    let title_style = Style::default()
        .fg(theme.accent)
        .add_modifier(Modifier::BOLD);
    let text_style = Style::default().fg(theme.text);
    let dim_style = Style::default().fg(theme.text_dim);

    let mut lines = Vec::new();
    lines.push(Line::from(Span::styled(format!("┌{bar}┐"), border)));

    if let Some(st) = &card.stereotype {
        let clipped = clip_to_width(st, inner_w);
        let pad = inner_w.saturating_sub(display_width(&clipped));
        let left_p = pad / 2;
        let right_p = pad - left_p;
        lines.push(Line::from(vec![
            Span::styled("│ ", border),
            Span::raw(" ".repeat(left_p)),
            Span::styled(clipped, dim_style),
            Span::raw(" ".repeat(right_p)),
            Span::styled(" │", border),
        ]));
    }

    let name_clipped = clip_to_width(&card.name, inner_w);
    let pad = inner_w.saturating_sub(display_width(&name_clipped));
    let left_p = pad / 2;
    let right_p = pad - left_p;
    lines.push(Line::from(vec![
        Span::styled("│ ", border),
        Span::raw(" ".repeat(left_p)),
        Span::styled(name_clipped, title_style),
        Span::raw(" ".repeat(right_p)),
        Span::styled(" │", border),
    ]));

    if !card.fields.is_empty() {
        lines.push(Line::from(Span::styled(format!("├{bar}┤"), border)));
        for f in &card.fields {
            let clipped = clip_to_width(f, inner_w);
            let pad = inner_w.saturating_sub(display_width(&clipped));
            lines.push(Line::from(vec![
                Span::styled("│ ", border),
                Span::styled(clipped, text_style),
                Span::raw(" ".repeat(pad)),
                Span::styled(" │", border),
            ]));
        }
    }

    if !card.methods.is_empty() {
        lines.push(Line::from(Span::styled(format!("├{bar}┤"), border)));
        for m in &card.methods {
            let clipped = clip_to_width(m, inner_w);
            let pad = inner_w.saturating_sub(display_width(&clipped));
            lines.push(Line::from(vec![
                Span::styled("│ ", border),
                Span::styled(clipped, text_style),
                Span::raw(" ".repeat(pad)),
                Span::styled(" │", border),
            ]));
        }
    }

    lines.push(Line::from(Span::styled(format!("└{bar}┘"), border)));
    lines
}

pub(super) fn render(diagram: &CardDiagram, width: usize, theme: &Theme) -> Vec<RenderedLine> {
    let boxes: Vec<Vec<Line<'static>>> = diagram
        .cards
        .iter()
        .map(|c| render_card_box(c, width, theme))
        .collect();

    let mut rows: Vec<RenderedLine> = Vec::new();
    let mut i = 0;
    while i < boxes.len() {
        // 贪心把多个卡片横排在同一行（卡片间留 2 列空隙）
        let mut row_boxes = vec![&boxes[i]];
        let mut used_w = boxes[i][0].width();
        i += 1;
        while i < boxes.len() {
            let bw = boxes[i][0].width();
            if used_w + 2 + bw <= width {
                used_w += 2 + bw;
                row_boxes.push(&boxes[i]);
                i += 1;
            } else {
                break;
            }
        }
        let max_h = row_boxes.iter().map(|b| b.len()).max().unwrap_or(0);
        for y in 0..max_h {
            let mut merged = Line::default();
            for (bi, b) in row_boxes.iter().enumerate() {
                if bi > 0 {
                    merged.push_span("  ");
                }
                if y < b.len() {
                    for sp in &b[y].spans {
                        merged.push_span(sp.clone());
                    }
                } else {
                    merged.push_span(" ".repeat(b[0].width()));
                }
            }
            rows.push(RenderedLine::hard(merged));
        }
        if i < boxes.len() {
            rows.push(RenderedLine::hard(Line::default()));
        }
    }

    if !diagram.relations.is_empty() {
        rows.push(RenderedLine::hard(Line::default()));
        let accent = Style::default().fg(theme.accent);
        let warn = Style::default().fg(theme.warning);
        let dim = Style::default().fg(theme.text_dim);
        for rel in &diagram.relations {
            let mut spans = vec![
                Span::styled(rel.from.clone(), accent),
                Span::styled(format!("  {}  ", rel.connector), dim),
                Span::styled(rel.to.clone(), accent),
            ];
            if !rel.label.is_empty() {
                spans.push(Span::styled(" : ", dim));
                spans.push(Span::styled(rel.label.clone(), warn));
            }
            rows.extend(wrap_styled_spans_rich(spans, None, None, width));
        }
    }

    rows
}
