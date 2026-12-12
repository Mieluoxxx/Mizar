//! 终端 I/O 与帧渲染节流：同步缓冲输出、双模终端重建、Inline 原生滚屏冲刷与脏帧门控。

use std::collections::VecDeque;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use crossterm::event::{Event as TermEvent, EventStream, KeyEventKind, MouseEventKind};
use futures::StreamExt;
use mizar_client::events::{LoopClientMsg, RunController};
use mizar_tui_ui::app::{AppAction, AppState, ChatItem, UiEvent};
use mizar_tui_ui::hyperlink::ScreenLinkMap;
use mizar_tui_ui::markdown::RenderedLine;
use mizar_tui_ui::terminal::{BEGIN_SYNCHRONIZED_OUTPUT, END_SYNCHRONIZED_OUTPUT, ScreenMode};
use mizar_tui_ui::ui::{
    build_item_lines_for_scrollback_at, build_welcome_lines_for_scrollback, render,
};
use ratatui::{Terminal, TerminalOptions, Viewport};

use super::hyperlink_backend::HyperlinkBackend;

/// 将单帧 `BSU + ratatui 差分序列 + OSC 8 补刷 + ESU` 聚合到本地连续缓冲，避免逐格加锁与多次系统调用。
#[derive(Clone)]
pub(super) struct FrameWriter {
    bytes: Arc<Mutex<Vec<u8>>>,
    defer_flush: Arc<AtomicBool>,
}

impl FrameWriter {
    pub(super) fn lock_bytes(&self) -> MutexGuard<'_, Vec<u8>> {
        self.bytes.lock().unwrap()
    }
}

impl Write for FrameWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.bytes.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.defer_flush.load(Ordering::Relaxed) {
            return Ok(());
        }
        let mut bytes = self.bytes.lock().unwrap();
        let mut out = io::stdout().lock();
        let result = if bytes.is_empty() {
            Ok(())
        } else {
            let r = out.write_all(&bytes);
            bytes.clear();
            r
        };
        result?;
        out.flush()
    }
}

pub(super) struct ManagedTerminal {
    pub(super) terminal: Terminal<HyperlinkBackend>,
    defer_flush: Arc<AtomicBool>,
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
        self.terminal
            .backend_mut()
            .writer_mut()
            .write_all(BEGIN_SYNCHRONIZED_OUTPUT.as_bytes())?;
        self.defer_flush.store(true, Ordering::Relaxed);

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

        self.defer_flush.store(false, Ordering::Relaxed);
        let writer = self.terminal.backend_mut().writer_mut();
        let end_res = writer
            .write_all(END_SYNCHRONIZED_OUTPUT.as_bytes())
            .and_then(|()| writer.flush());
        draw_res?;
        patch_res?;
        end_res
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

pub(super) fn create_terminal(mode: ScreenMode) -> Result<BufferedTerminal, std::io::Error> {
    let defer_flush = Arc::new(AtomicBool::new(false));
    let backend = HyperlinkBackend::new(FrameWriter {
        bytes: Arc::new(Mutex::new(Vec::with_capacity(64 * 1024))),
        defer_flush: Arc::clone(&defer_flush),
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
