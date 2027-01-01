mod outline;

use std::ops::Range;
use std::sync::LazyLock;

use merman_ascii::{
    AsciiCapability, AsciiColorMode, AsciiColorTheme, AsciiError, AsciiGraphPresentation,
    AsciiLayoutProfile, AsciiOutput, AsciiOutputEncoding, AsciiRenderOptions, AsciiRenderer,
    AsciiResourceLimitId, AsciiResourcePolicy, AsciiRgb, AsciiTerminalPalette, AsciiTrimPolicy,
    AsciiViewportPolicy, OverflowPolicy, TerminalWidthProfile, ascii_capabilities,
};
use merman_core::semantic::SemanticParser;
use merman_model::OperationControl;
use merman_model::runtime::{OperationContext, RuntimePolicy};
use merman_model::semantic::{ParsedSemanticDiagram, SemanticDiagramModel};
use mizar_client_core::ui_text;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use super::{
    MarkdownView, RenderedLine,
    streaming::{Fence, footer, mark_chrome},
    wrap_styled_spans_rich,
};
use crate::editor::display_width;
use crate::theme::Theme;

const MAX_SOURCE_BYTES: usize = 64 * 1024;

static PARSER: LazyLock<SemanticParser> = LazyLock::new(SemanticParser::new);
static CAPABILITIES: LazyLock<&'static [AsciiCapability]> = LazyLock::new(ascii_capabilities);

#[derive(Clone, Debug)]
pub(crate) struct DiagramHeader {
    pub source: Range<usize>,
    pub thinking: bool,
    pub can_toggle: bool,
    pub warning: Option<&'static str>,
    pub math_rows: Option<u16>,
    pub toggle: Range<usize>,
    pub copy: Range<usize>,
}

struct Diagram {
    parsed: ParsedSemanticDiagram,
    capability: &'static AsciiCapability,
}

impl Diagram {
    fn parse(source: &str) -> Result<Self, &'static str> {
        if source.len() > MAX_SOURCE_BYTES {
            return Err(ui_text("图表源码超过 64 KiB", "source exceeds 64 KiB"));
        }
        let parsed = PARSER
            .parse_diagram_sync(source)
            .map_err(|_| ui_text("图表解析失败", "parse failed"))?;
        if matches!(parsed.model, SemanticDiagramModel::Error(_)) {
            return Err(ui_text("图表语法无效", "invalid diagram"));
        }
        let capability = capability_for(&parsed.metadata.diagram_type)
            .filter(|cap| cap.semantic_coverage.is_some())
            .ok_or(ui_text("不支持该图表类型", "unsupported diagram type"))?;
        Ok(Self { parsed, capability })
    }

    fn render(
        &self,
        width: usize,
        theme: &Theme,
    ) -> (Option<Vec<RenderedLine>>, Option<&'static str>) {
        let width = width.max(4);
        let control = OperationControl::new();
        let Ok(ctx) = RuntimePolicy::deterministic().begin_operation() else {
            return (None, Some(ui_text("布局初始化失败", "layout unavailable")));
        };
        let render = |palette| {
            try_render(
                &self.parsed,
                self.capability,
                width,
                palette,
                &control,
                &ctx,
            )
        };
        // Only Plain supports Adaptive and structured text fallback. Repeating a
        // fully exhausted layout in another color mode would block the UI twice.
        if theme.truecolor
            && let Some(palette) = terminal_palette(theme)
        {
            match render(Some(palette)) {
                Ok(output) => return (Some(parse_ansi_lines(&output.text, theme.text)), None),
                Err(err @ AsciiError::ResourceLimitExceeded(limit))
                    if limit.limit == AsciiResourceLimitId::MaxLayoutWorkUnits =>
                {
                    return self.fallback(err, width, theme);
                }
                Err(_) => {}
            }
        }
        match render(None) {
            Ok(output) => (Some(plain_rows(&output.text, width, theme)), None),
            Err(err) => self.fallback(err, width, theme),
        }
    }

    fn fallback(
        &self,
        err: AsciiError,
        width: usize,
        theme: &Theme,
    ) -> (Option<Vec<RenderedLine>>, Option<&'static str>) {
        // Do not log parser excerpts, labels or other user-provided content.
        let reason = match err {
            AsciiError::ResourceLimitExceeded(limit)
                if limit.limit == AsciiResourceLimitId::MaxLayoutWorkUnits =>
            {
                ui_text("布局计算量超过上限", "layout work limit reached")
            }
            AsciiError::RoutingSearchExhausted { .. } => {
                ui_text("连线路径搜索失败", "edge routing failed")
            }
            AsciiError::PortCapacityExceeded { .. } => {
                ui_text("节点连接位置不足", "not enough connection points")
            }
            AsciiError::WidthOverflow { .. } | AsciiError::FallbackUnavailable { .. } => {
                ui_text("图表超出可用宽度", "diagram too wide")
            }
            _ => return (None, Some(ui_text("图表渲染失败", "render failed"))),
        };
        (
            outline::render(&self.parsed.model, width, theme),
            Some(reason),
        )
    }
}

fn plain_rows(text: &str, width: usize, theme: &Theme) -> Vec<RenderedLine> {
    let style = Style::default().fg(theme.text);
    let mut rows = Vec::new();
    for line in text.lines() {
        if display_width(line) > width {
            rows.extend(wrap_styled_spans_rich(
                vec![Span::styled(line.to_owned(), style)],
                None,
                None,
                width,
            ));
        } else {
            rows.push(RenderedLine::hard(Line::from(Span::styled(
                line.to_owned(),
                style,
            ))));
        }
    }
    rows
}

fn capability_for(diagram_type: &str) -> Option<&'static AsciiCapability> {
    let canonical = match diagram_type {
        "flowchart-v2" | "flowchart-elk" | "graph" => "flowchart",
        "stateDiagram" | "stateDiagram-v2" => "state",
        "classDiagram" | "classDiagram-v2" => "class",
        "erDiagram" => "er",
        // merman-core metadata reports camelCase names; merman-ascii registers lowercase.
        "gitGraph" => "gitgraph",
        other => other,
    };
    CAPABILITIES.iter().find(|c| {
        c.diagram_type.eq_ignore_ascii_case(diagram_type)
            || c.diagram_type.eq_ignore_ascii_case(canonical)
    })
}

fn try_render(
    parsed: &ParsedSemanticDiagram,
    cap: &AsciiCapability,
    width: usize,
    palette: Option<AsciiTerminalPalette>,
    control: &OperationControl,
    ctx: &OperationContext,
) -> Result<AsciiOutput, AsciiError> {
    let color_mode = if palette.is_some() {
        AsciiColorMode::TrueColor
    } else {
        AsciiColorMode::Plain
    };
    let mut opts = AsciiRenderOptions::default()
        .with_color_mode(color_mode)
        .with_terminal_width_profile(TerminalWidthProfile::Unicode);
    if let Some(p) = palette {
        opts = opts.with_color_theme(AsciiColorTheme::from_terminal_palette(p));
    }
    if cap.layout_profiles.contains(&AsciiLayoutProfile::Auto) {
        opts = opts.with_layout_profile(AsciiLayoutProfile::Auto);
    }

    // Shorter labels leave routing channels open on dense graphs. Avoid a
    // second full layout attempt under the interactive work budget.
    if let SemanticDiagramModel::Flowchart(flow) = &parsed.model
        && flow.edges.len() >= 10
        && flow.edges.len() >= flow.nodes.len()
    {
        opts = opts
            .with_layout_profile(AsciiLayoutProfile::Compact)
            .with_flowchart_node_label_wrap_width((width / 6).clamp(8, 12));
    }
    let overflow = if palette.is_some() {
        OverflowPolicy::Error
    } else {
        if cap
            .graph_presentations
            .contains(&AsciiGraphPresentation::Adaptive)
        {
            opts = opts.with_graph_presentation(AsciiGraphPresentation::Adaptive);
        }
        let enc = AsciiOutputEncoding::from_color_mode(color_mode);
        if cap.structured_text_fallback && cap.fallback_encodings.contains(&enc) {
            OverflowPolicy::Fallback
        } else {
            OverflowPolicy::Allow
        }
    };

    let renderer = AsciiRenderer::new(opts)?;
    let viewport = AsciiViewportPolicy::with_max_width(width)
        .overflow(overflow)
        .trim(AsciiTrimPolicy::TrimTrailingSpaces);
    renderer.render_parsed_report(
        parsed,
        viewport,
        control,
        ctx,
        AsciiResourcePolicy::default(),
    )
}

fn color_to_rgb(color: Color) -> Option<AsciiRgb> {
    match color {
        Color::Rgb(r, g, b) => Some(AsciiRgb::new(r, g, b)),
        _ => None,
    }
}

fn terminal_palette(theme: &Theme) -> Option<AsciiTerminalPalette> {
    let fg = color_to_rgb(theme.text)?;
    let bg = color_to_rgb(theme.panel_bg)?;
    let mut palette = AsciiTerminalPalette::new(fg, bg);
    if let Some(accent) = color_to_rgb(theme.accent) {
        palette = palette
            .with_accent(accent)
            .with_line(accent)
            .with_border(accent);
    }
    if let Some(muted) = color_to_rgb(theme.text_dim) {
        palette = palette.with_muted(muted);
    }
    if let Some(surface) = color_to_rgb(theme.card_bg) {
        palette = palette.with_surface(surface);
    }
    Some(palette)
}

fn parse_ansi_lines(text: &str, default_fg: Color) -> Vec<RenderedLine> {
    let base = Style::default().fg(default_fg);
    let mut style = base;
    let mut out = Vec::new();
    for raw_line in text.lines() {
        let mut spans = Vec::new();
        let mut buf = String::new();
        let mut chars = raw_line.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\x1b' && chars.peek() == Some(&'[') {
                chars.next();
                let mut params = String::new();
                for c in chars.by_ref() {
                    if c == 'm' {
                        break;
                    }
                    params.push(c);
                }
                if !buf.is_empty() {
                    spans.push(Span::styled(std::mem::take(&mut buf), style));
                }
                apply_sgr(&mut style, base, &params);
            } else {
                buf.push(ch);
            }
        }
        if !buf.is_empty() {
            spans.push(Span::styled(buf, style));
        }
        out.push(RenderedLine::hard(Line::from(spans)));
    }
    out
}

fn apply_sgr(style: &mut Style, base: Style, params: &str) {
    if params.is_empty() {
        *style = base;
        return;
    }
    let mut iter = params.split(';').filter_map(|p| p.parse::<u16>().ok());
    while let Some(code) = iter.next() {
        match code {
            0 => *style = base,
            1 => *style = style.add_modifier(Modifier::BOLD),
            2 => *style = style.add_modifier(Modifier::DIM),
            3 => *style = style.add_modifier(Modifier::ITALIC),
            4 => *style = style.add_modifier(Modifier::UNDERLINED),
            22 => {
                *style = style
                    .remove_modifier(Modifier::BOLD)
                    .remove_modifier(Modifier::DIM);
            }
            23 => *style = style.remove_modifier(Modifier::ITALIC),
            24 => *style = style.remove_modifier(Modifier::UNDERLINED),
            39 => style.fg = base.fg,
            49 => style.bg = None,
            38 | 48 => {
                if iter.next() == Some(2)
                    && let (Some(r), Some(g), Some(b)) = (iter.next(), iter.next(), iter.next())
                    && let (Ok(r), Ok(g), Ok(b)) =
                        (u8::try_from(r), u8::try_from(g), u8::try_from(b))
                {
                    let c = Color::Rgb(r, g, b);
                    if code == 38 {
                        style.fg = Some(c);
                    } else {
                        style.bg = Some(c);
                    }
                }
            }
            _ => {}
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
        let start = view.offset + range.start;
        let show_source = view.show_source.contains(&(view.thinking, start));
        let preview_width = width.saturating_add(view.diagram_extra_cols);
        let (preview, warning) = match &diagram {
            Ok(_) if show_source => (None, None),
            Ok(diagram) => diagram.render(preview_width, theme),
            Err(reason) => (None, Some(*reason)),
        };
        let can_toggle = preview.is_some() || (show_source && diagram.is_ok());
        let mut rows = DiagramHeader {
            source: start..start + source.len(),
            thinking: view.thinking,
            can_toggle,
            warning,
            math_rows: None,
            toggle: 0..0,
            copy: 0..0,
        }
        .rows(preview.is_some(), width, theme);
        mark_chrome(self.friendly, &mut rows);
        if let Some(preview_rows) = preview {
            rows.extend(preview_rows);
        } else {
            for line in raw.lines() {
                let offset = view.offset + (line.as_ptr() as usize - text.as_ptr() as usize);
                rows.extend(self.render_line(line, offset, width, theme).0);
            }
        }
        rows.push(footer(self.friendly, theme));
        // Reflow treats the entire fence as one paragraph. Keep hard breaks for copying.
        for row in rows.iter_mut().skip(1) {
            row.diagram_continuation = true;
        }
        rows
    }
}

impl DiagramHeader {
    pub(super) fn rows(self, preview: bool, width: usize, theme: &Theme) -> Vec<RenderedLine> {
        let label = if self.math_rows.is_some() {
            "── TeX"
        } else {
            "┌─ mermaid"
        };
        let mut header = self;
        let dim = Style::default().fg(theme.text_dim);
        let action = Style::default()
            .fg(theme.link)
            .add_modifier(Modifier::UNDERLINED);
        let toggle = if !header.can_toggle {
            ""
        } else if preview {
            ui_text("源码", "Source")
        } else {
            ui_text("预览", "Preview")
        };
        let mut copy = ui_text("复制源码", "Copy source");
        if display_width(copy) > width {
            copy = ui_text("复制", "Copy");
        }
        let mut rows = Vec::new();
        let mut line = if width >= display_width(label) {
            Line::from(Span::styled(label, dim))
        } else {
            Line::default()
        };
        if header.math_rows.is_some() && line.width() > 0 {
            let actions = display_width(copy)
                + if toggle.is_empty() {
                    0
                } else {
                    display_width(toggle) + 2
                };
            let rule = width.saturating_sub(line.width() + actions + 3);
            if rule > 0 {
                line.push_span(Span::styled(
                    format!(" {}", "─".repeat(rule)),
                    Style::default().fg(theme.border),
                ));
            }
        }
        let mut push_action = |title: &'static str, is_copy: bool| {
            let title = if display_width(title) <= width {
                title
            } else if preview {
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
        rows
    }
}
