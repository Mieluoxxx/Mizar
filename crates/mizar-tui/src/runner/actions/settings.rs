use mizar_client_core::{ui_format, ui_text};
use std::path::Path;

use cordis::Context;
use mizar_agent_spine::{
    PluginComponentFilter, PluginManager, PluginsConfig, load_mizar_config_with_global,
    persist_string_list_toggle,
};
use mizar_client::settings::{
    apply_runtime_setting_change, persist_setting_change_to, toggle_spine_module,
};
use mizar_llm::LlmContextExt;
use mizar_mcp::config::edit::{McpScope, set_mcp_enabled};
use mizar_mcp::{McpConfigOrigin, McpManager};
use mizar_skills::SkillRegistry;
use mizar_tui_ui::app::{AppState, NoticeLevel, truncate_display};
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
                if let Some((Some(provider), _)) = mizar_session_title::parse_model_ref(value)
                    && let Ok(llm) = self.ctx.llm()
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
        let report = mgr.reload().await;
        if let Err(err) = report {
            self.app.push_notice(
                NoticeLevel::Warn,
                ui_format!(
                    "已写入 mcp.json，但重载 MCP 失败：{err}",
                    "Saved mcp.json but reload failed: {err}"
                ),
            );
        }
        if self.app.features.side_panel {
            request_panel_refresh(self.app);
        }
        let items = build_settings_entries_async(self.ctx, self.app, &self.config.workspace).await;
        self.app.overlay.refresh_settings(items);
        let word = if enabled {
            ui_text("启用", "Enabled")
        } else {
            ui_text("禁用", "Disabled")
        };
        self.app
            .set_flash(ui_format!("✓ 已{word} MCP {name}", "✓ {word} MCP {name}"));
    }

    async fn apply_skill_toggle(&mut self, name: &str, enabled: bool) {
        let Some(reg) = self.ctx.get::<SkillRegistry>("skills") else {
            self.app
                .overlay
                .set_setting_toggle(&format!("skill.{name}"), !enabled);
            self.app
                .set_flash(ui_text("Skills 服务不可用", "Skills service unavailable"));
            return;
        };
        let mut disabled = reg.disabled_skills();
        disabled.retain(|s| s != name);
        if !enabled {
            disabled.push(name.to_owned());
        }
        reg.set_disabled_skills(disabled);
        self.app.revisions.skills = self.app.revisions.skills.wrapping_add(1);
        if let Some(path) = self.config.settings_path.as_deref()
            && let Err(err) =
                persist_string_list_toggle(path, Some("skills"), "disabled", name, enabled)
        {
            self.app.push_notice(
                NoticeLevel::Warn,
                ui_format!(
                    "Skill `{name}` 已实时生效，但写入 settings.json 失败：{err}",
                    "Applied skill `{name}` but could not save settings.json: {err}"
                ),
            );
        }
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
        let loaded = load_mizar_config_with_global(
            &self.config.workspace,
            self.config.global_dir.as_deref(),
        );
        let mut pl_cfg = PluginsConfig {
            workspace: self.config.workspace.clone(),
            global_plugins_dir: loaded.global_dir.as_ref().map(|d| d.join("plugins")),
            settings_path: self.config.settings_path.clone(),
            enabled: true,
            include_project_plugins: true,
            include_global_plugins: !loaded.isolated,
            ..Default::default()
        };
        if let Some(pl) = &loaded.settings.plugins {
            if let Some(v) = pl.enabled {
                pl_cfg.enabled = v;
            }
            if let Some(v) = pl.include_project_plugins {
                pl_cfg.include_project_plugins = v;
            }
            if let Some(v) = pl.include_global_plugins {
                pl_cfg.include_global_plugins = v;
            }
            pl_cfg.extra_paths = pl.extra_paths.clone();
            pl_cfg.disabled_plugins = pl.disabled_plugins.clone();
            for (pid, filter) in &pl.component_filters {
                pl_cfg.component_filters.insert(
                    pid.clone(),
                    PluginComponentFilter {
                        skills: filter.skills,
                        mcp: filter.mcp,
                        hooks: filter.hooks,
                        js: filter.js,
                    },
                );
            }
        }
        let _ = mgr.reload(Some(pl_cfg)).await;
        self.app.revisions.skills = self.app.revisions.skills.wrapping_add(1);
        if self.app.features.side_panel {
            request_panel_refresh(self.app);
        }
        let items = build_settings_entries_async(self.ctx, self.app, &self.config.workspace).await;
        self.app.overlay.refresh_settings(items);
        let word = if enabled {
            ui_text("启用", "Enabled")
        } else {
            ui_text("禁用", "Disabled")
        };
        self.app
            .set_flash(ui_format!("✓ 已{word}插件 {id}", "✓ {word} plugin {id}"));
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
