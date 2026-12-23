use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio_util::sync::CancellationToken;

use crate::config::{HookEvent, HookHandlerConfig, HookSource, expand_hook_arg};

#[derive(Debug, Error)]
pub enum HookRunError {
    #[error("hook source no longer authorized")]
    Untrusted,
    #[error("failed to prepare PLUGIN_DATA `{0}`: {1}")]
    DataDir(String, String),
    #[error("failed to spawn hook `{0}`: {1}")]
    Spawn(String, String),
    #[error("hook `{0}` timed out after {1}ms")]
    Timeout(String, u64),
    #[error("hook `{0}` cancelled")]
    Cancelled(String),
    #[error("hook `{0}` exited with non-zero status {1:?}: {2}")]
    NonZeroExit(String, Option<i32>, String),
    #[error("hook `{0}` stdout exceeded {1} bytes")]
    StdoutTooLarge(String, usize),
    #[error("hook `{0}` returned invalid JSON: {1}")]
    InvalidJson(String, String),
    #[error("hook `{0}` returned invalid schema for {1}: {2}")]
    InvalidOutput(String, &'static str, String),
    #[error("hook `{0}` I/O error: {1}")]
    Io(String, String),
}

#[derive(Debug, Clone, Default)]
pub struct HookOutcome {
    pub additional_context: Option<String>,
    pub decision: Option<String>,
    pub reason: Option<String>,
}

const MINIMAL_ENV_KEYS: &[&str] = &[
    "PATH",
    "HOME",
    "TMPDIR",
    "TEMP",
    "TMP",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TERM",
    "USER",
    "SHELL",
    "SYSTEMROOT",
    "PATHEXT",
    "WINDIR",
    "APPDATA",
    "LOCALAPPDATA",
];

async fn read_bounded<R: AsyncRead + Unpin>(
    mut reader: R,
    limit: usize,
) -> Result<(Vec<u8>, bool), std::io::Error> {
    let mut buf = Vec::new();
    let mut limited = (&mut reader).take((limit as u64).saturating_add(1));
    limited.read_to_end(&mut buf).await?;
    let truncated = buf.len() > limit;
    if truncated {
        buf.truncate(limit);
    }
    Ok((buf, truncated))
}

fn kill_child_tree(child: &mut Child, #[cfg(unix)] pgid: Option<u32>) {
    #[cfg(unix)]
    if let Some(pid) = pgid.or_else(|| child.id()) {
        // SAFETY: killpg targets the dedicated process group created via setsid/setpgid in pre_exec.
        unsafe {
            let _ = libc::killpg(pid as libc::pid_t, libc::SIGKILL);
        }
    }
    let _ = child.start_kill();
}

#[derive(Debug, Clone, Copy)]
pub struct HookRunLimits {
    pub default_timeout_ms: u64,
    pub max_stdout_bytes: usize,
    pub max_stderr_bytes: usize,
}

pub async fn run_hook(
    source: &HookSource,
    event: HookEvent,
    handler: &HookHandlerConfig,
    payload: &Value,
    limits: HookRunLimits,
    cancel: &CancellationToken,
) -> Result<HookOutcome, HookRunError> {
    run_checked_hook(source, event, handler, payload, limits, cancel, None).await
}

pub(crate) async fn run_checked_hook(
    source: &HookSource,
    event: HookEvent,
    handler: &HookHandlerConfig,
    payload: &Value,
    limits: HookRunLimits,
    cancel: &CancellationToken,
    validate: Option<&crate::broker::HookValidator>,
) -> Result<HookOutcome, HookRunError> {
    if !source.trusted {
        return Err(HookRunError::Untrusted);
    }
    if !source.plugin_data.as_os_str().is_empty() {
        tokio::fs::create_dir_all(&source.plugin_data)
            .await
            .map_err(|e| {
                HookRunError::DataDir(source.plugin_data.display().to_string(), e.to_string())
            })?;
    }

    let timeout_ms = handler
        .timeout_ms
        .unwrap_or(limits.default_timeout_ms)
        .max(100);
    let max_stdout_bytes = limits.max_stdout_bytes;
    let max_stderr_bytes = limits.max_stderr_bytes;
    let expanded_args: Vec<String> = handler
        .args
        .iter()
        .map(|arg| expand_hook_arg(arg, &source.plugin_root, &source.plugin_data))
        .collect();

    let mut cmd = Command::new(&handler.command);
    cmd.args(&expanded_args)
        .current_dir(&source.plugin_root)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    for key in MINIMAL_ENV_KEYS {
        if let Some(val) = std::env::var_os(key) {
            cmd.env(key, val);
        }
    }
    cmd.env("PLUGIN_ROOT", &source.plugin_root);
    cmd.env("PLUGIN_DATA", &source.plugin_data);

    #[cfg(unix)]
    // SAFETY: setsid(2) and setpgid(2) are async-signal-safe; putting each hook in its own
    // process group lets timeout/cancel kill spawned descendants via killpg.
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

    // Validate after async preparation, without holding the broker registry lock.
    if validate.is_some_and(|check| !check()) {
        return Err(HookRunError::Untrusted);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| HookRunError::Spawn(handler.command.clone(), e.to_string()))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| HookRunError::Io(handler.command.clone(), "missing stdin".into()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| HookRunError::Io(handler.command.clone(), "missing stdout".into()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| HookRunError::Io(handler.command.clone(), "missing stderr".into()))?;

    let input_bytes = serde_json::to_vec(payload)
        .map_err(|e| HookRunError::Io(handler.command.clone(), e.to_string()))?;

    #[cfg(unix)]
    let pgid = child.id();

    let mut write_task = tokio::spawn(async move {
        let _ = stdin.write_all(&input_bytes).await;
        let _ = stdin.shutdown().await;
    });
    let mut stdout_task = tokio::spawn(read_bounded(stdout, max_stdout_bytes));
    let mut stderr_task = tokio::spawn(read_bounded(stderr, max_stderr_bytes));

    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);

    let wait_status = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            #[cfg(unix)]
            kill_child_tree(&mut child, pgid);
            #[cfg(not(unix))]
            kill_child_tree(&mut child);
            let _ = tokio::time::timeout(Duration::from_millis(50), child.wait()).await;
            write_task.abort();
            stdout_task.abort();
            stderr_task.abort();
            return Err(HookRunError::Cancelled(handler.command.clone()));
        }
        _ = tokio::time::sleep_until(deadline) => {
            #[cfg(unix)]
            kill_child_tree(&mut child, pgid);
            #[cfg(not(unix))]
            kill_child_tree(&mut child);
            let _ = tokio::time::timeout(Duration::from_millis(50), child.wait()).await;
            write_task.abort();
            stdout_task.abort();
            stderr_task.abort();
            return Err(HookRunError::Timeout(handler.command.clone(), timeout_ms));
        }
        status = child.wait() => status.map_err(|e| HookRunError::Io(handler.command.clone(), e.to_string()))?,
    };

    // Wait for inherited pipes under the same deadline so background grandchildren cannot stall the turn.
    let (stdout_res, stderr_res) = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            #[cfg(unix)]
            kill_child_tree(&mut child, pgid);
            #[cfg(not(unix))]
            kill_child_tree(&mut child);
            write_task.abort();
            stdout_task.abort();
            stderr_task.abort();
            return Err(HookRunError::Cancelled(handler.command.clone()));
        }
        _ = tokio::time::sleep_until(deadline) => {
            #[cfg(unix)]
            kill_child_tree(&mut child, pgid);
            #[cfg(not(unix))]
            kill_child_tree(&mut child);
            write_task.abort();
            stdout_task.abort();
            stderr_task.abort();
            return Err(HookRunError::Timeout(handler.command.clone(), timeout_ms));
        }
        joined = async {
            let _ = (&mut write_task).await;
            let out = (&mut stdout_task).await;
            let err = (&mut stderr_task).await;
            (out, err)
        } => joined,
    };

    let (stdout_bytes, stdout_truncated) = stdout_res
        .map_err(|e| HookRunError::Io(handler.command.clone(), e.to_string()))?
        .map_err(|e| HookRunError::Io(handler.command.clone(), e.to_string()))?;
    let (stderr_bytes, _) = stderr_res
        .map_err(|e| HookRunError::Io(handler.command.clone(), e.to_string()))?
        .map_err(|e| HookRunError::Io(handler.command.clone(), e.to_string()))?;

    if !wait_status.success() {
        let diag = String::from_utf8_lossy(&stderr_bytes).trim().to_string();
        return Err(HookRunError::NonZeroExit(
            handler.command.clone(),
            wait_status.code(),
            diag,
        ));
    }
    if stdout_truncated {
        return Err(HookRunError::StdoutTooLarge(
            handler.command.clone(),
            max_stdout_bytes,
        ));
    }
    let stdout_str = String::from_utf8_lossy(&stdout_bytes);
    let trimmed = stdout_str
        .strip_prefix('\u{FEFF}')
        .unwrap_or(&stdout_str)
        .trim();
    if trimmed.is_empty() {
        return Ok(HookOutcome::default());
    }
    let value: Value = serde_json::from_str(trimmed)
        .map_err(|e| HookRunError::InvalidJson(handler.command.clone(), e.to_string()))?;
    parse_hook_outcome(&handler.command, event, value)
}

fn parse_hook_outcome(
    command: &str,
    event: HookEvent,
    value: Value,
) -> Result<HookOutcome, HookRunError> {
    let Some(obj) = value.as_object() else {
        return Err(HookRunError::InvalidOutput(
            command.to_string(),
            event.as_str(),
            "expected JSON object".into(),
        ));
    };
    // Agent Plugins 1.1 requires empty stdout (not `{}`) for no-opinion.
    if obj.is_empty() {
        return Err(HookRunError::InvalidOutput(
            command.to_string(),
            event.as_str(),
            "empty object `{}` is invalid; emit blank stdout for no-opinion".into(),
        ));
    }

    let mut out = HookOutcome::default();
    match event {
        HookEvent::SessionStart | HookEvent::PostToolUse => {
            for key in obj.keys() {
                if key != "additional_context" {
                    return Err(HookRunError::InvalidOutput(
                        command.to_string(),
                        event.as_str(),
                        format!("unexpected field `{key}`"),
                    ));
                }
            }
            out.additional_context = require_non_empty_string(
                obj.get("additional_context"),
                command,
                event,
                "additional_context",
            )?;
        }
        HookEvent::UserPromptSubmit => {
            for key in obj.keys() {
                if !matches!(key.as_str(), "additional_context" | "decision" | "reason") {
                    return Err(HookRunError::InvalidOutput(
                        command.to_string(),
                        event.as_str(),
                        format!("unexpected field `{key}`"),
                    ));
                }
            }
            if let Some(dec) = obj.get("decision") {
                if dec.as_str() != Some("deny") {
                    return Err(HookRunError::InvalidOutput(
                        command.to_string(),
                        event.as_str(),
                        "decision must be \"deny\"".into(),
                    ));
                }
                if obj.contains_key("additional_context") {
                    return Err(HookRunError::InvalidOutput(
                        command.to_string(),
                        event.as_str(),
                        "cannot combine decision \"deny\" with additional_context".into(),
                    ));
                }
                out.decision = Some("deny".into());
                out.reason = require_non_empty_string(obj.get("reason"), command, event, "reason")?;
            } else {
                if obj.contains_key("reason") {
                    return Err(HookRunError::InvalidOutput(
                        command.to_string(),
                        event.as_str(),
                        "reason requires decision \"deny\"".into(),
                    ));
                }
                out.additional_context = require_non_empty_string(
                    obj.get("additional_context"),
                    command,
                    event,
                    "additional_context",
                )?;
            }
        }
        HookEvent::PreToolUse => {
            for key in obj.keys() {
                if !matches!(key.as_str(), "decision" | "reason") {
                    return Err(HookRunError::InvalidOutput(
                        command.to_string(),
                        event.as_str(),
                        format!("unexpected field `{key}`"),
                    ));
                }
            }
            let Some(dec) = obj.get("decision").and_then(Value::as_str) else {
                return Err(HookRunError::InvalidOutput(
                    command.to_string(),
                    event.as_str(),
                    "missing string field `decision`".into(),
                ));
            };
            if !matches!(dec, "allow" | "deny") {
                return Err(HookRunError::InvalidOutput(
                    command.to_string(),
                    event.as_str(),
                    "decision must be \"allow\" or \"deny\"".into(),
                ));
            }
            if dec == "allow" && obj.contains_key("reason") {
                return Err(HookRunError::InvalidOutput(
                    command.to_string(),
                    event.as_str(),
                    "reason is only allowed with decision \"deny\"".into(),
                ));
            }
            out.decision = Some(dec.into());
            out.reason = require_non_empty_string(obj.get("reason"), command, event, "reason")?;
        }
        HookEvent::Stop => {
            for key in obj.keys() {
                if !matches!(key.as_str(), "decision" | "reason") {
                    return Err(HookRunError::InvalidOutput(
                        command.to_string(),
                        event.as_str(),
                        format!("unexpected field `{key}`"),
                    ));
                }
            }
            if obj.get("decision").and_then(Value::as_str) != Some("continue") {
                return Err(HookRunError::InvalidOutput(
                    command.to_string(),
                    event.as_str(),
                    "decision must be \"continue\"".into(),
                ));
            }
            out.decision = Some("continue".into());
            out.reason = require_non_empty_string(obj.get("reason"), command, event, "reason")?;
        }
    }
    Ok(out)
}

fn require_non_empty_string(
    val: Option<&Value>,
    command: &str,
    event: HookEvent,
    field: &str,
) -> Result<Option<String>, HookRunError> {
    let Some(val) = val else {
        return Ok(None);
    };
    let Some(s) = val.as_str() else {
        return Err(HookRunError::InvalidOutput(
            command.to_string(),
            event.as_str(),
            format!("`{field}` must be a string"),
        ));
    };
    if s.trim().is_empty() {
        return Err(HookRunError::InvalidOutput(
            command.to_string(),
            event.as_str(),
            format!("`{field}` must not be blank"),
        ));
    }
    Ok(Some(s.to_string()))
}
