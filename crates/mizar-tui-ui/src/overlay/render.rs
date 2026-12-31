use mizar_client_core::{ui_format, ui_text};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};

use super::list::{all_efforts, filter_models, filter_skills, filter_slash};
use super::render_modals::{
    render_approval_modal, render_provider_switch_modal, render_settings_modal,
};
use super::{OverlayGeometry, OverlayKind, OverlayState, SessionMatches, SessionPickerItem};
use crate::editor::{display_width, truncate_left_display, truncate_right_display};
use crate::theme::{Theme, ThemePreset};

fn pad_to_display_width(text: &str, width: usize) -> String {
    let truncated = truncate_right_display(text, width);
    let pad = width.saturating_sub(display_width(&truncated));
    if pad == 0 {
        truncated
    } else {
        format!("{truncated}{}", " ".repeat(pad))
    }
}

pub(super) fn centered_rect(area: Rect, box_w: u16, box_h: u16) -> Rect {
    let x = area.x + area.width.saturating_sub(box_w) / 2;
    let y = area.y + area.height.saturating_sub(box_h) / 2;
    Rect::new(x, y, box_w, box_h)
}

pub(super) fn render_modal_frame(
    frame: &mut Frame<'_>,
    rect: Rect,
    title: &str,
    title_fg: Color,
    border_fg: Color,
    theme: &Theme,
    state: &mut OverlayGeometry,
) -> Rect {
    frame.render_widget(Clear, rect);
    let block = Block::default()
        .title(Span::styled(
            title.to_string(),
            Style::default().fg(title_fg).add_modifier(Modifier::BOLD),
        ))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border_fg))
        .style(Style::default().bg(theme.panel_bg));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    state.last_box = Some(rect);
    inner
}

pub(super) fn list_window(count: usize, selected: usize, cap: usize) -> (usize, usize, usize) {
    let sel = selected.min(count - 1);
    let start = sel.saturating_sub(cap / 2).min(count.saturating_sub(cap));
    let end = (start + cap).min(count);
    (sel, start, end)
}

pub fn format_session_picker_row(
    item: &SessionPickerItem,
    pending: usize,
    title_col_w: usize,
    cwd_col_w: usize,
) -> (String, String) {
    let title_col = if pending > 0 {
        let badge = ui_format!("● {} 待处理", "● {} pending", pending);
        let badge_w = display_width(&badge);
        if badge_w + 1 < title_col_w {
            let rest = pad_to_display_width(&item.title, title_col_w - badge_w - 1);
            format!("{badge} {rest}")
        } else {
            pad_to_display_width(&badge, title_col_w)
        }
    } else {
        pad_to_display_width(&item.title, title_col_w)
    };
    let cwd_col = pad_to_display_width(&item.cwd_tail, cwd_col_w);
    let meta_col = format!(
        "{cwd_col} · {:>3} ev · {}",
        item.event_count, item.updated_at
    );
    (title_col, meta_col)
}

pub fn render_overlay(
    frame: &mut Frame<'_>,
    full_area: Rect,
    input_area: Rect,
    state: &mut OverlayState,
    pending_count: impl Fn(&str) -> usize,
    skill_names: &[String],
    theme: &Theme,
) {
    let geometry = &mut state.geometry;
    geometry.last_box = None;
    geometry.item_rects.clear();
    let Some(active) = &mut state.active else {
        return;
    };

    let help = &mut state.help;
    let jobs = &mut state.jobs;
    let tasks = &mut state.tasks;
    let state = geometry;
    match active {
        OverlayKind::SlashComplete {
            query, selected, ..
        } => {
            let entries = filter_slash(skill_names, query);
            let rows: Vec<(String, String)> = entries
                .iter()
                .map(|e| (format!("/{}", e.command), e.description.clone()))
                .collect();
            let box_w = full_area.width.clamp(24, 72);
            render_anchored_list(
                frame,
                full_area,
                input_area,
                ui_text(
                    " 命令补全 (Tab 填入 · Enter 执行) ",
                    " Commands (Tab: complete, Enter: run) ",
                ),
                &rows,
                *selected,
                box_w,
                8,
                theme,
                state,
            );
        }
        OverlayKind::FileMention {
            query,
            matches,
            selected,
            ..
        } => {
            let max_w = full_area.width.clamp(28, 104);
            let left_budget = (max_w as usize).saturating_sub(6).max(12);
            let rows: Vec<(String, String)> = matches
                .iter()
                .map(|c| {
                    let display = truncate_left_display(&format!("@{}", c.path), left_budget);
                    (display, String::new())
                })
                .collect();
            let title = ui_format!(
                " 文件/目录引用: @{query} (Tab/Enter 插入 · Esc 隐藏) ",
                " Files: @{query} (Tab/Enter: insert, Esc: hide) "
            );
            render_anchored_list(
                frame, full_area, input_area, &title, &rows, *selected, max_w, 10, theme, state,
            );
        }
        OverlayKind::ModelPicker {
            items,
            query,
            selected,
        } => {
            let filtered = filter_models(items, query);
            let title = ui_format!(" 选择模型 [搜索: {query}] ", " Model [search: {query}] ");
            render_centered_rows(
                frame,
                full_area,
                &title,
                filtered.len(),
                *selected,
                theme,
                state,
                |i| (filtered[i].label.clone(), filtered[i].detail.clone()),
            );
        }
        OverlayKind::EffortPicker { selected } => {
            let rows: Vec<(String, String)> = all_efforts()
                .iter()
                .map(|e| {
                    let desc = match e {
                        mizar_llm_types::ReasoningEffort::Off => {
                            ui_text("关闭显式思考", "Disable explicit reasoning")
                        }
                        mizar_llm_types::ReasoningEffort::Low => {
                            ui_text("轻量快速推理", "Fast reasoning")
                        }
                        mizar_llm_types::ReasoningEffort::Medium => ui_text("均衡模式", "Balanced"),
                        mizar_llm_types::ReasoningEffort::High => {
                            ui_text("深度推理", "Deep reasoning")
                        }
                        mizar_llm_types::ReasoningEffort::XHigh => {
                            ui_text("超长推理预算", "Extra reasoning budget")
                        }
                        mizar_llm_types::ReasoningEffort::Max => {
                            ui_text("最大推理深度", "Maximum reasoning depth")
                        }
                    };
                    (e.as_str().to_string(), desc.to_string())
                })
                .collect();
            render_centered_list(
                frame,
                full_area,
                ui_text(" 选择思考强度 (Reasoning Effort) ", " Reasoning effort "),
                &rows,
                *selected,
                theme,
                state,
            );
        }
        OverlayKind::ThemePicker { selected, .. } => {
            let rows: Vec<(String, String)> = ThemePreset::all()
                .iter()
                .map(|p| {
                    let desc = match p {
                        ThemePreset::Auto => ui_text(
                            "跟随终端自动切换深浅雾蓝",
                            "Follow terminal light/dark mode",
                        ),
                        ThemePreset::MistDark => ui_text("雾蓝深色 (默认)", "Dark mist (default)"),
                        ThemePreset::MistLight => ui_text("雾蓝浅色", "Light mist"),
                        ThemePreset::SakuraDark => ui_text("樱粉深色", "Dark sakura"),
                        ThemePreset::System => {
                            ui_text("OKHSL 终端色板自动拟合", "Match terminal palette (OKHSL)")
                        }
                        ThemePreset::Ansi16 => ui_text("16 色高兼容回退", "16-color compatibility"),
                    };
                    (p.name().to_string(), desc.to_string())
                })
                .collect();
            render_centered_list(
                frame,
                full_area,
                ui_text(
                    " 切换主题 (上下即时预览 · Enter 确认) ",
                    " Theme (Up/Down: preview, Enter: apply) ",
                ),
                &rows,
                *selected,
                theme,
                state,
            );
        }
        OverlayKind::HistorySearch {
            query,
            matches,
            selected,
        } => {
            let title = ui_format!(
                " 历史模糊搜索 (Ctrl+R): {query} ",
                " History (Ctrl+R): {query} "
            );
            render_centered_rows(
                frame,
                full_area,
                &title,
                matches.len(),
                *selected,
                theme,
                state,
                |i| (matches.get(i).unwrap().replace('\n', " ↵ "), String::new()),
            );
        }
        OverlayKind::SkillPicker {
            items,
            query,
            selected,
        } => {
            let hits = filter_skills(items, query);
            let title = ui_format!(
                " 交互式技能选择器 [过滤: {query}] (Enter 填入) ",
                " Skills [filter: {query}] (Enter: insert) "
            );
            render_centered_rows(
                frame,
                full_area,
                &title,
                hits.len(),
                *selected,
                theme,
                state,
                |i| {
                    let s = hits[i];
                    (format!("/{} [{}]", s.name, s.source), s.description.clone())
                },
            );
        }
        OverlayKind::SessionPicker {
            items,
            matches,
            query,
            selected,
        } => {
            render_session_picker(
                frame,
                full_area,
                items,
                matches,
                query,
                *selected,
                theme,
                state,
                pending_count,
            );
        }
        OverlayKind::SessionTree {
            entries,
            selected,
            pan_x,
        } => {
            let row = |i: usize| {
                let e = &entries[i];
                let branch = if e.depth == 0 {
                    format!("#{} {}", e.seq, e.kind_tag)
                } else {
                    format!("  └─ #{} {}", e.seq, e.kind_tag)
                };
                let shifted: String = e.summary.chars().skip(*pan_x).collect();
                let fork_hint = if e.can_fork {
                    ui_text(" [f 分叉]", " [f: fork]")
                } else {
                    ""
                };
                (branch, format!("{shifted}{fork_hint}"))
            };
            let title = ui_format!(
                " 会话时间线与分支树 (/tree · ↑↓选行 · ←→平移 x={} · Enter/f 分叉) ",
                " Session tree (Up/Down: select, Left/Right: x={}, Enter/f: fork) ",
                *pan_x
            );
            render_centered_rows(
                frame,
                full_area,
                &title,
                entries.len(),
                *selected,
                theme,
                state,
                row,
            );
        }
        OverlayKind::Jobs => jobs.render(frame, full_area, theme, state),
        OverlayKind::Tasks(kind) => tasks.render(*kind, frame, full_area, theme, state),
        OverlayKind::HelpModal { scroll } => {
            help.render(frame, full_area, scroll, theme, state);
        }
        OverlayKind::SettingsModal {
            items,
            query,
            active_tab,
            selected,
            save_path_hint,
        } => {
            render_settings_modal(
                frame,
                full_area,
                items,
                query,
                *active_tab,
                *selected,
                save_path_hint,
                theme,
                state,
            );
        }
        OverlayKind::Approval(ap) => {
            let tool_name = ap.tool_name.clone();
            let args_preview = ap.args_preview.clone();
            let editing_reason = ap.editing_reason;
            let deny_reason = ap.deny_reason.clone();
            render_approval_modal(
                frame,
                full_area,
                &tool_name,
                &args_preview,
                editing_reason,
                &deny_reason,
                theme,
                state,
            );
        }
        OverlayKind::ProviderSwitch(ps) => {
            let from_provider = ps.from_provider.clone();
            let to_provider = ps.to_provider.clone();
            let target_model = ps.target_model.clone();
            let estimated_tokens = ps.estimated_tokens;
            render_provider_switch_modal(
                frame,
                full_area,
                &from_provider,
                &to_provider,
                &target_model,
                estimated_tokens,
                theme,
                state,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_anchored_list(
    frame: &mut Frame<'_>,
    full_area: Rect,
    anchor_area: Rect,
    title: &str,
    rows: &[(String, String)],
    selected: usize,
    box_w: u16,
    max_rows: usize,
    theme: &Theme,
    state: &mut OverlayGeometry,
) {
    let desired_h = (rows.len().clamp(1, max_rows) + 2) as u16;
    let space_above = anchor_area.y.saturating_sub(full_area.y);
    let bottom_limit = full_area.bottom().saturating_sub(1);
    let space_below = bottom_limit.saturating_sub(anchor_area.bottom());

    // 欢迎屏居中输入区（偏画布中上部）优先在输入下方展开，工作区底部输入优先在上方展开。
    let prefer_below = space_below >= desired_h.min(5)
        && anchor_area.y < full_area.y.saturating_add(full_area.height * 60 / 100);
    let (y, box_h) = if prefer_below {
        let gap = u16::from(space_below > desired_h);
        let h = desired_h.min(space_below.saturating_sub(gap)).max(3);
        (anchor_area.bottom().saturating_add(gap), h)
    } else if space_above >= 3 || space_above >= space_below {
        let h = desired_h.min(space_above.max(3));
        (anchor_area.y.saturating_sub(h), h)
    } else {
        let h = desired_h.min(space_below.max(3));
        (anchor_area.bottom(), h)
    };

    let clamped_w = box_w.min(full_area.width);
    let x = if prefer_below {
        let center_x = anchor_area.x.saturating_add(anchor_area.width / 2);
        center_x
            .saturating_sub(clamped_w / 2)
            .clamp(full_area.x, full_area.right().saturating_sub(clamped_w))
    } else {
        anchor_area
            .x
            .clamp(full_area.x, full_area.right().saturating_sub(clamped_w))
    };
    let rect = Rect::new(x, y, clamped_w, box_h);
    draw_list_box(
        frame,
        rect,
        title,
        rows.len(),
        selected,
        theme,
        state,
        |i| rows[i].clone(),
    );
}

#[allow(clippy::too_many_arguments)]
fn render_session_picker(
    frame: &mut Frame<'_>,
    full_area: Rect,
    items: &[SessionPickerItem],
    matches: &SessionMatches,
    query: &str,
    selected: usize,
    theme: &Theme,
    state: &mut OverlayGeometry,
    pending_count: impl Fn(&str) -> usize,
) {
    let filtered = &matches.indices;
    let box_w = full_area.width.saturating_sub(4).clamp(50, 106);
    let box_h =
        ((filtered.len().clamp(1, 14) + 2) as u16).min(full_area.height.saturating_sub(2).max(4));
    let rect = centered_rect(full_area, box_w, box_h);

    let inner_w = box_w.saturating_sub(2) as usize;
    let cwd_col_w = matches.cwd_width;
    let title_col_w = inner_w.saturating_sub(4 + cwd_col_w + 22).max(16);

    let title = if query.is_empty() {
        ui_text(
            " 恢复会话 (/resume · ↑↓ 选择 · 输入过滤 · Enter 确认 · Esc 取消) ",
            " Resume (Up/Down: select, type to filter, Enter: open, Esc: close) ",
        )
        .to_string()
    } else {
        ui_format!(
            " 恢复会话 [过滤: {query}] (Enter 确认 · Esc 清空) ",
            " Resume [filter: {query}] (Enter: open, Esc: clear) "
        )
    };

    draw_list_box(
        frame,
        rect,
        &title,
        filtered.len(),
        selected,
        theme,
        state,
        |i| {
            let item = &items[filtered[i]];
            format_session_picker_row(
                item,
                pending_count(&item.session_id),
                title_col_w,
                cwd_col_w,
            )
        },
    );
}

fn render_centered_list(
    frame: &mut Frame<'_>,
    full_area: Rect,
    title: &str,
    rows: &[(String, String)],
    selected: usize,
    theme: &Theme,
    state: &mut OverlayGeometry,
) {
    render_centered_rows(
        frame,
        full_area,
        title,
        rows.len(),
        selected,
        theme,
        state,
        |i| rows[i].clone(),
    );
}

#[allow(clippy::too_many_arguments)]
fn render_centered_rows(
    frame: &mut Frame<'_>,
    full_area: Rect,
    title: &str,
    count: usize,
    selected: usize,
    theme: &Theme,
    state: &mut OverlayGeometry,
    row: impl Fn(usize) -> (String, String),
) {
    let box_w = full_area.width.saturating_sub(6).clamp(32, 74);
    let box_h = ((count.clamp(1, 12) + 2) as u16).min(full_area.height.saturating_sub(2).max(4));
    let rect = centered_rect(full_area, box_w, box_h);
    draw_list_box(frame, rect, title, count, selected, theme, state, row);
}

#[allow(clippy::too_many_arguments)]
fn draw_list_box(
    frame: &mut Frame<'_>,
    rect: Rect,
    title: &str,
    count: usize,
    selected: usize,
    theme: &Theme,
    state: &mut OverlayGeometry,
    row: impl Fn(usize) -> (String, String),
) {
    let inner = render_modal_frame(
        frame,
        rect,
        title,
        theme.accent,
        theme.border_focus,
        theme,
        state,
    );

    if count == 0 || inner.height == 0 {
        frame.render_widget(
            Paragraph::new(Span::styled(
                ui_text("  (无匹配项)", "  (No matches)"),
                Style::default().fg(theme.text_dim),
            )),
            inner,
        );
        return;
    }

    let (sel, start, end) = list_window(count, selected, inner.height as usize);

    let mut lines = Vec::new();
    for (offset, abs) in (start..end).enumerate() {
        let (left, right) = row(abs);
        let is_sel = abs == sel;
        let row_rect = Rect::new(inner.x, inner.y + offset as u16, inner.width, 1);
        state.item_rects.push((abs, row_rect));

        let bg = if is_sel {
            theme.card_bg_alt
        } else {
            theme.panel_bg
        };
        let ptr = if is_sel { "▸ " } else { "  " };
        let mut spans = vec![
            Span::styled(
                ptr,
                Style::default()
                    .fg(if is_sel { theme.accent } else { theme.text_dim })
                    .bg(bg),
            ),
            Span::styled(
                left.clone(),
                Style::default()
                    .fg(if is_sel { theme.accent } else { theme.text })
                    .bg(bg)
                    .add_modifier(if is_sel {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
            ),
        ];
        if !right.is_empty() {
            let used = 2 + display_width(&left) + 2;
            if inner.width as usize > used + 4 {
                spans.push(Span::styled(
                    format!("  {right}"),
                    Style::default().fg(theme.text_muted).bg(bg),
                ));
            }
        }
        lines.push(Line::from(spans));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}
