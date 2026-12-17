//! 异步运行循环：将 Cordis / AgentLoop / Trajectory 事件接入终端界面，并按 `disabledPlugins` 条件挂载客户端与 TUI 扩展。

use mizar_client_core::{ui_format, ui_text};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use cordis::{
    BoxError, BoxFuture, Cleanup, Context, CordisError, DisposableHandle, Fiber, Inject, LogLevel,
    LogSink, Plugin,
};
use mizar_agent_loop::AgentLoop;
use mizar_agent_spine::host::HostOptions;
use mizar_agent_spine::{CliLlmOverride, HandoffContextExt, SpinePluginsContextExt};
use mizar_client::approval::{ApprovalSnapshot, register_approval_hook_with};
use mizar_client::mentions::{FileMentionsConfig, FileMentionsPlugin};
use mizar_client_core::{HostExtensionFlags, InteractionMode, PLUGIN_TUI_EMPHASIS};
use mizar_llm::{LlmContextExt, ReasoningEffort};
use mizar_session::{
    Session, SessionContextExt, SessionListQuery, SessionPersistenceContextExt, SessionStore,
};
use mizar_skills::EVENT_SKILLS_CHANGE;
use mizar_system_prompt::{PromptSection, SystemPromptContextExt};
use mizar_tools::EVENT_TOOLS_CHANGE;
use mizar_tools_coding::EnsureBinFn;
use mizar_tui_ui::TuiFeatures;
use mizar_tui_ui::app::{
    AppAction, AppState, ApprovalMode, NoticeLevel, SessionSelection, UiEvent, UiTurnEndReason,
};
use mizar_tui_ui::emphasis::{EmphasisConfig, reply_guidance_prompt};
use mizar_tui_ui::overlay::{ApprovalDecision, SessionPickerItem, SettingEntry};
use mizar_tui_ui::terminal::{ProgramStatusState, emit_program_status, is_linux_console};
use mizar_tui_ui::theme::ThemePreset;
use std::sync::atomic::AtomicBool;
use tokio::sync::{mpsc, watch};

mod actions;
mod background_jobs;
mod event_loop;
mod hyperlink_backend;
mod job_control;
mod terminal_io;

pub use actions::resume_session_into_app;
pub use mizar_client::events::{
    ActiveTask, ActiveTaskKind, LoopClientMsg, PendingPrompt, RunController, WaitServicesError,
    subscribe_session_events, subscribe_session_events_into, to_ui_log_record, to_ui_status,
    to_ui_step_outcome, to_ui_turn_end_reason, wait_for_services,
};
pub use mizar_client::session_view::{
    SelectionSources, collect_session_picker_items, find_model_in_provider,
    latest_workspace_selection, project_fork_view, project_resume_view, project_session_tree,
    project_session_view, resolve_model_switch, resolve_selection, to_ui_selection,
};
pub use mizar_client::settings::{
    ModuleToggleOutcome, SettingsViewSnapshot, apply_runtime_setting_change,
    persist_setting_change_to, toggle_spine_module,
};

use event_loop::{EventLoopArgs, run_event_loop};
use terminal_io::{handle_term_event_dirty, process_loop_ui_msg_dirty};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResumeTarget {
    Picker,
    LatestInWorkspace,
    Id(String),
}

pub(crate) fn latest_session_in_workspace(
    sessions: &SessionStore,
    workspace: &Path,
) -> Option<Arc<Session>> {
    let latest_id = sessions
        .list_headers(&SessionListQuery {
            cwd: Some(workspace.display().to_string()),
            limit: Some(1),
        })
        .ok()
        .and_then(|mut list| list.drain(..).next())
        .map(|h| h.id)?;
    sessions.get(&latest_id)
}

/// TUI 退出时返回给宿主进程的可恢复会话摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TuiExitSummary {
    pub session_id: String,
    pub persisted: bool,
}

fn shell_quote_arg(raw: &str) -> String {
    if !raw.is_empty()
        && raw.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'/' | b'~' | b':' | b'@')
        })
    {
        return raw.to_string();
    }
    format!("'{}'", raw.replace('\'', "'\\''"))
}

fn resolve_resume_executable(current_exe: Option<&Path>, cwd: Option<&Path>) -> String {
    if let Some(exe) = current_exe {
        let normalized = exe.to_string_lossy().replace('\\', "/");
        let is_cargo_target =
            normalized.contains("/target/debug/") || normalized.contains("/target/release/");
        if is_cargo_target {
            if let Some(cwd_path) = cwd
                && let Ok(rel) = exe.strip_prefix(cwd_path)
            {
                let rel_str = rel.to_string_lossy();
                let dot_rel = if rel_str.starts_with('.') {
                    rel_str.into_owned()
                } else {
                    format!("./{rel_str}")
                };
                return shell_quote_arg(&dot_rel);
            }
            return shell_quote_arg(&exe.display().to_string());
        }
        if let Some(name) = exe.file_name().and_then(|s| s.to_str())
            && !name.trim().is_empty()
        {
            return shell_quote_arg(name);
        }
    }
    "mizar".to_string()
}

/// 根据退出会话信息构造可直接复制执行的 `-s` 恢复命令；未开启持久化或空会话 ID 时返回 `None`。
pub fn format_resume_command(
    summary: &TuiExitSummary,
    flags: &[String],
    exec: bool,
    current_exe: Option<&Path>,
    cwd: Option<&Path>,
) -> Option<String> {
    if !summary.persisted || summary.session_id.trim().is_empty() {
        return None;
    }
    let mut parts = vec![resolve_resume_executable(current_exe, cwd)];
    if exec {
        parts.push("exec".into());
    }
    parts.push("-s".into());
    parts.push(shell_quote_arg(&summary.session_id));
    parts.extend(flags.iter().map(|s| shell_quote_arg(s)));
    if exec {
        parts.push(ui_text("\"继续\"", "\"continue\"").into());
    }
    Some(parts.join(" "))
}

#[derive(Debug, Clone)]
pub struct TuiConfig {
    pub isolated: bool,
    pub workspace: PathBuf,
    pub global_dir: Option<PathBuf>,
    pub settings_path: Option<PathBuf>,
    pub inherited_disabled_plugins: Arc<RwLock<Vec<String>>>,
    pub host_disabled_plugins: Vec<String>,
    pub host_options: HostOptions,
    pub cli_theme: Option<ThemePreset>,
    pub mcp_reload_in_flight: Arc<AtomicBool>,
    pub llm_override: CliLlmOverride,
    pub mock: bool,
    pub max_steps: Option<usize>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<ReasoningEffort>,
    /// CLI、环境变量或 mock 显式指定路由时，覆盖会话记录。
    pub model_from_env: bool,
    /// 模型是否由 `settings.json` 的 `defaultModel` 指定（优先级低于会话记录）。
    pub model_from_settings: bool,
    /// 强度是否由 `settings.json` 的 `reasoningEffort` 指定（优先级低于会话记录）。
    pub reasoning_effort_from_settings: bool,
    pub effort_from_cli: bool,
    pub approval_mode: ApprovalMode,
    pub theme_preset: Option<ThemePreset>,
    pub interaction_mode: InteractionMode,
    pub show_thinking: Option<bool>,
    pub verbose_expanded: Option<bool>,
    pub show_diagnostics: Option<bool>,
    pub side_panel_open: Option<bool>,
    pub mouse_capture: Option<bool>,
    pub resume_session: Option<ResumeTarget>,
    pub sessions_dir: Option<PathBuf>,
    pub restrict_to_workspace: bool,
    pub check_for_updates: bool,
    pub disabled_plugins: Vec<String>,
    pub startup_notices: Vec<(NoticeLevel, String)>,
}

impl TuiConfig {
    pub fn new(workspace: impl Into<PathBuf>) -> Self {
        Self {
            workspace: workspace.into(),
            isolated: false,
            global_dir: None,
            settings_path: None,
            inherited_disabled_plugins: Arc::new(RwLock::new(Vec::new())),
            host_disabled_plugins: Vec::new(),
            host_options: HostOptions::default(),
            cli_theme: None,
            mcp_reload_in_flight: Arc::new(AtomicBool::new(false)),
            llm_override: CliLlmOverride::default(),
            mock: false,
            max_steps: None,
            provider: None,
            model: None,
            reasoning_effort: None,
            model_from_env: false,
            model_from_settings: false,
            reasoning_effort_from_settings: false,
            effort_from_cli: false,
            approval_mode: ApprovalMode::Auto,
            theme_preset: None,
            interaction_mode: InteractionMode::default(),
            show_thinking: None,
            verbose_expanded: None,
            show_diagnostics: None,
            side_panel_open: None,
            mouse_capture: None,
            resume_session: None,
            sessions_dir: None,
            restrict_to_workspace: false,
            check_for_updates: false,
            disabled_plugins: Vec::new(),
            startup_notices: Vec::new(),
        }
    }
}

struct LoggerRestoreGuard {
    ctx: Context,
}

impl Drop for LoggerRestoreGuard {
    fn drop(&mut self) {
        self.ctx.logger().set_sink(LogSink::Stdio);
    }
}

pub(crate) struct HostExtensionReloadContext<'a> {
    pub flags: HostExtensionFlags,
    pub restrict_to_workspace: bool,
    pub loop_tx: &'a mpsc::UnboundedSender<LoopClientMsg>,
    pub active_sid: &'a Arc<RwLock<String>>,
    pub approval_snap: &'a Arc<RwLock<ApprovalSnapshot>>,
}

pub(crate) struct HostExtensionsRuntime {
    scope_ctx: Context,
    workspace: PathBuf,
    restrict_to_workspace: bool,
    emphasis: Option<Fiber>,
    file_mentions: Option<Fiber>,
    approval_gate: Option<DisposableHandle>,
}

impl HostExtensionsRuntime {
    pub(crate) fn new(scope_ctx: Context, workspace: PathBuf, restrict_to_workspace: bool) -> Self {
        Self {
            scope_ctx,
            workspace,
            restrict_to_workspace,
            emphasis: None,
            file_mentions: None,
            approval_gate: None,
        }
    }

    pub(crate) async fn reconcile(
        &mut self,
        app: &mut AppState,
        context: HostExtensionReloadContext<'_>,
        warnings: &mut Vec<String>,
    ) -> bool {
        let HostExtensionReloadContext {
            flags,
            restrict_to_workspace,
            loop_tx,
            active_sid,
            approval_snap,
        } = context;
        let mut changed = false;

        let emphasis_wanted =
            flags.tui && flags.tui_emphasis && self.scope_ctx.system_prompt().is_ok();
        if emphasis_wanted != self.emphasis.is_some() {
            if let Some(fiber) = self.emphasis.take() {
                fiber.dispose().await;
            }
            if emphasis_wanted {
                match self.scope_ctx.try_plugin(TuiEmphasisPlugin, app.emphasis) {
                    Ok(fiber) => {
                        if let Err(err) = fiber.wait_settled().await {
                            warnings.push(format!("tui-emphasis: {err}"));
                            fiber.dispose().await;
                        } else {
                            self.emphasis = Some(fiber);
                        }
                    }
                    Err(err) => warnings.push(format!("tui-emphasis: {err}")),
                }
            }
            changed = true;
        }

        let restrict_changed = self.restrict_to_workspace != restrict_to_workspace;
        let file_mentions_wanted = flags.file_mentions;
        if file_mentions_wanted != self.file_mentions.is_some()
            || (file_mentions_wanted && restrict_changed)
        {
            if let Some(fiber) = self.file_mentions.take() {
                fiber.dispose().await;
            }
            if file_mentions_wanted {
                let mention_tx = loop_tx.clone();
                let config = FileMentionsConfig::with_callback(
                    self.workspace.clone(),
                    restrict_to_workspace,
                    move |ev| {
                        let _ = mention_tx.send(LoopClientMsg::Bus(ev));
                    },
                );
                match self.scope_ctx.try_plugin(FileMentionsPlugin, config) {
                    Ok(fiber) => {
                        if let Err(err) = fiber.wait_settled().await {
                            warnings.push(format!("file-mentions: {err}"));
                            fiber.dispose().await;
                        } else {
                            self.file_mentions = Some(fiber);
                        }
                    }
                    Err(err) => warnings.push(format!("file-mentions: {err}")),
                }
            }
            changed = true;
        }
        self.restrict_to_workspace = restrict_to_workspace;

        let approvals_wanted = flags.approval_gate;
        if approvals_wanted != self.approval_gate.is_some() {
            if let Some(handle) = self.approval_gate.take() {
                handle.dispose().await;
            }
            if approvals_wanted {
                let approval_tx = loop_tx.clone();
                match register_approval_hook_with(
                    &self.scope_ctx,
                    Arc::clone(active_sid),
                    Arc::clone(approval_snap),
                    move |ev| {
                        let _ = approval_tx.send(LoopClientMsg::Bus(ev));
                    },
                ) {
                    Ok(handle) => self.approval_gate = Some(handle),
                    Err(err) => warnings.push(format!("approval-gate: {err}")),
                }
            }
            changed = true;
        }

        changed
    }
}

/// 将交互式 TUI 回复视觉语法提示段挂载到系统提示词注册表。
pub fn mount_reply_guidance_section(
    ctx: &Context,
    emphasis: &EmphasisConfig,
) -> Result<Option<Cleanup>, CordisError> {
    let Ok(sp) = ctx.system_prompt() else {
        return Ok(None);
    };
    if !(emphasis.enabled && emphasis.guidance) {
        return Ok(None);
    }
    let prompt = reply_guidance_prompt();
    Ok(Some(sp.section(PromptSection::new(
        "tui_reply_guidance",
        50,
        move || Some(prompt.clone()),
    ))))
}

/// 官方 TUI 回复视觉语法提示段 Cordis 插件（依赖 `systemPrompt`，卸载时自动清理段落）。
#[derive(Default, Clone, Copy)]
pub struct TuiEmphasisPlugin;

impl Plugin for TuiEmphasisPlugin {
    type Config = EmphasisConfig;

    fn name(&self) -> Option<&str> {
        Some(PLUGIN_TUI_EMPHASIS)
    }

    fn inject(&self) -> Inject {
        Inject::from(["systemPrompt"])
    }

    fn apply(
        &self,
        ctx: Context,
        config: Self::Config,
    ) -> BoxFuture<'static, Result<Option<Cleanup>, BoxError>> {
        Box::pin(async move {
            let _ = ctx.system_prompt()?;
            let c = ctx.clone();
            ctx.effect("mizar-tui-emphasis", move || {
                mount_reply_guidance_section(&c, &config)
            })?;
            Ok(None)
        })
    }
}

/// 构造 `/session` 命令的只读会话身份与账目报告（`TuiConfig` + `AppState` 薄包装）。
pub fn build_session_info_report(
    ctx: &Context,
    config: &TuiConfig,
    session: &Session,
    app: &AppState,
) -> String {
    mizar_client::session_view::build_session_info_report(
        ctx,
        session,
        config.sessions_dir.as_deref(),
        app.active_context_window(),
        app.metrics.last_prompt_tokens,
        &app.side_panel_data.context,
    )
}

// 启动与会话选择器共用同一套优先级，避免继承上一个会话的临时选择。
fn apply_selection(
    ctx: &Context,
    config: &TuiConfig,
    app: &mut AppState,
    sessions: &SessionStore,
    active_session: &Session,
    resumed: bool,
) -> bool {
    let sources = SelectionSources {
        model_from_env: config.model_from_env,
        model_from_settings: config.model_from_settings,
        reasoning_effort_from_settings: config.reasoning_effort_from_settings,
        effort_from_cli: config.effort_from_cli,
        startup: SessionSelection {
            provider: config.provider.clone(),
            model: config.model.clone(),
            reasoning_effort: config.reasoning_effort,
        },
        session: resumed
            .then(|| active_session.latest_selection())
            .flatten()
            .map(to_ui_selection),
        latest_workspace: if resumed {
            None
        } else {
            latest_workspace_selection(sessions, &config.workspace).map(to_ui_selection)
        },
    };
    let resolved = resolve_selection(&sources, resumed);
    let inherited = resolved.is_some();
    let selection = resolved.unwrap_or(sources.startup);
    app.provider = selection.provider;
    app.model = selection.model.or_else(|| {
        let provider = app.provider.as_deref()?;
        ctx.llm()
            .ok()?
            .model_route(Some(provider), None)?
            .model
            .map(|model| model.id)
    });
    app.reasoning_effort = selection.reasoning_effort;
    inherited
}

fn settings_snapshot_from_app(app: &AppState) -> SettingsViewSnapshot {
    SettingsViewSnapshot {
        interaction_mode: app.interaction_mode,
        show_thinking: app.show_thinking,
        verbose_expanded: app.verbose_expanded,
        show_diagnostics: app.show_diagnostics,
        side_panel_open: app.side_panel.open,
        mouse_capture_enabled: app.viewport.mouse_capture_enabled,
        approval_mode: app.approval_mode,
        reasoning_effort: app.reasoning_effort,
        theme_preset_id: app.theme_preset.name().to_string(),
    }
}

/// 基于 `AppState` 与 Cordis 运行时服务状态构建 `/settings` 条目列表（薄包装）。
pub fn build_settings_entries(ctx: &Context, app: &AppState) -> Vec<SettingEntry> {
    let mut entries =
        mizar_client::settings::build_settings_entries(ctx, &settings_snapshot_from_app(app));
    if is_linux_console() {
        entries.retain(|entry| entry.key != "ui.mouseCapture");
    }
    entries
}

fn pending_prompt_into_action(prompt: PendingPrompt) -> AppAction {
    if prompt.images.is_empty() {
        AppAction::SubmitPrompt(prompt.text)
    } else {
        AppAction::SubmitPromptWithImages {
            text: prompt.text,
            images: prompt.images,
        }
    }
}

pub(super) fn process_loop_ui_msg(
    app: &mut AppState,
    active_session: &Session,
    task_state: &mut RunController,
    msg: LoopClientMsg,
) -> AppAction {
    let (run_id, msg_session_id, event) = match msg {
        LoopClientMsg::Bus(event) => (None, None, event),
        LoopClientMsg::Task {
            run_id,
            session_id,
            event,
        } => {
            if !matches!(
                event,
                UiEvent::LocalBashFinished { .. }
                    | UiEvent::HandoffFinished { .. }
                    | UiEvent::RunFinished(_)
            ) && !task_state.is_current(run_id, &session_id, &app.session_id)
            {
                return AppAction::None;
            }
            (Some(run_id), Some(session_id), event)
        }
    };

    if matches!(event, UiEvent::ToolsUpdated) {
        return if app.features.side_panel {
            AppAction::RefreshSidePanelTools
        } else {
            AppAction::None
        };
    }

    if matches!(
        event,
        UiEvent::LocalBashFinished { .. } | UiEvent::HandoffFinished { .. }
    ) {
        let kind = match event {
            UiEvent::LocalBashFinished { .. } => Some(ActiveTaskKind::LocalBash),
            UiEvent::HandoffFinished {
                is_manual: true, ..
            } => Some(ActiveTaskKind::ManualHandoff),
            _ => None,
        };
        if let Some(kind) = kind
            && task_state
                .finish_if_current(run_id, msg_session_id.as_deref(), &app.session_id, kind)
                .is_none()
        {
            return AppAction::None;
        }
        app.apply_ui_event(event);
        app.can_resume_interrupted_turn =
            AgentLoop::inspect_recoverable_turn(active_session).is_some();
        return AppAction::RefreshSidePanelData;
    }

    if let UiEvent::RunFinished(ref res) = event {
        let Some(mut finished_task) = task_state.finish_if_current(
            run_id,
            msg_session_id.as_deref(),
            &app.session_id,
            ActiveTaskKind::AgentRun,
        ) else {
            return AppAction::None;
        };
        let was_aborted = finished_task.user_cancelled
            || res.as_ref().is_err_and(|e| e.contains("request aborted"))
            || matches!(app.last_turn_end_reason, Some(UiTurnEndReason::Cancelled));
        let is_ok = res.is_ok();
        let turn_completed = is_ok
            && matches!(
                app.last_turn_end_reason,
                None | Some(UiTurnEndReason::Completed)
            );
        app.apply_ui_event(event);
        app.pending_steers = 0;
        app.can_resume_interrupted_turn =
            AgentLoop::inspect_recoverable_turn(active_session).is_some();

        if let Some(deferred) = finished_task.deferred_prompt.take() {
            if !was_aborted && turn_completed {
                app.push_user_message(&deferred.text);
                return pending_prompt_into_action(deferred);
            }
            let labeled = deferred
                .images
                .into_iter()
                .enumerate()
                .map(|(idx, img)| (format!("[image #{}]", idx + 1), img))
                .collect();
            app.queue.enqueue_front(deferred.text, labeled);
        }
        if !was_aborted
            && turn_completed
            && let Some(next) = app.dequeue_next()
        {
            if !next.images.is_empty() && !app.active_model_supports_images() {
                app.input.restore_queued_draft(next.text, next.images);
                app.reject_unsupported_images_notice();
                return AppAction::RefreshSidePanelData;
            }
            app.push_user_message(&next.text);
            let images = next.images.into_iter().map(|(_, img)| img).collect();
            return pending_prompt_into_action(PendingPrompt::with_images(next.text, images));
        }
        if !was_aborted && !turn_completed && !app.queue.is_empty() {
            app.push_notice(
                NoticeLevel::Warn,
                ui_format!(
                    "上一轮未正常结束，已保留 {} 条排队消息",
                    "Last turn incomplete. Kept {} queued messages.",
                    app.queue.len()
                ),
            );
        }
        return AppAction::RefreshSidePanelData;
    }

    app.apply_ui_event(event);
    AppAction::None
}

pub fn interactive_bin_resolver(ctx: &Context) -> EnsureBinFn {
    let logger = ctx.logger_named("install-tools");
    Arc::new(move |name| {
        let logger = logger.clone();
        Box::pin(async move {
            match crate::tools_manager::ensure_tool(name).await {
                Ok(tool) => {
                    logger.info(format!("{name} [{}] {}", tool.source, tool.path.display()));
                    Some(tool.path)
                }
                Err(err) => {
                    logger.warn(format!("{name}：{err}"));
                    None
                }
            }
        })
    })
}

fn drain_term_events(
    app: &mut AppState,
    first: std::io::Result<termina::Event>,
    session: &terminal_io::TerminalSession,
) -> (AppAction, bool) {
    let mut event = first;
    let mut dirty = false;
    loop {
        match event {
            Ok(ev) => {
                let (action, changed) = handle_term_event_dirty(app, ev, session);
                dirty |= changed;
                if action != AppAction::None {
                    return (action, dirty);
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => break,
            Err(err) => {
                // 终端断开后无法再显示错误提示，走正常退出流程以取消任务、刷新会话。
                mizar_tui_ui::terminal::log_job_control_event(
                    "terminal_read_failed",
                    serde_json::json!({"error": err.to_string()}),
                );
                return (AppAction::Quit, false);
            }
        }
        event = match session.reader.poll(Some(Duration::ZERO), |_| true) {
            Ok(false) => break,
            Ok(true) => session.reader.read(|_| true),
            Err(err) => Err(err),
        };
    }
    (AppAction::None, dirty)
}

fn drain_ui_channel<T>(
    app: &mut AppState,
    active_session: &Session,
    task_state: &mut RunController,
    first: Option<T>,
    rx: &mut mpsc::UnboundedReceiver<T>,
    mut to_msg: impl FnMut(T) -> LoopClientMsg,
) -> (AppAction, bool) {
    let Some(first) = first else {
        return (AppAction::Quit, true);
    };
    let (mut next_action, mut dirty) =
        process_loop_ui_msg_dirty(app, active_session, task_state, to_msg(first));
    // 把缓冲区积压的 delta 一次性排空，降低高并发流式输出时的重绘次数
    while next_action == AppAction::None
        && let Ok(more) = rx.try_recv()
    {
        let (act, ev_dirty) =
            process_loop_ui_msg_dirty(app, active_session, task_state, to_msg(more));
        dirty |= ev_dirty;
        if act != AppAction::None {
            next_action = act;
            break;
        }
    }
    (next_action, dirty)
}

struct BootstrappedTui {
    app: AppState,
    active_session: Arc<Session>,
    active_sid: Arc<RwLock<String>>,
    loop_tx: mpsc::UnboundedSender<LoopClientMsg>,
    loop_rx: mpsc::UnboundedReceiver<LoopClientMsg>,
    ui_tx: mpsc::UnboundedSender<UiEvent>,
    ui_rx: mpsc::UnboundedReceiver<UiEvent>,
    job_changes: mpsc::Receiver<()>,
    skill_changes: watch::Receiver<u64>,
    approval_snap: Arc<RwLock<ApprovalSnapshot>>,
    host_ext: HostExtensionsRuntime,
    _logger_restore: LoggerRestoreGuard,
}

/// 在子 Fiber 作用域 `scope_ctx` 上初始化会话、装配 `AppState` 并挂载全部短寿命订阅与 TUI 扩展插件。
async fn bootstrap_tui_session(
    ctx: &Context,
    scope_ctx: &Context,
    config: &TuiConfig,
    ext_flags: &HostExtensionFlags,
) -> Result<BootstrappedTui, Box<dyn std::error::Error>> {
    wait_for_services(ctx).await?;
    let sessions = ctx.sessions()?;
    let mut resume_notice: Option<(NoticeLevel, String)> = None;
    let mut startup_picker_items: Option<Vec<SessionPickerItem>> = None;
    let (initial_session, resumed) = match &config.resume_session {
        Some(ResumeTarget::Picker) => {
            startup_picker_items = Some(collect_session_picker_items(&sessions));
            (sessions.create(None), false)
        }
        Some(ResumeTarget::Id(target_id)) => (
            sessions.get(target_id).ok_or_else(|| {
                ui_format!(
                    "未找到历史会话 {target_id}",
                    "Session not found: {target_id}"
                )
            })?,
            true,
        ),
        Some(ResumeTarget::LatestInWorkspace) => {
            if let Some(found) = latest_session_in_workspace(&sessions, &config.workspace) {
                (found, true)
            } else {
                resume_notice = Some((
                    NoticeLevel::Info,
                    ui_text(
                        "当前工作区暂无可恢复的历史会话，已开启新会话",
                        "No sessions in this workspace. Started a new one.",
                    )
                    .to_string(),
                ));
                (sessions.create(None), false)
            }
        }
        None => (sessions.create(None), false),
    };
    let providers = ctx.llm().map(|l| l.provider_infos()).unwrap_or_default();

    let (loop_tx, loop_rx) = mpsc::unbounded_channel::<LoopClientMsg>();
    let (ui_tx, ui_rx) = mpsc::unbounded_channel::<UiEvent>();

    // 重定向 Cordis 日志，确保任何插件输出都不会污染终端 stdout
    let log_tx = ui_tx.clone();
    ctx.logger().set_handler(move |record| {
        if record.level >= LogLevel::Warn {
            let _ = log_tx.send(UiEvent::Log(to_ui_log_record(record)));
        }
    });
    let logger_restore = LoggerRestoreGuard { ctx: ctx.clone() };

    let active_session = Arc::clone(&initial_session);
    let active_sid = Arc::new(RwLock::new(active_session.id.clone()));
    {
        let bus_tx = loop_tx.clone();
        let _ = subscribe_session_events_into(scope_ctx, Arc::clone(&active_sid), move |ev| {
            let _ = bus_tx.send(LoopClientMsg::Bus(ev));
        })?;
    }

    let mut app = AppState::new(
        config.workspace.clone(),
        active_session.id.clone(),
        providers,
        config.provider.clone(),
        config.model.clone(),
        None,
    );
    if let Ok(handoff) = ctx.handoff() {
        let cfg = handoff.config();
        app.context_window_override = cfg.context_window_override;
        app.default_context_window = cfg.default_context_window;
    }
    app.session_title = active_session.header().title;
    app.set_features(TuiFeatures::from(ext_flags));

    if apply_selection(ctx, config, &mut app, &sessions, &active_session, resumed) {
        app.push_notice(
            NoticeLevel::Info,
            ui_format!(
                "已沿用{}的模型与思考强度：{}",
                "Using model and effort from {}: {}",
                if resumed {
                    ui_text("本会话记录", "this session")
                } else {
                    ui_text("上次会话", "the last session")
                },
                app.active_model_label()
            ),
        );
    }

    if resumed {
        app.restore_session_view(project_resume_view(&active_session));
    }
    if let Some((lvl, msg)) = resume_notice {
        app.push_notice(lvl, msg);
    }
    if let Some(items) = startup_picker_items {
        if items.is_empty() {
            app.push_notice(
                NoticeLevel::Info,
                ui_text(
                    "暂无可恢复的历史会话，已开启新会话",
                    "No sessions found. Started a new one.",
                ),
            );
        } else {
            app.overlay.open_session_picker(items);
        }
    }

    // 仅唤醒 UI。刷新时按当前会话实例读取快照，合并同一批任务的通知。
    let (job_tx, job_changes) = mpsc::channel(1);
    for event in [
        mizar_jobs::EVENT_JOB_STARTED,
        mizar_jobs::EVENT_JOB_FINISHED,
    ] {
        let tx = job_tx.clone();
        let _ = scope_ctx.on(event, move |_: &mizar_jobs::JobEventPayload| {
            let _ = tx.try_send(());
        })?;
    }
    let (skills_changed, skill_changes) = watch::channel(0_u64);
    let _ = scope_ctx.on_signal(EVENT_SKILLS_CHANGE, move || {
        skills_changed.send_modify(|rev| *rev = rev.wrapping_add(1));
    })?;
    {
        let tx_tools = ui_tx.clone();
        let _ = scope_ctx.on_signal(EVENT_TOOLS_CHANGE, move || {
            let _ = job_tx.try_send(());
            let _ = tx_tools.send(UiEvent::ToolsUpdated);
        })?;
    }
    if let Ok(plugins) = ctx.spine_plugins() {
        for err_msg in plugins.startup_errors() {
            app.push_notice(NoticeLevel::Warn, err_msg);
        }
    }
    for (level, msg) in &config.startup_notices {
        app.push_notice(*level, msg.clone());
    }
    if config.sessions_dir.is_some() && ctx.session_persistence().is_none() {
        app.push_notice(
            NoticeLevel::Error,
            ui_text(
                "会话持久化初始化失败，当前会话未落盘",
                "Storage initialization failed. Session not saved.",
            ),
        );
    }

    app.approval_mode = config.approval_mode;
    app.restrict_to_workspace = config.restrict_to_workspace;
    app.max_steps = config.max_steps;
    app.interaction_mode = config.interaction_mode;
    if let Some(v) = config.show_thinking {
        app.show_thinking = v;
    }
    if let Some(v) = config.verbose_expanded {
        app.verbose_expanded = v;
    }
    if let Some(v) = config.show_diagnostics {
        app.show_diagnostics = v;
    }
    if let Some(v) = config.side_panel_open {
        app.side_panel.open = v && app.features.side_panel;
    }
    if !app.features.side_panel {
        app.side_panel.open = false;
    }
    app.viewport.mouse_capture_enabled =
        !is_linux_console() && config.mouse_capture.unwrap_or(true);
    if let Some(preset) = config.theme_preset {
        app.set_theme_preset(preset);
    }

    // 共享审批快照（供 tools/pre-execute 异步瀑布流无锁读取当前审批策略）
    let approval_snap = Arc::new(RwLock::new(ApprovalSnapshot {
        mode: app.approval_mode,
        always_allowed: app.always_allowed_tools.clone(),
    }));
    let mut host_ext = HostExtensionsRuntime::new(
        scope_ctx.clone(),
        config.workspace.clone(),
        config.restrict_to_workspace,
    );
    let mut extension_warnings = Vec::new();
    host_ext
        .reconcile(
            &mut app,
            HostExtensionReloadContext {
                flags: ext_flags.clone(),
                restrict_to_workspace: config.restrict_to_workspace,
                loop_tx: &loop_tx,
                active_sid: &active_sid,
                approval_snap: &approval_snap,
            },
            &mut extension_warnings,
        )
        .await;
    for warning in extension_warnings {
        app.push_notice(NoticeLevel::Warn, warning);
    }

    Ok(BootstrappedTui {
        app,
        active_session,
        active_sid,
        loop_tx,
        loop_rx,
        ui_tx,
        ui_rx,
        job_changes,
        skill_changes,
        approval_snap,
        host_ext,
        _logger_restore: logger_restore,
    })
}

async fn flush_session_on_exit(
    ctx: &Context,
    config: &TuiConfig,
    active_session: &Session,
) -> Result<bool, Box<dyn std::error::Error>> {
    if let Some(backend) = ctx.session_persistence() {
        let flush_res = backend.flush_async(None).await;
        let err_msg = flush_res
            .err()
            .map(|e| e.to_string())
            .or_else(|| backend.last_error());
        if let Some(err) = err_msg {
            return Err(
                ui_format!("会话持久化落盘失败：{err}", "Could not save session: {err}").into(),
            );
        }
        let header = active_session.header();
        Ok(header.event_count > 0 || header.parent_id.is_some())
    } else {
        if config.sessions_dir.is_some() {
            eprintln!(
                "{}",
                ui_text(
                    "error: 会话持久化初始化失败，当前会话未落盘",
                    "error: Storage initialization failed. Session not saved."
                )
            );
        }
        Ok(false)
    }
}

/// 在已装配 `AgentSpinePlugin` 与模型适配器的 `Context` 上启动 TUI，并在恢复终端后返回当前会话摘要。
pub async fn run_tui_with_summary(
    ctx: Context,
    config: TuiConfig,
) -> Result<TuiExitSummary, Box<dyn std::error::Error>> {
    use mizar_client_core::{UiLanguage, init_ui_language};
    let language = match std::env::var("MIZAR_TUI_LANG").as_deref() {
        Ok("zh") => UiLanguage::Chinese,
        Ok("en") => UiLanguage::English,
        _ if is_linux_console() => UiLanguage::English,
        _ => UiLanguage::Chinese,
    };
    init_ui_language(language);
    let ext_flags = HostExtensionFlags::from_disabled_plugins(&config.disabled_plugins);
    if !ext_flags.tui {
        return Err(ui_text(
            "TUI 已被配置 disabledPlugins 中的 \"tui\" 禁用",
            "TUI disabled by disabledPlugins",
        )
        .into());
    }

    let tui_scope = ctx.try_scope("tui-session")?;
    let scope_ctx = tui_scope.ctx();

    let mut boot = match bootstrap_tui_session(&ctx, &scope_ctx, &config, &ext_flags).await {
        Ok(boot) => boot,
        Err(err) => {
            tui_scope.dispose().await;
            return Err(err);
        }
    };

    let mut task_state = RunController::default();
    let loop_res = run_event_loop(EventLoopArgs {
        ctx: &ctx,
        config: &config,
        app: &mut boot.app,
        active_session: &mut boot.active_session,
        active_sid: &boot.active_sid,
        loop_tx: &boot.loop_tx,
        loop_rx: &mut boot.loop_rx,
        ui_tx: &boot.ui_tx,
        ui_rx: &mut boot.ui_rx,
        job_changes: &mut boot.job_changes,
        skill_changes: &mut boot.skill_changes,
        approval_snap: &boot.approval_snap,
        host_ext: &mut boot.host_ext,
        task_state: &mut task_state,
    })
    .await;

    boot.app
        .overlay
        .resolve_all_approvals(ApprovalDecision::Deny);
    emit_program_status(ProgramStatusState::Idle, None, None);
    task_state.abort_for_session_switch();
    tui_scope.dispose().await;
    loop_res?;

    let persisted = flush_session_on_exit(&ctx, &config, &boot.active_session).await?;
    Ok(TuiExitSummary {
        session_id: boot.app.session_id.clone(),
        persisted,
    })
}
