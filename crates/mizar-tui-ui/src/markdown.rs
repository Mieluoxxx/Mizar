use std::sync::Arc;

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::emphasis::EmphasisConfig;
use crate::hyperlink::{LineLink, sanitize_link_url};
use crate::theme::Theme;

mod block;
mod code;
mod highlight;
mod inline;
mod links;
pub(crate) mod math;
mod mermaid;
mod streaming;
mod table;
mod tree;
mod wrap;

pub use block::render_markdown_rich;
pub(crate) use block::render_with_view;
pub(crate) use code::{CopySource, selected_code};
pub use inline::{parse_inline_rich, render_inline_line_rich, wrap_spans_with_bare_links};
pub(crate) use mermaid::DiagramHeader;

pub(crate) use streaming::StreamingMarkdown;
pub(crate) use table::{clip_spans_to_width, spans_display_width};
pub use wrap::wrap_styled_spans_rich;

use inline::parse_inline_segments;
use links::{make_direct_link_span, try_parse_angle_autolink, try_parse_bare_url, try_parse_link};

#[derive(Clone, Copy, Default)]
pub(crate) struct MarkdownView<'a> {
    pub thinking: bool,
    pub offset: usize,
    pub graphics: bool,
    pub diagram_extra_cols: usize,
    pub show_source: &'a [(bool, usize)],
    pub mode: mizar_client_core::InteractionMode,
}

#[derive(Debug, Clone, Default)]
pub struct RenderedLine {
    pub line: Line<'static>,
    pub soft_wrapped: bool,
    pub(crate) diagram_continuation: bool,
    pub links: Vec<LineLink>,
    pub(crate) formulas: Vec<math::InlineFormula>,
    pub(crate) diagram: Option<Box<DiagramHeader>>,
    pub(crate) copy: CopySource,
}

impl RenderedLine {
    pub(crate) fn copy_start(&self, user: bool) -> u16 {
        match self.copy {
            CopySource::Wrapped { prefix, .. } | CopySource::Table { prefix, .. }
                if self.soft_wrapped || user =>
            {
                prefix
            }
            _ => 0,
        }
    }

    pub(crate) fn style_reasoning(&mut self, theme: &Theme) {
        for span in &mut self.line.spans {
            span.style = span.style.fg(theme.text_dim).add_modifier(Modifier::ITALIC);
        }
        if matches!(self.copy, CopySource::Code { .. }) {
            return;
        }
        self.copy.indent(2);
        self.line
            .spans
            .insert(0, Span::styled("┆ ", Style::default().fg(theme.text_dim)));
        for formula in &mut self.formulas {
            formula.col = formula.col.saturating_add(2);
        }
        for link in &mut self.links {
            *link = link.shifted(2);
        }
    }

    pub fn hard(line: Line<'static>) -> Self {
        Self {
            line,
            soft_wrapped: false,
            links: Vec::new(),
            formulas: Vec::new(),
            diagram: None,
            diagram_continuation: false,
            copy: Default::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LinkMeta {
    url: Arc<str>,
    group_id: u32,
}

#[derive(Debug, Clone)]
struct RichSpan {
    span: Span<'static>,
    link: Option<LinkMeta>,
    math: Option<Arc<str>>,
}

impl RichSpan {
    fn plain(span: Span<'static>) -> Self {
        Self {
            span,
            link: None,
            math: None,
        }
    }

    fn linked(span: Span<'static>, link: LinkMeta) -> Self {
        Self {
            span,
            link: Some(link),
            math: None,
        }
    }
}

struct InlineCtx<'a> {
    math: bool,
    theme: &'a Theme,
    emphasis: &'a EmphasisConfig,
    next_link_group: &'a mut u32,
}

impl<'a> InlineCtx<'a> {
    fn next_link_meta(&mut self, raw_url: &str) -> Option<LinkMeta> {
        let clean_url = sanitize_link_url(raw_url)?;
        *self.next_link_group = self.next_link_group.saturating_add(1);
        Some(LinkMeta {
            url: Arc::from(clean_url),
            group_id: *self.next_link_group,
        })
    }

    fn parse(
        &mut self,
        line: &str,
        base: Style,
        allow_lead_label_icon: bool,
        in_link: bool,
    ) -> Vec<RichSpan> {
        parse_inline_segments(line, base, self, allow_lead_label_icon, in_link)
    }

    fn make_direct_link(&mut self, display: &str, raw_url: &str, base: Style) -> Option<RichSpan> {
        make_direct_link_span(display, raw_url, base, self.theme, self.next_link_group)
    }

    fn render_link(&mut self, label: &str, raw_url: &str, base: Style) -> Option<Vec<RichSpan>> {
        let meta = self.next_link_meta(raw_url)?;
        let link_style = base.fg(self.theme.link).add_modifier(Modifier::UNDERLINED);
        let mut inner = self.parse(label, link_style, false, true);
        for rs in &mut inner {
            rs.span.style = rs.span.style.add_modifier(Modifier::UNDERLINED);
            rs.link = Some(meta.clone());
        }
        Some(inner)
    }

    fn try_parse_any_link(
        &mut self,
        line: &str,
        byte_idx: usize,
        base: Style,
    ) -> Option<(Vec<RichSpan>, usize)> {
        let tail = &line[byte_idx..];
        if tail.starts_with('[')
            && let Some((label, url, next_byte)) = try_parse_link(line, byte_idx)
            && let Some(link_spans) = self.render_link(label, url, base)
        {
            return Some((link_spans, next_byte));
        }
        if tail.starts_with('<')
            && let Some((url, next_byte)) = try_parse_angle_autolink(line, byte_idx)
            && let Some(link_span) = self.make_direct_link(url, url, base)
        {
            return Some((vec![link_span], next_byte));
        }
        if tail.starts_with(['h', 'H'])
            && let Some((url, next_byte)) = try_parse_bare_url(line, byte_idx)
            && let Some(link_span) = self.make_direct_link(url, url, base)
        {
            return Some((vec![link_span], next_byte));
        }
        None
    }
}

fn shift_rendered_lines_links(lines: &mut [RenderedLine], base: u32) -> u32 {
    let mut max_group = base;
    for rl in lines {
        for link in &mut rl.links {
            if base > 0 {
                link.group_id = link.group_id.saturating_add(base);
            }
            if link.group_id > max_group {
                max_group = link.group_id;
            }
        }
    }
    max_group
}

pub fn extend_rendered_lines_with_base(
    dst: &mut Vec<RenderedLine>,
    mut src: Vec<RenderedLine>,
    max_group: &mut u32,
) {
    *max_group = shift_rendered_lines_links(&mut src, *max_group);
    dst.extend(src);
}

pub fn extend_rendered_lines_reindexed(dst: &mut Vec<RenderedLine>, src: Vec<RenderedLine>) {
    let mut base = dst
        .iter()
        .flat_map(|rl| rl.links.iter().map(|l| l.group_id))
        .max()
        .unwrap_or(0);
    extend_rendered_lines_with_base(dst, src, &mut base);
}
