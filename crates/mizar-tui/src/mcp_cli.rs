use std::collections::{BTreeMap, HashMap};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use cordis::Logger;
use mizar_mcp::client::McpClient;
use mizar_mcp::config::edit::{
    McpScope, collect_config_env_warnings, find_dangling_project_overrides,
    find_namespace_collisions, remove_mcp_server, resolve_mcp_path, save_mcp_server,
    set_mcp_enabled,
};
use mizar_mcp::config::{
    LoadedMcpEntry, McpExposure, McpProtocol, McpServerConfig, load_mcp_config_with_global,
    mcp_namespace,
};
use mizar_tools::config::resolve_global_config_dir;
use serde_json::{Value, json};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::cli::{McpAddArgs, McpArgs, McpCommand, McpListArgs, McpTargetArgs, workspace};

const MAX_PROBE_CONCURRENCY: usize = 8;
const DEFAULT_PROBE_TIMEOUT_MS: u64 = 15_000;
const REDACTED: &str = "*****";

fn exposure_label(exposure: McpExposure) -> &'static str {
    match exposure {
        McpExposure::Codemode => "codemode",
        McpExposure::Deferred => "deferred",
        McpExposure::Direct => "direct",
        McpExposure::Hidden => "hidden",
    }
}

fn protocol_label(protocol: McpProtocol) -> &'static str {
    match protocol {
        McpProtocol::Auto => "auto",
        McpProtocol::Stateless => "2026-07-28",
    }
}

fn redact_map(map: &HashMap<String, String>) -> BTreeMap<String, String> {
    map.keys()
        .map(|k| (k.clone(), REDACTED.to_string()))
        .collect()
}

struct ResolvedScopes {
    scope: McpScope,
    target_path: PathBuf,
    other_scope_path: Option<PathBuf>,
}

fn resolve_scopes(local: bool, workspace_arg: Option<PathBuf>) -> Result<ResolvedScopes, String> {
    let ws = workspace(workspace_arg)?;
    let global_dir = resolve_global_config_dir();
    let scope = if local {
        McpScope::Project
    } else {
        McpScope::Global
    };
    let target_path = resolve_mcp_path(scope, &ws, global_dir.as_deref())?;
    let other_scope_path = match scope {
        McpScope::Global => Some(resolve_mcp_path(
            McpScope::Project,
            &ws,
            global_dir.as_deref(),
        )?),
        McpScope::Project => resolve_mcp_path(McpScope::Global, &ws, global_dir.as_deref()).ok(),
    };
    Ok(ResolvedScopes {
        scope,
        target_path,
        other_scope_path,
    })
}

pub async fn run(args: McpArgs) -> i32 {
    match args.action {
        McpCommand::Add(add_args) => match run_add(*add_args) {
            Ok(()) => 0,
            Err(err) => {
                eprintln!("error: {err}");
                1
            }
        },
        McpCommand::Remove(target) => match run_remove(target) {
            Ok(()) => 0,
            Err(err) => {
                eprintln!("error: {err}");
                1
            }
        },
        McpCommand::Enable(target) => match run_set_enabled(target, true) {
            Ok(()) => 0,
            Err(err) => {
                eprintln!("error: {err}");
                1
            }
        },
        McpCommand::Disable(target) => match run_set_enabled(target, false) {
            Ok(()) => 0,
            Err(err) => {
                eprintln!("error: {err}");
                1
            }
        },
        McpCommand::List(list_args) => run_list(list_args).await,
    }
}

fn run_add(args: McpAddArgs) -> Result<(), String> {
    let ResolvedScopes {
        scope,
        target_path,
        other_scope_path,
    } = resolve_scopes(args.local, args.workspace)?;

    let mut cfg = McpServerConfig {
        protocol: args.protocol.unwrap_or_default(),
        enabled: true,
        exposure: args.exposure.unwrap_or_default(),
        description: args
            .description
            .map(|d| d.trim().to_string())
            .filter(|d| !d.is_empty()),
        timeout_ms: args.timeout_ms.map(u64::from),
        ..McpServerConfig::default()
    };

    if let Some(url) = args.url {
        let mut headers = HashMap::new();
        for (k, v) in args.headers {
            if args.bearer_token_env_var.is_some() && k.eq_ignore_ascii_case("authorization") {
                return Err(
                    "cannot combine --bearer-token-env-var with an explicit Authorization header"
                        .into(),
                );
            }
            headers.insert(k, v);
        }
        if let Some(env_var) = args.bearer_token_env_var {
            headers.insert("Authorization".into(), format!("Bearer ${{{env_var}}}"));
        }
        cfg.url = Some(url);
        cfg.headers = headers;
    } else {
        let Some((cmd, rest)) = args.command.split_first() else {
            return Err("missing command after `--`".into());
        };
        cfg.command = Some(cmd.clone());
        cfg.args = rest.to_vec();
        cfg.env = args.env.into_iter().collect();
        cfg.cwd = args.cwd;
    }

    let result = save_mcp_server(
        &target_path,
        other_scope_path.as_deref(),
        scope,
        &args.name,
        &cfg,
        args.force,
    )?;

    let verb = if result.replaced { "Updated" } else { "Added" };
    println!(
        "{verb} MCP server `{}` ({}, namespace `{}`) in {}",
        args.name,
        scope.as_str(),
        mcp_namespace(&args.name),
        result.path.display()
    );
    for warning in result.warnings {
        eprintln!("warning: {warning}");
    }
    println!("Next steps:");
    println!("  - Check connectivity: mizar mcp list --probe");
    println!("  - Reload open TUI sessions with: /reload");
    Ok(())
}

fn run_remove(args: McpTargetArgs) -> Result<(), String> {
    let ResolvedScopes {
        scope,
        target_path,
        other_scope_path,
    } = resolve_scopes(args.local, args.workspace)?;
    let result = remove_mcp_server(&target_path, other_scope_path.as_deref(), scope, &args.name)?;
    println!(
        "Removed MCP server `{}` ({}) from {}",
        args.name,
        scope.as_str(),
        result.path.display()
    );
    for warning in result.warnings {
        eprintln!("warning: {warning}");
    }
    println!("If a TUI session is open, run `/reload` to apply.");
    Ok(())
}

fn run_set_enabled(args: McpTargetArgs, enabled: bool) -> Result<(), String> {
    let ResolvedScopes {
        scope,
        target_path,
        other_scope_path,
    } = resolve_scopes(args.local, args.workspace)?;
    let result = set_mcp_enabled(
        &target_path,
        other_scope_path.as_deref(),
        scope,
        &args.name,
        enabled,
    )?;
    let state = if result.enabled {
        "Enabled"
    } else {
        "Disabled"
    };
    if result.created_override {
        println!(
            "{state} MCP server `{}` via project override in {}",
            args.name,
            result.path.display()
        );
    } else {
        println!(
            "{state} MCP server `{}` ({}) in {}",
            args.name,
            scope.as_str(),
            result.path.display()
        );
    }
    println!("If a TUI session is open, run `/reload` to apply.");
    Ok(())
}

#[derive(Debug, Clone)]
enum ProbeOutcome {
    Ok {
        tools_count: usize,
        has_resources: bool,
    },
    Disabled,
    Failed(String),
    TimedOut(u64),
}

impl ProbeOutcome {
    fn is_failure(&self) -> bool {
        matches!(self, Self::Failed(_) | Self::TimedOut(_))
    }

    fn to_json(&self) -> Value {
        match self {
            Self::Ok {
                tools_count,
                has_resources,
            } => json!({
                "status": "ok",
                "toolsCount": tools_count,
                "hasResources": has_resources,
                "error": Value::Null,
            }),
            Self::Disabled => json!({
                "status": "disabled",
                "toolsCount": Value::Null,
                "hasResources": Value::Null,
                "error": Value::Null,
            }),
            Self::Failed(err) => json!({
                "status": "failed",
                "toolsCount": Value::Null,
                "hasResources": Value::Null,
                "error": err,
            }),
            Self::TimedOut(ms) => json!({
                "status": "timeout",
                "toolsCount": Value::Null,
                "hasResources": Value::Null,
                "error": format!("timed out after {ms}ms"),
            }),
        }
    }
}

async fn probe_entry(mut entry: LoadedMcpEntry, ws: PathBuf, timeout_ms: u64) -> ProbeOutcome {
    if !entry.config.enabled {
        return ProbeOutcome::Disabled;
    }
    // Keep inner McpClient per-request timeout aligned with the CLI override and outer probe timeout.
    entry.config.timeout_ms = Some(timeout_ms);
    let cancel = CancellationToken::new();
    let logger = Logger::default();
    logger.set_silent();
    let inner_cancel = cancel.clone();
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
        match tools_res {
            Ok(tools) => Ok((tools.len(), has_resources)),
            Err(err) => Err(err),
        }
    };
    match tokio::time::timeout(Duration::from_millis(timeout_ms), fut).await {
        Ok(Ok((tools_count, has_resources))) => ProbeOutcome::Ok {
            tools_count,
            has_resources,
        },
        Ok(Err(err)) => ProbeOutcome::Failed(err.to_string()),
        Err(_) => {
            cancel.cancel();
            ProbeOutcome::TimedOut(timeout_ms)
        }
    }
}

async fn probe_all(
    entries: &[LoadedMcpEntry],
    ws: &Path,
    timeout_override_ms: Option<u64>,
) -> HashMap<String, ProbeOutcome> {
    let mut results = HashMap::new();
    let mut pending = JoinSet::new();
    let mut next_idx = 0usize;

    loop {
        while pending.len() < MAX_PROBE_CONCURRENCY && next_idx < entries.len() {
            let entry = entries[next_idx].clone();
            next_idx += 1;
            if !entry.config.enabled {
                results.insert(entry.name, ProbeOutcome::Disabled);
                continue;
            }
            let timeout_ms = timeout_override_ms
                .or(entry.config.timeout_ms)
                .unwrap_or(DEFAULT_PROBE_TIMEOUT_MS);
            let name = entry.name.clone();
            let ws_clone = ws.to_path_buf();
            pending.spawn(async move {
                let outcome = probe_entry(entry, ws_clone, timeout_ms).await;
                (name, outcome)
            });
        }
        let Some(joined) = pending.join_next().await else {
            break;
        };
        match joined {
            Ok((name, outcome)) => {
                results.insert(name, outcome);
            }
            Err(err) => {
                results.insert(
                    "<probe-task>".into(),
                    ProbeOutcome::Failed(format!("probe task panicked: {err}")),
                );
            }
        }
    }
    results
}

fn scope_label(source: &str, project_path: &Path) -> &'static str {
    if Path::new(source) == project_path {
        "project"
    } else {
        "global"
    }
}

async fn run_list(args: McpListArgs) -> i32 {
    let ws = match workspace(args.workspace) {
        Ok(ws) => ws,
        Err(err) => {
            eprintln!("error: {err}");
            return 2;
        }
    };
    let global_dir = resolve_global_config_dir();
    let global_path = global_dir
        .as_ref()
        .map(|d| resolve_mcp_path(McpScope::Global, &ws, Some(d)))
        .transpose()
        .ok()
        .flatten();
    let project_path = resolve_mcp_path(McpScope::Project, &ws, global_dir.as_deref())
        .unwrap_or_else(|_| ws.join(".mizar").join("mcp.json"));

    let loaded = load_mcp_config_with_global(&ws, global_dir.as_deref());
    let dangling = find_dangling_project_overrides(&ws, global_dir.as_deref());
    let collisions = find_namespace_collisions(&loaded.entries);

    let mut all_errors = loaded.errors.clone();
    for (name, path) in &dangling {
        let quoted = format!("`{name}`");
        let msg = format!(
            "dangling project override-only entry {quoted} in {} (global server missing)",
            path.display()
        );
        if !all_errors.iter().any(|e| e.contains(&quoted)) {
            all_errors.push(msg);
        }
    }
    for (ns, a, b) in &collisions {
        all_errors.push(format!(
            "namespace collision: `{a}` and `{b}` both map to `{ns}`"
        ));
    }

    let mut all_warnings = loaded.warnings.clone();
    let mut per_entry_warnings: HashMap<String, Vec<String>> = HashMap::new();
    for entry in &loaded.entries {
        if entry.config.enabled {
            let warns = collect_config_env_warnings(&entry.name, &entry.config);
            all_warnings.extend(warns.iter().cloned());
            per_entry_warnings.insert(entry.name.clone(), warns);
        }
    }

    let probes = if args.probe {
        Some(probe_all(&loaded.entries, &ws, args.timeout_ms.map(u64::from)).await)
    } else {
        None
    };

    let probe_failed = probes
        .as_ref()
        .is_some_and(|map| map.values().any(ProbeOutcome::is_failure));
    let has_error = !all_errors.is_empty() || probe_failed;

    if args.json {
        let servers_json: Vec<Value> = loaded
            .entries
            .iter()
            .map(|entry| {
                let transport = if entry.config.command.is_some() {
                    "stdio"
                } else {
                    "http"
                };
                let probe_val = probes
                    .as_ref()
                    .and_then(|m| m.get(&entry.name))
                    .map(ProbeOutcome::to_json);
                let warnings = per_entry_warnings
                    .get(&entry.name)
                    .cloned()
                    .unwrap_or_default();
                json!({
                    "name": entry.name,
                    "namespace": mcp_namespace(&entry.name),
                    "scope": scope_label(&entry.source, &project_path),
                    "source": entry.source,
                    "overrideSource": entry.override_source,
                    "transport": transport,
                    "command": entry.config.command,
                    "args": entry.config.args,
                    "env": redact_map(&entry.config.env),
                    "cwd": entry.config.cwd.as_ref().map(|p| p.display().to_string()),
                    "url": entry.config.url,
                    "headers": redact_map(&entry.config.headers),
                    "enabled": entry.config.enabled,
                    "exposure": exposure_label(entry.config.exposure),
                    "protocol": protocol_label(entry.config.protocol),
                    "description": entry.config.description,
                    "timeoutMs": entry.config.timeout_ms,
                    "warnings": warnings,
                    "probe": probe_val,
                })
            })
            .collect();

        let payload = json!({
            "globalConfig": global_path.as_ref().map(|p| p.display().to_string()),
            "projectConfig": project_path.display().to_string(),
            "autoEnableCodemode": loaded.auto_enable_codemode,
            "servers": servers_json,
            "errors": all_errors,
            "warnings": all_warnings,
        });
        let rendered = match serde_json::to_string_pretty(&payload) {
            Ok(s) => s,
            Err(err) => {
                eprintln!("error: failed to serialize JSON: {err}");
                return 1;
            }
        };
        if writeln!(io::stdout(), "{rendered}").is_err() {
            return 141;
        }
        return i32::from(has_error);
    }

    if loaded.entries.is_empty() {
        println!(
            "No MCP servers configured.\n  global:  {}\n  project: {}",
            global_path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "<unavailable>".into()),
            project_path.display()
        );
    } else {
        println!("MCP servers ({}):", loaded.entries.len());
        for entry in &loaded.entries {
            let scope = match (
                &entry.override_source,
                scope_label(&entry.source, &project_path),
            ) {
                (Some(_), s) => format!("{s} + project override"),
                (None, s) => s.to_string(),
            };
            let state = if entry.config.enabled {
                "enabled"
            } else {
                "disabled"
            };
            let probe_suffix = match probes.as_ref().and_then(|m| m.get(&entry.name)) {
                Some(ProbeOutcome::Ok {
                    tools_count,
                    has_resources,
                }) => {
                    let res = if *has_resources { " + resources" } else { "" };
                    format!("  [probe: ok, {tools_count} tools{res}]")
                }
                Some(ProbeOutcome::Disabled) => "  [probe: skipped (disabled)]".into(),
                Some(ProbeOutcome::Failed(err)) => format!("  [probe: failed: {err}]"),
                Some(ProbeOutcome::TimedOut(ms)) => format!("  [probe: timeout after {ms}ms]"),
                None => String::new(),
            };
            println!(
                "- {} [{state}, {scope}, {}, {}]{probe_suffix}",
                entry.name,
                exposure_label(entry.config.exposure),
                protocol_label(entry.config.protocol)
            );
            println!("    namespace: {}", mcp_namespace(&entry.name));
            if let Some(cmd) = &entry.config.command {
                if entry.config.args.is_empty() {
                    println!("    stdio: {cmd}");
                } else {
                    println!("    stdio: {cmd} {}", entry.config.args.join(" "));
                }
                if let Some(cwd) = &entry.config.cwd {
                    println!("    cwd: {}", cwd.display());
                }
                if !entry.config.env.is_empty() {
                    let pairs: Vec<_> = redact_map(&entry.config.env)
                        .into_iter()
                        .map(|(k, v)| format!("{k}={v}"))
                        .collect();
                    println!("    env: {}", pairs.join(", "));
                }
            } else if let Some(url) = &entry.config.url {
                println!("    http: {url}");
                if !entry.config.headers.is_empty() {
                    let pairs: Vec<_> = redact_map(&entry.config.headers)
                        .into_iter()
                        .map(|(k, v)| format!("{k}={v}"))
                        .collect();
                    println!("    headers: {}", pairs.join(", "));
                }
            }
            if let Some(desc) = &entry.config.description {
                println!("    description: {desc}");
            }
            if let Some(timeout_ms) = entry.config.timeout_ms {
                println!("    timeoutMs: {timeout_ms}");
            }
            println!("    source: {}", entry.source);
            if let Some(ovr) = &entry.override_source {
                println!("    override: {ovr}");
            }
        }
    }

    for warning in all_warnings {
        eprintln!("warning: {warning}");
    }
    for err in all_errors {
        eprintln!("error: {err}");
    }
    i32::from(has_error)
}
