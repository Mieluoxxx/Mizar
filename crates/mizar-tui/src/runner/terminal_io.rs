//! 终端 I/O 与帧渲染节流：同步缓冲输出、双模终端重建、Inline 原生滚屏冲刷与脏帧门控。

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io::{self, Write};
use std::rc::Rc;
use std::sync::Arc;

use futures::StreamExt;
use mizar_client::events::{LoopClientMsg, RunController};
use mizar_tui_ui::app::{AppAction, AppState, ChatItem, UiEvent};
use mizar_tui_ui::hyperlink::ScreenLinkMap;
use mizar_tui_ui::markdown::RenderedLine;
use mizar_tui_ui::terminal::{
    BEGIN_SYNCHRONIZED_OUTPUT, END_SYNCHRONIZED_OUTPUT, QUERY_TERMINAL_COLORS, ScreenMode,
    TerminalGuard,
};
use mizar_tui_ui::theme::Rgb8;
use mizar_tui_ui::ui::{
    build_item_lines_for_scrollback_at, build_welcome_lines_for_scrollback, render,
};
use ratatui::{Terminal, TerminalOptions, Viewport};
use termina::escape::csi::{Csi, Mode};
use termina::escape::osc::{ColorOrQuery, DynamicColorNumber, Osc};
use termina::event::{KeyEventKind, MouseEventKind};
use termina::{Event as TermEvent, EventReader, EventStream};

use super::hyperlink_backend::HyperlinkBackend;

/// 全程只有一个终端和解析队列。切屏、编辑器和 OSC 5522 只暂停异步等待，
/// 下次 select 轮询时再从同一 reader 恢复，不丢已解析的事件。
pub(super) struct TerminalSession {
    stream: RefCell<Option<EventStream>>,
    pub(super) reader: EventReader,
    pub(super) guard: RefCell<TerminalGuard>,
    query_colors: Cell<bool>,
}

impl TerminalSession {
    pub(super) fn new(guard: TerminalGuard) -> Rc<Self> {
        Rc::new(Self {
            stream: RefCell::default(),
            reader: guard.event_reader(),
            guard: RefCell::new(guard),
            query_colors: Cell::new(false),
        })
    }

    pub(super) fn pause(&self) {
        self.stream.take();
    }

    pub(super) async fn next_event(&self) -> Option<io::Result<TermEvent>> {
        std::future::poll_fn(|cx| {
            self.stream
                .borrow_mut()
                .get_or_insert_with(|| EventStream::new(self.reader.clone(), |_| true))
                .poll_next_unpin(cx)
        })
        .await
    }
}

/// 聚合 BSU、差分、OSC 8 补刷与 ESU。后端独占缓冲，无需逐格上锁。
pub(super) struct FrameWriter {
    pub(super) bytes: Vec<u8>,
    defer_flush: bool,
}

impl FrameWriter {
    /// 查询光标时即使在同步帧内也必须先发出 DSR。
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
    inline_scope_seq: u32,
}

impl ManagedTerminal {
    /// 离开 Inline 前只抹除当前活动视口，保留已提交到原生滚动缓冲的内容。
    pub(super) fn clear_inline_viewport(&mut self) -> io::Result<()> {
        use ratatui::backend::{Backend, ClearType};
        let origin = self.terminal.get_frame().area().as_position();
        let backend = self.terminal.backend_mut();
        backend.set_cursor_position(origin)?;
        backend.clear_region(ClearType::AfterCursor)?;
        backend.flush()
    }

    pub(super) fn draw_synced(&mut self, app: &mut AppState) -> io::Result<()> {
        let writer = self.terminal.backend_mut().writer_mut();
        // 同一批通知只发一组查询；响应由 EventStream 异步接收，绘制绝不等颜色回包。
        if self.session.query_colors.take() {
            writer.write_all(QUERY_TERMINAL_COLORS.as_bytes())?;
        }
        writer.write_all(BEGIN_SYNCHRONIZED_OUTPUT.as_bytes())?;
        writer.defer_flush = true;

        let link_handle = self.terminal.backend().link_state();
        let prev_links = Arc::clone(&self.prev_links);
        let mut curr_links = Arc::new(ScreenLinkMap::default());
        let draw_res = self
            .terminal
            .draw(|frame| {
                render(frame, app);
                let map = Arc::new(app.frame.link_map.clone());
                let track_drawn = !map.is_empty() || !prev_links.is_empty();
                link_handle.begin_screen_frame(Arc::clone(&map), track_drawn);
                curr_links = map;
            })
            .map(|_| ());
        let patch_res = if draw_res.is_ok() {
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
        let end_res = writer
            .write_all(END_SYNCHRONIZED_OUTPUT.as_bytes())
            .and_then(|()| writer.flush());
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
                let act = app.handle_mouse(mouse);
                let dirty = act != AppAction::None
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
    let prev_reveal_gen = app.metrics.reveal.generation();

    let action = super::process_loop_ui_msg(app, task_state, msg);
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

pub(super) fn create_terminal(
    mode: ScreenMode,
    session: &Rc<TerminalSession>,
) -> io::Result<ManagedTerminal> {
    let backend = HyperlinkBackend::new(
        FrameWriter {
            bytes: Vec::with_capacity(64 * 1024),
            defer_flush: false,
        },
        Rc::clone(session),
    );
    let terminal = match mode {
        ScreenMode::Fullscreen => {
            let mut t = Terminal::new(backend)?;
            // 新副屏不需要保存原光标，避免无谓的 DSR 查询。
            ratatui::backend::Backend::clear(t.backend_mut())?;
            t
        }
        ScreenMode::Inline => {
            let rows = session.guard.borrow().dimensions()?.rows;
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
        session: Rc::clone(session),
        prev_links: Arc::new(ScreenLinkMap::default()),
        inline_scope_seq: 1,
    })
}

fn next_inline_scope(managed: &mut ManagedTerminal) -> u32 {
    let scope_id = managed.inline_scope_seq;
    managed.inline_scope_seq = managed.inline_scope_seq.wrapping_add(1).max(1);
    scope_id
}

fn insert_scrollback_batch(
    managed: &mut ManagedTerminal,
    batch: &[(u32, RenderedLine)],
) -> io::Result<()> {
    if batch.is_empty() {
        return Ok(());
    }
    let link_handle = managed.terminal.backend().link_state();
    let rows: VecDeque<_> = batch
        .iter()
        .map(|(scope_id, rl)| (*scope_id, rl.links.clone()))
        .collect();
    link_handle.set_inline_rows(rows);
    let res = managed.terminal.insert_before(batch.len() as u16, |buf| {
        for (row_off, (_, rl)) in batch.iter().enumerate() {
            buf.set_line(
                buf.area.x,
                buf.area.y + row_off as u16,
                &rl.line,
                buf.area.width,
            );
        }
    });
    link_handle.restore_screen_mode();
    res
}

pub(super) fn flush_inline_scrollback(
    managed: &mut ManagedTerminal,
    app: &mut AppState,
) -> io::Result<bool> {
    if app.viewport.inline_committed_items >= app.items().len() {
        return Ok(false);
    }
    let size = managed.terminal.size()?;
    let width = usize::from(size.width.max(20));
    let batch_size = usize::from(size.height.saturating_sub(2).clamp(4, 24));

    // 首次写入原生 scrollback 时先写入欢迎页序言（含 1 行尾空行），切回全屏再返 Inline 不重复追加
    if !app.viewport.inline_welcome_committed {
        let welcome_scope = next_inline_scope(managed);
        let welcome_lines: Vec<(u32, RenderedLine)> =
            build_welcome_lines_for_scrollback(app, width)
                .into_iter()
                .map(|rl| (welcome_scope, rl))
                .collect();
        for chunk in welcome_lines.chunks(batch_size) {
            insert_scrollback_batch(managed, chunk)?;
        }
        app.viewport.inline_welcome_committed = true;
    }

    let mut batch: Vec<(u32, RenderedLine)> = Vec::with_capacity(batch_size);
    let mut emitted = 0usize;
    for idx in app.viewport.inline_committed_items..app.items().len() {
        let scope_id = next_inline_scope(managed);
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
        for rl in lines {
            batch.push((scope_id, rl));
            if batch.len() == batch_size {
                insert_scrollback_batch(managed, &batch)?;
                emitted += batch.len();
                batch.clear();
            }
        }
        if emitted >= batch_size * 4 {
            if !batch.is_empty() {
                insert_scrollback_batch(managed, &batch)?;
            }
            app.viewport.inline_committed_items = idx + 1;
            return Ok(app.viewport.inline_committed_items < app.items().len());
        }
    }
    if !batch.is_empty() {
        insert_scrollback_batch(managed, &batch)?;
    }
    app.viewport.inline_committed_items = app.items().len();
    Ok(false)
}
