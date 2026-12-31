use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::app::{AppState, ChatItem, NoticeLevel, truncate_display};
use crate::editor::display_width;

use super::chrome::render_input_box;
use super::starfield::{SafeRect, SafeZone, StarfieldMask};
use super::thumb_strip_layout;

pub(super) fn render_welcome_scene(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &mut AppState,
) -> (Rect, Option<(Rect, u16)>) {
    if area.width < 4 || area.height < 3 {
        return (area, None);
    }

    let lane_w = ((usize::from(area.width) * 70) / 100)
        .clamp(20, 64)
        .min(usize::from(area.width.saturating_sub(2)).max(1)) as u16;

    let has_images = app.input.has_images();
    let max_comp_h = (area.height / 2).clamp(1, 10);
    let probe_lines = app.input.layout_cached(lane_w).line_count();
    let (thumb_gap, thumb_inner_h) = thumb_strip_layout(has_images, probe_lines, max_comp_h);
    let thumb_total_h = if thumb_inner_h > 0 {
        thumb_gap + thumb_inner_h + 2
    } else {
        0
    };

    // 固定换行宽度和星空留白，输入内容在槽内独立居中。
    let text_cap = if thumb_total_h > 0 { 4 } else { 6 };
    let text_rows = (probe_lines.clamp(1, text_cap) as u16)
        .min(max_comp_h.saturating_sub(thumb_total_h).max(1));
    let comp_h = (text_rows + thumb_total_h).min(area.height.saturating_sub(2).max(1));
    let anchor_off = (u32::from(area.height) * 45 / 100) as u16;
    let anchor_y = area.y.saturating_add(anchor_off);
    let comp_y = anchor_y.saturating_sub(comp_h / 2).clamp(
        area.y.saturating_add(1),
        area.bottom().saturating_sub(comp_h + 1).max(area.y),
    );
    let comp_x = area.x + area.width.saturating_sub(lane_w) / 2;
    let composer_rect = Rect::new(comp_x, comp_y, lane_w, comp_h);

    let safe_zone = SafeZone {
        center_x: f32::from(composer_rect.x) + f32::from(composer_rect.width) * 0.5,
        center_y: f32::from(composer_rect.y) + f32::from(composer_rect.height) * 0.5,
        radius_x: (f32::from(composer_rect.width) * 0.5 + 6.0).max(14.0),
        radius_y: (f32::from(composer_rect.height) * 0.5 + 3.0).max(4.0),
    };
    let popup_mask = if app.overlay.is_open() {
        app.overlay
            .last_box()
            .map(|r| SafeRect::around(r, 2.0, 1.0, 4.0, 2.0))
    } else {
        None
    };

    let badge_mask = corner_badge_rect(area).map(|r| SafeRect::around(r, 2.0, 0.5, 4.0, 1.5));

    let elapsed_secs = app
        .needs_starfield_animation()
        .then(|| app.metrics.visual_origin.elapsed().as_secs_f32());
    let theme = app.theme.clone();
    app.starfield.render_welcome(
        frame.buffer_mut(),
        area,
        elapsed_secs,
        StarfieldMask {
            zone: safe_zone,
            popup: popup_mask,
            badge: badge_mask,
        },
        &theme,
    );

    render_corner_badge(frame, area, &app.theme);
    render_welcome_notice(frame, area, app);

    let thumb_strip = render_input_box(
        frame,
        composer_rect,
        Some(area),
        thumb_gap,
        thumb_inner_h,
        app,
    );

    (composer_rect, thumb_strip)
}

fn corner_badge_rect(area: Rect) -> Option<Rect> {
    if area.width < 14 || area.height < 2 {
        return None;
    }
    let badge_w =
        display_width("Mizar") + display_width(&format!(" (v{})", crate::current_version()));
    let right_pad = if area.width >= 24 { 2 } else { 1 };
    if badge_w + right_pad >= usize::from(area.width) {
        return None;
    }
    let x = area.right().saturating_sub((badge_w + right_pad) as u16);
    Some(Rect::new(x, area.y, badge_w as u16, 1))
}

pub(super) fn render_corner_badge(frame: &mut Frame<'_>, area: Rect, theme: &crate::theme::Theme) {
    let Some(rect) = corner_badge_rect(area) else {
        return;
    };
    let version = crate::current_version();
    let spans = vec![
        Span::styled(
            "Mizar",
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(" (v{version})"),
            Style::default().fg(theme.text_dim),
        ),
    ];
    frame
        .buffer_mut()
        .set_line(rect.x, rect.y, &Line::from(spans), rect.width);
}

fn render_welcome_notice(frame: &mut Frame<'_>, area: Rect, app: &AppState) {
    if area.width < 24 || area.height < 3 {
        return;
    }
    let notice = app
        .items
        .iter()
        .rev()
        .find_map(|item| match item {
            ChatItem::Notice { level, text }
                if matches!(level, NoticeLevel::Error | NoticeLevel::Warn) =>
            {
                Some((*level, text.as_str()))
            }
            _ => None,
        })
        .or_else(|| {
            app.items.iter().rev().find_map(|item| match item {
                ChatItem::Notice { level, text } => Some((*level, text.as_str())),
                _ => None,
            })
        });
    let Some((level, text)) = notice else {
        return;
    };
    let left_pad = if area.width >= 24 { 2u16 } else { 1u16 };
    let badge_reserve = corner_badge_rect(area).map_or(0, |r| area.right().saturating_sub(r.x) + 3);
    let max_w = area
        .width
        .saturating_sub(left_pad.saturating_add(badge_reserve));
    if max_w < 8 {
        return;
    }
    let (prefix, color) = match level {
        NoticeLevel::Error => ("✗ ", app.theme.error),
        NoticeLevel::Warn => ("⚠ ", app.theme.warning),
        NoticeLevel::Info => ("· ", app.theme.text_dim),
    };
    let body = truncate_display(text.trim(), usize::from(max_w).saturating_sub(2));
    let line = Line::from(vec![
        Span::styled(prefix, Style::default().fg(color)),
        Span::styled(body, Style::default().fg(color)),
    ]);
    frame
        .buffer_mut()
        .set_line(area.x.saturating_add(left_pad), area.y, &line, max_w);
}
