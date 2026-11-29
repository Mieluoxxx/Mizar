use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use cordis::{BoxError, BoxFuture, Cleanup, Context, CordisError, Fiber, Inject, Plugin};
use mizar_agent_loop::{
    AgentLoop, AgentReasoningDeltaEvent, AgentRetryEvent, AgentStepEndEvent, AgentStepStartEvent,
    AgentTextDeltaEvent, AgentToolCallEvent, AgentToolResultEvent, AgentToolUpdateEvent,
    AgentTurnEndEvent, AgentTurnStartEvent, AgentUsageEvent, EVENT_AGENT_REASONING_DELTA,
    EVENT_AGENT_RETRY, EVENT_AGENT_STEP_END, EVENT_AGENT_STEP_START, EVENT_AGENT_TEXT_DELTA,
    EVENT_AGENT_TOOL_CALL, EVENT_AGENT_TOOL_RESULT, EVENT_AGENT_TOOL_UPDATE, EVENT_AGENT_TURN_END,
    EVENT_AGENT_TURN_START, EVENT_AGENT_USAGE,
};
use mizar_compaction::{CompactionEndEvent, EVENT_COMPACTION_END};
use mizar_llm_types::ImageAttachment;
use mizar_tools::{
    ToolAnnotations, ToolCallContext, ToolDefinition, ToolExecutionMode, ToolExposure,
    ToolNamespace, ToolOutput, ToolsContextExt,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio_util::sync::CancellationToken;

use crate::rpc::{RpcError, RpcPeer};

pub const DEFAULT_TOOL_INVOKE_TIMEOUT_SECS: u64 = 120;

#[derive(Default)]
pub struct SectionContent {
    pub order: i32,
    pub global: Option<String>,
    pub per_session: HashMap<String, String>,
}

pub struct DynamicSectionEntry {
    pub content: Arc<RwLock<SectionContent>>,
    pub cleanup: Cleanup,
}

pub struct ActiveRun {
    pub run_id: String,
    pub cancel: CancellationToken,
}

pub struct BridgeState {
    pub ctx: Context,
    pub peer: RpcPeer,
    pub workspace: PathBuf,
    pub isolated: bool,
    pub mock_mode: bool,
    pub active_provider: String,
    pub active_model: Option<String>,
    pub mcp_fiber: AsyncMutex<Option<Fiber>>,
    pub dynamic_tools: Mutex<HashMap<String, Cleanup>>,
    pub prompt_sections: Mutex<HashMap<String, DynamicSectionEntry>>,
    pub active_tool_calls: Mutex<HashMap<String, ToolCallContext>>,
    pub active_runs: Mutex<HashMap<String, ActiveRun>>,
    pub shutdown: Arc<Notify>,
}

impl BridgeState {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        ctx: Context,
        peer: RpcPeer,
        workspace: PathBuf,
        isolated: bool,
        mock_mode: bool,
        active_provider: String,
        active_model: Option<String>,
        mcp_fiber: Option<Fiber>,
        shutdown: Arc<Notify>,
    ) -> Arc<Self> {
        Arc::new(Self {
            ctx,
            peer,
            workspace,
            isolated,
            mock_mode,
            active_provider,
            active_model,
            mcp_fiber: AsyncMutex::new(mcp_fiber),
            dynamic_tools: Mutex::new(HashMap::new()),
            prompt_sections: Mutex::new(HashMap::new()),
            active_tool_calls: Mutex::new(HashMap::new()),
            active_runs: Mutex::new(HashMap::new()),
            shutdown,
        })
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
            .unwrap()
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

                let rpc_fut = state.peer.request(
                    "tool.invoke",
                    json!({
                        "callId": call_id,
                        "sessionId": session_id,
                        "name": tool_name,
                        "args": args,
                    }),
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
                        Ok(out)
                    }
                    Err(RpcError { message, .. }) => Ok(ToolOutput::error(message)),
                }
            }
        },
    );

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
            // Confirm AgentLoop service is accessible; subscriptions bind to this fiber.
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

fn subscribe_events(ctx: &Context, state: Arc<BridgeState>) -> Result<(), CordisError> {
    {
        let peer = state.peer.clone();
        ctx.on(EVENT_AGENT_TURN_START, move |ev: &AgentTurnStartEvent| {
            peer.notify(
                "agent.turn_start",
                json!({
                    "sessionId": ev.session.id,
                    "turn": ev.turn,
                    "tsMs": ev.ts_ms,
                }),
            );
        })?;
    }
    {
        let peer = state.peer.clone();
        ctx.on(EVENT_AGENT_TURN_END, move |ev: &AgentTurnEndEvent| {
            peer.notify(
                "agent.turn_end",
                json!({
                    "sessionId": ev.session.id,
                    "turn": ev.turn,
                    "reason": ev.reason.as_str(),
                    "tsMs": ev.ts_ms,
                }),
            );
        })?;
    }
    {
        let peer = state.peer.clone();
        ctx.on(EVENT_AGENT_STEP_START, move |ev: &AgentStepStartEvent| {
            peer.notify(
                "agent.step_start",
                json!({
                    "sessionId": ev.session.id,
                    "turn": ev.turn,
                    "step": ev.step,
                    "systemPromptChars": ev.system_prompt_chars,
                    "toolsCount": ev.tools_count,
                    "tsMs": ev.ts_ms,
                }),
            );
        })?;
    }
    {
        let peer = state.peer.clone();
        ctx.on(EVENT_AGENT_STEP_END, move |ev: &AgentStepEndEvent| {
            peer.notify(
                "agent.step_end",
                json!({
                    "sessionId": ev.session.id,
                    "turn": ev.turn,
                    "step": ev.step,
                    "provider": ev.provider,
                    "model": ev.model,
                    "outcome": ev.outcome.as_str(),
                    "usage": ev.usage,
                    "tsMs": ev.ts_ms,
                }),
            );
        })?;
    }
    {
        let peer = state.peer.clone();
        ctx.on(EVENT_AGENT_TEXT_DELTA, move |ev: &AgentTextDeltaEvent| {
            peer.notify(
                "agent.text_delta",
                json!({
                    "sessionId": ev.session.id,
                    "text": ev.text,
                    "tsMs": ev.ts_ms,
                }),
            );
        })?;
    }
    {
        let peer = state.peer.clone();
        ctx.on(
            EVENT_AGENT_REASONING_DELTA,
            move |ev: &AgentReasoningDeltaEvent| {
                peer.notify(
                    "agent.reasoning_delta",
                    json!({
                        "sessionId": ev.session.id,
                        "text": ev.text,
                        "tsMs": ev.ts_ms,
                    }),
                );
            },
        )?;
    }
    {
        let peer = state.peer.clone();
        ctx.on(EVENT_AGENT_TOOL_CALL, move |ev: &AgentToolCallEvent| {
            peer.notify(
                "agent.tool_call",
                json!({
                    "sessionId": ev.session.id,
                    "callId": ev.call.id,
                    "name": ev.call.name,
                    "arguments": ev.call.arguments,
                }),
            );
        })?;
    }
    {
        let peer = state.peer.clone();
        ctx.on(EVENT_AGENT_TOOL_UPDATE, move |ev: &AgentToolUpdateEvent| {
            peer.notify(
                "agent.tool_update",
                json!({
                    "sessionId": ev.session.id,
                    "toolCallId": ev.tool_call_id,
                    "name": ev.name,
                    "preview": ev.preview,
                    "details": ev.details,
                }),
            );
        })?;
    }
    {
        let peer = state.peer.clone();
        ctx.on(EVENT_AGENT_TOOL_RESULT, move |ev: &AgentToolResultEvent| {
            peer.notify(
                "agent.tool_result",
                json!({
                    "sessionId": ev.session.id,
                    "toolCallId": ev.tool_call_id,
                    "name": ev.name,
                    "content": ev.content,
                    "isError": ev.is_error,
                    "blocked": ev.blocked,
                    "details": ev.details,
                }),
            );
        })?;
    }
    {
        let peer = state.peer.clone();
        ctx.on(EVENT_AGENT_RETRY, move |ev: &AgentRetryEvent| {
            peer.notify(
                "agent.retry",
                json!({
                    "sessionId": ev.session.id,
                    "turn": ev.turn,
                    "step": ev.step,
                    "attempt": ev.attempt,
                    "maxAttempts": ev.max_attempts,
                    "delayMs": ev.delay_ms,
                    "reason": ev.reason,
                    "resetDraft": ev.reset_draft,
                    "tsMs": ev.ts_ms,
                }),
            );
        })?;
    }
    {
        let peer = state.peer.clone();
        ctx.on(EVENT_AGENT_USAGE, move |ev: &AgentUsageEvent| {
            peer.notify(
                "agent.usage",
                json!({
                    "sessionId": ev.session.id,
                    "usage": ev.usage,
                }),
            );
        })?;
    }
    {
        let peer = state.peer.clone();
        ctx.on(EVENT_COMPACTION_END, move |ev: &CompactionEndEvent| {
            peer.notify(
                "compaction.end",
                json!({
                    "sessionId": ev.session_id,
                    "trigger": ev.trigger.as_str(),
                    "outcome": ev.outcome.as_str(),
                    "tokensBefore": ev.tokens_before,
                    "tokensAfter": ev.tokens_after,
                    "firstKeptSeq": ev.first_kept_seq,
                    "summaryPreview": ev.summary_preview,
                    "skippedReason": ev.skipped_reason,
                }),
            );
        })?;
    }
    Ok(())
}

pub fn serialize_tool_info(info: &mizar_tools::ToolRuntimeInfo) -> Value {
    json!({
        "name": info.name,
        "description": info.description,
        "parameters": info.parameters,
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
