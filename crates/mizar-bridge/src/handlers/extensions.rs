use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use mizar_codemode::{CodemodeRuntime, SERVICE_CODEMODE};
use mizar_hooks::{HooksBroker, SERVICE_HOOKS};
use mizar_llm_types::ReasoningEffort;
use mizar_mcp::McpManager;
use mizar_plugins::{PluginManager, SERVICE_PLUGINS};
use mizar_schedule::{SERVICE_SCHEDULE, ScheduleRuntime};
use mizar_skills::{SkillLookupOptions, SkillRegistry};
use mizar_subagent::{SERVICE_SUBAGENT, SubagentRuntime};
use mizar_tools::trust::ProjectTrustStore;
use mizar_trajectory::{
    DEFAULT_TOOL_RESULT_SUMMARY_MAX_CHARS, TimelineMode, TraceExportMeta, TrajectoryRuntime,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::bridge_plugin::BridgeState;
use crate::rpc::RpcError;

use super::{SessionIdParams, parse_params};

fn subagent_service(state: &BridgeState) -> Result<Arc<SubagentRuntime>, RpcError> {
    state
        .ctx
        .get::<SubagentRuntime>(SERVICE_SUBAGENT)
        .ok_or_else(|| RpcError::internal("subagent service unavailable"))
}

fn schedule_service(state: &BridgeState) -> Result<Arc<ScheduleRuntime>, RpcError> {
    state
        .ctx
        .get::<ScheduleRuntime>(SERVICE_SCHEDULE)
        .ok_or_else(|| RpcError::internal("schedule service unavailable"))
}

fn map_subagent_err(err: String) -> RpcError {
    if err.contains("Unknown agent") || err.contains("loaded parent session is required") {
        RpcError::app(-32004, err)
    } else if err.contains("run at once") || err.contains("service closed") {
        RpcError::app(-32006, err)
    } else {
        RpcError::invalid_params(err)
    }
}

fn map_schedule_err(err: String) -> RpcError {
    if err.contains("No active parent session") || err.contains("Session closed") {
        RpcError::app(-32004, err)
    } else if err.contains("limit") {
        RpcError::app(-32006, err)
    } else {
        RpcError::invalid_params(err)
    }
}

pub(super) async fn handle_subagent_list(
    state: Arc<BridgeState>,
    params: Value,
) -> Result<Value, RpcError> {
    let p: SessionIdParams = parse_params(params)?;
    let svc = subagent_service(&state)?;
    let models = svc
        .list_models()
        .get("models")
        .cloned()
        .unwrap_or_else(|| json!([]));
    Ok(json!({
        "subagents": svc.list(&p.session_id),
        "models": models,
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SubagentSpawnParams {
    mode: Option<mizar_session::delegation::SubagentMode>,
    workspace: Option<mizar_session::delegation::WorkspaceKind>,
    write_scope: Option<Vec<String>>,
    session_id: String,
    task: String,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    reasoning_effort: Option<ReasoningEffort>,
}

pub(super) async fn handle_subagent_spawn(
    state: Arc<BridgeState>,
    params: Value,
) -> Result<Value, RpcError> {
    let p: SubagentSpawnParams = parse_params(params)?;
    let svc = subagent_service(&state)?;
    let id = svc
        .spawn_delegated(
            &p.session_id,
            p.task,
            p.model,
            p.reasoning_effort,
            mizar_subagent::SpawnOptions {
                mode: p.mode,
                workspace: p.workspace,
                write_scope: p.write_scope,
            },
        )
        .await
        .map_err(map_subagent_err)?;
    Ok(json!({ "id": id }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SubagentSendParams {
    session_id: String,
    id: String,
    text: String,
}

pub(super) async fn handle_subagent_send(
    state: Arc<BridgeState>,
    params: Value,
) -> Result<Value, RpcError> {
    let p: SubagentSendParams = parse_params(params)?;
    let svc = subagent_service(&state)?;
    svc.send(&p.session_id, &p.id, p.text)
        .await
        .map_err(map_subagent_err)?;
    Ok(json!({ "ok": true }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SubagentStopParams {
    session_id: String,
    id: String,
}

pub(super) async fn handle_subagent_stop(
    state: Arc<BridgeState>,
    params: Value,
) -> Result<Value, RpcError> {
    let p: SubagentStopParams = parse_params(params)?;
    let svc = subagent_service(&state)?;
    Ok(json!({ "stopped": svc.stop(&p.session_id, &p.id) }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ScheduleCreateParams {
    session_id: String,
    text: String,
    delay_ms: u64,
    #[serde(default)]
    interval_ms: Option<u64>,
}

pub(super) async fn handle_schedule_create(
    state: Arc<BridgeState>,
    params: Value,
) -> Result<Value, RpcError> {
    let p: ScheduleCreateParams = parse_params(params)?;
    let svc = schedule_service(&state)?;
    let id = svc
        .create(
            &p.session_id,
            p.text,
            Duration::from_millis(p.delay_ms),
            p.interval_ms.map(Duration::from_millis),
        )
        .map_err(map_schedule_err)?;
    Ok(json!({ "id": id }))
}

pub(super) async fn handle_schedule_list(
    state: Arc<BridgeState>,
    params: Value,
) -> Result<Value, RpcError> {
    let p: SessionIdParams = parse_params(params)?;
    let svc = schedule_service(&state)?;
    Ok(json!({ "schedules": svc.list(&p.session_id) }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ScheduleCancelParams {
    session_id: String,
    id: String,
}

pub(super) async fn handle_schedule_cancel(
    state: Arc<BridgeState>,
    params: Value,
) -> Result<Value, RpcError> {
    let p: ScheduleCancelParams = parse_params(params)?;
    let svc = schedule_service(&state)?;
    Ok(json!({ "cancelled": svc.cancel(&p.session_id, &p.id) }))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct SkillsListParams {
    #[serde(default)]
    cwd: Option<String>,
}

pub(super) async fn handle_skills_list(
    state: Arc<BridgeState>,
    params: Value,
) -> Result<Value, RpcError> {
    let p: SkillsListParams = parse_params(params)?;
    let Some(registry) = state.ctx.get::<SkillRegistry>("skills") else {
        return Ok(json!({ "skills": [], "shadowedSkills": [] }));
    };
    let opts = SkillLookupOptions {
        cwd: p.cwd.map(PathBuf::from),
        ..SkillLookupOptions::default()
    };
    let (skills, shadowed_raw) = registry.list_with_shadowed(opts).await;
    let shadowed: Vec<Value> = shadowed_raw
        .into_iter()
        .map(|s| {
            json!({
                "name": s.name,
                "winnerSource": s.winner_source,
                "shadowedSource": s.shadowed_source,
            })
        })
        .collect();
    let skills_json: Vec<Value> = skills
        .into_iter()
        .map(|s| {
            json!({
                "name": s.name,
                "description": s.description,
                "whenToUse": s.when_to_use,
                "source": s.source.as_str(),
                "provider": s.provider,
                "path": s.path.as_ref().map(|p| p.display().to_string()),
                "modelInvocable": s.is_model_invocable(),
            })
        })
        .collect();
    Ok(json!({
        "skills": skills_json,
        "shadowedSkills": shadowed,
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TrajectoryExportParams {
    session_id: String,
    #[serde(default)]
    format: Option<String>,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    max_result_chars: Option<usize>,
}

pub(super) async fn handle_trajectory_export(
    state: Arc<BridgeState>,
    params: Value,
) -> Result<Value, RpcError> {
    let p: TrajectoryExportParams = parse_params(params)?;
    let traj = state
        .ctx
        .get::<TrajectoryRuntime>("trajectory")
        .ok_or_else(|| RpcError::internal("trajectory service unavailable"))?;
    let format = p
        .format
        .as_deref()
        .unwrap_or("json")
        .trim()
        .to_ascii_lowercase();
    match format.as_str() {
        "jsonl" => {
            let data = traj
                .export_jsonl_readonly(&p.session_id)
                .map_err(|err| RpcError::internal(format!("trajectory export failed: {err}")))?
                .ok_or_else(|| {
                    RpcError::app(-32004, format!("session not found: {}", p.session_id))
                })?;
            Ok(json!({
                "sessionId": p.session_id,
                "format": "jsonl",
                "data": data,
            }))
        }
        "json" => {
            let meta = TraceExportMeta {
                exit_code: 0,
                termination_reason: "snapshot".to_string(),
                error: None,
                duration_ms: 0,
                provider: None,
                model: None,
                isolated: state.isolated,
                output_format: Some("json".to_string()),
            };
            let mode = TimelineMode::parse(p.mode.as_deref());
            let max_chars = p
                .max_result_chars
                .unwrap_or(DEFAULT_TOOL_RESULT_SUMMARY_MAX_CHARS);
            let export = traj
                .build_trace_export_readonly(&p.session_id, mode, meta, max_chars)
                .map_err(|err| RpcError::internal(format!("trajectory export failed: {err}")))?
                .ok_or_else(|| {
                    RpcError::app(-32004, format!("session not found: {}", p.session_id))
                })?;
            Ok(json!({
                "sessionId": p.session_id,
                "format": "json",
                "data": export,
            }))
        }
        other => Err(RpcError::invalid_params(format!(
            "unsupported trajectory export format \"{other}\": expected json or jsonl"
        ))),
    }
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct CodemodeSetConfigParams {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    only_mode: Option<bool>,
    #[serde(default)]
    max_workers: Option<usize>,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

pub(super) async fn handle_codemode_set_config(
    state: Arc<BridgeState>,
    params: Value,
) -> Result<Value, RpcError> {
    let p: CodemodeSetConfigParams = parse_params(params)?;
    let codemode = state
        .ctx
        .get::<CodemodeRuntime>(SERVICE_CODEMODE)
        .ok_or_else(|| RpcError::internal("codemode service unavailable"))?;
    let (updated, next) = codemode
        .patch_config(|cfg| {
            if p.enabled == Some(false) {
                return Err(
                    "invalid: codemode is always enabled; use a session tool filter to exclude it"
                        .into(),
                );
            }
            if let Some(only_mode) = p.only_mode {
                cfg.only_mode = only_mode;
            }
            if let Some(max_workers) = p.max_workers {
                if max_workers == 0 {
                    return Err("invalid: maxWorkers must be >= 1".into());
                }
                cfg.max_workers = max_workers;
            }
            if let Some(timeout_ms) = p.timeout_ms {
                if timeout_ms == 0 {
                    return Err("invalid: timeoutMs must be >= 1".into());
                }
                cfg.timeout_ms = timeout_ms;
            }
            Ok(())
        })
        .await
        .map_err(|err| {
            if let Some(msg) = err.strip_prefix("invalid: ") {
                RpcError::invalid_params(msg)
            } else if err.contains("cannot shrink maxWorkers") {
                RpcError::app(-32006, err)
            } else {
                RpcError::internal(format!("codemode update failed: {err}"))
            }
        })?;
    Ok(json!({
        "updated": updated,
        "enabled": true,
        "onlyMode": next.only_mode,
        "maxWorkers": next.max_workers,
        "timeoutMs": next.timeout_ms,
    }))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct HooksSetConfigParams {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    max_stdout_bytes: Option<usize>,
    #[serde(default)]
    max_stderr_bytes: Option<usize>,
    #[serde(default)]
    run_nested_tool_calls: Option<bool>,
}

pub(super) async fn handle_hooks_set_config(
    state: Arc<BridgeState>,
    params: Value,
) -> Result<Value, RpcError> {
    let p: HooksSetConfigParams = parse_params(params)?;
    let hooks = state
        .ctx
        .get::<HooksBroker>(SERVICE_HOOKS)
        .ok_or_else(|| RpcError::internal("hooks service unavailable"))?;
    let next = hooks
        .patch_config(|cfg| {
            if let Some(enabled) = p.enabled {
                cfg.enabled = enabled;
            }
            if let Some(timeout_ms) = p.timeout_ms {
                if timeout_ms == 0 {
                    return Err("timeoutMs must be >= 1".into());
                }
                cfg.timeout_ms = timeout_ms;
            }
            if let Some(max_stdout_bytes) = p.max_stdout_bytes {
                cfg.max_stdout_bytes = max_stdout_bytes;
            }
            if let Some(max_stderr_bytes) = p.max_stderr_bytes {
                cfg.max_stderr_bytes = max_stderr_bytes;
            }
            if let Some(run_nested_tool_calls) = p.run_nested_tool_calls {
                cfg.run_nested_tool_calls = run_nested_tool_calls;
            }
            Ok(())
        })
        .map_err(RpcError::invalid_params)?;
    let sources: Vec<Value> = hooks
        .statuses()
        .into_iter()
        .map(|s| {
            json!({
                "sourceId": s.source_id,
                "pluginId": s.plugin_id,
                "trusted": s.trusted,
                "counts": s.counts,
            })
        })
        .collect();
    Ok(json!({
        "enabled": next.enabled,
        "timeoutMs": next.timeout_ms,
        "maxStdoutBytes": next.max_stdout_bytes,
        "maxStderrBytes": next.max_stderr_bytes,
        "runNestedToolCalls": next.run_nested_tool_calls,
        "sources": sources,
    }))
}

pub(super) async fn handle_trust_approve(state: Arc<BridgeState>) -> Result<Value, RpcError> {
    if state.isolated {
        return Err(RpcError::forbidden(
            "cannot approve project trust in --isolated mode",
        ));
    }
    let files = state.trust_files.collect(&state.workspace);
    let rec = ProjectTrustStore::from_env()
        .approve(&state.workspace, &files)
        .map_err(RpcError::internal)?;
    Ok(json!({
        "status": "trusted",
        "isolated": false,
        "canonicalRoot": rec.canonical_root.display().to_string(),
        "fingerprint": rec.fingerprint,
        "expectedFingerprint": Value::Null,
        "files": rec.approved_files,
        "error": Value::Null,
    }))
}

pub(super) async fn handle_trust_revoke(state: Arc<BridgeState>) -> Result<Value, RpcError> {
    if state.isolated {
        return Err(RpcError::forbidden(
            "cannot revoke project trust in --isolated mode",
        ));
    }
    // Serialize with handle_mcp_reload so a concurrently mounting McpManager cannot skip revocation.
    let _mcp_guard = state.mcp_fiber.lock().await;
    let revoked = ProjectTrustStore::from_env()
        .revoke(&state.workspace)
        .map_err(RpcError::internal)?;
    {
        let mut cancel_guard = state.project_probe_cancel.lock().unwrap();
        let old = std::mem::replace(
            &mut *cancel_guard,
            tokio_util::sync::CancellationToken::new(),
        );
        old.cancel();
    }
    loop {
        let notified = state.project_probe_done.notified();
        if state
            .project_probe_active
            .load(std::sync::atomic::Ordering::Acquire)
            == 0
        {
            break;
        }
        notified.await;
    }
    if let Some(plugins) = state.ctx.get::<PluginManager>(SERVICE_PLUGINS) {
        let _ = plugins.revoke_project_trust().await;
    }
    if let Some(mcp) = state.ctx.get::<McpManager>("mcp") {
        mcp.revalidate_project_trust(true).await;
    }
    let canonical_root = mizar_tools::trust::canonical_project_root(&state.workspace);
    Ok(json!({
        "revoked": revoked,
        "canonicalRoot": canonical_root.display().to_string(),
    }))
}
