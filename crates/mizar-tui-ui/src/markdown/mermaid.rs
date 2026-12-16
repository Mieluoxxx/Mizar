//! Native Mermaid previews and per-fence controls. All offsets refer to the
//! original message, never to highlighted, soft-wrapped or generated text.

mod cards;
mod layout;
mod parse;
mod pie;
mod sequence;

use std::ops::Range;

use mizar_client_core::ui_text;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::{MarkdownView, RenderedLine, streaming::Fence};
use crate::editor::display_width;
use crate::theme::Theme;

#[derive(Clone, Debug)]
pub(crate) struct DiagramHeader {
    pub source: Range<usize>,
    pub thinking: bool,
    pub can_toggle: bool,
    pub toggle: Range<usize>,
    pub copy: Range<usize>,
}

enum Diagram<'a> {
    Flow(parse::Graph<'a>),
    Sequence(sequence::SequenceDiagram<'a>),
    Cards(cards::CardDiagram),
    Pie(pie::PieDiagram<'a>),
}

impl<'a> Diagram<'a> {
    fn parse(source: &'a str) -> Option<Self> {
        if let Some(g) = parse::Graph::parse(source) {
            return Some(Self::Flow(g));
        }
        if let Some(g) = parse::Graph::parse_state_diagram(source) {
            return Some(Self::Flow(g));
        }
        if let Some(s) = sequence::SequenceDiagram::parse(source) {
            return Some(Self::Sequence(s));
        }
        if let Some(c) = cards::CardDiagram::parse_class_diagram(source) {
            return Some(Self::Cards(c));
        }
        if let Some(c) = cards::CardDiagram::parse_er_diagram(source) {
            return Some(Self::Cards(c));
        }
        if let Some(p) = pie::PieDiagram::parse(source) {
            return Some(Self::Pie(p));
        }
        None
    }

    fn render(&self, width: usize, theme: &Theme) -> Vec<RenderedLine> {
        match self {
            Self::Flow(g) => layout::render(g, width, theme),
            Self::Sequence(s) => sequence::render(s, width, theme),
            Self::Cards(c) => cards::render(c, width, theme),
            Self::Pie(p) => pie::render(p, width, theme),
        }
    }
}

impl Fence {
    pub(super) fn mermaid_rows(
        &self,
        text: &str,
        range: Range<usize>,
        view: MarkdownView<'_>,
        width: usize,
        theme: &Theme,
    ) -> Vec<RenderedLine> {
        let raw = &text[range.clone()];
        let source = raw
            .strip_suffix("\r\n")
            .or_else(|| raw.strip_suffix('\n'))
            .unwrap_or(raw);
        let diagram = Diagram::parse(source);
        let preview = diagram
            .as_ref()
            .filter(|_| !view.show_source.contains(&(view.thinking, range.start)));
        let mut header = DiagramHeader {
            source: range.start..range.start + source.len(),
            thinking: view.thinking,
            can_toggle: diagram.is_some(),
            toggle: 0..0,
            copy: 0..0,
        };
        let dim = Style::default().fg(theme.text_dim);
        let action = Style::default()
            .fg(theme.link)
            .add_modifier(Modifier::UNDERLINED);
        let toggle = if diagram.is_none() {
            ""
        } else if preview.is_some() {
            ui_text("源码", "Source")
        } else {
            ui_text("预览", "Preview")
        };
        let mut copy = ui_text("复制源码", "Copy source");
        if display_width(copy) > width {
            copy = ui_text("复制", "Copy");
        }
        let mut rows = Vec::new();
        let mut line = if width >= 10 {
            Line::from(Span::styled("┌─ mermaid", dim))
        } else {
            Line::default()
        };
        let mut push_action = |title: &'static str, is_copy: bool| {
            let title = if display_width(title) <= width {
                title
            } else if preview.is_some() {
                "Code"
            } else {
                "View"
            };
            let len = display_width(title);
            if line.width() > 0 && line.width() + 2 + len > width {
                let mut row = RenderedLine::hard(std::mem::take(&mut line));
                if !header.toggle.is_empty() {
                    row.diagram = Some(Box::new(header.clone()));
                    header.toggle = 0..0;
                }
                rows.push(row);
            }
            if line.width() > 0 {
                line.push_span("  ");
            }
            let cols = line.width()..line.width() + len;
            if is_copy {
                header.copy = cols;
            } else {
                header.toggle = cols;
            }
            line.push_span(Span::styled(title, action));
        };
        if !toggle.is_empty() {
            push_action(toggle, false);
        }
        push_action(copy, true);
        let mut row = RenderedLine::hard(line);
        row.diagram = Some(Box::new(header));
        rows.push(row);
        self.mark_chrome(&mut rows);
        if let Some(diagram) = preview {
            rows.extend(diagram.render(width, theme));
        } else {
            for line in raw.lines() {
                let offset = line.as_ptr() as usize - text.as_ptr() as usize;
                rows.extend(self.render_line(line, offset, width, theme).0);
            }
        }
        rows.push(self.footer(theme));
        rows
    }
}
