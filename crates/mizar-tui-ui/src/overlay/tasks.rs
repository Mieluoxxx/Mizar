mod agent;
use agent::AgentView;
pub use agent::{AgentEntry, TaskDetail};

use super::{
    OverlayAction, OverlayGeometry,
    render::{centered_rect, list_window, render_modal_frame},
};
use crate::{
    editor::{TextInput, display_width},
    selection::rect_contains,
    theme::Theme,
};
use mizar_client_core::{truncate_display, ui_format, ui_text};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Wrap},
};
use termina::event::{KeyCode, KeyEvent, Modifiers, MouseButton, MouseEvent, MouseEventKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskKind {
    Agents,
    Schedule,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskCommand {
    Create(TaskKind, String),
    Send(String, String),
    Stop(TaskKind, String),
}
pub struct TaskRow {
    pub id: String,
    pub title: String,
    pub status: String,
    pub detail: TaskDetail,
    pub active: bool,
    pub failed: bool,
    pub can_send: bool,
}
#[derive(Default)]
pub struct TaskPanel {
    pub agents: Vec<TaskRow>,
    pub schedules: Vec<TaskRow>,
    selected: Option<String>,
    detail: bool,
    scroll: u16,
    agent: AgentView,
    confirm: bool,
    draft: Option<TextInput>,
    target: Option<String>,
    pub error: Option<String>,
}
impl TaskPanel {
    pub fn running(&self) -> usize {
        self.agents.iter().filter(|row| row.active).count()
    }
    pub fn reset(&mut self) {
        self.selected = None;
        self.detail = false;
        self.scroll = 0;
        self.agent = AgentView::default();
        self.confirm = false;
        self.draft = None;
        self.target = None;
        self.error = None;
    }
    pub fn paste(&mut self, text: &str) {
        if let Some(input) = &mut self.draft {
            input.insert_str(&text.replace(['\r', '\n'], " "));
        }
    }
    fn rows(&self, kind: TaskKind) -> &[TaskRow] {
        match kind {
            TaskKind::Agents => &self.agents,
            TaskKind::Schedule => &self.schedules,
        }
    }
    fn index(&self, kind: TaskKind) -> Option<usize> {
        let rows = self.rows(kind);
        match self.selected.as_ref() {
            Some(id) => rows.iter().position(|r| r.id == *id),
            None => (!rows.is_empty()).then_some(0),
        }
    }
    fn navigate(&mut self, kind: TaskKind, delta: isize) {
        if self.detail {
            if kind == TaskKind::Agents {
                self.agent.navigate(delta);
            } else {
                self.scroll = self.scroll.saturating_add_signed(delta as i16);
            }
            return;
        }
        let index = self
            .index(kind)
            .unwrap_or_default()
            .saturating_add_signed(delta)
            .min(self.rows(kind).len().saturating_sub(1));
        self.selected = self.rows(kind).get(index).map(|r| r.id.clone());
    }
    pub(super) fn key(&mut self, kind: TaskKind, key: KeyEvent) -> OverlayAction {
        self.error = None;
        if let Some(draft) = &mut self.draft {
            match key.code {
                KeyCode::Escape => {
                    self.draft = None;
                    self.target = None;
                }
                KeyCode::Enter => {
                    let text = draft.text().trim().to_owned();
                    if !text.is_empty() {
                        return OverlayAction::Task(match &self.target {
                            Some(id) => TaskCommand::Send(id.clone(), text),
                            None => TaskCommand::Create(kind, text),
                        });
                    }
                }
                KeyCode::Char(c)
                    if !key
                        .modifiers
                        .intersects(Modifiers::CONTROL | Modifiers::ALT) =>
                {
                    draft.insert_char(c)
                }
                KeyCode::Backspace => draft.backspace(),
                KeyCode::Delete => draft.delete(),
                KeyCode::Left => draft.move_left(),
                KeyCode::Right => draft.move_right(),
                KeyCode::Home => draft.move_home(),
                KeyCode::End => draft.move_end(),
                _ => {}
            }
            return OverlayAction::None;
        }
        let index = self.index(kind);
        if self.confirm {
            self.confirm = false;
            if matches!(key.code, KeyCode::Char('y' | 'Y'))
                && let Some(i) = index
            {
                return OverlayAction::Task(TaskCommand::Stop(kind, self.rows(kind)[i].id.clone()));
            }
            return OverlayAction::None;
        }
        if self.detail
            && kind == TaskKind::Agents
            && !(key.code == KeyCode::Enter && key.modifiers.contains(Modifiers::CONTROL))
            && self.agent.key(key.code)
        {
            return OverlayAction::None;
        }
        match key.code {
            KeyCode::Escape if self.detail => {
                self.detail = false;
                self.scroll = 0;
            }
            KeyCode::Escape | KeyCode::Char('q') => return OverlayAction::Close,
            KeyCode::Up => self.navigate(kind, -1),
            KeyCode::Down => self.navigate(kind, 1),
            KeyCode::PageUp => self.navigate(kind, -8),
            KeyCode::PageDown => self.navigate(kind, 8),
            KeyCode::Char('n' | 'N') => {
                self.target = None;
                self.draft = Some(TextInput::new());
            }
            _ => {
                if let Some(i) = index {
                    let row = &self.rows(kind)[i];
                    let id = row.id.clone();
                    match key.code {
                        KeyCode::Char('k' | 'K') if row.active => self.confirm = true,
                        KeyCode::Enter
                            if key.modifiers.contains(Modifiers::CONTROL) && row.can_send =>
                        {
                            self.target = Some(id.clone());
                            self.draft = Some(TextInput::new());
                        }
                        KeyCode::Char('m' | 'M') if row.can_send => {
                            self.target = Some(id.clone());
                            self.draft = Some(TextInput::new());
                        }
                        KeyCode::Enter => {
                            self.detail = true;
                            self.agent = AgentView::default();
                            self.scroll = 0;
                        }
                        _ => {}
                    }
                    self.selected = Some(id);
                }
            }
        }
        OverlayAction::None
    }
    pub(super) fn mouse(
        &mut self,
        kind: TaskKind,
        event: MouseEvent,
        geo: &OverlayGeometry,
    ) -> OverlayAction {
        if self.draft.is_none() && !self.confirm {
            match event.kind {
                MouseEventKind::ScrollUp => self.navigate(kind, -2),
                MouseEventKind::ScrollDown => self.navigate(kind, 2),
                MouseEventKind::Down(MouseButton::Left) if !self.detail => {
                    if let Some((i, _)) = geo
                        .item_rects
                        .iter()
                        .find(|(_, r)| rect_contains(*r, event.column, event.row))
                    {
                        self.selected = self.rows(kind).get(*i).map(|r| r.id.clone());
                        self.detail = true;
                        self.agent = AgentView::default();
                        self.scroll = 0;
                    }
                }
                _ => {}
            }
        }
        OverlayAction::None
    }
    pub(super) fn render(
        &mut self,
        kind: TaskKind,
        frame: &mut Frame<'_>,
        area: Rect,
        theme: &Theme,
        geo: &mut OverlayGeometry,
    ) {
        let agents = kind == TaskKind::Agents;
        let title = if agents {
            ui_text(" 子代理 ", " Agents ")
        } else {
            ui_text(" 定时提醒 · 退出后失效 ", " Schedule · Until exit ")
        };
        let index = self.index(kind);
        if index.is_none() && self.selected.is_some() {
            if self.target.is_some() {
                self.target = None;
                self.draft = None;
                self.error = Some(ui_text("目标子代理已不可用", "Agent unavailable").into());
            }
            self.selected = None;
            self.detail = false;
            self.confirm = false;
        }
        let h = if self.detail {
            area.height.saturating_sub(4)
        } else {
            (self.rows(kind).len().clamp(3, 13) as u16) + 6
        };
        let rect = centered_rect(
            area,
            area.width.saturating_sub(4).min(102),
            h.min(area.height),
        );
        if agents && self.detail {
            frame
                .buffer_mut()
                .set_style(area, Style::default().fg(theme.text_dim));
        }
        let inner = render_modal_frame(
            frame,
            rect,
            title,
            theme.accent,
            theme.border_focus,
            theme,
            geo,
        );
        if inner.width < 5 || inner.height < 4 {
            return;
        }
        let width = inner.width - 2;
        let body = Rect::new(inner.x + 1, inner.y + 1, width, inner.height - 3);
        let footer = Rect::new(body.x, inner.bottom() - 1, width, 1);
        let row = index.map(|i| {
            if agents {
                &self.agents[i]
            } else {
                &self.schedules[i]
            }
        });
        let mut hint = if width < 62 && !self.detail {
            ui_text("N 新建 · ⏎ 查看 · Esc 关闭", "N New · ⏎ Open · Esc Close").to_owned()
        } else if self.detail && agents {
            self.agent.hint(width)
        } else if self.detail {
            ui_text("↑↓ 滚动 · Esc 返回", "↑↓ Scroll · Esc Back").to_string()
        } else {
            ui_text(
                "N 新建 · ↑↓ 选择 · Enter 详情 · Esc 关闭",
                "N New · ↑↓ Select · Enter Details · Esc Close",
            )
            .to_string()
        };
        if row.is_some_and(|r| r.active) {
            hint.push_str(ui_text(" · K 停止", " · K Stop"));
        }
        if row.is_some_and(|r| r.can_send) {
            hint.push_str(ui_text(" · M 发消息", " · M Message"));
        }
        if let Some(draft) = &self.draft {
            let label = if self.target.is_some() {
                ui_format!(
                    "发送给 {}",
                    "Send to {}",
                    row.map_or("", |r| r.title.as_str())
                )
            } else if agents {
                ui_text(
                    "新子代理 · [--mode=edit] [--workspace=worktree] 任务",
                    "New agent · [--mode=edit] [--workspace=worktree] task",
                )
                .to_owned()
            } else {
                ui_text(
                    "新提醒 · 5m 检查编译结果  /  every 1h 汇总进度",
                    "New reminder · 5m Check build  /  every 1h Summarize progress",
                )
                .to_owned()
            };
            let buf = frame.buffer_mut();
            buf.set_stringn(
                body.x,
                body.y,
                label,
                width as usize,
                Style::default().fg(theme.accent),
            );
            let before = &draft.text()[..draft.cursor_byte()];
            let mut start = before.len();
            let mut used = 0;
            for (offset, c) in before.char_indices().rev() {
                used += unicode_width::UnicodeWidthChar::width(c).unwrap_or_default();
                if used >= usize::from(width - 1) {
                    break;
                }
                start = offset;
            }
            let text = &before[start..];
            let x = body.x + display_width(text) as u16;
            buf.set_stringn(
                body.x,
                body.y + 1,
                format!("{text}{}", &draft.text()[draft.cursor_byte()..]),
                width as usize,
                Style::default().fg(theme.text),
            );
            if let Some(cell) = buf.cell_mut((x, body.y + 1)) {
                cell.set_style(
                    Style::default()
                        .fg(theme.text)
                        .add_modifier(Modifier::REVERSED),
                );
            }
            frame.set_cursor_position((x, body.y + 1));
            hint = ui_text("Enter 确认 · Esc 取消", "Enter Submit · Esc Cancel").to_owned();
        } else if self.detail
            && agents
            && let Some(row) = row
        {
            self.agent.render(frame, body, row, theme);
        } else if self.detail
            && let Some(row) = row
            && let TaskDetail::Schedule(detail) = &row.detail
        {
            let mut text = TextInput::new();
            text.set_text_end(&format!("{}\n{}\n\n{}", row.title, row.status, detail));
            let layout = text.layout_cached(width);
            let max = layout
                .line_count()
                .saturating_sub(body.height as usize)
                .min(u16::MAX as usize) as u16;
            let scroll = self.scroll.min(max);
            for i in 0..body.height {
                if let Some(line) = layout.line(usize::from(i) + usize::from(scroll)) {
                    frame.buffer_mut().set_stringn(
                        body.x,
                        body.y + i,
                        line,
                        width as usize,
                        Style::default().fg(theme.text),
                    );
                }
            }
            self.scroll = scroll;
        } else if !self.rows(kind).is_empty() {
            let (sel, start, end) = list_window(
                self.rows(kind).len(),
                index.unwrap_or(0),
                body.height as usize,
            );
            for (off, i) in (start..end).enumerate() {
                let r = &self.rows(kind)[i];
                let active = i == sel;
                let rect = Rect::new(body.x, body.y + off as u16, width, 1);
                let meta = truncate_display(&r.status, width as usize * 3 / 5);
                let w = (width as usize).saturating_sub(display_width(&meta) + 4);
                let title = truncate_display(&r.title, w);
                let line = Line::from(vec![
                    Span::raw(if active { "❯ " } else { "  " }),
                    Span::raw(format!(
                        "{title}{}",
                        " ".repeat(w.saturating_sub(display_width(&title)) + 1)
                    )),
                    Span::styled(
                        meta,
                        Style::default().fg(if r.failed {
                            theme.error
                        } else if r.active {
                            theme.accent
                        } else {
                            theme.text_muted
                        }),
                    ),
                ]);
                frame.render_widget(
                    line.style(if active {
                        Style::default()
                            .fg(theme.text)
                            .bg(theme.selection_bg)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(theme.text_muted)
                    }),
                    rect,
                );
                geo.item_rects.push((i, rect));
            }
        } else {
            let empty = if agents {
                ui_text(
                    "暂无子代理。按 N 新建，或输入 /agents 任务",
                    "No agents. Press N or use /agents <task>",
                )
            } else {
                ui_text(
                    "暂无提醒。按 N 新建，或输入 /schedule 5m 内容",
                    "No reminders. Press N or use /schedule 5m <prompt>",
                )
            };
            frame.render_widget(
                Paragraph::new(empty)
                    .wrap(Wrap { trim: true })
                    .style(Style::default().fg(theme.text_muted)),
                body,
            );
        }
        if self.confirm {
            hint = ui_text("确认停止？ Y 确认 · N 取消", "Stop this task? Y Yes · N No").into();
        }
        let warning = self.confirm || self.error.is_some();
        frame.render_widget(
            Line::styled(
                self.error.as_deref().unwrap_or(&hint),
                Style::default().fg(if warning {
                    theme.warning
                } else {
                    theme.text_muted
                }),
            ),
            footer,
        );
    }
}
