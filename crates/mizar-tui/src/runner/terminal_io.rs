use std::cell::{Cell, RefCell};
use std::io::{self, Write};
use std::rc::Rc;
use std::sync::Arc;

use mizar_client::events::{LoopClientMsg, RunController};
use mizar_tui_ui::app::{AppAction, AppState, ChatItem, UiEvent};
use mizar_tui_ui::hyperlink::ScreenLinkMap;
use mizar_tui_ui::terminal::{
    BEGIN_SYNCHRONIZED_OUTPUT, END_SYNCHRONIZED_OUTPUT, QUERY_TERMINAL_COLORS, TerminalGuard,
    is_linux_console,
};
use mizar_tui_ui::theme::Rgb8;
use mizar_tui_ui::ui::render;
use ratatui::Terminal;
use termina::escape::csi::{Csi, Mode};
use termina::escape::osc::{ColorOrQuery, DynamicColorNumber, Osc};
use termina::event::{KeyEventKind, MouseEventKind};
use termina::{Event as TermEvent, EventReader};
use tokio::sync::oneshot;

use super::hyperlink_backend::HyperlinkBackend;

struct InputWait {
    request: std::sync::mpsc::Sender<oneshot::Sender<io::Result<bool>>>,
    pending: Option<oneshot::Receiver<io::Result<bool>>>,
    thread: std::thread::JoinHandle<()>,
}

impl InputWait {
    fn start(reader: EventReader) -> io::Result<Self> {
        let (request, rx) = std::sync::mpsc::channel::<oneshot::Sender<io::Result<bool>>>();
        let thread = std::thread::Builder::new()
            .name("mizar-input".into())
            .spawn(move || {
                while let Ok(reply) = rx.recv() {
                    let ready = reader.poll(None, |_| true);
                    let _ = reply.send(ready);
                }
            })?;
        Ok(Self {
            request,
            pending: None,
            thread,
        })
    }

    fn poll_ready(&mut self, cx: &mut std::task::Context<'_>) -> std::task::Poll<io::Result<bool>> {
        let pending = self.pending.get_or_insert_with(|| {
            let (tx, rx) = oneshot::channel();
            let _ = self.request.send(tx);
            rx
        });
        let result = std::task::ready!(std::pin::Pin::new(pending).poll(cx));
        self.pending = None;
        std::task::Poll::Ready(
            result.unwrap_or_else(|_| Err(io::Error::other("terminal reader stopped"))),
        )
    }
}

pub(super) struct TerminalSession {
    input: RefCell<Option<InputWait>>,
    pub(super) reader: EventReader,
    pub(super) guard: RefCell<TerminalGuard>,
    query_colors: Cell<bool>,
}

impl TerminalSession {
    pub(super) fn new(guard: TerminalGuard) -> Rc<Self> {
        Rc::new(Self {
            input: RefCell::default(),
            reader: guard.event_reader(),
            guard: RefCell::new(guard),
            query_colors: Cell::new(false),
        })
    }

    pub(super) fn pause(&self) {
        if let Some(wait) = self.input.take() {
            drop(wait.request);
            if wait.pending.is_some() {
                let _ = self.reader.waker().wake();
            }
            let _ = wait.thread.join();
        }
    }

    pub(super) async fn next_event(&self) -> io::Result<TermEvent> {
        loop {
            let ready = std::future::poll_fn(|cx| {
                let mut input = self.input.borrow_mut();
                if input.is_none() {
                    *input = Some(InputWait::start(self.reader.clone())?);
                }
                input.as_mut().unwrap().poll_ready(cx)
            })
            .await?;
            if ready {
                return self.reader.read(|_| true);
            }
        }
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        self.pause();
    }
}

pub(super) struct FrameWriter {
    pub(super) bytes: Vec<u8>,
    defer_flush: bool,
}

impl FrameWriter {
    pub(super) fn flush_pending(&mut self) -> io::Result<()> {
        let mut out = io::stdout().lock();
        let result = out.write_all(&self.bytes);
        self.bytes.clear();
        result?;
        out.flush()
    }
}

impl Write for FrameWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.defer_flush {
            Ok(())
        } else {
            self.flush_pending()
        }
    }
}

pub(super) struct ManagedTerminal {
    pub(super) terminal: Terminal<HyperlinkBackend>,
    pub(super) session: Rc<TerminalSession>,
    prev_links: Arc<ScreenLinkMap>,
    needs_clear: bool,
}

impl ManagedTerminal {
    pub(super) fn draw_synced(&mut self, app: &mut AppState) -> io::Result<()> {
        let writer = self.terminal.backend_mut().writer_mut();
        let enhanced = !is_linux_console();
        // 欢迎屏星空动画期间不发 DEC 2026 同步开关，避免终端反复重绘中文 IME 预编辑浮层；
        // FrameWriter 已缓冲整帧并在末尾原子 write_all 写出。
        let use_sync = enhanced && !app.is_welcome_screen();
        if self.session.query_colors.take() && enhanced {
            writer.write_all(QUERY_TERMINAL_COLORS.as_bytes())?;
        }
        if use_sync {
            writer.write_all(BEGIN_SYNCHRONIZED_OUTPUT.as_bytes())?;
        }
        if self.needs_clear {
            writer.write_all(b"\x1b[0m\x1b[2J\x1b[H")?;
            self.needs_clear = false;
        }
        writer.defer_flush = true;

        let link_handle = self.terminal.backend().link_state();
        let prev_links = &self.prev_links;
        let draw_res = self
            .terminal
            .draw(|frame| {
                render(frame, app);
                if !enhanced {
                    return;
                }
                let map = &app.frame.link_map;
                let track_drawn = !map.is_empty() || !prev_links.is_empty();
                link_handle.begin_screen_frame(Arc::clone(map), track_drawn);
            })
            .map(|_| ());
        let patch_res = if draw_res.is_ok() {
            let curr_links = Arc::clone(&app.frame.link_map);
            let res = self.terminal.backend_mut().patch_unchanged_link_cells(
                app.frame.last_buffer.as_ref(),
                &self.prev_links,
                &curr_links,
            );
            if !app.features.selection && curr_links.is_empty() {
                app.frame.last_buffer = None;
            }
            self.prev_links = curr_links;
            res
        } else {
            Ok(())
        };

        let writer = self.terminal.backend_mut().writer_mut();
        writer.defer_flush = false;
        if use_sync {
            writer.write_all(END_SYNCHRONIZED_OUTPUT.as_bytes())?;
        }
        let end_res = writer.flush();
        draw_res?;
        patch_res?;
        end_res
    }
}

pub(super) fn handle_term_event_dirty(
    app: &mut AppState,
    ev: TermEvent,
    session: &TerminalSession,
) -> (AppAction, bool) {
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
                let prev = (
                    app.side_panel.hovered_divider,
                    app.frame.hovered_rail_row,
                    app.frame.hovered_link_group,
                );
                let was_dragging = app.selection.dragging;
                let act = app.handle_mouse(mouse);
                let dirty = was_dragging
                    || act != AppAction::None
                    || app.overlay.is_open()
                    || (
                        app.side_panel.hovered_divider,
                        app.frame.hovered_rail_row,
                        app.frame.hovered_link_group,
                    ) != prev;
                return (act, dirty);
            }
            (app.handle_mouse(mouse), true)
        }
        TermEvent::Paste(data) => {
            if app.overlay.tasks_open() {
                app.overlay.tasks.paste(&data);
                return (AppAction::None, true);
            }
            if (app.features.trajectory_view && app.trajectory_scene.open) || app.overlay.is_modal()
            {
                return (AppAction::None, false);
            }
            if app.features.clipboard {
                if data.is_empty() {
                    return (AppAction::PasteClipboard, true);
                }
                if crate::clipboard::looks_like_path(&data) && app.accepts_image_paste() {
                    return (AppAction::PastePathCandidate(data), true);
                }
            }
            app.handle_paste(&data);
            (AppAction::None, true)
        }
        TermEvent::Csi(Csi::Mode(Mode::ReportTheme(mode))) => {
            session.query_colors.set(true);
            let mut colors = app.probed_colors.clone();
            colors.reported_theme = Some(mode);
            app.apply_terminal_colors(colors);
            (AppAction::None, true)
        }
        TermEvent::Osc(Osc::ChangeDynamicColors(slot, values)) => {
            let mut colors = app.probed_colors.clone();
            for (index, value) in values.into_iter().enumerate() {
                let ColorOrQuery::Color(rgb) = value else {
                    continue;
                };
                let color = Some(Rgb8::new(rgb.red, rgb.green, rgb.blue));
                match (slot, index) {
                    (DynamicColorNumber::TextForegroundColor, 0) => colors.foreground = color,
                    (DynamicColorNumber::TextBackgroundColor, 0)
                    | (DynamicColorNumber::TextForegroundColor, 1) => colors.background = color,
                    _ => break,
                }
            }
            let dirty = colors != app.probed_colors;
            if dirty {
                app.apply_terminal_colors(colors);
            }
            (AppAction::None, dirty)
        }
        TermEvent::Csi(_) | TermEvent::Osc(_) | TermEvent::Dcs(_) => (AppAction::None, false),
        TermEvent::WindowResized(_) => (AppAction::None, true),
        TermEvent::FocusIn => {
            app.terminal_focused = true;
            (AppAction::None, false)
        }
        TermEvent::FocusOut => {
            app.terminal_focused = false;
            if app.selection.dragging {
                app.selection.stop_dragging();
                return (AppAction::None, true);
            }
            (AppAction::None, false)
        }
    }
}

pub(super) fn process_loop_ui_msg_dirty(
    app: &mut AppState,
    active_session: &mizar_session::Session,
    task_state: &mut RunController,
    msg: LoopClientMsg,
) -> (AppAction, bool) {
    let is_delta = matches!(
        msg,
        LoopClientMsg::Bus(UiEvent::TextDelta { .. } | UiEvent::ReasoningDelta { .. })
    );
    let had_assistant = matches!(app.items().last(), Some(ChatItem::Assistant { .. }));
    let prev_reveal_gen = app.metrics.reveal.generation();

    let action = super::process_loop_ui_msg(app, active_session, task_state, msg);
    if action != AppAction::None {
        return (action, true);
    }

    let can_defer_to_reveal = is_delta
        && app.metrics.reveal.enabled
        && app.is_busy()
        && had_assistant
        && app.metrics.reveal.generation() == prev_reveal_gen;
    (AppAction::None, !can_defer_to_reveal)
}

pub(super) fn create_terminal(session: &Rc<TerminalSession>) -> io::Result<ManagedTerminal> {
    let backend = HyperlinkBackend::new(
        FrameWriter {
            bytes: Vec::with_capacity(64 * 1024),
            defer_flush: false,
        },
        Rc::clone(session),
    );
    let terminal = Terminal::new(backend)?;
    Ok(ManagedTerminal {
        terminal,
        session: Rc::clone(session),
        prev_links: Arc::new(ScreenLinkMap::default()),
        needs_clear: true,
    })
}
