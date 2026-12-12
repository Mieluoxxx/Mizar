//! ACP v2 工具审批门禁插件（`tools/pre-execute` 瀑布流 -> `session/request_permission`）。
//!
//! - `Auto`：全部放行。
//! - `ReadOnly`：仅放行 `annotations.read_only == true` 的工具。
//! - `Ask`：对非只读且未命中会话白/黑名单的工具，通过 `ForegroundState::with_user_action`
//!   向 Client 发起 ACP v2 `session/request_permission`：
//!   - `bash` 使用 `PermissionSubject::Command`
//!   - 其他工具使用 `PermissionSubject::ToolCall`
//!   - 收到会话取消时调用 `SentRequest::cancellation_handle().cancel()` 主动发 `$/cancel_request`。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use agent_client_protocol::Client;
use agent_client_protocol::v2::{ConnectionTo, schema};
use cordis::{BoxFuture, Context, CordisError, DisposableHandle, Next};
use mizar_tools::{EVENT_TOOLS_PRE_EXECUTE, PreExecuteDecision, ToolExecution, ToolsContextExt};
use tokio_util::sync::CancellationToken;

use crate::config_options::AcpApprovalMode;
use crate::foreground::ForegroundState;
use crate::replay::{classify_tool_kind, format_tool_title};

const OPT_ALLOW_ONCE: &str = "allow_once";

enum ApprovalRoute {
    Allow,
    Deny(String),
    Ask {
        cwd: PathBuf,
        foreground: ForegroundState,
        turn_cancel: CancellationToken,
    },
}
const OPT_ALLOW_ALWAYS: &str = "allow_always";
const OPT_REJECT_ONCE: &str = "reject_once";
const OPT_REJECT_ALWAYS: &str = "reject_always";

pub struct SessionApprovalEntry {
    pub mode: AcpApprovalMode,
    pub cwd: PathBuf,
    pub foreground: ForegroundState,
    pub turn_cancel: CancellationToken,
    pub always_allowed: HashSet<String>,
    pub always_rejected: HashSet<String>,
}

pub type ApprovalRegistry = Arc<Mutex<HashMap<String, SessionApprovalEntry>>>;

pub fn register_approval_hook(
    ctx: &Context,
    connection: ConnectionTo<Client>,
    registry: ApprovalRegistry,
) -> Result<DisposableHandle, CordisError> {
    let ctx_lookup = ctx.clone();
    ctx.on_waterfall(
        EVENT_TOOLS_PRE_EXECUTE,
        move |exec: ToolExecution,
              next: Next<ToolExecution, BoxFuture<'static, PreExecuteDecision>>| {
            let ctx_inner = ctx_lookup.clone();
            let connection = connection.clone();
            let registry = Arc::clone(&registry);
            Box::pin(async move {
                let Some(session_id) = exec.session_id.clone() else {
                    return next.call(exec).await;
                };

                let read_only = tool_is_read_only(&ctx_inner, &exec.name);
                if read_only {
                    return next.call(exec).await;
                }

                let route = {
                    let guard = registry.lock().unwrap();
                    match guard.get(&session_id) {
                        None => ApprovalRoute::Allow,
                        Some(entry) => match entry.mode {
                            AcpApprovalMode::Auto => ApprovalRoute::Allow,
                            AcpApprovalMode::ReadOnly => ApprovalRoute::Deny(format!(
                                "Session is in read-only mode; tool `{}` is not permitted.",
                                exec.name
                            )),
                            AcpApprovalMode::Ask => {
                                if entry.always_allowed.contains(&exec.name) {
                                    ApprovalRoute::Allow
                                } else if entry.always_rejected.contains(&exec.name) {
                                    ApprovalRoute::Deny(format!(
                                        "Tool `{}` was rejected for this session.",
                                        exec.name
                                    ))
                                } else {
                                    ApprovalRoute::Ask {
                                        cwd: entry.cwd.clone(),
                                        foreground: entry.foreground.clone(),
                                        turn_cancel: entry.turn_cancel.clone(),
                                    }
                                }
                            }
                        },
                    }
                };

                let (cwd, foreground, turn_cancel) = match route {
                    ApprovalRoute::Allow => return next.call(exec).await,
                    ApprovalRoute::Deny(msg) => return PreExecuteDecision::deny(msg),
                    ApprovalRoute::Ask {
                        cwd,
                        foreground,
                        turn_cancel,
                    } => (cwd, foreground, turn_cancel),
                };
                let call_id = exec.call_id.clone();
                let request = build_permission_request(&session_id, &exec, &cwd);

                let outcome = foreground
                    .with_user_action(Some(call_id), turn_cancel, move |cancel| async move {
                        let sent = connection.send_request(request);
                        let cancel_handle = sent.cancellation_handle();
                        let cancel_watcher = tokio::spawn(async move {
                            cancel.cancelled().await;
                            let _ = cancel_handle.cancel();
                        });
                        let response = sent.block_task().await;
                        cancel_watcher.abort();
                        response
                    })
                    .await;

                match outcome {
                    Ok(resp) => match resp.outcome {
                        schema::RequestPermissionOutcome::Selected(selected) => {
                            match selected.option_id.0.as_ref() {
                                OPT_ALLOW_ONCE => next.call(exec).await,
                                OPT_ALLOW_ALWAYS => {
                                    if let Some(entry) =
                                        registry.lock().unwrap().get_mut(&session_id)
                                    {
                                        entry.always_allowed.insert(exec.name.clone());
                                    }
                                    next.call(exec).await
                                }
                                OPT_REJECT_ALWAYS => {
                                    if let Some(entry) =
                                        registry.lock().unwrap().get_mut(&session_id)
                                    {
                                        entry.always_rejected.insert(exec.name.clone());
                                    }
                                    PreExecuteDecision::deny(format!(
                                        "User rejected `{}` for this session.",
                                        exec.name
                                    ))
                                }
                                OPT_REJECT_ONCE => PreExecuteDecision::deny(format!(
                                    "User denied permission for `{}`.",
                                    exec.name
                                )),
                                // ACP v2 规定未提供或无法识别的 optionId 严禁视为批准。
                                _ => PreExecuteDecision::deny(format!(
                                    "Unrecognized permission option for `{}`.",
                                    exec.name
                                )),
                            }
                        }
                        schema::RequestPermissionOutcome::Cancelled(_) | _ => {
                            PreExecuteDecision::deny(format!(
                                "Permission request for `{}` was declined or cancelled.",
                                exec.name
                            ))
                        }
                    },
                    Err(_) => PreExecuteDecision::deny(format!(
                        "Permission request for `{}` failed or was cancelled.",
                        exec.name
                    )),
                }
            })
        },
    )
}

fn tool_is_read_only(ctx: &Context, name: &str) -> bool {
    let Ok(tools) = ctx.tools() else {
        return false;
    };
    tools.has_matching_tool(|tool| tool.name == name && tool.annotations.read_only)
}

fn build_permission_request(
    session_id: &str,
    exec: &ToolExecution,
    cwd: &Path,
) -> schema::RequestPermissionRequest {
    let options = vec![
        schema::PermissionOption::new(
            OPT_ALLOW_ONCE,
            "Allow once",
            schema::PermissionOptionKind::AllowOnce,
        ),
        schema::PermissionOption::new(
            OPT_ALLOW_ALWAYS,
            format!("Always allow {}", exec.name),
            schema::PermissionOptionKind::AllowAlways,
        ),
        schema::PermissionOption::new(
            OPT_REJECT_ONCE,
            "Deny",
            schema::PermissionOptionKind::RejectOnce,
        ),
        schema::PermissionOption::new(
            OPT_REJECT_ALWAYS,
            format!("Always deny {}", exec.name),
            schema::PermissionOptionKind::RejectAlways,
        ),
    ];

    if exec.name == "bash" {
        let command = exec
            .args
            .get("command")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned();
        let mut subject =
            schema::CommandPermissionSubject::new(command.clone(), schema::AbsolutePath::new(cwd));
        if !exec.call_id.is_empty() {
            subject = subject
                .tool_call_id(schema::ToolCallId::new(exec.call_id.clone()))
                .terminal_id(schema::TerminalId::new(exec.call_id.clone()));
        }
        return schema::RequestPermissionRequest::new(
            schema::SessionId::new(session_id.to_owned()),
            "Run shell command?",
            options,
        )
        .description(format!("Execute `{command}` in `{}`", cwd.display()))
        .subject(schema::RequestPermissionSubject::Command(subject));
    }

    let call_id = if exec.call_id.is_empty() {
        format!("perm-{}", uuid::Uuid::new_v4())
    } else {
        exec.call_id.clone()
    };
    let tool_title = format_tool_title(&exec.name, Some(&exec.args));
    let tool_call = schema::ToolCallUpdate::new(call_id)
        .name(exec.name.clone())
        .title(tool_title.clone())
        .kind(classify_tool_kind(&exec.name))
        .status(schema::ToolCallStatus::Pending)
        .raw_input(exec.args.clone());

    schema::RequestPermissionRequest::new(
        schema::SessionId::new(session_id.to_owned()),
        format!("Allow {}?", exec.name),
        options,
    )
    .description(tool_title)
    .subject(schema::RequestPermissionSubject::ToolCall(Box::new(
        schema::ToolCallPermissionSubject::new(tool_call),
    )))
}
