use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use cordis::Service;
use futures::StreamExt;
use mizar_agent_loop::{AgentLoopContextExt, RunOptions, SteerInput};
use mizar_compaction::{CompactionRuntime, ManualCompactOptions};
use mizar_llm::{BlockAssembler, GenerateOptions, LlmContextExt, Message, ToDiagnostic};
use mizar_llm_router::{LlmRouter, RouterConfig};
use mizar_llm_types::{ErrorDiagnostic, ImageAttachment, ReasoningEffort, env_secret_values};
use mizar_mcp::{
    McpConnectionState, McpManager, McpPluginConfig, McpServerConfig, McpServerStatus,
};
use mizar_session::{
    PersistenceError, SessionContextExt, SessionCreateOptions, SessionEvent, SessionListQuery,
    project_history_page,
};
use mizar_system_prompt::{PromptSection, SystemPromptContextExt};
use mizar_tools::ToolsContextExt;
use serde::{Deserialize, Deserializer};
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
        "llm.complete" => handle_llm_complete(state, params).await,
        "session.create" => handle_session_create(state, params).await,
        "session.configure" => handle_session_configure(state, params).await,
        "session.append_notice" => handle_session_append_notice(state, params).await,
        "session.list" => handle_session_list(state, params).await,
        "session.history" => handle_session_history(state, params).await,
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
        "compaction.set_config" => handle_compaction_set_config(state, params).await,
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
        "turn.steer" => handle_turn_steer(state, params).await,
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
        "toolsMode": state.tools_mode.as_str(),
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

fn deserialize_double_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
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
            "assistant" => messages.push(Message::assistant_parts(msg.content, Vec::new())),
            other => {
                return Err(RpcError::invalid_params(format!(
                    "unsupported message role \"{other}\": expected system, user, or assistant"
                )));
            }
        }
    }

    let llm = state
        .ctx
        .llm()
        .map_err(|e| RpcError::internal(format!("llm unavailable: {e}")))?;

    let req_provider = p
        .provider
        .or_else(|| llm.default_provider())
        .or_else(|| Some(state.active_provider.clone()));
    let req_model = p.model.or_else(|| {
        if req_provider.as_deref() == Some(state.active_provider.as_str()) {
            state.active_model.clone()
        } else {
            None
        }
    });
    let route = llm.model_route(req_provider.as_deref(), req_model.as_deref());
    let resolved_provider = req_provider
        .clone()
        .unwrap_or_else(|| state.active_provider.clone());
    let resolved_model = route
        .as_ref()
        .and_then(|r| r.model.as_ref().map(|m| m.id.clone()))
        .or_else(|| req_model.clone());

    let cancel = state.stop_runs.child_token();
    let opts = GenerateOptions {
        messages,
        tools: Vec::new(),
        model: req_model,
        supports_images: None,
        provider: req_provider,
        system: p.system,
        max_tokens: p.max_tokens,
        temperature: p.temperature,
        reasoning_effort: p.reasoning_effort,
        headers: Vec::new(),
        session_id: None,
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

    let assembler = match collected {
        Ok(asm) => asm,
        Err(err) => {
            let diag = err.to_diagnostic().sanitized(&env_secret_values());
            return Err(RpcError::from_diagnostic(-32603, diag));
        }
    };

    if let Some(err) = assembler.finish().into_error() {
        let diag = err.to_diagnostic().sanitized(&env_secret_values());
        return Err(RpcError::from_diagnostic(-32603, diag));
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
    let sessions = state
        .ctx
        .sessions()
        .map_err(|e| RpcError::internal(format!("sessions unavailable: {e}")))?;
    let session = sessions.create_with(SessionCreateOptions {
        id: p.id,
        cwd: p.cwd.clone(),
        title: p.title,
        parent_id: None,
        fork_seq: None,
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
            if let Some(extra_dirs) = p.extra_dirs {
                cfg.extra_dirs = extra_dirs.into_iter().map(PathBuf::from).collect();
            }
            if let Some(env) = p.env {
                cfg.env = env;
            }
            if let Some(secret_env) = p.secret_env {
                cfg.secret_env = secret_env;
            }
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
    let sessions = state
        .ctx
        .sessions()
        .map_err(|e| RpcError::internal(format!("sessions unavailable: {e}")))?;
    let tools = state
        .ctx
        .tools()
        .map_err(|e| RpcError::internal(format!("tools unavailable: {e}")))?;
    let session = sessions
        .get(&p.session_id)
        .ok_or_else(|| RpcError::app(-32004, format!("session not found: {}", p.session_id)))?;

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
        if let Some(extra_dirs) = p.extra_dirs {
            cfg.extra_dirs = extra_dirs.into_iter().map(PathBuf::from).collect();
        }
        if let Some(env) = p.env {
            cfg.env = env;
        }
        if let Some(secret_env) = p.secret_env {
            cfg.secret_env = secret_env;
        }
    });

    let mut env_keys: Vec<&str> = updated.env.keys().map(String::as_str).collect();
    env_keys.sort_unstable();
    let mut secret_env_keys: Vec<&str> = updated.secret_env.keys().map(String::as_str).collect();
    secret_env_keys.sort_unstable();

    Ok(json!({
        "sessionId": session.id,
        "header": session.header(),
        "configured": {
            "cwd": updated.cwd.as_ref().map(|p| p.display().to_string()),
            "restrictToWorkspace": updated.restrict_to_workspace,
            "extraDirs": updated.extra_dirs.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
            "envKeys": env_keys,
            "secretEnvKeys": secret_env_keys,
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

async fn handle_session_append_notice(
    state: Arc<BridgeState>,
    params: Value,
) -> Result<Value, RpcError> {
    let p: SessionAppendNoticeParams = parse_params(params)?;
    let source = p.source.trim().to_string();
    if source.is_empty() {
        return Err(RpcError::invalid_params("source must not be empty"));
    }
    let sessions = state
        .ctx
        .sessions()
        .map_err(|e| RpcError::internal(format!("sessions unavailable: {e}")))?;
    let session = sessions
        .get(&p.session_id)
        .ok_or_else(|| RpcError::app(-32004, format!("session not found: {}", p.session_id)))?;
    let seq = session.append_returning_seq(SessionEvent::ContextNotice {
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
    #[serde(default)]
    if_version: Option<String>,
    #[serde(default)]
    before_seq: Option<u64>,
    #[serde(default)]
    limit: Option<usize>,
}

async fn handle_session_history(state: Arc<BridgeState>, params: Value) -> Result<Value, RpcError> {
    let p: SessionHistoryParams = parse_params(params)?;
    let sessions = state
        .ctx
        .sessions()
        .map_err(|e| RpcError::internal(format!("sessions unavailable: {e}")))?;
    read_session_data(move || {
        let is_paginated = p.before_seq.is_some() || p.limit.is_some();
        if let Some(session) = sessions.get_loaded(&p.session_id) {
            loop {
                // Session exposes separate locked reads. An append between them invalidates this projection.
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
                let Some(page) = page else {
                    return Ok(json!({ "unchanged": true, "lastSeq": seq, "version": version }));
                };
                let mut result = json!({
                    "header": header,
                    "messages": page.messages,
                    "lastSeq": seq,
                    "oldestSeq": page.oldest_seq,
                    "hasMore": page.has_more,
                });
                if let Some(version) = version {
                    result["version"] = Value::String(version);
                }
                return Ok(result);
            }
        }

        // 未驻留内存的归档/已卸载会话直接只读冷读磁盘 JSONL，不水合进 RAM、不获取写锁。
        let loaded = sessions
            .inspect_readonly(&p.session_id)
            .ok_or_else(|| RpcError::app(-32004, format!("session not found: {}", p.session_id)))?;
        let seq = loaded
            .entries
            .last()
            .map_or(0, |e| e.seq)
            .max(loaded.max_persisted_seq.unwrap_or(0));
        let version = if p.if_version.is_some() && !is_paginated {
            Some(format!(
                "cold:{}:{}:{}:{}",
                loaded.header.updated_at_ms,
                seq,
                loaded.header.event_count,
                loaded.header.compacted_up_to_seq.unwrap_or(0),
            ))
        } else {
            None
        };
        if version.is_some() && version == p.if_version {
            return Ok(json!({ "unchanged": true, "lastSeq": seq, "version": version }));
        }
        let page = project_history_page(&loaded.entries, p.before_seq, p.limit);
        let mut result = json!({
            "header": loaded.header,
            "messages": page.messages,
            "lastSeq": seq,
            "oldestSeq": page.oldest_seq,
            "hasMore": page.has_more,
        });
        if let Some(version) = version {
            result["version"] = Value::String(version);
        }
        Ok(result)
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
    let sessions = state
        .ctx
        .sessions()
        .map_err(|e| RpcError::internal(format!("sessions unavailable: {e}")))?;
    let compaction = state
        .ctx
        .get::<CompactionRuntime>("compaction")
        .ok_or_else(|| RpcError::internal("compaction service unavailable"))?;
    let session = sessions
        .get(&p.session_id)
        .ok_or_else(|| RpcError::app(-32004, format!("session not found: {}", p.session_id)))?;
    let provider = p.provider.as_deref().or(Some(&state.active_provider));
    let model = p.model.as_deref().or(state.active_model.as_deref());
    let report = compaction.inspect_context(&session, provider, model);
    Ok(json!({
        "estimatedTokens": report.estimated_tokens,
        "contextWindow": report.context_window,
        "triggerTokens": report.trigger_tokens,
        "effectiveWindow": report.effective_window,
        "ratio": report.ratio,
        "compactedUpToSeq": report.compacted_up_to_seq,
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CompactionSetConfigParams {
    #[serde(default)]
    auto_compact: Option<bool>,
    #[serde(default)]
    trigger_ratio: Option<f64>,
    #[serde(default)]
    keep_recent_tokens: Option<u64>,
}

async fn handle_compaction_set_config(
    state: Arc<BridgeState>,
    params: Value,
) -> Result<Value, RpcError> {
    let p: CompactionSetConfigParams = parse_params(params)?;
    if let Some(ratio) = p.trigger_ratio
        && (!ratio.is_finite() || ratio <= 0.0 || ratio > 1.0)
    {
        return Err(RpcError::invalid_params(
            "triggerRatio must be a finite number in (0, 1]",
        ));
    }
    let compaction = state
        .ctx
        .get::<CompactionRuntime>("compaction")
        .ok_or_else(|| RpcError::internal("compaction service unavailable"))?;
    compaction.update_config(|cfg| {
        if let Some(auto_compact) = p.auto_compact {
            cfg.auto_compact = auto_compact;
        }
        if let Some(ratio) = p.trigger_ratio {
            cfg.trigger_ratio = ratio;
        }
        if let Some(keep) = p.keep_recent_tokens {
            cfg.keep_recent_tokens = keep;
        }
    });
    let current = compaction.config();
    Ok(json!({
        "autoCompact": current.auto_compact,
        "triggerRatio": current.trigger_ratio,
        "keepRecentTokens": current.keep_recent_tokens,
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
    let tools = state
        .ctx
        .tools()
        .map_err(|e| RpcError::internal(format!("tools unavailable: {e}")))?;
    let active =
        tools.set_session_tool_policy(&p.session_id, p.enable.as_deref(), p.disable.as_deref());
    Ok(json!({ "activeTools": active }))
}

async fn handle_session_unload(state: Arc<BridgeState>, params: Value) -> Result<Value, RpcError> {
    let p: SessionIdParams = parse_params(params)?;
    if state
        .active_runs
        .lock()
        .unwrap()
        .contains_key(&p.session_id)
    {
        return Err(RpcError::app(
            -32006,
            format!(
                "session \"{}\" has an active turn and cannot be unloaded",
                p.session_id
            ),
        ));
    }
    let sessions = state
        .ctx
        .sessions()
        .map_err(|e| RpcError::internal(format!("sessions unavailable: {e}")))?;
    let tools = state.ctx.tools().ok();
    let state_bg = Arc::clone(&state);
    let sid = p.session_id.clone();
    let unloaded = tokio::task::spawn_blocking(move || sessions.unload(&sid))
        .await
        .map_err(|e| RpcError::internal(format!("session unload task failed: {e}")))?
        .map_err(persistence_rpc_error)?;

    state_bg.clear_history_version(&p.session_id);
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
    // 卸载后再唤醒时，若内存工具配置已释放但磁盘头信息存有 cwd，自动同步回 ToolRuntime。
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
        metadata: p.metadata,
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
    let p: TurnSteerParams = parse_params(params)?;
    let agent_loop = state
        .ctx
        .agent_loop()
        .map_err(|e| RpcError::internal(format!("agentLoop unavailable: {e}")))?;
    let accepted = agent_loop.steer(
        &p.session_id,
        SteerInput {
            input: p.input,
            images: p.images,
            metadata: p.metadata,
        },
    );
    if accepted {
        Ok(json!({ "accepted": true }))
    } else {
        Ok(json!({ "accepted": false, "reason": "idle" }))
    }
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
