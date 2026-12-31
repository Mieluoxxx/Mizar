use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::Duration;

use cordis::{BoxError, BoxFuture, Cleanup, Context, CordisError, Fiber, Inject, Plugin};
use mizar_agent_loop::{
    AgentInboxClaimedEvent, AgentInboxDeferredEvent, AgentInboxDiscardedEvent,
    AgentInboxInsertedEvent, AgentLoop, AgentReasoningDeltaEvent, AgentRetryEvent,
    AgentStepEndEvent, AgentStepStartEvent, AgentTextDeltaEvent, AgentToolCallEvent,
    AgentToolResultEvent, AgentToolUpdateEvent, AgentTurnEndEvent, AgentTurnInputEvent,
    AgentTurnStartEvent, AgentUsageEvent, EVENT_AGENT_INBOX_CLAIMED, EVENT_AGENT_INBOX_DEFERRED,
    EVENT_AGENT_INBOX_DISCARDED, EVENT_AGENT_INBOX_INSERTED, EVENT_AGENT_REASONING_DELTA,
    EVENT_AGENT_RETRY, EVENT_AGENT_STEP_END, EVENT_AGENT_STEP_START, EVENT_AGENT_TEXT_DELTA,
    EVENT_AGENT_TOOL_CALL, EVENT_AGENT_TOOL_RESULT, EVENT_AGENT_TOOL_UPDATE, EVENT_AGENT_TURN_END,
    EVENT_AGENT_TURN_INPUT, EVENT_AGENT_TURN_START, EVENT_AGENT_USAGE,
};
use mizar_handoff::{
    EVENT_HANDOFF_END, EVENT_HANDOFF_PROGRESS, EVENT_HANDOFF_START, HandoffEndEvent,
    HandoffProgressEvent, HandoffStartEvent,
};
use mizar_jobs::{EVENT_JOB_FINISHED, EVENT_JOB_STARTED, JobEventPayload};
use mizar_llm_types::{ErrorDiagnostic, ImageAttachment, env_secret_values};
use mizar_session::{Session, SessionHeader};
use mizar_tools::{
    ToolAnnotations, ToolCallContext, ToolDefinition, ToolExecutionMode, ToolExposure,
    ToolNamespace, ToolOutput, ToolsContextExt,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

use crate::rpc::{RpcPeer, rpc_params};

pub const DEFAULT_TOOL_INVOKE_TIMEOUT_SECS: u64 = 120;

#[derive(Default)]
pub struct SectionContent {
    pub order: i32,
    pub global: Option<String>,
    pub per_session: HashMap<String, String>,
}

impl SectionContent {
    pub(crate) fn set(&mut self, session_id: Option<String>, text: String) {
        match session_id {
            Some(sid) => {
                self.per_session.insert(sid, text);
            }
            None => {
                self.global = Some(text);
            }
        }
    }
}

pub struct DynamicSectionEntry {
    pub content: Arc<RwLock<SectionContent>>,
    pub cleanup: Cleanup,
}

struct HistoryVersion {
    session: Weak<Session>,
    header: SessionHeader,
    last_seq: u64,
    token: String,
}

#[derive(Clone)]
pub(crate) struct ActiveRoute {
    pub provider: String,
    pub model: Option<String>,
    pub mock_mode: bool,
}

impl ActiveRoute {
    pub fn from_resolved(resolved: &mizar_agent_spine::ResolvedLlmRouter) -> Self {
        let route = &resolved.router.providers[&resolved.active_provider];
        let protocol = route.protocol_for(resolved.active_model.as_deref());
        Self {
            provider: resolved.active_provider.clone(),
            model: resolved.active_model.clone(),
            mock_mode: protocol == mizar_llm_router::ProtocolKind::Mock,
        }
    }
}

pub(crate) struct BridgeState {
    pub ctx: Context,
    pub scope_ctx: Context,
    pub peer: RpcPeer,
    pub workspace: PathBuf,
    pub trust_files: mizar_agent_spine::WorkspaceTrustFiles,
    pub isolated: bool,
    pub tools_mode: crate::runtime::BridgeToolsMode,
    pub(crate) route: RwLock<ActiveRoute>,
    pub mcp_fiber: AsyncMutex<Option<Fiber>>,
    pub tool_updates: AsyncMutex<()>,
    pub session_lifecycle: Arc<tokio::sync::RwLock<()>>,
    session_entries: Mutex<HashMap<String, Weak<AsyncMutex<()>>>>,
    pub dynamic_tools: Mutex<HashMap<String, Cleanup>>,
    pub prompt_sections: Mutex<HashMap<String, DynamicSectionEntry>>,
    pub active_tool_calls: Mutex<HashMap<String, ToolCallContext>>,
    pub(crate) run_tasks: Mutex<tokio::task::JoinSet<()>>,
    pub(crate) stop_runs: CancellationToken,
    pub(crate) project_probe_cancel: Mutex<CancellationToken>,
    pub(crate) project_probe_active: Arc<std::sync::atomic::AtomicUsize>,
    pub(crate) project_probe_done: Arc<tokio::sync::Notify>,
    history_versions: Mutex<HashMap<String, HistoryVersion>>,
}

impl BridgeState {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        ctx: Context,
        scope_ctx: Context,
        peer: RpcPeer,
        workspace: PathBuf,
        trust_files: mizar_agent_spine::WorkspaceTrustFiles,
        isolated: bool,
        tools_mode: crate::runtime::BridgeToolsMode,
        route: ActiveRoute,
        mcp_fiber: Option<Fiber>,
    ) -> Arc<Self> {
        Arc::new(Self {
            ctx,
            scope_ctx,
            peer,
            workspace,
            trust_files,
            isolated,
            tools_mode,
            route: RwLock::new(route),
            mcp_fiber: AsyncMutex::new(mcp_fiber),
            tool_updates: AsyncMutex::new(()),
            session_lifecycle: Arc::default(),
            session_entries: Mutex::default(),
            dynamic_tools: Mutex::new(HashMap::new()),
            prompt_sections: Mutex::new(HashMap::new()),
            active_tool_calls: Mutex::new(HashMap::new()),
            run_tasks: Mutex::default(),
            stop_runs: CancellationToken::new(),
            project_probe_cancel: Mutex::new(CancellationToken::new()),
            project_probe_active: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            project_probe_done: Arc::new(tokio::sync::Notify::new()),
            history_versions: Mutex::default(),
        })
    }

    // Hold the lifecycle read guard first. A cold load must not observe a
    // sibling's temporary lease or a session that it may still roll back.
    pub(crate) async fn lock_session_entry(&self, id: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let entry = {
            let mut entries = self.session_entries.lock().unwrap();
            entries.retain(|_, weak| weak.strong_count() > 0);
            match entries.get(id).and_then(Weak::upgrade) {
                Some(entry) => entry,
                None => {
                    let entry = Arc::new(AsyncMutex::new(()));
                    entries.insert(id.to_owned(), Arc::downgrade(&entry));
                    entry
                }
            }
        };
        entry.lock_owned().await
    }

    pub(crate) fn resolve_route(
        &self,
        provider: Option<String>,
        model: Option<String>,
    ) -> (String, Option<String>) {
        let route = self.route.read().unwrap();
        let provider = provider.unwrap_or_else(|| route.provider.clone());
        let model = if provider == route.provider {
            model.or_else(|| route.model.clone())
        } else {
            model
        };
        (provider, model)
    }

    pub(crate) fn history_version(
        &self,
        session: &Arc<Session>,
        header: &SessionHeader,
        last_seq: u64,
    ) -> Option<String> {
        let mut versions = self.history_versions.lock().unwrap();
        let identity = Arc::downgrade(session);
        if let Some(v) = versions.get(&session.id)
            && v.session.ptr_eq(&identity)
            && v.last_seq == last_seq
            && v.header == *header
        {
            return Some(v.token.clone());
        }
        if session.last_seq() != last_seq || session.header() != *header {
            return None;
        }
        let token = uuid::Uuid::new_v4().to_string();
        versions.insert(
            session.id.clone(),
            HistoryVersion {
                session: identity,
                header: header.clone(),
                last_seq,
                token: token.clone(),
            },
        );
        Some(token)
    }

    pub(crate) fn clear_history_version(&self, session_id: &str) {
        self.history_versions.lock().unwrap().remove(session_id);
    }
}

pub async fn run_cleanup(cleanup: Cleanup) {
    match cleanup {
        Cleanup::Sync(f) => f(),
        Cleanup::Async(f) => f().await,
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegisterToolParams {
    pub name: String,
    pub description: String,
    #[serde(default = "default_object_schema")]
    pub parameters: Value,
    pub output_schema: Option<Value>,
    #[serde(default)]
    pub exposure: Option<ToolExposure>,
    #[serde(default)]
    pub execution_mode: Option<ToolExecutionMode>,
    #[serde(default)]
    pub annotations: Option<ToolAnnotations>,
    #[serde(default)]
    pub namespace: Option<ToolNamespace>,
    #[serde(default)]
    pub default_active: Option<bool>,
    #[serde(default)]
    pub prompt_snippet: Option<String>,
    #[serde(default)]
    pub prompt_guidelines: Option<Vec<String>>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

fn default_object_schema() -> Value {
    json!({
        "type": "object",
        "properties": {},
        "additionalProperties": true
    })
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ToolInvokeResponse {
    #[serde(default)]
    text: String,
    #[serde(default)]
    is_error: bool,
    #[serde(default)]
    images: Vec<ImageAttachment>,
    #[serde(default)]
    structured_content: Option<Value>,
    #[serde(default)]
    details: Option<Value>,
    #[serde(default)]
    yield_turn: bool,
}

struct ActiveToolCallGuard {
    state: Arc<BridgeState>,
    call_id: String,
}

impl Drop for ActiveToolCallGuard {
    fn drop(&mut self) {
        self.state
            .active_tool_calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.call_id);
    }
}

pub fn build_dynamic_tool_definition(
    state: Arc<BridgeState>,
    spec: RegisterToolParams,
) -> ToolDefinition {
    let tool_name = spec.name.clone();
    let timeout = Duration::from_millis(
        spec.timeout_ms
            .unwrap_or(DEFAULT_TOOL_INVOKE_TIMEOUT_SECS * 1000),
    );
    let exec_state = Arc::clone(&state);
    let mut def = ToolDefinition::async_rich_tool(
        spec.name,
        spec.description,
        spec.parameters,
        move |args, call_ctx| {
            let state = Arc::clone(&exec_state);
            let tool_name = tool_name.clone();
            async move {
                let call_id = if call_ctx.exec.call_id.is_empty() {
                    uuid::Uuid::new_v4().to_string()
                } else {
                    call_ctx.exec.call_id.clone()
                };
                let session_id = call_ctx.session_id().map(ToOwned::to_owned);
                let cancel = call_ctx.cancel.clone();

                state
                    .active_tool_calls
                    .lock()
                    .unwrap()
                    .insert(call_id.clone(), call_ctx);
                let _guard = ActiveToolCallGuard {
                    state: Arc::clone(&state),
                    call_id: call_id.clone(),
                };

                let rpc_fut = state.peer.request_params(
                    "tool.invoke",
                    rpc_params! {
                        call_id: &call_id,
                        session_id: &session_id,
                        name: &tool_name,
                        args: &args,
                    },
                    timeout,
                );

                let res = tokio::select! {
                    _ = cancel.cancelled() => {
                        return Ok(ToolOutput::error("tool execution cancelled"));
                    }
                    r = rpc_fut => r,
                };

                match res {
                    Ok(val) => {
                        let parsed: ToolInvokeResponse = serde_json::from_value(val)
                            .map_err(|e| format!("invalid tool.invoke response: {e}"))?;
                        let mut out = if parsed.is_error {
                            ToolOutput::error(parsed.text)
                        } else {
                            ToolOutput::text(parsed.text)
                        };
                        if !parsed.images.is_empty() {
                            out = out.with_images(parsed.images);
                        }
                        if let Some(structured) = parsed.structured_content {
                            out = out.with_structured(structured);
                        }
                        if let Some(details) = parsed.details {
                            out = out.with_details(details);
                        }
                        if parsed.yield_turn {
                            out = out.with_yield_turn(true);
                        }
                        Ok(out)
                    }
                    Err(rpc_err) => {
                        let is_timeout = rpc_err.code == -32001;
                        let diag = ErrorDiagnostic::new(
                            if is_timeout {
                                "bridge.tool_invoke_timeout"
                            } else {
                                "bridge.tool_invoke_failed"
                            },
                            rpc_err.message,
                        )
                        .with_retryable(is_timeout)
                        .with_ctx("rpcCode", rpc_err.code.to_string());
                        Ok(ToolOutput::diagnostic(diag))
                    }
                }
            }
        },
    );

    def.output_schema = spec.output_schema;
    if let Some(exposure) = spec.exposure {
        def = def.with_exposure(exposure);
    }
    if let Some(mode) = spec.execution_mode {
        def = def.with_execution_mode(mode);
    }
    if let Some(annotations) = spec.annotations {
        def = def.with_annotations(annotations);
    }
    if let Some(namespace) = spec.namespace {
        def = def.with_namespace(namespace);
    }
    if let Some(default_active) = spec.default_active {
        def = def.with_default_active(default_active);
    }
    if let Some(snippet) = spec.prompt_snippet {
        def = def.with_prompt_snippet(snippet);
    }
    if let Some(guidelines) = spec.prompt_guidelines {
        def = def.with_prompt_guidelines(guidelines);
    }
    def
}

pub struct BridgePlugin {
    pub state: Arc<BridgeState>,
}

impl Plugin for BridgePlugin {
    type Config = ();

    fn name(&self) -> Option<&str> {
        Some("mizar-bridge-plugin")
    }

    fn inject(&self) -> Inject {
        Inject::from(["llm", "sessions", "tools", "systemPrompt", "agentLoop"])
    }

    fn apply(
        &self,
        ctx: Context,
        _config: Self::Config,
    ) -> BoxFuture<'static, Result<Option<Cleanup>, BoxError>> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            let _ = ctx.service::<AgentLoop>("agentLoop")?;

            subscribe_events(&ctx, Arc::clone(&state))?;

            let cleanup_state = Arc::clone(&state);
            Ok(Some(Cleanup::async_fn(move || async move {
                let tools: Vec<Cleanup> = {
                    let mut map = cleanup_state.dynamic_tools.lock().unwrap();
                    map.drain().map(|(_, c)| c).collect()
                };
                for c in tools {
                    run_cleanup(c).await;
                }
                let sections: Vec<Cleanup> = {
                    let mut map = cleanup_state.prompt_sections.lock().unwrap();
                    map.drain().map(|(_, entry)| entry.cleanup).collect()
                };
                for c in sections {
                    run_cleanup(c).await;
                }
            })))
        })
    }
}

struct EventForwarder<'a> {
    ctx: &'a Context,
    peer: &'a RpcPeer,
}

impl EventForwarder<'_> {
    fn on<E: 'static>(
        &self,
        event: &str,
        handler: impl Fn(&RpcPeer, &E) + Send + Sync + 'static,
    ) -> Result<(), CordisError> {
        let peer = self.peer.clone();
        self.ctx.on(event, move |ev: &E| handler(&peer, ev))?;
        Ok(())
    }
}

fn subscribe_events(ctx: &Context, state: Arc<BridgeState>) -> Result<(), CordisError> {
    let fwd = EventForwarder {
        ctx,
        peer: &state.peer,
    };
    fwd.on(mizar_session::EVENT_SESSION_EVENT, |peer, ev: &mizar_session::SessionEventPayload| {
        if let mizar_session::SessionEvent::Trace {detail:mizar_session::SessionTraceEvent::TurnNotice {turn,severity,text}}=&ev.entry.event {
            peer.notify_params("agent.turn_notice",rpc_params!{session_id:&ev.session.id,turn:turn,severity:severity,text:text,ts_ms:ev.entry.ts,});
        }
    })?;
    fwd.on(EVENT_AGENT_TURN_START, |peer, ev: &AgentTurnStartEvent| {
        peer.notify_params(
            "agent.turn_start",
            rpc_params! {
                session_id: &ev.session.id,
                turn: ev.turn,
                trigger: ev.trigger.as_str(),
                wake_source: &ev.wake_source,
                run_id: crate::handlers::RUN_ID.try_with(Clone::clone).ok(),
                ts_ms: ev.ts_ms,
            },
        );
    })?;
    fwd.on(EVENT_AGENT_TURN_INPUT, |peer, ev: &AgentTurnInputEvent| {
        if ev.is_steer {
            peer.notify_params(
                "agent.steer_applied",
                rpc_params! {
                    session_id: &ev.session.id,
                    turn: ev.turn,
                    seq: ev.seq,
                    text: &ev.text,
                    ts_ms: ev.ts_ms,
                },
            );
        }
    })?;
    fwd.on(
        EVENT_AGENT_INBOX_INSERTED,
        |peer, ev: &AgentInboxInsertedEvent| {
            peer.notify_params(
                "agent.inbox_inserted",
                rpc_params! {
                    session_id: &ev.session_id,
                    message_id: &ev.message_id,
                    preview: &ev.preview,
                    lane: ev.lane.as_str(),
                    source: &ev.source,
                },
            );
        },
    )?;
    fwd.on(
        EVENT_AGENT_INBOX_DEFERRED,
        |peer, ev: &AgentInboxDeferredEvent| {
            peer.notify_params(
                "agent.inbox_deferred",
                rpc_params! {
                    session_id: &ev.session_id,
                    message_ids: &ev.message_ids,
                },
            );
        },
    )?;
    fwd.on(
        EVENT_AGENT_INBOX_CLAIMED,
        |peer, ev: &AgentInboxClaimedEvent| {
            peer.notify_params(
                "agent.inbox_claimed",
                rpc_params! {
                    session_id: &ev.session_id,
                    message_id: &ev.message_id,
                    source: &ev.source,
                    turn: ev.turn,
                },
            );
        },
    )?;
    fwd.on(
        EVENT_AGENT_INBOX_DISCARDED,
        |peer, ev: &AgentInboxDiscardedEvent| {
            peer.notify_params(
                "agent.inbox_discarded",
                rpc_params! {
                    session_id: &ev.session_id,
                    message_ids: &ev.message_ids,
                    reason: ev.reason.as_str(),
                },
            );
        },
    )?;
    fwd.on(EVENT_AGENT_TURN_END, |peer, ev: &AgentTurnEndEvent| {
        peer.notify_params(
            "agent.turn_end",
            rpc_params! {
                session_id: &ev.session.id,
                turn: ev.turn,
                reason: ev.reason.as_str(),
                text: &ev.text,
                steps: ev.steps,
                usage: &ev.usage,
                last_step_outcome: ev.last_step_outcome.as_ref().map(|o| o.as_str()),
                can_resume: ev.can_resume,
                run_id: crate::handlers::RUN_ID.try_with(Clone::clone).ok(),
                error_detail: &ev.error_detail,
                ts_ms: ev.ts_ms,
            },
        );
    })?;
    fwd.on(EVENT_AGENT_STEP_START, |peer, ev: &AgentStepStartEvent| {
        peer.notify_params(
            "agent.step_start",
            rpc_params! {
                session_id: &ev.session.id,
                turn: ev.turn,
                step: ev.step,
                system_prompt_chars: ev.system_prompt_chars,
                tools_count: ev.tools_count,
                ts_ms: ev.ts_ms,
            },
        );
    })?;
    fwd.on(EVENT_AGENT_STEP_END, |peer, ev: &AgentStepEndEvent| {
        peer.notify_params(
            "agent.step_end",
            rpc_params! {
                session_id: &ev.session.id,
                turn: ev.turn,
                step: ev.step,
                provider: &ev.provider,
                model: &ev.model,
                outcome: ev.outcome.as_str(),
                usage: &ev.usage,
                ts_ms: ev.ts_ms,
            },
        );
    })?;
    fwd.on(EVENT_AGENT_TEXT_DELTA, |peer, ev: &AgentTextDeltaEvent| {
        peer.notify_params(
            "agent.text_delta",
            rpc_params! {
                session_id: &ev.session.id,
                text: &ev.text,
                ts_ms: ev.ts_ms,
            },
        );
    })?;
    fwd.on(
        EVENT_AGENT_REASONING_DELTA,
        |peer, ev: &AgentReasoningDeltaEvent| {
            peer.notify_params(
                "agent.reasoning_delta",
                rpc_params! {
                    session_id: &ev.session.id,
                    text: &ev.text,
                    ts_ms: ev.ts_ms,
                },
            );
        },
    )?;
    fwd.on(EVENT_AGENT_TOOL_CALL, |peer, ev: &AgentToolCallEvent| {
        peer.notify_params(
            "agent.tool_call",
            rpc_params! {
                session_id: &ev.session.id,
                call_id: &ev.call.id,
                name: &ev.call.name,
                arguments: &ev.call.arguments,
            },
        );
    })?;
    fwd.on(
        EVENT_AGENT_TOOL_UPDATE,
        |peer, ev: &AgentToolUpdateEvent| {
            peer.notify_params(
                "agent.tool_update",
                rpc_params! {
                    session_id: &ev.session.id,
                    tool_call_id: &ev.tool_call_id,
                    name: &ev.name,
                    preview: &ev.preview,
                    details: &ev.details,
                },
            );
        },
    )?;
    fwd.on(
        EVENT_AGENT_TOOL_RESULT,
        |peer, ev: &AgentToolResultEvent| {
            let error_detail = ev
                .error
                .as_ref()
                .map(|d| d.clone().sanitized(&env_secret_values()));
            peer.notify_params(
                "agent.tool_result",
                rpc_params! {
                    session_id: &ev.session.id,
                    tool_call_id: &ev.tool_call_id,
                    name: &ev.name,
                    content: &ev.content,
                    is_error: ev.is_error,
                    blocked: ev.blocked,
                    details: &ev.details,
                    error_detail: &error_detail,
                },
            );
        },
    )?;
    fwd.on(EVENT_AGENT_RETRY, |peer, ev: &AgentRetryEvent| {
        peer.notify_params(
            "agent.retry",
            rpc_params! {
                session_id: &ev.session.id,
                turn: ev.turn,
                step: ev.step,
                attempt: ev.attempt,
                max_attempts: ev.max_attempts,
                delay_ms: ev.delay_ms,
                reason: &ev.reason,
                reset_draft: ev.reset_draft,
                ts_ms: ev.ts_ms,
            },
        );
    })?;
    fwd.on(EVENT_AGENT_USAGE, |peer, ev: &AgentUsageEvent| {
        peer.notify_params(
            "agent.usage",
            rpc_params! {
                session_id: &ev.session.id,
                usage: &ev.usage,
            },
        );
    })?;
    fwd.on(EVENT_JOB_STARTED, |peer, ev: &JobEventPayload| {
        peer.notify_params(
            "job.started",
            rpc_params! {
                session_id: &ev.session_id,
                job: ev.job.to_event_json(),
            },
        );
    })?;
    fwd.on(EVENT_JOB_FINISHED, |peer, ev: &JobEventPayload| {
        peer.notify_params(
            "job.finished",
            rpc_params! {
                session_id: &ev.session_id,
                job: ev.job.to_event_json(),
            },
        );
    })?;
    fwd.on(EVENT_HANDOFF_START, |peer, ev: &HandoffStartEvent| {
        peer.notify_params(
            "handoff.start",
            rpc_params! {
                session_id: &ev.session_id,
                trigger: ev.trigger.as_str(),
                tokens_before: ev.tokens_before,
                context_window: ev.context_window,
            },
        );
    })?;
    fwd.on(EVENT_HANDOFF_PROGRESS, |peer, ev: &HandoffProgressEvent| {
        peer.notify_params(
            "handoff.progress",
            rpc_params! {
                session_id: &ev.session_id,
                stage: &ev.stage,
                delta_chars: ev.delta_chars,
            },
        );
    })?;
    fwd.on(EVENT_HANDOFF_END, |peer, ev: &HandoffEndEvent| {
        peer.notify_params(
            "handoff.end",
            rpc_params! {
                session_id: &ev.session_id,
                trigger: ev.trigger.as_str(),
                outcome: ev.outcome.as_str(),
                segment_id: &ev.segment_id,
                title: &ev.title,
                tags: &ev.tags,
                tokens_before: ev.tokens_before,
                tokens_after: ev.tokens_after,
                first_kept_seq: ev.first_kept_seq,
                summary_preview: &ev.summary_preview,
                skipped_reason: &ev.skipped_reason,
            },
        );
    })?;
    fwd.on(
        mizar_subagent::EVENT_SUBAGENT_CHANGED,
        |peer, sid: &String| {
            peer.notify_params("subagent.changed", rpc_params! { session_id: sid });
        },
    )?;
    fwd.on(
        mizar_schedule::EVENT_SCHEDULE_CHANGED,
        |peer, sid: &String| {
            peer.notify_params("schedule.changed", rpc_params! { session_id: sid });
        },
    )?;
    Ok(())
}

pub fn serialize_tool_info(info: &mizar_tools::ToolRuntimeInfo) -> Value {
    json!({
        "name": info.name,
        "description": info.description,
        "parameters": info.parameters,
        "outputSchema": info.output_schema,
        "declarable": info.declarable,
        "exposure": info.exposure,
        "executionMode": info.execution_mode,
        "annotations": info.annotations,
        "namespace": info.namespace,
        "defaultActive": info.default_active,
        "promptSnippet": info.prompt_snippet,
        "promptGuidelines": info.prompt_guidelines,
    })
}

pub async fn unregister_dynamic_tool(state: &BridgeState, name: &str) -> bool {
    let cleanup = state.dynamic_tools.lock().unwrap().remove(name);
    if let Some(c) = cleanup {
        run_cleanup(c).await;
        true
    } else {
        false
    }
}

pub fn register_dynamic_tool(
    state: &Arc<BridgeState>,
    spec: RegisterToolParams,
) -> Result<(), String> {
    let tools = state
        .ctx
        .tools()
        .map_err(|e| format!("tools service unavailable: {e}"))?;
    let name = spec.name.clone();
    let def = build_dynamic_tool_definition(Arc::clone(state), spec);
    let cleanup = tools
        .register(def)
        .map_err(|e| format!("failed to register tool \"{name}\": {e}"))?;
    state.dynamic_tools.lock().unwrap().insert(name, cleanup);
    Ok(())
}
