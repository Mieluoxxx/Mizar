use std::collections::HashSet;
use std::fmt;
use std::sync::{Arc, Mutex, RwLock};

use cordis::{
    BoxError, BoxFuture, Cleanup, Context, CordisError, DisposableHandle, Inject, Next, Plugin,
};
use mizar_client_core::{
    ApprovalDecision, ApprovalMode, ClientEvent, PLUGIN_APPROVAL_GATE, truncate_display,
};
use mizar_tools::{
    EVENT_TOOLS_PRE_EXECUTE, PreExecuteDecision, ToolExecution, ToolRuntime, ToolsContextExt,
};
use tokio::sync::mpsc;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApprovalSnapshot {
    pub mode: ApprovalMode,
    pub always_allowed: HashSet<String>,
}

#[derive(Clone)]
pub struct ApprovalGateConfig {
    pub active_session_id: Arc<RwLock<String>>,
    pub snapshot: Arc<RwLock<ApprovalSnapshot>>,
    pub emit: Arc<dyn Fn(ClientEvent) + Send + Sync>,
}

impl fmt::Debug for ApprovalGateConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApprovalGateConfig")
            .field("active_session_id", &self.active_session_id)
            .field("snapshot", &self.snapshot)
            .finish_non_exhaustive()
    }
}

impl ApprovalGateConfig {
    pub fn new(
        active_session_id: Arc<RwLock<String>>,
        snapshot: Arc<RwLock<ApprovalSnapshot>>,
        tx: mpsc::UnboundedSender<ClientEvent>,
    ) -> Self {
        Self::with_callback(active_session_id, snapshot, move |ev| {
            let _ = tx.send(ev);
        })
    }

    pub fn with_callback<F>(
        active_session_id: Arc<RwLock<String>>,
        snapshot: Arc<RwLock<ApprovalSnapshot>>,
        emit: F,
    ) -> Self
    where
        F: Fn(ClientEvent) + Send + Sync + 'static,
    {
        Self {
            active_session_id,
            snapshot,
            emit: Arc::new(emit),
        }
    }
}

#[derive(Default, Clone, Copy)]
pub struct ApprovalGatePlugin;

impl Plugin for ApprovalGatePlugin {
    type Config = ApprovalGateConfig;

    fn name(&self) -> Option<&str> {
        Some(PLUGIN_APPROVAL_GATE)
    }

    fn inject(&self) -> Inject {
        Inject::from(["tools"])
    }

    fn apply(
        &self,
        ctx: Context,
        config: Self::Config,
    ) -> BoxFuture<'static, Result<Option<Cleanup>, BoxError>> {
        Box::pin(async move {
            let _ = ctx.tools()?;
            let c = ctx.clone();
            ctx.effect("mizar-client-approval-gate", move || {
                let emit = Arc::clone(&config.emit);
                let handle = register_approval_hook_with(
                    &c,
                    config.active_session_id,
                    config.snapshot,
                    move |ev| emit(ev),
                )?;
                Ok::<_, CordisError>(Some(Cleanup::async_fn(move || async move {
                    handle.dispose().await;
                })))
            })?;
            Ok(None)
        })
    }
}

pub fn tool_needs_approval(ctx: &Context, tool_name: &str) -> bool {
    let args = serde_json::Value::Null;
    tool_call_needs_approval(ctx, tool_name, &args)
}

pub fn tool_call_needs_approval(ctx: &Context, tool_name: &str, args: &serde_json::Value) -> bool {
    // Outer codemode is an orchestrator; every nested host call runs through execute_nested()
    // and is gated individually by this approval hook (which does not skip exec.nested).
    if tool_name == "codemode" {
        return false;
    }
    !ctx.get::<ToolRuntime>("tools")
        .is_some_and(|rt| rt.is_tool_call_read_only(tool_name, args))
}

pub fn register_approval_hook(
    ctx: &Context,
    tx: mpsc::UnboundedSender<ClientEvent>,
    active_sid: Arc<RwLock<String>>,
    approval_snap: Arc<RwLock<ApprovalSnapshot>>,
) -> Result<DisposableHandle, CordisError> {
    register_approval_hook_with(ctx, active_sid, approval_snap, move |ev| {
        let _ = tx.send(ev);
    })
}

pub fn register_approval_hook_with<F>(
    ctx: &Context,
    active_sid: Arc<RwLock<String>>,
    approval_snap: Arc<RwLock<ApprovalSnapshot>>,
    emit: F,
) -> Result<DisposableHandle, CordisError>
where
    F: Fn(ClientEvent) + Clone + Send + Sync + 'static,
{
    let ctx_lookup = ctx.clone();
    ctx.on_waterfall_with(
        EVENT_TOOLS_PRE_EXECUTE,
        move |exec: ToolExecution,
              next: Next<ToolExecution, BoxFuture<'static, PreExecuteDecision>>| {
            let emit = emit.clone();
            let active_sid = Arc::clone(&active_sid);
            let snap_lock = Arc::clone(&approval_snap);
            let ctx_inner = ctx_lookup.clone();
            Box::pin(async move {
                let needs_prompt = snap_lock.read().ok().is_some_and(|g| {
                    g.mode == ApprovalMode::Ask
                        && !g.always_allowed.contains(&exec.name)
                        && tool_call_needs_approval(&ctx_inner, &exec.name, &exec.args)
                });
                if !needs_prompt {
                    return next.call(exec).await;
                }

                let child = exec.session_id.as_deref().and_then(|id| {
                    let tools = ctx_inner.get::<ToolRuntime>("tools")?;
                    let cfg = tools.session_config(id)?;
                    Some((id, cfg.delegation.as_ref()?.owner.clone()))
                });
                let owner = child
                    .as_ref()
                    .map(|(_, owner)| owner.as_str())
                    .or(exec.session_id.as_deref());
                if owner.is_some_and(|sid| sid != *active_sid.read().unwrap()) {
                    return PreExecuteDecision::deny("会话已切换，取消过期审批请求");
                }

                let raw_args = serde_json::to_string_pretty(&exec.args)
                    .unwrap_or_else(|_| exec.args.to_string());
                let args_preview = match &child {
                    Some((id, _)) => {
                        let target = exec
                            .args
                            .get("path")
                            .and_then(|v| v.as_str())
                            .map(|path| format!("path = {path:?}\n"))
                            .unwrap_or_default();
                        format!(
                            "[{id}] {}\n{target}{}",
                            exec.execution_cwd
                                .as_deref()
                                .unwrap_or_else(|| std::path::Path::new("."))
                                .display(),
                            truncate_display(&exec.args.to_string(), 400)
                        )
                    }
                    None => truncate_display(&raw_args, 400),
                };
                let (tx, rx) = futures::channel::oneshot::channel();
                emit(ClientEvent::ApprovalRequested {
                    tool_name: exec.name.clone(),
                    args_preview,
                    responder: Arc::new(Mutex::new(Some(tx))),
                });

                match rx.await {
                    Ok(_) if owner.is_some_and(|sid| sid != *active_sid.read().unwrap()) => {
                        PreExecuteDecision::deny("会话已切换，取消过期审批请求")
                    }
                    Ok(ApprovalDecision::AllowOnce | ApprovalDecision::AllowAlwaysForTool) => {
                        next.call(exec).await
                    }
                    Ok(ApprovalDecision::DenyWithReason(reason)) => {
                        PreExecuteDecision::deny(reason)
                    }
                    Ok(ApprovalDecision::Deny) | Err(_) => {
                        PreExecuteDecision::deny("用户拒绝执行该工具")
                    }
                }
            })
        },
        cordis::EventOptions {
            priority: mizar_tools::PRIORITY_PRE_EXECUTE_APPROVAL,
            ..Default::default()
        },
    )
}
