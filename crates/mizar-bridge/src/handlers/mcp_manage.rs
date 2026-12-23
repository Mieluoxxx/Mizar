use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use cordis::Logger;
use mizar_mcp::client::McpClient;
use mizar_mcp::config::edit::{
    McpScope, ensure_isolated_project_target, remove_mcp_server, remove_mcp_server_isolated,
    resolve_mcp_path, save_mcp_server, save_mcp_server_isolated, set_mcp_enabled,
    set_mcp_enabled_isolated,
};
use mizar_mcp::config::{
    LoadedMcpEntry, McpConfigOrigin, McpServerConfig, load_mcp_config_with_project_bytes,
};
use mizar_tools::config::resolve_global_config_dir;
use mizar_tools::trust::{ProjectTrustStore, TrustStatus};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::bridge_plugin::BridgeState;
use crate::rpc::RpcError;

use super::parse_params;

const DEFAULT_PROBE_TIMEOUT_MS: u64 = 10_000;
const MAX_PROBE_CONCURRENCY: usize = 4;

fn parse_scope(raw: Option<&str>) -> Result<McpScope, RpcError> {
    match raw
        .unwrap_or("project")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "project" | "local" => Ok(McpScope::Project),
        "global" | "user" => Ok(McpScope::Global),
        other => Err(RpcError::invalid_params(format!(
            "invalid MCP scope \"{other}\": expected project or global"
        ))),
    }
}

fn resolve_scope_paths(
    state: &BridgeState,
    scope: McpScope,
) -> Result<(PathBuf, Option<PathBuf>), RpcError> {
    if state.isolated && scope == McpScope::Global {
        return Err(RpcError::forbidden(
            "cannot modify global MCP config in --isolated mode",
        ));
    }
    let target =
        resolve_mcp_path(scope, &state.workspace, None).map_err(RpcError::invalid_params)?;
    if state.isolated {
        ensure_isolated_project_target(&target, &state.workspace, None)
            .map_err(RpcError::forbidden)?;
    }
    let other_scope = match scope {
        McpScope::Global => McpScope::Project,
        McpScope::Project => McpScope::Global,
    };
    let other = if state.isolated && other_scope == McpScope::Global {
        None
    } else {
        resolve_mcp_path(other_scope, &state.workspace, None).ok()
    };
    Ok((target, other))
}

fn map_edit_err(err: String) -> RpcError {
    if err.contains("--isolated mode") {
        RpcError::forbidden(err)
    } else if err.contains("not found") {
        RpcError::app(-32004, err)
    } else {
        RpcError::invalid_params(err)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct McpAddParams {
    name: String,
    #[serde(default)]
    scope: Option<String>,
    config: McpServerConfig,
    #[serde(default)]
    force: bool,
}

pub(super) async fn handle_mcp_add(
    state: Arc<BridgeState>,
    params: Value,
) -> Result<Value, RpcError> {
    let p: McpAddParams = parse_params(params)?;
    let scope = parse_scope(p.scope.as_deref())?;
    let (target, other) = resolve_scope_paths(&state, scope)?;
    let res = if state.isolated {
        save_mcp_server_isolated(
            &state.workspace,
            &target,
            other.as_deref(),
            scope,
            &p.name,
            &p.config,
            p.force,
        )
    } else {
        save_mcp_server(
            &target,
            other.as_deref(),
            scope,
            &p.name,
            &p.config,
            p.force,
        )
    }
    .map_err(map_edit_err)?;
    Ok(json!({
        "path": res.path.display().to_string(),
        "replaced": res.replaced,
        "warnings": res.warnings,
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct McpNameScopeParams {
    name: String,
    #[serde(default)]
    scope: Option<String>,
}

pub(super) async fn handle_mcp_remove(
    state: Arc<BridgeState>,
    params: Value,
) -> Result<Value, RpcError> {
    let p: McpNameScopeParams = parse_params(params)?;
    let scope = parse_scope(p.scope.as_deref())?;
    let (target, other) = resolve_scope_paths(&state, scope)?;
    let res = if state.isolated {
        remove_mcp_server_isolated(&state.workspace, &target, other.as_deref(), scope, &p.name)
    } else {
        remove_mcp_server(&target, other.as_deref(), scope, &p.name)
    }
    .map_err(map_edit_err)?;
    Ok(json!({
        "path": res.path.display().to_string(),
        "warnings": res.warnings,
    }))
}

pub(super) async fn handle_mcp_set_enabled(
    state: Arc<BridgeState>,
    params: Value,
    enabled: bool,
) -> Result<Value, RpcError> {
    let p: McpNameScopeParams = parse_params(params)?;
    let scope = parse_scope(p.scope.as_deref())?;
    let (target, other) = resolve_scope_paths(&state, scope)?;
    let res = if state.isolated {
        set_mcp_enabled_isolated(
            &state.workspace,
            &target,
            other.as_deref(),
            scope,
            &p.name,
            enabled,
        )
    } else {
        set_mcp_enabled(&target, other.as_deref(), scope, &p.name, enabled)
    }
    .map_err(map_edit_err)?;
    Ok(json!({
        "path": res.path.display().to_string(),
        "createdOverride": res.created_override,
        "enabled": res.enabled,
    }))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct McpProbeParams {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

fn origin_label(origin: McpConfigOrigin) -> &'static str {
    match origin {
        McpConfigOrigin::Global => "global",
        McpConfigOrigin::Project => "project",
        McpConfigOrigin::Programmatic => "programmatic",
    }
}

struct ProbeActiveGuard {
    active: Arc<std::sync::atomic::AtomicUsize>,
    done: Arc<tokio::sync::Notify>,
}

impl Drop for ProbeActiveGuard {
    fn drop(&mut self) {
        if self
            .active
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel)
            == 1
        {
            self.done.notify_waiters();
        }
    }
}

async fn probe_entry(
    mut entry: LoadedMcpEntry,
    ws: PathBuf,
    timeout_ms: u64,
    shutdown: CancellationToken,
    project_cancel: Option<CancellationToken>,
    _active_guard: Option<ProbeActiveGuard>,
) -> Value {
    let origin = origin_label(entry.origin);
    if !entry.config.enabled {
        return json!({
            "name": entry.name,
            "origin": origin,
            "status": "disabled",
        });
    }
    if shutdown.is_cancelled() {
        return json!({
            "name": entry.name,
            "origin": origin,
            "status": "failed",
            "error": "bridge is shutting down",
        });
    }
    if project_cancel
        .as_ref()
        .is_some_and(CancellationToken::is_cancelled)
    {
        return json!({
            "name": entry.name,
            "origin": origin,
            "status": "failed",
            "error": "project trust revoked",
        });
    }
    entry.config.timeout_ms = Some(timeout_ms);
    let cancel = shutdown.child_token();
    let logger = Logger::default();
    logger.set_silent();
    let inner_cancel = cancel.clone();
    let name = entry.name.clone();
    let fut = async move {
        let client = McpClient::connect(
            &entry.name,
            &entry.config,
            entry.origin,
            &ws,
            logger,
            &inner_cancel,
        )
        .await?;
        let has_resources = client.has_resources;
        let tools_res = client.list_all_tools(&inner_cancel).await;
        client.close().await;
        tools_res.map(|tools| (tools.len(), has_resources))
    };
    let project_cancelled = async {
        match &project_cancel {
            Some(pc) => pc.cancelled().await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        biased;
        _ = shutdown.cancelled() => {
            cancel.cancel();
            json!({
                "name": name,
                "origin": origin,
                "status": "failed",
                "error": "bridge is shutting down",
            })
        }
        _ = project_cancelled => {
            cancel.cancel();
            json!({
                "name": name,
                "origin": origin,
                "status": "failed",
                "error": "project trust revoked",
            })
        }
        outcome = tokio::time::timeout(Duration::from_millis(timeout_ms), fut) => match outcome {
            Ok(Ok((tools_count, has_resources))) => json!({
                "name": name,
                "origin": origin,
                "status": "ok",
                "toolsCount": tools_count,
                "hasResources": has_resources,
            }),
            Ok(Err(err)) => json!({
                "name": name,
                "origin": origin,
                "status": "failed",
                "error": err.to_string(),
            }),
            Err(_) => {
                cancel.cancel();
                json!({
                    "name": name,
                    "origin": origin,
                    "status": "timed_out",
                    "timedOutMs": timeout_ms,
                })
            }
        }
    }
}

pub(super) async fn handle_mcp_probe(
    state: Arc<BridgeState>,
    params: Value,
) -> Result<Value, RpcError> {
    let p: McpProbeParams = parse_params(params)?;
    if state.isolated {
        return Ok(json!({ "results": [], "errors": [] }));
    }
    if state.stop_runs.is_cancelled() {
        return Err(RpcError::app(-32006, "bridge is shutting down"));
    }
    let global_dir = resolve_global_config_dir();
    let (loaded, project_bytes) =
        load_mcp_config_with_project_bytes(&state.workspace, global_dir.as_deref());
    let mut entries = loaded.entries;
    if let Some(ref target) = p.name {
        entries.retain(|e| e.name == *target);
    }
    let check_probe_project_trust = |pair: Option<&(PathBuf, Vec<u8>)>| -> TrustStatus {
        let Some(pair) = pair else {
            return TrustStatus::Untrusted {
                canonical_root: mizar_tools::trust::canonical_project_root(&state.workspace),
                fingerprint: String::new(),
                files: Vec::new(),
            };
        };
        let store = ProjectTrustStore::from_env();
        let status = store.check_contents(&state.workspace, std::slice::from_ref(pair));
        if matches!(status, TrustStatus::NotRequired) {
            return TrustStatus::Untrusted {
                canonical_root: mizar_tools::trust::canonical_project_root(&state.workspace),
                fingerprint: String::new(),
                files: Vec::new(),
            };
        }
        if !status.is_allowed() {
            return status;
        }
        let pair_canon = std::fs::canonicalize(&pair.0).ok();
        let extra_files: Vec<PathBuf> =
            mizar_agent_spine::collect_workspace_trust_files(&state.workspace)
                .into_iter()
                .filter(|p| {
                    if p == &pair.0 {
                        return false;
                    }
                    match (&pair_canon, std::fs::canonicalize(p).ok()) {
                        (Some(a), Some(b)) => a != &b,
                        _ => true,
                    }
                })
                .collect();
        if !extra_files.is_empty() {
            let extra_status = store.check(&state.workspace, &extra_files);
            if !matches!(extra_status, TrustStatus::NotRequired) && !extra_status.is_allowed() {
                return extra_status;
            }
        }
        status
    };
    let has_project = entries.iter().any(|e| e.origin == McpConfigOrigin::Project);
    let project_trust = has_project.then(|| check_probe_project_trust(project_bytes.as_ref()));
    let mut results = Vec::with_capacity(entries.len());
    let mut to_probe = Vec::with_capacity(entries.len());
    for entry in entries {
        if entry.origin == McpConfigOrigin::Project {
            let allowed = project_trust.as_ref().is_some_and(TrustStatus::is_allowed);
            if !allowed {
                let label = project_trust
                    .as_ref()
                    .map_or("untrusted", TrustStatus::label);
                results.push(json!({
                    "name": entry.name,
                    "origin": origin_label(entry.origin),
                    "status": "failed",
                    "error": format!(
                        "project MCP server `{}` blocked: workspace is {label} (approve project trust first)",
                        entry.name
                    ),
                }));
                continue;
            }
        }
        to_probe.push(entry);
    }
    let mut pending = JoinSet::new();
    let mut next_idx = 0usize;
    loop {
        while !state.stop_runs.is_cancelled()
            && pending.len() < MAX_PROBE_CONCURRENCY
            && next_idx < to_probe.len()
        {
            let entry = to_probe[next_idx].clone();
            next_idx += 1;
            let (project_cancel, active_guard) = if entry.origin == McpConfigOrigin::Project {
                // Increment active count under project_probe_cancel before rechecking trust so
                // trust.revoke cannot return while a project probe is past its trust check.
                let pc = {
                    let token = state.project_probe_cancel.lock().unwrap();
                    if token.is_cancelled() {
                        results.push(json!({
                            "name": entry.name,
                            "origin": origin_label(entry.origin),
                            "status": "failed",
                            "error": "project trust revoked",
                        }));
                        continue;
                    }
                    state
                        .project_probe_active
                        .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                    token.clone()
                };
                let guard = ProbeActiveGuard {
                    active: Arc::clone(&state.project_probe_active),
                    done: Arc::clone(&state.project_probe_done),
                };
                let disk_matches = project_bytes
                    .as_ref()
                    .is_some_and(|(path, bytes)| std::fs::read(path).ok().as_ref() == Some(bytes));
                let live_trust = if disk_matches {
                    check_probe_project_trust(project_bytes.as_ref())
                } else {
                    TrustStatus::Modified {
                        canonical_root: mizar_tools::trust::canonical_project_root(
                            &state.workspace,
                        ),
                        expected: String::new(),
                        actual: String::new(),
                        files: Vec::new(),
                    }
                };
                if !live_trust.is_allowed() {
                    let label = live_trust.label();
                    results.push(json!({
                        "name": entry.name,
                        "origin": origin_label(entry.origin),
                        "status": "failed",
                        "error": format!(
                            "project MCP server `{}` blocked: workspace is {label} (approve project trust first)",
                            entry.name
                        ),
                    }));
                    continue;
                }
                (Some(pc), Some(guard))
            } else {
                (None, None)
            };
            let timeout_ms = p
                .timeout_ms
                .or(entry.config.timeout_ms)
                .unwrap_or(DEFAULT_PROBE_TIMEOUT_MS);
            let ws = state.workspace.clone();
            let cancel = state.stop_runs.clone();
            pending.spawn(probe_entry(
                entry,
                ws,
                timeout_ms,
                cancel,
                project_cancel,
                active_guard,
            ));
        }
        let Some(joined) = pending.join_next().await else {
            break;
        };
        if let Ok(val) = joined {
            results.push(val);
        }
    }
    if state.stop_runs.is_cancelled() {
        return Err(RpcError::app(-32006, "bridge is shutting down"));
    }
    results.sort_by(|a, b| {
        a.get("name")
            .and_then(Value::as_str)
            .cmp(&b.get("name").and_then(Value::as_str))
    });
    Ok(json!({
        "results": results,
        "errors": loaded.errors,
    }))
}
