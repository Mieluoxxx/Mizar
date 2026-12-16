//! 输入框、排队待发送条与底部状态栏渲染。

use mizar_client_core::{ui_format, ui_text};
use ratatui::Frame;
use ratatui::layout::{Position, Rect, Size};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders};
use ratatui_image::Image as TerminalImage;

use super::{BRAILLE_SPINNER, color_to_rgb8, effort_color, format_effort_label};
use crate::app::{
    ActivityState, AppState, BashInputMode, UiTurnEndReason, abbreviate_home_path, truncate_display,
};
use crate::editor::display_width;
use crate::markdown::spans_display_width;
use crate::selection::{LogicalRow, SelectionPane};
use crate::theme::{Theme, mix_oklab};

use crate::app::IGNITION_DURATION;

pub(super) fn render_queued_strip(frame: &mut Frame<'_>, area: Rect, app: &AppState) {
    let theme = &app.theme;
    let items = app.queue.items();
    let count = items.len();
    let selected = app.queue.selected_id();

    let mut lines: Vec<Line<'_>> = Vec::with_capacity(area.height as usize);
    if selected.is_none() {
        let hint = truncate_display(&items[0].text, avail_of(area, 16));
        lines.push(Line::from(vec![
            Span::styled(
                ui_format!(" ↳ 队列({count}) ", " Queue ({count}) "),
                Style::default()
                    .fg(theme.warning)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                ui_format!(
                    "{hint}  ↑ 选择 · Alt+↑ 直接撤回",
                    "{hint}  Up: select · Alt+Up: recall"
                ),
                Style::default().fg(theme.text_muted),
            ),
        ]));
    } else {
        let marker = ui_format!(" ↳ 队列({count}) ", " Queue ({count}) ");
        let help = ui_text(
            " ↑↓ 选择 · ⏎ 编辑 · Alt+↑ 直接撤 · Del 丢弃 · Esc 关闭 ",
            " Up/Down: select · Enter: edit · Alt+Up: recall · Del: drop · Esc: close ",
        );
        let mut header = vec![Span::styled(
            marker.clone(),
            Style::default()
                .fg(theme.warning)
                .add_modifier(Modifier::BOLD),
        )];
        if area.width as usize > marker.chars().count() + help.chars().count() {
            header.push(Span::styled(help, Style::default().fg(theme.text_dim)));
        }
        lines.push(Line::from(header));

        // 最多展示 3 条；选中项尽量落在可见窗口内。
        let visible = area.height.saturating_sub(1).min(3) as usize;
        let sel_index = items
            .iter()
            .position(|item| Some(item.id) == selected)
            .unwrap_or(0);
        let start = sel_index.saturating_sub(visible.saturating_sub(1));
        let end = (start + visible).min(count);
        for (offset, item) in items[start..end].iter().enumerate() {
            let index = start + offset;
            let is_current = Some(item.id) == selected;
            let marker = if is_current { " ❯ " } else { "   " };
            let prefix = format!("{marker}{}. ", index + 1);
            let body = truncate_display(&item.text, avail_of(area, prefix.chars().count() + 1));
            let style = if is_current {
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme.text_muted)
            };
            lines.push(Line::from(vec![
                Span::styled(prefix, style),
                Span::styled(body, style),
            ]));
        }
    }

    let buf = frame.buffer_mut();
    for (row, line) in lines.iter().enumerate().take(area.height as usize) {
        buf.set_line(area.x, area.y + row as u16, line, area.width);
    }
}

/// 队列条一行内除标记外可用的显示列数。
fn avail_of(area: Rect, reserved: usize) -> usize {
    (area.width as usize).saturating_sub(reserved)
}

pub(super) fn render_input_box(
    frame: &mut Frame<'_>,
    area: Rect,
    inner_w: u16,
    thumb_gap: u16,
    thumb_inner_h: u16,
    app: &mut AppState,
) -> Option<(Rect, u16)> {
    if area.width < 3 || area.height < 3 {
        return None;
    }
    let bash_mode = app.bash_mode();
    let effort_col = effort_color(&app.theme, app.reasoning_effort);
    let mut base_border_color = if let Some(mode) = bash_mode {
        match mode {
            BashInputMode::Context => app.theme.success,
            BashInputMode::NoContext => app.theme.text_muted,
        }
    } else if app.is_running_activity() {
        app.theme.border_busy
    } else if app.reasoning_effort.is_some() {
        effort_col
    } else {
        app.theme.border_focus
    };

    // High/XHigh/Max 推理强度切换点火扫描波（1.2s 内沿边框做 OKLab 色彩脉冲）
    let mut ignition_progress: Option<f64> = None;
    if bash_mode.is_none()
        && let Some(started) = app.metrics.effort_ignition_at
    {
        let elapsed_ms = started.elapsed().as_millis();
        if elapsed_ms < IGNITION_DURATION.as_millis() {
            let p = elapsed_ms as f64 / IGNITION_DURATION.as_millis() as f64;
            ignition_progress = Some(p);
            if app.theme.truecolor {
                let wave = (1.0 - (p * 2.0 - 1.0).abs()).clamp(0.0, 1.0);
                if let (Some(a), Some(b)) =
                    (color_to_rgb8(effort_col), color_to_rgb8(app.theme.accent))
                {
                    base_border_color = mix_oklab(a, b, wave).to_color();
                }
            }
        }
    }

    let theme = &app.theme;
    let spinner = BRAILLE_SPINNER[app.metrics.spinner_tick % BRAILLE_SPINNER.len()];
    let mut left_spans: Vec<Span<'static>> = Vec::new();
    match bash_mode {
        Some(BashInputMode::Context) => {
            left_spans.push(Span::styled(
                ui_text(
                    " ! Bash (载入上下文 · Esc 退出) ",
                    " ! Bash (in context, Esc: exit) ",
                ),
                Style::default()
                    .fg(theme.success)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        Some(BashInputMode::NoContext) => {
            left_spans.push(Span::styled(
                ui_text(
                    " !! Bash (不载入上下文 · Esc 退出) ",
                    " !! Bash (local only, Esc: exit) ",
                ),
                Style::default().fg(theme.text_muted),
            ));
        }
        None if app.handoff_status().is_some() => {
            let detail = app
                .handoff_status()
                .unwrap_or(ui_text("上下文交接中", "Handing off context"));
            left_spans.push(Span::styled(
                format!(" {spinner} {detail}"),
                Style::default().fg(theme.info).add_modifier(Modifier::BOLD),
            ));
            left_spans.push(Span::styled(
                ui_text(" (Esc 取消) ", " (Esc: cancel) "),
                Style::default().fg(theme.text_dim),
            ));
        }
        None if app.is_bash_running() => {
            left_spans.push(Span::styled(
                format!(" {spinner} Bash"),
                Style::default()
                    .fg(theme.warning)
                    .add_modifier(Modifier::BOLD),
            ));
            left_spans.push(Span::styled(
                ui_text(" (Esc 取消) ", " (Esc: cancel) "),
                Style::default().fg(theme.text_dim),
            ));
        }
        None => match &app.activity {
            ActivityState::Agent { retry_status, .. } => {
                let detail = retry_status
                    .as_deref()
                    .unwrap_or(ui_text("生成中", "Generating"));
                left_spans.push(Span::styled(
                    format!(" {spinner} {detail}"),
                    Style::default()
                        .fg(theme.warning)
                        .add_modifier(Modifier::BOLD),
                ));
                if let Some(tps) = app.metrics.tps.rate() {
                    let prefix = if app.metrics.tps.is_estimated() {
                        "≈"
                    } else {
                        ""
                    };
                    left_spans.push(Span::styled(
                        format!(" · {prefix}{tps:.1}t/s"),
                        Style::default().fg(theme.info),
                    ));
                }
                if app.pending_steers > 0 {
                    left_spans.push(Span::styled(
                        ui_format!(
                            " · {} 条插话待注入",
                            " · {} steer pending",
                            app.pending_steers
                        ),
                        Style::default()
                            .fg(theme.accent)
                            .add_modifier(Modifier::BOLD),
                    ));
                }
                if area.width >= 104 {
                    left_spans.push(Span::styled(
                        ui_text(
                            " (Enter 排队 · Ctrl+Enter 步间插话 · Esc 暂停) ",
                            " (Enter: queue, Ctrl+Enter: steer, Esc: stop) ",
                        ),
                        Style::default().fg(theme.text_dim),
                    ));
                } else {
                    left_spans.push(Span::raw(" "));
                }
            }
            _ => {
                let (status_text, status_color) = match &app.last_turn_end_reason {
                    None if app.can_resume_interrupted_turn => {
                        (ui_text("⚠ 回合中断", "Turn interrupted"), theme.warning)
                    }
                    None | Some(UiTurnEndReason::Completed) => {
                        (ui_text("● 就绪", "Ready"), theme.success)
                    }
                    Some(UiTurnEndReason::Yielded) => {
                        (ui_text("● 等待响应", "Waiting"), theme.accent)
                    }
                    Some(UiTurnEndReason::Truncated) => {
                        (ui_text("⚠ 输出截断", "Truncated"), theme.warning)
                    }
                    Some(UiTurnEndReason::MaxSteps) => {
                        (ui_text("⚠ 步数上限", "Step limit"), theme.warning)
                    }
                    Some(UiTurnEndReason::Cancelled) => {
                        (ui_text("● 已中断", "Interrupted"), theme.text_muted)
                    }
                    Some(UiTurnEndReason::Error { .. }) => {
                        (ui_text("✗ 请求失败", "Request failed"), theme.error)
                    }
                };
                left_spans.push(Span::styled(
                    format!(" {status_text}"),
                    Style::default()
                        .fg(status_color)
                        .add_modifier(Modifier::BOLD),
                ));
                if app.can_resume_interrupted_turn
                    && app.input.text().trim().is_empty()
                    && !app.input.has_images()
                {
                    left_spans.push(Span::styled(
                        ui_text(" · Enter 恢复", " · Enter: resume"),
                        Style::default()
                            .fg(theme.accent)
                            .add_modifier(Modifier::BOLD),
                    ));
                }
                let images = app.input.image_count();
                if images > 0 {
                    left_spans.push(Span::styled(
                        ui_format!(" · 已附 {images} 图", " · Images: {images}"),
                        Style::default().fg(theme.text_muted),
                    ));
                }
                if app.input.has_collapsed_pastes() {
                    left_spans.push(Span::styled(
                        ui_text(" · 粘贴块 Ctrl+E", " · Paste: Ctrl+E"),
                        Style::default().fg(theme.text_muted),
                    ));
                }
                left_spans.push(Span::raw(" "));
            }
        },
    }

    let left_w = spans_display_width(&left_spans);
    let avail_right = (area.width as usize).saturating_sub(left_w + 5);
    let effort_str = format_effort_label(app.reasoning_effort);
    let effort_part = format!(" [{effort_str}]");
    let ctx_pct = app.context_usage_pct();
    let pct_val = ctx_pct.unwrap_or(0);
    let ctx_color = if ctx_pct.is_none() {
        theme.text_dim
    } else if pct_val >= 85 {
        theme.error
    } else if pct_val >= 70 {
        theme.warning
    } else {
        theme.text_muted
    };
    let model_label = app.active_model_label();
    let full_ctx = format!(" · ctx {pct_val}%");
    let short_ctx = format!(" · {pct_val}%");
    let full_fixed_w = 2 + display_width(&effort_part) + display_width(&full_ctx);
    let short_fixed_w = 2 + display_width(&effort_part) + display_width(&short_ctx);

    let chosen_right = if avail_right >= full_fixed_w + 6 {
        Some((full_ctx, full_fixed_w, 28))
    } else if avail_right >= short_fixed_w + 6 {
        Some((short_ctx, short_fixed_w, 24))
    } else {
        None
    };
    let right_spans: Vec<Span<'static>> = match chosen_right {
        Some((ctx_part, fixed_w, max_model_w)) => {
            let model_shown =
                truncate_display(&model_label, (avail_right - fixed_w).min(max_model_w));
            vec![
                Span::styled(format!(" {model_shown}"), Style::default().fg(theme.accent)),
                Span::styled(effort_part, Style::default().fg(effort_col)),
                Span::styled(format!("{ctx_part} "), Style::default().fg(ctx_color)),
            ]
        }
        None => Vec::new(),
    };

    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(base_border_color))
        .title_top(Line::from(left_spans).left_aligned());
    if !right_spans.is_empty() {
        block = block.title_top(Line::from(right_spans).right_aligned());
    }

    let inner = block.inner(area);
    frame.render_widget(block, area);

    // 若处于点火扫描窗口内且终端支持真彩色，在顶边与底边绘制流动高亮扫描段
    if let Some(p) = ignition_progress
        && app.theme.truecolor
        && area.width > 6
    {
        let span_len = (area.width / 5).max(3);
        let travel = area.width.saturating_sub(2);
        let head = ((p * (travel as f64 + span_len as f64)) as u16).min(travel);
        let buf = frame.buffer_mut();
        let hi_style = Style::default()
            .fg(app.theme.text)
            .add_modifier(Modifier::BOLD);
        let by = area.y + area.height - 1;
        for dx in 0..span_len {
            let pos = head.saturating_sub(dx);
            if pos >= 1 && pos < area.width.saturating_sub(1) {
                buf[(area.x + pos, area.y)].set_style(hi_style);
                buf[(area.x + area.width - 1 - pos, by)].set_style(hi_style);
            }
        }
    }

    if inner.width == 0 || inner.height == 0 {
        return None;
    }

    let thumb_card_h = if thumb_inner_h > 0 {
        thumb_inner_h + 2
    } else {
        0
    };
    let thumb_reserved = if thumb_card_h > 0 && inner.height > thumb_gap + thumb_card_h {
        thumb_gap + thumb_card_h
    } else {
        0
    };
    let text_rect = Rect::new(
        inner.x,
        inner.y,
        inner.width,
        inner.height.saturating_sub(thumb_reserved).max(1),
    );
    app.frame.selection_geom.input_rect = Some(text_rect);

    let is_overlay_modal = app.overlay.is_modal();
    let is_empty = app.input.is_empty();
    let show_resume_placeholder = app.can_resume_interrupted_turn && !app.is_running_activity();
    let theme = &app.theme;
    let selection_geom = &mut app.frame.selection_geom;
    let layout = app.input.layout_cached(inner_w);
    let scroll_y = layout
        .cursor_row
        .saturating_sub(usize::from(text_rect.height.saturating_sub(1)));
    let buf = frame.buffer_mut();

    if is_empty {
        let placeholder_raw = if show_resume_placeholder {
            ui_text(
                "按 Enter 恢复中断回合，或输入新消息…",
                "Press Enter to resume, or type a message...",
            )
        } else {
            ui_text(
                "输入消息、/ 命令或 @ 文件引用…",
                "Message, / command or @ file...",
            )
        };
        let placeholder = truncate_display(placeholder_raw, text_rect.width as usize);
        buf.set_stringn(
            text_rect.x,
            text_rect.y,
            placeholder,
            text_rect.width as usize,
            Style::default().fg(theme.text_dim),
        );
    } else {
        for row_off in 0..text_rect.height {
            let line_idx = scroll_y + usize::from(row_off);
            let Some(line_str) = layout.line(line_idx) else {
                break;
            };
            let y = text_rect.y + row_off;
            let line = render_input_line_with_paste_pills(line_str, theme);
            let (end, _) = buf.set_line(text_rect.x, y, &line, text_rect.width);
            let col_end = end.max(text_rect.x + 1);
            selection_geom.push_row(
                SelectionPane::Input,
                y,
                LogicalRow::Screen(y),
                text_rect.x,
                col_end,
                false,
            );
        }
    }

    // 居中模态浮层打开时不把物理光标抢回到输入框
    if !is_overlay_modal {
        let rel_row = layout.cursor_row.saturating_sub(scroll_y);
        if rel_row < usize::from(text_rect.height) {
            let cursor_x = text_rect.x + layout.cursor_col.min(text_rect.width.saturating_sub(1));
            let cursor_y = text_rect.y + rel_row as u16;
            frame.set_cursor_position(Position::new(cursor_x, cursor_y));
        }
    }

    if thumb_reserved > 0 {
        let thumb_rect = Rect::new(
            inner.x,
            text_rect.y + text_rect.height + thumb_gap,
            inner.width,
            thumb_card_h,
        );
        Some((thumb_rect, thumb_inner_h))
    } else {
        if !app.input.has_images() {
            app.image_previews.clear();
        }
        None
    }
}

pub(super) fn render_image_thumb_strip(
    frame: &mut Frame<'_>,
    area: Rect,
    card_inner_h: u16,
    occluded: Option<Rect>,
    app: &mut AppState,
) {
    let entries = app.input.active_image_refs();
    app.image_previews
        .retain_ids(|id| entries.iter().any(|(active, _)| *active == id));
    if entries.is_empty() || area.width < 6 || area.height < 4 {
        return;
    }

    let intersects_overlay =
        |rect: Rect| occluded.is_some_and(|box_rect| rect.intersects(box_rect));
    let card_inner_w = app.image_previews.square_inner_width(card_inner_h);
    let card_w = card_inner_w + 2;
    let card_h = card_inner_h + 2;
    let gap = 1u16;
    let border_style = Style::default().fg(app.theme.border);
    let dim_style = Style::default().fg(app.theme.text_dim);

    let mut x = area.x;
    let max_x = area.x + area.width;
    let mut rendered = 0usize;

    for (id, attachment) in &entries {
        if x + card_w > max_x {
            break;
        }
        let card_rect = Rect::new(x, area.y, card_w, card_h);
        if !intersects_overlay(card_rect) {
            let card_block = Block::default()
                .borders(Borders::ALL)
                .border_style(border_style);
            let inner = card_block.inner(card_rect);
            frame.render_widget(card_block, card_rect);

            if let Some(proto) = app.image_previews.get_or_request(
                *id,
                attachment,
                Size::new(inner.width, inner.height),
            ) {
                let sz = proto.size();
                let dx = inner.width.saturating_sub(sz.width) / 2;
                let dy = inner.height.saturating_sub(sz.height) / 2;
                let img_rect = Rect::new(
                    inner.x + dx,
                    inner.y + dy,
                    sz.width.min(inner.width),
                    sz.height.min(inner.height),
                );
                frame.render_widget(TerminalImage::new(proto), img_rect);
            }
        }

        rendered += 1;
        x = x.saturating_add(card_w + gap);
    }

    let overflow = entries.len().saturating_sub(rendered);
    if overflow > 0 && x < max_x {
        let badge = format!("+{overflow}");
        let mid_y = area.y + card_h / 2;
        let badge_w = (badge.len() as u16).min(max_x - x);
        if !intersects_overlay(Rect::new(x, mid_y, badge_w, 1)) {
            frame
                .buffer_mut()
                .set_stringn(x, mid_y, &badge, (max_x - x) as usize, dim_style);
        }
    }
}

pub(super) fn render_inline_pills(
    text: &str,
    base_style: Style,
    pill_style: Style,
    highlight_paste: bool,
) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut rest = text;

    while !rest.is_empty() {
        let next_image = rest.find("[Image #").map(|i| (i, false));
        let next_paste = if highlight_paste {
            rest.find("[paste #").map(|i| (i, true))
        } else {
            None
        };
        let next = match (next_image, next_paste) {
            (Some(a), Some(b)) => Some(if a.0 <= b.0 { a } else { b }),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        let Some((start, is_paste)) = next else {
            spans.push(Span::styled(rest.to_string(), base_style));
            break;
        };
        if start > 0 {
            spans.push(Span::styled(rest[..start].to_string(), base_style));
        }
        let after = &rest[start..];
        let prefix_len = 8; // "[Image #" 与 "[paste #" 同为 8 字节
        if let Some(end_rel) = after.find(']') {
            let token = &after[..=end_rel];
            let valid = if is_paste {
                token.contains("lines") || token.contains("chars")
            } else {
                token[prefix_len..end_rel]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_digit())
            };
            if valid {
                spans.push(Span::styled(token.to_string(), pill_style));
                rest = &after[end_rel + 1..];
                continue;
            }
        }
        spans.push(Span::styled(after[..prefix_len].to_string(), base_style));
        rest = &after[prefix_len..];
    }

    if spans.is_empty() {
        spans.push(Span::raw(""));
    }
    spans
}

fn render_input_line_with_paste_pills(line_str: &str, theme: &Theme) -> Line<'static> {
    let base_style = Style::default().fg(theme.text);
    let pill_style = Style::default()
        .fg(theme.info)
        .bg(theme.card_bg)
        .add_modifier(Modifier::BOLD);
    Line::from(render_inline_pills(line_str, base_style, pill_style, true))
}

pub(super) fn render_status_bar(frame: &mut Frame<'_>, area: Rect, app: &mut AppState) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    let theme = app.theme.clone();
    let avail = area.width as usize;

    // 右侧固定全局快捷键提示，随可用宽度逐级退场，至少保底 `? 帮助`
    let right_parts: Vec<&'static str> = if avail >= 86 {
        if app.features.side_panel {
            vec![
                ui_text("Ctrl+O 思考", "Ctrl+O Reasoning"),
                ui_text("Ctrl+B 侧栏", "Ctrl+B Panel"),
                ui_text("? 帮助", "? Help"),
            ]
        } else {
            vec![
                ui_text("Ctrl+O 思考", "Ctrl+O Reasoning"),
                ui_text("? 帮助", "? Help"),
            ]
        }
    } else if avail >= 64 {
        vec![
            ui_text("Ctrl+O 思考", "Ctrl+O Reasoning"),
            ui_text("? 帮助", "? Help"),
        ]
    } else if avail >= 36 {
        vec![ui_text("? 帮助", "? Help")]
    } else {
        Vec::new()
    };

    let right_spans: Vec<Span<'static>> = if right_parts.is_empty() {
        Vec::new()
    } else {
        vec![Span::styled(
            format!("{} ", right_parts.join(" · ")),
            Style::default().fg(theme.text_dim),
        )]
    };
    let right_w = spans_display_width(&right_spans);
    let left_budget = if right_w == 0 {
        avail
    } else {
        avail.saturating_sub(right_w + 2)
    };

    let mut left_spans: Vec<Span<'static>> = Vec::new();
    if let Some(msg) = app.active_flash().map(str::to_string) {
        if left_budget >= 2 {
            left_spans.push(Span::styled(
                format!(" {}", truncate_display(&msg, left_budget.saturating_sub(1))),
                Style::default()
                    .fg(theme.success)
                    .add_modifier(Modifier::BOLD),
            ));
        }
    } else if let Some(url) = app.hovered_link_url().map(str::to_string) {
        if left_budget >= 4 {
            let shown = truncate_display(&url, left_budget.saturating_sub(3));
            left_spans.push(Span::styled(" ↗ ", Style::default().fg(theme.accent)));
            left_spans.push(Span::styled(
                shown,
                Style::default()
                    .fg(theme.link)
                    .add_modifier(Modifier::UNDERLINED),
            ));
        }
    } else {
        let mut badges: Vec<(&'static str, ratatui::style::Color)> = Vec::new();
        if !app.viewport.mouse_capture_enabled && !crate::terminal::is_linux_console() {
            badges.push((
                ui_text("[原生选区 · F2]", "[Native selection · F2]"),
                theme.info,
            ));
        }
        if !app.viewport.auto_scroll {
            badges.push((ui_text("[回看中 · End]", "[History · End]"), theme.info));
        }

        let mut chosen_badges = Vec::new();
        let mut badges_w = 0usize;
        for (label, color) in badges {
            let item_w = 3 + display_width(label);
            if badges_w + item_w + 10 <= left_budget {
                badges_w += item_w;
                chosen_badges.push((label, color));
            }
        }

        let loc_budget = left_budget.saturating_sub(badges_w);
        let branch_w = app
            .git_branch
            .as_ref()
            .map_or(0, |b| 3 + display_width(b) + usize::from(app.git_dirty));
        let path_budget = loc_budget.saturating_sub(1 + branch_w);

        if loc_budget >= 2 {
            let full_ws = abbreviate_home_path(&app.workspace.display().to_string());
            let short_ws = app
                .workspace
                .file_name()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(&full_ws);
            let shown_ws = if display_width(&full_ws) <= path_budget {
                full_ws
            } else if path_budget > 0 {
                truncate_display(short_ws, path_budget)
            } else {
                truncate_display(short_ws, loc_budget.saturating_sub(1))
            };
            if !shown_ws.is_empty() {
                left_spans.push(Span::styled(
                    format!(" {shown_ws}"),
                    Style::default().fg(theme.text_muted),
                ));
            }
            if path_budget > 0
                && let Some(branch) = &app.git_branch
            {
                left_spans.push(Span::styled(
                    format!(" ({branch}"),
                    Style::default().fg(theme.text_dim),
                ));
                if app.git_dirty {
                    left_spans.push(Span::styled("*", Style::default().fg(theme.warning)));
                }
                left_spans.push(Span::styled(")", Style::default().fg(theme.text_dim)));
            }
            for (label, color) in chosen_badges {
                left_spans.push(Span::styled(" │ ", Style::default().fg(theme.border)));
                left_spans.push(Span::styled(label, Style::default().fg(color)));
            }
        }
    }

    let left_w = spans_display_width(&left_spans);
    if right_w > 0 && left_w + right_w <= avail {
        let pad = avail - left_w - right_w;
        if pad > 0 {
            left_spans.push(Span::raw(" ".repeat(pad)));
        }
        left_spans.extend(right_spans);
    }

    frame
        .buffer_mut()
        .set_line(area.x, area.y, &Line::from(left_spans), area.width);
}
