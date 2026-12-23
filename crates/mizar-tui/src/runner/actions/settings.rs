use mizar_client_core::{ui_format, ui_text};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use cordis::Context;
use mizar_agent_spine::{
    EnvLlmOverride, LoadedMizarConfig, PluginManager, ResolvedLlmRouter, SpinePlugins,
    load_mizar_config_isolated, load_mizar_config_with_global, persist_string_list_toggle,
};
use mizar_client::events::LoopClientMsg;
use mizar_client::settings::{
    apply_runtime_setting_change, persist_setting_change_to, toggle_spine_module,
};
use mizar_llm::LlmContextExt;
use mizar_llm_router::LlmRouter;
use mizar_mcp::config::edit::{McpScope, set_mcp_enabled};
use mizar_mcp::{McpConfigOrigin, McpConnectionState, McpManager};
use mizar_skills::SkillRegistry;
use mizar_tui_ui::app::{AppState, NoticeLevel, UiEvent, truncate_display};
use mizar_tui_ui::hyperlink::{parse_local_file_path, sanitize_link_url};
use mizar_tui_ui::selection::copy_to_clipboard;

use super::{ActionCtx, request_panel_refresh};
use crate::clipboard;
use crate::runner::build_settings_entries_async;

async fn apply_module_toggle_setting(
    ctx: &Context,
    app: &mut AppState,
    workspace: &Path,
    settings_path: Option<&Path>,
    plugin_id: &str,
    enabled: bool,
) {
    if app.is_running_activity() {
        app.overlay
            .set_setting_toggle(&format!("plugin.{plugin_id}"), !enabled);
        let msg = ui_text(
            "当前有正在执行的任务，请等待完成后再切换模块",
            "Wait for the task to finish before changing plugins",
        );
        app.push_notice(NoticeLevel::Warn, msg);
        app.set_flash(msg);
        app.overlay
            .refresh_settings(build_settings_entries_async(ctx, app, workspace).await);
        return;
    }

    let outcome = toggle_spine_module(ctx, settings_path, plugin_id, enabled).await;
    if outcome.ok {
        app.revisions.skills = app.revisions.skills.wrapping_add(1);
        if app.features.side_panel {
            request_panel_refresh(app);
        }
    }
    app.overlay
        .refresh_settings(build_settings_entries_async(ctx, app, workspace).await);
    if let Some(flash) = outcome.flash {
        app.set_flash(flash);
    }
    for (level, msg) in outcome.notices {
        app.push_notice(level, msg);
    }
}

impl ActionCtx<'_> {
    fn load_current_config(&self) -> LoadedMizarConfig {
        if self.config.isolated {
            load_mizar_config_isolated(&self.config.workspace)
        } else {
            load_mizar_config_with_global(&self.config.workspace, self.config.global_dir.as_deref())
        }
    }

    fn apply_effective_default_model(
        &mut self,
        clear_default_fields: bool,
    ) -> Result<(String, Option<String>), String> {
        let (provider, model) = if self.config.mock {
            let resolved = ResolvedLlmRouter::mock();
            (resolved.active_provider, resolved.active_model)
        } else {
            let mut loaded = self.load_current_config();
            if !loaded.errors.is_empty() {
                return Err(loaded.errors.join("; "));
            }
            if clear_default_fields {
                loaded.settings.default_provider = None;
                loaded.settings.default_model = None;
            }
            let env =
                EnvLlmOverride::from_env(&self.config.llm_override).map_err(|e| e.to_string())?;
            let resolved = loaded
                .resolve_llm_router_with_cli(env, self.config.llm_override.clone())
                .map_err(|e| e.to_string())?;
            let Some(router) = self.ctx.get::<LlmRouter>("llmRouter") else {
                return Err(ui_text(
                    "llmRouter 服务不可用，无法应用默认模型路由",
                    "llmRouter unavailable; could not apply default model route",
                )
                .to_string());
            };
            let active_provider = resolved.active_provider;
            let active_model = resolved.active_model;
            router
                .apply_config(resolved.router)
                .map_err(|e| e.to_string())?;
            (active_provider, active_model)
        };
        if let Ok(llm) = self.ctx.llm() {
            llm.set_default_provider(Some(provider.clone()));
            self.app.providers = llm.provider_infos();
        }
        self.app.provider = Some(provider.clone());
        self.app.model = model.clone();
        self.app.revisions.bump_welcome();
        Ok((provider, model))
    }

    pub(super) fn apply_default_model_for_new_session(&mut self) {
        if let Err(err) = self.apply_effective_default_model(false) {
            self.app.push_notice(
                NoticeLevel::Warn,
                ui_format!(
                    "未能应用默认模型（保留当前选择）：{err}",
                    "Could not apply default model (kept current selection): {err}"
                ),
            );
        }
    }

    fn apply_host_setting_change(&mut self, key: &str, value: &str) {
        match key {
            "ui.mouseCapture" => {
                let enabled = value == "true";
                self.app.viewport.mouse_capture_enabled = enabled;
                let _ = self
                    .terminal
                    .session
                    .guard
                    .borrow_mut()
                    .set_mouse_capture_enabled(enabled);
            }
            "ui.sidePanelOpen" => {
                if self.app.features.side_panel && self.app.side_panel.open {
                    request_panel_refresh(self.app);
                }
            }
            "defaultModel" => {
                if let Ok(llm) = self.ctx.llm()
                    && !value.trim().is_empty()
                    && let Some((Some(provider), _)) = mizar_session_title::parse_model_ref(value)
                {
                    llm.set_default_provider(Some(provider));
                }
            }
            k if k == "codemode.onlyMode"
                || k.starts_with("handoff.")
                || k.starts_with("sessionTitle.") =>
            {
                apply_runtime_setting_change(self.ctx, key, value);
            }
            _ => {}
        }
    }

    pub(super) async fn open_settings(&mut self, initial_query: Option<String>) {
        self.app.pending_settings_model_pick = None;
        let items = build_settings_entries_async(self.ctx, self.app, &self.config.workspace).await;
        let save_hint = self
            .config
            .settings_path
            .as_deref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| ui_text("仅本次会话", "This session only").to_string());
        self.app
            .overlay
            .open_settings(items, initial_query, save_hint);
    }

    async fn apply_mcp_toggle(&mut self, name: &str, enabled: bool) {
        let Some(mgr) = self.ctx.get::<McpManager>("mcp") else {
            self.app
                .overlay
                .set_setting_toggle(&format!("mcp.{name}"), !enabled);
            self.app
                .set_flash(ui_text("MCP 服务不可用", "MCP service unavailable"));
            return;
        };
        let Some(entry) = mgr.loaded_entries().into_iter().find(|e| e.name == name) else {
            self.app
                .overlay
                .set_setting_toggle(&format!("mcp.{name}"), !enabled);
            self.app.set_flash(ui_format!(
                "未找到 MCP 服务 `{name}`",
                "MCP server `{name}` not found"
            ));
            return;
        };
        if enabled
            && entry.origin == McpConfigOrigin::Global
            && let Some(override_src) = entry.override_source.as_deref()
        {
            self.app
                .overlay
                .set_setting_toggle(&format!("mcp.{name}"), false);
            let msg = ui_format!(
                "全局 MCP `{name}` 已被项目配置 {override_src} 禁用，请先移除项目级禁用覆盖",
                "Global MCP `{name}` is disabled by project override {override_src}; remove that override first"
            );
            self.app.push_notice(NoticeLevel::Warn, msg.clone());
            self.app.set_flash(msg);
            return;
        }
        let project_path = self.config.workspace.join(".mizar").join("mcp.json");
        let global_path = self.config.global_dir.as_ref().map(|d| d.join("mcp.json"));
        let (target_path, other_path, scope) = match entry.origin {
            McpConfigOrigin::Project => (
                project_path.as_path(),
                global_path.as_deref(),
                McpScope::Project,
            ),
            McpConfigOrigin::Global => {
                let Some(gp) = global_path.as_deref() else {
                    self.app
                        .overlay
                        .set_setting_toggle(&format!("mcp.{name}"), !enabled);
                    self.app.set_flash(ui_text(
                        "未配置全局目录，无法修改全局 MCP",
                        "No global config directory for MCP",
                    ));
                    return;
                };
                (gp, Some(project_path.as_path()), McpScope::Global)
            }
            McpConfigOrigin::Programmatic => {
                self.app
                    .overlay
                    .set_setting_toggle(&format!("mcp.{name}"), !enabled);
                self.app.set_flash(ui_text(
                    "运行时内置 MCP 不支持通过配置文件切换",
                    "Programmatic MCP cannot be toggled in config",
                ));
                return;
            }
        };
        if let Err(err) = set_mcp_enabled(target_path, other_path, scope, name, enabled) {
            self.app
                .overlay
                .set_setting_toggle(&format!("mcp.{name}"), !enabled);
            self.app.push_notice(
                NoticeLevel::Error,
                ui_format!(
                    "切换 MCP `{name}` 失败：{err}",
                    "Could not toggle MCP `{name}`: {err}"
                ),
            );
            self.app.set_flash(ui_format!(
                "切换 MCP `{name}` 失败",
                "Could not toggle MCP `{name}`"
            ));
            return;
        }
        if self.app.features.side_panel {
            request_panel_refresh(self.app);
        }
        if self
            .config
            .mcp_reload_in_flight
            .swap(true, Ordering::SeqCst)
        {
            let msg = ui_format!(
                "已保存 MCP `{name}`，当前有重连任务执行中，请稍后 /reload",
                "Saved MCP `{name}`; reload already in flight, run /reload shortly"
            );
            self.app.push_notice(NoticeLevel::Info, msg.clone());
            self.app.set_flash(msg);
            return;
        }
        let word = if enabled {
            ui_text("启用", "Enabling")
        } else {
            ui_text("禁用", "Disabling")
        };
        self.app.set_flash(ui_format!(
            "⏳ 已保存，正在{word} MCP {name}…",
            "⏳ Saved; {word} MCP {name}…"
        ));
        let tx = self.loop_tx.clone();
        let in_flight = Arc::clone(&self.config.mcp_reload_in_flight);
        let server_name = name.to_string();
        self.system_jobs.spawn(async move {
            struct FlagGuard(Arc<AtomicBool>);
            impl Drop for FlagGuard {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::SeqCst);
                }
            }
            let _guard = FlagGuard(in_flight);
            let (level, notice, flash) = match mgr.reload().await {
                Ok(report) if !report.config_errors.is_empty() => {
                    let mut text = ui_format!(
                        "MCP `{server_name}` 配置已写入，但解析失败，保留当前连接",
                        "Saved MCP `{server_name}`, but config parse failed; kept current connections"
                    );
                    for error in &report.config_errors {
                        text.push_str(&format!("\n⚠ mcp: {error}"));
                    }
                    (NoticeLevel::Warn, text.clone(), format!("⚠ {text}"))
                }
                Ok(report) => {
                    let other_failed: Vec<String> = report
                        .statuses
                        .iter()
                        .filter(|s| {
                            s.name != server_name
                                && matches!(s.state, McpConnectionState::Failed(_))
                        })
                        .map(|s| s.name.clone())
                        .collect();
                    let status = report.statuses.iter().find(|s| s.name == server_name);
                    let (mut level, mut text) = match status.map(|s| &s.state) {
                        Some(McpConnectionState::Failed(err)) => (
                            NoticeLevel::Warn,
                            format!(
                                "⚠ {}",
                                ui_format!(
                                    "MCP `{server_name}` 连接失败：{err}",
                                    "MCP `{server_name}` failed to connect: {err}"
                                )
                            ),
                        ),
                        Some(McpConnectionState::Connected { .. }) if enabled => (
                            NoticeLevel::Info,
                            format!(
                                "✓ {}",
                                ui_format!(
                                    "已启用并连接 MCP `{server_name}`",
                                    "Enabled and connected MCP `{server_name}`"
                                )
                            ),
                        ),
                        Some(McpConnectionState::Disabled) if !enabled => (
                            NoticeLevel::Info,
                            format!(
                                "✓ {}",
                                ui_format!("已禁用 MCP `{server_name}`", "Disabled MCP `{server_name}`")
                            ),
                        ),
                        _ => {
                            let state_note = if enabled {
                                ui_text(
                                    "已保存启用配置（可能需要重新授权或尚未就绪）",
                                    "Saved enabled state (may need re-trust or still initializing)",
                                )
                            } else {
                                ui_text("已保存禁用配置", "Saved disabled state")
                            };
                            (NoticeLevel::Info, format!("MCP `{server_name}`: {state_note}"))
                        }
                    };
                    if !other_failed.is_empty() {
                        level = NoticeLevel::Warn;
                        let list = other_failed.join(", ");
                        let suffix = if scope == McpScope::Project {
                            ui_format!(
                                "；其他 MCP 服务连接失败：{list}（修改项目 mcp.json 会重置信任摘要，请运行 `mizar trust approve` 后重试）",
                                "; other MCP servers failed: {list} (editing project mcp.json invalidated the trust digest; run `mizar trust approve`)"
                            )
                        } else {
                            ui_format!(
                                "；其他 MCP 服务连接失败：{list}",
                                "; other MCP servers failed: {list}"
                            )
                        };
                        text.push_str(&suffix);
                    }
                    (level, text.clone(), text)
                }
                Err(err) => {
                    let text = ui_format!(
                        "已写入 mcp.json，但重载 MCP `{server_name}` 失败：{err}",
                        "Saved mcp.json, but reload for `{server_name}` failed: {err}"
                    );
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

    async fn apply_skill_toggle(&mut self, name: &str, enabled: bool) {
        let name = name.trim();
        let Some(reg) = self.ctx.get::<SkillRegistry>("skills") else {
            self.app
                .overlay
                .set_setting_toggle(&format!("skill.{name}"), !enabled);
            self.app
                .set_flash(ui_text("Skills 服务不可用", "Skills service unavailable"));
            return;
        };
        if enabled
            && self
                .config
                .inherited_disabled_skills
                .read()
                .unwrap()
                .iter()
                .any(|s| s.trim() == name)
        {
            self.app
                .overlay
                .set_setting_toggle(&format!("skill.{name}"), false);
            self.app.set_flash(ui_format!(
                "Skill `{name}` 在全局 skills.disabled 中已禁用，请先在全局配置中移除",
                "Remove `{name}` from global skills.disabled first"
            ));
            return;
        }
        if let Some(path) = self.config.settings_path.as_deref()
            && let Err(err) =
                persist_string_list_toggle(path, Some("skills"), "disabled", name, enabled)
        {
            self.app
                .overlay
                .set_setting_toggle(&format!("skill.{name}"), !enabled);
            self.app.push_notice(
                NoticeLevel::Error,
                ui_format!(
                    "写入 skills.disabled 失败：{err}",
                    "Could not save skills.disabled: {err}"
                ),
            );
            self.app.set_flash(ui_format!(
                "切换 Skill `{name}` 失败",
                "Could not toggle skill `{name}`"
            ));
            return;
        }
        let loaded = self.load_current_config();
        let next_disabled =
            if loaded.settings_errors.is_empty() && self.config.settings_path.is_some() {
                loaded
                    .settings
                    .skills
                    .map(|s| s.disabled)
                    .unwrap_or_default()
            } else {
                let mut disabled = reg.disabled_skills();
                disabled.retain(|s| s.trim() != name);
                if !enabled {
                    disabled.push(name.to_owned());
                }
                disabled
            };
        reg.set_disabled_skills(next_disabled.clone());
        if let Some(sp) = self.ctx.get::<SpinePlugins>("spinePlugins") {
            sp.update_skills_config(|cfg| cfg.disabled = next_disabled);
        }
        self.app.revisions.skills = self.app.revisions.skills.wrapping_add(1);
        let items = build_settings_entries_async(self.ctx, self.app, &self.config.workspace).await;
        self.app.overlay.refresh_settings(items);
        let word = if enabled {
            ui_text("启用", "Enabled")
        } else {
            ui_text("禁用", "Disabled")
        };
        self.app.set_flash(ui_format!(
            "✓ 已{word} Skill {name}",
            "✓ {word} skill {name}"
        ));
    }

    async fn apply_agent_plugin_toggle(&mut self, id: &str, enabled: bool) {
        let Some(mgr) = self.ctx.get::<PluginManager>("plugins") else {
            self.app
                .overlay
                .set_setting_toggle(&format!("agentPlugin.{id}"), !enabled);
            self.app
                .set_flash(ui_text("插件服务不可用", "Plugins service unavailable"));
            return;
        };
        if enabled
            && self
                .config
                .inherited_disabled_agent_plugins
                .read()
                .unwrap()
                .iter()
                .any(|p| p == id)
        {
            self.app
                .overlay
                .set_setting_toggle(&format!("agentPlugin.{id}"), false);
            self.app.set_flash(ui_format!(
                "插件 `{id}` 在全局 plugins.disabledPlugins 中已禁用，请先在全局配置中移除",
                "Remove `{id}` from global plugins.disabledPlugins first"
            ));
            return;
        }
        let pre_loaded = self.load_current_config();
        if !pre_loaded.settings_errors.is_empty() {
            self.app
                .overlay
                .set_setting_toggle(&format!("agentPlugin.{id}"), !enabled);
            let msg = ui_format!(
                "settings.json 解析失败，未写入更改并保留当前插件状态：{}",
                "settings.json parse failed; did not save and kept current plugin state: {}",
                pre_loaded.settings_errors.join("; ")
            );
            self.app.push_notice(NoticeLevel::Error, msg.clone());
            self.app.set_flash(format!("⚠ {msg}"));
            return;
        }
        if let Some(path) = self.config.settings_path.as_deref()
            && let Err(err) =
                persist_string_list_toggle(path, Some("plugins"), "disabledPlugins", id, enabled)
        {
            self.app
                .overlay
                .set_setting_toggle(&format!("agentPlugin.{id}"), !enabled);
            self.app.push_notice(
                NoticeLevel::Error,
                ui_format!(
                    "写入 plugins.disabledPlugins 失败：{err}",
                    "Could not save plugins.disabledPlugins: {err}"
                ),
            );
            return;
        }
        let loaded = self.load_current_config();
        if !loaded.settings_errors.is_empty() {
            self.app
                .overlay
                .set_setting_toggle(&format!("agentPlugin.{id}"), !enabled);
            let msg = ui_format!(
                "已写入配置，但重新解析 settings.json 失败，未应用变更：{}",
                "Saved change, but re-parsing settings.json failed; not applied: {}",
                loaded.settings_errors.join("; ")
            );
            self.app.push_notice(NoticeLevel::Error, msg.clone());
            self.app.set_flash(format!("⚠ {msg}"));
            return;
        }
        let pl_cfg = loaded.build_plugins_config_for_target(
            &self.config.workspace,
            self.config.settings_path.as_deref(),
        );
        if let Some(sp) = self.ctx.get::<SpinePlugins>("spinePlugins") {
            sp.update_plugins_config(pl_cfg.clone());
        }
        let snap = mgr.reload(Some(pl_cfg)).await;
        self.app.revisions.skills = self.app.revisions.skills.wrapping_add(1);
        if self.app.features.side_panel {
            request_panel_refresh(self.app);
        }
        let items = build_settings_entries_async(self.ctx, self.app, &self.config.workspace).await;
        self.app.overlay.refresh_settings(items);
        let actual = snap.plugins.iter().find(|p| p.id == id);
        match actual {
            Some(entry) if entry.enabled == enabled => {
                if !entry.errors.is_empty() {
                    let msg = ui_format!(
                        "已切换插件 `{id}`，但存在错误：{}",
                        "Toggled plugin `{id}` with errors: {}",
                        entry.errors.join("; ")
                    );
                    self.app.push_notice(NoticeLevel::Warn, msg.clone());
                    self.app.set_flash(format!("⚠ {msg}"));
                } else {
                    let word = if enabled {
                        ui_text("启用", "Enabled")
                    } else {
                        ui_text("禁用", "Disabled")
                    };
                    self.app
                        .set_flash(ui_format!("✓ 已{word}插件 {id}", "✓ {word} plugin {id}"));
                }
            }
            Some(entry) => {
                let state = if entry.enabled {
                    ui_text("启用", "enabled")
                } else {
                    ui_text("禁用", "disabled")
                };
                let msg = ui_format!(
                    "插件 `{id}` 配置已保存，但当前有效状态仍为{state}",
                    "Saved plugin `{id}`, but effective state is still {state}"
                );
                self.app.push_notice(NoticeLevel::Warn, msg.clone());
                self.app.set_flash(format!("⚠ {msg}"));
            }
            None => {
                let msg = ui_format!(
                    "插件 `{id}` 配置已保存，但重载后未发现该插件",
                    "Saved plugin `{id}`, but it was not found after reload"
                );
                self.app.push_notice(NoticeLevel::Warn, msg.clone());
                self.app.set_flash(format!("⚠ {msg}"));
            }
        }
    }

    pub(super) async fn apply_setting(&mut self, key: String, value: String) {
        if let Some(name) = key.strip_prefix("mcp.") {
            self.apply_mcp_toggle(name, value == "true").await;
            return;
        }
        if let Some(name) = key.strip_prefix("skill.") {
            self.apply_skill_toggle(name, value == "true").await;
            return;
        }
        if let Some(id) = key.strip_prefix("agentPlugin.") {
            self.apply_agent_plugin_toggle(id, value == "true").await;
            return;
        }
        if let Some(plugin_id) = key.strip_prefix("plugin.") {
            if value == "true"
                && self
                    .config
                    .inherited_disabled_plugins
                    .read()
                    .unwrap()
                    .iter()
                    .any(|id| id == plugin_id)
            {
                self.app.overlay.set_setting_toggle(&key, false);
                self.app.set_flash(ui_format!(
                    "{plugin_id} 在全局 disabledPlugins 中已禁用，请先在全局配置中移除",
                    "Remove {plugin_id} from global disabledPlugins first"
                ));
                return;
            }
            apply_module_toggle_setting(
                self.ctx,
                self.app,
                &self.config.workspace,
                self.config.settings_path.as_deref(),
                plugin_id,
                value == "true",
            )
            .await;
            return;
        }
        if key == "defaultModel" && value.trim().is_empty() {
            let mut persisted = true;
            if let Some(path) = self.config.settings_path.as_deref()
                && let Err(err) = persist_setting_change_to(path, &key, &value)
            {
                persisted = false;
                self.app.push_notice(
                    NoticeLevel::Warn,
                    ui_format!(
                        "配置 `{key}` 已实时生效，但写入 settings.json 失败：{err}",
                        "Applied `{key}` but could not save settings.json: {err}"
                    ),
                );
            }
            let clear_fields = !persisted || self.config.settings_path.is_none();
            let mut loaded = self.load_current_config();
            if loaded.settings_errors.is_empty() {
                if clear_fields {
                    loaded.settings.default_provider = None;
                    loaded.settings.default_model = None;
                }
                self.app.default_provider = loaded.settings.default_provider;
                self.app.default_model = loaded.settings.default_model;
            }
            if let Err(err) = self.apply_effective_default_model(clear_fields) {
                let msg = ui_format!(
                    "已清除 defaultModel，但未能切换当前会话模型：{err}",
                    "Cleared defaultModel, but could not switch current session model: {err}"
                );
                self.app.push_notice(NoticeLevel::Warn, msg.clone());
                self.app.set_flash(format!("⚠ {msg}"));
            }
            if self.app.overlay.is_settings_open() {
                let items =
                    build_settings_entries_async(self.ctx, self.app, &self.config.workspace).await;
                self.app.overlay.refresh_settings(items);
            }
            return;
        }
        self.apply_host_setting_change(&key, &value);
        if let Some(path) = self.config.settings_path.as_deref()
            && let Err(err) = persist_setting_change_to(path, &key, &value)
        {
            self.app.push_notice(
                NoticeLevel::Warn,
                ui_format!(
                    "配置 `{key}` 已实时生效，但写入 settings.json 失败：{err}",
                    "Applied `{key}` but could not save settings.json: {err}"
                ),
            );
        }
    }

    pub(super) fn set_mouse_capture(&mut self, enabled: bool) {
        self.app.viewport.mouse_capture_enabled = enabled;
        if let Err(err) = self
            .terminal
            .session
            .guard
            .borrow_mut()
            .set_mouse_capture_enabled(enabled)
        {
            self.app.push_notice(
                NoticeLevel::Error,
                ui_format!("切换鼠标捕捉失败：{err}", "Mouse capture failed: {err}"),
            );
        } else if enabled {
            self.app.set_flash(ui_text(
                "🖱 已启用应用鼠标选区与滚动 (F2 切换)",
                "Mouse selection and scrolling on (F2 to toggle)",
            ));
        } else {
            self.app.set_flash(ui_text(
                "🖱 已暂停鼠标追踪，终端原生划词复制可用 (F2 恢复)",
                "Native selection on (F2 to toggle)",
            ));
        }
    }
}

pub(super) fn open_external_link(app: &mut AppState, raw_url: &str) {
    let Some(clean_url) = sanitize_link_url(raw_url) else {
        app.set_flash(ui_text(
            "⚠ 已阻止打开不受支持的链接协议",
            "Unsupported link scheme",
        ));
        return;
    };

    if clipboard::native_unreachable() {
        let _ = copy_to_clipboard(&clean_url);
        app.set_flash(ui_text(
            "↗ SSH 会话请用终端 Cmd+Click 打开（已复制链接）",
            "SSH: use terminal Cmd+Click (link copied)",
        ));
        return;
    }

    let launch_target: std::ffi::OsString = if clean_url
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("file://"))
    {
        let Some(path) = parse_local_file_path(&clean_url) else {
            app.set_flash(ui_text("⚠ 无效的本地文件链接", "Invalid local file link"));
            return;
        };
        if !path.exists() {
            app.set_flash(ui_format!(
                "⚠ 本地文件不存在：{}",
                "File not found: {}",
                path.display()
            ));
            return;
        }
        path.into_os_string()
    } else {
        std::ffi::OsString::from(&clean_url)
    };

    let spawn_res = spawn_system_opener(&launch_target);
    match spawn_res {
        Ok(()) => {
            let short = truncate_display(&clean_url, 64);
            app.set_flash(ui_format!("↗ 已打开 {short}", "Opened {short}"));
        }
        Err(err) => {
            let _ = copy_to_clipboard(&clean_url);
            app.push_notice(
                NoticeLevel::Warn,
                ui_format!(
                    "打开链接失败（已复制到剪贴板）：{err}",
                    "Could not open link (copied to clipboard): {err}"
                ),
            );
        }
    }
}

fn spawn_system_opener(target: &std::ffi::OsStr) -> std::io::Result<()> {
    use std::process::Stdio;
    use tokio::process::Command;

    let mut cmd = if cfg!(target_os = "macos") {
        Command::new("open")
    } else if cfg!(target_os = "windows") {
        let mut c = Command::new("cmd");
        c.args(["/C", "start", ""]);
        c
    } else {
        Command::new("xdg-open")
    };
    cmd.arg(target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    mizar_tools_coding::bash::detach_controlling_tty(&mut cmd);
    let mut child = cmd.spawn()?;
    tokio::spawn(async move {
        let _ = child.wait().await;
    });
    Ok(())
}
