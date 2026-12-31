use std::f32::consts::TAU;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Color;

use crate::app::{
    ActivityState, AppState, BashInputMode, ChatItem, IGNITION_DURATION, ToolState, UiTurnEndReason,
};
use crate::theme::{Rgb8, Theme, mix_oklab};

use super::{color_to_rgb8, effort_color};

#[derive(Clone, Copy)]
pub(super) enum DividerVisualState {
    Resting { color: Color },
    Animated { color: Color, span_ratio: f32 },
    Ignition { color: Color, progress: f32 },
}

pub(super) fn compute_divider_state(app: &AppState, elapsed_secs: f32) -> DividerVisualState {
    let theme = &app.theme;
    let effort_col = effort_color(theme, app.reasoning_effort);

    if let Some(mode) = app.bash_mode() {
        let color = match mode {
            BashInputMode::Context => theme.success,
            BashInputMode::NoContext => theme.text_muted,
        };
        return DividerVisualState::Resting { color };
    }

    if let Some(started) = app.metrics.effort_ignition_at {
        let elapsed_ms = started.elapsed().as_millis();
        let dur_ms = IGNITION_DURATION.as_millis().max(1);
        if elapsed_ms < dur_ms {
            let p = (elapsed_ms as f32 / dur_ms as f32).clamp(0.0, 1.0);
            return DividerVisualState::Ignition {
                color: effort_col,
                progress: p,
            };
        }
    }

    if app.handoff_status().is_some() {
        return DividerVisualState::Animated {
            color: theme.info,
            span_ratio: breathing_span(elapsed_secs, 0.28, 0.64),
        };
    }

    if app.is_bash_running() {
        return DividerVisualState::Animated {
            color: theme.warning,
            span_ratio: breathing_span(elapsed_secs, 0.30, 0.68),
        };
    }

    if matches!(app.activity, ActivityState::Agent { .. }) {
        let (color, hz, min_span) = match active_agent_phase(app) {
            AgentPulsePhase::Thinking => (theme.magenta, 0.22, 0.62),
            AgentPulsePhase::Tool => (theme.accent, 0.26, 0.70),
            AgentPulsePhase::Streaming => (theme.border_busy, 0.30, 0.68),
        };
        return DividerVisualState::Animated {
            color,
            span_ratio: breathing_span(elapsed_secs, hz, min_span),
        };
    }

    let resting_color = match &app.last_turn_end_reason {
        Some(UiTurnEndReason::Error { .. }) => theme.error,
        None if app.can_resume_interrupted_turn => theme.warning,
        _ if app.reasoning_effort.is_some() => blend_or_pick(theme, theme.border, effort_col, 0.48),
        _ => theme.border,
    };
    DividerVisualState::Resting {
        color: resting_color,
    }
}

pub(super) fn render_divider(
    buf: &mut Buffer,
    area: Rect,
    state: DividerVisualState,
    theme: &Theme,
) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let y = area.y;
    let width_f = f32::from(area.width);
    let center_x = f32::from(area.x) + (width_f - 1.0) * 0.5;
    let taper_cols = (width_f * 0.16).clamp(3.0, 14.0);
    let max_dist = (center_x - f32::from(area.x)).max(1.0);

    for x in area.x..area.right() {
        let edge_dist = x.saturating_sub(area.x).min(area.right() - 1 - x);
        let edge_factor = 0.14 + 0.86 * smoothstep(0.0, taper_cols, f32::from(edge_dist) + 1.0);
        let center_dist = (f32::from(x) - center_x).abs();
        let color = resolve_cell_color(state, center_dist, max_dist, edge_factor, width_f, theme);
        if let Some(cell) = buf.cell_mut((x, y)) {
            cell.set_char('─');
            cell.set_fg(color);
        }
    }
}

#[derive(Clone, Copy)]
enum AgentPulsePhase {
    Thinking,
    Tool,
    Streaming,
}

fn active_agent_phase(app: &AppState) -> AgentPulsePhase {
    match app.items.last() {
        Some(ChatItem::ToolCall {
            status: ToolState::Running,
            ..
        }) => AgentPulsePhase::Tool,
        Some(ChatItem::Assistant {
            text, reasoning, ..
        }) if text.is_empty() && !reasoning.is_empty() => AgentPulsePhase::Thinking,
        _ => AgentPulsePhase::Streaming,
    }
}

fn resolve_cell_color(
    state: DividerVisualState,
    center_dist: f32,
    max_dist: f32,
    edge_factor: f32,
    area_width: f32,
    theme: &Theme,
) -> Color {
    if !theme.truecolor {
        return match state {
            DividerVisualState::Resting { color } => {
                if edge_factor < 0.5 {
                    theme.text_dim
                } else {
                    color
                }
            }
            DividerVisualState::Animated { color, span_ratio } => {
                let half_span = (area_width * span_ratio.clamp(0.1, 1.0) * 0.5).max(1.0);
                if center_dist <= half_span {
                    color
                } else {
                    theme.text_dim
                }
            }
            DividerVisualState::Ignition { color, .. } => color,
        };
    }

    let bg = canvas_rgb(theme);
    match state {
        DividerVisualState::Resting { color } => {
            let center_focus = 1.0 - 0.32 * (center_dist / max_dist).clamp(0.0, 1.0);
            let peak = blend_rgb_color(color, theme.text_muted, 0.45);
            let base = blend_rgb_color(color, peak, center_focus);
            fade_to_bg(bg, base, edge_factor)
        }
        DividerVisualState::Animated { color, span_ratio } => {
            let track = fade_to_bg(bg, theme.border, edge_factor * 0.55);
            let half_span = (area_width * span_ratio.clamp(0.1, 1.0) * 0.5).max(1.0);
            let feather = (half_span * 0.34).clamp(3.0, 12.0);
            let pulse = 1.0 - smoothstep((half_span - feather).max(0.0), half_span, center_dist);
            let bright = blend_rgb_color(color, theme.text, 0.18 * pulse);
            let active = fade_to_bg(bg, bright, edge_factor);
            blend_rgb_color(track, active, pulse)
        }
        DividerVisualState::Ignition { color, progress } => {
            let track = fade_to_bg(bg, color, edge_factor * 0.65);
            let wave_radius = progress * max_dist * 1.15;
            let band = (area_width * 0.14).clamp(3.0, 10.0);
            let dist_to_wave = (center_dist - wave_radius).abs();
            let glow = (1.0 - smoothstep(0.0, band, dist_to_wave)) * (1.0 - progress * 0.45);
            let hi = blend_rgb_color(color, theme.text, 0.72);
            let active = fade_to_bg(bg, hi, edge_factor);
            blend_rgb_color(track, active, glow)
        }
    }
}

fn breathing_span(elapsed_secs: f32, hz: f32, min_span: f32) -> f32 {
    let wave = 0.5 + 0.5 * (elapsed_secs * hz * TAU).sin();
    min_span + (1.0 - min_span) * wave
}

fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let span = (edge1 - edge0).max(1e-5);
    let t = ((x - edge0) / span).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn canvas_rgb(theme: &Theme) -> Rgb8 {
    color_to_rgb8(theme.panel_bg).unwrap_or_else(|| {
        if theme.is_light {
            Rgb8::new(245, 247, 251)
        } else {
            Rgb8::new(18, 21, 28)
        }
    })
}

fn fade_to_bg(bg: Rgb8, fg: Color, factor: f32) -> Color {
    match color_to_rgb8(fg) {
        Some(rgb) => mix_oklab(bg, rgb, f64::from(factor.clamp(0.0, 1.0))).to_color(),
        None => fg,
    }
}

fn blend_rgb_color(a: Color, b: Color, t: f32) -> Color {
    match (color_to_rgb8(a), color_to_rgb8(b)) {
        (Some(ra), Some(rb)) => mix_oklab(ra, rb, f64::from(t.clamp(0.0, 1.0))).to_color(),
        _ => {
            if t >= 0.5 {
                b
            } else {
                a
            }
        }
    }
}

fn blend_or_pick(theme: &Theme, a: Color, b: Color, t: f32) -> Color {
    if theme.truecolor {
        blend_rgb_color(a, b, t)
    } else {
        b
    }
}
