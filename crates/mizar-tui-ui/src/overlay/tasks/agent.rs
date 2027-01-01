use super::TaskRow;
use crate::{
    editor::display_width,
    emphasis::EmphasisConfig,
    markdown::{render_markdown_rich, wrap_styled_spans_rich},
    theme::Theme,
};
use mizar_client_core::{
    single_line_text, tool_format::truncate_middle_display, truncate_display, ui_format, ui_text,
};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
};
use termina::event::KeyCode;

pub enum TaskDetail {
    Schedule(String),
    Agent {
        task: String,
        model: String,
        workspace: String,
        entries: Vec<AgentEntry>,
    },
}

pub enum AgentEntry {
    Omitted {
        count: usize,
        failures: usize,
    },
    Prompt(String),
    Message(String),
    Reply(String),
    Preview(String),
    Tool {
        name: String,
        target: String,
        duration_ms: Option<u64>,
        failed: bool,
        error: String,
    },
}

#[derive(Default)]
pub(super) struct AgentView {
    info: bool,
    expanded: bool,
    paused: bool,
    scroll: usize,
    max: usize,
    running: bool,
}

impl AgentView {
    pub(super) fn navigate(&mut self, delta: isize) {
        self.scroll = self.scroll.saturating_add_signed(delta).min(self.max);
        self.paused = self.scroll < self.max;
    }

    pub(super) fn key(&mut self, key: KeyCode) -> bool {
        match key {
            KeyCode::Home => self.navigate(isize::MIN),
            KeyCode::End => self.navigate(isize::MAX),
            KeyCode::Char('d' | 'D') => {
                self.info = !self.info;
                self.scroll = 0;
                self.paused = false;
            }
            KeyCode::Enter | KeyCode::Escape if self.info => {
                self.info = false;
                self.paused = false;
                self.scroll = 0;
            }
            KeyCode::Enter => {
                self.expanded = !self.expanded;
                self.scroll = 0;
                self.paused = self.expanded;
            }
            _ => return false,
        }
        true
    }

    pub(super) fn hint(&self, width: u16) -> String {
        if width < 46 {
            return "↑↓ ⏎ D Esc".into();
        }
        if width < 78 {
            return ui_text("↑↓ · ⏎ 记录 · D 任务 · Esc", "↑↓ · ⏎ Log · D Task · Esc").into();
        }
        let mut hint = ui_text("↑↓ 滚动", "↑↓ Scroll").to_owned();
        if self.paused && self.running && !self.info {
            hint.push_str(ui_text(" · End 跟随", " · End Follow"));
        }
        if !self.info {
            hint.push_str(if self.expanded {
                ui_text(" · ⏎ 收起", " · ⏎ Collapse")
            } else {
                ui_text(" · ⏎ 展开", " · ⏎ Expand")
            });
        }
        hint.push_str(if self.info {
            ui_text(" · D 返回", " · D Back")
        } else {
            ui_text(" · D 任务", " · D Task")
        });
        hint.push_str(ui_text(" · Esc 返回", " · Esc Back"));
        hint
    }

    fn timeline(
        &self,
        row: &TaskRow,
        entries: &[AgentEntry],
        theme: &Theme,
        width: usize,
    ) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        let muted = Style::default().fg(theme.text_muted);
        let bold = Style::default().fg(theme.text).add_modifier(Modifier::BOLD);
        let mut count = 0;
        let mut failures = 0;
        for entry in entries {
            if let AgentEntry::Tool { failed, .. } = entry {
                count += 1;
                failures += usize::from(*failed);
            } else if let AgentEntry::Omitted {
                count: n,
                failures: f,
            } = entry
            {
                count += n;
                failures += f;
            }
        }
        let folded =
            !row.active && !self.expanded && matches!(entries.last(), Some(AgentEntry::Reply(_)));
        if count > 0 {
            let arrow = if folded { "▸" } else { "▾" };
            let mut section = vec![Span::styled(
                ui_format!(
                    "{arrow} 执行记录 · {count} 次操作",
                    "{arrow} Activity · {count} operations"
                ),
                muted,
            )];
            if failures > 0 {
                section.push(Span::styled(
                    ui_format!(" · {failures} 次失败", " · {failures} failed"),
                    Style::default().fg(theme.warning),
                ));
            }
            lines.push(Line::from(section));
        }
        let visible = if folded {
            &entries[entries.len() - 1..]
        } else {
            entries
        };
        let emphasis = EmphasisConfig::default();
        for (i, entry) in visible.iter().enumerate() {
            let last = i + 1 == visible.len();
            match entry {
                AgentEntry::Prompt(text) => {
                    lines.push(Line::default());
                    plain(&mut lines, &format!("❯ {text}"), theme.accent, width);
                }
                AgentEntry::Reply(text) | AgentEntry::Message(text) => {
                    if !lines.is_empty() {
                        lines.push(Line::default());
                    }
                    if matches!(entry, AgentEntry::Reply(_)) {
                        let label = if row.failed && last {
                            ui_text("失败原因", "Failure")
                        } else {
                            ui_text("回复", "Reply")
                        };
                        lines.push(Line::styled(label, bold));
                    }
                    lines.extend(
                        render_markdown_rich(text, width, theme, &emphasis)
                            .into_iter()
                            .map(|l| l.line),
                    );
                }
                AgentEntry::Omitted { count, failures } => plain(
                    &mut lines,
                    &ui_format!(
                        "… 省略 {count} 次操作，其中 {failures} 次失败",
                        "… {count} operations omitted, {failures} failed"
                    ),
                    theme.text_muted,
                    width,
                ),
                AgentEntry::Preview(text) => plain(&mut lines, text, theme.text_muted, width),
                AgentEntry::Tool {
                    name,
                    target,
                    duration_ms,
                    failed,
                    error,
                } => {
                    let (mark, color) = if *failed {
                        ("✗", theme.error)
                    } else if duration_ms.is_some() {
                        ("✓", theme.success)
                    } else if row.active {
                        ("⠿", theme.accent)
                    } else {
                        ("■", theme.warning)
                    };
                    let time = match duration_ms {
                        Some(ms) if *ms >= 1000 => format!("{:.1}s", *ms as f64 / 1000.),
                        Some(ms) => format!("{ms}ms"),
                        None => String::new(),
                    };
                    let space = width.saturating_sub(display_width(name) + time.len() + 5);
                    let label = truncate_middle_display(target, space);
                    let gap = space.saturating_sub(display_width(&label)) + 1;
                    lines.push(Line::from(vec![
                        Span::styled(format!("{mark} "), Style::default().fg(color)),
                        Span::styled(format!("{name}  "), muted),
                        Span::raw(label),
                        Span::styled(format!("{}{time}", " ".repeat(gap)), muted),
                    ]));
                    if self.expanded && display_width(target) > space {
                        plain(&mut lines, target, theme.text_muted, width);
                    }
                    if !error.is_empty() {
                        if self.expanded {
                            plain(&mut lines, &format!("  └ {error}"), theme.error, width);
                        } else {
                            lines.push(Line::styled(
                                truncate_middle_display(
                                    &format!("  └ {}", single_line_text(error)),
                                    width,
                                ),
                                Style::default().fg(theme.error),
                            ));
                        }
                    }
                }
            }
        }
        lines
    }

    pub(super) fn render(
        &mut self,
        frame: &mut Frame<'_>,
        body: Rect,
        row: &TaskRow,
        theme: &Theme,
    ) {
        let TaskDetail::Agent {
            task,
            model,
            workspace,
            entries,
        } = &row.detail
        else {
            return;
        };
        let width = body.width as usize;
        let muted = Style::default().fg(theme.text_muted);
        let bold = Style::default().fg(theme.text).add_modifier(Modifier::BOLD);
        let color = if row.failed {
            theme.error
        } else if row.active {
            theme.accent
        } else if matches!(entries.last(), Some(AgentEntry::Reply(_))) && row.can_send {
            theme.success
        } else {
            theme.text_muted
        };
        let mut header = vec![Span::styled(row.status.clone(), Style::default().fg(color))];
        let short_model = model.rsplit('/').next().unwrap_or_default();
        if !short_model.is_empty()
            && display_width(&row.status) + display_width(short_model) + 3 <= width
        {
            header.push(Span::styled(format!(" · {short_model}"), muted));
        }
        let mut top = vec![Line::from(header)];
        if body.height >= 4 && !self.info {
            top.insert(0, Line::styled(truncate_display(&row.title, width), bold));
        }
        if body.height >= 7 {
            top.push(Line::default());
        }
        let height = top.len() as u16;
        frame.render_widget(Paragraph::new(top), body);
        let area = Rect::new(
            body.x,
            body.y + height,
            body.width,
            body.height.saturating_sub(height),
        );
        if area.is_empty() {
            return;
        }
        if self.running != row.active && !self.info {
            if self.running && self.paused {
                self.expanded = true;
            } else {
                self.scroll = 0;
                self.paused = false;
                self.expanded = false;
            }
        }
        self.running = row.active;
        let mut lines = Vec::new();
        if self.info {
            lines.push(Line::styled(ui_text("任务描述", "Task"), bold));
            plain(&mut lines, task, theme.text, width);
            lines.push(Line::default());
            plain(&mut lines, model, theme.text_muted, width);
            plain(&mut lines, &row.id, theme.text_muted, width);
            plain(&mut lines, workspace, theme.text_muted, width);
        } else if entries.is_empty() {
            let text = if row.active {
                ui_text("等待子代理响应…", "Waiting for agent…")
            } else {
                ui_text("本次会话没有执行记录", "No activity in this session")
            };
            lines.push(Line::styled(text, muted));
        } else {
            lines = self.timeline(row, entries, theme, width);
        }
        self.max = lines.len().saturating_sub(area.height as usize);
        self.scroll = if row.active && !self.info && !self.paused {
            self.max
        } else {
            self.scroll.min(self.max)
        };
        frame.render_widget(
            Paragraph::new(
                lines
                    .into_iter()
                    .skip(self.scroll)
                    .take(area.height as usize)
                    .collect::<Vec<_>>(),
            )
            .style(Style::default().fg(theme.text)),
            area,
        );
    }
}

fn plain(lines: &mut Vec<Line<'static>>, text: &str, color: Color, width: usize) {
    for part in text.lines() {
        let span = Span::styled(part.to_owned(), Style::default().fg(color));
        lines.extend(
            wrap_styled_spans_rich(vec![span], None, None, width)
                .into_iter()
                .map(|l| l.line),
        );
    }
}
