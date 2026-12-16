//! `sequenceDiagram` 解析与终端字符渲染（支持 autonumber、actor/participant、
//! activate/deactivate 激活柱、自调用、alt/else/opt/loop/par/critical/rect 控制块与 Note）。

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::editor::display_width;
use crate::markdown::{RenderedLine, wrap_styled_spans_rich};
use crate::theme::Theme;

pub(super) struct SequenceDiagram<'a> {
    pub autonumber: bool,
    pub participants: Vec<Participant<'a>>,
    pub items: Vec<SeqItem<'a>>,
}

pub(super) struct Participant<'a> {
    pub id: &'a str,
    pub label: &'a str,
    pub is_actor: bool,
}

pub(super) enum SeqItem<'a> {
    Message {
        from: usize,
        to: usize,
        label: &'a str,
        dotted: bool,
        cross_end: bool,
        activate_to: bool,
        deactivate_from: bool,
    },
    Activate(usize),
    Deactivate(usize),
    BlockStart {
        kind: &'a str,
        label: &'a str,
    },
    BlockDivider {
        kind: &'a str,
        label: &'a str,
    },
    BlockEnd,
    Note {
        targets: Vec<usize>,
        text: &'a str,
    },
}

fn clean_text(raw: &str) -> Option<&str> {
    let text = raw.trim();
    if text.is_empty() || text.contains(char::is_control) {
        return None;
    }
    Some(text)
}

fn is_valid_id(id: &str) -> bool {
    !id.is_empty()
        && !id.contains(char::is_whitespace)
        && !id.contains([':', ';', '<', '>', '`'])
        && !id.contains(char::is_control)
}

impl<'a> SequenceDiagram<'a> {
    fn ensure_participant(&mut self, id: &'a str) -> Option<usize> {
        if !is_valid_id(id) {
            return None;
        }
        if let Some(pos) = self.participants.iter().position(|p| p.id == id) {
            return Some(pos);
        }
        if self.participants.len() >= 16 {
            return None;
        }
        let idx = self.participants.len();
        self.participants.push(Participant {
            id,
            label: id,
            is_actor: false,
        });
        Some(idx)
    }

    pub fn parse(source: &'a str) -> Option<Self> {
        if source.len() > 16 * 1024 {
            return None;
        }
        let mut lines = source
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.starts_with("%%"));
        let header = lines.next()?;
        let header = header.strip_suffix(';').unwrap_or(header).trim();
        if header != "sequenceDiagram" {
            return None;
        }

        let mut diagram = Self {
            autonumber: false,
            participants: Vec::new(),
            items: Vec::new(),
        };
        let mut block_depth = 0usize;

        for raw_line in lines {
            let line = raw_line.strip_suffix(';').unwrap_or(raw_line).trim();
            if line.is_empty() {
                continue;
            }
            if diagram.items.len() >= 128 {
                return None;
            }

            if line == "autonumber" {
                diagram.autonumber = true;
                continue;
            }

            if let Some(rest) = strip_kw(line, "participant").or_else(|| strip_kw(line, "actor")) {
                let is_actor = line.starts_with("actor");
                let (id, label) = if let Some((left, right)) = split_as(rest) {
                    (left.trim(), clean_text(right)?)
                } else {
                    let id = rest.trim();
                    (id, id)
                };
                if !is_valid_id(id) {
                    return None;
                }
                if let Some(existing) = diagram.participants.iter_mut().find(|p| p.id == id) {
                    existing.label = label;
                    existing.is_actor = is_actor;
                } else {
                    if diagram.participants.len() >= 16 {
                        return None;
                    }
                    diagram.participants.push(Participant {
                        id,
                        label,
                        is_actor,
                    });
                }
                continue;
            }

            if let Some(rest) = strip_kw(line, "activate") {
                let idx = diagram.ensure_participant(rest.trim())?;
                diagram.items.push(SeqItem::Activate(idx));
                continue;
            }

            if let Some(rest) = strip_kw(line, "deactivate") {
                let idx = diagram.ensure_participant(rest.trim())?;
                diagram.items.push(SeqItem::Deactivate(idx));
                continue;
            }

            if line == "end" {
                block_depth = block_depth.checked_sub(1)?;
                diagram.items.push(SeqItem::BlockEnd);
                continue;
            }

            if let Some((kind, label)) = parse_block_start(line) {
                block_depth += 1;
                if block_depth > 8 {
                    return None;
                }
                diagram.items.push(SeqItem::BlockStart { kind, label });
                continue;
            }

            if let Some((kind, label)) = parse_block_divider(line) {
                if block_depth == 0 {
                    return None;
                }
                diagram.items.push(SeqItem::BlockDivider { kind, label });
                continue;
            }

            if let Some(note_rest) = strip_kw_ci(line, "note") {
                let (target_part, msg_part) = note_rest.split_once(':')?;
                let text = clean_text(msg_part)?;
                let target_spec = target_part.trim();
                let ids_str = strip_kw_ci(target_spec, "right of")
                    .or_else(|| strip_kw_ci(target_spec, "left of"))
                    .or_else(|| strip_kw_ci(target_spec, "over"))?;
                let mut targets = Vec::new();
                for raw_id in ids_str.split(',') {
                    let idx = diagram.ensure_participant(raw_id.trim())?;
                    targets.push(idx);
                }
                if targets.is_empty() {
                    return None;
                }
                diagram.items.push(SeqItem::Note { targets, text });
                continue;
            }

            // 消息行：`A->>B: 标签` / `A-->>+B: 标签` / `A->B` 等
            let (msg_lhs, msg_label) = match line.split_once(':') {
                Some((l, r)) => (l.trim(), r.trim()),
                None => (line, ""),
            };
            if msg_label.contains(char::is_control) {
                return None;
            }
            let (from_id, to_id, dotted, cross_end, activate_to, deactivate_from) =
                parse_message_arrow(msg_lhs)?;
            let from = diagram.ensure_participant(from_id)?;
            let to = diagram.ensure_participant(to_id)?;
            diagram.items.push(SeqItem::Message {
                from,
                to,
                label: msg_label,
                dotted,
                cross_end,
                activate_to,
                deactivate_from,
            });
        }

        if block_depth != 0 || diagram.participants.is_empty() || diagram.items.is_empty() {
            return None;
        }
        Some(diagram)
    }
}

fn strip_kw<'a>(line: &'a str, kw: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(kw)?;
    rest.starts_with(char::is_whitespace).then(|| rest.trim())
}

fn strip_kw_ci<'a>(line: &'a str, kw: &str) -> Option<&'a str> {
    if line.len() < kw.len() {
        return None;
    }
    let (head, tail) = line.split_at(kw.len());
    if head.eq_ignore_ascii_case(kw) && tail.starts_with(char::is_whitespace) {
        Some(tail.trim())
    } else {
        None
    }
}

fn split_as(text: &str) -> Option<(&str, &str)> {
    let bytes = text.as_bytes();
    for i in 0..bytes.len().saturating_sub(3) {
        if bytes[i].is_ascii_whitespace()
            && bytes[i + 1].eq_ignore_ascii_case(&b'a')
            && bytes[i + 2].eq_ignore_ascii_case(&b's')
            && bytes[i + 3].is_ascii_whitespace()
        {
            return Some((&text[..i], &text[i + 4..]));
        }
    }
    None
}

fn parse_block_start(line: &str) -> Option<(&str, &str)> {
    for kw in ["alt", "opt", "loop", "par", "critical", "break", "rect"] {
        if line == kw {
            return Some((kw, ""));
        }
        if let Some(rest) = strip_kw(line, kw) {
            return Some((kw, rest));
        }
    }
    None
}

fn parse_block_divider(line: &str) -> Option<(&str, &str)> {
    for kw in ["else", "and", "option"] {
        if line == kw {
            return Some((kw, ""));
        }
        if let Some(rest) = strip_kw(line, kw) {
            return Some((kw, rest));
        }
    }
    None
}

/// 解析 `A->>+B` 等箭头形式，返回 `(from, to, dotted, cross_end, activate_to, deactivate_from)`。
fn parse_message_arrow(lhs: &str) -> Option<(&str, &str, bool, bool, bool, bool)> {
    // 顺序很重要：先长操作符后短操作符，避免 `->` 抢先匹配 `-->>`。
    const OPS: &[(&str, bool, bool)] = &[
        ("-->>", true, false),
        ("->>", false, false),
        ("--x", true, true),
        ("-x", false, true),
        ("--)", true, false),
        ("-)", false, false),
        ("-->", true, false),
        ("->", false, false),
    ];
    for &(op, dotted, cross_end) in OPS {
        if let Some((left, right)) = lhs.split_once(op) {
            let from_id = left.trim();
            let mut to_raw = right.trim();
            let mut activate_to = false;
            let mut deactivate_from = false;
            if let Some(stripped) = to_raw.strip_prefix('+') {
                activate_to = true;
                to_raw = stripped.trim();
            } else if let Some(stripped) = to_raw.strip_prefix('-') {
                deactivate_from = true;
                to_raw = stripped.trim();
            }
            if is_valid_id(from_id) && is_valid_id(to_raw) {
                return Some((
                    from_id,
                    to_raw,
                    dotted,
                    cross_end,
                    activate_to,
                    deactivate_from,
                ));
            }
        }
    }
    None
}

fn put(line: &mut Line<'static>, col: usize, value: impl Into<String>, style: Style) -> Option<()> {
    let pad = col.checked_sub(line.width())?;
    if pad > 0 {
        line.push_span(" ".repeat(pad));
    }
    line.push_span(Span::styled(value.into(), style));
    Some(())
}

pub(super) fn render(
    diagram: &SequenceDiagram<'_>,
    width: usize,
    theme: &Theme,
) -> Vec<RenderedLine> {
    render_graphic(diagram, width, theme).unwrap_or_else(|| render_compact(diagram, width, theme))
}

fn participant_title(p: &Participant<'_>) -> String {
    if p.is_actor {
        format!("◉ {}", p.label)
    } else {
        p.label.to_owned()
    }
}

fn format_msg_label(autonumber: bool, seq_no: usize, label: &str) -> String {
    if !autonumber {
        return label.to_owned();
    }
    if label.is_empty() {
        format!("{seq_no}.")
    } else {
        format!("{seq_no}. {label}")
    }
}

fn render_graphic(
    diagram: &SequenceDiagram<'_>,
    width: usize,
    theme: &Theme,
) -> Option<Vec<RenderedLine>> {
    let n = diagram.participants.len();
    let titles: Vec<String> = diagram.participants.iter().map(participant_title).collect();
    let box_w: Vec<usize> = titles
        .iter()
        .map(|t| (display_width(t) + 4).max(6).next_multiple_of(2))
        .collect();

    // 统计相邻列之间的最小中心距，保证标签与自调用有足够空间。
    let mut adj_span = vec![0usize; n.saturating_sub(1)];
    for i in 0..n.saturating_sub(1) {
        adj_span[i] = box_w[i] / 2 + box_w[i + 1] / 2 + 3;
    }

    let mut msg_no = 0usize;
    let mut self_extra_right = 0usize;
    for item in &diagram.items {
        if let SeqItem::Message {
            from, to, label, ..
        } = *item
        {
            msg_no += 1;
            let text = format_msg_label(diagram.autonumber, msg_no, label);
            let lw = display_width(&text);
            if from == to {
                // 自调用向右探出，占当前列右侧空间
                let need = lw + 6;
                if from + 1 < n {
                    adj_span[from] = adj_span[from].max(need + 2);
                } else {
                    self_extra_right = self_extra_right.max(need);
                }
            } else {
                let (lo, hi) = if from < to { (from, to) } else { (to, from) };
                let need = lw + 5;
                let cur: usize = adj_span[lo..hi].iter().sum();
                if need > cur {
                    let extra = need - cur;
                    let cols = hi - lo;
                    let each = extra.div_ceil(cols);
                    for s in &mut adj_span[lo..hi] {
                        *s += each;
                    }
                }
            }
        }
    }

    let mut centers = Vec::with_capacity(n);
    centers.push(box_w[0] / 2);
    for i in 0..n.saturating_sub(1) {
        centers.push(centers[i] + adj_span[i]);
    }
    let mut right_edge = (centers[n - 1] + box_w[n - 1] / 2).max(centers[n - 1] + self_extra_right);
    for item in &diagram.items {
        let header_w = match *item {
            SeqItem::BlockStart { kind, label } | SeqItem::BlockDivider { kind, label } => {
                let tag = if label.is_empty() {
                    format!("┌─ [{kind}] ")
                } else {
                    format!("┌─ [{kind}] {label} ")
                };
                display_width(&tag) + 1
            }
            _ => 0,
        };
        right_edge = right_edge.max(header_w);
    }
    if right_edge > width {
        return None;
    }

    let stroke = Style::default().fg(theme.accent);
    let active_stroke = Style::default()
        .fg(theme.accent)
        .add_modifier(Modifier::BOLD);
    let text_style = Style::default().fg(theme.text);
    let warn_style = Style::default().fg(theme.warning);
    let dim_style = Style::default().fg(theme.text_dim);

    let mut rows: Vec<Line<'static>> = Vec::new();

    // 1. 顶部参与者盒子
    let (mut top, mut body, mut bottom) = (Line::default(), Line::default(), Line::default());
    for i in 0..n {
        let left = centers[i] - box_w[i] / 2;
        let bar = "─".repeat(box_w[i] - 2);
        let (tl, tr, bl, br) = if diagram.participants[i].is_actor {
            ('╭', '╮', '╰', '╯')
        } else {
            ('┌', '┐', '└', '┘')
        };
        put(&mut top, left, format!("{tl}{bar}{tr}"), stroke)?;
        put(&mut body, left, "│", stroke)?;
        let tw = display_width(&titles[i]);
        put(&mut body, centers[i] - tw / 2, &titles[i], text_style)?;
        put(&mut body, left + box_w[i] - 1, "│", stroke)?;
        put(&mut bottom, left, format!("{bl}{bar}{br}"), stroke)?;
    }
    rows.extend([top, body, bottom]);

    // 追踪每个参与者的激活深度
    let mut active = vec![0usize; n];
    let mut seq_no = 0usize;

    let draw_lifelines = |active: &[usize]| -> Option<Line<'static>> {
        let mut line = Line::default();
        for (i, &c) in centers.iter().enumerate() {
            if active[i] > 0 {
                put(&mut line, c, "┃", active_stroke)?;
            } else {
                put(&mut line, c, "│", dim_style)?;
            }
        }
        Some(line)
    };

    rows.push(draw_lifelines(&active)?);

    for item in &diagram.items {
        match *item {
            SeqItem::Activate(idx) => {
                active[idx] += 1;
            }
            SeqItem::Deactivate(idx) => {
                active[idx] = active[idx].saturating_sub(1);
            }
            SeqItem::BlockStart { kind, label } => {
                let tag = if label.is_empty() {
                    format!("┌─ [{kind}] ")
                } else {
                    format!("┌─ [{kind}] {label} ")
                };
                let tw = display_width(&tag);
                if tw + 1 > width {
                    return None;
                }
                let mut line = Line::default();
                put(&mut line, 0, tag, warn_style)?;
                let fill_to = right_edge.max(tw + 1);
                if fill_to > tw + 1 {
                    put(&mut line, tw, "─".repeat(fill_to - tw - 1), dim_style)?;
                }
                put(&mut line, fill_to - 1, "┐", dim_style)?;
                rows.push(line);
            }
            SeqItem::BlockDivider { kind, label } => {
                let tag = if label.is_empty() {
                    format!("├─ [{kind}] ")
                } else {
                    format!("├─ [{kind}] {label} ")
                };
                let tw = display_width(&tag);
                if tw + 1 > width {
                    return None;
                }
                let mut line = Line::default();
                put(&mut line, 0, tag, warn_style)?;
                let fill_to = right_edge.max(tw + 1);
                if fill_to > tw + 1 {
                    put(&mut line, tw, "┄".repeat(fill_to - tw - 1), dim_style)?;
                }
                put(&mut line, fill_to - 1, "┤", dim_style)?;
                rows.push(line);
            }
            SeqItem::BlockEnd => {
                let mut line = Line::default();
                let fill_to = right_edge.max(4);
                put(
                    &mut line,
                    0,
                    format!("└{}┘", "─".repeat(fill_to - 2)),
                    dim_style,
                )?;
                rows.push(line);
            }
            SeqItem::Note { ref targets, text } => {
                let first_c = centers[*targets.first()?];
                let last_c = centers[*targets.last()?];
                let mid = (first_c + last_c) / 2;
                let note_text = format!("[{text}]");
                let nw = display_width(&note_text);
                let start_col = mid.saturating_sub(nw / 2).min(width.saturating_sub(nw));
                let mut line = Line::default();
                for (i, &c) in centers.iter().enumerate() {
                    if c < start_col || c >= start_col + nw {
                        let glyph = if active[i] > 0 { "┃" } else { "│" };
                        let st = if active[i] > 0 {
                            active_stroke
                        } else {
                            dim_style
                        };
                        if c < start_col {
                            put(&mut line, c, glyph, st)?;
                        }
                    }
                }
                put(&mut line, start_col, &note_text, dim_style)?;
                for (i, &c) in centers.iter().enumerate() {
                    if c >= start_col + nw {
                        let glyph = if active[i] > 0 { "┃" } else { "│" };
                        let st = if active[i] > 0 {
                            active_stroke
                        } else {
                            dim_style
                        };
                        put(&mut line, c, glyph, st)?;
                    }
                }
                rows.push(line);
            }
            SeqItem::Message {
                from,
                to,
                label,
                dotted,
                cross_end,
                activate_to,
                deactivate_from,
            } => {
                seq_no += 1;
                let text = format_msg_label(diagram.autonumber, seq_no, label);
                let h = if dotted { "┄" } else { "─" };

                if from == to {
                    // 自调用环回：两行呈现
                    // Line 1: ... ┃──╮ <label> ...
                    // Line 2: ... ┃◀─╯ ...
                    let cx = centers[from];
                    let mut top_line = Line::default();
                    let mut bot_line = Line::default();
                    let loop_right = cx + 4;
                    let text_start = loop_right + 1;
                    let text_end = text_start + display_width(&text);

                    for (i, &c) in centers.iter().enumerate() {
                        let glyph = if active[i] > 0 { "┃" } else { "│" };
                        let st = if active[i] > 0 {
                            active_stroke
                        } else {
                            dim_style
                        };
                        if i == from {
                            put(&mut top_line, c, glyph, st)?;
                            put(
                                &mut top_line,
                                c + 1,
                                format!("{}{}", h.repeat(2), "╮"),
                                stroke,
                            )?;
                            if !text.is_empty() {
                                put(&mut top_line, text_start, &text, text_style)?;
                            }
                            put(&mut bot_line, c, glyph, st)?;
                            let end_sym = if cross_end { "×" } else { "◀" };
                            put(&mut bot_line, c + 1, format!("{end_sym}{h}╯"), stroke)?;
                        } else {
                            if c < cx || c >= text_end {
                                put(&mut top_line, c, glyph, st)?;
                            }
                            if c < cx || c > loop_right {
                                put(&mut bot_line, c, glyph, st)?;
                            }
                        }
                    }
                    rows.push(top_line);
                    rows.push(bot_line);
                } else {
                    let (lo, hi) = if from < to { (from, to) } else { (to, from) };
                    let lx = centers[lo];
                    let rx = centers[hi];
                    let span = rx - lx - 1;
                    let lw = display_width(&text);

                    // 标签行（位于箭头上方居中，清晰不挤占箭头）
                    if !text.is_empty() {
                        let mut lbl_line = Line::default();
                        let label_col = lx + 1 + span.saturating_sub(lw) / 2;
                        let label_end = label_col + lw;
                        for (i, &c) in centers.iter().enumerate() {
                            let glyph = if active[i] > 0 { "┃" } else { "│" };
                            let st = if active[i] > 0 {
                                active_stroke
                            } else {
                                dim_style
                            };
                            if c < label_col {
                                put(&mut lbl_line, c, glyph, st)?;
                            }
                        }
                        put(&mut lbl_line, label_col, &text, text_style)?;
                        for (i, &c) in centers.iter().enumerate() {
                            if c >= label_end {
                                let glyph = if active[i] > 0 { "┃" } else { "│" };
                                let st = if active[i] > 0 {
                                    active_stroke
                                } else {
                                    dim_style
                                };
                                put(&mut lbl_line, c, glyph, st)?;
                            }
                        }
                        rows.push(lbl_line);
                    }

                    // 箭头行
                    let mut arrow_line = Line::default();
                    for (i, &c) in centers.iter().enumerate() {
                        if c < lx {
                            let glyph = if active[i] > 0 { "┃" } else { "│" };
                            let st = if active[i] > 0 {
                                active_stroke
                            } else {
                                dim_style
                            };
                            put(&mut arrow_line, c, glyph, st)?;
                        }
                    }
                    let left_glyph = if active[lo] > 0 { "┃" } else { "│" };
                    let left_st = if active[lo] > 0 {
                        active_stroke
                    } else {
                        dim_style
                    };
                    put(&mut arrow_line, lx, left_glyph, left_st)?;

                    if from < to {
                        let head = if cross_end { "×" } else { "▶" };
                        put(
                            &mut arrow_line,
                            lx + 1,
                            format!("{}{head}", h.repeat(span.saturating_sub(1))),
                            stroke,
                        )?;
                    } else {
                        let head = if cross_end { "×" } else { "◀" };
                        put(
                            &mut arrow_line,
                            lx + 1,
                            format!("{head}{}", h.repeat(span.saturating_sub(1))),
                            stroke,
                        )?;
                    }

                    let right_glyph = if active[hi] > 0 { "┃" } else { "│" };
                    let right_st = if active[hi] > 0 {
                        active_stroke
                    } else {
                        dim_style
                    };
                    put(&mut arrow_line, rx, right_glyph, right_st)?;

                    for (i, &c) in centers.iter().enumerate() {
                        if c > rx {
                            let glyph = if active[i] > 0 { "┃" } else { "│" };
                            let st = if active[i] > 0 {
                                active_stroke
                            } else {
                                dim_style
                            };
                            put(&mut arrow_line, c, glyph, st)?;
                        }
                    }
                    rows.push(arrow_line);
                }

                if activate_to {
                    active[to] += 1;
                }
                if deactivate_from {
                    active[from] = active[from].saturating_sub(1);
                }
            }
        }
    }

    rows.push(draw_lifelines(&active)?);

    // 底部参与者回显（长时序图更易对照）
    let (mut btop, mut bbody, mut bbot) = (Line::default(), Line::default(), Line::default());
    for i in 0..n {
        let left = centers[i] - box_w[i] / 2;
        let bar = "─".repeat(box_w[i] - 2);
        let (tl, tr, bl, br) = if diagram.participants[i].is_actor {
            ('╭', '╮', '╰', '╯')
        } else {
            ('┌', '┐', '└', '┘')
        };
        put(&mut btop, left, format!("{tl}{bar}{tr}"), dim_style)?;
        put(&mut bbody, left, "│", dim_style)?;
        let tw = display_width(&titles[i]);
        put(&mut bbody, centers[i] - tw / 2, &titles[i], dim_style)?;
        put(&mut bbody, left + box_w[i] - 1, "│", dim_style)?;
        put(&mut bbot, left, format!("{bl}{bar}{br}"), dim_style)?;
    }
    rows.extend([btop, bbody, bbot]);

    rows.iter()
        .all(|r| r.width() <= width)
        .then(|| rows.into_iter().map(RenderedLine::hard).collect())
}

fn render_compact(diagram: &SequenceDiagram<'_>, width: usize, theme: &Theme) -> Vec<RenderedLine> {
    let mut rows = Vec::new();
    let accent = Style::default().fg(theme.accent);
    let text_style = Style::default().fg(theme.text);
    let warn = Style::default().fg(theme.warning);
    let dim = Style::default().fg(theme.text_dim);

    let mut depth = 0usize;
    let mut seq_no = 0usize;
    for item in &diagram.items {
        let indent = "  ".repeat(depth);
        match *item {
            SeqItem::Activate(_) | SeqItem::Deactivate(_) => {}
            SeqItem::BlockStart { kind, label } => {
                let head = if label.is_empty() {
                    format!("{indent}[{kind}]")
                } else {
                    format!("{indent}[{kind}] {label}")
                };
                rows.extend(wrap_styled_spans_rich(
                    vec![Span::styled(head, warn)],
                    None,
                    None,
                    width,
                ));
                depth += 1;
            }
            SeqItem::BlockDivider { kind, label } => {
                let d_indent = "  ".repeat(depth.saturating_sub(1));
                let head = if label.is_empty() {
                    format!("{d_indent}[{kind}]")
                } else {
                    format!("{d_indent}[{kind}] {label}")
                };
                rows.extend(wrap_styled_spans_rich(
                    vec![Span::styled(head, warn)],
                    None,
                    None,
                    width,
                ));
            }
            SeqItem::BlockEnd => {
                depth = depth.saturating_sub(1);
            }
            SeqItem::Note { ref targets, text } => {
                let names: Vec<_> = targets
                    .iter()
                    .map(|&i| diagram.participants[i].label)
                    .collect();
                rows.extend(wrap_styled_spans_rich(
                    vec![Span::styled(
                        format!("{indent}Note({}): {text}", names.join(", ")),
                        dim,
                    )],
                    None,
                    None,
                    width,
                ));
            }
            SeqItem::Message {
                from,
                to,
                label,
                dotted,
                cross_end,
                ..
            } => {
                seq_no += 1;
                let from_name = diagram.participants[from].label;
                let to_name = diagram.participants[to].label;
                let arrow = match (dotted, cross_end) {
                    (true, true) => " ┄┄× ",
                    (true, false) => " ┄┄▶ ",
                    (false, true) => " ──× ",
                    (false, false) => " ──▶ ",
                };
                let mut spans = Vec::new();
                if diagram.autonumber {
                    spans.push(Span::styled(format!("{indent}{seq_no}. "), dim));
                } else if !indent.is_empty() {
                    spans.push(Span::raw(indent));
                }
                spans.push(Span::styled(from_name.to_owned(), accent));
                spans.push(Span::styled(arrow, accent));
                spans.push(Span::styled(to_name.to_owned(), accent));
                if !label.is_empty() {
                    spans.push(Span::styled(format!(": {label}"), text_style));
                }
                rows.extend(wrap_styled_spans_rich(spans, None, None, width));
            }
        }
    }
    rows
}
