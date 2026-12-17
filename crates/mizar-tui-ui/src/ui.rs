use mizar_llm_types::ReasoningEffort;
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};

use crate::app::AppState;
use crate::hyperlink::paint_link_hover_overlay;
use crate::overlay::{OverlayKind, render_overlay};
use crate::selection::paint_selection_overlay;
use crate::side_panel::{render_divider_column, render_side_panel};
use crate::theme::{Rgb8, Theme};
use crate::trajectory_scene::render_trajectory_scene;

mod chrome;
mod tool_card;
mod transcript;
mod welcome;

pub(crate) use transcript::extract_chat_selection;
pub(crate) use welcome::WelcomeCache;

pub(crate) const BRAILLE_SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

fn snapshot_buffer(dst: &mut Option<Buffer>, src: &Buffer) {
    match dst {
        Some(prev) if prev.area == src.area => {
            prev.content.clone_from(&src.content);
        }
        _ => {
            *dst = Some(src.clone());
        }
    }
}

pub fn render(frame: &mut Frame<'_>, app: &mut AppState) {
    let area = frame.area();
    app.frame.begin_frame(area.width);
    if area.width < 4 || area.height < 4 {
        app.selection.clear();
        app.frame.last_buffer = None;
        return;
    }
    app.side_panel.divider_col = None;

    if app.theme.panel_bg != Color::Reset {
        frame
            .buffer_mut()
            .set_style(area, Style::default().bg(app.theme.panel_bg));
    }

    if app.features.trajectory_view && app.trajectory_scene.open {
        render_trajectory_scene(frame, area, &mut app.trajectory_scene, &app.theme);
        app.frame.last_buffer = None;
        return;
    }

    let chat_area = if app.features.side_panel
        && let Some((chat_w, divider_x, panel_w)) = app.side_panel.split_columns(area.width)
    {
        app.side_panel.divider_col = Some(divider_x);
        let chat_rect = Rect::new(area.x, area.y, chat_w, area.height);
        let divider_rect = Rect::new(area.x + divider_x, area.y, 1, area.height);
        let panel_rect = Rect::new(area.x + divider_x + 1, area.y, panel_w, area.height);

        render_divider_column(frame, divider_rect, &app.side_panel, &app.theme);
        render_side_panel(
            frame,
            panel_rect,
            &mut app.side_panel,
            &app.side_panel_data,
            &app.theme,
            &mut app.frame.selection_geom,
        );
        chat_rect
    } else {
        area
    };

    let input_inner_w = chat_area.width.saturating_sub(2).max(1);
    let input_line_count = app.input.layout_cached(input_inner_w).line_count();

    let status_h = 1u16;
    let avail_h = chat_area.height.saturating_sub(status_h);
    let queued_h = if app.queue.is_empty() {
        0
    } else if app.queue.selected_id().is_some() {
        (app.queue.len().min(3) as u16) + 1
    } else {
        1
    }
    .min(avail_h.saturating_sub(3));
    let n = app.overlay.jobs.running();
    let jobs_h = u16::from(n > 0 && avail_h >= queued_h + 5);
    let max_input_h = avail_h
        .saturating_sub(queued_h + jobs_h + 1)
        .max(3)
        .min(avail_h);
    let (thumb_gap, thumb_inner_h) =
        thumb_strip_layout(app.input.has_images(), input_line_count, max_input_h);
    let thumb_strip_h = if thumb_inner_h > 0 {
        usize::from(thumb_gap + thumb_inner_h + 2)
    } else {
        0
    };
    let text_rows_cap = if thumb_inner_h > 0 { 4 } else { 6 };
    let input_h =
        ((input_line_count.clamp(1, text_rows_cap) + thumb_strip_h + 2) as u16).min(max_input_h);
    let transcript_h = avail_h.saturating_sub(queued_h + input_h + jobs_h);

    let transcript_area = Rect::new(chat_area.x, chat_area.y, chat_area.width, transcript_h);
    let queued_area = Rect::new(
        chat_area.x,
        chat_area.y + transcript_h,
        chat_area.width,
        queued_h,
    );
    let input_area = Rect::new(
        chat_area.x,
        queued_area.bottom() + jobs_h,
        chat_area.width,
        input_h,
    );
    let status_area = Rect::new(chat_area.x, input_area.bottom(), chat_area.width, status_h);

    if transcript_area.height > 0 && transcript_area.width > 0 {
        transcript::render_transcript(frame, transcript_area, app);
    }

    if let Some(group_id) = app.frame.hovered_link_group {
        if !app.overlay.is_open() && app.frame.link_map.has_group(group_id) {
            paint_link_hover_overlay(
                frame.buffer_mut(),
                &app.frame.link_map,
                group_id,
                &app.theme,
            );
        } else {
            app.frame.hovered_link_group = None;
        }
    }

    if queued_area.height > 0 {
        chrome::render_queued_strip(frame, queued_area, app);
    }

    if jobs_h > 0 {
        let rect = Rect::new(chat_area.x, queued_area.bottom(), chat_area.width, 1);
        app.frame.jobs_rect = Some(rect);
        let spinner = BRAILLE_SPINNER[app.metrics.spinner_tick % BRAILLE_SPINNER.len()];
        let label = if n == 1 {
            mizar_client_core::ui_text("1 个后台任务", "1 background job").to_owned()
        } else {
            mizar_client_core::ui_format!("{n} 个后台任务", "{n} background jobs")
        };
        frame.render_widget(
            ratatui::text::Line::styled(
                format!(" {spinner} {label}"),
                Style::default().fg(app.theme.text_muted),
            ),
            rect,
        );
    }

    let thumb_strip = chrome::render_input_box(
        frame,
        input_area,
        input_inner_w,
        thumb_gap,
        thumb_inner_h,
        app,
    );

    chrome::render_status_bar(frame, status_area, app);

    if matches!(app.overlay.active, Some(OverlayKind::FileMention { .. }))
        && app.file_cache.consume_generation_update()
    {
        app.sync_input_completion_overlay();
    }
    render_overlay(
        frame,
        area,
        input_area,
        &mut app.overlay,
        &app.user_skill_names,
        &app.theme,
    );
    if app.overlay.is_open() {
        std::sync::Arc::make_mut(&mut app.frame.link_map).clear();
        app.frame.hovered_link_group = None;
    }

    if let Some((thumb_rect, card_inner_h)) = thumb_strip {
        chrome::render_image_thumb_strip(
            frame,
            thumb_rect,
            card_inner_h,
            app.overlay.last_box(),
            app,
        );
    }

    if app.features.selection {
        if !app
            .frame
            .selection_geom
            .sync_selection_fence(&mut app.selection)
        {
            app.selection.clear();
        }
        if app.selection.take_pending_drag_sync() {
            app.selection
                .sync_drag_to_geometry(&app.frame.selection_geom, Some(frame.buffer_mut()));
        }
        paint_selection_overlay(
            frame.buffer_mut(),
            &app.selection,
            &app.frame.selection_geom,
            &app.theme,
        );
        snapshot_buffer(&mut app.frame.last_buffer, frame.buffer_mut());
    } else if !app.frame.link_map.is_empty() || app.frame.last_buffer.is_some() {
        snapshot_buffer(&mut app.frame.last_buffer, frame.buffer_mut());
    }
}

fn thumb_strip_layout(has_images: bool, input_lines: usize, max_input_h: u16) -> (u16, u16) {
    if !has_images {
        return (0, 0);
    }
    let reserved = 2 + (input_lines.clamp(1, 4) as u16);
    match max_input_h.saturating_sub(reserved) {
        7.. => (1, 4),
        6 => (0, 4),
        5 => (0, 3),
        4 => (0, 2),
        _ => (0, 0),
    }
}

pub(super) fn format_effort_label(effort: Option<ReasoningEffort>) -> &'static str {
    match effort {
        None => "auto",
        Some(ReasoningEffort::Off) => "off",
        Some(ReasoningEffort::Low) => "low",
        Some(ReasoningEffort::Medium) => "med",
        Some(ReasoningEffort::High) => "high",
        Some(ReasoningEffort::XHigh) => "xhigh",
        Some(ReasoningEffort::Max) => "max",
    }
}

pub(super) fn effort_color(theme: &Theme, effort: Option<ReasoningEffort>) -> Color {
    match effort {
        None => theme.text_muted,
        Some(ReasoningEffort::Off) => theme.effort_colors[0],
        Some(ReasoningEffort::Low) => theme.effort_colors[1],
        Some(ReasoningEffort::Medium) => theme.effort_colors[2],
        Some(ReasoningEffort::High) => theme.effort_colors[3],
        Some(ReasoningEffort::XHigh) => theme.effort_colors[4],
        Some(ReasoningEffort::Max) => theme.effort_colors[5],
    }
}

pub(super) fn color_to_rgb8(c: Color) -> Option<Rgb8> {
    match c {
        Color::Rgb(r, g, b) => Some(Rgb8::new(r, g, b)),
        _ => None,
    }
}
