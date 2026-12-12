//! 设置中心、宿主/模块热更新、双模终端切换、鼠标捕获与外部链接打开。

use std::path::Path;

use cordis::Context;
use crossterm::event::EventStream;
use mizar_agent_spine::resolve_global_settings_path;
use mizar_client::settings::{
    apply_runtime_setting_change, persist_setting_change, toggle_spine_module,
};
use mizar_tui_ui::app::{AppState, NoticeLevel, truncate_display};
use mizar_tui_ui::hyperlink::{parse_local_file_path, sanitize_link_url};
use mizar_tui_ui::selection::copy_to_clipboard;
use mizar_tui_ui::terminal::{ScreenMode, set_mouse_capture_enabled, switch_terminal_modes};

use super::{ActionCtx, populate_side_panel_data};
use crate::clipboard;
use crate::runner::build_settings_entries;
use crate::runner::terminal_io::create_terminal;

async fn apply_module_toggle_setting(
    ctx: &Context,
    app: &mut AppState,
    settings_path: Option<&Path>,
    plugin_id: &str,
    enabled: bool,
) {
    if app.is_running_activity() {
        app.overlay
            .set_setting_toggle(&format!("plugin.{plugin_id}"), !enabled);
        let msg = "当前有正在执行的任务，请等待完成后再切换模块";
        app.push_notice(NoticeLevel::Warn, msg);
        app.set_flash(msg);
        app.overlay
            .refresh_settings(build_settings_entries(ctx, app));
        return;
    }

    let outcome = toggle_spine_module(ctx, settings_path, plugin_id, enabled).await;
    if outcome.ok {
        app.revisions.skills = app.revisions.skills.wrapping_add(1);
        if app.features.side_panel {
            populate_side_panel_data(ctx, app).await;
        }
    }
    app.overlay
        .refresh_settings(build_settings_entries(ctx, app));
    if let Some(flash) = outcome.flash {
        app.set_flash(flash);
    }
    for (level, msg) in outcome.notices {
        app.push_notice(level, msg);
    }
}

impl ActionCtx<'_> {
    fn switch_screen_mode(
        &mut self,
        next_mode: ScreenMode,
        sync_overlay_toggle: bool,
    ) -> Result<bool, std::io::Error> {
        if next_mode == self.app.viewport.screen_mode {
            return Ok(false);
        }
        let previous = self.app.viewport.screen_mode;
        let capture = next_mode == ScreenMode::Fullscreen;
        if previous == ScreenMode::Inline {
            self.terminal.clear_inline_viewport()?;
        }
        // Inline 初始化和 Fullscreen 的 clear 都可能查询光标，不能与 EventStream 并发读 stdin。
        let had_stream = self.term_stream.take().is_some();
        let rebuilt =
            switch_terminal_modes(next_mode, capture).and_then(|()| create_terminal(next_mode));
        if rebuilt.is_err() {
            let _ = switch_terminal_modes(previous, self.app.viewport.mouse_capture_enabled);
        }
        if had_stream {
            *self.term_stream = Some(EventStream::new());
        }
        self.app.selection.clear();
        self.app.item_cache.clear();
        self.app.image_previews.clear();
        *self.terminal = rebuilt?;
        self.app.viewport.screen_mode = next_mode;
        self.app.viewport.mouse_capture_enabled = capture;
        if sync_overlay_toggle {
            self.app
                .overlay
                .set_setting_toggle("ui.mouseCapture", capture);
        }
        if next_mode == ScreenMode::Fullscreen {
            self.app.scroll_to_bottom();
        }
        Ok(true)
    }

    async fn apply_host_setting_change(&mut self, key: &str, value: &str) {
        match key {
            "ui.screenMode" => {
                let next_mode = if value == "inline" {
                    ScreenMode::Inline
                } else {
                    ScreenMode::Fullscreen
                };
                let _ = self.switch_screen_mode(next_mode, true);
            }
            "ui.mouseCapture" => {
                let enabled = value == "true";
                self.app.viewport.mouse_capture_enabled = enabled;
                let _ = set_mouse_capture_enabled(enabled);
            }
            "ui.sidePanelOpen" => {
                if self.app.features.side_panel && self.app.side_panel.open {
                    populate_side_panel_data(self.ctx, self.app).await;
                }
            }
            k if k.starts_with("compaction.") || k.starts_with("sessionTitle.") => {
                apply_runtime_setting_change(self.ctx, key, value);
            }
            _ => {}
        }
    }

    pub(super) fn open_settings(&mut self, initial_query: Option<String>) {
        self.app.pending_settings_model_pick = None;
        let items = crate::runner::build_settings_entries(self.ctx, self.app);
        let save_hint = resolve_global_settings_path()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "~/.mizar/settings.json".to_string());
        self.app
            .overlay
            .open_settings(items, initial_query, save_hint);
    }

    pub(super) async fn apply_setting(&mut self, key: String, value: String) {
        if let Some(plugin_id) = key.strip_prefix("plugin.") {
            let settings_path = resolve_global_settings_path();
            apply_module_toggle_setting(
                self.ctx,
                self.app,
                settings_path.as_deref(),
                plugin_id,
                value == "true",
            )
            .await;
            return;
        }
        self.apply_host_setting_change(&key, &value).await;
        if let Err(err) = persist_setting_change(&key, &value) {
            self.app.push_notice(
                NoticeLevel::Warn,
                format!("配置 `{key}` 已实时生效，但写入 settings.json 失败：{err}"),
            );
        }
    }

    pub(super) fn change_screen_mode(&mut self, next_mode: ScreenMode) {
        match self.switch_screen_mode(next_mode, false) {
            Ok(true) => {
                self.app
                    .set_flash(format!("✓ 视图已切换为 {} (F3 切换)", next_mode.as_str()));
            }
            Ok(false) => {}
            Err(err) => {
                self.app
                    .push_notice(NoticeLevel::Error, format!("切换终端视图失败：{err}"));
            }
        }
    }

    pub(super) fn set_mouse_capture(&mut self, enabled: bool) {
        self.app.viewport.mouse_capture_enabled = enabled;
        if let Err(err) = set_mouse_capture_enabled(enabled) {
            self.app
                .push_notice(NoticeLevel::Error, format!("切换鼠标捕捉失败：{err}"));
        } else if enabled {
            self.app.set_flash("🖱 已启用应用鼠标选区与滚动 (F2 切换)");
        } else {
            self.app
                .set_flash("🖱 已暂停鼠标追踪，终端原生划词复制可用 (F2 恢复)");
        }
    }
}

pub(super) fn open_external_link(app: &mut AppState, raw_url: &str) {
    let Some(clean_url) = sanitize_link_url(raw_url) else {
        app.set_flash("⚠ 已阻止打开不受支持的链接协议");
        return;
    };

    if clipboard::native_unreachable() {
        let _ = copy_to_clipboard(&clean_url);
        app.set_flash("↗ SSH 会话请用终端 Cmd+Click 打开（已复制链接）");
        return;
    }

    let launch_target: std::ffi::OsString = if clean_url
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("file://"))
    {
        let Some(path) = parse_local_file_path(&clean_url) else {
            app.set_flash("⚠ 无效的本地文件链接");
            return;
        };
        if !path.exists() {
            app.set_flash(format!("⚠ 本地文件不存在：{}", path.display()));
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
            app.set_flash(format!("↗ 已打开 {short}"));
        }
        Err(err) => {
            let _ = copy_to_clipboard(&clean_url);
            app.push_notice(
                NoticeLevel::Warn,
                format!("打开链接失败（已复制到剪贴板）：{err}"),
            );
        }
    }
}

fn spawn_system_opener(target: &std::ffi::OsStr) -> std::io::Result<()> {
    use std::process::{Command, Stdio};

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
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
}
