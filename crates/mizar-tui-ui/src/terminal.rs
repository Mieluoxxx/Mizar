//! 终端原始模式、同步输出（BSU/ESU）、Kitty 键盘增强、OSC 7501/9;4 状态协议与 OSC 11 探测。

use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use termina::escape::csi::{
    Csi, DecPrivateMode, DecPrivateModeCode, Keyboard, KittyKeyboardFlags, Mode,
    SetKeyboardFlagsMode,
};
use termina::{EventReader, PlatformTerminal, Terminal, WindowSize};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

use crate::theme::{Rgb8, TerminalColors};

/// 标记当前 TUI 终端是否处于挂起状态（外部编辑器或作业控制暂停），避免后台期间向 stdout 写状态序列。
static TERMINAL_SUSPENDED: AtomicBool = AtomicBool::new(false);

/// 判断当前进程组是否为控制终端的前台进程组；非 Unix 或无控制终端时返回 `true`。
#[cfg(unix)]
pub fn is_foreground_tty() -> bool {
    // SAFETY: tcgetpgrp/getpgrp 为只读 POSIX 查询，无内存副作用且不会触发 SIGTTOU。
    unsafe {
        let pgrp = libc::getpgrp();
        let in_tpgid = libc::tcgetpgrp(libc::STDIN_FILENO);
        if in_tpgid > 0 {
            return in_tpgid == pgrp;
        }
        let out_tpgid = libc::tcgetpgrp(libc::STDOUT_FILENO);
        if out_tpgid > 0 {
            return out_tpgid == pgrp;
        }
    }
    true
}

#[cfg(not(unix))]
pub fn is_foreground_tty() -> bool {
    true
}

/// 在退出/挂起清理期间临时阻塞当前线程的 `SIGTTOU`，防止后台写终端离场序列时在 `TOSTOP` 模式下再次阻塞或自旋。
#[cfg(unix)]
struct SigttouBlockGuard {
    old: libc::sigset_t,
    active: bool,
}

#[cfg(unix)]
impl SigttouBlockGuard {
    fn enter() -> Self {
        // SAFETY: 仅修改当前线程信号掩码，析构时成对恢复旧掩码。
        unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            let mut old: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGTTOU);
            let active = libc::pthread_sigmask(libc::SIG_BLOCK, &set, &mut old) == 0;
            Self { old, active }
        }
    }
}

#[cfg(unix)]
impl Drop for SigttouBlockGuard {
    fn drop(&mut self) {
        if self.active {
            // SAFETY: `old` 由配对的 `pthread_sigmask` 初始化。
            unsafe {
                libc::pthread_sigmask(libc::SIG_SETMASK, &self.old, std::ptr::null_mut());
            }
        }
    }
}

/// 当环境变量 `MIZAR_JOB_CONTROL_LOG` 指定日志文件路径时，追加一条 JSONL 作业控制诊断记录；
/// 未配置时直接短路返回，无任何额外开销或磁盘 I/O。
pub fn log_job_control_event(event: &str, extra: serde_json::Value) {
    static LOG_PATH: std::sync::LazyLock<Option<std::path::PathBuf>> =
        std::sync::LazyLock::new(|| {
            std::env::var_os("MIZAR_JOB_CONTROL_LOG")
                .filter(|v| !v.is_empty())
                .map(std::path::PathBuf::from)
        });
    let Some(path) = LOG_PATH.as_deref() else {
        return;
    };
    let ts_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let thread = std::thread::current()
        .name()
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{:?}", std::thread::current().id()));

    let mut obj = serde_json::Map::new();
    obj.insert("ts_ms".into(), serde_json::json!(ts_ms));
    obj.insert("event".into(), serde_json::json!(event));
    obj.insert("thread".into(), serde_json::json!(thread));
    obj.insert(
        "is_foreground".into(),
        serde_json::json!(is_foreground_tty()),
    );

    #[cfg(unix)]
    // SAFETY: 仅调用只读 POSIX 查询（getpid/getppid/getpgrp/getsid/tcgetpgrp/ttyname_r/tcgetattr）。
    unsafe {
        let pid = libc::getpid();
        let ppid = libc::getppid();
        let pgid = libc::getpgrp();
        let sid = libc::getsid(0);
        let in_tpgid = libc::tcgetpgrp(libc::STDIN_FILENO);
        let tpgid = if in_tpgid > 0 {
            in_tpgid
        } else {
            libc::tcgetpgrp(libc::STDOUT_FILENO)
        };
        obj.insert("pid".into(), serde_json::json!(pid));
        obj.insert("ppid".into(), serde_json::json!(ppid));
        obj.insert("pgid".into(), serde_json::json!(pgid));
        obj.insert("sid".into(), serde_json::json!(sid));
        obj.insert("tpgid".into(), serde_json::json!(tpgid));

        let mut tty_buf = [0 as libc::c_char; 128];
        if libc::ttyname_r(libc::STDIN_FILENO, tty_buf.as_mut_ptr(), tty_buf.len()) == 0 {
            let tty = std::ffi::CStr::from_ptr(tty_buf.as_ptr())
                .to_string_lossy()
                .into_owned();
            obj.insert("tty".into(), serde_json::json!(tty));
        }

        let mut termios: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(libc::STDIN_FILENO, &mut termios) == 0 {
            obj.insert(
                "termios".into(),
                serde_json::json!({
                    "icanon": (termios.c_lflag & libc::ICANON) != 0,
                    "isig": (termios.c_lflag & libc::ISIG) != 0,
                    "echo": (termios.c_lflag & libc::ECHO) != 0,
                    "tostop": (termios.c_lflag & libc::TOSTOP) != 0,
                }),
            );
        }
    }

    if let serde_json::Value::Object(map) = extra {
        obj.extend(map);
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(file, "{}", serde_json::Value::Object(obj));
    }
}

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

fn write_stdout_flush_raw(bytes: &[u8]) {
    let mut out = io::stdout();
    let _ = out.write_all(bytes);
    let _ = out.flush();
}

fn write_stdout_flush(bytes: &[u8]) {
    if TERMINAL_SUSPENDED.load(Ordering::Relaxed) || !is_foreground_tty() {
        return;
    }
    write_stdout_flush_raw(bytes);
}

fn program_status_enabled() -> bool {
    !(is_linux_console()
        || matches!(
            std::env::var("MIZAR_TUI_PROGRAM_STATUS").as_deref(),
            Ok("0" | "false")
        ))
}

pub fn emit_program_status(state: ProgramStatusState, kind: Option<&str>, message: Option<&str>) {
    if !program_status_enabled() {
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

fn leave_terminal_modes(out: &mut impl Write, pop_keyboard_flags: bool) -> io::Result<()> {
    // 在切回主屏前清理工作台，忽略备用屏幕请求的终端也能把干净的行交还给 Shell。
    out.write_all(b"\x1b[0m\x1b[2J\x1b[H")?;
    if is_linux_console() {
        out.write_all(b"\x1b[?25h")?;
        return out.flush();
    }
    out.write_all(END_SYNCHRONIZED_OUTPUT.as_bytes())?;
    if pop_keyboard_flags {
        write!(out, "{}", Csi::Keyboard(Keyboard::PopFlags(1)))?;
    }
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

fn clear_status_now() {
    if !is_linux_console() {
        write_stdout_flush_raw(b"\x1b]9;4;0\x07");
    }
    if program_status_enabled() {
        write_stdout_flush_raw(format_osc_7501(ProgramStatusState::Clear, None, None).as_bytes());
    }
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
pub fn probe_terminal_capabilities(timeout: Duration) -> (TerminalColors, TerminalGraphicsCaps) {
    let (colors, graphics, _) = probe_terminal_capabilities_with_rtt(timeout);
    (colors, graphics)
}

#[cfg(unix)]
fn probe_terminal_capabilities_with_rtt(
    timeout: Duration,
) -> (TerminalColors, TerminalGraphicsCaps, Option<Duration>) {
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
    let started = Instant::now();
    if out.write_all(query.as_bytes()).is_err() || out.flush().is_err() {
        return (
            TerminalColors::default(),
            TerminalGraphicsCaps::default(),
            None,
        );
    }

    let stdin = io::stdin();
    let fd = stdin.as_fd();
    let deadline = started + timeout;
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];

    const MAX_REPLY: usize = 64 * 1024;
    let mut da1_rtt = None;
    while Instant::now() < deadline && buf.len() < MAX_REPLY {
        let rem_ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .min(i32::MAX as u128) as i32;
        let wait_ms = if da1_rtt.is_some() {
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
        if da1_rtt.is_none() && find_da1_params(&String::from_utf8_lossy(&buf)).is_some() {
            da1_rtt = Some(started.elapsed());
        }
    }

    let raw = String::from_utf8_lossy(&buf);
    let colors = parse_osc_colors_response(&raw);
    let graphics = parse_graphics_caps_response(&raw, skip_kitty_sixel);
    (colors, graphics, da1_rtt)
}

#[cfg(not(unix))]
fn probe_terminal_capabilities_with_rtt(
    _timeout: Duration,
) -> (TerminalColors, TerminalGraphicsCaps, Option<Duration>) {
    (
        TerminalColors::default(),
        TerminalGraphicsCaps::default(),
        None,
    )
}

/// 仅在低延迟本地/快链路且仍位于前台 raw mode 时，在退场禁用鼠标/Kitty 协议后发一次 DA1 哨兵，
/// 抽干终端处理关闭指令前已在途的鼠标移动与 key-release 字节，避免残留字符漏入 Shell（参考 Neovim #31885）。
#[cfg(unix)]
fn drain_pending_input_with_da1(out: &mut impl Write, startup_rtt: Duration) {
    use std::os::fd::AsFd;

    if out.write_all(b"\x1b[c").is_err() || out.flush().is_err() {
        return;
    }
    let stdin = io::stdin();
    let fd = stdin.as_fd();
    let budget = startup_rtt
        .saturating_mul(4)
        .clamp(Duration::from_millis(25), Duration::from_millis(120));
    let deadline = Instant::now() + budget;
    let mut buf = Vec::with_capacity(256);
    let mut chunk = [0u8; 1024];
    const MAX_DRAIN: usize = 16 * 1024;
    while Instant::now() < deadline && buf.len() < MAX_DRAIN {
        let rem_ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .min(i32::MAX as u128) as i32;
        if rem_ms <= 0 {
            break;
        }
        let limit = chunk.len().min(MAX_DRAIN - buf.len());
        match read_tty_chunk(fd, &mut chunk[..limit], rem_ms) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
        if find_da1_params(&String::from_utf8_lossy(&buf)).is_some() {
            break;
        }
    }
}

#[cfg(not(unix))]
fn drain_pending_input_with_da1(_out: &mut impl Write, _startup_rtt: Duration) {}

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

/// RAII 终端守卫：支持全屏进入、鼠标追踪开关、外部编辑器切换与 Unix 作业控制挂起恢复。
pub struct TerminalGuard {
    terminal: PlatformTerminal,
    pub probed_colors: TerminalColors,
    pub probed_graphics: TerminalGraphicsCaps,
    da1_rtt: Option<Duration>,
    modes_active: bool,
    keyboard_flags_pushed: bool,
}

impl TerminalGuard {
    pub fn enter(mouse_capture: bool) -> io::Result<Self> {
        TERMINAL_SUSPENDED.store(false, Ordering::Relaxed);
        let mut terminal = PlatformTerminal::new()?;
        terminal.set_panic_hook(|out| {
            TERMINAL_SUSPENDED.store(true, Ordering::Relaxed);
            clear_status_now();
            let _ = leave_terminal_modes(out, true);
        });
        terminal.enter_raw_mode()?;
        // 探测完成前不启用主题通知，也不启动事件读取线程。
        let (probed_colors, mut probed_graphics, da1_rtt) = if is_linux_console() {
            (
                TerminalColors::default(),
                TerminalGraphicsCaps::default(),
                None,
            )
        } else {
            probe_terminal_capabilities_with_rtt(Duration::from_millis(250))
        };
        if probed_graphics.cell_size.is_none() {
            probed_graphics.cell_size = terminal.get_dimensions().ok().and_then(fallback_cell_size);
        }
        let mut guard = Self {
            terminal,
            probed_colors,
            probed_graphics,
            da1_rtt,
            modes_active: false,
            keyboard_flags_pushed: false,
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
            self.modes_active = true;
            self.terminal.write_all(b"\x1b[0m\x1b[2J\x1b[H")?;
            return self.terminal.flush();
        }
        let out = &mut self.terminal;
        write!(
            out,
            "{}",
            private_mode(DecPrivateModeCode::ClearAndEnableAlternateScreen, true)
        )?;
        // 重置残留 SGR 属性并清空画布，避免 Shell 提示符或前序颜色污染恢复后的首帧。
        out.write_all(b"\x1b[0m\x1b[2J\x1b[H")?;
        write_mouse_modes(out, mouse_capture)?;
        write_input_modes(out, true)?;
        let flags = KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES
            | KittyKeyboardFlags::REPORT_EVENT_TYPES
            | KittyKeyboardFlags::REPORT_ALTERNATE_KEYS;
        if self.keyboard_flags_pushed {
            // 未经过常规离场（如不可捕获的 SIGSTOP 或外部重置）恢复时，用 SetFlags 幂等覆写，
            // 避免重复 PushFlags 造成 Kitty 键盘协议栈失衡。
            write!(
                out,
                "{}",
                Csi::Keyboard(Keyboard::SetFlags {
                    flags,
                    mode: SetKeyboardFlagsMode::AssignAll,
                })
            )?;
        } else {
            write!(out, "{}", Csi::Keyboard(Keyboard::PushFlags(flags)))?;
            self.keyboard_flags_pushed = true;
        }
        self.modes_active = true;
        out.flush()
    }

    pub fn set_mouse_capture_enabled(&mut self, enabled: bool) -> io::Result<()> {
        if is_linux_console() || !self.modes_active {
            return Ok(());
        }
        write_mouse_modes(&mut self.terminal, enabled)?;
        self.terminal.flush()
    }

    fn leave_modes_guarded(&mut self, restore_cooked: bool) -> io::Result<()> {
        #[cfg(unix)]
        let _sigttou = SigttouBlockGuard::enter();
        TERMINAL_SUSPENDED.store(true, Ordering::Relaxed);
        let result = if self.modes_active {
            clear_status_now();
            let res = leave_terminal_modes(&mut self.terminal, self.keyboard_flags_pushed);
            self.modes_active = false;
            self.keyboard_flags_pushed = false;
            if restore_cooked
                && !is_linux_console()
                && is_foreground_tty()
                && let Some(rtt) = self.da1_rtt.filter(|&d| d <= Duration::from_millis(50))
            {
                drain_pending_input_with_da1(&mut self.terminal, rtt);
            }
            res
        } else {
            Ok(())
        };
        if restore_cooked {
            // 即使输出失败也必须恢复原始 termios。
            result.and(self.terminal.enter_cooked_mode())
        } else {
            result
        }
    }

    fn resume_terminal(&mut self, mouse_capture: bool) -> io::Result<()> {
        self.terminal.enter_raw_mode()?;
        self.apply_terminal_modes(mouse_capture)?;
        TERMINAL_SUSPENDED.store(false, Ordering::Relaxed);
        Ok(())
    }

    pub fn suspend_for_external_editor(&mut self) -> io::Result<()> {
        self.leave_modes_guarded(true)
    }

    pub fn resume_after_external_editor(&mut self, mouse_capture: bool) -> io::Result<()> {
        self.resume_terminal(mouse_capture)
    }

    /// 收到作业控制挂起信号时安全退场：清理终端输入协议并按前台归属恢复 cooked mode。
    pub fn suspend_for_job_control(&mut self) -> io::Result<()> {
        self.leave_modes_guarded(is_foreground_tty())
    }

    /// 进程重新回到前台并收到 SIGCONT 时强制重入 Raw Mode 与终端输入协议。
    pub fn resume_from_job_control(&mut self, mouse_capture: bool) -> io::Result<()> {
        self.resume_terminal(mouse_capture)
    }

    pub fn restore_terminal(&mut self) {
        let _ = self.leave_modes_guarded(is_foreground_tty());
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            self.restore_terminal();
        }
    }
}
