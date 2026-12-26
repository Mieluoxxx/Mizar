use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use mizar_agent_loop::AgentLoopContextExt;
use mizar_agent_spine::host::{ResolvedToolSettings, approval_requested, resolve_tool_settings};
use mizar_agent_spine::{
    EnvLlmOverride, HandoffConfig, HandoffContextExt, LoadedMizarConfig, ModelPromptsContextExt,
    ResolvedLlmRouter, SessionTitleConfig, SpinePluginsContextExt, UiSettings,
    load_mizar_config_isolated, load_mizar_config_with_global, normalize_disabled_plugins,
    normalize_session_title_thinking_level,
};
use mizar_client::events::LoopClientMsg;
use mizar_client_core::{HostExtensionFlags, InteractionMode, ui_format, ui_text};
use mizar_codemode::{CodemodeConfig, CodemodeRuntime, SERVICE_CODEMODE};
use mizar_instructions::{AgentInstructions, InstructionsConfig};
use mizar_jobs::JobsConfig;
use mizar_llm::LlmContextExt;
use mizar_llm_router::LlmRouter;
use mizar_mcp::{McpConnectionState, McpManager};
use mizar_session_title::{SessionTitleContextExt, parse_model_ref};
use mizar_skills::{DEFAULT_CATALOG_DESCRIPTION_MAX_LENGTH, SkillProviderSettings, SkillRegistry};
use mizar_system_prompt::SystemPromptContextExt;
use mizar_tool_search::{SERVICE_TOOL_SEARCH, ToolSearchConfig, ToolSearchRuntime};
use mizar_tools::ToolsContextExt;
use mizar_tui_ui::TuiFeatures;
use mizar_tui_ui::app::{ApprovalMode, NoticeLevel, UiEvent};
use mizar_tui_ui::terminal::is_linux_console;
use mizar_tui_ui::theme::ThemePreset;

use super::{ActionCtx, populate_tools_and_mcps, request_panel_refresh};

pub(super) enum ModelRefresh {
    Unchanged,
    Applied,
    Deferred,
}

async fn reconcile_modules(
    plugins: &mizar_agent_spine::SpinePlugins,
    disabled: &[String],
    want: bool,
    module_changed: &mut HashSet<String>,
    summary: &mut Vec<String>,
    warnings: &mut Vec<String>,
) {
    for module in plugins.optional_modules() {
        if module.enabled == want || disabled.contains(&module.id) == want {
            continue;
        }
        match plugins.set_enabled(&module.id, want).await {
            Ok(true) => {
                module_changed.insert(module.id.clone());
                let state = if want {
                    ui_text("启用", "enabled")
                } else {
                    ui_text("禁用", "disabled")
                };
                summary.push(ui_format!(
                    "模块 {} {state}",
                    "Module {} {state}",
                    module.id
                ));
            }
            Ok(false) => {}
            Err(err) => warnings.push(ui_format!(
                "切换模块 {} 失败：{err}",
                "Could not toggle module {}: {err}",
                module.id
            )),
        }
    }
}

impl ActionCtx<'_> {
    pub(in crate::runner) fn model_refresh_blocked(&self) -> bool {
        // UserPromptSubmit runs after the agent claims the session but before TurnStart.
        self.app.is_running_activity()
            || self
                .ctx
                .agent_loop()
                .is_ok_and(|agent| agent.is_busy(&self.active_session.id))
    }

    pub(super) async fn reload_runtime(&mut self) {
        if self.model_refresh_blocked() {
            let msg = ui_text(
                "当前有任务正在执行，请等待完成后再刷新",
                "Wait for the active task to finish before reloading",
            );
            self.app.push_notice(NoticeLevel::Warn, msg);
            self.app.set_flash(msg);
            return;
        }

        let loaded = if self.config.isolated {
            load_mizar_config_isolated(&self.config.workspace)
        } else {
            load_mizar_config_with_global(&self.config.workspace, self.config.global_dir.as_deref())
        };
        let mut errors = loaded.errors.clone();
        errors.extend(loaded.settings_warnings.iter().cloned());
        let mut summary = Vec::new();
        let mut module_changed = HashSet::new();

        let settings_valid = loaded.settings_errors.is_empty();
        if !settings_valid {
            summary.push(
                ui_text(
                    "配置：解析失败，保留当前设置",
                    "config: parse failed, kept current",
                )
                .to_string(),
            );
            summary.push(ui_text("人格：保持不变", "personality: kept current").to_string());
        } else {
            // Update before any module can remount or reconnect with the new settings.
            self.config
                .trust_files
                .set_project_paths(&loaded.project_plugins_extra_paths);
            self.apply_settings_reload(&loaded, &mut summary, &mut errors, &mut module_changed)
                .await;
            self.apply_personality_reload(&loaded);
            summary.push(ui_text("设置与人格", "settings and personality").to_string());
        }

        self.apply_router_reload(&loaded, &mut summary, &mut errors);
        self.apply_skills_reload(&mut summary);
        self.apply_instructions_reload(&loaded, settings_valid, &mut summary, &mut errors);
        self.apply_model_prompts_reload(&module_changed, &mut summary, &mut errors);
        self.apply_mcp_reload(&module_changed, &mut summary, &mut errors);
        self.apply_hooks_and_plugins_reload(&loaded, settings_valid, &mut summary, &mut errors)
            .await;

        self.app.revisions.bump_welcome();
        let items =
            crate::runner::build_settings_entries_async(self.ctx, self.app, &self.config.workspace)
                .await;
        self.app.overlay.refresh_settings(items);
        if self.app.features.side_panel {
            populate_tools_and_mcps(self.ctx, self.app);
            request_panel_refresh(self.app);
        }

        let detail = summary.join(ui_text("、", ", "));
        let headline = ui_format!("已刷新：{detail}", "Reloaded: {detail}");
        self.app.set_flash(format!("✓ {headline}"));
        let mut notice = format!("✓ {headline}");
        for error in &errors {
            notice.push_str(&format!("\n⚠ {error}"));
        }
        let level = if errors.is_empty() {
            NoticeLevel::Info
        } else {
            NoticeLevel::Warn
        };
        self.app.push_notice(level, notice);
    }

    async fn apply_settings_reload(
        &mut self,
        loaded: &LoadedMizarConfig,
        summary: &mut Vec<String>,
        warnings: &mut Vec<String>,
        module_changed: &mut HashSet<String>,
    ) {
        let settings = &loaded.settings;
        let opts = self.config.host_options.clone();
        let resolved = resolve_tool_settings(loaded, &opts);

        let mut desired = self.config.host_disabled_plugins.clone();
        desired.extend(settings.disabled_plugins.iter().cloned());
        if resolved.read_only {
            desired.push("local-bash".to_string());
            if opts.only_mcp.is_empty() {
                desired.push("mcp".to_string());
            }
        }
        if approval_requested(&opts, settings.ui.as_ref()) {
            desired.retain(|id| id != "approval-gate");
        }
        let desired = normalize_disabled_plugins(desired);
        // set_enabled mounts a copy of the stored spec, even after a reload while disabled.
        let skills = settings.skills.clone().unwrap_or_default();
        let max_len = skills
            .catalog_description_max_length
            .unwrap_or(DEFAULT_CATALOG_DESCRIPTION_MAX_LENGTH);
        if let Some(registry) = self.ctx.get::<SkillRegistry>("skills") {
            registry.apply_provider_settings(&SkillProviderSettings {
                custom_skill_dirs: skills.custom_dirs.clone(),
                bundled_skill_dir: skills.bundled_dir.clone(),
            });
            registry.set_catalog_description_max_length(max_len);
            registry.set_disabled_skills(skills.disabled.clone());
        }
        if let Ok(plugins) = self.ctx.spine_plugins() {
            // Release tool names owned by outgoing plugins before changing the coding preset.
            reconcile_modules(&plugins, &desired, false, module_changed, summary, warnings).await;
            let mut hk_cfg = mizar_agent_spine::HooksConfig::default();
            if let Some(hk) = &loaded.settings.hooks {
                if let Some(v) = hk.enabled {
                    hk_cfg.enabled = v;
                }
                if let Some(v) = hk.timeout_ms {
                    hk_cfg.timeout_ms = v;
                }
                if let Some(v) = hk.max_stdout_bytes {
                    hk_cfg.max_stdout_bytes = v;
                }
                if let Some(v) = hk.max_stderr_bytes {
                    hk_cfg.max_stderr_bytes = v;
                }
                if let Some(v) = hk.run_nested_tool_calls {
                    hk_cfg.run_nested_tool_calls = v;
                }
            }
            plugins.update_hooks_config(hk_cfg).await;
            let restrict = settings.restrict_to_workspace.unwrap_or(false);
            match plugins
                .update_coding_config(resolved.preset, restrict)
                .await
            {
                Ok(true) => summary.push(ui_text("编程工具", "coding tools").to_string()),
                Ok(false) => {}
                Err(err) => warnings.push(ui_format!(
                    "更新编程工具配置失败：{err}",
                    "Could not update coding tools: {err}"
                )),
            }
            plugins.update_skills_config(|cfg| {
                cfg.enabled = skills.enabled.unwrap_or(true);
                cfg.custom_skill_dirs = skills.custom_dirs;
                cfg.bundled_skill_dir = skills.bundled_dir;
                cfg.catalog_description_max_length = max_len;
                cfg.disabled = skills.disabled;
            });
            plugins.update_plugins_config(loaded.plugins_config_for_target(
                &self.config.workspace,
                self.config.settings_path.as_deref(),
            ));
            reconcile_modules(&plugins, &desired, true, module_changed, summary, warnings).await;
        }

        let flags = HostExtensionFlags::from_disabled_plugins(&desired);
        let features = TuiFeatures::from(&flags);
        let features_changed = features != self.app.features;
        if features_changed {
            self.app.set_features(features);
        }
        let restrict_to_workspace = settings.restrict_to_workspace.unwrap_or(false);
        self.app.restrict_to_workspace = restrict_to_workspace;
        let extension_changed = {
            let host_ext = &mut *self.host_ext;
            host_ext
                .reconcile(
                    self.app,
                    crate::runner::HostExtensionReloadContext {
                        flags,
                        restrict_to_workspace,
                        loop_tx: self.loop_tx,
                        active_sid: self.active_sid,
                        approval_snap: self.approval_snap,
                    },
                    warnings,
                )
                .await
        };
        if features_changed || extension_changed {
            summary.push(ui_text("宿主扩展", "host extensions").to_string());
        }

        self.apply_ui_settings(settings.ui.as_ref(), warnings);
        self.app.default_provider = settings.default_provider.clone();
        self.app.default_model = settings.default_model.clone();
        self.app.reasoning_effort = opts.llm.reasoning_effort.or(settings.reasoning_effort);
        self.app.max_steps = opts.max_steps.or(settings
            .max_steps
            .and_then(|steps| (steps > 0).then_some(steps)));

        if let Ok(hf) = self.ctx.handoff() {
            let current = hf.config();
            let mut next = HandoffConfig {
                context_window_override: current.context_window_override,
                ..HandoffConfig::default()
            };
            if let Some(hf_settings) = &settings.handoff {
                if let Some(v) = hf_settings.enabled {
                    next.enabled = v;
                }
                if let Some(v) = hf_settings.auto_handoff {
                    next.auto_handoff = v;
                }
                if let Some(v) = hf_settings.default_context_window {
                    next.default_context_window = v;
                }
                next.max_context_tokens = hf_settings.max_context_tokens.flatten();
                if let Some(v) = hf_settings.soft_trigger_ratio {
                    next.soft_trigger_ratio = v;
                }
                if let Some(v) = hf_settings.hard_trigger_ratio {
                    next.hard_trigger_ratio = v;
                }
                if let Some(v) = hf_settings.supersede_reads {
                    next.supersede_reads = v;
                }
                if let Some(v) = hf_settings.drop_useless {
                    next.drop_useless = v;
                }
                if let Some(v) = hf_settings.idle_seal_minutes {
                    next.idle_seal_ms = u128::from(v).saturating_mul(60_000);
                }
                if let Some(v) = hf_settings.idle_seal_min_tokens {
                    next.idle_seal_min_tokens = v;
                }
            }
            hf.update_config(|cfg| *cfg = next);
            let cfg = hf.config();
            self.app.context_window_override = cfg.context_window_override;
            self.app.default_context_window = cfg.default_context_window;
        }
        if let Ok(st) = self.ctx.session_title() {
            let mut next = SessionTitleConfig::default();
            if let Some(st_settings) = &settings.session_title {
                if let Some(v) = st_settings.enabled {
                    next.enabled = v;
                }
                if let Some(raw) = &st_settings.model
                    && let Some((provider, model)) = parse_model_ref(raw)
                {
                    next.provider = provider;
                    next.model = Some(model);
                }
                next.reasoning_effort =
                    normalize_session_title_thinking_level(st_settings.thinking_level.as_deref());
            }
            st.update_config(|cfg| *cfg = next);
        }

        self.apply_tool_runtime_settings(&resolved, loaded, summary, warnings)
            .await;
        let writing_project = self.config.settings_path.as_deref()
            == Some(loaded.project_dir.join("settings.json").as_path());
        if writing_project {
            *self.config.inherited_disabled_plugins.write().unwrap() =
                loaded.inherited_disabled_plugins.clone();
            *self.config.inherited_disabled_skills.write().unwrap() =
                loaded.inherited_disabled_skills.clone();
            *self
                .config
                .inherited_disabled_agent_plugins
                .write()
                .unwrap() = loaded.inherited_disabled_agent_plugins.clone();
        } else {
            self.config
                .inherited_disabled_plugins
                .write()
                .unwrap()
                .clear();
            self.config
                .inherited_disabled_skills
                .write()
                .unwrap()
                .clear();
            self.config
                .inherited_disabled_agent_plugins
                .write()
                .unwrap()
                .clear();
        }
    }

    async fn apply_tool_runtime_settings(
        &mut self,
        resolved: &ResolvedToolSettings,
        loaded: &LoadedMizarConfig,
        summary: &mut Vec<String>,
        warnings: &mut Vec<String>,
    ) {
        let settings = &loaded.settings;
        if let Ok(tools) = self.ctx.tools() {
            tools.set_tool_selection(
                resolved.include_tools.clone(),
                resolved.exclude_tools.clone(),
            );
            for name in &resolved.enable_tools {
                tools.set_global_active_override(name, true);
            }
        }

        let mut codemode = CodemodeConfig {
            allow_disk_spill: resolved.preset != mizar_tools_coding::CodingToolsPreset::ReadOnly,
            ..CodemodeConfig::default()
        };
        if let Some(cm) = &settings.codemode {
            if let Some(v) = cm.only_mode {
                codemode.only_mode = v;
            }
            if let Some(v) = cm.max_workers {
                codemode.max_workers = v;
            }
            if let Some(v) = cm.timeout_ms {
                codemode.timeout_ms = v;
            }
        }
        if let Some(runtime) = self.ctx.get::<CodemodeRuntime>(SERVICE_CODEMODE) {
            match runtime.update_config(codemode).await {
                Ok(true) => summary.push(ui_text("Codemode", "Codemode").to_string()),
                Ok(false) => {}
                Err(err) => warnings.push(ui_format!(
                    "更新 Codemode 配置失败：{err}",
                    "Could not update Codemode config: {err}"
                )),
            }
        }
        let mut tool_search = ToolSearchConfig::default();
        if let Some(ts) = &settings.tool_search {
            if let Some(v) = ts.auto_enable {
                tool_search.auto_enable = v;
            }
            if let Some(v) = ts.default_limit {
                tool_search.default_limit = v;
            }
        }
        if let Some(runtime) = self.ctx.get::<ToolSearchRuntime>(SERVICE_TOOL_SEARCH) {
            match runtime.update_config(tool_search).await {
                Ok(true) => summary.push(ui_text("工具检索", "tool search").to_string()),
                Ok(false) => {}
                Err(err) => warnings.push(ui_format!(
                    "更新工具检索配置失败：{err}",
                    "Could not update tool search config: {err}"
                )),
            }
        }
        let mut jobs = JobsConfig::default();
        if let Some(js) = &settings.jobs {
            js.apply_to(&mut jobs);
        }
        jobs.enabled &= !resolved.read_only;
        if let Ok(plugins) = self.ctx.spine_plugins() {
            match plugins.update_jobs_config(jobs).await {
                Ok(true) => summary.push(ui_text("后台任务", "jobs").to_string()),
                Ok(false) => {}
                Err(err) => warnings.push(ui_format!(
                    "更新后台任务配置失败：{err}",
                    "Could not update jobs config: {err}"
                )),
            }
        }
    }

    fn apply_ui_settings(&mut self, ui: Option<&UiSettings>, warnings: &mut Vec<String>) {
        let theme = if let Some(preset) = self.config.cli_theme {
            preset
        } else if let Some(name) = ui.and_then(|ui| ui.theme.as_deref()) {
            match ThemePreset::parse(name) {
                Some(preset) => preset,
                None => {
                    warnings.push(ui_format!(
                        "未知主题 `{name}`，改用 auto",
                        "Unknown theme `{name}`, using auto"
                    ));
                    ThemePreset::Auto
                }
            }
        } else {
            ThemePreset::Auto
        };
        self.app.set_theme_preset(theme);
        let mode = ui
            .and_then(|ui| ui.interaction_mode.as_deref())
            .and_then(InteractionMode::parse)
            .unwrap_or_default();
        if self.app.interaction_mode != mode {
            self.app.interaction_mode = mode;
            self.app.selection.clear();
            self.app.refresh_transcript_layout();
        }
        let show_thinking = ui.and_then(|ui| ui.show_thinking).unwrap_or(true);
        if self.app.show_thinking != show_thinking {
            self.app.show_thinking = show_thinking;
            self.app.refresh_transcript_layout();
        }
        let verbose_expanded = ui.and_then(|ui| ui.verbose_expanded).unwrap_or(false);
        if self.app.verbose_expanded != verbose_expanded {
            self.app.verbose_expanded = verbose_expanded;
            self.app.refresh_transcript_layout();
        }
        self.app.log_level = ui
            .and_then(|ui| ui.log_level.as_deref())
            .and_then(mizar_client_core::UiLogFilter::parse)
            .unwrap_or_default();
        let side_panel_open =
            ui.and_then(|ui| ui.side_panel_open).unwrap_or(false) && self.app.features.side_panel;
        if self.app.side_panel.open != side_panel_open {
            self.app.side_panel.open = side_panel_open;
            self.app.selection.clear();
            self.app.refresh_transcript_layout();
        }
        let approval_mode = match self.config.host_options.approve {
            Some(true) => Some(ApprovalMode::Ask),
            Some(false) => Some(ApprovalMode::Auto),
            None => ui
                .and_then(|ui| ui.approval_mode.as_deref())
                .and_then(|raw| match raw.trim().to_ascii_lowercase().as_str() {
                    "ask" | "on" => Some(ApprovalMode::Ask),
                    "auto" | "off" => Some(ApprovalMode::Auto),
                    _ => {
                        warnings.push(ui_format!(
                            "未知审批模式 `{raw}`，改用 auto",
                            "Unknown approval mode `{raw}`, using auto"
                        ));
                        None
                    }
                }),
        };
        self.app.approval_mode = approval_mode.unwrap_or(ApprovalMode::Auto);
        let mouse_capture = ui.and_then(|ui| ui.mouse_capture).unwrap_or(true);
        if !is_linux_console() && self.app.viewport.mouse_capture_enabled != mouse_capture {
            self.set_mouse_capture(mouse_capture);
        }
    }

    fn apply_personality_reload(&mut self, loaded: &LoadedMizarConfig) {
        let personality = match &loaded.settings.personality {
            Some(value) => Some(value.clone()),
            None => loaded.soul.clone(),
        };
        if let Ok(prompt) = self.ctx.system_prompt() {
            prompt.set_personality(personality);
        }
    }

    fn apply_router_reload(
        &mut self,
        loaded: &LoadedMizarConfig,
        summary: &mut Vec<String>,
        warnings: &mut Vec<String>,
    ) {
        if !loaded.models_errors.is_empty() {
            summary.push(
                ui_text(
                    "模型：配置解析失败，保留当前路由",
                    "models: parse failed, kept current route",
                )
                .to_string(),
            );
            return;
        }
        if self.config.mock {
            summary.push(ui_text("模型：mock（保持）", "models: mock (kept)").to_string());
            return;
        }
        match self.update_model_routes(loaded, true) {
            Ok(_) => summary.push(ui_format!(
                "模型：{}",
                "models: {}",
                self.app.active_model_label()
            )),
            Err(message) => warnings.push(message),
        }
    }

    pub(super) fn refresh_model_routes(&mut self) -> Result<ModelRefresh, String> {
        if self.config.mock {
            return Ok(ModelRefresh::Unchanged);
        }
        let loaded = LoadedMizarConfig::load_models(
            &self.config.workspace,
            self.config
                .global_dir
                .as_deref()
                .filter(|_| !self.config.isolated),
            self.app.default_provider.clone(),
            self.app.default_model.clone(),
        );
        if !loaded.models_errors.is_empty() {
            return Err(ui_text(
                "无法读取或解析 models.json，已保留上次可用的模型列表",
                "Could not read or parse models.json. Kept the previous model list.",
            )
            .to_string());
        }
        let previous = self.app.active_model_label();
        let result = self.update_model_routes(&loaded, false).map_err(|_| {
            ui_text(
                "模型路由不可用，已保留上次可用的模型列表",
                "Model routes unavailable. Kept the previous model list.",
            )
            .to_string()
        })?;
        let current = self.app.active_model_label();
        if previous != current {
            let msg = ui_format!(
                "原模型 {previous} 已移除，已切换到 {current}",
                "Model {previous} was removed. Switched to {current}."
            );
            self.app.set_flash(msg.clone());
            self.app.push_notice(NoticeLevel::Warn, msg);
        }
        Ok(result)
    }

    pub(super) fn resolve_model_routes(
        &self,
        loaded: &LoadedMizarConfig,
    ) -> Result<ResolvedLlmRouter, String> {
        let mut cli = self.config.llm_override.clone();
        let env = EnvLlmOverride::from_env(&cli).map_err(|err| {
            ui_format!(
                "解析模型路由环境失败：{err}",
                "Could not resolve model route env: {err}"
            )
        })?;
        let resolve = |cli| {
            loaded
                .resolve_llm_router_with_cli(env.clone(), cli)
                .map_err(|err| {
                    ui_format!(
                        "刷新模型路由失败：{err}",
                        "Could not reload model routes: {err}"
                    )
                })
        };
        let resolved = resolve(cli.clone())?;
        // Only a settings default can be stale. Explicit provider defaults need
        // not appear in the catalog, and CLI/environment pins take precedence.
        if cli.model.as_deref().is_none_or(|id| id.trim().is_empty())
            && env.model.is_none()
            && let Some(id) = loaded.settings.default_model.as_deref().map(str::trim)
            && !id.is_empty()
            && let Some(route) = loaded.router.providers.get(&resolved.active_provider)
            && !route.models.is_empty()
            && route.model.as_deref() != Some(id)
            && !route.models.iter().any(|m| m.id == id)
        {
            // Reapply per-model protocol and URL overrides to the fallback before
            // comparing or installing adapters, including for background wakeups.
            cli.provider = Some(resolved.active_provider);
            cli.model = route.default_model_id();
            return resolve(cli);
        }
        Ok(resolved)
    }

    fn update_model_routes(
        &mut self,
        loaded: &LoadedMizarConfig,
        force: bool,
    ) -> Result<ModelRefresh, String> {
        let router = self.ctx.get::<LlmRouter>("llmRouter").ok_or_else(|| {
            ui_text(
                "llmRouter 服务不可用，未刷新模型路由",
                "llmRouter unavailable; models not reloaded",
            )
            .to_string()
        })?;
        let resolved = self.resolve_model_routes(loaded)?;
        if !force {
            if router.config().providers == resolved.router.providers {
                return Ok(ModelRefresh::Unchanged);
            }
            if self.model_refresh_blocked() {
                return Ok(ModelRefresh::Deferred);
            }
        }

        let provider = self
            .app
            .provider
            .as_ref()
            .filter(|id| resolved.router.providers.contains_key(*id))
            .unwrap_or(&resolved.active_provider);
        let route = &resolved.router.providers[provider];
        let current = self
            .app
            .model
            .as_ref()
            .filter(|_| self.app.provider.as_ref() == Some(provider));
        let configured = loaded
            .router
            .providers
            .get(provider)
            .and_then(|r| r.model.as_ref());
        let model = current
            .filter(|id| {
                !id.trim().is_empty()
                    && (route.models.is_empty()
                        || route.model.as_ref() == Some(*id)
                        || configured == Some(*id)
                        || route.models.iter().any(|m| &m.id == *id))
            })
            .cloned()
            .or_else(|| route.default_model_id())
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| ui_text("没有可用模型", "No available model").to_string())?;
        let provider = provider.clone();
        router.apply_config(resolved.router).map_err(|err| {
            ui_format!(
                "应用模型路由失败：{err}",
                "Could not apply model routes: {err}"
            )
        })?;
        if let Ok(llm) = self.ctx.llm() {
            llm.set_default_provider(Some(provider.clone()));
            self.app.providers = llm.provider_infos();
        }
        self.app.provider = Some(provider);
        self.app.model = Some(model);
        self.app.revisions.bump_welcome();
        Ok(ModelRefresh::Applied)
    }

    fn apply_skills_reload(&mut self, summary: &mut Vec<String>) {
        self.app.revisions.skills = self.app.revisions.skills.wrapping_add(1);
        if let Some(registry) = self.ctx.get::<SkillRegistry>("skills") {
            registry.invalidate_cache();
            summary.push(ui_text("技能", "skills").to_string());
        } else {
            summary.push(ui_text("技能：未启用", "skills: disabled").to_string());
        }
    }

    fn apply_instructions_reload(
        &mut self,
        loaded: &LoadedMizarConfig,
        settings_valid: bool,
        summary: &mut Vec<String>,
        warnings: &mut Vec<String>,
    ) {
        if let Some(instructions) = self.ctx.get::<AgentInstructions>("agentInstructions") {
            let warnings_out = if settings_valid {
                let mut config = InstructionsConfig::new(self.app.workspace.clone());
                config.mizar_home = loaded.global_dir.clone();
                config.include_default_global = !loaded.isolated;
                if let Some(inst) = &loaded.settings.instructions {
                    if let Some(v) = inst.enabled {
                        config.enabled = v;
                    }
                    if let Some(v) = &inst.candidates {
                        config.candidates.clone_from(v);
                    }
                    if let Some(v) = &inst.local_candidates {
                        config.local_candidates.clone_from(v);
                    }
                    if let Some(v) = &inst.project_root_markers {
                        config.project_root_markers.clone_from(v);
                    }
                    if let Some(v) = inst.max_bytes {
                        config.max_bytes = v;
                    }
                    if let Some(v) = inst.max_source_bytes {
                        config.max_source_bytes = v;
                    }
                }
                instructions.reload_with_config(config)
            } else {
                instructions.reload()
            };
            for warning in warnings_out {
                warnings.push(format!("instructions: {warning}"));
            }
            summary.push(ui_text("指令", "instructions").to_string());
        } else {
            summary.push(ui_text("指令：未启用", "instructions: disabled").to_string());
        }
    }

    fn apply_model_prompts_reload(
        &mut self,
        module_changed: &HashSet<String>,
        summary: &mut Vec<String>,
        warnings: &mut Vec<String>,
    ) {
        if module_changed.contains("model-prompts") {
            summary.push(
                ui_text("模型提示词：模块已切换", "model prompts: module toggled").to_string(),
            );
            return;
        }
        match self.ctx.model_prompts() {
            Ok(prompts) => {
                for warning in prompts.reload() {
                    warnings.push(format!("model-prompts: {warning}"));
                }
                summary.push(ui_text("模型提示词", "model prompts").to_string());
            }
            Err(_) => {
                summary.push(ui_text("模型提示词：未启用", "model prompts: disabled").to_string());
            }
        }
    }

    fn apply_mcp_reload(
        &mut self,
        module_changed: &HashSet<String>,
        summary: &mut Vec<String>,
        _warnings: &mut Vec<String>,
    ) {
        if module_changed.contains("mcp") {
            summary.push(ui_text("MCP：模块已切换", "MCP: module toggled").to_string());
            return;
        }
        let Some(manager) = self.ctx.get::<McpManager>("mcp") else {
            summary.push(ui_text("MCP：未启用", "MCP: disabled").to_string());
            return;
        };
        if self
            .config
            .mcp_reload_in_flight
            .swap(true, Ordering::SeqCst)
        {
            let msg = ui_text("MCP：正在重连，请稍候", "MCP: already reconnecting").to_string();
            self.app.set_flash(format!("⏳ {msg}"));
            summary.push(msg);
            return;
        }
        let loading = ui_text("MCP：正在后台重连…", "MCP: reconnecting in background…").to_string();
        self.app.set_flash(format!("⏳ {loading}"));
        self.app
            .push_notice(NoticeLevel::Info, format!("⏳ {loading}"));
        summary.push(ui_text("MCP：重连中", "MCP: reconnecting").to_string());
        let tx = self.loop_tx.clone();
        let in_flight = Arc::clone(&self.config.mcp_reload_in_flight);
        self.system_jobs.spawn(async move {
            struct FlagGuard(Arc<AtomicBool>);
            impl Drop for FlagGuard {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::SeqCst);
                }
            }
            let _guard = FlagGuard(in_flight);
            let (level, notice, flash) = match manager.reload().await {
                Ok(report) if !report.config_errors.is_empty() => {
                    let mut text = ui_text(
                        "MCP：配置解析失败，保留当前连接",
                        "MCP: config parse failed, kept current connections",
                    )
                    .to_string();
                    for error in &report.config_errors {
                        text.push_str(&format!("\n⚠ mcp: {error}"));
                    }
                    (NoticeLevel::Warn, text.clone(), format!("⚠ {text}"))
                }
                Ok(report) => {
                    let connected = report
                        .statuses
                        .iter()
                        .filter(|s| matches!(s.state, McpConnectionState::Connected { .. }))
                        .count();
                    let failed = report
                        .statuses
                        .iter()
                        .filter(|s| matches!(s.state, McpConnectionState::Failed(_)))
                        .count();
                    let text = ui_format!(
                        "MCP：{connected} 已连接，{failed} 失败",
                        "MCP: {connected} connected, {failed} failed"
                    )
                    .to_string();
                    (NoticeLevel::Info, format!("✓ {text}"), format!("✓ {text}"))
                }
                Err(err) => {
                    let text =
                        ui_format!("MCP 刷新失败：{err}", "MCP reload failed: {err}").to_string();
                    (NoticeLevel::Warn, format!("⚠ {text}"), format!("⚠ {text}"))
                }
            };
            let _ = tx.send(LoopClientMsg::Bus(UiEvent::Notice {
                level,
                text: notice,
            }));
            let _ = tx.send(LoopClientMsg::Bus(UiEvent::Flash(flash)));
            let _ = tx.send(LoopClientMsg::Bus(UiEvent::ToolsUpdated));
        });
    }

    async fn apply_hooks_and_plugins_reload(
        &mut self,
        loaded: &LoadedMizarConfig,
        settings_valid: bool,
        summary: &mut Vec<String>,
        errors: &mut Vec<String>,
    ) {
        if !settings_valid {
            if let Some(mgr) = self.ctx.get::<mizar_agent_spine::PluginManager>("plugins") {
                mgr.revalidate_project_trust().await;
            }
            return;
        }
        if let Some(mgr) = self.ctx.get::<mizar_agent_spine::PluginManager>("plugins") {
            let pl_cfg = loaded.plugins_config_for_target(
                &self.config.workspace,
                self.config.settings_path.as_deref(),
            );
            let snap = mgr.reload(Some(pl_cfg)).await;
            summary.push(ui_format!("插件({})", "plugins({})", snap.plugins.len()));
            for err in snap.errors {
                errors.push(format!("plugins: {err}"));
            }
            for p in snap.plugins {
                for err in p.errors {
                    errors.push(format!("plugin `{}`: {err}", p.id));
                }
            }
        }
    }
}
