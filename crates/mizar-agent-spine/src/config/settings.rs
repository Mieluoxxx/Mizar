use std::path::{Path, PathBuf};

use mizar_llm::ReasoningEffort;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct CodemodeSettings {
    pub only_mode: Option<bool>,
    pub max_workers: Option<usize>,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct ToolSearchSettings {
    pub auto_enable: Option<bool>,
    pub default_limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct SkillsSettings {
    pub enabled: Option<bool>,
    #[serde(default)]
    pub custom_dirs: Vec<PathBuf>,
    pub bundled_dir: Option<PathBuf>,
    pub catalog_description_max_length: Option<usize>,
    #[serde(default)]
    pub disabled: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct InstructionsSettings {
    pub enabled: Option<bool>,
    pub candidates: Option<Vec<String>>,
    pub local_candidates: Option<Vec<String>>,
    pub project_root_markers: Option<Vec<String>>,
    pub max_bytes: Option<usize>,
    pub max_source_bytes: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct HandoffSettings {
    pub enabled: Option<bool>,
    pub auto_handoff: Option<bool>,
    #[serde(deserialize_with = "deserialize_context_window")]
    pub default_context_window: Option<u64>,
    // An explicit null clears both inherited and legacy caps.
    #[serde(
        default,
        deserialize_with = "deserialize_limit",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_context_tokens: Option<Option<u64>>,
    pub soft_trigger_ratio: Option<f64>,
    pub hard_trigger_ratio: Option<f64>,
    pub supersede_reads: Option<bool>,
    pub drop_useless: Option<bool>,
    pub idle_seal_minutes: Option<u64>,
    pub idle_seal_min_tokens: Option<u64>,
}

impl HandoffSettings {
    pub(super) fn overlay(&mut self, other: Self) {
        overlay_opt(&mut self.enabled, other.enabled);
        overlay_opt(&mut self.auto_handoff, other.auto_handoff);
        overlay_opt(
            &mut self.default_context_window,
            other.default_context_window,
        );
        overlay_opt(&mut self.max_context_tokens, other.max_context_tokens);
        overlay_opt(&mut self.soft_trigger_ratio, other.soft_trigger_ratio);
        overlay_opt(&mut self.hard_trigger_ratio, other.hard_trigger_ratio);
        overlay_opt(&mut self.supersede_reads, other.supersede_reads);
        overlay_opt(&mut self.drop_useless, other.drop_useless);
        overlay_opt(&mut self.idle_seal_minutes, other.idle_seal_minutes);
        overlay_opt(&mut self.idle_seal_min_tokens, other.idle_seal_min_tokens);
    }
}

fn deserialize_context_window<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<u64>, D::Error> {
    Option::<std::num::NonZeroU64>::deserialize(deserializer)
        .map(|v| v.map(std::num::NonZeroU64::get))
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct SessionTitleSettings {
    pub enabled: Option<bool>,
    pub model: Option<String>,
    pub thinking_level: Option<String>,
}

pub fn normalize_session_title_thinking_level(raw: Option<&str>) -> Option<ReasoningEffort> {
    let raw = raw.unwrap_or_default().trim();
    let effort = match raw.to_ascii_lowercase().as_str() {
        "default" => return None,
        "none" | "0" => ReasoningEffort::Off,
        "med" => ReasoningEffort::Medium,
        "x-high" => ReasoningEffort::XHigh,
        _ => ReasoningEffort::parse(raw).unwrap_or(ReasoningEffort::Low),
    };
    Some(effort)
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct UiSettings {
    pub theme: Option<String>,
    pub interaction_mode: Option<String>,
    pub show_thinking: Option<bool>,
    pub verbose_expanded: Option<bool>,
    pub log_level: Option<String>,
    pub side_panel_open: Option<bool>,
    pub mouse_capture: Option<bool>,
    pub approval_mode: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct JobsSettings {
    pub enabled: Option<bool>,
    pub notify: Option<String>,
    // Absence inherits the previous layer; explicit null clears its limit.
    #[serde(
        default,
        deserialize_with = "deserialize_limit",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_consecutive_wakes: Option<Option<usize>>,
    pub inline_output_bytes: Option<usize>,
    pub promote_on_timeout: Option<bool>,
}

fn deserialize_limit<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<Option<T>>, D::Error> {
    Option::<T>::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct HooksSettings {
    pub enabled: Option<bool>,
    pub timeout_ms: Option<u64>,
    pub max_stdout_bytes: Option<usize>,
    pub max_stderr_bytes: Option<usize>,
    pub run_nested_tool_calls: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct PluginComponentFilterSettings {
    pub skills: Option<bool>,
    pub mcp: Option<bool>,
    pub hooks: Option<bool>,
    pub js: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct PluginsSettings {
    pub enabled: Option<bool>,
    pub include_project_plugins: Option<bool>,
    pub include_global_plugins: Option<bool>,
    #[serde(default)]
    pub extra_paths: Vec<PathBuf>,
    #[serde(default)]
    pub disabled_plugins: Vec<String>,
    #[serde(default)]
    pub component_filters: std::collections::BTreeMap<String, PluginComponentFilterSettings>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct SettingsConfig {
    pub default_provider: Option<String>,
    pub default_model: Option<String>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub max_steps: Option<usize>,
    pub personality: Option<String>,
    pub tools_preset: Option<String>,
    pub tools: Option<Vec<String>>,
    #[serde(default)]
    pub exclude_tools: Vec<String>,
    #[serde(default)]
    pub disabled_plugins: Vec<String>,
    pub restrict_to_workspace: Option<bool>,
    pub sessions_dir: Option<PathBuf>,
    pub codemode: Option<CodemodeSettings>,
    pub subagent: Option<mizar_session::delegation::SubagentSettings>,
    pub tool_search: Option<ToolSearchSettings>,
    pub skills: Option<SkillsSettings>,
    pub instructions: Option<InstructionsSettings>,
    pub handoff: Option<HandoffSettings>,
    pub jobs: Option<JobsSettings>,
    pub session_title: Option<SessionTitleSettings>,
    pub hooks: Option<HooksSettings>,
    pub plugins: Option<PluginsSettings>,
    pub ui: Option<UiSettings>,
}

pub fn normalize_disabled_plugins(ids: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = ids
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    out.sort();
    out.dedup();
    out
}

fn overlay_opt<T>(dst: &mut Option<T>, src: Option<T>) {
    if src.is_some() {
        *dst = src;
    }
}

fn overlay_nested<T: Default>(dst: &mut Option<T>, src: Option<T>, merge: impl FnOnce(&mut T, T)) {
    if let Some(other) = src {
        merge(dst.get_or_insert_with(Default::default), other);
    }
}

pub(super) fn push_unique<T: PartialEq>(dst: &mut Vec<T>, src: impl IntoIterator<Item = T>) {
    for item in src {
        if !dst.contains(&item) {
            dst.push(item);
        }
    }
}

fn is_read_only(s: &str) -> bool {
    matches!(
        s.trim().to_ascii_lowercase().as_str(),
        "readonly" | "read-only"
    )
}

// Reload and trust revalidation must accept the same files. Decode the typed
// fields directly from the input so duplicate keys remain errors.
pub(super) fn parse_layer(raw: &str) -> serde_json::Result<(SettingsConfig, serde_json::Value)> {
    Ok((serde_json::from_str(raw)?, serde_json::from_str(raw)?))
}

// Keep migration at the file boundary. The public settings and all writes use
// current names; a legacy option must never override an explicit handoff field.
pub(super) fn read_layer(
    path: &Path,
    warnings: &mut Vec<String>,
    fallback: &mut Option<HandoffSettings>,
) -> Result<Option<SettingsConfig>, String> {
    use serde_json::Value;
    let Some((mut settings, legacy)) = super::read_json_file(path, parse_layer)? else {
        return Ok(None);
    };
    let enabled = legacy.pointer("/codemode/enabled").and_then(Value::as_bool);
    let mut warn = |msg: &str| warnings.push(format!("{}: {msg}", path.display()));

    if let Some(mut old) = legacy["compaction"].as_object().cloned() {
        warn("compaction 已弃用，等价字段按 handoff 的缺省值读取，autoCompact 对应 autoHandoff");
        if old.contains_key("triggerRatio") {
            warn(
                "compaction.triggerRatio 未生效，请分别配置 handoff.softTriggerRatio 和 hardTriggerRatio",
            );
        }
        if old.contains_key("keepRecentTokens") {
            warn("compaction.keepRecentTokens 未生效，分段交接不再按固定 token 数保留尾部");
        }
        old.retain(|key, _| {
            matches!(
                key.as_str(),
                "enabled"
                    | "defaultContextWindow"
                    | "maxContextTokens"
                    | "supersedeReads"
                    | "dropUseless"
                    | "autoCompact"
            )
        });
        if let Some(auto) = old.remove("autoCompact") {
            old.insert("autoHandoff".into(), auto);
        }
        match serde_json::from_value(Value::Object(old)) {
            Ok(layer) => fallback.get_or_insert_default().overlay(layer),
            Err(e) => warn(&format!("无法迁移 compaction，请检查旧配置 ({e})")),
        }
    }
    if legacy.pointer("/ui/showDiagnostics").is_some() {
        warn("ui.showDiagnostics 未生效，请使用 ui.logLevel (hidden / error / warn)");
    }
    let disabled = settings
        .disabled_plugins
        .iter()
        .any(|id| id.trim() == "codemode");
    if disabled || enabled == Some(false) {
        settings
            .disabled_plugins
            .retain(|id| id.trim() != "codemode");
        push_unique(&mut settings.exclude_tools, ["codemode".to_owned()]);
        warn(
            "codemode.enabled=false 或 disabledPlugins 中的 codemode 已按隐藏工具处理，模块仍常驻，请改用 excludeTools: [\"codemode\"]",
        );
    } else if enabled == Some(true) {
        warn("codemode 已常驻，请移除 codemode.enabled");
    }
    Ok(Some(settings))
}

impl SettingsConfig {
    pub(super) fn merge_overlay(&mut self, other: SettingsConfig) {
        overlay_opt(&mut self.default_provider, other.default_provider);
        overlay_opt(&mut self.default_model, other.default_model);
        overlay_opt(&mut self.reasoning_effort, other.reasoning_effort);
        overlay_opt(&mut self.max_steps, other.max_steps);
        overlay_opt(&mut self.personality, other.personality);
        if self.tools_preset.is_none() || other.tools_preset.as_deref().is_some_and(is_read_only) {
            overlay_opt(&mut self.tools_preset, other.tools_preset);
        }
        if self.tools.is_none() {
            self.tools = other.tools;
        }
        push_unique(&mut self.exclude_tools, other.exclude_tools);
        self.disabled_plugins.extend(other.disabled_plugins);
        self.disabled_plugins =
            normalize_disabled_plugins(std::mem::take(&mut self.disabled_plugins));
        if self.restrict_to_workspace != Some(true) {
            overlay_opt(&mut self.restrict_to_workspace, other.restrict_to_workspace);
        }
        overlay_opt(&mut self.sessions_dir, other.sessions_dir);
        overlay_nested(&mut self.codemode, other.codemode, |dst, cm| {
            overlay_opt(&mut dst.only_mode, cm.only_mode);
            overlay_opt(&mut dst.max_workers, cm.max_workers);
            overlay_opt(&mut dst.timeout_ms, cm.timeout_ms);
        });
        overlay_nested(&mut self.tool_search, other.tool_search, |dst, ts| {
            overlay_opt(&mut dst.auto_enable, ts.auto_enable);
            overlay_opt(&mut dst.default_limit, ts.default_limit);
        });
        overlay_nested(&mut self.skills, other.skills, |dst, sk| {
            if dst.enabled != Some(false) {
                overlay_opt(&mut dst.enabled, sk.enabled);
            }
            push_unique(&mut dst.custom_dirs, sk.custom_dirs);
            overlay_opt(&mut dst.bundled_dir, sk.bundled_dir);
            overlay_opt(
                &mut dst.catalog_description_max_length,
                sk.catalog_description_max_length,
            );
            let normalized = sk
                .disabled
                .into_iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            push_unique(&mut dst.disabled, normalized);
        });
        overlay_nested(&mut self.instructions, other.instructions, |dst, inst| {
            if dst.enabled != Some(false) {
                overlay_opt(&mut dst.enabled, inst.enabled);
            }
            overlay_opt(&mut dst.candidates, inst.candidates);
            overlay_opt(&mut dst.local_candidates, inst.local_candidates);
            overlay_opt(&mut dst.project_root_markers, inst.project_root_markers);
            overlay_opt(&mut dst.max_bytes, inst.max_bytes);
            overlay_opt(&mut dst.max_source_bytes, inst.max_source_bytes);
        });
        overlay_nested(&mut self.jobs, other.jobs, |dst, jobs| {
            if dst.enabled != Some(false) {
                overlay_opt(&mut dst.enabled, jobs.enabled);
            }
            overlay_opt(&mut dst.notify, jobs.notify);
            overlay_opt(&mut dst.max_consecutive_wakes, jobs.max_consecutive_wakes);
            overlay_opt(&mut dst.inline_output_bytes, jobs.inline_output_bytes);
            overlay_opt(&mut dst.promote_on_timeout, jobs.promote_on_timeout);
        });
        overlay_nested(&mut self.handoff, other.handoff, HandoffSettings::overlay);
        overlay_nested(&mut self.session_title, other.session_title, |dst, st| {
            overlay_opt(&mut dst.enabled, st.enabled);
            overlay_opt(&mut dst.model, st.model);
            overlay_opt(&mut dst.thinking_level, st.thinking_level);
        });
        overlay_nested(&mut self.hooks, other.hooks, |dst, hk| {
            if dst.enabled != Some(false) {
                overlay_opt(&mut dst.enabled, hk.enabled);
            }
            overlay_opt(&mut dst.timeout_ms, hk.timeout_ms);
            overlay_opt(&mut dst.max_stdout_bytes, hk.max_stdout_bytes);
            overlay_opt(&mut dst.max_stderr_bytes, hk.max_stderr_bytes);
            if dst.run_nested_tool_calls != Some(false) {
                overlay_opt(&mut dst.run_nested_tool_calls, hk.run_nested_tool_calls);
            }
        });
        overlay_nested(&mut self.plugins, other.plugins, |dst, pl| {
            if dst.enabled != Some(false) {
                overlay_opt(&mut dst.enabled, pl.enabled);
            }
            if dst.include_project_plugins != Some(false) {
                overlay_opt(&mut dst.include_project_plugins, pl.include_project_plugins);
            }
            if dst.include_global_plugins != Some(false) {
                overlay_opt(&mut dst.include_global_plugins, pl.include_global_plugins);
            }
            push_unique(&mut dst.extra_paths, pl.extra_paths);
            dst.disabled_plugins.extend(pl.disabled_plugins);
            dst.disabled_plugins =
                normalize_disabled_plugins(std::mem::take(&mut dst.disabled_plugins));
            for (id, incoming) in pl.component_filters {
                let entry = dst.component_filters.entry(id).or_default();
                if entry.skills != Some(false) {
                    overlay_opt(&mut entry.skills, incoming.skills);
                }
                if entry.mcp != Some(false) {
                    overlay_opt(&mut entry.mcp, incoming.mcp);
                }
                if entry.hooks != Some(false) {
                    overlay_opt(&mut entry.hooks, incoming.hooks);
                }
                if entry.js != Some(false) {
                    overlay_opt(&mut entry.js, incoming.js);
                }
            }
        });
        overlay_nested(&mut self.ui, other.ui, |dst, ui| {
            overlay_opt(&mut dst.theme, ui.theme);
            overlay_opt(&mut dst.interaction_mode, ui.interaction_mode);
            overlay_opt(&mut dst.show_thinking, ui.show_thinking);
            overlay_opt(&mut dst.verbose_expanded, ui.verbose_expanded);
            overlay_opt(&mut dst.log_level, ui.log_level);
            overlay_opt(&mut dst.side_panel_open, ui.side_panel_open);
            overlay_opt(&mut dst.mouse_capture, ui.mouse_capture);
            if !dst
                .approval_mode
                .as_deref()
                .is_some_and(|s| s.trim().eq_ignore_ascii_case("ask"))
            {
                overlay_opt(&mut dst.approval_mode, ui.approval_mode);
            }
        });
    }
}

pub fn patch_settings_file(
    path: &Path,
    patch: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>) -> Result<(), String>,
) -> Result<(), String> {
    let mut root_map = if path.exists() {
        let raw = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let no_bom = raw.strip_prefix('\u{FEFF}').unwrap_or(&raw);
        if no_bom.trim().is_empty() {
            serde_json::Map::new()
        } else {
            let val: serde_json::Value =
                serde_json::from_str(no_bom).map_err(|e| format!("{}: {e}", path.display()))?;
            match val {
                serde_json::Value::Object(m) => m,
                _ => {
                    return Err(format!(
                        "{}: settings.json 顶层必须为 JSON 对象",
                        path.display()
                    ));
                }
            }
        }
    } else {
        serde_json::Map::new()
    };

    patch(&mut root_map)?;

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let mut rendered = serde_json::to_string_pretty(&serde_json::Value::Object(root_map))
        .map_err(|e| e.to_string())?;
    rendered.push('\n');

    let tmp_path = path.with_extension(format!("json.tmp.{}", std::process::id()));
    std::fs::write(&tmp_path, rendered.as_bytes())
        .map_err(|e| format!("{}: {e}", tmp_path.display()))?;
    std::fs::rename(&tmp_path, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp_path);
        format!("{}: {e}", path.display())
    })?;
    Ok(())
}

pub fn persist_string_list_toggle(
    path: &Path,
    section: Option<&str>,
    field: &str,
    id: &str,
    enabled: bool,
) -> Result<(), String> {
    patch_settings_file(path, |root| {
        let target = if let Some(section_name) = section {
            let entry = root
                .entry(section_name.to_owned())
                .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
            entry
                .as_object_mut()
                .ok_or_else(|| format!("{section_name}: expected JSON object"))?
        } else {
            root
        };
        let mut ids = target
            .remove(field)
            .map(serde_json::from_value::<Vec<String>>)
            .transpose()
            .map_err(|e| format!("{field}: {e}"))?
            .unwrap_or_default();
        ids.retain(|s| s.trim() != id);
        if !enabled {
            ids.push(id.to_owned());
        }
        let normalized = normalize_disabled_plugins(ids);
        if !normalized.is_empty() || section.is_none() {
            target.insert(field.into(), serde_json::json!(normalized));
        }
        Ok(())
    })
}

pub fn persist_plugin_toggle(path: &Path, id: &str, enabled: bool) -> Result<(), String> {
    persist_string_list_toggle(path, None, "disabledPlugins", id, enabled)
}
