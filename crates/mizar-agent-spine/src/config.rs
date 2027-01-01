pub mod route;
pub mod settings;

pub use route::*;
pub use settings::*;

use std::path::{Path, PathBuf};
#[cfg(feature = "plugins")]
use std::sync::{Arc, RwLock};

#[cfg(feature = "router")]
use mizar_llm_router::{ProviderRouteConfig, RouterConfig};
#[cfg(feature = "coding")]
use mizar_tools_coding::CodingToolsPreset;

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
    pub global_instructions: InstructionsSettings,
    pub project_dir: PathBuf,
    pub isolated: bool,
    pub settings: SettingsConfig,
    pub project_plugins_extra_paths: Vec<PathBuf>,
    pub settings_path: Option<PathBuf>,
    pub soul: Option<String>,
    pub soul_path: Option<PathBuf>,
    pub inherited_disabled_plugins: Vec<String>,
    pub inherited_disabled_skills: Vec<String>,
    pub inherited_disabled_agent_plugins: Vec<String>,
    #[cfg(feature = "router")]
    pub router: RouterConfig,
    pub loaded_files: Vec<PathBuf>,
    pub settings_errors: Vec<String>,
    pub settings_warnings: Vec<String>,
    #[cfg(feature = "router")]
    pub models_errors: Vec<String>,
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

fn read_json_file<T>(
    path: &Path,
    parse: impl FnOnce(&str) -> serde_json::Result<T>,
) -> Result<Option<T>, String> {
    if !path.exists() {
        return Ok(None);
    }
    let raw = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let no_bom = raw.strip_prefix('\u{FEFF}').unwrap_or(&raw);
    let parsed = parse(no_bom).map_err(|e| format!("{}: {e}", path.display()))?;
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

#[cfg(feature = "router")]
impl LoadedMizarConfig {
    pub fn subagent_settings(&self) -> mizar_session::delegation::SubagentSettings {
        let mut settings = self.settings.subagent.clone().unwrap_or_default();
        settings.workspace_root = self.global_dir.as_ref().map(|d| d.join("workspaces"));
        settings
    }

    /// Read just the model layers, keeping the host's effective defaults.
    pub fn load_models(
        workspace: &Path,
        global_dir: Option<&Path>,
        default_provider: Option<String>,
        default_model: Option<String>,
    ) -> Self {
        let mut out = Self {
            global_dir: global_dir.map(Path::to_path_buf),
            ..Self::default()
        };
        out.settings.default_provider = default_provider;
        out.settings.default_model = default_model;
        if let Some(dir) = global_dir {
            out.load_models_layer(dir);
        }
        let project_dir = resolve_project_config_dir(workspace);
        out.load_models_layer(&project_dir);
        out.project_dir = project_dir;
        out
    }

    fn load_models_layer(&mut self, dir: &Path) {
        let path = dir.join("models.json");
        match read_json_file(&path, |raw| serde_json::from_str::<RouterConfig>(raw)) {
            Ok(Some(router)) => {
                for (name, route) in router.providers {
                    self.router.providers.insert(name, expand_route(route));
                }
                self.loaded_files.push(path);
            }
            Ok(None) => {}
            Err(err) => {
                self.models_errors.push(err.clone());
                self.errors.push(err);
            }
        }
    }
}

pub fn load_mizar_config(workspace: &Path) -> LoadedMizarConfig {
    load_mizar_config_with_global(workspace, resolve_global_config_dir().as_deref())
}

pub fn load_mizar_config_isolated(workspace: &Path) -> LoadedMizarConfig {
    let mut cfg = load_mizar_config_with_global(workspace, None);
    cfg.isolated = true;
    cfg
}

pub fn load_mizar_config_with_global(
    workspace: &Path,
    global_dir: Option<&Path>,
) -> LoadedMizarConfig {
    load_config_layers(workspace, global_dir, false)
}

#[cfg(feature = "plugins")]
/// Shared by the host's MCP instances and trust queries, including across remounts.
#[derive(Clone, Debug, Default)]
pub struct WorkspaceTrustFiles {
    active_paths: Arc<RwLock<Vec<PathBuf>>>,
}

#[cfg(feature = "plugins")]
impl WorkspaceTrustFiles {
    pub fn set_project_paths(&self, paths: &[PathBuf]) {
        *self.active_paths.write().unwrap() = paths.to_vec();
    }

    pub fn collect(&self, workspace: &Path) -> Vec<PathBuf> {
        // Use the same typed parser as reload. A malformed value in another
        // field must not silently turn the active plugin list into an empty one.
        let settings = resolve_project_config_dir(workspace).join("settings.json");
        let paths = match read_json_file(&settings, settings::parse_layer) {
            Ok(config) => config
                .and_then(|(cfg, _)| cfg.plugins)
                .map(|plugins| {
                    plugins
                        .extra_paths
                        .into_iter()
                        .map(|path| workspace.join(path))
                        .collect()
                })
                .unwrap_or_default(),
            Err(_) => self.active_paths.read().unwrap().clone(),
        };
        mizar_plugins::manifest::collect_workspace_trust_files_with_extra_paths(workspace, paths)
    }

    pub fn provider(&self) -> mizar_mcp::TrustFilesCallback {
        let files = self.clone();
        mizar_mcp::TrustFilesCallback::new(move |workspace| files.collect(workspace))
    }
}

#[cfg(feature = "plugins")]
pub fn load_plugins_config(workspace: &Path) -> Result<mizar_plugins::PluginsConfig, String> {
    let loaded = load_config_layers(workspace, resolve_global_config_dir().as_deref(), true);
    if !loaded.errors.is_empty() {
        return Err(loaded.errors.join("\n"));
    }
    Ok(loaded.plugins_config(workspace))
}

fn load_config_layers(
    workspace: &Path,
    global_dir: Option<&Path>,
    settings_only: bool,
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

    let mut legacy_handoff = None;
    for dir in dirs_in_order {
        let settings_path = dir.join("settings.json");
        if dir == out.project_dir {
            if settings_path.exists() || global_dir.is_none() {
                out.settings_path = Some(settings_path.clone());
            }
            if global_dir != Some(dir.as_path()) {
                out.inherited_disabled_plugins = out.settings.disabled_plugins.clone();
                out.inherited_disabled_skills = out
                    .settings
                    .skills
                    .as_ref()
                    .map(|s| {
                        s.disabled
                            .iter()
                            .map(|n| n.trim().to_string())
                            .filter(|n| !n.is_empty())
                            .collect()
                    })
                    .unwrap_or_default();
                out.inherited_disabled_agent_plugins = out
                    .settings
                    .plugins
                    .as_ref()
                    .map(|p| p.disabled_plugins.clone())
                    .unwrap_or_default();
            }
        }
        match settings::read_layer(
            &settings_path,
            &mut out.settings_warnings,
            &mut legacy_handoff,
        ) {
            Ok(Some(mut cfg)) => {
                // Project overrides must not expand the file search beyond the user's project root.
                if global_dir == Some(dir.as_path()) {
                    out.global_instructions = cfg.instructions.clone().unwrap_or_default();
                    out.settings.subagent = cfg.subagent.take();
                } else if cfg.subagent.take().is_some() {
                    out.settings_warnings.push(
                        "Subagent permissions are only accepted in global settings.json".into(),
                    );
                }
                // Keep workspace input out of the host-trusted configured paths.
                if let Some(pl) = cfg.plugins.as_mut() {
                    if dir == out.project_dir {
                        out.project_plugins_extra_paths = pl
                            .extra_paths
                            .drain(..)
                            .map(|p| workspace.join(p))
                            .collect();
                    } else {
                        for path in &mut pl.extra_paths {
                            *path = dir.join(&*path);
                        }
                    }
                }
                out.settings.merge_overlay(cfg);
                out.loaded_files.push(settings_path);
            }
            Ok(None) => {}
            Err(err) => {
                // An invalid global file might have contained a read-only delegation ceiling.
                if global_dir == Some(dir.as_path()) {
                    out.settings.subagent = Some(mizar_session::delegation::SubagentSettings {
                        max_mode: mizar_session::delegation::SubagentMode::ReadOnly,
                        ..Default::default()
                    });
                }
                out.settings_errors.push(err.clone());
                out.errors.push(err);
            }
        }

        if settings_only {
            continue;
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
        out.load_models_layer(&dir);
    }

    if let Some(mut fallback) = legacy_handoff {
        if let Some(current) = out.settings.handoff.take() {
            fallback.overlay(current);
        }
        out.settings.handoff = Some(fallback);
    }
    out
}

fn apply_opt_clone<T: Clone>(dst: &mut Option<T>, src: &Option<T>) {
    if let Some(v) = src {
        *dst = Some(v.clone());
    }
}

#[cfg(any(
    feature = "handoff",
    feature = "session-title",
    feature = "coding",
    feature = "hooks"
))]
fn apply_if_some<T>(dst: &mut T, src: Option<T>) {
    if let Some(v) = src {
        *dst = v;
    }
}

#[cfg(feature = "coding")]
impl JobsSettings {
    pub fn apply_to(&self, dst: &mut mizar_jobs::JobsConfig) {
        apply_if_some(&mut dst.enabled, self.enabled);
        apply_if_some(
            &mut dst.notify,
            self.notify
                .as_deref()
                .and_then(mizar_jobs::JobNotificationMode::parse),
        );
        apply_if_some(&mut dst.promote_on_timeout, self.promote_on_timeout);
        apply_if_some(&mut dst.max_consecutive_wakes, self.max_consecutive_wakes);
        apply_if_some(&mut dst.inline_output_bytes, self.inline_output_bytes);
    }
}

impl LoadedMizarConfig {
    #[cfg(feature = "coding")]
    pub(crate) fn apply_jobs(&self, spine: &mut AgentSpineConfig) {
        if let Some(jobs) = &self.settings.jobs
            && let Some(dst) = spine.jobs.as_mut()
        {
            jobs.apply_to(dst);
        }
    }

    #[cfg(feature = "coding")]
    pub fn apply_skills_config(&self, skills: &mut mizar_skills::SkillsConfig) {
        skills.include_user_roots = !self.isolated;
        skills.mizar_home = self.global_dir.clone();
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
            settings::push_unique(&mut skills.disabled, sk.disabled.iter().cloned());
        }
    }

    #[cfg(feature = "coding")]
    pub fn apply_instructions_config(
        &self,
        instructions: &mut mizar_instructions::InstructionsConfig,
    ) {
        instructions.mizar_home = self.global_dir.clone();
        instructions.include_default_global = !self.isolated;
        apply_if_some(
            &mut instructions.global_candidates,
            self.global_instructions.candidates.clone(),
        );
        apply_if_some(
            &mut instructions.project_root_markers,
            self.global_instructions.project_root_markers.clone(),
        );
        if let Some(inst) = &self.settings.instructions {
            apply_if_some(&mut instructions.enabled, inst.enabled);
            apply_if_some(&mut instructions.candidates, inst.candidates.clone());
            apply_if_some(
                &mut instructions.local_candidates,
                inst.local_candidates.clone(),
            );
            instructions.project_root_markers_override = inst
                .project_root_markers
                .as_ref()
                .filter(|markers| **markers != instructions.project_root_markers)
                .cloned();
            apply_if_some(&mut instructions.max_bytes, inst.max_bytes);
            apply_if_some(&mut instructions.max_source_bytes, inst.max_source_bytes);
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
            apply_if_some(&mut dst.max_context_tokens, hf.max_context_tokens);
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
            #[cfg(feature = "plugins")]
            {
                mcp.trust_files_provider = Some(mizar_mcp::TrustFilesCallback::new(
                    crate::collect_workspace_trust_files,
                ));
            }
            coding.managed_bins = !self.isolated;
            self.apply_skills_config(skills);
            self.apply_instructions_config(instructions);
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
                apply_if_some(&mut codemode.only_mode, cm.only_mode);
                apply_if_some(&mut codemode.max_workers, cm.max_workers);
                apply_if_some(&mut codemode.timeout_ms, cm.timeout_ms);
            }
            if let Some(ts) = &self.settings.tool_search {
                apply_if_some(&mut tool_search.auto_enable, ts.auto_enable);
                apply_if_some(&mut tool_search.default_limit, ts.default_limit);
            }
        }

        #[cfg(feature = "hooks")]
        if let Some(hk) = &self.settings.hooks
            && let Some(dst) = spine.hooks.as_mut()
        {
            apply_if_some(&mut dst.enabled, hk.enabled);
            apply_if_some(&mut dst.timeout_ms, hk.timeout_ms);
            apply_if_some(&mut dst.max_stdout_bytes, hk.max_stdout_bytes);
            apply_if_some(&mut dst.max_stderr_bytes, hk.max_stderr_bytes);
            apply_if_some(&mut dst.run_nested_tool_calls, hk.run_nested_tool_calls);
        }

        #[cfg(feature = "plugins")]
        if let Some(dst) = spine.plugins.as_mut() {
            self.apply_plugins_config(dst, &spine.workspace);
        }
    }

    #[cfg(feature = "plugins")]
    pub fn plugins_config(&self, workspace: &Path) -> mizar_plugins::PluginsConfig {
        self.plugins_config_for_target(workspace, self.settings_path.as_deref())
    }

    #[cfg(feature = "plugins")]
    pub fn plugins_config_for_target(
        &self,
        workspace: &Path,
        settings_path: Option<&Path>,
    ) -> mizar_plugins::PluginsConfig {
        let mut config = mizar_plugins::PluginsConfig {
            enabled: true,
            include_project_plugins: true,
            ..Default::default()
        };
        self.apply_plugins_config_for_target(&mut config, workspace, settings_path);
        config
    }

    #[cfg(feature = "plugins")]
    pub(crate) fn apply_plugins_config(
        &self,
        dst: &mut mizar_plugins::PluginsConfig,
        workspace: &Path,
    ) {
        self.apply_plugins_config_for_target(dst, workspace, self.settings_path.as_deref());
    }

    #[cfg(feature = "plugins")]
    fn apply_plugins_config_for_target(
        &self,
        dst: &mut mizar_plugins::PluginsConfig,
        workspace: &Path,
        settings_path: Option<&Path>,
    ) {
        dst.workspace = workspace.to_owned();
        dst.settings_path = settings_path.map(Path::to_path_buf);
        let writing_global = self
            .global_dir
            .as_ref()
            .is_some_and(|g| settings_path == Some(g.join("settings.json").as_path()));
        if writing_global {
            dst.inherited_disabled_plugins.clear();
        } else {
            dst.inherited_disabled_plugins = self.inherited_disabled_agent_plugins.clone();
        }
        dst.global_plugins_dir = self.global_dir.as_ref().map(|d| d.join("plugins"));
        dst.include_global_plugins = !self.isolated;
        dst.project_extra_paths
            .clone_from(&self.project_plugins_extra_paths);
        let files = WorkspaceTrustFiles::default();
        files.set_project_paths(&dst.project_extra_paths);
        dst.trust_files_provider = Some(files.provider());
        if let Some(pl) = &self.settings.plugins {
            apply_if_some(&mut dst.enabled, pl.enabled);
            apply_if_some(&mut dst.include_project_plugins, pl.include_project_plugins);
            apply_if_some(&mut dst.include_global_plugins, pl.include_global_plugins);
            settings::push_unique(&mut dst.extra_paths, pl.extra_paths.iter().cloned());
            settings::push_unique(
                &mut dst.disabled_plugins,
                pl.disabled_plugins.iter().cloned(),
            );
            for (id, filter) in &pl.component_filters {
                let entry = dst.component_filters.entry(id.clone()).or_default();
                apply_opt_clone(&mut entry.skills, &filter.skills);
                apply_opt_clone(&mut entry.mcp, &filter.mcp);
                apply_opt_clone(&mut entry.hooks, &filter.hooks);
                apply_opt_clone(&mut entry.js, &filter.js);
            }
        }
        dst.include_global_plugins &= !self.isolated;
    }
}
