//! 全局与项目级配置加载：统一存放在 `~/.mizar/` 与 `<workspace>/.mizar/`。
//!
//! 支持的配置文件：
//! - `settings.json`：默认模型、推理强度、工具预设/过滤、codemode 与 tool_search 选项
//! - `models.json`：多提供方路由（复用 `mizar_llm_router::RouterConfig` 格式）
//! - `mcp.json`：MCP Server 配置（由 `mizar-mcp` 从同一目录加载）
//! - `SOUL.md`：独立人格/身份设定，自动注入 `SystemPrompt` 的 `personality` 段落（`order = 20`）

pub mod route;
pub mod settings;

pub use route::*;
pub use settings::*;

use std::path::{Path, PathBuf};

#[cfg(feature = "router")]
use mizar_llm_router::{ProviderRouteConfig, RouterConfig};
#[cfg(feature = "coding")]
use mizar_tools_coding::CodingToolsPreset;
use serde::Deserialize;

use crate::AgentSpineConfig;
#[cfg(feature = "coding")]
use crate::AgentToolsMode;

#[cfg(feature = "router")]
use mizar_tools::config::expand_env_vars;
pub use mizar_tools::config::{CONFIG_DIR_NAME, resolve_global_config_dir};

pub const SOUL_FILE_NAME: &str = "SOUL.md";
pub const DEFAULT_MAX_SOUL_BYTES: usize = 65_536;

pub fn resolve_project_config_dir(workspace: &Path) -> PathBuf {
    workspace.join(CONFIG_DIR_NAME)
}

/// 解析默认持久化 JSONL 会话目录：支持 `MIZAR_SESSIONS_DIR` 环境变量覆盖
/// （设为 `"none"` / `"off"` / `"memory"` 或空串可禁用自动落盘），默认 `~/.mizar/sessions`。
pub fn resolve_default_sessions_dir() -> Option<PathBuf> {
    if let Ok(raw) = std::env::var("MIZAR_SESSIONS_DIR") {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("none")
            || trimmed.eq_ignore_ascii_case("off")
            || trimmed.eq_ignore_ascii_case("memory")
            || trimmed.is_empty()
        {
            return None;
        }
        return Some(PathBuf::from(trimmed));
    }
    resolve_global_config_dir().map(|dir| dir.join("sessions"))
}

#[derive(Debug, Clone, Default)]
pub struct LoadedMizarConfig {
    pub global_dir: Option<PathBuf>,
    pub project_dir: PathBuf,
    /// 是否处于 `--isolated` 隔离模式（跳过个人全局配置、个人 skills、全局指令与全局 MCP）。
    pub isolated: bool,
    pub settings: SettingsConfig,
    /// 设置写回到启动时选定的层，避免打开弹窗和保存之间切换路径。
    pub settings_path: Option<PathBuf>,
    /// 从 `~/.mizar/SOUL.md` 或 `<workspace>/.mizar/SOUL.md` 加载的人格设定（项目级覆盖全局级）。
    pub soul: Option<String>,
    pub soul_path: Option<PathBuf>,
    pub inherited_disabled_plugins: Vec<String>,
    #[cfg(feature = "router")]
    pub router: RouterConfig,
    pub loaded_files: Vec<PathBuf>,
    pub errors: Vec<String>,
}

fn read_soul_file(path: &Path) -> Result<Option<String>, String> {
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("{}: {err}", path.display())),
    };
    if !meta.is_file() {
        return Ok(None);
    }
    if meta.len() > DEFAULT_MAX_SOUL_BYTES as u64 {
        return Err(format!(
            "{}: 文件体积 {} 字节超过上限 {} 字节",
            path.display(),
            meta.len(),
            DEFAULT_MAX_SOUL_BYTES
        ));
    }
    let raw = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if raw.len() > DEFAULT_MAX_SOUL_BYTES {
        return Err(format!(
            "{}: 文件体积 {} 字节超过上限 {} 字节",
            path.display(),
            raw.len(),
            DEFAULT_MAX_SOUL_BYTES
        ));
    }
    let trimmed = raw.strip_prefix('\u{FEFF}').unwrap_or(&raw).trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    Ok(Some(trimmed.to_string()))
}

fn read_json_file<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Option<T>, String> {
    if !path.exists() {
        return Ok(None);
    }
    let raw = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let no_bom = raw.strip_prefix('\u{FEFF}').unwrap_or(&raw);
    let parsed: T = serde_json::from_str(no_bom).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(Some(parsed))
}

#[cfg(feature = "router")]
fn expand_route(mut route: ProviderRouteConfig) -> ProviderRouteConfig {
    route.base_url = route.base_url.map(|url| expand_env_vars(&url));
    for m in &mut route.models {
        m.base_url = m.base_url.take().map(|url| expand_env_vars(&url));
    }
    route
}

pub fn load_mizar_config(workspace: &Path) -> LoadedMizarConfig {
    load_mizar_config_with_global(workspace, resolve_global_config_dir().as_deref())
}

/// 以隔离模式加载配置：完全跳过个人全局目录（`~/.mizar` / `$MIZAR_HOME`），仅加载工作区 `<workspace>/.mizar/`。
pub fn load_mizar_config_isolated(workspace: &Path) -> LoadedMizarConfig {
    let mut cfg = load_mizar_config_with_global(workspace, None);
    cfg.isolated = true;
    cfg
}

pub fn load_mizar_config_with_global(
    workspace: &Path,
    global_dir: Option<&Path>,
) -> LoadedMizarConfig {
    let mut out = LoadedMizarConfig {
        global_dir: global_dir.map(Path::to_path_buf),
        project_dir: resolve_project_config_dir(workspace),
        settings_path: global_dir.map(|dir| dir.join("settings.json")),
        isolated: false,
        ..Default::default()
    };

    let mut dirs_in_order = Vec::new();
    if let Some(g) = global_dir {
        dirs_in_order.push(g.to_path_buf());
    }
    dirs_in_order.push(out.project_dir.clone());

    for dir in dirs_in_order {
        let settings_path = dir.join("settings.json");
        if dir == out.project_dir && (settings_path.exists() || global_dir.is_none()) {
            if global_dir != Some(dir.as_path()) {
                out.inherited_disabled_plugins = out.settings.disabled_plugins.clone();
            }
            out.settings_path = Some(settings_path.clone());
        }
        match read_json_file::<SettingsConfig>(&settings_path) {
            Ok(Some(cfg)) => {
                out.settings.merge_overlay(cfg);
                out.loaded_files.push(settings_path);
            }
            Ok(None) => {}
            Err(err) => out.errors.push(err),
        }

        let soul_path = dir.join(SOUL_FILE_NAME);
        match read_soul_file(&soul_path) {
            Ok(Some(content)) => {
                out.soul = Some(content);
                out.soul_path = Some(soul_path.clone());
                out.loaded_files.push(soul_path);
            }
            Ok(None) => {}
            Err(err) => out.errors.push(err),
        }

        #[cfg(feature = "router")]
        {
            let models_path = dir.join("models.json");
            match read_json_file::<RouterConfig>(&models_path) {
                Ok(Some(router)) => {
                    for (name, route) in router.providers {
                        out.router.providers.insert(name, expand_route(route));
                    }
                    out.loaded_files.push(models_path);
                }
                Ok(None) => {}
                Err(err) => out.errors.push(err),
            }
        }
    }

    out
}

fn apply_opt_clone<T: Clone>(dst: &mut Option<T>, src: &Option<T>) {
    if let Some(v) = src {
        *dst = Some(v.clone());
    }
}

#[cfg(any(feature = "handoff", feature = "session-title", feature = "coding"))]
fn apply_if_some<T>(dst: &mut T, src: Option<T>) {
    if let Some(v) = src {
        *dst = v;
    }
}

impl LoadedMizarConfig {
    #[cfg(feature = "coding")]
    pub(crate) fn apply_jobs(&self, spine: &mut AgentSpineConfig) {
        if let Some(jobs) = &self.settings.jobs
            && let Some(dst) = spine.jobs.as_mut()
        {
            if let Some(enabled) = jobs.enabled {
                dst.enabled = enabled;
            }
            if let Some(mode) = jobs
                .notify
                .as_deref()
                .and_then(mizar_jobs::JobNotificationMode::parse)
            {
                dst.notify = mode;
            }
        }
    }

    pub fn apply_to_spine(&self, spine: &mut AgentSpineConfig) {
        apply_opt_clone(&mut spine.personality, &self.soul);
        apply_opt_clone(&mut spine.personality, &self.settings.personality);
        apply_opt_clone(&mut spine.agent.provider, &self.settings.default_provider);
        apply_opt_clone(&mut spine.agent.model, &self.settings.default_model);
        if let Some(max_steps) = self.settings.max_steps {
            spine.agent.max_steps = (max_steps > 0).then_some(max_steps);
        }
        apply_opt_clone(
            &mut spine.agent.reasoning_effort,
            &self.settings.reasoning_effort,
        );
        apply_opt_clone(&mut spine.include_tools, &self.settings.tools);
        settings::push_unique(
            &mut spine.exclude_tools,
            self.settings.exclude_tools.iter().cloned(),
        );
        if !self.settings.disabled_plugins.is_empty() {
            let mut merged = std::mem::take(&mut spine.disabled_plugins);
            merged.extend(self.settings.disabled_plugins.iter().cloned());
            spine.disabled_plugins = normalize_disabled_plugins(merged);
        }
        apply_opt_clone(&mut spine.sessions_dir, &self.settings.sessions_dir);

        #[cfg(feature = "coding")]
        self.apply_jobs(spine);

        #[cfg(feature = "model-prompts")]
        if let Some(dst) = spine.model_prompts.as_mut() {
            dst.mizar_home = self.global_dir.clone();
            dst.include_default_global = !self.isolated;
        }

        #[cfg(feature = "handoff")]
        if let Some(hf) = &self.settings.handoff
            && let Some(dst) = spine.handoff.as_mut()
        {
            apply_if_some(&mut dst.enabled, hf.enabled);
            apply_if_some(&mut dst.auto_handoff, hf.auto_handoff);
            apply_if_some(&mut dst.default_context_window, hf.default_context_window);
            apply_opt_clone(&mut dst.max_context_tokens, &hf.max_context_tokens);
            apply_if_some(&mut dst.soft_trigger_ratio, hf.soft_trigger_ratio);
            apply_if_some(&mut dst.hard_trigger_ratio, hf.hard_trigger_ratio);
            apply_if_some(&mut dst.supersede_reads, hf.supersede_reads);
            apply_if_some(&mut dst.drop_useless, hf.drop_useless);
            if let Some(mins) = hf.idle_seal_minutes {
                dst.idle_seal_ms = u128::from(mins).saturating_mul(60_000);
            }
            apply_if_some(&mut dst.idle_seal_min_tokens, hf.idle_seal_min_tokens);
        }

        #[cfg(feature = "session-title")]
        if let Some(st) = &self.settings.session_title
            && let Some(dst) = spine.session_title.as_mut()
        {
            apply_if_some(&mut dst.enabled, st.enabled);
            if let Some(model_raw) = &st.model {
                if let Some((provider, model)) = mizar_session_title::parse_model_ref(model_raw) {
                    dst.provider = provider;
                    dst.model = Some(model);
                } else {
                    dst.provider = None;
                    dst.model = None;
                }
            }
            dst.reasoning_effort =
                normalize_session_title_thinking_level(st.thinking_level.as_deref());
        }

        #[cfg(feature = "coding")]
        if let AgentToolsMode::Coding {
            coding,
            tool_search,
            codemode,
            mcp,
            skills,
            instructions,
        } = &mut spine.tools_mode
        {
            mcp.global_config_dir = self.global_dir.clone();
            mcp.skip_global_config = self.isolated;
            coding.managed_bins = !self.isolated;
            skills.include_user_roots = !self.isolated;
            instructions.mizar_home = self.global_dir.clone();
            instructions.include_default_global = !self.isolated;
            if let Some(inst) = &self.settings.instructions {
                apply_if_some(&mut instructions.enabled, inst.enabled);
                apply_if_some(&mut instructions.candidates, inst.candidates.clone());
                apply_if_some(
                    &mut instructions.local_candidates,
                    inst.local_candidates.clone(),
                );
                apply_if_some(
                    &mut instructions.project_root_markers,
                    inst.project_root_markers.clone(),
                );
                apply_if_some(&mut instructions.max_bytes, inst.max_bytes);
                apply_if_some(&mut instructions.max_source_bytes, inst.max_source_bytes);
            }
            if let Some(sk) = &self.settings.skills {
                apply_if_some(&mut skills.enabled, sk.enabled);
                settings::push_unique(
                    &mut skills.custom_skill_dirs,
                    sk.custom_dirs.iter().cloned(),
                );
                apply_opt_clone(&mut skills.bundled_skill_dir, &sk.bundled_dir);
                apply_if_some(
                    &mut skills.catalog_description_max_length,
                    sk.catalog_description_max_length,
                );
            }
            if let Some(preset_str) = &self.settings.tools_preset {
                coding.preset = match preset_str.trim().to_ascii_lowercase().as_str() {
                    "all" => CodingToolsPreset::All,
                    "minimal" | "minimal-coding" => CodingToolsPreset::MinimalCoding,
                    "read-only" | "readonly" => CodingToolsPreset::ReadOnly,
                    _ => coding.preset,
                };
            }
            apply_if_some(
                &mut coding.restrict_to_workspace,
                self.settings.restrict_to_workspace,
            );
            if let Some(cm) = &self.settings.codemode {
                apply_opt_clone(&mut codemode.enabled, &cm.enabled);
                apply_if_some(&mut codemode.only_mode, cm.only_mode);
                apply_if_some(&mut codemode.max_workers, cm.max_workers);
                apply_if_some(&mut codemode.timeout_ms, cm.timeout_ms);
            }
            if let Some(ts) = &self.settings.tool_search {
                apply_if_some(&mut tool_search.auto_enable, ts.auto_enable);
                apply_if_some(&mut tool_search.default_limit, ts.default_limit);
            }
        }
    }
}
