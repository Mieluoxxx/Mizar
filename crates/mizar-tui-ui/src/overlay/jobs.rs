//! 当前会话任务列表和只读日志。选中项以 ID 固定，列表重排不会改变停止目标。
use super::{
    OverlayAction, OverlayGeometry,
    render::{centered_rect, list_window, render_modal_frame},
};
use crate::{
    editor::{display_width, truncate_right_display},
    markdown::selected_code,
    selection::{copy_to_clipboard, rect_contains},
    theme::Theme,
};
use mizar_client_core::{ui_format, ui_text};
use ratatui::{
    Frame,
    layout::Rect,
    style::Style,
    text::{Line, Span},
};
use std::ops::Range;
use termina::event::{KeyCode, MouseButton, MouseEvent, MouseEventKind};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub struct JobRow {
    pub id: String,
    pub label: String,
    pub status: &'static str,
    pub active: bool,
    pub can_stop: bool,
    pub failed: bool,
    pub seconds: u64,
    pub quiet: u64,
    pub exit: Option<i32>,
    pub incomplete: bool,
}
impl JobRow {
    pub const LOG_LIMIT: usize = 64 * 1024;
    fn short_id(&self) -> &str {
        let id = self.id.strip_prefix("job_").unwrap_or(&self.id);
        id.get(..6).unwrap_or(id)
    }
    fn summary(&self, wide: bool) -> String {
        let mut s = format!(
            "{}  {:02}:{:02}",
            self.status,
            self.seconds / 60,
            self.seconds % 60
        );
        if let Some(code) = self.exit {
            s.push_str(&format!("  exit {code}"));
        } else if wide && self.active {
            let quiet = self.quiet;
            s.push_str(&ui_format!("  {quiet}s 无输出", "  quiet {quiet}s"));
        }
        if self.incomplete {
            s.push_str(ui_text("  日志不完整", "  partial log"));
        }
        s
    }
}

#[derive(Default)]
pub struct JobsPanel {
    rows: Vec<JobRow>,
    selected: usize,
    log: Option<LogView>,
    confirming: bool,
    initialized: bool,
}
impl JobsPanel {
    pub fn running(&self) -> usize {
        self.rows.iter().filter(|r| r.active).count()
    }
    pub(crate) fn reset_view(&mut self) {
        self.selected = 0;
        self.confirming = false;
        self.log = None;
    }
    pub fn update(&mut self, mut rows: Vec<JobRow>) -> bool {
        rows.sort_by_key(|r| !r.active);
        let failed = self.initialized
            && rows
                .iter()
                .any(|r| r.failed && !self.rows.iter().any(|old| old.failed && r.id == old.id));
        self.initialized = true;
        if let Some(old) = self.rows.get(self.selected) {
            if let Some(idx) = rows.iter().position(|r| r.id == old.id) {
                self.selected = idx;
                self.confirming &= rows[idx].can_stop;
            } else {
                self.reset_view();
            }
        }
        self.rows = rows;
        failed
    }
    pub fn log_request(&self) -> Option<(&str, usize)> {
        let log = self.log.as_ref()?;
        log.follow
            .then_some((&self.rows.get(self.selected)?.id, log.offset))
    }
    pub fn append_log(&mut self, start: usize, end: usize, chunk: &str) {
        if let Some(log) = &mut self.log {
            log.append(start, end, chunk);
        }
    }
    pub(super) fn key(&mut self, code: KeyCode) -> OverlayAction {
        use KeyCode::*;
        if self.confirming {
            match code {
                Char('y' | 'Y') => {
                    self.confirming = false;
                    if let Some(row) = self.rows.get(self.selected).filter(|r| r.can_stop) {
                        return OverlayAction::StopJob(row.id.clone());
                    }
                }
                Enter | Escape | Char('n' | 'N') => self.confirming = false,
                _ => {}
            }
        } else if matches!(code, Char('k' | 'K')) {
            self.confirming = self.rows.get(self.selected).is_some_and(|r| r.can_stop);
        } else if let Some(log) = &mut self.log {
            let page = log.area.height.max(1) as isize;
            match code {
                Escape | Char('q') => self.log = None,
                Up => log.scroll(-1),
                Down => log.scroll(1),
                PageUp => log.scroll(-page),
                PageDown => log.scroll(page),
                Home => log.scroll(isize::MIN),
                End | Char('f' | 'F') => log.resume(),
                _ => {}
            }
        } else {
            let last = self.rows.len().saturating_sub(1);
            match code {
                Escape | Char('q') => return OverlayAction::Close,
                Up => self.selected = self.selected.saturating_sub(1),
                Down => self.selected = (self.selected + 1).min(last),
                Home => self.selected = 0,
                End => self.selected = last,
                Enter if !self.rows.is_empty() => self.log = Some(LogView::new()),
                _ => {}
            }
        }
        OverlayAction::None
    }
    pub(super) fn mouse(&mut self, event: MouseEvent, geometry: &OverlayGeometry) -> OverlayAction {
        let (x, y) = (event.column, event.row);
        if self.confirming {
            return OverlayAction::None;
        }
        if matches!(event.kind, MouseEventKind::Down(MouseButton::Left))
            && geometry.last_box.is_some_and(|r| !rect_contains(r, x, y))
        {
            return OverlayAction::Close;
        }
        if let Some(log) = &mut self.log {
            log.mouse(event);
            return OverlayAction::None;
        }
        match event.kind {
            MouseEventKind::ScrollUp => self.key(KeyCode::Up),
            MouseEventKind::ScrollDown => self.key(KeyCode::Down),
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(&(idx, _)) = geometry
                    .item_rects
                    .iter()
                    .find(|(_, r)| rect_contains(*r, x, y))
                {
                    self.selected = idx;
                    return self.key(KeyCode::Enter);
                }
                OverlayAction::None
            }
            _ => OverlayAction::None,
        }
    }
    pub(super) fn render(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        theme: &Theme,
        geometry: &mut OverlayGeometry,
    ) {
        let w = area.width.saturating_sub(4).clamp(42, 96).min(area.width);
        let cap = if self.log.is_some() {
            36
        } else {
            (self.rows.len() as u16 + 5).max(8)
        };
        let rect = centered_rect(
            area,
            w,
            area.height
                .saturating_sub(2)
                .max(6)
                .min(cap)
                .min(area.height),
        );
        let title = ui_text(" 后台任务 ", " Background jobs ");
        let inner = render_modal_frame(
            frame,
            rect,
            title,
            theme.accent,
            theme.border_focus,
            theme,
            geometry,
        );
        if inner.height < 2 || inner.width < 4 {
            return;
        }
        let width = usize::from(inner.width);
        let narrow = width < 54;
        let rows = inner.height - 1;
        let hint = if let Some(log) = &mut self.log {
            let job = &self.rows[self.selected];
            let header = format!(
                " {}  {}  {}",
                job.short_id(),
                job.summary(!narrow),
                job.label
            );
            frame.render_widget(
                Line::styled(header, theme.accent),
                Rect::new(inner.x, inner.y, inner.width, 1),
            );
            log.render(
                frame,
                Rect::new(inner.x, inner.y + 1, inner.width, rows - 1),
                theme,
            );
            let mode = if log.copied {
                ui_text("已复制", "Copied")
            } else if log.follow {
                ui_text("实时", "Live")
            } else {
                ui_text("暂停", "Paused")
            };
            let gap = if log.truncated {
                ui_text("仅尾部 · ", "Tail · ")
            } else {
                ""
            };
            let keys = if narrow {
                ui_text("F 跟随  Esc 返回", "F live  Esc back")
            } else {
                ui_text(
                    "↑↓ 滚动  F 跟随  K 停止  Esc 返回",
                    "↑↓ scroll  F live  K stop  Esc back",
                )
            };
            format!(" {gap}{mode}  {keys}")
        } else if self.rows.is_empty() {
            frame.render_widget(
                Line::styled(
                    ui_text(
                        " 当前会话暂无后台任务",
                        " No background jobs in this session",
                    ),
                    theme.text_muted,
                ),
                inner,
            );
            ui_text(" Esc 关闭", " Esc close").to_owned()
        } else {
            let (_, start, end) = list_window(self.rows.len(), self.selected, usize::from(rows));
            for i in start..end {
                let row = &self.rows[i];
                let selected = i == self.selected;
                let bounds = Rect::new(inner.x, inner.y + (i - start) as u16, inner.width, 1);
                geometry.item_rects.push((i, bounds));
                let status = row.summary(!narrow);
                let ident = if narrow {
                    String::new()
                } else {
                    format!("{}  ", row.short_id())
                };
                let available = width
                    .saturating_sub(4 + display_width(&status) + ident.len())
                    .max(4);
                let label = truncate_right_display(&row.label, available);
                let pad = " ".repeat(available.saturating_sub(display_width(&label)));
                let color = if row.failed {
                    theme.error
                } else if row.active {
                    theme.accent
                } else {
                    theme.text_muted
                };
                let line = Line::from(vec![
                    Span::styled(if selected { " › " } else { "   " }, theme.accent),
                    Span::styled(ident, theme.text_dim),
                    Span::styled(
                        format!("{label}{pad} "),
                        if selected { theme.accent } else { theme.text },
                    ),
                    Span::styled(status, color),
                ]);
                frame.render_widget(line, bounds);
            }
            if narrow {
                ui_text(
                    " Enter 日志  K 停止  Esc 关闭",
                    " Enter logs  K stop  Esc close",
                )
            } else {
                ui_text(
                    " ↑↓ 选择  Enter 查看日志  K 停止任务  Esc 关闭",
                    " ↑↓ select  Enter logs  K stop  Esc close",
                )
            }
            .to_owned()
        };
        let footer = if self.confirming {
            let row = &self.rows[self.selected];
            let label = format!("{}  {}", row.short_id(), row.label);
            Line::styled(
                ui_format!(" 停止任务？[y/N] {label}", " Stop job? [y/N] {label}"),
                theme.warning,
            )
        } else {
            Line::styled(hint, theme.text_muted)
        };
        frame.render_widget(
            footer,
            Rect::new(inner.x, inner.bottom() - 1, inner.width, 1),
        );
    }
}

// 暂停时冻结已显示的日志，注册表仍继续收集输出。恢复跟随后从独立游标追上最新页。
type Point = (usize, u16);
#[derive(Default)]
struct LogView {
    offset: usize,
    text: String,
    truncated: bool,
    follow: bool,
    top: usize,
    area: Rect,
    lines: Vec<Range<usize>>,
    drag: Option<(Point, Point)>,
    copied: bool,
}
impl LogView {
    fn new() -> Self {
        Self {
            follow: true,
            ..Default::default()
        }
    }
    fn append(&mut self, start: usize, end: usize, chunk: &str) {
        if start != self.offset {
            self.text.clear();
            self.truncated = true;
        }
        self.offset = end;
        for c in chunk.chars() {
            match c {
                '\t' => self.text.push_str("    "),
                '\n' => self.text.push(c),
                _ if c.is_control() => {}
                _ => self.text.push(c),
            }
        }
        if self.text.len() > JobRow::LOG_LIMIT {
            let cut = self
                .text
                .ceil_char_boundary(self.text.len() - JobRow::LOG_LIMIT);
            self.text.drain(..cut);
            self.truncated = true;
        }
        self.lines.clear();
    }
    fn reflow(&mut self, width: usize) {
        self.lines.clear();
        let mut start = 0;
        let mut col = 0;
        for (at, g) in self.text.grapheme_indices(true) {
            if g == "\n" {
                self.lines.push(start..at);
                start = at + 1;
                col = 0;
                continue;
            }
            let w = g.width();
            if col > 0 && col + w > width {
                self.lines.push(start..at);
                start = at;
                col = 0;
            }
            col += w;
        }
        if start < self.text.len() {
            self.lines.push(start..self.text.len());
        }
    }
    fn max_top(&self) -> usize {
        self.lines.len().saturating_sub(self.area.height.into())
    }
    fn resume(&mut self) {
        self.follow = true;
        self.drag = None;
        self.copied = false;
    }
    fn scroll(&mut self, by: isize) {
        self.drag = None;
        self.copied = false;
        self.top = self.top.saturating_add_signed(by).min(self.max_top());
        self.follow = by > 0 && self.top == self.max_top();
    }
    fn mouse(&mut self, e: MouseEvent) {
        let point = (
            self.top
                + usize::from(
                    e.row
                        .saturating_sub(self.area.y)
                        .min(self.area.height.saturating_sub(1)),
                ),
            e.column
                .saturating_sub(self.area.x)
                .min(self.area.width.saturating_sub(1)),
        );
        match e.kind {
            MouseEventKind::ScrollUp => self.scroll(-3),
            MouseEventKind::ScrollDown => self.scroll(3),
            MouseEventKind::Down(MouseButton::Left)
                if rect_contains(self.area, e.column, e.row) =>
            {
                self.follow = false;
                self.copied = false;
                self.drag = Some((point, point));
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if let Some((_, end)) = &mut self.drag {
                    *end = point;
                }
            }
            MouseEventKind::Up(MouseButton::Left) | MouseEventKind::Moved => {
                if let Some((a, b)) = self.drag.take()
                    && a != b
                {
                    let (lo, hi) = (a.min(b), a.max(b));
                    let mut out = String::new();
                    for i in lo.0..=hi.0 {
                        let Some(range) = self.lines.get(i) else {
                            break;
                        };
                        if i > lo.0 && self.lines[i - 1].end < range.start {
                            out.push('\n');
                        }
                        out.push_str(&selected_code(
                            &self.text[range.clone()],
                            if i == lo.0 { lo.1 } else { 0 },
                            if i == hi.0 { hi.1 } else { u16::MAX },
                        ));
                    }
                    self.copied = !out.is_empty() && copy_to_clipboard(&out).is_ok();
                }
            }
            _ => {}
        }
    }
    fn render(&mut self, frame: &mut Frame<'_>, area: Rect, theme: &Theme) {
        if self.area.width != area.width || self.lines.is_empty() {
            self.reflow(area.width.into());
            self.drag = None;
        }
        self.area = area;
        self.top = if self.follow {
            self.max_top()
        } else {
            self.top.min(self.max_top())
        };
        if self.lines.is_empty() {
            frame.render_widget(
                Line::styled(ui_text(" 暂无输出", " No output yet"), theme.text_dim),
                area,
            );
            return;
        }
        for (y, r) in self
            .lines
            .iter()
            .skip(self.top)
            .take(area.height.into())
            .enumerate()
        {
            let row = Rect::new(area.x, area.y + y as u16, area.width, 1);
            frame.render_widget(Line::styled(&self.text[r.clone()], theme.text), row);
            if let Some((a, b)) = self.drag {
                let (lo, hi) = (a.min(b), a.max(b));
                let i = self.top + y;
                if (lo.0..=hi.0).contains(&i) {
                    let x = if i == lo.0 { lo.1 } else { 0 };
                    let end = if i == hi.0 { hi.1 + 1 } else { area.width };
                    frame.buffer_mut().set_style(
                        Rect::new(area.x + x, row.y, end.saturating_sub(x), 1),
                        Style::default()
                            .bg(theme.selection_bg)
                            .fg(theme.selection_fg),
                    );
                }
            }
        }
    }
}
