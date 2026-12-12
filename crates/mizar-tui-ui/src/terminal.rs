//! 终端原始模式、同步输出（BSU/ESU）、Kitty 键盘增强、OSC 7501/9;4 状态协议与 OSC 11 探测。

use std::io::{self, Write};
use std::time::{Duration, Instant};
use termina::escape::csi::{
    Csi, DecPrivateMode, DecPrivateModeCode, Keyboard, KittyKeyboardFlags, Mode,
};
use termina::{EventReader, PlatformTerminal, Terminal, WindowSize};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

use crate::theme::{Rgb8, TerminalColors};

/// 普通终端模拟器和 SSH 的 PTY 也通过 is_terminal()，不能以此识别内核虚拟控制台。
pub fn is_linux_console() -> bool {
    static CONSOLE: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        if std::env::var_os("TERM").is_some_and(|term| term == "linux") {
            return true;
        }
        #[cfg(target_os = "linux")]
        if let Ok(path) = std::fs::read_link("/proc/self/fd/0")
            && let Some(number) = path.to_str().and_then(|p| p.strip_prefix("/dev/tty"))
        {
            return !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit());
        }
        false
    });
    *CONSOLE
}

pub const BEGIN_SYNCHRONIZED_OUTPUT: &str = "\x1b[?2026h";
pub const END_SYNCHRONIZED_OUTPUT: &str = "\x1b[?2026l";
pub const QUERY_TERMINAL_COLORS: &str = "\x1b]10;?\x1b\\\x1b]11;?\x1b\\";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgramStatusState {
    Idle,
    Working,
    Blocked,
    Done,
    Error,
    Clear,
}

impl ProgramStatusState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Working => "working",
            Self::Blocked => "blocked",
            Self::Done => "done",
            Self::Error => "error",
            Self::Clear => "clear",
        }
    }
}

/// 生成符合 OSC 7501（Program Status Protocol）的控制序列（对齐 `pi` / `dsh-TUI`）。
pub fn format_osc_7501(
    state: ProgramStatusState,
    kind: Option<&str>,
    message: Option<&str>,
) -> String {
    let mut parts = vec![format!("state={}", state.as_str()), "app=mizar".to_string()];
    if state == ProgramStatusState::Blocked
        && let Some(k) = kind
    {
        parts.push(format!("kind={k}"));
    }
    if let Some(msg) = message {
        let cleaned: String = msg
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        let trimmed = cleaned.trim();
        if !trimmed.is_empty() {
            let truncated = &trimmed[..trimmed.floor_char_boundary(1024)];
            let b64 = STANDARD.encode(truncated.as_bytes());
            parts.push(format!("msg={b64}"));
        }
    }
    format!("\x1b]7501;{}\x1b\\", parts.join(":"))
}

fn write_stdout_flush(bytes: &[u8]) {
    let mut out = io::stdout();
    let _ = out.write_all(bytes);
    let _ = out.flush();
}

pub fn emit_program_status(state: ProgramStatusState, kind: Option<&str>, message: Option<&str>) {
    if is_linux_console()
        || matches!(
            std::env::var("MIZAR_TUI_PROGRAM_STATUS").as_deref(),
            Ok("0" | "false")
        )
    {
        return;
    }
    write_stdout_flush(format_osc_7501(state, kind, message).as_bytes());
}

/// 生成 OSC 9;4 终端标签页进度指示（`active=true` 为不确定脉冲，`false` 为清除）。
pub fn emit_terminal_progress(active: bool) {
    if is_linux_console() {
        return;
    }
    let seq = if active {
        "\x1b]9;4;3\x07"
    } else {
        "\x1b]9;4;0\x07"
    };
    write_stdout_flush(seq.as_bytes());
}

pub fn private_mode(code: DecPrivateModeCode, enabled: bool) -> Csi {
    let mode = DecPrivateMode::Code(code);
    Csi::Mode(if enabled {
        Mode::SetDecPrivateMode(mode)
    } else {
        Mode::ResetDecPrivateMode(mode)
    })
}

fn write_mouse_modes(out: &mut impl Write, enabled: bool) -> io::Result<()> {
    for code in [
        DecPrivateModeCode::MouseTracking,
        DecPrivateModeCode::ButtonEventMouse,
        DecPrivateModeCode::AnyEventMouse,
        DecPrivateModeCode::SGRMouse,
    ] {
        write!(out, "{}", private_mode(code, enabled))?;
    }
    Ok(())
}

fn write_input_modes(out: &mut impl Write, enabled: bool) -> io::Result<()> {
    for code in [
        DecPrivateModeCode::BracketedPaste,
        DecPrivateModeCode::FocusTracking,
        DecPrivateModeCode::Theme,
    ] {
        write!(out, "{}", private_mode(code, enabled))?;
    }
    Ok(())
}

fn leave_terminal_modes(out: &mut impl Write) -> io::Result<()> {
    // 在切回主屏前清理工作台，忽略备用屏幕请求的终端也能把干净的行交还给 Shell。
    out.write_all(b"\x1b[0m\x1b[2J\x1b[H")?;
    if is_linux_console() {
        out.write_all(b"\x1b[?25h")?;
        return out.flush();
    }
    write!(
        out,
        "{END_SYNCHRONIZED_OUTPUT}{}",
        Csi::Keyboard(Keyboard::PopFlags(1))
    )?;
    write_input_modes(out, false)?;
    write_mouse_modes(out, false)?;
    write!(
        out,
        "{}{}",
        private_mode(DecPrivateModeCode::ClearAndEnableAlternateScreen, false),
        private_mode(DecPrivateModeCode::ShowCursor, true)
    )?;
    out.flush()
}

fn clear_status() {
    emit_terminal_progress(false);
    emit_program_status(ProgramStatusState::Clear, None, None);
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TerminalGraphicsCaps {
    pub kitty: bool,
    pub sixel: bool,
    pub cell_size: Option<(u16, u16)>,
}

/// 同步探测用；调用者在 EINTR 后按原截止时间重新计算等待时间。
#[cfg(unix)]
pub fn read_tty_chunk(
    fd: std::os::fd::BorrowedFd<'_>,
    buf: &mut [u8],
    wait_ms: i32,
) -> io::Result<usize> {
    use std::os::fd::AsRawFd;
    let mut pfd = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: pfd 是唯一一个可写条目，fd 在本次调用期间有效。
    let ready = unsafe { libc::poll(&mut pfd, 1 as libc::nfds_t, wait_ms) };
    if ready < 0 {
        return Err(io::Error::last_os_error());
    }
    if ready == 0 || pfd.revents & libc::POLLIN == 0 {
        return Ok(0);
    }
    // SAFETY: 容量来自同一可写切片，read 不持有指针。
    let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
    if n < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(n as usize)
    }
}

/// 在 raw mode 下以单次原子批量探测终端配色（OSC 10/11/4）、图形协议（Kitty/Sixel）与单元格像素尺寸。
/// 全部 OSC 查询使用 ST (`ESC \`) 终止以避免迟到回复产生 BEL (`Ctrl+G`)，并以单一 DA1 作为结束哨兵。
#[cfg(unix)]
pub fn probe_terminal_capabilities(timeout: Duration) -> (TerminalColors, TerminalGraphicsCaps) {
    use std::os::fd::AsFd;

    let skip_kitty_sixel = std::env::var_os("WEZTERM_EXECUTABLE").is_some_and(|s| !s.is_empty())
        || std::env::var_os("KONSOLE_VERSION").is_some_and(|s| !s.is_empty());

    let mut out = io::stdout();
    let mut query = String::from(QUERY_TERMINAL_COLORS);
    for slot in 0..16u8 {
        query.push_str(&format!("\x1b]4;{slot};?\x1b\\"));
    }
    if !skip_kitty_sixel {
        query.push_str("\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\");
    }
    query.push_str("\x1b[16t\x1b[c");
    if out.write_all(query.as_bytes()).is_err() || out.flush().is_err() {
        return (TerminalColors::default(), TerminalGraphicsCaps::default());
    }

    let stdin = io::stdin();
    let fd = stdin.as_fd();
    let deadline = Instant::now() + timeout;
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];

    const MAX_REPLY: usize = 64 * 1024;
    let mut saw_da1 = false;
    while Instant::now() < deadline && buf.len() < MAX_REPLY {
        let rem_ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .min(i32::MAX as u128) as i32;
        let wait_ms = if saw_da1 {
            // DA1 之后短暂静默抽干，防止异步/分片回复泄漏到 EventStream
            let s = String::from_utf8_lossy(&buf);
            let grace = if s.contains("10;rgb:") { 5 } else { 25 };
            rem_ms.min(grace)
        } else {
            rem_ms
        };
        let limit = chunk.len().min(MAX_REPLY - buf.len());
        match read_tty_chunk(fd, &mut chunk[..limit], wait_ms) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
        if !saw_da1 && find_da1_params(&String::from_utf8_lossy(&buf)).is_some() {
            saw_da1 = true;
        }
    }

    let raw = String::from_utf8_lossy(&buf);
    let colors = parse_osc_colors_response(&raw);
    let graphics = parse_graphics_caps_response(&raw, skip_kitty_sixel);
    (colors, graphics)
}

#[cfg(not(unix))]
pub fn probe_terminal_capabilities(_timeout: Duration) -> (TerminalColors, TerminalGraphicsCaps) {
    (TerminalColors::default(), TerminalGraphicsCaps::default())
}

fn find_da1_params(raw: &str) -> Option<&str> {
    let mut rest = raw;
    while let Some(pos) = rest.find("\x1b[?") {
        rest = &rest[pos + 3..];
        if let Some(end) = rest.find('c') {
            let params = &rest[..end];
            if !params.is_empty() && params.bytes().all(|b| b.is_ascii_digit() || b == b';') {
                return Some(params);
            }
        }
    }
    None
}

fn parse_graphics_caps_response(raw: &str, skip_kitty_sixel: bool) -> TerminalGraphicsCaps {
    let kitty = !skip_kitty_sixel && raw.contains("_Gi=31;OK");
    let sixel = !skip_kitty_sixel
        && find_da1_params(raw).is_some_and(|params| params.split(';').any(|p| p == "4"));
    let cell_size = parse_cell_size_response(raw);
    TerminalGraphicsCaps {
        kitty,
        sixel,
        cell_size,
    }
}

fn parse_cell_size_response(raw: &str) -> Option<(u16, u16)> {
    let mut rest = raw;
    while let Some(pos) = rest.find("\x1b[6;") {
        rest = &rest[pos + 4..];
        if let Some(end) = rest.find('t') {
            let mut parts = rest[..end].split(';');
            if let (Some(h_s), Some(w_s), None) = (parts.next(), parts.next(), parts.next())
                && let (Ok(h), Ok(w)) = (h_s.parse::<u16>(), w_s.parse::<u16>())
                && w > 0
                && h > 0
            {
                return Some((w, h));
            }
        }
    }
    None
}

fn fallback_cell_size(ws: WindowSize) -> Option<(u16, u16)> {
    let w = ws.pixel_width?.checked_div(ws.cols)?;
    let h = ws.pixel_height?.checked_div(ws.rows)?;
    (w > 0 && h > 0).then_some((w, h))
}

pub fn parse_osc_colors_response(raw: &str) -> TerminalColors {
    let mut result = TerminalColors::default();
    if let Some(rgb) = extract_osc_rgb(raw, "10;rgb:") {
        result.foreground = Some(rgb);
    }
    if let Some(rgb) = extract_osc_rgb(raw, "11;rgb:") {
        result.background = Some(rgb);
    }
    let mut pal = [
        Rgb8::new(0, 0, 0),
        Rgb8::new(205, 49, 49),
        Rgb8::new(13, 188, 121),
        Rgb8::new(229, 229, 16),
        Rgb8::new(36, 114, 200),
        Rgb8::new(188, 63, 188),
        Rgb8::new(17, 168, 205),
        Rgb8::new(229, 229, 229),
        Rgb8::new(102, 102, 102),
        Rgb8::new(241, 76, 76),
        Rgb8::new(35, 209, 139),
        Rgb8::new(245, 245, 67),
        Rgb8::new(59, 142, 234),
        Rgb8::new(214, 112, 214),
        Rgb8::new(41, 184, 219),
        Rgb8::new(255, 255, 255),
    ];
    let mut any_pal = false;
    for (idx, dst) in pal.iter_mut().enumerate() {
        let prefix = format!("4;{idx};rgb:");
        if let Some(rgb) = extract_osc_rgb(raw, &prefix) {
            *dst = rgb;
            any_pal = true;
        }
    }
    if any_pal {
        result.palette = Some(pal);
    }
    result
}

fn extract_osc_rgb(raw: &str, prefix: &str) -> Option<Rgb8> {
    let pos = raw.find(prefix)?;
    let rest = &raw[pos + prefix.len()..];
    let end = rest.find(['\x07', '\x1b']).unwrap_or(rest.len());
    let body = &rest[..end];
    let mut comps = body.split('/');
    let r = parse_hex_component(comps.next()?)?;
    let g = parse_hex_component(comps.next()?)?;
    let b = parse_hex_component(comps.next()?)?;
    Some(Rgb8::new(r, g, b))
}

fn parse_hex_component(hex: &str) -> Option<u8> {
    let trimmed = hex.trim();
    if trimmed.is_empty() {
        return None;
    }
    let val = u16::from_str_radix(trimmed, 16).ok()?;
    Some(match trimmed.len() {
        1 => (val * 17) as u8,
        2 => val as u8,
        3 | 4 => (val >> 8) as u8,
        _ => return None,
    })
}

/// RAII 终端守卫：支持全屏进入、鼠标追踪开关与外部编辑器挂起恢复。
pub struct TerminalGuard {
    terminal: PlatformTerminal,
    pub probed_colors: TerminalColors,
    pub probed_graphics: TerminalGraphicsCaps,
}

impl TerminalGuard {
    pub fn enter(mouse_capture: bool) -> io::Result<Self> {
        let mut terminal = PlatformTerminal::new()?;
        terminal.set_panic_hook(|out| {
            clear_status();
            let _ = leave_terminal_modes(out);
        });
        terminal.enter_raw_mode()?;
        // 探测完成前不启用主题通知，也不启动事件读取线程。
        let (probed_colors, mut probed_graphics) = if is_linux_console() {
            (TerminalColors::default(), TerminalGraphicsCaps::default())
        } else {
            probe_terminal_capabilities(Duration::from_millis(250))
        };
        if probed_graphics.cell_size.is_none() {
            probed_graphics.cell_size = terminal.get_dimensions().ok().and_then(fallback_cell_size);
        }
        let mut guard = Self {
            terminal,
            probed_colors,
            probed_graphics,
        };
        guard.apply_terminal_modes(mouse_capture)?;
        Ok(guard)
    }

    pub fn event_reader(&self) -> EventReader {
        self.terminal.event_reader()
    }

    pub fn dimensions(&self) -> io::Result<WindowSize> {
        self.terminal.get_dimensions()
    }

    fn apply_terminal_modes(&mut self, mouse_capture: bool) -> io::Result<()> {
        if is_linux_console() {
            return Ok(());
        }
        let out = &mut self.terminal;
        write!(
            out,
            "{}",
            private_mode(DecPrivateModeCode::ClearAndEnableAlternateScreen, true)
        )?;
        write_mouse_modes(out, mouse_capture)?;
        write_input_modes(out, true)?;
        let flags = KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES
            | KittyKeyboardFlags::REPORT_EVENT_TYPES
            | KittyKeyboardFlags::REPORT_ALTERNATE_KEYS;
        write!(out, "{}", Csi::Keyboard(Keyboard::PushFlags(flags)))?;
        out.flush()
    }

    pub fn set_mouse_capture_enabled(&mut self, enabled: bool) -> io::Result<()> {
        if is_linux_console() {
            return Ok(());
        }
        write_mouse_modes(&mut self.terminal, enabled)?;
        self.terminal.flush()
    }

    pub fn suspend_for_external_editor(&mut self) -> io::Result<()> {
        // 即使输出失败也必须恢复原始 termios。
        let result = leave_terminal_modes(&mut self.terminal);
        result.and(self.terminal.enter_cooked_mode())
    }

    pub fn resume_after_external_editor(&mut self, mouse_capture: bool) -> io::Result<()> {
        self.terminal.enter_raw_mode()?;
        self.apply_terminal_modes(mouse_capture)
    }

    pub fn restore_terminal(&mut self) {
        clear_status();
        let _ = self.suspend_for_external_editor();
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            self.restore_terminal();
        }
    }
}
