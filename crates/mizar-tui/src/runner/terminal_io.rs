//! 终端 I/O 与帧渲染节流：同步缓冲输出、双模终端重建、Inline 原生滚屏冲刷与脏帧门控。

use std::io::{self, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crossterm::event::{Event as TermEvent, EventStream, KeyEventKind, MouseEventKind};
use futures::StreamExt;
use mizar_client::events::{LoopClientMsg, RunController};
use mizar_tui_ui::app::{AppAction, AppState, ChatItem, UiEvent};
use mizar_tui_ui::terminal::{BEGIN_SYNCHRONIZED_OUTPUT, END_SYNCHRONIZED_OUTPUT, ScreenMode};
use mizar_tui_ui::ui::{build_item_lines_for_scrollback_at, build_welcome_lines_for_scrollback};
use ratatui::backend::CrosstermBackend;
use ratatui::{Terminal, TerminalOptions, Viewport};

pub(super) struct FrameWriter {
    bytes: Vec<u8>,
    defer_flush: Arc<AtomicBool>,
}

impl Write for FrameWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.defer_flush.load(Ordering::Relaxed) {
            return Ok(());
        }
        let mut out = io::stdout().lock();
        let result = out.write_all(&self.bytes);
        self.bytes.clear();
        result?;
        out.flush()
    }
}

pub(super) struct ManagedTerminal {
    pub(super) terminal: Terminal<CrosstermBackend<FrameWriter>>,
    defer_flush: Arc<AtomicBool>,
}

impl ManagedTerminal {
    pub(super) fn draw_synced<F>(&mut self, render_cb: F) -> io::Result<()>
    where
        F: FnOnce(&mut ratatui::Frame<'_>),
    {
        self.terminal
            .backend_mut()
            .write_all(BEGIN_SYNCHRONIZED_OUTPUT.as_bytes())?;
        self.defer_flush.store(true, Ordering::Relaxed);
        let draw = self.terminal.draw(render_cb).map(|_| ());
        self.defer_flush.store(false, Ordering::Relaxed);
        let backend = self.terminal.backend_mut();
        backend.write_all(END_SYNCHRONIZED_OUTPUT.as_bytes())?;
        backend.flush()?;
        draw
    }
}

pub(super) type BufferedTerminal = ManagedTerminal;

pub(super) async fn poll_term_event(
    stream: Option<&mut EventStream>,
) -> Option<std::io::Result<TermEvent>> {
    match stream {
        Some(s) => s.next().await,
        None => std::future::pending().await,
    }
}

pub(super) fn handle_term_event_dirty(app: &mut AppState, ev: TermEvent) -> (AppAction, bool) {
    match ev {
        TermEvent::Key(key) => {
            if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
                return (AppAction::None, false);
            }
            (app.handle_key(key), true)
        }
        TermEvent::Mouse(mouse) => {
            if matches!(mouse.kind, MouseEventKind::Moved) {
                if app.trajectory_scene.open {
                    return (AppAction::None, false);
                }
                let prev = (app.side_panel.hovered_divider, app.hovered_rail_row);
                let act = app.handle_mouse(mouse);
                let dirty = act != AppAction::None
                    || app.overlay.is_open()
                    || (app.side_panel.hovered_divider, app.hovered_rail_row) != prev;
                return (act, dirty);
            }
            (app.handle_mouse(mouse), true)
        }
        TermEvent::Paste(data) => {
            app.handle_paste(&data);
            (AppAction::None, true)
        }
        TermEvent::Resize(_, _) => (AppAction::None, true),
        TermEvent::FocusGained => {
            app.terminal_focused = true;
            (AppAction::None, false)
        }
        TermEvent::FocusLost => {
            app.terminal_focused = false;
            (AppAction::None, false)
        }
    }
}

pub(super) fn process_loop_ui_msg_dirty(
    app: &mut AppState,
    task_state: &mut RunController,
    msg: LoopClientMsg,
) -> (AppAction, bool) {
    let is_delta = matches!(
        msg,
        LoopClientMsg::Bus(UiEvent::TextDelta { .. } | UiEvent::ReasoningDelta { .. })
    );
    let had_assistant = matches!(app.items().last(), Some(ChatItem::Assistant { .. }));
    let prev_reveal_gen = app.reveal.generation();

    let action = super::process_loop_ui_msg(app, task_state, msg);
    if action != AppAction::None {
        return (action, true);
    }

    let can_defer_to_reveal = is_delta
        && app.reveal.enabled
        && app.is_busy()
        && had_assistant
        && app.reveal.generation() == prev_reveal_gen;
    (AppAction::None, !can_defer_to_reveal)
}

pub(super) fn create_terminal(mode: ScreenMode) -> Result<BufferedTerminal, std::io::Error> {
    let defer_flush = Arc::new(AtomicBool::new(false));
    let backend = CrosstermBackend::new(FrameWriter {
        bytes: Vec::with_capacity(64 * 1024),
        defer_flush: defer_flush.clone(),
    });
    let terminal = match mode {
        ScreenMode::Fullscreen => {
            let mut t = Terminal::new(backend)?;
            t.clear()?;
            t
        }
        ScreenMode::Inline => {
            let (_, rows) = crossterm::terminal::size().unwrap_or((80, 24));
            let viewport_h = rows.clamp(7, 14);
            Terminal::with_options(
                backend,
                TerminalOptions {
                    viewport: Viewport::Inline(viewport_h),
                },
            )?
        }
    };
    Ok(ManagedTerminal {
        terminal,
        defer_flush,
    })
}

fn insert_scrollback_lines<B: ratatui::backend::Backend>(
    terminal: &mut Terminal<B>,
    lines: &[ratatui::text::Line<'static>],
) -> Result<(), B::Error> {
    terminal.insert_before(lines.len() as u16, |buf| {
        for (row, line) in lines.iter().enumerate() {
            buf.set_line(buf.area.x, buf.area.y + row as u16, line, buf.area.width);
        }
    })
}

pub(super) fn flush_inline_scrollback<B: ratatui::backend::Backend>(
    terminal: &mut Terminal<B>,
    app: &mut AppState,
) -> Result<bool, B::Error> {
    if app.inline_committed_items >= app.items().len() {
        return Ok(false);
    }
    let size = terminal.size()?;
    let width = usize::from(size.width.max(20));
    let batch_size = usize::from(size.height.saturating_sub(2).clamp(4, 24));
    if !app.inline_welcome_committed {
        for chunk in build_welcome_lines_for_scrollback(app, width).chunks(batch_size) {
            insert_scrollback_lines(terminal, chunk)?;
        }
        app.inline_welcome_committed = true;
    }
    let mut batch = Vec::with_capacity(batch_size);
    let mut emitted = 0;
    for idx in app.inline_committed_items..app.items().len() {
        let lines = build_item_lines_for_scrollback_at(
            app.items(),
            idx,
            &app.tool_extras,
            width,
            &app.theme,
            &app.emphasis,
            app.show_thinking,
            app.verbose_expanded,
        );
        for line in lines {
            batch.push(line);
            if batch.len() == batch_size {
                insert_scrollback_lines(terminal, &batch)?;
                emitted += batch.len();
                batch.clear();
                app.inline_committed_items = idx;
            }
        }
        if emitted >= batch_size * 4 {
            if !batch.is_empty() {
                insert_scrollback_lines(terminal, &batch)?;
            }
            app.inline_committed_items = idx + 1;
            return Ok(app.inline_committed_items < app.items().len());
        }
    }
    if !batch.is_empty() {
        insert_scrollback_lines(terminal, &batch)?;
    }
    app.inline_committed_items = app.items().len();
    Ok(false)
}
