//! 终端原始模式、同步输出（BSU/ESU）、Kitty 键盘增强、OSC 7501/9;4 状态协议与 OSC 11 探测。

use std::io::{self, Write};
use std::sync::Once;
use std::time::{Duration, Instant};

use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

use crate::theme::{Rgb8, TerminalColors};

pub const BEGIN_SYNCHRONIZED_OUTPUT: &str = "\x1b[?2026h";
pub const END_SYNCHRONIZED_OUTPUT: &str = "\x1b[?2026l";
pub const ENABLE_COLOR_SCHEME_NOTIFY: &str = "\x1b[?2031h";
pub const DISABLE_COLOR_SCHEME_NOTIFY: &str = "\x1b[?2031l";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScreenMode {
    #[default]
    Fullscreen,
    Inline,
}

impl ScreenMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fullscreen => "fullscreen",
            Self::Inline => "inline",
        }
    }
}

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
    if matches!(
        std::env::var("MIZAR_TUI_PROGRAM_STATUS").as_deref(),
        Ok("0" | "false")
    ) {
        return;
    }
    write_stdout_flush(format_osc_7501(state, kind, message).as_bytes());
}

/// 生成 OSC 9;4 终端标签页进度指示（`active=true` 为不确定脉冲，`false` 为清除）。
pub fn emit_terminal_progress(active: bool) {
    let seq = if active {
        "\x1b]9;4;3\x07"
    } else {
        "\x1b]9;4;0\x07"
    };
    write_stdout_flush(seq.as_bytes());
}

/// 包裹同步输出序列（CSI ? 2026 h / l）以消除流式高刷或 resize 闪烁。
pub fn write_begin_sync() {
    let _ = io::stdout().write_all(BEGIN_SYNCHRONIZED_OUTPUT.as_bytes());
}

pub fn write_end_sync() {
    write_stdout_flush(END_SYNCHRONIZED_OUTPUT.as_bytes());
}

fn leave_terminal_modes(out: &mut io::Stdout) {
    let _ = disable_raw_mode();
    let _ = execute!(
        out,
        PopKeyboardEnhancementFlags,
        DisableFocusChange,
        DisableMouseCapture,
        DisableBracketedPaste,
        LeaveAlternateScreen,
        crossterm::cursor::Show
    );
}

/// 恢复终端到正常状态，保证异常退出或 panic 后终端仍可使用。
pub fn restore_terminal() {
    emit_terminal_progress(false);
    emit_program_status(ProgramStatusState::Clear, None, None);
    let mut out = io::stdout();
    leave_terminal_modes(&mut out);
    let _ = out.write_all(DISABLE_COLOR_SCHEME_NOTIFY.as_bytes());
    let _ = out.flush();
}

/// 安装一次性 panic hook：先恢复终端状态，再输出 panic 信息。
pub fn install_panic_hook() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_terminal();
            prev(info);
        }));
    });
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TerminalGraphicsCaps {
    pub kitty: bool,
    pub sixel: bool,
    pub cell_size: Option<(u16, u16)>,
}

/// 在 raw mode 下以单次原子批量探测终端配色（OSC 10/11/4）、图形协议（Kitty/Sixel）与单元格像素尺寸。
/// 全部 OSC 查询使用 ST (`ESC \`) 终止以避免迟到回复产生 BEL (`Ctrl+G`)，并以单一 DA1 作为结束哨兵。
#[cfg(unix)]
pub fn probe_terminal_capabilities(timeout: Duration) -> (TerminalColors, TerminalGraphicsCaps) {
    use std::os::fd::AsRawFd;

    let skip_kitty_sixel = std::env::var_os("WEZTERM_EXECUTABLE").is_some_and(|s| !s.is_empty())
        || std::env::var_os("KONSOLE_VERSION").is_some_and(|s| !s.is_empty());

    let mut out = io::stdout();
    let mut query = String::from("\x1b]10;?\x1b\\\x1b]11;?\x1b\\");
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
    let fd = stdin.as_raw_fd();
    let deadline = Instant::now() + timeout;
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];

    #[repr(C)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }
    const POLLIN_EVENT: i16 = 0x0001;
    unsafe extern "C" {
        fn poll(
            fds: *mut PollFd,
            nfds: std::os::raw::c_uint,
            timeout: std::os::raw::c_int,
        ) -> std::os::raw::c_int;
        fn read(fd: std::os::raw::c_int, buf: *mut std::os::raw::c_void, count: usize) -> isize;
    }

    let mut saw_da1 = false;
    while Instant::now() < deadline {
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
        let mut pfd = PollFd {
            fd,
            events: POLLIN_EVENT,
            revents: 0,
        };
        let ready = unsafe { poll(&mut pfd, 1, wait_ms) };
        if ready <= 0 {
            break;
        }
        let n = unsafe { read(fd, chunk.as_mut_ptr().cast(), chunk.len()) };
        if n <= 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n as usize]);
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
    (
        TerminalColors::default(),
        TerminalGraphicsCaps {
            kitty: false,
            sixel: false,
            cell_size: fallback_cell_size(),
        },
    )
}

pub fn probe_terminal_colors(timeout: Duration) -> TerminalColors {
    probe_terminal_capabilities(timeout).0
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
    let cell_size = parse_cell_size_response(raw).or_else(fallback_cell_size);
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

fn fallback_cell_size() -> Option<(u16, u16)> {
    let ws = crossterm::terminal::window_size().ok()?;
    if ws.width == 0 || ws.height == 0 || ws.columns == 0 || ws.rows == 0 {
        return None;
    }
    let w = ws.width / ws.columns;
    let h = ws.height / ws.rows;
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

/// RAII 终端守卫：支持 Fullscreen/Inline 双模进入、鼠标追踪开关与外部编辑器挂起恢复。
pub struct TerminalGuard {
    pub probed_colors: TerminalColors,
    pub probed_graphics: TerminalGraphicsCaps,
}

impl TerminalGuard {
    pub fn enter() -> io::Result<Self> {
        Self::enter_with_mode(ScreenMode::Fullscreen, true)
    }

    pub fn enter_with_mode(mode: ScreenMode, mouse_capture: bool) -> io::Result<Self> {
        install_panic_hook();
        enable_raw_mode()?;
        let (probed_colors, probed_graphics) =
            probe_terminal_capabilities(Duration::from_millis(250));

        if let Err(err) = apply_terminal_modes(mode, mouse_capture) {
            let _ = disable_raw_mode();
            return Err(err);
        }
        Ok(Self {
            probed_colors,
            probed_graphics,
        })
    }
}

pub fn apply_terminal_modes(mode: ScreenMode, mouse_capture: bool) -> io::Result<()> {
    let mut out = io::stdout();
    match mode {
        ScreenMode::Fullscreen => {
            execute!(out, EnterAlternateScreen)?;
            if mouse_capture {
                execute!(out, EnableMouseCapture)?;
            } else {
                execute!(out, DisableMouseCapture)?;
            }
        }
        ScreenMode::Inline => {
            execute!(out, LeaveAlternateScreen, DisableMouseCapture)?;
        }
    }
    execute!(out, EnableBracketedPaste, EnableFocusChange)?;
    // Kitty 键盘协议与 CSI 2031 深浅色通知为尽力增强（不支持的终端安全忽略）
    let _ = execute!(
        out,
        PushKeyboardEnhancementFlags(
            KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
                | KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS
        )
    );
    let _ = out.write_all(ENABLE_COLOR_SCHEME_NOTIFY.as_bytes());
    out.flush()
}

/// 切换缓冲区前先弹出当前屏幕的键盘协议标志，避免每次 F3 都叠加一次。
pub fn switch_terminal_modes(mode: ScreenMode, mouse_capture: bool) -> io::Result<()> {
    let _ = execute!(io::stdout(), PopKeyboardEnhancementFlags);
    apply_terminal_modes(mode, mouse_capture)
}

pub fn set_mouse_capture_enabled(enabled: bool) -> io::Result<()> {
    let mut out = io::stdout();
    if enabled {
        execute!(out, EnableMouseCapture)?;
    } else {
        execute!(out, DisableMouseCapture)?;
    }
    out.flush()
}

pub fn suspend_for_external_editor() -> io::Result<()> {
    let mut out = io::stdout();
    leave_terminal_modes(&mut out);
    out.flush()
}

pub fn resume_after_external_editor(mode: ScreenMode, mouse_capture: bool) -> io::Result<()> {
    enable_raw_mode()?;
    apply_terminal_modes(mode, mouse_capture)
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}
