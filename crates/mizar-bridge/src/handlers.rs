use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use cordis::Service;
use mizar_agent_loop::{AgentLoopContextExt, RunOptions};
use mizar_compaction::{CompactionRuntime, ManualCompactOptions};
use mizar_llm::{LlmContextExt, ToDiagnostic};
use mizar_llm_router::{LlmRouter, RouterConfig};
use mizar_llm_types::{ErrorDiagnostic, ImageAttachment, ReasoningEffort, env_secret_values};
use mizar_mcp::{
    McpConnectionState, McpManager, McpPluginConfig, McpServerConfig, McpServerStatus,
};
use mizar_session::{PersistenceError, SessionContextExt, SessionCreateOptions, SessionListQuery};
use mizar_system_prompt::{PromptSection, SystemPromptContextExt};
use mizar_tools::ToolsContextExt;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::bridge_plugin::{
    ActiveRun, BridgeState, DynamicSectionEntry, RegisterToolParams, SectionContent,
    register_dynamic_tool, run_cleanup, serialize_tool_info, unregister_dynamic_tool,
};
use crate::rpc::{RpcError, rpc_params};
use crate::{BRIDGE_PROTOCOL_VERSION, bridge_version};

pub async fn dispatch_rpc(
    state: Arc<BridgeState>,
    method: String,
    params: Value,
) -> Result<Value, RpcError> {
    let logger = state.ctx.logger_named("bridge.rpc");
    let res = match method.as_str() {
        "runtime.info" => handle_runtime_info(state).await,
        "runtime.shutdown" => Ok(json!({ "ok": true })),
        "router.reload" => handle_router_reload(state, params).await,
        "session.create" => handle_session_create(state, params).await,
        "session.list" => handle_session_list(state, params).await,
        "session.history" => handle_session_history(state, params).await,
        "session.fork" => handle_session_fork(state, params).await,
        "session.compact" => {
            state
                .peer
                .produce(handle_session_compact(Arc::clone(&state), params))
                .await
        }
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
        "turn.run" => handle_turn_run(state, params).await,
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

fn parse_params<T: for<'de> Deserialize<'de>>(params: Value) -> Result<T, RpcError> {
    let val = if params.is_null() { json!({}) } else { params };
    serde_json::from_value(val)
        .map_err(|e| RpcError::invalid_params(format!("invalid params: {e}")))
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
    let providers = state
        .ctx
        .llm()
        .map(|llm| llm.provider_infos())
        .unwrap_or_default();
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
    let mcp_statuses = state
        .ctx
        .get::<McpManager>("mcp")
        .map(|m| {
            m.statuses()
                .into_iter()
                .map(serialize_mcp_status)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    Ok(json!({
        "protocolVersion": BRIDGE_PROTOCOL_VERSION,
        "bridgeVersion": bridge_version(),
        "workspace": state.workspace.display().to_string(),
        "isolated": state.isolated,
        "mockMode": state.mock_mode,
        "activeProvider": state.active_provider,
        "activeModel": state.active_model,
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
    router
        .apply_config(cfg)
        .map_err(|e| RpcError::internal(format!("router reload failed: {e}")))?;
    let providers = state
        .ctx
        .llm()
        .map(|llm| llm.provider_infos())
        .unwrap_or_default();
    Ok(json!({ "providers": providers }))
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
}

async fn handle_session_create(state: Arc<BridgeState>, params: Value) -> Result<Value, RpcError> {
    let p: SessionCreateParams = parse_params(params)?;
    let sessions = state
        .ctx
        .sessions()
        .map_err(|e| RpcError::internal(format!("sessions unavailable: {e}")))?;
    let session = sessions.create_with(SessionCreateOptions {
        id: p.id,
        cwd: p.cwd,
        title: p.title,
        parent_id: None,
        fork_seq: None,
    });
    Ok(json!({
        "sessionId": session.id,
        "header": session.header(),
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionListParams {
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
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
    let sessions = state
        .ctx
        .sessions()
        .map_err(|e| RpcError::internal(format!("sessions unavailable: {e}")))?;
    read_session_data(move || {
        let headers = sessions
            .list_headers(&SessionListQuery {
                cwd: p.cwd,
                limit: p.limit,
            })
            .map_err(persistence_rpc_error)?;
        Ok(json!({ "sessions": headers }))
    })
    .await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionIdParams {
    session_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionHistoryParams {
    session_id: String,
    // An empty token opts in to receiving a version with the first full snapshot.
    if_version: Option<String>,
}

async fn handle_session_history(state: Arc<BridgeState>, params: Value) -> Result<Value, RpcError> {
    let p: SessionHistoryParams = parse_params(params)?;
    let sessions = state
        .ctx
        .sessions()
        .map_err(|e| RpcError::internal(format!("sessions unavailable: {e}")))?;
    read_session_data(move || {
        let session = sessions
            .get(&p.session_id)
            .ok_or_else(|| RpcError::app(-32004, format!("session not found: {}", p.session_id)))?;
        loop {
            // Session exposes separate locked reads. An append between them invalidates this projection.
            let seq = session.last_seq();
            let header = session.header();
            let version = if p.if_version.is_some() {
                let Some(token) = state.history_version(&session, &header, seq) else {
                    continue;
                };
                Some(token)
            } else {
                None
            };
            let unchanged = version.is_some() && version == p.if_version;
            let messages = (!unchanged).then(|| session.derive_messages());
            if session.last_seq() != seq {
                continue;
            }
            let Some(messages) = messages else {
                return Ok(json!({ "unchanged": true, "lastSeq": seq, "version": version }));
            };
            let mut result = json!({ "header": header, "messages": messages, "lastSeq": seq });
            if let Some(version) = version {
                result["version"] = Value::String(version);
            }
            return Ok(result);
        }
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
    let sessions = state
        .ctx
        .sessions()
        .map_err(|e| RpcError::internal(format!("sessions unavailable: {e}")))?;
    let parent = sessions
        .get(&p.session_id)
        .ok_or_else(|| RpcError::app(-32004, format!("session not found: {}", p.session_id)))?;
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
    let sessions = state
        .ctx
        .sessions()
        .map_err(|e| RpcError::internal(format!("sessions unavailable: {e}")))?;
    let session = sessions
        .get(&p.session_id)
        .ok_or_else(|| RpcError::app(-32004, format!("session not found: {}", p.session_id)))?;
    let compaction = state
        .ctx
        .get::<CompactionRuntime>("compaction")
        .ok_or_else(|| RpcError::internal("compaction service unavailable"))?;
    let report = compaction
        .compact_now(
            session,
            ManualCompactOptions {
                provider: p.provider,
                model: p.model,
                focus: p.focus,
            },
            state.stop_runs.child_token(),
        )
        .await
        .map_err(|e| RpcError::from_diagnostic(-32603, e.to_diagnostic()))?;
    Ok(json!({
        "outcome": report.outcome.as_str(),
        "trigger": report.trigger.as_str(),
        "tokensBefore": report.tokens_before,
        "tokensAfter": report.tokens_after,
        "firstKeptSeq": report.first_kept_seq,
        "summaryPreview": report.summary_preview,
        "skippedReason": report.skipped_reason,
    }))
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
        if let Some(entry) = map.get(&p.id) {
            let order_changed = entry.content.read().unwrap().order != order;
            if !order_changed {
                let mut content = entry.content.write().unwrap();
                match p.session_id {
                    Some(sid) => {
                        content.per_session.insert(sid, p.content);
                    }
                    None => {
                        content.global = Some(p.content);
                    }
                }
                return Ok(json!({ "ok": true }));
            }
        }

        let prev = map.remove(&p.id);
        let shared = if let Some(ref prev_entry) = prev {
            let cloned = {
                let g = prev_entry.content.read().unwrap();
                SectionContent {
                    order,
                    global: g.global.clone(),
                    per_session: g.per_session.clone(),
                }
            };
            Arc::new(RwLock::new(cloned))
        } else {
            Arc::new(RwLock::new(SectionContent {
                order,
                ..Default::default()
            }))
        };

        {
            let mut content = shared.write().unwrap();
            match p.session_id {
                Some(sid) => {
                    content.per_session.insert(sid, p.content);
                }
                None => {
                    content.global = Some(p.content);
                }
            }
        }

        let reader = Arc::clone(&shared);
        let cleanup = sp.section(PromptSection::new_for_session(
            p.id.clone(),
            order,
            move |sid| {
                let guard = reader.read().unwrap();
                if let Some(sid) = sid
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
    let removed = unregister_dynamic_tool(&state, &p.name).await;
    Ok(json!({ "removed": removed }))
}

async fn handle_tools_list(state: Arc<BridgeState>) -> Result<Value, RpcError> {
    let tools = state
        .ctx
        .tools()
        .map_err(|e| RpcError::internal(format!("tools unavailable: {e}")))?;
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
    let tools = state
        .ctx
        .tools()
        .map_err(|e| RpcError::internal(format!("tools unavailable: {e}")))?;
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
        skip_global_config: p.skip_global_config.unwrap_or(state.isolated),
        load_config_files: p.load_config_files.unwrap_or(false),
        servers: p.servers.unwrap_or_default(),
        auto_enable_codemode: p.auto_enable_codemode.unwrap_or(true),
        background_connect: !wait_ready,
    };

    let fiber = state
        .scope_ctx
        .try_plugin(McpManager::plugin(), cfg)
        .map_err(|e| RpcError::internal(format!("failed to mount McpManager: {e}")))?;
    let _ = fiber.wait_settled().await;
    if wait_ready && let Some(mgr) = state.ctx.get::<McpManager>("mcp") {
        mgr.wait_ready().await;
    }

    let statuses = state
        .ctx
        .get::<McpManager>("mcp")
        .map(|m| {
            m.statuses()
                .into_iter()
                .map(serialize_mcp_status)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    *guard = Some(fiber);
    Ok(json!({ "statuses": statuses }))
}

async fn handle_mcp_status(state: Arc<BridgeState>) -> Result<Value, RpcError> {
    let statuses = state
        .ctx
        .get::<McpManager>("mcp")
        .map(|m| {
            m.statuses()
                .into_iter()
                .map(serialize_mcp_status)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    Ok(json!({ "statuses": statuses }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TurnRunParams {
    session_id: String,
    input: String,
    #[serde(default)]
    images: Vec<ImageAttachment>,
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

async fn handle_turn_run(state: Arc<BridgeState>, params: Value) -> Result<Value, RpcError> {
    let p: TurnRunParams = parse_params(params)?;
    if state.stop_runs.is_cancelled() {
        return Err(RpcError::app(-32006, "bridge is shutting down"));
    }
    let agent_loop = state
        .ctx
        .agent_loop()
        .map_err(|e| RpcError::internal(format!("agentLoop unavailable: {e}")))?;
    let sessions = state
        .ctx
        .sessions()
        .map_err(|e| RpcError::internal(format!("sessions unavailable: {e}")))?;
    let session = sessions.get_or_create(Some(p.session_id.clone()));

    let run_id = uuid::Uuid::new_v4().to_string();
    let cancel = state.stop_runs.child_token();

    {
        let mut runs = state.active_runs.lock().unwrap();
        if runs.contains_key(&session.id) {
            return Err(RpcError::app(
                -32006,
                format!("session \"{}\" already has an active turn", session.id),
            ));
        }
        runs.insert(
            session.id.clone(),
            ActiveRun {
                run_id: run_id.clone(),
                cancel: cancel.clone(),
            },
        );
    }

    let opts = RunOptions {
        provider: p.provider,
        model: p.model,
        max_steps: p.max_steps,
        max_tokens: p.max_tokens,
        temperature: p.temperature,
        reasoning_effort: p.reasoning_effort,
        images: p.images,
    };

    let run_id_ret = run_id.clone();
    let session_id_ret = session.id.clone();
    let state_task = Arc::clone(&state);
    let mut tasks = state.run_tasks.lock().unwrap();
    while tasks.try_join_next().is_some() {}
    tasks.spawn(async move {
        let sid = session.id.clone();
        let res = state_task
            .peer
            .produce(agent_loop.run_with_report(session, p.input, cancel, opts))
            .await;

        {
            let mut runs = state_task.active_runs.lock().unwrap();
            if runs.get(&sid).is_some_and(|r| r.run_id == run_id) {
                runs.remove(&sid);
            }
        }

        match res {
            Ok(report) => {
                state_task.peer.notify_params(
                    "turn.completed",
                    rpc_params! {
                        run_id: &run_id,
                        session_id: &sid,
                        ok: true,
                        text: &report.text,
                        reason: report.reason.as_str(),
                        last_step_outcome: report.last_step_outcome.map(|o| o.as_str()),
                        steps: report.steps,
                    },
                );
            }
            Err(err) => {
                let diag: ErrorDiagnostic = err
                    .to_diagnostic()
                    .with_ctx("sessionId", &sid)
                    .with_ctx("runId", &run_id)
                    .sanitized(&env_secret_values());
                state_task
                    .ctx
                    .logger_named("bridge.turn")
                    .error(diag.format_for_log());
                state_task.peer.notify_params(
                    "turn.completed",
                    rpc_params! {
                        run_id: &run_id,
                        session_id: &sid,
                        ok: false,
                        error: &diag.message,
                        error_detail: &diag,
                    },
                );
            }
        }
    });

    Ok(json!({
        "runId": run_id_ret,
        "sessionId": session_id_ret,
    }))
}

async fn handle_turn_cancel(state: Arc<BridgeState>, params: Value) -> Result<Value, RpcError> {
    let p: SessionIdParams = parse_params(params)?;
    let cancel = state
        .active_runs
        .lock()
        .unwrap()
        .get(&p.session_id)
        .map(|r| r.cancel.clone());
    if let Some(token) = cancel {
        token.cancel();
        Ok(json!({ "cancelled": true }))
    } else {
        Ok(json!({ "cancelled": false }))
    }
}
