use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use cordis::Service;
use futures::StreamExt;
use mizar_agent_loop::{AgentLoop, AgentLoopContextExt, InboxMessage, RunOptions};
use mizar_handoff::{HandoffRuntime, ManualHandoffOptions};
use mizar_llm::{
    BlockAssembler, GenerateOptions, LlmContextExt, Message, ProviderInfo, ToDiagnostic,
};
use mizar_llm_router::{LlmRouter, RouterConfig};
use mizar_llm_types::{ErrorDiagnostic, ImageAttachment, ReasoningEffort, env_secret_values};
use mizar_mcp::{
    McpConnectionState, McpManager, McpPluginConfig, McpServerConfig, McpServerStatus,
};
use mizar_plugins::{PluginManager, PluginSnapshot, SERVICE_PLUGINS};
use mizar_session::{
    HistoryPage, PersistenceError, SegmentDetail, Session, SessionContextExt, SessionCreateOptions,
    SessionEvent, SessionHeader, SessionListQuery, SessionPersistenceContextExt,
    SessionPersistenceHandle, SessionStore, render_segment_index_for,
};
use mizar_system_prompt::{PromptSection, SystemPromptContextExt};
use mizar_tools::trust::{ProjectTrustStore, TrustStatus};
use mizar_tools::{SessionToolConfig, ToolRuntime, ToolsContextExt};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};

use crate::bridge_plugin::{
    ActiveRoute, BridgeState, DynamicSectionEntry, RegisterToolParams, SectionContent,
    register_dynamic_tool, run_cleanup, serialize_tool_info, unregister_dynamic_tool,
};
use crate::rpc::RpcError;
use crate::{BRIDGE_PROTOCOL_VERSION, bridge_version};

mod extensions;
mod mcp_manage;

pub async fn dispatch_rpc(
    state: Arc<BridgeState>,
    method: String,
    params: Value,
) -> Result<Value, RpcError> {
    let logger = state.ctx.logger_named("bridge.rpc");
    let lifecycle = state.session_lifecycle.clone();
    let (_write, _read) = match method.as_str() {
        "session.unload" | "session.create" => (Some(lifecycle.write().await), None),
        // Compact guards only its synchronous reservation, not the model call.
        "session.compact" => (None, None),
        "turn.run"
        | "turn.resume"
        | "turn.followup"
        | "turn.steer"
        | "turn.remove_inbox"
        | "tools.set_session_active"
        | "prompt.set_section"
        | "subagent.spawn"
        | "subagent.send"
        | "schedule.create" => (None, Some(lifecycle.read().await)),
        name if name.starts_with("session.") => (None, Some(lifecycle.read().await)),
        _ => (None, None),
    };
    let res = match method.as_str() {
        "runtime.info" => handle_runtime_info(state).await,
        "router.reload" => handle_router_reload(state, params).await,
        "llm.complete" => handle_llm_complete(state, params).await,
        "session.create" => handle_session_create(state, params).await,
        "session.configure" => handle_session_configure(state, params).await,
        "session.append_notice" => handle_session_append_notice(state, params).await,
        "session.list" => handle_session_list(state, params).await,
        "session.history" => handle_session_history(state, params).await,
        "session.list_segments" => handle_session_list_segments(state, params).await,
        "session.read_segment" => handle_session_read_segment(state, params).await,
        "session.fork" => handle_session_fork(state, params).await,
        "session.compact" => {
            state
                .peer
                .produce(handle_session_compact(Arc::clone(&state), params))
                .await
        }
        "session.context_pressure" => handle_session_context_pressure(state, params).await,
        "session.set_tool_policy" => handle_session_set_tool_policy(state, params).await,
        "session.unload" => handle_session_unload(state, params).await,
        "handoff.set_config" => handle_handoff_set_config(state, params).await,
        "prompt.set_section" => handle_prompt_set_section(state, params).await,
        "prompt.remove_section" => handle_prompt_remove_section(state, params).await,
        "tools.register" => handle_tools_register(state, params).await,
        "tools.unregister" => handle_tools_unregister(state, params).await,
        "tools.list" => handle_tools_list(state).await,
        "tools.set_session_active" => handle_tools_set_session_active(state, params).await,
        "tool.emit_update" => {
            state
                .peer
                .produce(handle_tool_emit_update(Arc::clone(&state), params))
                .await
        }
        "mcp.reload" => handle_mcp_reload(state, params).await,
        "mcp.status" => handle_mcp_status(state).await,
        "mcp.add" => mcp_manage::handle_mcp_add(state, params).await,
        "mcp.remove" => mcp_manage::handle_mcp_remove(state, params).await,
        "mcp.enable" => mcp_manage::handle_mcp_set_enabled(state, params, true).await,
        "mcp.disable" => mcp_manage::handle_mcp_set_enabled(state, params, false).await,
        "mcp.probe" => mcp_manage::handle_mcp_probe(state, params).await,
        "plugins.status" => handle_plugins_status(state).await,
        "plugins.reload" => handle_plugins_reload(state).await,
        "trust.status" => handle_trust_status(state).await,
        "trust.approve" => extensions::handle_trust_approve(state).await,
        "trust.revoke" => extensions::handle_trust_revoke(state).await,
        "skills.list" => extensions::handle_skills_list(state, params).await,
        "trajectory.export" => extensions::handle_trajectory_export(state, params).await,
        "codemode.set_config" => extensions::handle_codemode_set_config(state, params).await,
        "hooks.set_config" => extensions::handle_hooks_set_config(state, params).await,
        "subagent.list" => extensions::handle_subagent_list(state, params).await,
        "subagent.spawn" => extensions::handle_subagent_spawn(state, params).await,
        "subagent.send" => extensions::handle_subagent_send(state, params).await,
        "subagent.stop" => extensions::handle_subagent_stop(state, params).await,
        "schedule.create" => extensions::handle_schedule_create(state, params).await,
        "schedule.list" => extensions::handle_schedule_list(state, params).await,
        "schedule.cancel" => extensions::handle_schedule_cancel(state, params).await,
        "turn.run" => handle_turn_run(state, params).await,
        "turn.resume" => handle_turn_resume(state, params).await,
        "turn.steer" => handle_turn_steer(state, params).await,
        "turn.followup" => handle_turn_followup(state, params).await,
        "turn.remove_inbox" => handle_turn_remove_inbox(state, params).await,
        "turn.cancel" => handle_turn_cancel(state, params).await,
        _ => Err(RpcError::method_not_found(&method)),
    };
    if let Err(ref err) = res {
        logger.warn(format!(
            "method={method} rpcCode={} trace={} code={} msg={:?}",
            err.code,
            err.trace_id().unwrap_or("-"),
            err.diagnostic_code().unwrap_or("rpc.error"),
            err.message,
        ));
    }
    res
}

fn persistence_rpc_error(err: PersistenceError) -> RpcError {
    let rpc_code = if matches!(err, PersistenceError::SessionBusy(_)) {
        -32006
    } else {
        -32603
    };
    RpcError::from_diagnostic(rpc_code, err.to_diagnostic())
}

pub(super) fn parse_params<T: for<'de> Deserialize<'de>>(params: Value) -> Result<T, RpcError> {
    let val = if params.is_null() { json!({}) } else { params };
    serde_json::from_value(val)
        .map_err(|e| RpcError::invalid_params(format!("invalid params: {e}")))
}

fn sessions_service(state: &BridgeState) -> Result<Arc<SessionStore>, RpcError> {
    state
        .ctx
        .sessions()
        .map_err(|e| RpcError::internal(format!("sessions unavailable: {e}")))
}

fn require_session(sessions: &SessionStore, session_id: &str) -> Result<Arc<Session>, RpcError> {
    sessions
        .get(session_id)
        .ok_or_else(|| RpcError::app(-32004, format!("session not found: {session_id}")))
}

fn check_parent_session(header: &SessionHeader) -> Result<(), RpcError> {
    if header.is_subagent() {
        return Err(RpcError::forbidden(
            "Cannot drive or reconfigure a subagent directly. Use subagent.send with its parent session ID.",
        ));
    }
    Ok(())
}

fn check_archived_parent_session(state: &BridgeState, id: &str) -> Result<(), RpcError> {
    // Reject archived children before loading them triggers replay or crash repair.
    if let Some(storage) = state.ctx.session_persistence()
        && let Some(header) = storage.load_header(id).map_err(persistence_rpc_error)?
    {
        check_parent_session(&header)?;
    }
    Ok(())
}

// Inspect persisted metadata without loading a cold session or changing its tool policy.
fn check_session_config_target(state: &BridgeState, id: &str) -> Result<(), RpcError> {
    if let Some(session) = sessions_service(state)?.get_loaded(id) {
        check_parent_session(&session.header())
    } else {
        check_archived_parent_session(state, id)
    }
}

// Both explicit and implicit creation must reserve an unused ID before
// publishing an empty session. Never recreate a known archive after a load error.
fn reserve_or_find_parent(
    state: &BridgeState,
    id: &str,
) -> Result<Option<SessionHeader>, RpcError> {
    let Some(storage) = state.ctx.session_persistence() else {
        return Ok(None);
    };
    match storage.reserve_new_session(id) {
        Ok(header) => {
            if let Some(existing) = &header {
                check_parent_session(existing)?;
            }
            Ok(header)
        }
        Err(err @ PersistenceError::SessionBusy(_)) => {
            // A completed child may still be locked by its parent process.
            check_archived_parent_session(state, id)?;
            Err(persistence_rpc_error(err))
        }
        Err(err) => Err(persistence_rpc_error(err)),
    }
}

struct TurnSessionLease {
    session_id: String,
    was_resident: bool,
    acquired_backend: Option<Arc<SessionPersistenceHandle>>,
}

impl TurnSessionLease {
    fn rollback(self, sessions: &SessionStore) -> Result<(), RpcError> {
        let Some(backend) = self.acquired_backend else {
            return Ok(());
        };
        // A failed cold load must not leave a stale snapshot or held lease once
        // other writers can advance the archive. Unloading also returns its lease.
        if self.was_resident
            || !sessions
                .unload(&self.session_id)
                .map_err(persistence_rpc_error)?
        {
            backend
                .release_session_lock(&self.session_id)
                .map_err(persistence_rpc_error)?;
        }
        Ok(())
    }
}

fn acquire_new_lease(
    storage: &Option<Arc<SessionPersistenceHandle>>,
    session_id: &str,
) -> Result<Option<Arc<SessionPersistenceHandle>>, RpcError> {
    let Some(backend) = storage else {
        return Ok(None);
    };
    if backend
        .acquire_session_lock(session_id)
        .map_err(persistence_rpc_error)?
    {
        Ok(Some(Arc::clone(backend)))
    } else {
        Ok(None)
    }
}

fn acquire_turn_session(
    state: &BridgeState,
    id: String,
) -> Result<(Arc<Session>, TurnSessionLease), RpcError> {
    let storage = state.ctx.session_persistence();
    let sessions = sessions_service(state)?;
    if let Some(session) = sessions.get_loaded(&id) {
        check_parent_session(&session.header())?;
        let acquired_backend = acquire_new_lease(&storage, &id)?;
        return Ok((
            session,
            TurnSessionLease {
                session_id: id,
                was_resident: true,
                acquired_backend,
            },
        ));
    }

    if reserve_or_find_parent(state, &id)?.is_some() {
        // Hold the write lease before cold replay so another process's active
        // turn cannot be mistaken for an interrupted turn and repaired.
        let acquired_backend = acquire_new_lease(&storage, &id)?;
        let lease = TurnSessionLease {
            session_id: id.clone(),
            was_resident: false,
            acquired_backend,
        };
        match require_session(&sessions, &id).and_then(|session| {
            check_parent_session(&session.header())?;
            Ok(session)
        }) {
            Ok(session) => Ok((session, lease)),
            Err(err) => {
                lease.rollback(&sessions)?;
                Err(err)
            }
        }
    } else {
        let lease = TurnSessionLease {
            session_id: id.clone(),
            was_resident: false,
            acquired_backend: storage,
        };
        let session = sessions.create(Some(id));
        Ok((session, lease))
    }
}

fn tools_service(state: &BridgeState) -> Result<Arc<ToolRuntime>, RpcError> {
    state
        .ctx
        .tools()
        .map_err(|e| RpcError::internal(format!("tools unavailable: {e}")))
}

fn handoff_service(state: &BridgeState) -> Result<Arc<HandoffRuntime>, RpcError> {
    state
        .ctx
        .get::<HandoffRuntime>("handoff")
        .ok_or_else(|| RpcError::internal("handoff service unavailable"))
}

fn agent_loop_service(state: &BridgeState) -> Result<Arc<AgentLoop>, RpcError> {
    state
        .ctx
        .agent_loop()
        .map_err(|e| RpcError::internal(format!("agentLoop unavailable: {e}")))
}

fn provider_infos(state: &BridgeState) -> Vec<ProviderInfo> {
    state
        .ctx
        .llm()
        .map(|llm| llm.provider_infos())
        .unwrap_or_default()
}

fn collect_mcp_statuses(state: &BridgeState) -> Vec<Value> {
    state
        .ctx
        .get::<McpManager>("mcp")
        .map(|m| m.statuses().into_iter().map(serialize_mcp_status).collect())
        .unwrap_or_default()
}

fn apply_common_tool_config(
    cfg: &mut SessionToolConfig,
    extra_dirs: Option<Vec<String>>,
    env: Option<HashMap<String, String>>,
    secret_env: Option<HashMap<String, String>>,
) {
    if let Some(extra_dirs) = extra_dirs {
        cfg.extra_dirs = extra_dirs.into_iter().map(PathBuf::from).collect();
    }
    if let Some(env) = env {
        cfg.env = env;
    }
    if let Some(secret_env) = secret_env {
        cfg.secret_env = secret_env;
    }
}

fn sorted_keys(map: &HashMap<String, String>) -> Vec<&str> {
    let mut keys: Vec<&str> = map.keys().map(String::as_str).collect();
    keys.sort_unstable();
    keys
}

fn unchanged_history_response(last_seq: u64, version: Option<String>) -> Value {
    json!({ "unchanged": true, "lastSeq": last_seq, "version": version })
}

fn history_page_response(
    header: SessionHeader,
    page: HistoryPage,
    last_seq: u64,
    version: Option<String>,
) -> Value {
    let mut result = json!({
        "header": header,
        "messages": page.messages,
        "lastSeq": last_seq,
        "oldestSeq": page.oldest_seq,
        "hasMore": page.has_more,
    });
    if let Some(version) = version {
        result["version"] = Value::String(version);
    }
    result
}

fn serialize_mcp_status(s: McpServerStatus) -> Value {
    let (state, tools_count, has_resources, error) = match s.state {
        McpConnectionState::Connecting => ("connecting", None, None, None),
        McpConnectionState::Connected {
            tools_count,
            has_resources,
        } => ("connected", Some(tools_count), Some(has_resources), None),
        McpConnectionState::Disabled => ("disabled", None, None, None),
        McpConnectionState::Failed(err) => ("failed", None, None, Some(err)),
    };
    json!({
        "name": s.name,
        "exposure": s.exposure,
        "source": s.source,
        "state": state,
        "toolsCount": tools_count,
        "hasResources": has_resources,
        "error": error,
        "registeredTools": s.registered_tools.into_iter().map(|(n, exp)| json!({
            "name": n,
            "exposure": exp,
        })).collect::<Vec<_>>(),
        "description": s.description,
        "instructions": s.instructions,
    })
}

async fn handle_runtime_info(state: Arc<BridgeState>) -> Result<Value, RpcError> {
    let route = state.route.read().unwrap();
    let providers = provider_infos(&state);
    let tools = state
        .ctx
        .tools()
        .map(|t| {
            t.list_all()
                .iter()
                .map(serialize_tool_info)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let mcp_statuses = collect_mcp_statuses(&state);

    Ok(json!({
        "protocolVersion": BRIDGE_PROTOCOL_VERSION,
        "bridgeVersion": bridge_version(),
        "workspace": state.workspace.display().to_string(),
        "isolated": state.isolated,
        "mockMode": route.mock_mode,
        "toolsMode": state.tools_mode.as_str(),
        "activeProvider": route.provider,
        "activeModel": route.model,
        "providers": providers,
        "tools": tools,
        "mcpStatuses": mcp_statuses,
    }))
}

async fn handle_router_reload(state: Arc<BridgeState>, params: Value) -> Result<Value, RpcError> {
    let cfg: RouterConfig = parse_params(params)?;
    let router = state
        .ctx
        .get::<LlmRouter>("llmRouter")
        .ok_or_else(|| RpcError::internal("llmRouter service unavailable"))?;
    let llm = state
        .ctx
        .llm()
        .map_err(|e| RpcError::internal(e.to_string()))?;
    let mut current = state.route.write().unwrap();
    let resolved = mizar_agent_spine::ResolvedLlmRouter::reselect(cfg, &current.provider)
        .ok_or_else(|| RpcError::invalid_params("providers must not be empty"))?;
    let next = ActiveRoute::from_resolved(&resolved);
    router
        .apply_config(resolved.router)
        .map_err(|e| RpcError::internal(format!("router reload failed: {e}")))?;
    llm.set_default_provider(Some(resolved.active_provider));
    if let Ok(agent_loop) = agent_loop_service(&state) {
        agent_loop.set_default_route(Some(next.provider.clone()), next.model.clone());
    }
    *current = next;
    Ok(json!({ "providers": llm.provider_infos() }))
}

pub(super) fn deserialize_double_option<'de, T, D>(
    deserializer: D,
) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LlmCompleteMessageParam {
    role: String,
    source: Option<String>,
    content: String,
    #[serde(default)]
    images: Vec<ImageAttachment>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LlmCompleteParams {
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    system: Option<String>,
    messages: Vec<LlmCompleteMessageParam>,
    tool_choice: Option<mizar_llm::ToolChoice>,
    #[serde(default)]
    reasoning_effort: Option<ReasoningEffort>,
    #[serde(default)]
    max_tokens: Option<u32>,
    #[serde(default)]
    temperature: Option<f32>,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

async fn handle_llm_complete(state: Arc<BridgeState>, params: Value) -> Result<Value, RpcError> {
    let p: LlmCompleteParams = parse_params(params)?;
    if p.messages.is_empty() {
        return Err(RpcError::invalid_params("messages must not be empty"));
    }
    let mut messages = Vec::with_capacity(p.messages.len());
    for msg in p.messages {
        match msg.role.trim().to_ascii_lowercase().as_str() {
            "system" => messages.push(Message::system(msg.content)),
            "user" => messages.push(Message::user_with_images(msg.content, msg.images)),
            "context" => messages.push(Message::Context {
                format: mizar_llm::ContextFormat::Notice,
                source: context_source(msg.source.as_deref().unwrap_or_default())?,
                content: msg.content,
                images: msg.images,
            }),
            "assistant" => messages.push(Message::assistant_parts(msg.content, Vec::new())),
            other => {
                return Err(RpcError::invalid_params(format!(
                    "unsupported message role \"{other}\": expected system, user, context, or assistant"
                )));
            }
        }
    }

    let llm = state
        .ctx
        .llm()
        .map_err(|e| RpcError::internal(format!("llm unavailable: {e}")))?;

    let (resolved_provider, req_model) = state.resolve_route(p.provider, p.model);
    let route = llm.model_route(Some(&resolved_provider), req_model.as_deref());
    let resolved_model = route
        .as_ref()
        .and_then(|r| r.model.as_ref().map(|m| m.id.clone()))
        .or_else(|| req_model.clone());

    let cancel = state.stop_runs.child_token();
    let opts = GenerateOptions {
        messages: messages.into_iter().map(Into::into).collect(),
        tool_choice: p.tool_choice,
        tools: Vec::new(),
        model: req_model,
        supports_images: None,
        provider: Some(resolved_provider.clone()),
        system: p.system,
        max_tokens: p.max_tokens,
        temperature: p.temperature,
        reasoning_effort: p.reasoning_effort,
        headers: Vec::new(),
        session_id: None,
        connection_scope: None,
        cache_retention: None,
        cancel: cancel.clone(),
    };

    let mut stream = llm
        .stream(opts)
        .map_err(|e| RpcError::from_diagnostic(-32603, e.to_diagnostic()))?;

    let collect_fut = async move {
        let mut assembler = BlockAssembler::new();
        while let Some(item) = stream.next().await {
            match item {
                Ok(chunk) => assembler.push(chunk),
                Err(err) => return Err(err),
            }
        }
        Ok(assembler)
    };

    let collected = if let Some(timeout_ms) = p.timeout_ms {
        match tokio::time::timeout(Duration::from_millis(timeout_ms), collect_fut).await {
            Ok(res) => res,
            Err(_) => {
                cancel.cancel();
                return Err(RpcError::app(
                    -32001,
                    format!("llm.complete timed out after {timeout_ms}ms"),
                ));
            }
        }
    } else {
        collect_fut.await
    };

    let assembler = collected.map_err(|e| RpcError::from_diagnostic(-32603, e.to_diagnostic()))?;

    if let Some(err) = assembler.finish().into_error() {
        return Err(RpcError::from_diagnostic(-32603, err.to_diagnostic()));
    }

    Ok(json!({
        "text": assembler.text(),
        "usage": assembler.usage(),
        "provider": resolved_provider,
        "model": resolved_model,
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionCreateParams {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    restrict_to_workspace: Option<bool>,
    #[serde(default)]
    extra_dirs: Option<Vec<String>>,
    #[serde(default)]
    env: Option<HashMap<String, String>>,
    #[serde(default)]
    secret_env: Option<HashMap<String, String>>,
}

async fn handle_session_create(state: Arc<BridgeState>, params: Value) -> Result<Value, RpcError> {
    let p: SessionCreateParams = parse_params(params)?;
    let sessions = sessions_service(&state)?;
    // Reserve generated IDs too: the caller can share one before the first write.
    let id = p.id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    if sessions.contains_in_memory(&id) {
        return Err(RpcError::app(
            -32006,
            format!("session {id} already loaded"),
        ));
    }
    if reserve_or_find_parent(&state, &id)?.is_some() {
        return Err(RpcError::app(
            -32006,
            format!("session {id} already exists"),
        ));
    }
    let session = sessions.create_with(SessionCreateOptions {
        id: Some(id),
        cwd: p.cwd.clone(),
        title: p.title,
        parent_id: None,
        fork_seq: None,
        ..Default::default()
    });
    let has_tool_cfg = p.cwd.is_some()
        || p.restrict_to_workspace.is_some()
        || p.extra_dirs.is_some()
        || p.env.is_some()
        || p.secret_env.is_some();
    if has_tool_cfg && let Ok(tools) = state.ctx.tools() {
        tools.update_session_config(&session.id, |cfg| {
            if let Some(cwd) = p.cwd {
                cfg.cwd = Some(PathBuf::from(cwd));
            }
            if let Some(restrict) = p.restrict_to_workspace {
                cfg.restrict_to_workspace = Some(restrict);
            }
            apply_common_tool_config(cfg, p.extra_dirs, p.env, p.secret_env);
        });
    }
    Ok(json!({
        "sessionId": session.id,
        "header": session.header(),
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionConfigureParams {
    session_id: String,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    cwd: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    restrict_to_workspace: Option<Option<bool>>,
    #[serde(default)]
    extra_dirs: Option<Vec<String>>,
    #[serde(default)]
    env: Option<HashMap<String, String>>,
    #[serde(default)]
    secret_env: Option<HashMap<String, String>>,
}

async fn handle_session_configure(
    state: Arc<BridgeState>,
    params: Value,
) -> Result<Value, RpcError> {
    let p: SessionConfigureParams = parse_params(params)?;
    let _entry = state.lock_session_entry(&p.session_id).await;
    check_session_config_target(&state, &p.session_id)?;
    let sessions = sessions_service(&state)?;
    let tools = tools_service(&state)?;
    let session = require_session(&sessions, &p.session_id)?;

    if let Some(ref new_cwd) = p.cwd {
        session.set_cwd(new_cwd.clone());
    }
    let header_cwd = session.header().cwd;

    let updated = tools.update_session_config(&session.id, |cfg| {
        if let Some(cwd) = p.cwd {
            cfg.cwd = cwd.map(PathBuf::from);
        } else if cfg.cwd.is_none()
            && let Some(hcwd) = header_cwd
        {
            cfg.cwd = Some(PathBuf::from(hcwd));
        }
        if let Some(restrict) = p.restrict_to_workspace {
            cfg.restrict_to_workspace = restrict;
        }
        apply_common_tool_config(cfg, p.extra_dirs, p.env, p.secret_env);
    });

    Ok(json!({
        "sessionId": session.id,
        "header": session.header(),
        "configured": {
            "cwd": updated.cwd.as_ref().map(|p| p.display().to_string()),
            "restrictToWorkspace": updated.restrict_to_workspace,
            "extraDirs": updated.extra_dirs.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
            "envKeys": sorted_keys(&updated.env),
            "secretEnvKeys": sorted_keys(&updated.secret_env),
        }
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionAppendNoticeParams {
    session_id: String,
    source: String,
    text: String,
    #[serde(default)]
    images: Vec<ImageAttachment>,
}

fn context_source(raw: &str) -> Result<String, RpcError> {
    let source = raw.trim();
    if source.is_empty() {
        return Err(RpcError::invalid_params("source must not be empty"));
    }
    Ok(source.to_owned())
}

async fn handle_session_append_notice(
    state: Arc<BridgeState>,
    params: Value,
) -> Result<Value, RpcError> {
    let p: SessionAppendNoticeParams = parse_params(params)?;
    let _entry = state.lock_session_entry(&p.session_id).await;
    let source = context_source(&p.source)?;
    let sessions = sessions_service(&state)?;
    let session = require_session(&sessions, &p.session_id)?;
    let seq = session.append_returning_seq(SessionEvent::ContextNotice {
        format: mizar_llm::ContextFormat::Notice,
        source,
        text: p.text,
        images: p.images,
    });
    Ok(json!({ "seq": seq }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionListParams {
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    include_subagents: bool,
    #[serde(default)]
    owner_session_id: Option<String>,
}

async fn read_session_data(
    read: impl FnOnce() -> Result<Value, RpcError> + Send + 'static,
) -> Result<Value, RpcError> {
    static READERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
    let permit = READERS.acquire().await.unwrap();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        read()
    })
    .await
    .map_err(|e| RpcError::internal(format!("read session data failed: {e}")))?
}

async fn handle_session_list(state: Arc<BridgeState>, params: Value) -> Result<Value, RpcError> {
    let p: SessionListParams = parse_params(params)?;
    let sessions = sessions_service(&state)?;
    read_session_data(move || {
        let headers = sessions
            .list_headers(&SessionListQuery {
                cwd: p.cwd,
                limit: p.limit,
                include_subagents: p.include_subagents,
                owner_session_id: p.owner_session_id,
            })
            .map_err(persistence_rpc_error)?;
        Ok(json!({ "sessions": headers }))
    })
    .await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SessionIdParams {
    pub(super) session_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionHistoryParams {
    session_id: String,
    #[serde(default)]
    if_version: Option<String>,
    #[serde(default)]
    before_seq: Option<u64>,
    #[serde(default)]
    limit: Option<usize>,
}

async fn handle_session_history(state: Arc<BridgeState>, params: Value) -> Result<Value, RpcError> {
    let p: SessionHistoryParams = parse_params(params)?;
    let sessions = sessions_service(&state)?;
    read_session_data(move || {
        let is_paginated = p.before_seq.is_some() || p.limit.is_some();
        if let Some(session) = sessions.get_loaded(&p.session_id) {
            loop {
                let seq = session.last_seq();
                let header = session.header();
                let version = if p.if_version.is_some() && !is_paginated {
                    let Some(token) = state.history_version(&session, &header, seq) else {
                        continue;
                    };
                    Some(token)
                } else {
                    None
                };
                let unchanged = version.is_some() && version == p.if_version;
                let page = (!unchanged).then(|| session.derive_history_page(p.before_seq, p.limit));
                if session.last_seq() != seq {
                    continue;
                }
                return Ok(match page {
                    Some(page) => history_page_response(header, page, seq, version),
                    None => unchanged_history_response(seq, version),
                });
            }
        }

        let requested = p.if_version.as_deref().filter(|_| !is_paginated);
        let archived = sessions
            .archived_history(&p.session_id, p.before_seq, p.limit, requested)
            .map_err(persistence_rpc_error)?
            .ok_or_else(|| RpcError::app(-32004, format!("session not found: {}", p.session_id)))?;
        Ok(match archived.page {
            Some(page) => {
                history_page_response(archived.header, page, archived.last_seq, archived.version)
            }
            None => unchanged_history_response(archived.last_seq, archived.version),
        })
    })
    .await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionForkParams {
    session_id: String,
    #[serde(default)]
    new_id: Option<String>,
    #[serde(default)]
    at_seq: Option<u64>,
    #[serde(default)]
    title: Option<String>,
}

async fn handle_session_fork(state: Arc<BridgeState>, params: Value) -> Result<Value, RpcError> {
    let p: SessionForkParams = parse_params(params)?;
    // A caller can start a turn on an explicit destination before fork returns.
    // Lock both IDs in a stable order, including for opposing forks.
    let source = p.session_id.as_str();
    let target = p.new_id.as_deref().unwrap_or(source);
    let _first = state.lock_session_entry(source.min(target)).await;
    let _second = if source != target {
        Some(state.lock_session_entry(source.max(target)).await)
    } else {
        None
    };
    let sessions = sessions_service(&state)?;
    let parent = require_session(&sessions, &p.session_id)?;
    let seq = p.at_seq.unwrap_or_else(|| parent.last_seq());
    let child = sessions
        .fork(
            &p.session_id,
            seq,
            SessionCreateOptions {
                id: p.new_id,
                cwd: None,
                title: p.title,
                parent_id: None,
                fork_seq: None,
                ..Default::default()
            },
        )
        .map_err(persistence_rpc_error)?;
    Ok(json!({
        "sessionId": child.id,
        "header": child.header(),
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionCompactParams {
    session_id: String,
    #[serde(default)]
    focus: Option<String>,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    model: Option<String>,
}

async fn handle_session_compact(state: Arc<BridgeState>, params: Value) -> Result<Value, RpcError> {
    let p: SessionCompactParams = parse_params(params)?;
    let lifecycle = state.session_lifecycle.read().await;
    let entry = state.lock_session_entry(&p.session_id).await;
    let sessions = sessions_service(&state)?;
    let session = require_session(&sessions, &p.session_id)?;
    let handoff = handoff_service(&state)?;
    let agent_loop = agent_loop_service(&state)?;
    let (provider, model) = state.resolve_route(p.provider, p.model);
    let options = ManualHandoffOptions {
        provider: Some(provider),
        model,
        focus: p.focus,
    };
    // run_maintenance reserves the slot synchronously. From here is_busy()
    // prevents unload and the agent loop handles busy turns and inbox routing.
    let maintenance = agent_loop.run_maintenance(&p.session_id, move |cancel| async move {
        handoff.handoff_now(session, options, cancel).await
    });
    drop(entry);
    drop(lifecycle);
    let report = maintenance
        .await
        .map_err(|err| RpcError::app(-32006, err.to_string()))?
        .map_err(|e| RpcError::from_diagnostic(-32603, e.to_diagnostic()))?;
    Ok(json!({
        "outcome": report.outcome.as_str(),
        "trigger": report.trigger.as_str(),
        "segmentId": report.segment_id,
        "title": report.title,
        "tags": report.tags,
        "tokensBefore": report.tokens_before,
        "tokensAfter": report.tokens_after,
        "firstKeptSeq": report.first_kept_seq,
        "summaryPreview": report.summary_preview,
        "skippedReason": report.skipped_reason,
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionContextPressureParams {
    session_id: String,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    model: Option<String>,
}

async fn handle_session_context_pressure(
    state: Arc<BridgeState>,
    params: Value,
) -> Result<Value, RpcError> {
    let p: SessionContextPressureParams = parse_params(params)?;
    let _entry = state.lock_session_entry(&p.session_id).await;
    let sessions = sessions_service(&state)?;
    let handoff = handoff_service(&state)?;
    // A pressure query holds no write lease. Residing a cold snapshot here
    // would let a later turn reuse sequence numbers written by another process.
    let session = sessions
        .load_readonly(&p.session_id)
        .map_err(persistence_rpc_error)?
        .ok_or_else(|| RpcError::app(-32004, format!("session not found: {}", p.session_id)))?;
    let (provider, model) = state.resolve_route(p.provider, p.model);
    let report = handoff.inspect_context(&session, Some(&provider), model.as_deref());
    Ok(json!({
        "estimatedTokens": report.estimated_tokens,
        "contextWindow": report.context_window,
        "triggerTokens": report.trigger_tokens,
        "hardTriggerTokens": report.hard_trigger_tokens,
        "effectiveWindow": report.effective_window,
        "ratio": report.ratio,
        "sealedUpToSeq": report.sealed_up_to_seq,
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionReadSegmentParams {
    session_id: String,
    segment_id: String,
    #[serde(default)]
    detail: Option<String>,
}

async fn handle_session_list_segments(
    state: Arc<BridgeState>,
    params: Value,
) -> Result<Value, RpcError> {
    let p: SessionIdParams = parse_params(params)?;
    let sessions = sessions_service(&state)?;
    read_session_data(move || {
        let segments = if let Some(session) = sessions.get_loaded(&p.session_id) {
            session.list_segments()
        } else {
            sessions
                .archived_segments(&p.session_id)
                .map_err(persistence_rpc_error)?
                .ok_or_else(|| {
                    RpcError::app(-32004, format!("session not found: {}", p.session_id))
                })?
        };
        let index = render_segment_index_for(&p.session_id, &segments);
        Ok(json!({
            "segments": segments,
            "index": index,
        }))
    })
    .await
}

async fn handle_session_read_segment(
    state: Arc<BridgeState>,
    params: Value,
) -> Result<Value, RpcError> {
    let p: SessionReadSegmentParams = parse_params(params)?;
    let detail = match p.detail.as_deref() {
        None => SegmentDetail::Default,
        Some(raw) => SegmentDetail::parse(raw).ok_or_else(|| {
            RpcError::invalid_params("detail must be one of: default, tools, full")
        })?,
    };
    let sessions = sessions_service(&state)?;
    read_session_data(move || {
        let record = if let Some(session) = sessions.get_loaded(&p.session_id) {
            session
                .read_segment_record(&p.segment_id, detail)
                .map_err(|msg| RpcError::app(-32004, msg))?
        } else {
            sessions
                .archived_segment(&p.session_id, &p.segment_id, detail)
                .map_err(persistence_rpc_error)?
                .ok_or_else(|| {
                    RpcError::app(-32004, format!("session not found: {}", p.session_id))
                })?
                .map_err(|msg| RpcError::app(-32004, msg))?
        };
        Ok(json!({
            "segmentId": record.meta.id,
            "detail": detail.as_str(),
            "meta": record.meta,
            "digest": record.digest,
            "content": record.content,
        }))
    })
    .await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HandoffSetConfigParams {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    auto_handoff: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    max_context_tokens: Option<Option<u64>>,
    #[serde(default)]
    soft_trigger_ratio: Option<f64>,
    #[serde(default)]
    hard_trigger_ratio: Option<f64>,
    #[serde(default)]
    supersede_reads: Option<bool>,
    #[serde(default)]
    drop_useless: Option<bool>,
    #[serde(default)]
    prune_warm_suffix_tokens: Option<u64>,
    #[serde(default)]
    prune_idle_flush_minutes: Option<u64>,
    #[serde(default)]
    idle_seal_minutes: Option<u64>,
    #[serde(default)]
    idle_seal_min_tokens: Option<u64>,
}

async fn handle_handoff_set_config(
    state: Arc<BridgeState>,
    params: Value,
) -> Result<Value, RpcError> {
    let p: HandoffSetConfigParams = parse_params(params)?;
    if let Some(ratio) = p.soft_trigger_ratio
        && (!ratio.is_finite() || ratio <= 0.0 || ratio > 1.0)
    {
        return Err(RpcError::invalid_params(
            "softTriggerRatio must be a finite number in (0, 1]",
        ));
    }
    if let Some(ratio) = p.hard_trigger_ratio
        && (!ratio.is_finite() || ratio <= 0.0 || ratio > 1.0)
    {
        return Err(RpcError::invalid_params(
            "hardTriggerRatio must be a finite number in (0, 1]",
        ));
    }
    let handoff = handoff_service(&state)?;
    handoff.update_config(|cfg| {
        if let Some(enabled) = p.enabled {
            cfg.enabled = enabled;
        }
        if let Some(auto_handoff) = p.auto_handoff {
            cfg.auto_handoff = auto_handoff;
        }
        if let Some(max_context_tokens) = p.max_context_tokens {
            cfg.max_context_tokens = max_context_tokens.filter(|&cap| cap > 0);
        }
        if let Some(ratio) = p.soft_trigger_ratio {
            cfg.soft_trigger_ratio = ratio;
        }
        if let Some(ratio) = p.hard_trigger_ratio {
            cfg.hard_trigger_ratio = ratio;
        }
        if let Some(supersede_reads) = p.supersede_reads {
            cfg.supersede_reads = supersede_reads;
        }
        if let Some(drop_useless) = p.drop_useless {
            cfg.drop_useless = drop_useless;
        }
        if let Some(tokens) = p.prune_warm_suffix_tokens {
            cfg.prune_warm_suffix_tokens = tokens;
        }
        if let Some(mins) = p.prune_idle_flush_minutes {
            cfg.prune_idle_flush_ms = u128::from(mins).saturating_mul(60_000);
        }
        if let Some(mins) = p.idle_seal_minutes {
            cfg.idle_seal_ms = u128::from(mins).saturating_mul(60_000);
        }
        if let Some(min_tokens) = p.idle_seal_min_tokens {
            cfg.idle_seal_min_tokens = min_tokens;
        }
    });
    let current = handoff.config();
    Ok(json!({
        "enabled": current.enabled,
        "autoHandoff": current.auto_handoff,
        "maxContextTokens": current.max_context_tokens,
        "softTriggerRatio": current.soft_trigger_ratio,
        "hardTriggerRatio": current.hard_trigger_ratio,
        "supersedeReads": current.supersede_reads,
        "dropUseless": current.drop_useless,
        "pruneWarmSuffixTokens": current.prune_warm_suffix_tokens,
        "pruneIdleFlushMinutes": (current.prune_idle_flush_ms / 60_000) as u64,
        "idleSealMinutes": (current.idle_seal_ms / 60_000) as u64,
        "idleSealMinTokens": current.idle_seal_min_tokens,
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionSetToolPolicyParams {
    session_id: String,
    #[serde(default)]
    enable: Option<Vec<String>>,
    #[serde(default)]
    disable: Option<Vec<String>>,
}

async fn handle_session_set_tool_policy(
    state: Arc<BridgeState>,
    params: Value,
) -> Result<Value, RpcError> {
    let p: SessionSetToolPolicyParams = parse_params(params)?;
    check_session_config_target(&state, &p.session_id)?;
    let tools = tools_service(&state)?;
    let active =
        tools.set_session_tool_policy(&p.session_id, p.enable.as_deref(), p.disable.as_deref());
    Ok(json!({ "activeTools": active }))
}

async fn handle_session_unload(state: Arc<BridgeState>, params: Value) -> Result<Value, RpcError> {
    let p: SessionIdParams = parse_params(params)?;
    let agent_loop = agent_loop_service(&state)?;
    if agent_loop.is_busy(&p.session_id) {
        return Err(RpcError::app(
            -32006,
            format!(
                "session \"{}\" has an active turn and cannot be unloaded",
                p.session_id
            ),
        ));
    }
    let sessions = sessions_service(&state)?;
    let tools = state.ctx.tools().ok();

    let unloaded = mizar_jobs::unload_session_with_jobs(&state.ctx, &sessions, &p.session_id)
        .await
        .map_err(persistence_rpc_error)?;

    state.clear_history_version(&p.session_id);
    let cleanups = {
        let mut sections = state.prompt_sections.lock().unwrap();
        sections
            .extract_if(|_, entry| {
                let mut content = entry.content.write().unwrap();
                content.per_session.remove(&p.session_id).is_some()
                    && content.per_session.is_empty()
                    && content.global.is_none()
            })
            .map(|(_, entry)| entry.cleanup)
            .collect::<Vec<_>>()
    };
    for cleanup in cleanups {
        run_cleanup(cleanup).await;
    }
    if let Some(tools) = tools {
        tools.clear_session_config(&p.session_id);
        tools.reset_session_activations(&p.session_id);
    }
    Ok(json!({ "unloaded": unloaded }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetPromptSectionParams {
    id: String,
    #[serde(default)]
    order: Option<i32>,
    content: String,
    #[serde(default)]
    session_id: Option<String>,
}

async fn handle_prompt_set_section(
    state: Arc<BridgeState>,
    params: Value,
) -> Result<Value, RpcError> {
    let p: SetPromptSectionParams = parse_params(params)?;
    let order = p.order.unwrap_or(60);
    let sp = state
        .ctx
        .system_prompt()
        .map_err(|e| RpcError::internal(format!("systemPrompt unavailable: {e}")))?;

    let old_cleanup = {
        let mut map = state.prompt_sections.lock().unwrap();
        if let Some(entry) = map.get(&p.id)
            && entry.content.read().unwrap().order == order
        {
            entry.content.write().unwrap().set(p.session_id, p.content);
            return Ok(json!({ "ok": true }));
        }

        let prev = map.remove(&p.id);
        let mut next = prev.as_ref().map_or_else(SectionContent::default, |entry| {
            let g = entry.content.read().unwrap();
            SectionContent {
                order,
                global: g.global.clone(),
                per_session: g.per_session.clone(),
            }
        });
        next.order = order;
        next.set(p.session_id, p.content);
        let shared = Arc::new(RwLock::new(next));

        let reader = Arc::clone(&shared);
        let cleanup = sp.section(PromptSection::new_contextual(
            p.id.clone(),
            order,
            move |render_ctx| {
                let guard = reader.read().unwrap();
                if let Some(sid) = render_ctx.session_id
                    && let Some(s) = guard.per_session.get(sid)
                {
                    return Some(s.clone());
                }
                guard.global.clone()
            },
        ));
        map.insert(
            p.id,
            DynamicSectionEntry {
                content: shared,
                cleanup,
            },
        );
        prev.map(|e| e.cleanup)
    };

    if let Some(c) = old_cleanup {
        run_cleanup(c).await;
    }
    Ok(json!({ "ok": true }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RemovePromptSectionParams {
    id: String,
    #[serde(default)]
    session_id: Option<String>,
}

async fn handle_prompt_remove_section(
    state: Arc<BridgeState>,
    params: Value,
) -> Result<Value, RpcError> {
    let p: RemovePromptSectionParams = parse_params(params)?;
    let cleanup = {
        let mut map = state.prompt_sections.lock().unwrap();
        if let Some(sid) = p.session_id {
            if let Some(entry) = map.get(&p.id) {
                let (removed, is_empty) = {
                    let mut content = entry.content.write().unwrap();
                    let removed = content.per_session.remove(&sid).is_some();
                    let is_empty = content.global.is_none() && content.per_session.is_empty();
                    (removed, is_empty)
                };
                if is_empty {
                    map.remove(&p.id).map(|e| e.cleanup)
                } else {
                    return Ok(json!({ "removed": removed }));
                }
            } else {
                return Ok(json!({ "removed": false }));
            }
        } else {
            map.remove(&p.id).map(|e| e.cleanup)
        }
    };

    if let Some(c) = cleanup {
        run_cleanup(c).await;
        Ok(json!({ "removed": true }))
    } else {
        Ok(json!({ "removed": false }))
    }
}

async fn handle_tools_register(state: Arc<BridgeState>, params: Value) -> Result<Value, RpcError> {
    let spec: RegisterToolParams = parse_params(params)?;
    let name = spec.name.clone();
    let _update = state.tool_updates.lock().await;
    unregister_dynamic_tool(&state, &name).await;
    register_dynamic_tool(&state, spec).map_err(|e| RpcError::app(-32005, e))?;
    Ok(json!({ "ok": true, "name": name }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UnregisterToolParams {
    name: String,
}

async fn handle_tools_unregister(
    state: Arc<BridgeState>,
    params: Value,
) -> Result<Value, RpcError> {
    let p: UnregisterToolParams = parse_params(params)?;
    let _update = state.tool_updates.lock().await;
    let removed = unregister_dynamic_tool(&state, &p.name).await;
    Ok(json!({ "removed": removed }))
}

async fn handle_tools_list(state: Arc<BridgeState>) -> Result<Value, RpcError> {
    let tools = tools_service(&state)?;
    let list: Vec<Value> = tools.list_all().iter().map(serialize_tool_info).collect();
    Ok(json!({ "tools": list }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetSessionActiveToolsParams {
    session_id: String,
    names: Vec<String>,
}

async fn handle_tools_set_session_active(
    state: Arc<BridgeState>,
    params: Value,
) -> Result<Value, RpcError> {
    let p: SetSessionActiveToolsParams = parse_params(params)?;
    check_session_config_target(&state, &p.session_id)?;
    let tools = tools_service(&state)?;
    let active = tools.set_active_tools(&p.session_id, &p.names);
    Ok(json!({ "activeTools": active }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ToolEmitUpdateParams {
    call_id: String,
    preview: String,
    #[serde(default)]
    details: Option<Value>,
}

async fn handle_tool_emit_update(
    state: Arc<BridgeState>,
    params: Value,
) -> Result<Value, RpcError> {
    let p: ToolEmitUpdateParams = parse_params(params)?;
    let call_ctx = state
        .active_tool_calls
        .lock()
        .unwrap()
        .get(&p.call_id)
        .cloned();
    if let Some(ctx) = call_ctx {
        ctx.emit_update(p.preview, p.details);
        Ok(json!({ "ok": true }))
    } else {
        Ok(json!({ "ok": false }))
    }
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct McpReloadParams {
    #[serde(default)]
    servers: Option<HashMap<String, McpServerConfig>>,
    #[serde(default)]
    load_config_files: Option<bool>,
    #[serde(default)]
    skip_global_config: Option<bool>,
    #[serde(default)]
    auto_enable_codemode: Option<bool>,
    #[serde(default)]
    wait_ready: Option<bool>,
}

async fn handle_mcp_reload(state: Arc<BridgeState>, params: Value) -> Result<Value, RpcError> {
    let p: McpReloadParams = parse_params(params)?;
    let mut guard = state.mcp_fiber.lock().await;
    if let Some(old_fiber) = guard.take() {
        old_fiber.dispose().await;
    }

    let wait_ready = p.wait_ready.unwrap_or(true);
    let cfg = McpPluginConfig {
        workspace: state.workspace.clone(),
        global_config_dir: None,
        skip_global_config: state.isolated || p.skip_global_config.unwrap_or(false),
        load_config_files: !state.isolated && p.load_config_files.unwrap_or(false),
        only_servers: None,
        servers: p.servers.unwrap_or_default(),
        auto_enable_codemode: p.auto_enable_codemode.unwrap_or(true),
        background_connect: !wait_ready,
        trust_files_provider: (!state.isolated).then(|| state.trust_files.provider()),
    };

    let fiber = state
        .scope_ctx
        .try_plugin(McpManager::plugin(), cfg)
        .map_err(|e| RpcError::internal(format!("failed to mount McpManager: {e}")))?;
    let _ = fiber.wait_settled().await;
    if wait_ready && let Some(mgr) = state.ctx.get::<McpManager>("mcp") {
        mgr.wait_ready().await;
    }
    if !state.isolated {
        if let Some(plugins) = state.ctx.get::<PluginManager>(SERVICE_PLUGINS) {
            plugins.revalidate_project_trust().await;
        }
        // Background batches validate before publication and again when they settle.
        if wait_ready && let Some(mgr) = state.ctx.get::<McpManager>("mcp") {
            mgr.revalidate_project_trust(false).await;
        }
    }

    let statuses = collect_mcp_statuses(&state);
    *guard = Some(fiber);
    Ok(json!({ "statuses": statuses }))
}

async fn handle_mcp_status(state: Arc<BridgeState>) -> Result<Value, RpcError> {
    Ok(json!({ "statuses": collect_mcp_statuses(&state) }))
}

fn serialize_plugin_snapshot(snapshot: PluginSnapshot) -> Value {
    let plugins: Vec<Value> = snapshot
        .plugins
        .into_iter()
        .map(|entry| {
            json!({
                "id": entry.id,
                "displayName": entry.display_name,
                "version": entry.version,
                "origin": entry.origin.as_str(),
                "root": entry.root,
                "trust": entry.trust,
                "enabled": entry.enabled,
                "skillsMounted": entry.skills_mounted,
                "mcpServers": entry.mcp_servers,
                "hooksEvents": entry.hooks_events,
                "jsTools": entry.js_tools,
                "jsEvents": entry.js_events,
                "hasMizarExt": entry.has_mizar_ext,
                "errors": entry.errors,
            })
        })
        .collect();
    let shadowed_skills: Vec<Value> = snapshot
        .shadowed_skills
        .into_iter()
        .map(|s| {
            json!({
                "name": s.name,
                "winnerSource": s.winner_source,
                "shadowedSource": s.shadowed_source,
            })
        })
        .collect();
    json!({
        "plugins": plugins,
        "shadowedSkills": shadowed_skills,
        "errors": snapshot.errors,
    })
}

async fn handle_plugins_status(state: Arc<BridgeState>) -> Result<Value, RpcError> {
    let snapshot = state
        .ctx
        .get::<PluginManager>(SERVICE_PLUGINS)
        .map(|mgr| mgr.snapshot())
        .unwrap_or_default();
    Ok(serialize_plugin_snapshot(snapshot))
}

async fn handle_plugins_reload(state: Arc<BridgeState>) -> Result<Value, RpcError> {
    let Some(mgr) = state.ctx.get::<PluginManager>(SERVICE_PLUGINS) else {
        return Ok(serialize_plugin_snapshot(PluginSnapshot::default()));
    };
    if state.isolated {
        return Ok(serialize_plugin_snapshot(mgr.reload(None).await));
    }
    // Serialize with MCP replacement and revocation. A parse error keeps the
    // previous paths, but must not prevent rechecking already running services.
    let _mcp_guard = state.mcp_fiber.lock().await;
    let result = match mizar_agent_spine::config::load_plugins_config(&state.workspace) {
        Ok(config) => {
            state
                .trust_files
                .set_project_paths(&config.project_extra_paths);
            Ok(serialize_plugin_snapshot(mgr.reload(Some(config)).await))
        }
        Err(err) => {
            mgr.revalidate_project_trust().await;
            Err(RpcError::app(
                -32000,
                format!("cannot reload plugin settings: {err}"),
            ))
        }
    };
    if let Some(mcp) = state.ctx.get::<McpManager>("mcp") {
        mcp.revalidate_project_trust(false).await;
    }
    result
}

async fn handle_trust_status(state: Arc<BridgeState>) -> Result<Value, RpcError> {
    if state.isolated {
        return Ok(json!({
            "status": "not-required",
            "isolated": true,
            "canonicalRoot": null,
            "fingerprint": null,
            "expectedFingerprint": null,
            "files": [],
            "error": null,
        }));
    }
    let files = state.trust_files.collect(&state.workspace);
    let status = ProjectTrustStore::from_env().check(&state.workspace, &files);
    let body = match status {
        TrustStatus::NotRequired => json!({
            "status": "not-required",
            "isolated": false,
            "canonicalRoot": null,
            "fingerprint": null,
            "expectedFingerprint": null,
            "files": [],
            "error": null,
        }),
        TrustStatus::Trusted(rec) => json!({
            "status": "trusted",
            "isolated": false,
            "canonicalRoot": rec.canonical_root.display().to_string(),
            "fingerprint": rec.fingerprint,
            "expectedFingerprint": null,
            "files": rec.approved_files,
            "error": null,
        }),
        TrustStatus::Untrusted {
            canonical_root,
            fingerprint,
            files,
        } => json!({
            "status": "untrusted",
            "isolated": false,
            "canonicalRoot": canonical_root.display().to_string(),
            "fingerprint": fingerprint,
            "expectedFingerprint": null,
            "files": files,
            "error": null,
        }),
        TrustStatus::Modified {
            canonical_root,
            expected,
            actual,
            files,
        } => json!({
            "status": "modified",
            "isolated": false,
            "canonicalRoot": canonical_root.display().to_string(),
            "fingerprint": actual,
            "expectedFingerprint": expected,
            "files": files,
            "error": null,
        }),
        TrustStatus::InvalidStore(err) => json!({
            "status": "invalid-store",
            "isolated": false,
            "canonicalRoot": null,
            "fingerprint": null,
            "expectedFingerprint": null,
            "files": [],
            "error": err,
        }),
    };
    Ok(body)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TurnRunParams {
    session_id: String,
    input: String,
    #[serde(default)]
    images: Vec<ImageAttachment>,
    #[serde(default)]
    metadata: Option<Value>,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    max_steps: Option<usize>,
    #[serde(default)]
    max_tokens: Option<u32>,
    #[serde(default)]
    temperature: Option<f32>,
    #[serde(default)]
    reasoning_effort: Option<ReasoningEffort>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TurnResumeParams {
    session_id: String,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    max_steps: Option<usize>,
    #[serde(default)]
    max_tokens: Option<u32>,
    #[serde(default)]
    temperature: Option<f32>,
    #[serde(default)]
    reasoning_effort: Option<ReasoningEffort>,
}

tokio::task_local! {
    pub(crate) static RUN_ID: String;
}

async fn handle_turn_run(state: Arc<BridgeState>, params: Value) -> Result<Value, RpcError> {
    if state.stop_runs.is_cancelled() {
        return Err(RpcError::app(-32006, "bridge is shutting down"));
    }
    let p: TurnRunParams = parse_params(params)?;
    let _entry = state.lock_session_entry(&p.session_id).await;
    let (provider, model) = state.resolve_route(p.provider, p.model);
    let opts = RunOptions {
        prepare_input: None,
        provider: Some(provider),
        model,
        max_steps: p.max_steps,
        max_tokens: p.max_tokens,
        temperature: p.temperature,
        reasoning_effort: p.reasoning_effort,
        images: p.images,
        metadata: p.metadata,
    };
    let sessions = sessions_service(&state)?;
    let (session, lease) = acquire_turn_session(&state, p.session_id)?;
    let result = spawn_bridge_turn(state, session, Some(p.input), opts).await;
    if result.is_err() {
        lease.rollback(&sessions)?;
    }
    result
}

async fn handle_turn_resume(state: Arc<BridgeState>, params: Value) -> Result<Value, RpcError> {
    if state.stop_runs.is_cancelled() {
        return Err(RpcError::app(-32006, "bridge is shutting down"));
    }
    let p: TurnResumeParams = parse_params(params)?;
    let _entry = state.lock_session_entry(&p.session_id).await;
    let (provider, model) = state.resolve_route(p.provider, p.model);
    let opts = RunOptions {
        prepare_input: None,
        provider: Some(provider),
        model,
        max_steps: p.max_steps,
        max_tokens: p.max_tokens,
        temperature: p.temperature,
        reasoning_effort: p.reasoning_effort,
        images: Vec::new(),
        metadata: None,
    };
    let storage = state.ctx.session_persistence();
    let sessions = sessions_service(&state)?;
    let resident = sessions.get_loaded(&p.session_id);
    if let Some(loaded) = &resident {
        check_parent_session(&loaded.header())?;
    } else {
        let header = storage
            .as_ref()
            .map(|backend| backend.load_header(&p.session_id))
            .transpose()
            .map_err(persistence_rpc_error)?
            .flatten()
            .ok_or_else(|| {
                let err = mizar_agent_loop::AgentError::not_recoverable(&p.session_id);
                RpcError::app(-32006, err.to_string())
            })?;
        check_parent_session(&header)?;
    }
    // Replay may repair an unfinished turn. Hold the lease before replay so
    // another process's live request cannot be mistaken for an interrupted one.
    let lease = TurnSessionLease {
        session_id: p.session_id.clone(),
        was_resident: resident.is_some(),
        acquired_backend: acquire_new_lease(&storage, &p.session_id)?,
    };
    let result = match require_session(&sessions, &p.session_id).and_then(|session| {
        check_parent_session(&session.header())?;
        Ok(session)
    }) {
        Ok(session) => spawn_bridge_turn(state, session, None, opts).await,
        Err(err) => Err(err),
    };
    if result.is_err() {
        lease.rollback(&sessions)?;
    }
    result
}

async fn spawn_bridge_turn(
    state: Arc<BridgeState>,
    session: Arc<Session>,
    input: Option<String>,
    opts: RunOptions,
) -> Result<Value, RpcError> {
    if state.stop_runs.is_cancelled() {
        return Err(RpcError::app(-32006, "bridge is shutting down"));
    }
    let agent_loop = agent_loop_service(&state)?;

    let run_id = uuid::Uuid::new_v4().to_string();
    let cancel = state.stop_runs.child_token();

    let turn = agent_loop
        .prepare_explicit_turn(Arc::clone(&session), input, cancel, opts)
        .map_err(|err| RpcError::app(-32006, err.to_string()))?;

    // A rejected cold resume must not pin the archived cwd for a later turn.
    if let Some(header_cwd) = session.header().cwd
        && let Ok(tools) = state.ctx.tools()
        && tools.session_config(&session.id).is_none()
    {
        tools.update_session_config(&session.id, |cfg| {
            if cfg.cwd.is_none() {
                cfg.cwd = Some(PathBuf::from(header_cwd));
            }
        });
    }

    let run_id_ret = run_id.clone();
    let session_id_ret = session.id.clone();
    let state_task = Arc::clone(&state);
    let mut tasks = state.run_tasks.lock().unwrap();
    while tasks.try_join_next().is_some() {}
    tasks.spawn(async move {
        let sid = session.id.clone();
        let res = RUN_ID
            .scope(run_id.clone(), state_task.peer.produce(turn))
            .await;
        if let Err(err) = res {
            let mut diag: ErrorDiagnostic = err
                .to_diagnostic()
                .with_ctx("sessionId", &sid)
                .with_ctx("runId", &run_id)
                .sanitized(&env_secret_values());
            if let Ok(tools) = state_task.ctx.tools()
                && let Some(cfg) = tools.session_config(&sid)
            {
                let pairs = cfg.redaction_pairs();
                mizar_tools::redact_secrets_in_diagnostic(&mut diag, &pairs);
            }
            let logger = state_task.ctx.logger_named("bridge.turn");
            if err.is_cancelled() {
                logger.debug(diag.format_for_log());
            } else {
                logger.error(diag.format_for_log());
            }
        }
    });

    Ok(json!({
        "runId": run_id_ret,
        "sessionId": session_id_ret,
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TurnSteerParams {
    session_id: String,
    input: String,
    #[serde(default)]
    images: Vec<ImageAttachment>,
    #[serde(default)]
    metadata: Option<Value>,
}

async fn handle_turn_steer(state: Arc<BridgeState>, params: Value) -> Result<Value, RpcError> {
    if state.stop_runs.is_cancelled() {
        return Err(RpcError::app(-32006, "bridge is shutting down"));
    }
    let p: TurnSteerParams = parse_params(params)?;
    let _entry = state.lock_session_entry(&p.session_id).await;
    let agent_loop = agent_loop_service(&state)?;
    let sessions = sessions_service(&state)?;
    let (session, lease) = acquire_turn_session(&state, p.session_id)?;
    let message = InboxMessage::user(p.input, p.images).with_metadata(p.metadata);
    match agent_loop
        .steer(&session.id, message)
        .map_err(|err| RpcError::app(-32006, err.to_string()))
    {
        Ok(message_id) => Ok(json!({ "accepted": true, "messageId": message_id })),
        Err(err) => {
            lease.rollback(&sessions)?;
            Err(err)
        }
    }
}

async fn handle_turn_followup(state: Arc<BridgeState>, params: Value) -> Result<Value, RpcError> {
    if state.stop_runs.is_cancelled() {
        return Err(RpcError::app(-32006, "bridge is shutting down"));
    }
    let p: TurnSteerParams = parse_params(params)?;
    let _entry = state.lock_session_entry(&p.session_id).await;
    let agent_loop = agent_loop_service(&state)?;
    let sessions = sessions_service(&state)?;
    let (session, lease) = acquire_turn_session(&state, p.session_id)?;
    let message = InboxMessage::user(p.input, p.images).with_metadata(p.metadata);
    match agent_loop
        .followup(&session.id, message)
        .map_err(|err| RpcError::app(-32006, err.to_string()))
    {
        Ok(message_id) => Ok(json!({ "accepted": true, "messageId": message_id })),
        Err(err) => {
            lease.rollback(&sessions)?;
            Err(err)
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TurnRemoveInboxParams {
    session_id: String,
    message_id: String,
}

async fn handle_turn_remove_inbox(
    state: Arc<BridgeState>,
    params: Value,
) -> Result<Value, RpcError> {
    let p: TurnRemoveInboxParams = parse_params(params)?;
    let agent_loop = agent_loop_service(&state)?;
    Ok(json!({ "removed": agent_loop.remove_inbox_message(&p.session_id, &p.message_id) }))
}

async fn handle_turn_cancel(state: Arc<BridgeState>, params: Value) -> Result<Value, RpcError> {
    let p: SessionIdParams = parse_params(params)?;
    let agent_loop = agent_loop_service(&state)?;
    Ok(json!({ "cancelled": agent_loop.cancel(&p.session_id, true) }))
}
