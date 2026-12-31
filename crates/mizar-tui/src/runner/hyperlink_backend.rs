use mizar_client_core::ui_text;
use std::cell::RefCell;
use std::io::{self, Write};
use std::sync::Arc;

use mizar_tui_ui::hyperlink::ScreenLinkMap;
use ratatui::backend::{Backend, ClearType, WindowSize};
use ratatui::buffer::{Buffer, Cell, CellWidth};
use ratatui::layout::{Position, Size};
use ratatui::style::{Color, Modifier};
use std::rc::Rc;
use std::time::{Duration, Instant};
use termina::escape::csi::{
    Csi, Cursor, Edit, EraseInDisplay, EraseInLine, Sgr, SgrAttributes, SgrModifiers,
};
use termina::style::{ColorSpec, RgbColor};
use termina::{Event, OneBased};

use super::terminal_io::{FrameWriter, TerminalSession};

#[derive(Clone, Default)]
pub(super) struct LinkEmitHandle(Rc<RefCell<Arc<ScreenLinkMap>>>);

impl LinkEmitHandle {
    pub(super) fn begin_screen_frame(&self, map: &Arc<ScreenLinkMap>, buf: &mut Buffer) {
        let mut previous = self.0.borrow_mut();
        map.mark_changed_cells(&previous, buf);
        *previous = Arc::clone(map);
    }
}

pub(super) struct HyperlinkBackend {
    writer: FrameWriter,
    session: Rc<TerminalSession>,
    links: LinkEmitHandle,
    pub(super) preserve_grid: bool,
}

impl HyperlinkBackend {
    pub(super) fn new(writer: FrameWriter, session: Rc<TerminalSession>) -> Self {
        Self {
            writer,
            session,
            links: LinkEmitHandle::default(),
            preserve_grid: false,
        }
    }

    pub(super) fn writer_mut(&mut self) -> &mut FrameWriter {
        &mut self.writer
    }

    pub(super) fn link_state(&self) -> LinkEmitHandle {
        self.links.clone()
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
        let mut active_link: Option<(&str, u64)> = None;

        let map = self.links.0.borrow();
        let mut hits = map.hits.as_slice();
        let writer = &mut self.writer.bytes;
        let mut drew_any = false;

        for (x, y, cell) in content {
            drew_any = true;
            while hits.first().is_some_and(|h| (h.row, h.col_end) <= (y, x)) {
                hits = &hits[1..];
            }
            let next_link = hits
                .first()
                .filter(|h| h.row == y && h.col_start <= x)
                .map(|h| (h.url.as_ref(), h.group_id));

            let need_move = !matches!(expected_next, Some(p) if x == p.x && y == p.y);
            let link_changed = active_link != next_link;
            if active_link.is_some() && (need_move || link_changed) {
                writer.write_all(b"\x1b]8;;\x1b\\")?;
                active_link = None;
            }
            if need_move {
                write!(writer, "{}", move_to(x, y))?;
            }
            let sym = cell.symbol();
            let step = if sym.as_bytes().contains(&0x1b) {
                0
            } else if sym.len() >= 4 && sym.contains('\u{10EEEE}') {
                1
            } else {
                cell.cell_width().max(1)
            };
            let uncertain_width = step > 1 && sym.len() >= 4;
            expected_next = (step != 0 && !uncertain_width).then_some(Position {
                x: x.saturating_add(step),
                y,
            });

            if (fg, bg, modifier) != (cell.fg, cell.bg, cell.modifier) {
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

            if uncertain_width {
                write!(
                    writer,
                    "{}",
                    Csi::Edit(Edit::EraseCharacter(u32::from(step)))
                )?;
            }
            if active_link != next_link
                && let Some((url, group_id)) = next_link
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
        // 硬件光标由 TerminalGuard 生命周期统一隐藏与恢复，避免每帧刷屏时闪烁。
        Ok(())
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        // 保持硬件光标隐藏，由 UI 渲染平滑软光标，仅保留 set_cursor_position 供 IME 定位。
        Ok(())
    }

    fn get_cursor_position(&mut self) -> io::Result<Position> {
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
            if reader.poll(Some(remaining), is_position)?
                && let Event::Csi(Csi::Cursor(Cursor::ActivePositionReport { line, col })) =
                    reader.read(is_position)?
            {
                return Ok(Position::new(col.get_zero_based(), line.get_zero_based()));
            }
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            ui_text("等待终端光标位置超时", "Cursor position query timed out"),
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
            ClearType::All if self.preserve_grid => return Ok(()),
            ClearType::All => Edit::EraseInDisplay(EraseInDisplay::EraseDisplay),
            ClearType::AfterCursor => Edit::EraseInDisplay(EraseInDisplay::EraseToEndOfDisplay),
            ClearType::BeforeCursor => Edit::EraseInDisplay(EraseInDisplay::EraseToStartOfDisplay),
            ClearType::CurrentLine => Edit::EraseInLine(EraseInLine::EraseLine),
            ClearType::UntilNewLine => Edit::EraseInLine(EraseInLine::EraseToEndOfLine),
        };
        write!(self.writer, "{}", Csi::Edit(edit))
    }

    fn size(&self) -> io::Result<Size> {
        if let Some(size) = self.writer.frame_size {
            return Ok(size);
        }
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
