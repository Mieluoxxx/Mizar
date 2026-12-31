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
mod divider;
mod starfield;
mod tool_card;
mod transcript;
mod welcome;

pub(crate) use starfield::StarfieldState;
pub(crate) use transcript::extract_chat_selection;

pub(crate) const BRAILLE_SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
pub(super) const MAX_READING_WIDTH: u16 = 88;

/// 计算居中阅读列：宽屏居中约束在 88 列，窄屏留最小透气边距。
pub(super) fn reading_column(area: Rect) -> Rect {
    let side_pad = if area.width >= 24 {
        2u16
    } else if area.width >= 8 {
        1u16
    } else {
        0u16
    };
    let max_usable = area.width.saturating_sub(side_pad.saturating_mul(2)).max(1);
    let col_w = MAX_READING_WIDTH.min(max_usable).min(area.width);
    let left_margin = area.width.saturating_sub(col_w) / 2;
    Rect::new(
        area.x.saturating_add(left_margin),
        area.y,
        col_w,
        area.height,
    )
}

fn divider_rect_for(area: Rect, y: u16) -> Rect {
    let pad = if area.width >= 24 { 2u16 } else { 1u16 };
    let w = area.width.saturating_sub(pad.saturating_mul(2)).max(1);
    Rect::new(
        area.x.saturating_add(pad.min(area.width.saturating_sub(1))),
        y,
        w,
        1,
    )
}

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

    let status_h = 1u16;
    let status_area = Rect::new(
        chat_area.x,
        chat_area.bottom().saturating_sub(status_h),
        chat_area.width,
        status_h,
    );
    let avail_h = chat_area.height.saturating_sub(status_h);
    let has_jobs = app.overlay.jobs.running() > 0
        || app.overlay.tasks.running() > 0
        || !app.overlay.tasks.schedules.is_empty()
        || app.active_background_pending_count() > 0;

    let (overlay_anchor, thumb_strip) = if app.is_welcome_screen() && avail_h >= 4 {
        let jobs_h = u16::from(has_jobs && avail_h >= 6);
        let sky_area = Rect::new(
            chat_area.x,
            chat_area.y,
            chat_area.width,
            avail_h.saturating_sub(jobs_h),
        );
        let (composer_rect, thumb_strip) = welcome::render_welcome_scene(frame, sky_area, app);
        if jobs_h > 0 {
            let col = reading_column(Rect::new(
                chat_area.x,
                sky_area.bottom(),
                chat_area.width,
                1,
            ));
            chrome::render_tasks(frame, col, app);
        }
        (composer_rect, thumb_strip)
    } else {
        render_workspace_scene(frame, chat_area, avail_h, has_jobs, app)
    };

    chrome::render_status_bar(frame, status_area, app);

    if matches!(app.overlay.active, Some(OverlayKind::FileMention { .. }))
        && app.file_cache.consume_generation_update()
    {
        app.sync_input_completion_overlay();
    }
    render_overlay(
        frame,
        area,
        overlay_anchor,
        &mut app.overlay,
        |sid| app.inbox.get(sid).map_or(0, |p| p.background.len()),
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

fn render_workspace_scene(
    frame: &mut Frame<'_>,
    chat_area: Rect,
    avail_h: u16,
    has_jobs: bool,
    app: &mut AppState,
) -> (Rect, Option<(Rect, u16)>) {
    let reading_col = reading_column(chat_area);
    let input_inner_w = reading_col.width.max(1);
    let input_line_count = app.input.layout_cached(input_inner_w).line_count();

    let queued_h = app
        .prompts()
        .map_or(0, |q| q.rows())
        .min(avail_h.saturating_sub(4));
    let jobs_h = u16::from(has_jobs && avail_h >= queued_h + 5);
    let divider_h = u16::from(avail_h >= queued_h + jobs_h + 2);
    let max_input_h = avail_h
        .saturating_sub(queued_h + jobs_h + divider_h + 1)
        .max(1)
        .min(avail_h.saturating_sub(divider_h));
    let (thumb_gap, thumb_inner_h) =
        thumb_strip_layout(app.input.has_images(), input_line_count, max_input_h);
    let thumb_strip_h = if thumb_inner_h > 0 {
        usize::from(thumb_gap + thumb_inner_h + 2)
    } else {
        0
    };
    let text_rows_cap = if thumb_inner_h > 0 { 4 } else { 6 };
    let input_h = ((input_line_count.clamp(1, text_rows_cap) + thumb_strip_h) as u16)
        .min(max_input_h)
        .max(1);
    let transcript_h = avail_h.saturating_sub(queued_h + jobs_h + divider_h + input_h);

    let transcript_area = Rect::new(chat_area.x, chat_area.y, chat_area.width, transcript_h);
    let queued_area = Rect::new(
        reading_col.x,
        chat_area.y + transcript_h,
        reading_col.width,
        queued_h,
    );
    let jobs_y = queued_area.bottom();
    let divider_y = jobs_y + jobs_h;
    let input_area = Rect::new(
        reading_col.x,
        divider_y + divider_h,
        reading_col.width,
        input_h,
    );

    // 宽屏对话区两侧深空余晖微星，避开居中阅读列、左侧说话人槽位与输入区。
    if transcript_area.height > 0 && chat_area.width > reading_col.width + 16 {
        let gutter_pad = reading_col.x.saturating_sub(chat_area.x).min(9);
        let safe_col = starfield::SafeRect::around(
            Rect::new(
                reading_col.x.saturating_sub(gutter_pad),
                chat_area.y,
                reading_col.width.saturating_add(gutter_pad),
                avail_h,
            ),
            3.0,
            1.0,
            4.0,
            2.0,
        );
        let theme = app.theme.clone();
        app.starfield
            .render_afterglow(frame.buffer_mut(), transcript_area, &[safe_col], &theme);
    }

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
        chrome::render_tasks(
            frame,
            Rect::new(reading_col.x, jobs_y, reading_col.width, 1),
            app,
        );
    }

    if divider_h > 0 {
        let div_area = divider_rect_for(chat_area, divider_y);
        let elapsed = app.metrics.visual_origin.elapsed().as_secs_f32();
        let state = divider::compute_divider_state(app, elapsed);
        divider::render_divider(frame.buffer_mut(), div_area, state, &app.theme);
    }

    let thumb_strip = chrome::render_input_box(
        frame,
        input_area,
        input_inner_w,
        thumb_gap,
        thumb_inner_h,
        app,
    );

    let anchor = Rect::new(
        reading_col.x,
        divider_y,
        reading_col.width,
        divider_h + input_h,
    );
    (anchor, thumb_strip)
}

pub(super) fn thumb_strip_layout(
    has_images: bool,
    input_lines: usize,
    max_input_h: u16,
) -> (u16, u16) {
    if !has_images {
        return (0, 0);
    }
    let reserved = input_lines.clamp(1, 4) as u16;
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
