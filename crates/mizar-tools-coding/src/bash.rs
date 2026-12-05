//! 托管工具排在搜索路径末尾，以保留用户已有工具链的优先级。

use std::ffi::{OsStr, OsString};
#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use mizar_tools::truncate::{
    BASH_MAX_BYTES, BASH_MAX_LINE_BYTES, BASH_MAX_LINES, TruncatedBy, create_temp_output_file,
    format_size, slice_utf8_head, slice_utf8_tail, truncate_head_tail, truncate_line_bytes,
    write_temp_bytes,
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
            Err("timeout must be a positive number".into())
        }
        Some(secs) => Ok(secs.min(MAX_BASH_TIMEOUT_SECS)),
        None => Ok(DEFAULT_BASH_TIMEOUT_SECS),
    }
}

pub fn kill_process_tree(child: &mut tokio::process::Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        // 以独立进程组启动时，向 `-pid` 发 SIGKILL 可一并清理后台子进程
        unsafe {
            libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
        }
    }
    let _ = child.start_kill();
}

/// 有界输出收集器：<= 64KB 留存内存，超出立即转流式落盘防 OOM，同时维护首/尾 32KB 滑动窗口实现 O(1) 预览。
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
    fn new() -> Self {
        Self {
            in_mem: Vec::new(),
            head_buf: Vec::new(),
            tail_buf: Vec::new(),
            spill: None,
            spill_error: None,
            total_bytes: 0,
            total_newlines: 0,
            last_byte: None,
        }
    }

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
    let head_lines_raw: Vec<(String, bool)> = head_complete
        .split('\n')
        .map(|l| truncate_line_bytes(l, BASH_MAX_LINE_BYTES))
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
    let tail_lines_raw: Vec<(String, bool)> = tail_complete
        .split('\n')
        .map(|l| truncate_line_bytes(l, BASH_MAX_LINE_BYTES))
        .collect();

    let head_line_budget = (BASH_MAX_LINES * 2 / 5).max(1);
    let tail_line_budget = BASH_MAX_LINES.saturating_sub(head_line_budget).max(1);
    const MARKER_RESERVE: usize = 96;
    let usable_bytes = BASH_MAX_BYTES.saturating_sub(MARKER_RESERVE);
    let head_byte_budget = (usable_bytes * 2 / 5).max(1);
    let tail_byte_budget = usable_bytes.saturating_sub(head_byte_budget).max(1);

    let mut head_selected: Vec<String> = Vec::new();
    let mut head_bytes = 0usize;
    let mut stopped_by_bytes = false;
    for (line, _) in &head_lines_raw {
        if head_selected.len() >= head_line_budget {
            break;
        }
        let add = line.len() + usize::from(!head_selected.is_empty());
        if head_bytes + add > head_byte_budget {
            if head_selected.is_empty() {
                head_selected.push(slice_utf8_head(line, head_byte_budget).to_string());
            }
            stopped_by_bytes = true;
            break;
        }
        head_selected.push(line.clone());
        head_bytes += add;
    }

    let mut tail_selected: Vec<String> = Vec::new();
    let mut tail_bytes = 0usize;
    for (line, _) in tail_lines_raw.iter().rev() {
        if tail_selected.len() >= tail_line_budget {
            break;
        }
        let add = line.len() + usize::from(!tail_selected.is_empty());
        if tail_bytes + add > tail_byte_budget {
            if tail_selected.is_empty() {
                tail_selected.push(slice_utf8_tail(line, tail_byte_budget).to_string());
            }
            stopped_by_bytes = true;
            break;
        }
        tail_selected.push(line.clone());
        tail_bytes += add;
    }
    tail_selected.reverse();

    let kept = head_selected.len() + tail_selected.len();
    let omitted = total_lines.saturating_sub(kept);
    let mut parts = Vec::with_capacity(kept + 1);
    parts.extend(head_selected);
    if omitted > 0 {
        parts.push(format!("... [{omitted} lines omitted] ..."));
    }
    parts.extend(tail_selected);
    let joined = parts.join("\n");
    let trunc_by = if stopped_by_bytes && kept < BASH_MAX_LINES {
        Some(TruncatedBy::Bytes)
    } else {
        Some(TruncatedBy::Lines)
    };
    (joined, omitted, trunc_by)
}

/// 本地 shell 命令执行结果。
#[derive(Debug, Clone)]
pub struct LocalBashResult {
    pub display: String,
    structured_output: String,
    pub truncated_output: String,
    pub truncation_notice: Option<String>,
    pub exit_code: Option<i32>,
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
) -> Result<LocalBashResult, String>
where
    F: FnMut(&str) + Send + 'static,
{
    run_bash(
        command,
        cwd,
        timeout_secs,
        cancel,
        Some(on_preview),
        &[],
        &[],
    )
    .await
}

async fn run_bash<F: FnMut(&str) + Send>(
    command: &str,
    cwd: &Path,
    timeout_secs: Option<f64>,
    cancel: CancellationToken,
    mut on_preview: Option<F>,
    extra_env: &[(String, String)],
    redaction_pairs: &[(String, String)],
) -> Result<LocalBashResult, String> {
    if let Some(secs) = timeout_secs
        && (!secs.is_finite() || secs <= 0.0)
    {
        return Err("timeout must be a positive number".into());
    }

    if cancel.is_cancelled() {
        return Ok(LocalBashResult {
            display: "Command aborted".to_string(),
            structured_output: String::new(),
            truncated_output: String::new(),
            truncation_notice: None,
            exit_code: Some(-1),
            cancelled: true,
            timed_out: false,
            duration_ms: 0,
            truncated: false,
            full_output_path: None,
        });
    }

    let shell = resolve_shell();
    let mut cmd = Command::new(&shell);
    cmd.arg("-c")
        .arg(command)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if let Some(mizar_bin) = mizar_bin_dir()
        && mizar_bin.is_dir()
    {
        let merged_path = append_path_if_missing(std::env::var_os("PATH").as_deref(), &mizar_bin);
        cmd.env("PATH", merged_path);
    }

    if !extra_env.is_empty() {
        cmd.envs(extra_env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    }

    #[cfg(unix)]
    cmd.process_group(0);

    let started = Instant::now();
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn shell `{shell}`: {e}"))?;

    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();

    let mut collector = OutputCollector::new();
    let mut out_buf = [0u8; 4096];
    let mut err_buf = [0u8; 4096];
    let mut out_eof = stdout.is_none();
    let mut err_eof = stderr.is_none();
    let mut last_update = Instant::now() - BASH_UPDATE_THROTTLE;
    let mut timed_out = false;
    let mut aborted = false;
    let mut exit_status: Option<std::process::ExitStatus> = None;
    let mut wait_done = false;

    let deadline = timeout_secs.map(|s| tokio::time::Instant::now() + Duration::from_secs_f64(s));
    let timeout_fut = async {
        if let Some(dl) = deadline {
            tokio::time::sleep_until(dl).await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    tokio::pin!(timeout_fut);

    let drain_grace_fut = tokio::time::sleep(Duration::from_secs(86400));
    tokio::pin!(drain_grace_fut);

    while !(out_eof && err_eof && wait_done) {
        tokio::select! {
            _ = cancel.cancelled() => {
                aborted = true;
                drop(stdout.take());
                drop(stderr.take());
                kill_process_tree(&mut child);
                break;
            }
            _ = &mut timeout_fut, if deadline.is_some() => {
                timed_out = true;
                drop(stdout.take());
                drop(stderr.take());
                kill_process_tree(&mut child);
                break;
            }
            _ = &mut drain_grace_fut, if wait_done => {
                // 主 shell 已退出但孤儿后台进程仍持有 stdout/stderr fd，宽限期满后主动断开避免无限挂起。
                drop(stdout.take());
                drop(stderr.take());
                break;
            }
            wait_res = child.wait(), if !wait_done => {
                wait_done = true;
                exit_status = wait_res.ok();
                if out_eof && err_eof {
                    break;
                }
                drain_grace_fut
                    .as_mut()
                    .reset(tokio::time::Instant::now() + POST_EXIT_DRAIN_GRACE);
            }
            res = async {
                match stdout.as_mut() {
                    Some(s) => s.read(&mut out_buf).await,
                    None => std::future::pending().await,
                }
            }, if !out_eof => {
                match res {
                    Ok(0) | Err(_) => out_eof = true,
                    Ok(n) => {
                        collector.push(&out_buf[..n]).await;
                        if let Some(preview) = &mut on_preview && last_update.elapsed() >= BASH_UPDATE_THROTTLE {
                            last_update = Instant::now();
                            preview(&collector.preview_tail());
                        }
                    }
                }
            }
            res = async {
                match stderr.as_mut() {
                    Some(s) => s.read(&mut err_buf).await,
                    None => std::future::pending().await,
                }
            }, if !err_eof => {
                match res {
                    Ok(0) | Err(_) => err_eof = true,
                    Ok(n) => {
                        collector.push(&err_buf[..n]).await;
                        if let Some(preview) = &mut on_preview && last_update.elapsed() >= BASH_UPDATE_THROTTLE {
                            last_update = Instant::now();
                            preview(&collector.preview_tail());
                        }
                    }
                }
            }
        }
    }

    if !wait_done {
        exit_status = tokio::time::timeout(Duration::from_secs(1), child.wait())
            .await
            .ok()
            .and_then(Result::ok);
    }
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
        if !redaction_pairs.is_empty()
            && let Ok(full_raw) = tokio::fs::read(&path).await
        {
            let sanitized = mizar_tools::redact_secrets_in_str(
                &String::from_utf8_lossy(&full_raw),
                redaction_pairs,
            );
            let _ = tokio::fs::write(&path, sanitized.as_bytes()).await;
        }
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
            let bytes_to_save: std::borrow::Cow<'_, [u8]> = if redaction_pairs.is_empty() {
                std::borrow::Cow::Borrowed(&collector.in_mem)
            } else {
                std::borrow::Cow::Owned(
                    mizar_tools::redact_secrets_in_str(&full_text, redaction_pairs).into_bytes(),
                )
            };
            let path = write_temp_bytes("mizar-bash-", &bytes_to_save)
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

    Ok(LocalBashResult {
        display,
        structured_output,
        truncated_output,
        truncation_notice,
        exit_code,
        cancelled: aborted,
        timed_out,
        duration_ms,
        truncated,
        full_output_path,
    })
}

pub fn create_bash_tool(cwd: PathBuf) -> ToolDefinition {
    ToolDefinition::async_rich_tool(
        "bash",
        format!(
            "Execute a bash command in the current working directory. Returns stdout and stderr. Default timeout is {}s (max {}s). Output is capped at {} lines / {}KB (head + tail with middle omitted) and {}B per line; full output is saved to a temp file when truncated.",
            DEFAULT_BASH_TIMEOUT_SECS as u64,
            MAX_BASH_TIMEOUT_SECS as u64,
            BASH_MAX_LINES,
            BASH_MAX_BYTES / 1024,
            BASH_MAX_LINE_BYTES
        ),
        json!({
            "type": "object",
            "properties": {
                "command": { "type": "string", "description": "Bash command to execute" },
                "timeout": { "type": "number", "description": "Optional timeout in seconds (default: 120, max: 600)" }
            },
            "required": ["command"]
        }),
        move |args, call_ctx| {
            let cwd = cwd.clone();
            async move {
                let command = args
                    .get("command")
                    .and_then(Value::as_str)
                    .ok_or("Missing required parameter: command")?
                    .to_string();
                let raw_timeout = args.get("timeout").and_then(Value::as_f64);
                let effective_timeout = clamp_tool_timeout(raw_timeout)
                    .map_err(|e| -> cordis::BoxError { e.into() })?;

                if call_ctx.cancel.is_cancelled() {
                    return Err("Command aborted".into());
                }
                let (eff_cwd, _, _) = call_ctx.resolve_workspace(&cwd, false);
                let extra_env = call_ctx.extra_env();
                let redaction_pairs = call_ctx.redaction_pairs();
                let preview = call_ctx.on_update.map(|cb| move |text: &str| cb(mizar_tools::ToolUpdate { preview: text.to_owned(), details: None }));
                let res = run_bash(
                    &command,
                    &eff_cwd,
                    Some(effective_timeout),
                    call_ctx.cancel.clone(),
                    preview,
                    &extra_env,
                    &redaction_pairs,
                )
                .await?;

                let is_error = res.cancelled || res.timed_out || res.exit_code.unwrap_or(0) != 0;
                let structured = json!({
                    "output": res.structured_output,
                    "exit_code": res.exit_code,
                    "timed_out": res.timed_out,
                    "cancelled": res.cancelled,
                    "full_output_path": res.full_output_path,
                });
                let details = json!({
                    "exit_code": res.exit_code,
                    "timed_out": res.timed_out,
                    "cancelled": res.cancelled,
                    "truncated": res.truncated,
                    "full_output_path": res.full_output_path,
                    "duration_ms": res.duration_ms,
                });

                Ok(ToolOutput {
                    content: res.display,
                    is_error,
                    structured_content: Some(structured),
                    details: Some(details),
                    ..ToolOutput::default()
                })
            }
        },
    )
    .with_execution_mode(ToolExecutionMode::Parallel)
    .with_annotations(ToolAnnotations {
        read_only: false,
        destructive: true,
        idempotent: false,
        open_world: true,
    })
    .with_output_schema(json!({
        "type": "object",
        "properties": {
            "output": { "type": "string", "description": "Raw stdout and stderr up to 1 MiB. For longer output, read full_output_path." },
            "exit_code": { "type": "integer" },
            "timed_out": { "type": "boolean" },
            "cancelled": { "type": "boolean" },
            "full_output_path": { "type": ["string", "null"] }
        }
    }))
    .with_prompt_snippet("Execute bash commands in the workspace")
}
