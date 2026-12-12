//! 自定义模态浮层渲染：设置中心、工具执行审批弹窗与快捷键帮助面板。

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
        " ⚙ 设置中心 (/settings · ↑↓ 移动 · ←/→/Enter 切换 · Esc 关闭) ".to_string()
    } else {
        format!(" ⚙ 设置中心 [过滤: {query}] (Esc 清空过滤) ")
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
            "  (没有匹配的配置项)",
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
        .unwrap_or("输入关键词快速搜索配置项");
    lines.push(Line::from(Span::styled(
        format!(" {desc}"),
        Style::default().fg(theme.text_muted),
    )));
    lines.push(Line::from(Span::styled(
        format!(" 自动即时生效并保存至: {save_path_hint}"),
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
        " ⚠ 工具执行审批 (Approval Required) ",
        theme.warning,
        theme.warning,
        theme,
        state,
    );

    let mut lines = vec![
        Line::from(vec![
            Span::styled("工具：", Style::default().fg(theme.text_muted)),
            Span::styled(
                tool_name.to_string(),
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(Span::styled(
            format!("参数：{args_preview}"),
            Style::default().fg(theme.text),
        )),
        Line::default(),
    ];

    if editing_reason {
        lines.push(Line::from(vec![
            Span::styled(
                "拒绝理由（Enter 提交 / Esc 返回）：",
                Style::default()
                    .fg(theme.warning)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!("{deny_reason}▏"), Style::default().fg(theme.text)),
        ]));
    } else {
        let buttons = [
            (" [y / Enter] 允许本次 ", theme.success),
            (" [a] 始终允许 ", theme.info),
            (" [r] 拒绝附理由 ", theme.warning),
            (" [n/Esc] 拒绝 ", theme.error),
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

const HELP_ITEMS: &[(&str, &str)] = &[
    (
        "Enter (空闲 / 运行中)",
        "空闲直接发送（草稿空时发队首）；运行中自动加入 Follow-up 队列",
    ),
    (
        "↑ / ⏎ / Del · 队列选择器",
        "草稿空时 ↑ 打开队列：⏎ 撤回编辑 · Ctrl+⏎ 立即发送 · Del 丢弃 · Esc 关闭",
    ),
    (
        "Alt+↑",
        "直接把最后一条排队消息撤回输入框编辑（草稿非空则与之交换）",
    ),
    (
        "!cmd / !!cmd",
        "直接执行本地 Bash 命令（! 载入上下文 / !! 仅本地不入上下文）",
    ),
    ("Ctrl+Enter", "立即发送（运行中打断当前回合并立即插队发送）"),
    (
        "Shift+Enter / Ctrl+J",
        "插入换行；粘贴超长文本自动折叠为原子块",
    ),
    ("Tab", "循环切换思考等级（补全浮层内为补全选中项）"),
    ("Ctrl+L", "打开交互式模型选择器（等同 /model）"),
    ("Esc", "取消选区或浮层 -> 暂停当前生成 -> 清空输入"),
    (
        "Ctrl+C / Ctrl+D",
        "Ctrl+C 复制选区/关弹窗/清空/中断/双击退出；Ctrl+D 空闲退出",
    ),
    (
        "鼠标划词 / 双击 / 三击",
        "应用级分栏选区（自动拼接软换行），松手自动复制；F2 切换鼠标追踪",
    ),
    ("F3", "Fullscreen ↔ Inline 视图热切"),
    (
        "Ctrl+B / Ctrl+O",
        "Ctrl+B 开关侧栏；Ctrl+O 展开/折叠思考过程（工具详情在 /settings 中开启）",
    ),
    (
        "Ctrl+T / /trace",
        "打开全屏三泳道轨迹分析器（WaveBand + Timeline + Hotspots）",
    ),
    (
        "Ctrl+V",
        "粘贴剪贴板图片、文件路径或文本（SSH 下支持 OSC 5522）",
    ),
    (
        "Ctrl+G / Ctrl+E",
        "Ctrl+G 调用 $EDITOR 编辑草稿；Ctrl+E 展开折叠粘贴块",
    ),
    (
        "Ctrl+R / Ctrl+Z / Ctrl+Y",
        "历史模糊搜索 / 词级撤销 / KillRing 粘回",
    ),
    (
        "Ctrl+W / Ctrl+K / Alt+←→",
        "向前删词 / 删到行尾 / 按词左右跳转",
    ),
    (
        "PgUp/PgDn / Ctrl+Home/End",
        "对话区按页上下翻滚 / 跳到对话顶部与底部",
    ),
    (
        "/settings /compact",
        "打开交互式设置面板（即时生效并持久化）/ 手动压缩上下文",
    ),
    (
        "/session /stats",
        "查看当前会话完整 ID、存储与事件账目 / 会话运行统计",
    ),
    (
        "/tree /skills /view",
        "会话分支树回溯 / 交互技能选择 / Fullscreen↔Inline 视图热切",
    ),
    (
        "/model /effort /theme",
        "交互切换模型、思考深度与 Oklab 自适应主题",
    ),
    (
        "/approval [auto|ask]",
        "开启或关闭工具调用交互式审批确认弹窗（支持拒绝附理由）",
    ),
];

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
        " Mizar 快捷键与命令指南 (Esc 关闭) ",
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
