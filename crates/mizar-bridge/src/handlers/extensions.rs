use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use mizar_codemode::{CodemodeRuntime, SERVICE_CODEMODE};
use mizar_hooks::{HooksBroker, SERVICE_HOOKS};
use mizar_llm_types::ReasoningEffort;
use mizar_plugins::collect_workspace_trust_files;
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

pub(super) async fn handle_subagent_list(
    state: Arc<BridgeState>,
    params: Value,
) -> Result<Value, RpcError> {
    let p: SessionIdParams = parse_params(params)?;
    let svc = subagent_service(&state)?;
    Ok(json!({
        "subagents": svc.list(&p.session_id),
        "models": svc.list_models(),
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SubagentSpawnParams {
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
        .spawn_with_options(&p.session_id, p.task, p.model, p.reasoning_effort)
        .map_err(|err| RpcError::app(-32006, err))?;
    Ok(json!({ "id": id }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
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
        .map_err(|err| RpcError::app(-32006, err))?;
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
        .map_err(|err| RpcError::app(-32006, err))?;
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
    let skills = registry.list(opts).await;
    let shadowed: Vec<Value> = registry
        .shadowed_skills()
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
            let data = traj.export_jsonl(&p.session_id).unwrap_or_default();
            Ok(json!({
                "sessionId": p.session_id,
                "format": "jsonl",
                "data": data,
            }))
        }
        "json" => {
            let route = state.route.read().unwrap().clone();
            let meta = TraceExportMeta {
                exit_code: 0,
                termination_reason: "snapshot".to_string(),
                error: None,
                duration_ms: 0,
                provider: Some(route.provider),
                model: route.model,
                isolated: state.isolated,
                output_format: Some("json".to_string()),
            };
            let mode = TimelineMode::parse(p.mode.as_deref());
            let max_chars = p
                .max_result_chars
                .unwrap_or(DEFAULT_TOOL_RESULT_SUMMARY_MAX_CHARS);
            let export = traj.build_trace_export(&p.session_id, mode, meta, max_chars);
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
    #[serde(default, deserialize_with = "super::deserialize_double_option")]
    enabled: Option<Option<bool>>,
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
    let mut next = codemode.config();
    if let Some(enabled) = p.enabled {
        next.enabled = enabled;
    }
    if let Some(only_mode) = p.only_mode {
        next.only_mode = only_mode;
    }
    if let Some(max_workers) = p.max_workers {
        if max_workers == 0 {
            return Err(RpcError::invalid_params("maxWorkers must be >= 1"));
        }
        next.max_workers = max_workers;
    }
    if let Some(timeout_ms) = p.timeout_ms {
        if timeout_ms == 0 {
            return Err(RpcError::invalid_params("timeoutMs must be >= 1"));
        }
        next.timeout_ms = timeout_ms;
    }
    let updated = codemode
        .update_config(next.clone())
        .await
        .map_err(|err| RpcError::internal(format!("codemode update failed: {err}")))?;
    Ok(json!({
        "updated": updated,
        "enabled": next.enabled,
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
    let mut next = hooks.config();
    if let Some(enabled) = p.enabled {
        next.enabled = enabled;
    }
    if let Some(timeout_ms) = p.timeout_ms {
        if timeout_ms == 0 {
            return Err(RpcError::invalid_params("timeoutMs must be >= 1"));
        }
        next.timeout_ms = timeout_ms;
    }
    if let Some(max_stdout_bytes) = p.max_stdout_bytes {
        next.max_stdout_bytes = max_stdout_bytes;
    }
    if let Some(max_stderr_bytes) = p.max_stderr_bytes {
        next.max_stderr_bytes = max_stderr_bytes;
    }
    if let Some(run_nested_tool_calls) = p.run_nested_tool_calls {
        next.run_nested_tool_calls = run_nested_tool_calls;
    }
    hooks.set_config(next.clone());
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
        return Err(RpcError::app(
            -32006,
            "cannot approve project trust in --isolated mode",
        ));
    }
    let files = collect_workspace_trust_files(&state.workspace);
    let rec = ProjectTrustStore::from_env()
        .approve(&state.workspace, &files)
        .map_err(|err| RpcError::app(-32006, err))?;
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
        return Err(RpcError::app(
            -32006,
            "cannot revoke project trust in --isolated mode",
        ));
    }
    let revoked = ProjectTrustStore::from_env()
        .revoke(&state.workspace)
        .map_err(|err| RpcError::app(-32006, err))?;
    let canonical_root = mizar_tools::trust::canonical_project_root(&state.workspace);
    Ok(json!({
        "revoked": revoked,
        "canonicalRoot": canonical_root.display().to_string(),
    }))
}
