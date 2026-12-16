//! 托管工具排在搜索路径末尾，以保留用户已有工具链的优先级。

use std::ffi::{OsStr, OsString};
#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use mizar_jobs::{JobRegistry, JobSettlement, OwnerToken, StopReason};
use mizar_tools::truncate::{
    BASH_MAX_BYTES, BASH_MAX_LINE_BYTES, BASH_MAX_LINES, TruncatedBy, create_temp_output_file,
    format_size, join_head_tail_lines, slice_utf8_head, slice_utf8_tail, truncate_head_tail,
    truncate_line_bytes, write_temp_bytes,
};
use mizar_tools::{ToolAnnotations, ToolDefinition, ToolExecutionMode, ToolOutput};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufWriter};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::managed_bins::mizar_bin_dir;

pub const DEFAULT_BASH_TIMEOUT_SECS: f64 = 120.0;
pub const MAX_BASH_TIMEOUT_SECS: f64 = 600.0;

const BASH_UPDATE_THROTTLE: Duration = Duration::from_millis(120);
const PREVIEW_MAX_BYTES: usize = 8 * 1024;
const PREVIEW_MAX_LINES: usize = 40;
const SPILL_THRESHOLD_BYTES: usize = 64 * 1024;
const BASH_STRUCTURED_MAX_BYTES: usize = 1024 * 1024;
const HEAD_CAPTURE_CAP: usize = 32 * 1024;
const TAIL_CAPTURE_CAP: usize = 32 * 1024;
const POST_EXIT_DRAIN_GRACE: Duration = Duration::from_millis(200);

/// 固定优先使用 POSIX 兼容 shell，避免继承用户交互式 `fish`/`nu`/`csh` 导致语法失败。
pub fn resolve_shell() -> String {
    for candidate in ["/bin/bash", "/usr/bin/bash", "/bin/sh"] {
        if Path::new(candidate).exists() {
            return candidate.to_string();
        }
    }
    if let Ok(sh) = std::env::var("SHELL")
        && !sh.trim().is_empty()
    {
        return sh;
    }
    "/bin/sh".to_string()
}

/// 将 `extra` 目录追加到 `PATH` 末尾（若尚未存在），确保用户原有工具链始终优先。
pub(crate) fn append_path_if_missing(current_path: Option<&OsStr>, extra: &Path) -> OsString {
    let mut dirs: Vec<PathBuf> = current_path
        .map(std::env::split_paths)
        .into_iter()
        .flatten()
        .filter(|p| !p.as_os_str().is_empty())
        .collect();
    if !dirs.iter().any(|p| p == extra) {
        dirs.push(extra.to_path_buf());
    }
    std::env::join_paths(dirs).unwrap_or_else(|_| {
        current_path
            .map(OsStr::to_os_string)
            .unwrap_or_else(|| extra.as_os_str().to_os_string())
    })
}

pub(crate) fn clamp_tool_timeout(timeout_secs: Option<f64>) -> Result<f64, String> {
    match timeout_secs {
        Some(secs) if !secs.is_finite() || secs <= 0.0 => {
            Err("timeoutMs must be a positive number".into())
        }
        Some(secs) => Ok(secs.min(MAX_BASH_TIMEOUT_SECS)),
        None => Ok(DEFAULT_BASH_TIMEOUT_SECS),
    }
}

/// 为非交互子进程创建独立会话与进程组（`PGID == child PID`）并脱离宿主控制终端；
/// 仅在 `setsid(2)` 返回 `EPERM` 时回退 `setpgid(0, 0)`，防止子进程及后台孙进程访问 `/dev/tty` 或干扰前台进程组。
pub fn detach_controlling_tty(cmd: &mut Command) {
    #[cfg(unix)]
    // SAFETY: setsid(2) 与 setpgid(2) 均为 POSIX 异步信号安全调用。
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EPERM) {
                    if libc::setpgid(0, 0) == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                } else {
                    return Err(err);
                }
            }
            Ok(())
        });
    }
    #[cfg(not(unix))]
    let _ = cmd;
}

fn log_bash_job_control(event: &str, extra: Value) {
    static LOG_PATH: std::sync::LazyLock<Option<PathBuf>> = std::sync::LazyLock::new(|| {
        std::env::var_os("MIZAR_JOB_CONTROL_LOG")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    });
    let Some(path) = LOG_PATH.as_deref() else {
        return;
    };
    let ts_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    #[cfg(unix)]
    let (pid, pgid, tpgid) = unsafe {
        let t = libc::tcgetpgrp(libc::STDIN_FILENO);
        let t = if t > 0 {
            t
        } else {
            libc::tcgetpgrp(libc::STDOUT_FILENO)
        };
        (libc::getpid(), libc::getpgrp(), t)
    };
    #[cfg(not(unix))]
    let (pid, pgid, tpgid) = (std::process::id() as i32, -1i32, -1i32);

    let mut obj = serde_json::Map::new();
    obj.insert("ts_ms".into(), json!(ts_ms));
    obj.insert("event".into(), json!(event));
    obj.insert("pid".into(), json!(pid));
    obj.insert("pgid".into(), json!(pgid));
    obj.insert("tpgid".into(), json!(tpgid));
    if let Value::Object(map) = extra {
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
        use std::io::Write as _;
        let line = format!("{}\n", Value::Object(obj));
        let _ = file.write_all(line.as_bytes());
    }
}

pub fn kill_process_tree(child: &mut tokio::process::Child) {
    let _ = force_stop(child);
}

fn force_stop(child: &mut tokio::process::Child) -> bool {
    #[cfg(unix)]
    if let Some(pgid) = child
        .id()
        .and_then(|pid| libc::pid_t::try_from(pid).ok())
        .filter(|p| *p > 1)
    {
        // SAFETY: 只向仍由调用方持有、尚未回收的独立进程组发信号。
        if unsafe { libc::kill(-pgid, libc::SIGKILL) } == 0
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        {
            return true;
        }
        let error = std::io::Error::last_os_error();
        #[cfg(target_os = "macos")]
        if error.raw_os_error() == Some(libc::EPERM) {
            // Darwin 在组内仅剩待回收的组长时也可能返回 EPERM。回收前先确认组内无其他成员。
            let mut members = [0 as libc::pid_t; 2];
            // SAFETY: 缓冲区为两个 pid_t，传入字节数与实际容量一致。
            let count = unsafe {
                libc::proc_listpgrppids(
                    pgid,
                    members.as_mut_ptr().cast(),
                    std::mem::size_of_val(&members) as i32,
                )
            };
            if (count == 0 || (count == 1 && members[0] == pgid))
                && matches!(child.try_wait(), Ok(Some(_)))
            {
                return true;
            }
        }
        log_bash_job_control(
            "bash_group_stop_failed",
            json!({"pgid":pgid,"error":error.to_string()}),
        );
        let _ = child.start_kill();
        return false;
    }
    child.start_kill().is_ok()
}

struct ProcessGroupGuard(tokio::process::Child);

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        if self.0.id().is_some() {
            kill_process_tree(&mut self.0);
        }
    }
}

/// 有界输出收集器：<= 64KB 留存内存，超出立即转流式落盘防 OOM，同时维护首/尾 32KB 滑动窗口实现 O(1) 预览。
#[derive(Default)]
struct OutputCollector {
    in_mem: Vec<u8>,
    head_buf: Vec<u8>,
    tail_buf: Vec<u8>,
    spill: Option<(PathBuf, BufWriter<tokio::fs::File>)>,
    spill_error: Option<std::io::Error>,
    total_bytes: usize,
    total_newlines: usize,
    last_byte: Option<u8>,
}

impl OutputCollector {
    async fn push(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        self.total_bytes = self.total_bytes.saturating_add(chunk.len());
        self.total_newlines = self
            .total_newlines
            .saturating_add(chunk.iter().filter(|&&b| b == b'\n').count());
        self.last_byte = chunk.last().copied();

        if self.head_buf.len() < HEAD_CAPTURE_CAP {
            let take = (HEAD_CAPTURE_CAP - self.head_buf.len()).min(chunk.len());
            self.head_buf.extend_from_slice(&chunk[..take]);
        }

        if chunk.len() >= TAIL_CAPTURE_CAP {
            self.tail_buf.clear();
            self.tail_buf
                .extend_from_slice(&chunk[chunk.len() - TAIL_CAPTURE_CAP..]);
        } else {
            self.tail_buf.extend_from_slice(chunk);
            if self.tail_buf.len() >= TAIL_CAPTURE_CAP * 2 {
                let drop_n = self.tail_buf.len() - TAIL_CAPTURE_CAP;
                self.tail_buf.drain(..drop_n);
            }
        }

        if self.spill_error.is_some() {
            return;
        }
        if let Some((_, file)) = &mut self.spill {
            self.spill_error = file.write_all(chunk).await.err();
            return;
        }

        if self.in_mem.len() + chunk.len() <= SPILL_THRESHOLD_BYTES {
            self.in_mem.extend_from_slice(chunk);
            return;
        }

        // 超过阈值时迁移到流式临时文件并释放 in_mem，防止百 MB 输出 OOM。
        self.spill_error = async {
            let (path, file) = create_temp_output_file("mizar-bash-").await?;
            let mut file = BufWriter::with_capacity(256 * 1024, file);
            file.write_all(&self.in_mem).await?;
            file.write_all(chunk).await?;
            self.spill = Some((path, file));
            Ok::<_, std::io::Error>(())
        }
        .await
        .err();
        self.in_mem.clear();
        self.in_mem.shrink_to_fit();
    }

    fn preview_tail(&self) -> String {
        let tail_start = self.tail_buf.len().saturating_sub(TAIL_CAPTURE_CAP);
        let tail_slice = &self.tail_buf[tail_start..];
        let lossy = String::from_utf8_lossy(tail_slice);
        let mut bytes = 0;
        for (i, line) in lossy.rsplit('\n').take(PREVIEW_MAX_LINES).enumerate() {
            let next = bytes + line.len() + usize::from(i != 0);
            if next > PREVIEW_MAX_BYTES {
                if i == 0 {
                    return slice_utf8_tail(line, PREVIEW_MAX_BYTES).to_owned();
                }
                break;
            }
            bytes = next;
        }
        lossy[lossy.len() - bytes..].to_owned()
    }

    fn total_lines_estimate(&self) -> usize {
        if self.total_bytes == 0 {
            0
        } else if self.last_byte == Some(b'\n') {
            self.total_newlines.max(1)
        } else {
            self.total_newlines + 1
        }
    }
}

fn format_spilled_head_tail(
    head_buf: &[u8],
    tail_buf: &[u8],
    total_lines: usize,
) -> (String, usize, Option<TruncatedBy>) {
    let head_str = String::from_utf8_lossy(head_buf);
    // head_buf 可能在中间行字节边界被截断，丢弃末段不完整行（除非整段只有这一行）。
    let head_complete = match head_str.rfind('\n') {
        Some(pos) => &head_str[..pos],
        None => head_str.as_ref(),
    };
    let head_lines: Vec<String> = head_complete
        .split('\n')
        .map(|l| truncate_line_bytes(l, BASH_MAX_LINE_BYTES).0)
        .collect();

    let tail_slice = if tail_buf.len() > TAIL_CAPTURE_CAP {
        &tail_buf[tail_buf.len() - TAIL_CAPTURE_CAP..]
    } else {
        tail_buf
    };
    let tail_str = String::from_utf8_lossy(tail_slice);
    let tail_trimmed = tail_str.strip_suffix('\n').unwrap_or(&tail_str);
    // tail_buf 起点可能落在某行中途，丢弃首段残行（除非整段只有一行）。
    let tail_complete = match tail_trimmed.find('\n') {
        Some(pos) => &tail_trimmed[pos + 1..],
        None => tail_trimmed,
    };
    let tail_lines: Vec<String> = tail_complete
        .split('\n')
        .map(|l| truncate_line_bytes(l, BASH_MAX_LINE_BYTES).0)
        .collect();

    let (joined, _, _, omitted, trunc_by) = join_head_tail_lines(
        &head_lines,
        Some(&tail_lines),
        total_lines,
        BASH_MAX_LINES,
        BASH_MAX_BYTES,
    );
    (joined, omitted, trunc_by)
}

async fn read_pipe_opt<R: tokio::io::AsyncRead + Unpin>(
    pipe: &mut Option<R>,
    buf: &mut [u8],
) -> std::io::Result<usize> {
    match pipe.as_mut() {
        Some(s) => s.read(buf).await,
        None => std::future::pending().await,
    }
}

const BASH_CHUNK_FLUSH_BYTES: usize = 16 * 1024;

#[cfg(unix)]
fn unix_signal_name(sig: i32) -> String {
    match sig {
        libc::SIGHUP => "SIGHUP".to_owned(),
        libc::SIGINT => "SIGINT".to_owned(),
        libc::SIGQUIT => "SIGQUIT".to_owned(),
        libc::SIGILL => "SIGILL".to_owned(),
        libc::SIGABRT => "SIGABRT".to_owned(),
        libc::SIGKILL => "SIGKILL".to_owned(),
        libc::SIGSEGV => "SIGSEGV".to_owned(),
        libc::SIGPIPE => "SIGPIPE".to_owned(),
        libc::SIGALRM => "SIGALRM".to_owned(),
        libc::SIGTERM => "SIGTERM".to_owned(),
        other => format!("SIG{other}"),
    }
}

/// 本地 shell 命令执行结果。
#[derive(Debug, Clone)]
pub struct LocalBashResult {
    pub display: String,
    structured_output: String,
    pub truncated_output: String,
    pub truncation_notice: Option<String>,
    pub exit_code: Option<i32>,
    /// 是否真正取得进程退出状态（缺失状态或内部哨兵不算正常退出）。
    pub exit_status_known: bool,
    pub signal: Option<String>,
    pub cancelled: bool,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub truncated: bool,
    pub full_output_path: Option<String>,
}

impl LocalBashResult {
    /// 生成供会话事件与上下文推导使用的输出文本（含截断落盘路径提示，不含重复退出码尾注）。
    pub fn session_output(&self) -> String {
        match &self.truncation_notice {
            Some(note) if self.truncated_output.is_empty() => note.clone(),
            Some(note) => format!("{}\n\n{note}", self.truncated_output),
            None => self.truncated_output.clone(),
        }
    }
}

/// 底层异步执行 Shell 进程，统一流式预览、整棵进程组取消、继承 fd 防挂起与大输出流式落盘。
pub async fn execute_bash_process<F>(
    command: &str,
    cwd: &Path,
    timeout_secs: Option<f64>,
    cancel: CancellationToken,
    on_preview: F,
    managed: bool,
) -> Result<LocalBashResult, String>
where
    F: FnMut(&str) + Send + 'static,
{
    let mut on_preview = on_preview;
    run_bash(
        command,
        cwd,
        timeout_secs,
        cancel,
        Some(move |text: &str, _chunk: &[u8]| on_preview(text)),
        BashEnvironment {
            managed,
            extra_env: &[],
            redaction_pairs: &[],
        },
    )
    .await
}

struct BashEnvironment<'a> {
    managed: bool,
    extra_env: &'a [(String, String)],
    redaction_pairs: &'a [(String, String)],
}

async fn run_bash<F: FnMut(&str, &[u8]) + Send>(
    command: &str,
    cwd: &Path,
    timeout_secs: Option<f64>,
    cancel: CancellationToken,
    on_preview: Option<F>,
    BashEnvironment {
        managed,
        extra_env,
        redaction_pairs,
    }: BashEnvironment<'_>,
) -> Result<LocalBashResult, String> {
    let timeout = checked_timeout(timeout_secs)?;
    if cancel.is_cancelled() {
        return Err("Command aborted".into());
    }
    let process = spawn_shell(command, cwd, managed, extra_env)?;
    supervise(
        process,
        timeout,
        cancel,
        on_preview,
        redaction_pairs.to_vec(),
        None,
    )
    .await?
    .ok_or_else(|| "Foreground process unexpectedly detached".into())
}

fn checked_timeout(seconds: Option<f64>) -> Result<Option<Duration>, String> {
    seconds
        .map(|s| {
            Duration::try_from_secs_f64(s)
                .ok()
                .filter(|t| !t.is_zero() && Instant::now().checked_add(*t).is_some())
                .ok_or_else(|| "timeout must be a positive representable duration".to_owned())
        })
        .transpose()
}

struct RunningJob {
    registry: Arc<JobRegistry>,
    id: String,
    yield_ms: u64,
    receipt: Option<tokio::sync::oneshot::Sender<BackgroundStart>>,
    stop: CancellationToken,
    settled: bool,
}

impl Drop for RunningJob {
    fn drop(&mut self) {
        if !self.settled {
            self.registry.settle(
                &self.id,
                JobSettlement {
                    orphaned: true,
                    output_incomplete: true,
                    ..Default::default()
                },
            );
        }
    }
}

async fn until(deadline: Option<Instant>) {
    match deadline {
        Some(when) => tokio::time::sleep_until(when.into()).await,
        None => std::future::pending().await,
    }
}

struct Capture<F> {
    decoder: mizar_jobs::log::OutputDecoder,
    redact: bool,
    collector: Option<OutputCollector>,
    pending: Vec<u8>,
    preview: Option<F>,
    last_update: Instant,
}
impl<F: FnMut(&str, &[u8])> Capture<F> {
    async fn ingest(&mut self, chunk: &[u8], flush: bool, job: Option<&RunningJob>) {
        let text = if self.redact || job.is_some() {
            self.decoder.decode(chunk, flush)
        } else {
            String::new()
        };
        if let Some(j) = job
            && (!text.is_empty() || !chunk.is_empty())
        {
            j.registry.append_output(&j.id, &text);
        }
        if let Some(collector) = &mut self.collector {
            // 无脱敏规则时保留原始字节供前台二进制溢写。日志坐标仍以解码后的文本为准。
            let bytes = if self.redact { text.as_bytes() } else { chunk };
            collector.push(bytes).await;
            if let Some(preview) = self.preview.as_mut() {
                self.pending.extend_from_slice(bytes);
                if !self.pending.is_empty()
                    && (flush
                        || self.pending.len() >= BASH_CHUNK_FLUSH_BYTES
                        || self.last_update.elapsed() >= BASH_UPDATE_THROTTLE)
                {
                    preview(&collector.preview_tail(), &self.pending);
                    self.pending.clear();
                    self.last_update = Instant::now();
                }
            }
        }
    }
    async fn detach(&mut self) {
        self.preview = None;
        self.pending.clear();
        if let Some(mut collector) = self.collector.take()
            && let Some((path, file)) = collector.spill.take()
        {
            drop(file);
            let _ = tokio::fs::remove_file(path).await;
        }
    }
}

/// 唯一的进程所有者。发布时只切换输出和取消来源，不重启进程或重置执行期限。
async fn supervise<F: FnMut(&str, &[u8]) + Send>(
    proc: SharedProcess,
    timeout: Option<Duration>,
    cancel: CancellationToken,
    on_preview: Option<F>,
    redactions: Vec<(String, String)>,
    mut job: Option<RunningJob>,
) -> Result<Option<LocalBashResult>, String> {
    let SharedProcess {
        child,
        mut stdout,
        mut stderr,
        started,
        child_pid,
    } = proc;
    let mut guard = ProcessGroupGuard(child);
    let child = &mut guard.0;
    let mut capture = Capture {
        redact: !redactions.is_empty(),
        decoder: mizar_jobs::log::OutputDecoder::new(redactions),
        collector: Some(OutputCollector::default()),
        pending: Vec::new(),
        preview: on_preview,
        last_update: started,
    };
    let mut out_buf = [0u8; 8192];
    let mut err_buf = [0u8; 8192];
    let mut wait_done = false;
    let mut exit_status = None;
    let mut output_incomplete = false;
    let mut orphaned = false;
    let mut reason = None;
    let mut drain = None;
    let mut escalation = None;
    let mut reap_limit = None;
    let mut published = false;
    let mut handoff = job
        .as_ref()
        .map(|j| started + Duration::from_millis(j.yield_ms));
    let deadline = timeout.map(|d| started.checked_add(d).unwrap_or(started));
    let stop = job.as_ref().map(|j| j.stop.clone()).unwrap_or_default();
    if let Some(j) = &job {
        j.registry.mark_running(&j.id, started);
    }
    while !wait_done || stdout.is_some() || stderr.is_some() {
        // 先处理零等待发布。正数窗口结束时先检查真实退出状态，包括正在排空管道的情况。
        if let Some(j) = &mut job
            && !wait_done
            && reason.is_none()
            && handoff.is_some_and(|t| t <= Instant::now())
            && !cancel.is_cancelled()
            && !stop.is_cancelled()
            && (j.yield_ms == 0 || deadline.is_none_or(|d| d > Instant::now()))
        {
            handoff = None;
            if j.yield_ms > 0
                && let Ok(Some(status)) = child.try_wait()
            {
                wait_done = true;
                exit_status = Some(status);
                j.registry.mark_exited(&j.id);
                drain = Some(Instant::now() + POST_EXIT_DRAIN_GRACE);
                continue;
            }
            if let Ok((snapshot, page)) = j.registry.publish(&j.id, &cancel) {
                published = true;
                if let Some(tx) = j.receipt.take() {
                    let _ = tx.send(BackgroundStart::Published {
                        job_id: j.id.clone(),
                        snapshot,
                        page,
                    });
                }
                capture.detach().await;
            } else {
                stop.cancel();
            }
            continue;
        }
        let running = !wait_done && reason.is_none();
        let stop_request = tokio::select! {
            _ = cancel.cancelled(), if running && !published => Some(StopReason::Killed),
            _ = stop.cancelled(), if running => Some(StopReason::Killed),
            _ = until(deadline), if running => Some(StopReason::TimedOut),
            _ = until(handoff), if running => continue,
            _ = until(escalation) => {
                // TERM 后暂不回收组长，直到完成升级，避免使用已被复用的 PID。
                escalation = None;
                orphaned |= !force_stop(child);
                reap_limit = Some(Instant::now() + Duration::from_secs(1));
                continue;
            }
            _ = until(reap_limit), if !wait_done => {
                orphaned = true;
                output_incomplete = true;
                break;
            }
            _ = until(drain) => {
                output_incomplete = true;
                break;
            }
            result = child.wait(), if !wait_done && escalation.is_none() => {
                exit_status = result.ok();
                orphaned |= exit_status.is_none();
                None
            }
            result = read_pipe_opt(&mut stdout, &mut out_buf) => {
                match result {
                    Ok(0) => stdout = None,
                    Err(_) => { stdout = None; output_incomplete = true; }
                    Ok(n) => capture.ingest(&out_buf[..n], false, job.as_ref()).await,
                }
                continue;
            }
            result = read_pipe_opt(&mut stderr, &mut err_buf) => {
                match result {
                    Ok(0) => stderr = None,
                    Err(_) => { stderr = None; output_incomplete = true; }
                    Ok(n) => capture.ingest(&err_buf[..n], false, job.as_ref()).await,
                }
                continue;
            }
        };
        if let Some(request) = stop_request {
            if let Ok(Some(status)) = child.try_wait() {
                exit_status = Some(status);
            } else {
                reason = Some(
                    job.as_ref()
                        .map_or(request, |j| j.registry.begin_stop(&j.id, request)),
                );
                #[cfg(unix)]
                if job.is_some()
                    && let Some(pid) = child
                        .id()
                        .and_then(|p| libc::pid_t::try_from(p).ok())
                        .filter(|p| *p > 1)
                {
                    // SAFETY: 组长由本执行器持有且尚未回收，进程组由 spawn_shell 创建。
                    if unsafe { libc::kill(-pid, libc::SIGTERM) } == 0 {
                        escalation = Some(Instant::now() + Duration::from_secs(1));
                        continue;
                    }
                }
                orphaned |= !force_stop(child);
                reap_limit = Some(Instant::now() + Duration::from_secs(1));
                continue;
            }
        }
        wait_done = true;
        if let Some(j) = &job {
            j.registry.mark_exited(&j.id);
        }
        drain = Some(Instant::now() + POST_EXIT_DRAIN_GRACE);
    }
    drop(stdout);
    drop(stderr);
    capture.ingest(&[], true, job.as_ref()).await;
    let timed_out = reason == Some(StopReason::TimedOut);
    let aborted = reason == Some(StopReason::Killed);
    let timeout_secs = timeout.map(|t| t.as_secs_f64());
    let exit_status_known = exit_status.is_some();
    let (exit_code, killed_signal) = match exit_status {
        Some(s) => {
            if let Some(code) = s.code() {
                (Some(code), None)
            } else {
                #[cfg(unix)]
                {
                    if let Some(sig) = s.signal() {
                        (Some(128 + sig), Some(sig))
                    } else {
                        (Some(-1), None)
                    }
                }
                #[cfg(not(unix))]
                {
                    (Some(-1), None)
                }
            }
        }
        None => (Some(-1), None),
    };
    let duration_ms = started.elapsed().as_millis() as u64;
    log_bash_job_control(
        "bash_exit",
        json!({
            "child_pid": child_pid,
            "exit_code": exit_code,
            "killed_signal": killed_signal,
            "timed_out": timed_out,
            "orphaned": orphaned,
            "cancelled": aborted,
            "duration_ms": duration_ms,
        }),
    );

    #[cfg(unix)]
    let signal = killed_signal.map(unix_signal_name);
    #[cfg(not(unix))]
    let signal: Option<String> = None;
    if let Some(j) = &mut job {
        j.registry.settle(
            &j.id,
            JobSettlement {
                exit_code: exit_code.filter(|_| exit_status_known),
                signal: signal.clone(),
                output_incomplete,
                orphaned,
                stop_reason: reason,
            },
        );
        j.settled = true;
    }
    let Some(mut collector) = capture.collector else {
        return Ok(None);
    };
    if orphaned {
        return Err("Bash process cleanup unconfirmed".into());
    }
    if let Some(error) = collector.spill_error {
        return Err(format!("Failed to save full bash output: {error}"));
    }
    let (
        structured_output,
        truncated_output,
        truncated,
        total_lines,
        omitted_lines,
        truncated_by,
        full_output_path,
    ) = if let Some((path, mut file)) = collector.spill.take() {
        file.flush().await.map_err(|e| e.to_string())?;
        drop(file);
        let mut bytes = Vec::new();
        tokio::fs::File::open(&path)
            .await
            .map_err(|e| e.to_string())?
            .take(BASH_STRUCTURED_MAX_BYTES as u64)
            .read_to_end(&mut bytes)
            .await
            .map_err(|e| e.to_string())?;
        // 截断处的半个字符应舍弃，命令本身输出的无效字节仍按原有策略替换。
        if bytes.len() < collector.total_bytes
            && let Some(tail) = bytes.utf8_chunks().last()
            && std::str::from_utf8(tail.invalid()).is_err_and(|e| e.error_len().is_none())
        {
            bytes.truncate(bytes.len() - tail.invalid().len());
        }
        let raw = String::from_utf8_lossy(&bytes);
        let total_lines = collector.total_lines_estimate();
        let (content, omitted, trunc_by) =
            format_spilled_head_tail(&collector.head_buf, &collector.tail_buf, total_lines);
        (
            slice_utf8_head(&raw, BASH_STRUCTURED_MAX_BYTES).to_owned(),
            content,
            true,
            total_lines,
            omitted,
            trunc_by,
            Some(path.to_string_lossy().into_owned()),
        )
    } else {
        let full_text = String::from_utf8_lossy(&collector.in_mem).into_owned();
        let truncation = truncate_head_tail(
            &full_text,
            BASH_MAX_LINES,
            BASH_MAX_BYTES,
            BASH_MAX_LINE_BYTES,
        );
        let full_path = if truncation.truncated {
            let path = write_temp_bytes("mizar-bash-", &collector.in_mem)
                .await
                .map_err(|e| format!("Failed to save full bash output: {e}"))?;
            Some(path.to_string_lossy().into_owned())
        } else {
            None
        };
        (
            full_text,
            truncation.content,
            truncation.truncated,
            truncation.total_lines,
            truncation.omitted_lines,
            truncation.truncated_by,
            full_path,
        )
    };

    let mut display = if truncated_output.is_empty() {
        "(no output)".to_string()
    } else {
        truncated_output.clone()
    };

    let truncation_notice = if truncated {
        let path_note = full_output_path
            .as_deref()
            .map(|p| format!(" Full output saved to: {p}"))
            .unwrap_or_default();
        let reason = match (omitted_lines > 0, truncated_by) {
            (true, Some(TruncatedBy::Bytes)) => format!(
                "[Output truncated ({} limit, {omitted_lines} of {total_lines} lines omitted; lines capped at {BASH_MAX_LINE_BYTES}B).{path_note}]",
                format_size(BASH_MAX_BYTES),
            ),
            (true, _) => format!(
                "[Output truncated ({BASH_MAX_LINES} lines limit, {omitted_lines} of {total_lines} lines omitted; lines capped at {BASH_MAX_LINE_BYTES}B).{path_note}]",
            ),
            (false, _) => format!(
                "[Long lines capped at {BASH_MAX_LINE_BYTES}B (total output {}).{path_note}]",
                format_size(collector.total_bytes),
            ),
        };
        display.push_str("\n\n");
        display.push_str(&reason);
        Some(reason)
    } else {
        None
    };

    if aborted {
        display.push_str("\n\nCommand aborted");
    } else if timed_out {
        let secs = timeout_secs.unwrap_or(0.0);
        display.push_str(&format!("\n\nCommand timed out after {secs} seconds"));
    } else if let Some(sig) = killed_signal {
        let code = exit_code.unwrap_or(128 + sig);
        display.push_str(&format!(
            "\n\nCommand terminated by signal {sig} (exit code {code})"
        ));
    } else if let Some(code) = exit_code
        && code != 0
    {
        display.push_str(&format!("\n\nCommand exited with code {code}"));
    }

    Ok(Some(LocalBashResult {
        display,
        structured_output,
        truncated_output,
        truncation_notice,
        exit_code,
        exit_status_known,
        signal,
        cancelled: aborted,
        timed_out,
        duration_ms,
        truncated,
        full_output_path,
    }))
}

/// 后台启动参数：由 `bash` 工具在审批后解析。
struct BackgroundRequest {
    pub yield_ms: u64,
    pub timeout_secs: Option<f64>,
    pub registry: Arc<JobRegistry>,
    pub owner: OwnerToken,
    pub label: String,
}

/// 后台启动后交给调用方的结果。
enum BackgroundStart {
    /// 在等待窗口内完成：等价于普通前台结果（不发布 ID、事件或通知）。
    Completed(LocalBashResult),
    /// 已发布任务 ID，返回首屏分页信息。
    Published {
        job_id: String,
        page: mizar_jobs::LogPage,
        snapshot: mizar_jobs::JobSnapshot,
    },
}

struct SharedProcess {
    child: tokio::process::Child,
    stdout: Option<tokio::process::ChildStdout>,
    stderr: Option<tokio::process::ChildStderr>,
    started: Instant,
    child_pid: Option<u32>,
}

/// 启动一个带独立进程组的 shell 命令。
fn spawn_shell(
    command: &str,
    cwd: &Path,
    managed: bool,
    extra_env: &[(String, String)],
) -> Result<SharedProcess, String> {
    let shell = resolve_shell();
    let mut cmd = Command::new(&shell);
    cmd.kill_on_drop(true)
        .arg("-c")
        .arg(command)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if managed
        && let Some(mizar_bin) = mizar_bin_dir()
        && mizar_bin.is_dir()
    {
        let merged_path = append_path_if_missing(std::env::var_os("PATH").as_deref(), &mizar_bin);
        cmd.env("PATH", merged_path);
    }
    if !extra_env.is_empty() {
        cmd.envs(extra_env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    }
    detach_controlling_tty(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn shell `{shell}`: {e}"))?;
    let started = Instant::now();
    let child_pid = child.id();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    log_bash_job_control(
        "bash_spawn",
        json!({
            "child_pid": child_pid,
            "child_pgid": child_pid,
        }),
    );
    Ok(SharedProcess {
        child,
        stdout,
        stderr,
        started,
        child_pid,
    })
}

/// 调用方中途被丢弃时，未发布的监督任务仍负责停止并回收。发布后监督任务忽略调用方取消。
async fn run_bash_background<F: FnMut(&str, &[u8]) + Send + 'static>(
    command: &str,
    cwd: &Path,
    req: BackgroundRequest,
    env: BashEnvironment<'_>,
    cancel: CancellationToken,
    preview: Option<F>,
) -> Result<BackgroundStart, String> {
    let timeout = checked_timeout(req.timeout_secs)
        .map_err(|_| "timeoutMs must be a positive representable duration")?;
    let (id, stop) = req.registry.register(&req.owner, "bash", &req.label)?;
    if stop.is_cancelled() || cancel.is_cancelled() {
        req.registry.release_reservation(&id);
        return Err("Command aborted".into());
    }
    let proc = match spawn_shell(command, cwd, env.managed, env.extra_env) {
        Ok(proc) => proc,
        Err(e) => {
            req.registry.release_reservation(&id);
            return Err(e);
        }
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    let job = RunningJob {
        registry: req.registry,
        id,
        yield_ms: req.yield_ms,
        receipt: Some(tx),
        stop,
        settled: false,
    };
    let cancel = cancel.child_token();
    let _cancel_on_drop = cancel.clone().drop_guard();
    let task = tokio::spawn(supervise(
        proc,
        timeout,
        cancel,
        preview,
        env.redaction_pairs.to_vec(),
        Some(job),
    ));
    // 两个分支按顺序取值，防止瞬间退出时 join 比已发送的回执先被观察到。
    if let Ok(receipt) = rx.await {
        return Ok(receipt);
    }
    task.await
        .map_err(|e| format!("Bash supervisor failed: {e}"))??
        .map(BackgroundStart::Completed)
        .ok_or_else(|| "Missing job receipt".into())
}

pub(crate) type ProducerSlot = Arc<std::sync::Mutex<Option<mizar_jobs::JobsProducer>>>;

pub fn create_bash_tool(cwd: PathBuf, managed: bool) -> ToolDefinition {
    create_bash_with_jobs(cwd, managed, Default::default())
}
pub(crate) fn create_bash_with_jobs(
    cwd: PathBuf,
    managed: bool,
    producers: ProducerSlot,
) -> ToolDefinition {
    ToolDefinition::async_rich_tool(
        "bash",
        format!(
            "Execute a bash command in the current working directory. Returns stdout and stderr. Output is capped at {} lines / {}KB (head + tail with middle omitted) and {}B per line; full output is saved to a temp file when truncated. Pass background: true (or yieldMs: 0..30000) to keep a long command running and manage it with the job tool.",
            BASH_MAX_LINES,
            BASH_MAX_BYTES / 1024,
            BASH_MAX_LINE_BYTES
        ),
        json!({
            "type": "object",
            "properties": {
                "command": { "type": "string", "description": "Bash command to execute" },
                "timeoutMs": {
                    "type": "number", "exclusiveMinimum": 0,
                    "description": format!(
                        "Execution timeout in milliseconds (foreground default {}, max {}). With background: true or yieldMs, no default deadline or foreground cap applies.",
                        DEFAULT_BASH_TIMEOUT_SECS * 1000.0,
                        MAX_BASH_TIMEOUT_SECS * 1000.0
                    )
                },
                "allowFailure": { "type": "boolean", "description": "Return the original exit_code and output when the shell exits normally with a nonzero status (default: false)" },
                "background": { "type": "boolean", "description": "Start the command as a background job and return its job ID immediately (default: false)" },
                "yieldMs": { "type": "integer", "minimum": 0, "maximum": 30000, "description": "For background-capable calls, wait up to this many milliseconds; if still running, return a job ID (0 returns immediately)" }
            },
            "required": ["command"]
        }),
        move |args, call_ctx| {
            let producer = producers.lock().unwrap().clone();
            execute_bash_tool(args, call_ctx, cwd.clone(), managed, producer)
        },
    )
    .with_execution_mode(ToolExecutionMode::Parallel)
    .with_annotations(ToolAnnotations {
        read_only: false,
        destructive: true,
        idempotent: false,
        open_world: true,
    })
    .with_output_schema(json!({"oneOf":[{
        "type":"object",
        "required":["output","exit_code","timed_out","cancelled","full_output_path"],
        "additionalProperties":false,
        "properties":{
            "output":{"type":"string","description":"Up to 1 MiB. For longer output read full_output_path."},
            "exit_code":{"type":["integer","null"]},
            "timed_out":{"type":"boolean"},
            "cancelled":{"type":"boolean"},
            "full_output_path":{"type":["string","null"]}
        }
    },mizar_jobs::tool::page_schema()]}))
    .with_prompt_snippet("Execute bash commands in the workspace")
}

async fn execute_bash_tool(
    args: Value,
    call_ctx: mizar_tools::ToolCallContext,
    cwd: PathBuf,
    managed: bool,
    producer: Option<mizar_jobs::JobsProducer>,
) -> Result<ToolOutput, cordis::BoxError> {
    let command = args
        .get("command")
        .and_then(Value::as_str)
        .ok_or("Missing required parameter: command")?
        .to_string();
    let boolean = |name: &str| {
        args.get(name)
            .map(|v| {
                v.as_bool()
                    .ok_or_else(|| format!("{name} must be a boolean"))
            })
            .transpose()
    };
    let allow_failure = boolean("allowFailure")?.unwrap_or(false);
    let background = boolean("background")?.unwrap_or(false);
    let yield_ms = args
        .get("yieldMs")
        .map(|v| v.as_u64().ok_or("yieldMs must be a non-negative integer"))
        .transpose()?;
    if args.get("timeout").is_some() {
        return Err("Unknown bash parameter 'timeout'. Use timeoutMs (milliseconds).".into());
    }
    let timeout_secs = args
        .get("timeoutMs")
        .map(|v| v.as_f64().ok_or("timeoutMs must be a number"))
        .transpose()?
        .map(|ms| ms / 1000.0);
    if background && yield_ms.is_some_and(|ms| ms > 0) {
        return Err("background: true cannot be combined with a positive yieldMs".into());
    }
    if let Some(ms) = yield_ms
        && ms > 30_000
    {
        return Err("yieldMs must be between 0 and 30000".into());
    }
    let background_capable = background || yield_ms.is_some();

    if call_ctx.cancel.is_cancelled() {
        return Err("Command aborted".into());
    }
    let (eff_cwd, _, _) = call_ctx.resolve_workspace(&cwd, false);
    let extra_env = call_ctx.extra_env();
    let redaction_pairs = call_ctx.redaction_pairs();

    let preview = call_ctx.on_update.clone().map(|cb| {
        move |text: &str, bytes: &[u8]| {
            use base64::Engine as _;
            let details = (!bytes.is_empty()).then(|| {
                let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
                json!({"terminal_chunk_base64": encoded})
            });
            cb(mizar_tools::ToolUpdate {
                preview: text.to_owned(),
                details,
            });
        }
    });
    let env = BashEnvironment {
        managed,
        extra_env: &extra_env,
        redaction_pairs: &redaction_pairs,
    };
    if background_capable {
        let producer = producer
            .filter(|p| p.is_open())
            .ok_or("job.unavailable: background jobs are not enabled")?;
        let registry = producer.registry();
        let Some(session_id) = call_ctx.session_id().map(str::to_string) else {
            return Err("job.not_found: background jobs require an active session".into());
        };
        let jobs_tool_available = call_ctx
            .ctx
            .get::<mizar_tools::ToolRuntime>("tools")
            .is_some_and(|rt| {
                rt.list_callable(Some(&session_id))
                    .iter()
                    .any(|t| t.name == mizar_jobs::JOB_TOOL_NAME)
            });
        if !jobs_tool_available {
            return Err("job.unavailable: the job tool is not available in this session".into());
        }
        let session = call_ctx
            .ctx
            .get::<mizar_session::SessionStore>("sessions")
            .and_then(|s| s.get_loaded(&session_id))
            .ok_or("job.not_found")?;
        let req = BackgroundRequest {
            yield_ms: yield_ms.unwrap_or(0),
            timeout_secs,
            registry,
            owner: producer.owner_for(&session)?,
            label: redact_label(&command, &redaction_pairs),
        };
        let started = run_bash_background(
            &command,
            &eff_cwd,
            req,
            env,
            call_ctx.cancel.clone(),
            preview,
        )
        .await?;
        return match started {
            BackgroundStart::Completed(res) => {
                finish_bash_output(res, allow_failure, &eff_cwd, &redaction_pairs)
            }
            BackgroundStart::Published {
                job_id,
                page,
                snapshot,
            } => {
                let mut header = format!(
                    "Started background job {job_id} (status={}, offset={}, next_offset={}, has_more={}, eof={}",
                    snapshot.status.as_str(),
                    page.offset,
                    page.next_offset,
                    page.has_more,
                    page.eof
                );
                if let Some(code) = snapshot.exit_code {
                    header.push_str(&format!(", exit_code={code}"));
                }
                if let Some(sig) = &snapshot.signal {
                    header.push_str(&format!(", signal={sig}"));
                }
                if page.dropped_bytes > 0 {
                    header.push_str(&format!(", dropped_bytes={}", page.dropped_bytes));
                }
                header.push(')');
                let content = format!("{header}\n{}", page.output);
                let structured = mizar_jobs::tool::page_json(&snapshot, &page, None);
                let details = json!({
                    "cwd": eff_cwd.display().to_string(),
                    "job_id": job_id,
                    "status": snapshot.status.as_str(),
                });
                Ok(ToolOutput {
                    content,
                    is_error: false,
                    structured_content: Some(structured),
                    details: Some(details),
                    ..ToolOutput::default()
                })
            }
        };
    }

    let effective_timeout =
        clamp_tool_timeout(timeout_secs).map_err(|e| -> cordis::BoxError { e.into() })?;
    let res = run_bash(
        &command,
        &eff_cwd,
        Some(effective_timeout),
        call_ctx.cancel.clone(),
        preview,
        env,
    )
    .await?;
    finish_bash_output(res, allow_failure, &eff_cwd, &redaction_pairs)
}

/// 将前台或立即完成的结果转为统一工具输出。
fn finish_bash_output(
    res: LocalBashResult,
    allow_failure: bool,
    eff_cwd: &Path,
    redaction_pairs: &[(String, String)],
) -> Result<ToolOutput, cordis::BoxError> {
    let nonzero_exit = res.exit_status_known
        && res.signal.is_none()
        && !res.cancelled
        && !res.timed_out
        && matches!(res.exit_code, Some(code) if code != 0 && code != -1);
    let is_error = res.cancelled
        || res.timed_out
        || res.signal.is_some()
        || !res.exit_status_known
        || res.exit_code.is_none()
        || (res.exit_code != Some(0) && !(allow_failure && nonzero_exit));
    let mut structured = json!({
        "output": res.structured_output,
        "exit_code": res.exit_code,
        "timed_out": res.timed_out,
        "cancelled": res.cancelled,
        "full_output_path": res.full_output_path,
    });
    if !redaction_pairs.is_empty() {
        mizar_tools::redact_secrets_in_value(&mut structured, redaction_pairs);
    }
    let details = json!({
        "cwd": eff_cwd.display().to_string(),
        "exit_code": res.exit_code,
        "signal": res.signal,
        "timed_out": res.timed_out,
        "cancelled": res.cancelled,
        "truncated": res.truncated,
        "full_output_path": res.full_output_path,
        "duration_ms": res.duration_ms,
    });
    let content = if redaction_pairs.is_empty() {
        res.display
    } else {
        mizar_tools::redact_secrets_in_str(&res.display, redaction_pairs)
    };
    Ok(ToolOutput {
        content,
        is_error,
        structured_content: Some(structured),
        details: Some(details),
        ..ToolOutput::default()
    })
}

fn redact_label(command: &str, pairs: &[(String, String)]) -> String {
    let safe = mizar_tools::redact_secrets_in_str(command, pairs);
    let redacted: String = safe
        .lines()
        .next()
        .unwrap_or("bash")
        .trim()
        .chars()
        .take(48)
        .collect();
    if redacted.trim().is_empty() {
        "bash".to_string()
    } else {
        redacted
    }
}
