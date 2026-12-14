//! 自定义模态浮层渲染：设置中心、工具执行审批弹窗与快捷键帮助面板。

use mizar_client_core::{ui_format, ui_text};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use super::list::filter_setting_indices;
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
    selected: usize,
    save_path_hint: &str,
    theme: &Theme,
    state: &mut OverlayGeometry,
) {
    let filtered = filter_setting_indices(items, query);
    let box_w = full_area.width.saturating_sub(4).clamp(44, 86);
    let box_h = full_area.height.saturating_sub(4).clamp(11, 22);
    let rect = centered_rect(full_area, box_w, box_h);

    let title = if query.is_empty() {
        ui_text(
            " ⚙ 设置中心 (/settings · ↑↓ 移动 · ←/→/Enter 切换 · Esc 关闭) ",
            " Settings (Up/Down: move, Left/Right/Enter: change, Esc: close) ",
        )
        .to_string()
    } else {
        ui_format!(
            " ⚙ 设置中心 [过滤: {query}] (Esc 清空过滤) ",
            " Settings [filter: {query}] (Esc: clear) "
        )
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

    if inner.height < 4 || inner.width < 16 {
        return;
    }

    // 底部预留 3 行（分割线 + 当前项说明 + 保存路径提示）
    let list_h = (inner.height as usize).saturating_sub(3).max(1);
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(inner.height as usize);

    if filtered.is_empty() {
        lines.push(Line::from(Span::styled(
            ui_text("  (没有匹配的配置项)", "  (No matching settings)"),
            Style::default().fg(theme.text_dim),
        )));
    } else {
        let (sel, start, end) = list_window(filtered.len(), selected, list_h);
        for (offset, &item_idx) in filtered[start..end].iter().enumerate() {
            let abs = start + offset;
            let is_sel = abs == sel;
            let item = &items[item_idx];
            let row_rect = Rect::new(inner.x, inner.y + offset as u16, inner.width, 1);
            state.item_rects.push((abs, row_rect));

            let bg = if is_sel {
                theme.card_bg_alt
            } else {
                theme.panel_bg
            };
            let ptr = if is_sel { "▸ " } else { "  " };
            let cat_tag = format!("[{}] ", item.category);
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

            let left_w = 2 + display_width(&cat_tag) + display_width(&item.label);
            let right_w = display_width(&val_str) + 1;
            let pad = (inner.width as usize)
                .saturating_sub(left_w + right_w)
                .max(2);

            lines.push(Line::from(vec![
                Span::styled(
                    ptr,
                    Style::default()
                        .fg(if is_sel { theme.accent } else { theme.text_dim })
                        .bg(bg),
                ),
                Span::styled(cat_tag, Style::default().fg(theme.info).bg(bg)),
                Span::styled(
                    item.label.clone(),
                    Style::default()
                        .fg(if is_sel { theme.accent } else { theme.text })
                        .bg(bg)
                        .add_modifier(if is_sel {
                            Modifier::BOLD
                        } else {
                            Modifier::empty()
                        }),
                ),
                Span::styled(" ".repeat(pad), Style::default().bg(bg)),
                Span::styled(val_str, val_style),
                Span::styled(" ", Style::default().bg(bg)),
            ]));
        }
    }
    while lines.len() < list_h {
        lines.push(Line::default());
    }

    lines.push(Line::from(Span::styled(
        "─".repeat(inner.width as usize),
        Style::default().fg(theme.border),
    )));
    let desc = filtered
        .get(selected.min(filtered.len().saturating_sub(1)))
        .map(|&idx| items[idx].description.as_str())
        .unwrap_or(ui_text(
            "输入关键词快速搜索配置项",
            "Type to filter settings",
        ));
    lines.push(Line::from(Span::styled(
        format!(" {desc}"),
        Style::default().fg(theme.text_muted),
    )));
    lines.push(Line::from(Span::styled(
        ui_format!(
            " 自动即时生效并保存至: {save_path_hint}",
            " Saved automatically to: {save_path_hint}"
        ),
        Style::default().fg(theme.text_dim),
    )));

    frame.render_widget(Paragraph::new(lines), inner);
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

    let mut lines = vec![
        Line::from(vec![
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
        ]),
        Line::from(Span::styled(
            ui_format!("参数：{args_preview}", "Args: {args_preview}"),
            Style::default().fg(theme.text),
        )),
        Line::default(),
    ];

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
        if inner.height >= 4 {
            let row = inner.y + 3;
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

static HELP_ITEMS: std::sync::LazyLock<[(&str, &str); 24]> = std::sync::LazyLock::new(|| {
    [
        (
            ui_text("Enter (空闲 / 运行中)", "Enter (idle / busy)"),
            ui_text(
                "空闲直接发送（草稿空时发队首）；运行中自动加入 Follow-up 队列",
                "Send draft or first queued message; queue when busy",
            ),
        ),
        (
            ui_text("↑ / ⏎ / Del · 队列选择器", "Up / Enter / Del"),
            ui_text(
                "草稿空时 ↑ 打开队列：⏎ 撤回编辑 · Ctrl+⏎ 立即发送 · Del 丢弃 · Esc 关闭",
                "Empty draft: Up opens queue, Enter edits, Ctrl+Enter sends, Del drops",
            ),
        ),
        (
            "Alt+↑",
            ui_text(
                "直接把最后一条排队消息撤回输入框编辑（草稿非空则与之交换）",
                "Recall last queued message or swap with draft",
            ),
        ),
        (
            "!cmd / !!cmd",
            ui_text(
                "直接执行本地 Bash 命令（! 载入上下文 / !! 仅本地不入上下文）",
                "Run Bash (! in context, !! local only)",
            ),
        ),
        (
            "Ctrl+Enter",
            ui_text(
                "立即发送（运行中打断当前回合并立即插队发送）",
                "Interrupt and send now",
            ),
        ),
        (
            "Shift+Enter / Ctrl+J",
            ui_text(
                "插入换行；粘贴超长文本自动折叠为原子块",
                "New line; long pastes collapse into blocks",
            ),
        ),
        (
            "Tab",
            ui_text(
                "循环切换思考等级（补全浮层内为补全选中项）",
                "Cycle reasoning effort or complete selection",
            ),
        ),
        (
            "Ctrl+L",
            ui_text(
                "打开交互式模型选择器（等同 /model）",
                "Choose a model (/model)",
            ),
        ),
        (
            "Esc",
            ui_text(
                "取消选区或浮层 -> 暂停当前生成 -> 清空输入",
                "Dismiss selection or menu, stop generation, clear input",
            ),
        ),
        (
            "Ctrl+C / Ctrl+D",
            ui_text(
                "Ctrl+C 复制选区/关弹窗/清空/中断/双击退出；Ctrl+D 空闲退出",
                "Copy, close, clear, interrupt, twice to exit; Ctrl+D exits when idle",
            ),
        ),
        (
            ui_text("鼠标划词 / 双击 / 三击", "Mouse selection"),
            ui_text(
                "应用级分栏选区（自动拼接软换行），松手自动复制；F2 切换鼠标追踪",
                "Release to copy; F2 toggles mouse capture",
            ),
        ),
        (
            "Ctrl+B / Ctrl+O",
            ui_text(
                "Ctrl+B 开关侧栏；Ctrl+O 展开/折叠思考过程（工具详情在 /settings 中开启）",
                "Toggle side panel / reasoning (tool details in /settings)",
            ),
        ),
        (
            "Ctrl+T / /trace",
            ui_text(
                "打开全屏三泳道轨迹分析器（WaveBand + Timeline + Hotspots）",
                "Open trace profiler (timeline and hotspots)",
            ),
        ),
        (
            "Ctrl+V",
            ui_text(
                "粘贴剪贴板图片、文件路径或文本（SSH 下支持 OSC 5522）",
                "Paste images, paths or text (OSC 5522 over SSH)",
            ),
        ),
        (
            "Ctrl+G / Ctrl+E",
            ui_text(
                "Ctrl+G 调用 $EDITOR 编辑草稿；Ctrl+E 展开折叠粘贴块",
                "Edit draft in $EDITOR / expand pasted text",
            ),
        ),
        (
            "Ctrl+R / Ctrl+Z / Ctrl+Y",
            ui_text(
                "历史模糊搜索 / 词级撤销 / KillRing 粘回",
                "Search history / undo / yank",
            ),
        ),
        (
            "Ctrl+W / Ctrl+K / Alt+←→",
            ui_text(
                "向前删词 / 删到行尾 / 按词左右跳转",
                "Delete word / delete to end / move by word",
            ),
        ),
        (
            "PgUp/PgDn / Ctrl+Home/End",
            ui_text(
                "对话区按页上下翻滚 / 跳到对话顶部与底部",
                "Scroll by page / jump to start or end",
            ),
        ),
        (
            "/settings /compact",
            ui_text(
                "打开交互式设置面板（即时生效并持久化）/ 手动压缩上下文",
                "Change settings / compact context",
            ),
        ),
        (
            "/jobs",
            ui_text(
                "查看后台任务、日志或停止任务",
                "Inspect logs or stop background jobs",
            ),
        ),
        (
            "/session /stats",
            ui_text(
                "查看当前会话完整 ID、存储与事件账目 / 会话运行统计",
                "Show session info / statistics",
            ),
        ),
        (
            "/tree /skills",
            ui_text(
                "会话分支树回溯 / 交互技能选择",
                "Browse forks / select skill",
            ),
        ),
        (
            "/model /effort /theme",
            ui_text(
                "交互切换模型、思考深度与 Oklab 自适应主题",
                "Switch model, effort or theme",
            ),
        ),
        (
            "/approval [auto|ask]",
            ui_text(
                "开启或关闭工具调用交互式审批确认弹窗（支持拒绝附理由）",
                "Toggle tool approval with optional rejection reason",
            ),
        ),
    ]
});

pub(super) fn render_help_modal(
    frame: &mut Frame<'_>,
    full_area: Rect,
    scroll: usize,
    theme: &Theme,
    state: &mut OverlayGeometry,
) {
    let box_w = full_area.width.saturating_sub(6).clamp(40, 80);
    let box_h = full_area.height.saturating_sub(4).clamp(10, 22);
    let rect = centered_rect(full_area, box_w, box_h);
    let inner = render_modal_frame(
        frame,
        rect,
        ui_text(
            " Mizar 快捷键与命令指南 (Esc 关闭) ",
            " Mizar shortcuts and commands (Esc: close) ",
        ),
        theme.accent,
        theme.border_focus,
        theme,
        state,
    );

    let cap = inner.height as usize;
    let start = scroll.min(HELP_ITEMS.len().saturating_sub(cap));
    let end = (start + cap).min(HELP_ITEMS.len());
    let lines: Vec<Line<'static>> = HELP_ITEMS[start..end]
        .iter()
        .map(|(k, v)| {
            Line::from(vec![
                Span::styled(
                    format!("{k:<24}"),
                    Style::default()
                        .fg(theme.accent)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled((*v).to_string(), Style::default().fg(theme.text)),
            ])
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), inner);
}
