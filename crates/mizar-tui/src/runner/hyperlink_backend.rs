//! 基于 termina 的 ratatui 后端，支持 OSC 8 终端原生超链接。
//!
//! 链接元数据独立保存在 `LinkEmitHandle` 中，`ratatui::Buffer` 仅存纯可见字符：
//! - Fullscreen / Inline 视口绘制：按 `(x, y)` 查 `ScreenLinkMap` 动态收发 `\x1b]8;id=mizar-{group};{url}\x1b\\`；
//! - 同步帧补刷：对两帧间链接归属变化但被 `Buffer::diff` 跳过的 cell，在同一 `BSU..ESU` 帧内补画；
//! - Inline 原生 scrollback：按行序把 `LineLink` 套用到 `Terminal::insert_before` 写出的每一行。

use std::collections::{HashSet, VecDeque};
use std::io::{self, Write};
use std::sync::{Arc, Mutex};

use mizar_tui_ui::editor::display_width;
use mizar_tui_ui::hyperlink::{LineLink, ScreenLinkMap};
use mizar_tui_ui::terminal::private_mode;
use ratatui::backend::{Backend, ClearType, WindowSize};
use ratatui::buffer::{Buffer, Cell};
use ratatui::layout::{Position, Size};
use ratatui::style::{Color, Modifier};
use std::rc::Rc;
use std::time::{Duration, Instant};
use termina::escape::csi::{
    Csi, Cursor, DecPrivateModeCode, Edit, EraseInDisplay, EraseInLine, Sgr, SgrAttributes,
    SgrModifiers,
};
use termina::style::{ColorSpec, RgbColor};
use termina::{Event, OneBased};

use super::terminal_io::{FrameWriter, TerminalSession};

enum LinkEmitMode {
    Screen(Arc<ScreenLinkMap>),
    InlineRows(VecDeque<(u32, Vec<LineLink>)>),
}

struct LinkEmitState {
    mode: LinkEmitMode,
    track_drawn: bool,
    drawn_cells: HashSet<(u16, u16)>,
}

impl Default for LinkEmitState {
    fn default() -> Self {
        Self {
            mode: LinkEmitMode::Screen(Arc::new(ScreenLinkMap::default())),
            track_drawn: false,
            drawn_cells: HashSet::new(),
        }
    }
}

/// 供 `ManagedTerminal` 与 `HyperlinkBackend` 共享的帧级超链接状态句柄。
#[derive(Clone, Default)]
pub(super) struct LinkEmitHandle {
    inner: Arc<Mutex<LinkEmitState>>,
}

impl LinkEmitHandle {
    fn reset_mode(&self, mode: LinkEmitMode, track_drawn: bool) {
        let mut guard = self.inner.lock().unwrap();
        guard.drawn_cells.clear();
        guard.track_drawn = track_drawn;
        guard.mode = mode;
    }

    pub(super) fn begin_screen_frame(&self, link_map: Arc<ScreenLinkMap>, track_drawn: bool) {
        self.reset_mode(LinkEmitMode::Screen(link_map), track_drawn);
    }

    pub(super) fn set_inline_rows(&self, rows: VecDeque<(u32, Vec<LineLink>)>) {
        self.reset_mode(LinkEmitMode::InlineRows(rows), false);
    }

    pub(super) fn restore_screen_mode(&self) {
        self.reset_mode(
            LinkEmitMode::Screen(Arc::new(ScreenLinkMap::default())),
            false,
        );
    }
}

pub(super) struct HyperlinkBackend {
    writer: FrameWriter,
    session: Rc<TerminalSession>,
    links: LinkEmitHandle,
}

impl HyperlinkBackend {
    pub(super) fn new(writer: FrameWriter, session: Rc<TerminalSession>) -> Self {
        Self {
            writer,
            session,
            links: LinkEmitHandle::default(),
        }
    }

    pub(super) fn writer_mut(&mut self) -> &mut FrameWriter {
        &mut self.writer
    }

    pub(super) fn link_state(&self) -> LinkEmitHandle {
        self.links.clone()
    }

    /// 补刷链接归属发生变化（增/改/删）但本帧被 `ratatui::Buffer::diff` 跳过的 cell。
    pub(super) fn patch_unchanged_link_cells(
        &mut self,
        buf: Option<&Buffer>,
        prev_links: &ScreenLinkMap,
        curr_links: &ScreenLinkMap,
    ) -> io::Result<()> {
        let Some(buf) = buf else {
            return Ok(());
        };
        let changed = curr_links.diff_changed_cells(prev_links, buf.area);
        if changed.is_empty() {
            return Ok(());
        }

        let drawn = {
            let mut guard = self.links.inner.lock().unwrap();
            std::mem::take(&mut guard.drawn_cells)
        };

        let mut coords: Vec<(u16, u16)> = Vec::new();
        for (mut x, y) in changed {
            if drawn.contains(&(x, y)) {
                continue;
            }
            // 若命中宽字符的右侧续格，改补刷左侧起始格，避免覆盖破坏双宽字形
            let left_sym = if x > buf.area.x {
                Some(buf[(x - 1, y)].symbol())
            } else {
                None
            };
            if left_sym.is_some_and(|s| {
                !s.contains('\x1b') && !s.contains('\u{10EEEE}') && display_width(s) >= 2
            }) {
                x -= 1;
                if drawn.contains(&(x, y)) {
                    continue;
                }
            }
            coords.push((y, x));
        }
        if coords.is_empty() {
            return Ok(());
        }
        coords.sort_unstable();
        coords.dedup();

        let iter = coords.into_iter().map(|(y, x)| (x, y, &buf[(x, y)]));
        self.draw(iter)
    }
}

impl Backend for HyperlinkBackend {
    type Error = io::Error;

    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        let mut fg = Color::Reset;
        let mut bg = Color::Reset;
        let mut modifier = Modifier::empty();
        let mut expected_next: Option<Position> = None;
        let mut active_link: Option<(Arc<str>, u64)> = None;

        let mut state = self.links.inner.lock().unwrap();
        let LinkEmitState {
            mode,
            track_drawn,
            drawn_cells,
        } = &mut *state;
        let mut inline_row_y: Option<u16> = None;
        let mut current_inline_row: Option<(u32, Vec<LineLink>)> = None;
        let writer = &mut self.writer.bytes;
        let mut drew_any = false;

        for (x, y, cell) in content {
            if let LinkEmitMode::InlineRows(queue) = mode
                && inline_row_y != Some(y)
            {
                inline_row_y = Some(y);
                current_inline_row = queue.pop_front();
            }
            // `Terminal::insert_before` 直接按平铺切片遍历，不跳过双宽字符右侧被 reset() 的占位空格；
            // 跳过该占位格既可防止覆盖双宽字形右半，也能保持中文超链接在单段 OSC 8 内连续输出。
            if matches!(expected_next, Some(p) if y == p.y && x < p.x && cell.symbol() == " ") {
                continue;
            }
            drew_any = true;
            let next_link: Option<(Arc<str>, u64)> = match mode {
                LinkEmitMode::Screen(map) => {
                    if *track_drawn {
                        drawn_cells.insert((x, y));
                    }
                    if map.is_empty() {
                        None
                    } else {
                        map.hit_test(x, y).map(|h| (Arc::clone(&h.url), h.group_id))
                    }
                }
                LinkEmitMode::InlineRows(_) => {
                    current_inline_row.as_ref().and_then(|(scope, row_links)| {
                        row_links
                            .iter()
                            .find(|l| x >= l.col_start && x < l.col_end)
                            .map(|l| {
                                (
                                    Arc::clone(&l.url),
                                    ((*scope as u64) << 32) | (l.group_id as u64),
                                )
                            })
                    })
                }
            };

            let need_move = !matches!(expected_next, Some(p) if x == p.x && y == p.y);
            let link_changed = active_link != next_link;
            // 在光标跳转或链接变化前先关闭旧 OSC 8，避免把移动间隙染进超链接区间
            if active_link.is_some() && (need_move || link_changed) {
                writer.write_all(b"\x1b]8;;\x1b\\")?;
                active_link = None;
            }
            if need_move {
                write!(writer, "{}", move_to(x, y))?;
            }
            // 携带图形转义序列的单元格（Kitty/iTerm2/Sixel）不可按可见列宽推算光标，
            // 置空预期位置以强制下格显式 MoveTo，且防止同行右侧空格被误跳过；
            // Kitty Unicode 占位符固定占 1 列（附加 diacritic 不得再累加列宽）。
            let sym = cell.symbol();
            if sym.contains('\x1b') {
                expected_next = None;
            } else {
                let step_w = if sym.contains('\u{10EEEE}') {
                    1
                } else {
                    // 按实际字形列宽推进预期光标，避免双宽汉字链接每字误判跳跃而重发 OSC 8
                    display_width(sym).max(1) as u16
                };
                expected_next = Some(Position {
                    x: x.saturating_add(step_w),
                    y,
                });
            }

            if (fg, bg, modifier) != (cell.fg, cell.bg, cell.modifier) {
                // 移除属性时先复位再重放，避免粗体/暗淡共用 SGR 22 等互斥问题。
                if !cell.modifier.contains(modifier) {
                    write!(writer, "{}", Csi::Sgr(Sgr::Reset))?;
                    (fg, bg, modifier) = (Color::Reset, Color::Reset, Modifier::empty());
                }
                let attrs = SgrAttributes {
                    foreground: (fg != cell.fg).then(|| color_spec(cell.fg)),
                    background: (bg != cell.bg).then(|| color_spec(cell.bg)),
                    modifiers: sgr_modifiers(cell.modifier - modifier),
                    ..Default::default()
                };
                if !attrs.is_empty() {
                    write!(writer, "{}", Csi::Sgr(Sgr::Attributes(attrs)))?;
                }
                (fg, bg, modifier) = (cell.fg, cell.bg, cell.modifier);
            }

            if active_link != next_link
                && let Some((ref url, group_id)) = next_link
            {
                write!(writer, "\x1b]8;id=mizar-{group_id};{url}\x1b\\")?;
                active_link = next_link;
            }

            writer.write_all(cell.symbol().as_bytes())?;
        }

        if active_link.is_some() {
            writer.write_all(b"\x1b]8;;\x1b\\")?;
        }

        if drew_any {
            write!(writer, "{}", Csi::Sgr(Sgr::Reset))?;
        }
        Ok(())
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        write!(
            self.writer,
            "{}",
            private_mode(DecPrivateModeCode::ShowCursor, false)
        )
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        write!(
            self.writer,
            "{}",
            private_mode(DecPrivateModeCode::ShowCursor, true)
        )
    }

    fn get_cursor_position(&mut self) -> io::Result<Position> {
        if matches!(
            self.links.inner.lock().unwrap().mode,
            LinkEmitMode::InlineRows(_)
        ) {
            // insert_before 仅为 clear 后复位而查询光标。临时滚动批次没有用户光标，
            // 先显式停在已知坐标，下一帧会重设输入光标；初始化和 resize 仍走真实查询。
            let parked = Position::new(0, 0);
            self.set_cursor_position(parked)?;
            return Ok(parked);
        }
        // Inline 初始化和 resize 需要真实位置。暂停异步等待以释放 reader 的锁；
        // 两次使用相同的过滤器，让按键、鼠标和主题通知按原顺序留给事件循环。
        self.session.pause();
        write!(
            self.writer,
            "{}",
            Csi::Cursor(Cursor::RequestActivePositionReport)
        )?;
        self.writer.flush_pending()?;
        let reader = &self.session.reader;
        let is_position = |event: &Event| {
            matches!(
                event,
                Event::Csi(Csi::Cursor(Cursor::ActivePositionReport { .. }))
            )
        };
        let deadline = Instant::now() + Duration::from_millis(500);
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            // EventStream 析构时的 wake 也可能使 poll 提前返回 false。
            if reader.poll(Some(remaining), is_position)?
                && let Event::Csi(Csi::Cursor(Cursor::ActivePositionReport { line, col })) =
                    reader.read(is_position)?
            {
                return Ok(Position::new(col.get_zero_based(), line.get_zero_based()));
            }
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "等待终端光标位置超时",
        ))
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
        let Position { x, y } = position.into();
        write!(self.writer, "{}", move_to(x, y))
    }

    fn clear(&mut self) -> io::Result<()> {
        self.clear_region(ClearType::All)
    }

    fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
        let edit = match clear_type {
            ClearType::All => Edit::EraseInDisplay(EraseInDisplay::EraseDisplay),
            ClearType::AfterCursor => Edit::EraseInDisplay(EraseInDisplay::EraseToEndOfDisplay),
            ClearType::BeforeCursor => Edit::EraseInDisplay(EraseInDisplay::EraseToStartOfDisplay),
            ClearType::CurrentLine => Edit::EraseInLine(EraseInLine::EraseLine),
            ClearType::UntilNewLine => Edit::EraseInLine(EraseInLine::EraseToEndOfLine),
        };
        write!(self.writer, "{}", Csi::Edit(edit))
    }

    fn append_lines(&mut self, n: u16) -> io::Result<()> {
        self.writer
            .bytes
            .extend(std::iter::repeat_n(b'\n', usize::from(n)));
        self.flush()
    }

    fn size(&self) -> io::Result<Size> {
        let ws = self.session.guard.borrow().dimensions()?;
        Ok(Size::new(ws.cols, ws.rows))
    }

    fn window_size(&mut self) -> io::Result<WindowSize> {
        let ws = self.session.guard.borrow().dimensions()?;
        Ok(WindowSize {
            columns_rows: Size::new(ws.cols, ws.rows),
            pixels: Size::new(
                ws.pixel_width.unwrap_or_default(),
                ws.pixel_height.unwrap_or_default(),
            ),
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

fn move_to(x: u16, y: u16) -> Csi {
    Csi::Cursor(Cursor::Position {
        line: OneBased::from_zero_based(y),
        col: OneBased::from_zero_based(x),
    })
}

fn color_spec(color: Color) -> ColorSpec {
    match color {
        Color::Reset => ColorSpec::Reset,
        Color::Black => ColorSpec::BLACK,
        Color::Red => ColorSpec::RED,
        Color::Green => ColorSpec::GREEN,
        Color::Yellow => ColorSpec::YELLOW,
        Color::Blue => ColorSpec::BLUE,
        Color::Magenta => ColorSpec::MAGENTA,
        Color::Cyan => ColorSpec::CYAN,
        Color::Gray => ColorSpec::WHITE,
        Color::DarkGray => ColorSpec::BRIGHT_BLACK,
        Color::LightRed => ColorSpec::BRIGHT_RED,
        Color::LightGreen => ColorSpec::BRIGHT_GREEN,
        Color::LightYellow => ColorSpec::BRIGHT_YELLOW,
        Color::LightBlue => ColorSpec::BRIGHT_BLUE,
        Color::LightMagenta => ColorSpec::BRIGHT_MAGENTA,
        Color::LightCyan => ColorSpec::BRIGHT_CYAN,
        Color::White => ColorSpec::BRIGHT_WHITE,
        Color::Rgb(r, g, b) => RgbColor::new(r, g, b).into(),
        Color::Indexed(i) => ColorSpec::PaletteIndex(i),
    }
}

fn sgr_modifiers(modifiers: Modifier) -> SgrModifiers {
    let mut flags = SgrModifiers::NONE;
    for (key, flag) in [
        (Modifier::BOLD, SgrModifiers::INTENSITY_BOLD),
        (Modifier::DIM, SgrModifiers::INTENSITY_DIM),
        (Modifier::ITALIC, SgrModifiers::ITALIC),
        (Modifier::UNDERLINED, SgrModifiers::UNDERLINE_SINGLE),
        (Modifier::SLOW_BLINK, SgrModifiers::BLINK_SLOW),
        (Modifier::RAPID_BLINK, SgrModifiers::BLINK_RAPID),
        (Modifier::REVERSED, SgrModifiers::REVERSE),
        (Modifier::HIDDEN, SgrModifiers::INVISIBLE),
        (Modifier::CROSSED_OUT, SgrModifiers::STRIKE_THROUGH),
    ] {
        if modifiers.contains(key) {
            flags |= flag;
        }
    }
    flags
}
