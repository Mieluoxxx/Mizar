use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use cordis::{BoxFuture, Cleanup, Context, CordisError, Inject, Next, Service};
use mizar_agent_loop::{
    AgentSessionStartEvent, AgentStopEvent, AgentUserPromptSubmitEvent, EVENT_AGENT_SESSION_START,
    EVENT_AGENT_STOP, EVENT_AGENT_USER_PROMPT_SUBMIT, HOOK_SESSION_START_SOURCE,
    HOOK_USER_PROMPT_SOURCE, HookContextNote,
};
use mizar_tools::ToolsContextExt;
use mizar_tools::{
    EVENT_TOOLS_POST_EXECUTE, EVENT_TOOLS_PRE_EXECUTE, PRIORITY_PRE_EXECUTE_EXTERNAL_HOOKS,
    PostExecuteInput, PreExecuteDecision, ToolContextNote, ToolExecution, ToolResult,
};
use serde_json::{Value, json};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::config::{HookEvent, HookHandlerConfig, HookSource, HooksConfig};
use crate::runner::{HookOutcome, HookRunLimits, run_checked_hook};

pub const SERVICE_HOOKS: &str = "hooks";

#[derive(Debug, Clone)]
pub struct RegisteredHookSourceStatus {
    pub source_id: String,
    pub plugin_id: String,
    pub trusted: bool,
    pub counts: HashMap<String, usize>,
}

pub type HookValidator = Arc<dyn Fn() -> bool + Send + Sync>;

struct RegisteredSource {
    workspace: Option<PathBuf>,
    source: HookSource,
    validate: Option<HookValidator>,
}

type PendingHook = (Arc<RegisteredSource>, HookHandlerConfig);

pub struct HooksBroker {
    ctx: Context,
    config: Mutex<HooksConfig>,
    sources: Mutex<HashMap<String, Arc<RegisteredSource>>>,
}

impl HooksBroker {
    pub fn config(&self) -> HooksConfig {
        self.config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn set_config(&self, config: HooksConfig) {
        *self
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = config;
    }

    pub fn patch_config(
        &self,
        patch: impl FnOnce(&mut HooksConfig) -> Result<(), String>,
    ) -> Result<HooksConfig, String> {
        let mut guard = self
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut next = guard.clone();
        patch(&mut next)?;
        *guard = next.clone();
        Ok(next)
    }

    pub fn register_source(
        self: &Arc<Self>,
        source_id: impl Into<String>,
        source: HookSource,
    ) -> Result<Cleanup, CordisError> {
        self.register_checked_source(source_id, source, None)
    }

    pub fn register_checked_source(
        self: &Arc<Self>,
        source_id: impl Into<String>,
        source: HookSource,
        validate: Option<HookValidator>,
    ) -> Result<Cleanup, CordisError> {
        self.register_scoped_source(source_id, source, None, validate)
    }

    pub fn register_scoped_source(
        self: &Arc<Self>,
        source_id: impl Into<String>,
        source: HookSource,
        workspace: Option<PathBuf>,
        validate: Option<HookValidator>,
    ) -> Result<Cleanup, CordisError> {
        let id = source_id.into();
        let entry = Arc::new(RegisteredSource {
            source,
            validate,
            workspace,
        });
        self.sources
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id.clone(), entry.clone());
        let broker = Arc::clone(self);
        Ok(Cleanup::sync(move || {
            let mut registry = broker
                .sources
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if registry
                .get(&id)
                .is_some_and(|current| Arc::ptr_eq(current, &entry))
            {
                registry.remove(&id);
            }
        }))
    }

    pub fn statuses(&self) -> Vec<RegisteredHookSourceStatus> {
        let guard = self
            .sources
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut out: Vec<_> = guard
            .iter()
            .map(|(source_id, entry)| {
                let src = &entry.source;
                let mut counts = HashMap::new();
                for (ev, handlers) in &src.manifest.hooks {
                    if !handlers.is_empty() {
                        counts.insert(ev.as_str().to_string(), handlers.len());
                    }
                }
                RegisteredHookSourceStatus {
                    source_id: source_id.clone(),
                    plugin_id: src.plugin_id.clone(),
                    trusted: src.trusted,
                    counts,
                }
            })
            .collect();
        out.sort_by(|a, b| a.source_id.cmp(&b.source_id));
        out
    }

    fn collect_handlers(&self, event: HookEvent) -> Option<(HooksConfig, Vec<PendingHook>)> {
        let cfg = self
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if !cfg.enabled {
            return None;
        }
        let guard = self
            .sources
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut items = Vec::new();
        for entry in guard.values() {
            let src = &entry.source;
            if !src.trusted {
                continue;
            }
            if let Some(handlers) = src.manifest.hooks.get(&event) {
                for handler in handlers {
                    items.push((entry.clone(), handler.clone()));
                }
            }
        }
        if items.is_empty() {
            None
        } else {
            Some((cfg, items))
        }
    }

    async fn dispatch(
        &self,
        event: HookEvent,
        payload: Value,
        execution: Option<&ToolExecution>,
        cancel: &CancellationToken,
    ) -> Vec<(String, HookOutcome)> {
        let Some((cfg, items)) = self.collect_handlers(event) else {
            return Vec::new();
        };
        let mut set = JoinSet::new();
        let limits = HookRunLimits {
            default_timeout_ms: cfg.timeout_ms,
            max_stdout_bytes: cfg.max_stdout_bytes,
            max_stderr_bytes: cfg.max_stderr_bytes,
        };
        let session = payload.get("session_id").and_then(Value::as_str);
        let tools = self.ctx.tools().ok();
        let config = session.and_then(|sid| tools.as_ref()?.session_config(sid));
        for (entry, handler) in items {
            if let Some(root) = &entry.workspace
                && (tools.is_none()
                    || execution.is_some_and(|exec| !exec.matches_workspace(root))
                    || config
                        .as_ref()
                        .is_some_and(|cfg| !cfg.matches_workspace(root)))
            {
                continue;
            }
            let payload = payload.clone();
            let cancel = cancel.clone();
            set.spawn(async move {
                let source = &entry.source;
                let plugin_id = source.plugin_id.clone();
                let res = run_checked_hook(
                    source,
                    event,
                    &handler,
                    &payload,
                    limits,
                    &cancel,
                    entry.validate.as_ref(),
                )
                .await;
                (plugin_id, handler.command, res)
            });
        }
        let logger = self.ctx.logger_named("hooks");
        let mut results = Vec::new();
        while let Some(joined) = set.join_next().await {
            match joined {
                Ok((plugin_id, _cmd, Ok(outcome))) => {
                    results.push((plugin_id, outcome));
                }
                Ok((plugin_id, cmd, Err(err))) => {
                    logger.error(format!(
                        "hook `{plugin_id}` ({} `{cmd}`) failed: {err}",
                        event.as_str()
                    ));
                }
                Err(err) => {
                    logger.error(format!("hook task panicked for {}: {err}", event.as_str()));
                }
            }
        }
        results
    }
}

impl Service for HooksBroker {
    type Config = HooksConfig;

    fn service_name() -> &'static str {
        SERVICE_HOOKS
    }

    fn plugin_name() -> &'static str {
        "HooksBroker"
    }

    fn inject() -> Inject {
        Inject::from(["tools"])
    }

    fn create(ctx: &Context, config: Self::Config) -> Result<Arc<Self>, CordisError> {
        Ok(Arc::new(Self {
            ctx: ctx.clone(),
            config: Mutex::new(config),
            sources: Mutex::new(HashMap::new()),
        }))
    }

    fn init(self: Arc<Self>, ctx: &Context) -> BoxFuture<'static, Result<(), CordisError>> {
        let ctx = ctx.clone();
        Box::pin(async move {
            let broker_pre = Arc::clone(&self);
            let pre_handle = ctx.on_waterfall_with(
                EVENT_TOOLS_PRE_EXECUTE,
                move |exec: ToolExecution,
                      next: Next<ToolExecution, BoxFuture<'static, PreExecuteDecision>>| {
                    let broker = Arc::clone(&broker_pre);
                    Box::pin(async move {
                        let run_nested = broker
                            .config
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .run_nested_tool_calls;
                        if exec.nested && !run_nested {
                            return next.call(exec).await;
                        }
                        let mut payload = json!({
                            "event": "PreToolUse",
                            "tool_name": exec.name,
                            "tool_input": exec.args,
                            "session_id": exec.session_id,
                            "call_id": exec.call_id,
                        });
                        if let Some(ref profile) = exec.tool_profile {
                            payload["tool_profile"] = json!({
                                "name": profile.name,
                                "input": profile.input,
                            });
                        }
                        let cancel = CancellationToken::new();
                        let outcomes = broker.dispatch(HookEvent::PreToolUse, payload, Some(&exec), &cancel).await;
                        if let Some((plugin_id, deny)) = outcomes
                            .into_iter()
                            .find(|(_, o)| o.decision.as_deref() == Some("deny"))
                        {
                            let reason = deny
                                .reason
                                .unwrap_or_else(|| format!("denied by hook `{plugin_id}`"));
                            return PreExecuteDecision::deny(reason);
                        }
                        // Agent Plugins 1.1: explicit allow never bypasses host human approval.
                        next.call(exec).await
                    }) as BoxFuture<'static, PreExecuteDecision>
                },
                cordis::EventOptions {
                    priority: PRIORITY_PRE_EXECUTE_EXTERNAL_HOOKS,
                    ..Default::default()
                },
            )?;
            ctx.effect("hooks.pre-execute", move || {
                Ok::<_, CordisError>(Some(Cleanup::async_fn(move || async move {
                    pre_handle.dispose().await;
                })))
            })?;

            let broker_post = Arc::clone(&self);
            let post_handle = ctx.on_waterfall(
                EVENT_TOOLS_POST_EXECUTE,
                move |input: PostExecuteInput,
                      next: Next<PostExecuteInput, BoxFuture<'static, ToolResult>>| {
                    let broker = Arc::clone(&broker_post);
                    Box::pin(async move {
                        let run_nested = broker
                            .config
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .run_nested_tool_calls;
                        if input.result.blocked || (input.exec.nested && !run_nested) {
                            return next.call(input).await;
                        }
                        let mut payload = json!({
                            "event": "PostToolUse",
                            "tool_name": input.exec.name,
                            "tool_input": input.exec.args,
                            "tool_result": {
                                "content": input.result.content,
                                "is_error": input.result.is_error,
                            },
                            "session_id": input.exec.session_id,
                            "call_id": input.exec.call_id,
                        });
                        if let Some(ref profile) = input.exec.tool_profile {
                            let mut prof = json!({
                                "name": profile.name,
                                "input": profile.input,
                            });
                            if let Some(ref res) = profile.result {
                                prof["result"] = res.clone();
                            }
                            payload["tool_profile"] = prof;
                        }
                        let cancel = input.cancel.clone();
                        let outcomes = broker
                            .dispatch(HookEvent::PostToolUse, payload, Some(&input.exec), &cancel)
                            .await;
                        let mut result = next.call(input).await;
                        for (plugin_id, out) in outcomes {
                            if let Some(text) = out.additional_context {
                                result.additional_contexts.push(ToolContextNote {
                                    source: format!("hook:{plugin_id}"),
                                    text,
                                });
                            }
                        }
                        result
                    }) as BoxFuture<'static, ToolResult>
                },
            )?;
            ctx.effect("hooks.post-execute", move || {
                Ok::<_, CordisError>(Some(Cleanup::async_fn(move || async move {
                    post_handle.dispose().await;
                })))
            })?;

            let broker_ss = Arc::clone(&self);
            let ss_handle = ctx.on_serial::<AgentSessionStartEvent, (), _, _>(
                EVENT_AGENT_SESSION_START,
                move |ev: AgentSessionStartEvent| {
                    let broker = Arc::clone(&broker_ss);
                    async move {
                        let payload = json!({
                            "event": "SessionStart",
                            "session_id": ev.session.id,
                        });
                        let outcomes = broker
                            .dispatch(HookEvent::SessionStart, payload, None, &ev.cancel)
                            .await;
                        let mut ctx_notes = ev
                            .contexts
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        for (plugin_id, out) in outcomes {
                            if let Some(text) = out.additional_context {
                                ctx_notes.push(HookContextNote {
                                    source: format!("{HOOK_SESSION_START_SOURCE}:{plugin_id}"),
                                    text,
                                });
                            }
                        }
                        None
                    }
                },
            )?;
            ctx.effect("hooks.session-start", move || {
                Ok::<_, CordisError>(Some(Cleanup::async_fn(move || async move {
                    ss_handle.dispose().await;
                })))
            })?;

            let broker_ups = Arc::clone(&self);
            let ups_handle = ctx.on_serial::<AgentUserPromptSubmitEvent, (), _, _>(
                EVENT_AGENT_USER_PROMPT_SUBMIT,
                move |ev: AgentUserPromptSubmitEvent| {
                    let broker = Arc::clone(&broker_ups);
                    async move {
                        let payload = json!({
                            "event": "UserPromptSubmit",
                            "session_id": ev.session.id,
                            "prompt": ev.input,
                            "is_subagent": ev.is_subagent,
                        });
                        let outcomes = broker
                            .dispatch(HookEvent::UserPromptSubmit, payload, None, &ev.cancel)
                            .await;
                        let mut decision = ev
                            .decision
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if let Some((plugin_id, deny)) = outcomes
                            .iter()
                            .find(|(_, o)| o.decision.as_deref() == Some("deny"))
                        {
                            decision.denied_reason = Some(
                                deny.reason
                                    .clone()
                                    .unwrap_or_else(|| format!("denied by hook `{plugin_id}`")),
                            );
                            decision.contexts.clear();
                            return None;
                        }
                        for (plugin_id, out) in outcomes {
                            if let Some(text) = out.additional_context {
                                decision.contexts.push(HookContextNote {
                                    source: format!("{HOOK_USER_PROMPT_SOURCE}:{plugin_id}"),
                                    text,
                                });
                            }
                        }
                        None
                    }
                },
            )?;
            ctx.effect("hooks.user-prompt-submit", move || {
                Ok::<_, CordisError>(Some(Cleanup::async_fn(move || async move {
                    ups_handle.dispose().await;
                })))
            })?;

            let broker_stop = Arc::clone(&self);
            let stop_handle =
                ctx.on_serial::<AgentStopEvent, (), _, _>(
                    EVENT_AGENT_STOP,
                    move |ev: AgentStopEvent| {
                        let broker = Arc::clone(&broker_stop);
                        async move {
                            let payload = json!({
                                "event": "Stop",
                                "session_id": ev.session.id,
                                "turn": ev.turn,
                                "continuation_active": ev.continuation_active,
                            });
                            let outcomes = broker
                                .dispatch(HookEvent::Stop, payload, None, &ev.cancel)
                                .await;
                            let mut decision = ev
                                .decision
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            for (plugin_id, out) in outcomes {
                                if out.decision.as_deref() == Some("continue") {
                                    decision.continue_reasons.push(out.reason.unwrap_or_else(
                                        || format!("continue requested by `{plugin_id}`"),
                                    ));
                                }
                            }
                            None
                        }
                    },
                )?;
            ctx.effect("hooks.stop", move || {
                Ok::<_, CordisError>(Some(Cleanup::async_fn(move || async move {
                    stop_handle.dispose().await;
                })))
            })?;

            Ok(())
        })
    }
}

pub trait HooksContextExt {
    fn hooks(&self) -> Result<Arc<HooksBroker>, CordisError>;
}

impl HooksContextExt for Context {
    fn hooks(&self) -> Result<Arc<HooksBroker>, CordisError> {
        self.service::<HooksBroker>(SERVICE_HOOKS)
    }
}
