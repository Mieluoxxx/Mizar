use std::path::{Path, PathBuf};
use std::sync::Arc;

use cordis::Cleanup;
use mizar_tools::{
    ToolAnnotations, ToolDefinition, ToolExecutionMode, ToolExposure, ToolOutput, ToolRuntime,
};
use serde_json::{Value, json};

use crate::js::{ALLOWED_JS_EVENTS, validate_js_plugin};
use crate::manager::PluginManager;
use crate::manifest::{PluginOrigin, load_bundle};

pub const PLUGIN_MANAGE_TOOL_NAME: &str = "plugin_manage";

fn persist_plugin_disabled(settings_path: &Path, id: &str, enabled: bool) -> Result<(), String> {
    let mut root_map = if settings_path.exists() {
        let raw = std::fs::read_to_string(settings_path)
            .map_err(|e| format!("{}: {e}", settings_path.display()))?;
        let no_bom = raw.strip_prefix('\u{FEFF}').unwrap_or(&raw);
        let val: Value = serde_json::from_str(no_bom)
            .map_err(|e| format!("{}: {e}", settings_path.display()))?;
        match val {
            Value::Object(map) => map,
            _ => return Err(format!("{}: expected JSON object", settings_path.display())),
        }
    } else {
        serde_json::Map::new()
    };
    let plugins_obj = root_map
        .entry("plugins".to_owned())
        .or_insert_with(|| Value::Object(serde_json::Map::new()))
        .as_object_mut()
        .ok_or("plugins: expected JSON object")?;
    let mut ids: Vec<String> = plugins_obj
        .remove("disabledPlugins")
        .map(serde_json::from_value::<Vec<String>>)
        .transpose()
        .map_err(|e| format!("plugins.disabledPlugins: {e}"))?
        .unwrap_or_default();
    ids.retain(|s| s.trim() != id);
    if !enabled {
        ids.push(id.to_owned());
    }
    ids.sort();
    ids.dedup();
    if !ids.is_empty() {
        plugins_obj.insert("disabledPlugins".into(), json!(ids));
    }
    if let Some(parent) = settings_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let mut rendered =
        serde_json::to_string_pretty(&Value::Object(root_map)).map_err(|e| e.to_string())?;
    rendered.push('\n');
    let tmp = settings_path.with_extension(format!("json.tmp.{}", std::process::id()));
    std::fs::write(&tmp, rendered.as_bytes()).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, settings_path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("{}: {e}", settings_path.display())
    })?;
    Ok(())
}

fn expand_validate_path(raw: &str, base_dir: &Path) -> PathBuf {
    let trimmed = raw.trim();
    let expanded = if let Some(rest) = trimmed.strip_prefix("~/") {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from);
        match home {
            Some(h) => h.join(rest),
            None => PathBuf::from(trimmed),
        }
    } else if trimmed == "~" {
        std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(trimmed))
    } else {
        PathBuf::from(trimmed)
    };
    if expanded.is_absolute() {
        expanded
    } else {
        base_dir.join(expanded)
    }
}

fn resolve_validate_target(
    mgr: &PluginManager,
    args: &Value,
    base_dir: &Path,
) -> Result<PathBuf, String> {
    if let Some(raw_path) = args
        .get("path")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        let p = expand_validate_path(raw_path, base_dir);
        let dir = if p.is_file() && p.file_name().is_some_and(|n| n == "plugin.json") {
            p.parent().map(Path::to_path_buf).unwrap_or(p)
        } else {
            p
        };
        return Ok(dir);
    }
    if let Some(id) = args
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        let snap = mgr.snapshot();
        if let Some(entry) = snap.plugins.iter().find(|e| e.id == id.trim()) {
            return Ok(PathBuf::from(&entry.root));
        }
        return Err(format!("plugin `{}` not found", id.trim()));
    }
    Err("validate requires `path` (plugin directory) or `id`".to_string())
}

pub fn register_plugin_manage_tool(
    tools_rt: Arc<ToolRuntime>,
    mgr: Arc<PluginManager>,
) -> Result<Cleanup, String> {
    let description = format!(
        "Manage Mizar Agent Plugins bundles (including self-written QuickJS runtime plugins using `entry: \"index.js\"` with `export default {{ tools?: [...], events?: {{...}} }}`). Actions: list, validate (dry-run manifest and JS syntax/schema), enable, disable, reload. Supported JS events: {}.",
        ALLOWED_JS_EVENTS.join(", ")
    );
    let tools_rt_for_exec = Arc::clone(&tools_rt);
    let def = ToolDefinition::async_rich_tool(
        PLUGIN_MANAGE_TOOL_NAME,
        description,
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["list", "validate", "enable", "disable", "reload"],
                    "description": "Operation to perform."
                },
                "id": {
                    "type": "string",
                    "description": "Plugin ID (required for enable/disable; optional for validate)."
                },
                "path": {
                    "type": "string",
                    "description": "Plugin directory or plugin.json path (for validate)."
                }
            },
            "required": ["action"]
        }),
        move |args, call_ctx| {
            let mgr = Arc::clone(&mgr);
            let tools_rt_for_exec = Arc::clone(&tools_rt_for_exec);
            async move {
                let host_ws = mgr.workspace();
                let canon_host =
                    std::fs::canonicalize(&host_ws).unwrap_or_else(|_| host_ws.clone());
                if let Some(sid) = call_ctx.exec.session_id.as_deref()
                    && let Some(cfg) = tools_rt_for_exec.session_config(sid)
                    && let Some(cwd) = cfg.cwd.as_ref()
                {
                    let canon_cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.clone());
                    if canon_cwd != canon_host {
                        return Err(format!(
                            "plugin_manage refused: session workspace `{}` does not match host workspace `{}`",
                            canon_cwd.display(),
                            canon_host.display()
                        )
                        .into());
                    }
                }
                let action = args
                    .get("action")
                    .and_then(Value::as_str)
                    .ok_or("missing `action` parameter")?;
                let activate = |snapshot: &crate::PluginSnapshot, id: Option<&str>| {
                    if let Some(sid) = call_ctx.exec.session_id.as_deref() {
                        let names: Vec<_> = snapshot.plugins.iter()
                            .filter(|p| p.enabled && id.is_none_or(|id| p.id == id))
                            .flat_map(|p| p.js_tools.iter().cloned()).collect();
                        tools_rt_for_exec.activate_restored_tools(sid, &names);
                    }
                };
                let payload = match action {
                    "list" => {
                        let snap = mgr.snapshot();
                        json!({
                            "plugins": snap.plugins,
                            "errors": snap.errors,
                        })
                    }
                    "validate" => {
                        let base_dir = mgr.workspace();
                        let dir = resolve_validate_target(&mgr, &args, &base_dir)?;
                        let bundle = load_bundle(&dir, PluginOrigin::Global)?;
                        let mut out = json!({
                            "ok": true,
                            "id": bundle.id,
                            "root": bundle.root.display().to_string(),
                            "hasSkills": bundle.skills_dir.is_some(),
                            "hasMcp": bundle.mcp_file.is_some(),
                            "hasHooks": bundle.hooks_file.is_some(),
                            "hasJs": bundle.js_entry.is_some(),
                        });
                        if let Some(ref entry) = bundle.js_entry {
                            let spec =
                                validate_js_plugin(&bundle.id, &bundle.root, entry, None).await?;
                            out["jsTools"] = json!(
                                spec.tools
                                    .iter()
                                    .map(|t| json!({
                                        "name": t.name,
                                        "description": t.description,
                                    }))
                                    .collect::<Vec<_>>()
                            );
                            out["jsEvents"] = json!(spec.events);
                        }
                        out
                    }
                    "enable" | "disable" => {
                        let id = args
                            .get("id")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .ok_or("`id` is required for enable/disable")?;
                        let enable = action == "enable";
                        let snap = mgr
                            .set_plugin_enabled_transactional(id, enable, |path| {
                                persist_plugin_disabled(path, id, enable)
                            })
                            .await?;
                        let actual_enabled =
                            snap.plugins.iter().find(|p| p.id == id).map(|p| p.enabled);
                        let Some(actual) = actual_enabled else {
                            return Err(format!("plugin `{id}` not found after reload").into());
                        };
                        if enable && actual { activate(&snap, Some(id)); }
                        json!({
                            "ok": actual == enable,
                            "id": id,
                            "enabled": actual,
                            "plugins": snap.plugins,
                            "errors": snap.errors,
                        })
                    }
                    "reload" => {
                        let snap = mgr.reload(None).await;
                        activate(&snap, None);
                        json!({
                            "ok": true,
                            "plugins": snap.plugins,
                            "errors": snap.errors,
                        })
                    }
                    other => return Err(format!("unknown action `{other}`").into()),
                };
                Ok(ToolOutput::text(
                    serde_json::to_string_pretty(&payload).unwrap_or_default(),
                ))
            }
        },
    )
    .with_exposure(ToolExposure::Direct)
    .with_default_active(true)
    .with_execution_mode(ToolExecutionMode::Sequential)
    .with_annotations(ToolAnnotations::default())
    .with_read_only_with(|args| args.get("action").and_then(Value::as_str) == Some("list"))
    .with_prompt_snippet("List, validate, enable, disable, or hot-reload Mizar plugins");

    tools_rt
        .register_stable_loadout(def)
        .map_err(|e| format!("register `{PLUGIN_MANAGE_TOOL_NAME}` failed: {e}"))
}
