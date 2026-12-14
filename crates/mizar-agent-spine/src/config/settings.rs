//! 全局与项目级 `settings.json` 配置模型、规范化辅助函数与原子增量写回。

use std::path::{Path, PathBuf};

use mizar_llm::ReasoningEffort;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct CodemodeSettings {
    pub enabled: Option<bool>,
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
    pub max_context_tokens: Option<u64>,
    pub soft_trigger_ratio: Option<f64>,
    pub hard_trigger_ratio: Option<f64>,
    pub supersede_reads: Option<bool>,
    pub drop_useless: Option<bool>,
    pub idle_seal_minutes: Option<u64>,
    pub idle_seal_min_tokens: Option<u64>,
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

/// 将 `sessionTitle.thinkingLevel` 字符串规范化为 `ReasoningEffort`（缺省或无法识别时回退为 `Low`）。
pub fn normalize_session_title_thinking_level(raw: Option<&str>) -> ReasoningEffort {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return ReasoningEffort::Low;
    };
    match s.to_ascii_lowercase().as_str() {
        "off" | "none" | "0" => ReasoningEffort::Off,
        "minimal" | "min" => ReasoningEffort::Minimal,
        "low" => ReasoningEffort::Low,
        "medium" | "med" => ReasoningEffort::Medium,
        "high" => ReasoningEffort::High,
        "xhigh" | "x-high" => ReasoningEffort::XHigh,
        "max" => ReasoningEffort::Max,
        _ => ReasoningEffort::Low,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct UiSettings {
    pub theme: Option<String>,
    pub show_thinking: Option<bool>,
    pub verbose_expanded: Option<bool>,
    pub show_diagnostics: Option<bool>,
    pub side_panel_open: Option<bool>,
    pub mouse_capture: Option<bool>,
    pub approval_mode: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct JobsSettings {
    pub enabled: Option<bool>,
    pub notify: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct SettingsConfig {
    pub default_provider: Option<String>,
    pub default_model: Option<String>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub max_steps: Option<usize>,
    pub personality: Option<String>,
    /// `"all"` | `"minimal"` | `"read-only"`
    pub tools_preset: Option<String>,
    pub tools: Option<Vec<String>>,
    #[serde(default)]
    pub exclude_tools: Vec<String>,
    /// 声明式屏蔽的内置可选 Cordis 模块 ID 列表（受保护核心模块不可禁用）。
    #[serde(default)]
    pub disabled_plugins: Vec<String>,
    pub restrict_to_workspace: Option<bool>,
    pub sessions_dir: Option<PathBuf>,
    pub codemode: Option<CodemodeSettings>,
    pub tool_search: Option<ToolSearchSettings>,
    pub skills: Option<SkillsSettings>,
    pub instructions: Option<InstructionsSettings>,
    pub handoff: Option<HandoffSettings>,
    pub jobs: Option<JobsSettings>,
    pub session_title: Option<SessionTitleSettings>,
    pub ui: Option<UiSettings>,
}

/// 规范化插件 ID 列表：裁剪空白、过滤空串、排序并去重。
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

impl SettingsConfig {
    pub(super) fn merge_overlay(&mut self, other: SettingsConfig) {
        overlay_opt(&mut self.default_provider, other.default_provider);
        overlay_opt(&mut self.default_model, other.default_model);
        overlay_opt(&mut self.reasoning_effort, other.reasoning_effort);
        overlay_opt(&mut self.max_steps, other.max_steps);
        overlay_opt(&mut self.personality, other.personality);
        // 项目层不能放宽上层的工具限制；黑名单与禁用模块始终做并集。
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
            if dst.enabled != Some(false) {
                overlay_opt(&mut dst.enabled, cm.enabled);
            }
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
        });
        overlay_nested(&mut self.handoff, other.handoff, |dst, hf| {
            overlay_opt(&mut dst.enabled, hf.enabled);
            overlay_opt(&mut dst.auto_handoff, hf.auto_handoff);
            overlay_opt(&mut dst.default_context_window, hf.default_context_window);
            overlay_opt(&mut dst.max_context_tokens, hf.max_context_tokens);
            overlay_opt(&mut dst.soft_trigger_ratio, hf.soft_trigger_ratio);
            overlay_opt(&mut dst.hard_trigger_ratio, hf.hard_trigger_ratio);
            overlay_opt(&mut dst.supersede_reads, hf.supersede_reads);
            overlay_opt(&mut dst.drop_useless, hf.drop_useless);
            overlay_opt(&mut dst.idle_seal_minutes, hf.idle_seal_minutes);
            overlay_opt(&mut dst.idle_seal_min_tokens, hf.idle_seal_min_tokens);
        });
        overlay_nested(&mut self.session_title, other.session_title, |dst, st| {
            overlay_opt(&mut dst.enabled, st.enabled);
            overlay_opt(&mut dst.model, st.model);
            overlay_opt(&mut dst.thinking_level, st.thinking_level);
        });
        overlay_nested(&mut self.ui, other.ui, |dst, ui| {
            overlay_opt(&mut dst.theme, ui.theme);
            overlay_opt(&mut dst.show_thinking, ui.show_thinking);
            overlay_opt(&mut dst.verbose_expanded, ui.verbose_expanded);
            overlay_opt(&mut dst.show_diagnostics, ui.show_diagnostics);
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

/// 原子化增量修补 `settings.json`：仅更新调用方修改的键，完好保留其他手写字段。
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

/// 只修改本层的目标 ID，不把项目与全局合并后的运行时快照写回磁盘。
pub fn persist_plugin_toggle(path: &Path, id: &str, enabled: bool) -> Result<(), String> {
    patch_settings_file(path, |root| {
        let mut ids = root
            .remove("disabledPlugins")
            .map(serde_json::from_value::<Vec<String>>)
            .transpose()
            .map_err(|e| format!("disabledPlugins: {e}"))?
            .unwrap_or_default();
        ids.retain(|s| s.trim() != id);
        if !enabled {
            ids.push(id.to_owned());
        }
        root.insert(
            "disabledPlugins".into(),
            serde_json::json!(normalize_disabled_plugins(ids)),
        );
        Ok(())
    })
}
