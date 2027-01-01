use mizar_client_core::{ui_format, ui_text};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use super::list::{SETTINGS_TAB_HIT_BASE, collect_setting_tabs, visible_setting_indices};
use super::render::{centered_rect, list_window, render_modal_frame};
use super::{OverlayGeometry, SettingEntry, SettingItemKind};
use crate::editor::display_width;
use crate::theme::Theme;

#[allow(clippy::too_many_arguments)]
pub(super) fn render_settings_modal(
    frame: &mut Frame<'_>,
    full_area: Rect,
    items: &[SettingEntry],
    query: &str,
    active_tab: usize,
    selected: usize,
    save_path_hint: &str,
    theme: &Theme,
    state: &mut OverlayGeometry,
) {
    let tabs = collect_setting_tabs(items);
    let clamped_tab = active_tab.min(tabs.len().saturating_sub(1));
    let filtering = !query.trim().is_empty();
    let visible = visible_setting_indices(items, clamped_tab, query);
    let box_w = full_area.width.saturating_sub(4).clamp(44, 86);
    let box_h = full_area.height.saturating_sub(4).clamp(13, 22);
    let rect = centered_rect(full_area, box_w, box_h);

    let title = if filtering {
        ui_format!(" 设置中心 [过滤: {query}] ", " Settings [filter: {query}] ")
    } else {
        ui_text(" 设置中心 ", " Settings ").to_string()
    };
    let inner = render_modal_frame(
        frame,
        rect,
        &title,
        theme.accent,
        theme.border_focus,
        theme,
        state,
    );

    if inner.height < 6 || inner.width < 20 {
        return;
    }

    let tab_area = Rect::new(inner.x, inner.y, inner.width, 1);
    if filtering {
        let count_hint = ui_format!(
            " ⌕ 匹配 {} 项  (Esc 清空过滤)",
            " ⌕ {} matching  (Esc: clear)",
            visible.len()
        );
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                count_hint,
                Style::default().fg(theme.accent),
            ))),
            tab_area,
        );
    } else {
        let total_label_w: usize = tabs.iter().map(|t| display_width(t) + 2).sum();
        let avail_w = usize::from(tab_area.width);
        let gap: u16 = if tabs.len() > 1 && total_label_w + (tabs.len() - 1) * 2 + 2 <= avail_w {
            2
        } else if tabs.len() > 1 && total_label_w + (tabs.len() - 1) <= avail_w {
            1
        } else {
            0
        };
        let mut x = tab_area.x.saturating_add(u16::from(gap >= 2));
        let max_x = tab_area.right();
        for (idx, tab_name) in tabs.iter().enumerate() {
            let is_active = idx == clamped_tab;
            let label = if gap == 0 {
                (*tab_name).to_string()
            } else {
                format!(" {tab_name} ")
            };
            let w = display_width(&label) as u16;
            if x.saturating_add(w) > max_x {
                break;
            }
            let style = if is_active {
                Style::default()
                    .fg(theme.accent)
                    .bg(theme.panel_bg)
                    .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
            } else {
                Style::default().fg(theme.text_muted).bg(theme.panel_bg)
            };
            let hit = Rect::new(x, tab_area.y, w, 1);
            frame.render_widget(Line::styled(label, style), hit);
            state.item_rects.push((SETTINGS_TAB_HIT_BASE + idx, hit));
            x = hit.right().saturating_add(gap);
        }
        let hint = ui_text("Tab 切页 ", "Tab: next ");
        let hint_w = display_width(hint) as u16;
        if x.saturating_add(hint_w) <= max_x {
            frame.render_widget(
                Line::styled(hint, Style::default().fg(theme.text_dim)).right_aligned(),
                tab_area,
            );
        }
    }

    let body_y = inner.y + 2;
    let body_top_pad = u16::from(inner.height >= 9);
    let list_y = body_y + body_top_pad;
    let list_h = (inner.height as usize)
        .saturating_sub(5 + body_top_pad as usize)
        .max(1);

    let mut lines: Vec<Line<'static>> = Vec::with_capacity(inner.height as usize);
    lines.push(Line::from(Span::styled(
        "─".repeat(inner.width as usize),
        Style::default().fg(theme.border),
    )));
    if body_top_pad > 0 {
        lines.push(Line::default());
    }

    if visible.is_empty() {
        lines.push(Line::from(Span::styled(
            ui_text("  (没有匹配的配置项)", "  (No matching settings)"),
            Style::default().fg(theme.text_dim),
        )));
    } else {
        let (sel, start, end) = list_window(visible.len(), selected, list_h);
        for (offset, &item_idx) in visible[start..end].iter().enumerate() {
            let abs = start + offset;
            let is_sel = abs == sel;
            let item = &items[item_idx];
            let row_rect = Rect::new(inner.x, list_y + offset as u16, inner.width, 1);
            state.item_rects.push((abs, row_rect));

            let bg = if is_sel {
                theme.card_bg_alt
            } else {
                theme.panel_bg
            };
            let ptr = if is_sel { "  ▸ " } else { "    " };
            let cat_tag = if filtering {
                format!("[{}] ", item.category)
            } else {
                String::new()
            };
            let val_str = item.display_value();
            let val_style = match &item.kind {
                SettingItemKind::Toggle { value: true } => Style::default()
                    .fg(theme.success)
                    .bg(bg)
                    .add_modifier(Modifier::BOLD),
                SettingItemKind::Toggle { value: false } => {
                    Style::default().fg(theme.text_dim).bg(bg)
                }
                SettingItemKind::Choice { .. } => Style::default()
                    .fg(theme.accent)
                    .bg(bg)
                    .add_modifier(Modifier::BOLD),
                SettingItemKind::Model { provider, model } => {
                    let is_default = provider.as_deref().is_none_or(|p| p.trim().is_empty())
                        && model.as_deref().is_none_or(|m| m.trim().is_empty());
                    if is_default {
                        Style::default().fg(theme.text_muted).bg(bg)
                    } else {
                        Style::default()
                            .fg(theme.accent)
                            .bg(bg)
                            .add_modifier(Modifier::BOLD)
                    }
                }
            };

            let left_w = display_width(ptr) + display_width(&cat_tag) + display_width(&item.label);
            let right_w = display_width(&val_str) + 2;
            let pad = (inner.width as usize)
                .saturating_sub(left_w + right_w)
                .max(2);

            let mut spans = vec![Span::styled(
                ptr,
                Style::default()
                    .fg(if is_sel { theme.accent } else { theme.text_dim })
                    .bg(bg),
            )];
            if !cat_tag.is_empty() {
                spans.push(Span::styled(
                    cat_tag,
                    Style::default().fg(theme.info).bg(bg),
                ));
            }
            spans.push(Span::styled(
                item.label.clone(),
                Style::default()
                    .fg(if is_sel { theme.accent } else { theme.text })
                    .bg(bg)
                    .add_modifier(if is_sel {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
            ));
            spans.push(Span::styled(" ".repeat(pad), Style::default().bg(bg)));
            spans.push(Span::styled(val_str, val_style));
            spans.push(Span::styled("  ", Style::default().bg(bg)));
            lines.push(Line::from(spans));
        }
    }
    let body_target = 1 + body_top_pad as usize + list_h;
    while lines.len() < body_target {
        lines.push(Line::default());
    }

    lines.push(Line::from(Span::styled(
        "─".repeat(inner.width as usize),
        Style::default().fg(theme.border),
    )));
    let desc = visible
        .get(selected.min(visible.len().saturating_sub(1)))
        .map(|&idx| items[idx].description.as_str())
        .unwrap_or(ui_text(
            "直接输入关键词可跨分类搜索配置项",
            "Type to search across all settings",
        ));
    lines.push(Line::from(Span::styled(
        format!(" {desc}"),
        Style::default().fg(theme.text_muted),
    )));

    let keys_hint = ui_text(
        " ↑↓ 移动 · ←→/Enter 修改 · Esc 关闭",
        " ↑↓ Move · ←→/Enter Change · Esc Close",
    );
    let mcp_hint = ui_text("按作用域写入 mcp.json", "Saves to scoped mcp.json");
    let effective_hint = if !filtering
        && tabs
            .get(active_tab.min(tabs.len().saturating_sub(1)))
            .copied()
            == Some("MCP")
    {
        mcp_hint
    } else {
        save_path_hint
    };
    let path_str = format!("{effective_hint} ");
    let avail = inner.width as usize;
    let footer_line = if display_width(keys_hint) + display_width(&path_str) + 2 <= avail {
        let gap = avail - display_width(keys_hint) - display_width(&path_str);
        Line::from(vec![
            Span::styled(keys_hint, Style::default().fg(theme.text_dim)),
            Span::raw(" ".repeat(gap)),
            Span::styled(path_str, Style::default().fg(theme.text_dim)),
        ])
    } else {
        Line::from(Span::styled(
            format!(" {effective_hint}"),
            Style::default().fg(theme.text_dim),
        ))
    };
    lines.push(footer_line);

    let rest = Rect::new(inner.x, inner.y + 1, inner.width, inner.height - 1);
    frame.render_widget(Paragraph::new(lines), rest);
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render_approval_modal(
    frame: &mut Frame<'_>,
    full_area: Rect,
    tool_name: &str,
    args_preview: &str,
    editing_reason: bool,
    deny_reason: &str,
    theme: &Theme,
    state: &mut OverlayGeometry,
) {
    let box_w = full_area.width.saturating_sub(6).clamp(40, 82);
    let box_h =
        if editing_reason { 11u16 } else { 10u16 }.min(full_area.height.saturating_sub(2).max(6));
    let rect = centered_rect(full_area, box_w, box_h);
    let inner = render_modal_frame(
        frame,
        rect,
        ui_text(
            " ⚠ 工具执行审批 (Approval Required) ",
            " Tool approval required ",
        ),
        theme.warning,
        theme.warning,
        theme,
        state,
    );

    let mut lines = vec![Line::from(vec![
        Span::styled(
            ui_text("工具：", "Tool: "),
            Style::default().fg(theme.text_muted),
        ),
        Span::styled(
            tool_name.to_string(),
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        ),
    ])];
    let preview = ui_format!("参数：{args_preview}", "Args: {args_preview}");
    let available = usize::from(inner.height.saturating_sub(3).max(1));
    let rows = preview
        .lines()
        .flat_map(|line| {
            crate::markdown::wrap_styled_spans_rich(
                vec![Span::styled(
                    line.to_owned(),
                    Style::default().fg(theme.text),
                )],
                None,
                None,
                usize::from(inner.width.max(1)),
            )
        })
        .take(available);
    lines.extend(rows.map(|r| r.line));
    lines.push(Line::default());

    if editing_reason {
        lines.push(Line::from(vec![
            Span::styled(
                ui_text(
                    "拒绝理由（Enter 提交 / Esc 返回）：",
                    "Reason (Enter: submit, Esc: back):",
                ),
                Style::default()
                    .fg(theme.warning)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!("{deny_reason}▏"), Style::default().fg(theme.text)),
        ]));
    } else {
        let buttons = [
            (
                ui_text(" [y / Enter] 允许本次 ", " [y/Enter] Allow once "),
                theme.success,
            ),
            (ui_text(" [a] 始终允许 ", " [a] Always "), theme.info),
            (ui_text(" [r] 拒绝附理由 ", " [r] Reason "), theme.warning),
            (ui_text(" [n/Esc] 拒绝 ", " [n/Esc] Deny "), theme.error),
        ];
        let mut btn_spans = Vec::with_capacity(buttons.len() * 2);
        for (idx, &(label, color)) in buttons.iter().enumerate() {
            if idx > 0 {
                btn_spans.push(Span::raw(" "));
            }
            btn_spans.push(Span::styled(
                label,
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            ));
        }
        lines.push(Line::from(btn_spans));
        if lines.len() <= usize::from(inner.height) {
            let row = inner.y + lines.len() as u16 - 1;
            let mut x_cursor = inner.x;
            let max_end = inner.x + inner.width;
            for (idx, &(label, _)) in buttons.iter().enumerate() {
                let w = display_width(label) as u16;
                if x_cursor < max_end {
                    let clipped_w = w.min(max_end - x_cursor);
                    if clipped_w > 0 {
                        state
                            .item_rects
                            .push((idx, Rect::new(x_cursor, row, clipped_w, 1)));
                    }
                }
                x_cursor = x_cursor.saturating_add(w + 1);
            }
        }
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render_provider_switch_modal(
    frame: &mut Frame<'_>,
    full_area: Rect,
    from_provider: &str,
    to_provider: &str,
    target_model: &str,
    estimated_tokens: u64,
    theme: &Theme,
    state: &mut OverlayGeometry,
) {
    let box_w = full_area.width.saturating_sub(6).clamp(50, 86);
    let box_h = 11u16.min(full_area.height.saturating_sub(2).max(7));
    let rect = centered_rect(full_area, box_w, box_h);
    let inner = render_modal_frame(
        frame,
        rect,
        ui_text(
            " ⚠ 跨提供方冷启动确认 (Provider Switch) ",
            " Provider switch cold start ",
        ),
        theme.warning,
        theme.warning,
        theme,
        state,
    );

    let tok_label = format_compact_tokens(estimated_tokens);
    let target_route = if target_model.is_empty() {
        to_provider.to_string()
    } else {
        format!("{to_provider}/{target_model}")
    };
    let buttons = [
        (
            ui_text(
                " [h / Enter] 本地机械压缩后继续 ",
                " [h/Enter] Local compact (no LLM) ",
            ),
            theme.success,
        ),
        (
            ui_text(" [k] 保留完整上下文继续 ", " [k] Keep full context "),
            theme.warning,
        ),
        (ui_text(" [Esc] 取消 ", " [Esc] Cancel "), theme.text_muted),
    ];
    let mut btn_spans = Vec::with_capacity(buttons.len() * 2);
    for (idx, &(label, color)) in buttons.iter().enumerate() {
        if idx > 0 {
            btn_spans.push(Span::raw(" "));
        }
        btn_spans.push(Span::styled(
            label,
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ));
    }

    let lines = vec![
        Line::from(vec![
            Span::styled(
                ui_text("路由切换：", "Route: "),
                Style::default().fg(theme.text_muted),
            ),
            Span::styled(
                format!("{from_provider} → {target_route}"),
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(Span::styled(
            ui_format!(
                "当前上下文约 ~{tok_label} tokens，切到 {to_provider} 首跳将无缓存全量重算。",
                "Context is ~{tok_label} tokens; first request to {to_provider} will cold-start uncached."
            ),
            Style::default().fg(theme.text),
        )),
        Line::from(Span::styled(
            ui_text(
                "本地机械压缩不调用 LLM（零额外费用），仅保留结构化摘要与近期输入。",
                "Local mechanical compact uses no LLM call (zero extra cost), keeping structured digest and recent inputs.",
            ),
            Style::default().fg(theme.text_muted),
        )),
        Line::default(),
        Line::from(btn_spans),
    ];

    if inner.height >= 5 {
        let row = inner.y + 4;
        let mut x_cursor = inner.x;
        let max_end = inner.x + inner.width;
        for (idx, &(label, _)) in buttons.iter().enumerate() {
            let w = display_width(label) as u16;
            if x_cursor < max_end {
                let clipped_w = w.min(max_end - x_cursor);
                if clipped_w > 0 {
                    state
                        .item_rects
                        .push((idx, Rect::new(x_cursor, row, clipped_w, 1)));
                }
            }
            x_cursor = x_cursor.saturating_add(w + 1);
        }
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

fn format_compact_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{}k", (tokens + 500) / 1_000)
    } else {
        tokens.to_string()
    }
}
