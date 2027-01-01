use mizar_client_core::{ui_format, ui_text};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use cordis::{
    BoxError, BoxFuture, Cleanup, Context, CordisError, DisposableHandle, Fiber, Inject, LogLevel,
    LogSink, Plugin,
};
use mizar_agent_loop::{AgentLoop, AgentLoopContextExt};
use mizar_agent_spine::host::HostOptions;
use mizar_agent_spine::{CliLlmOverride, HandoffContextExt, SpinePluginsContextExt};
use mizar_client::approval::{ApprovalSnapshot, register_approval_hook_with};
use mizar_client::mentions::{FileMentionsConfig, FileMentionsPlugin};
use mizar_client_core::{HostExtensionFlags, InteractionMode, PLUGIN_TUI_EMPHASIS, UiLogFilter};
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
    AppAction, AppState, ApprovalMode, NoticeLevel, SessionSelection, UiEvent,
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
mod tasks;
mod terminal_io;

pub use actions::resume_session_into_app;
pub use mizar_client::events::{
    ActiveTask, ActiveTaskKind, LoopClientMsg, RunController, WaitServicesError,
    subscribe_inbox_events_into, subscribe_session_events, subscribe_session_events_into,
    to_ui_log_record, to_ui_status, to_ui_step_outcome, to_ui_turn_end_reason, wait_for_services,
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
            ..Default::default()
        })
        .ok()
        .and_then(|mut list| list.drain(..).next())
        .map(|h| h.id)?;
    sessions.get_for_resume(&latest_id)
}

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
    pub subagent: mizar_session::delegation::SubagentSettings,
    pub isolated: bool,
    pub workspace: PathBuf,
    pub global_dir: Option<PathBuf>,
    pub settings_path: Option<PathBuf>,
    pub inherited_disabled_plugins: Arc<RwLock<Vec<String>>>,
    pub inherited_disabled_skills: Arc<RwLock<Vec<String>>>,
    pub inherited_disabled_agent_plugins: Arc<RwLock<Vec<String>>>,
    pub host_disabled_plugins: Vec<String>,
    pub host_options: HostOptions,
    pub cli_theme: Option<ThemePreset>,
    pub trust_files: mizar_agent_spine::WorkspaceTrustFiles,
    pub mcp_reload_in_flight: Arc<AtomicBool>,
    pub llm_override: CliLlmOverride,
    pub mock: bool,
    pub max_steps: Option<usize>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub default_provider: Option<String>,
    pub default_model: Option<String>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub model_from_env: bool,
    pub model_from_settings: bool,
    pub reasoning_effort_from_settings: bool,
    pub effort_from_cli: bool,
    pub approval_mode: ApprovalMode,
    pub theme_preset: Option<ThemePreset>,
    pub interaction_mode: InteractionMode,
    pub show_thinking: Option<bool>,
    pub verbose_expanded: Option<bool>,
    pub log_level: UiLogFilter,
    pub side_panel_open: Option<bool>,
    pub mouse_capture: Option<bool>,
    pub resume_session: Option<ResumeTarget>,
    pub sessions_dir: Option<PathBuf>,
    pub restrict_to_workspace: bool,
    pub check_for_updates: bool,
    pub disabled_plugins: Vec<String>,
    pub startup_notices: Vec<(NoticeLevel, String)>,
    pub startup_logs: Arc<std::sync::Mutex<Vec<mizar_client_core::UiLogRecord>>>,
}

impl TuiConfig {
    pub fn new(workspace: impl Into<PathBuf>) -> Self {
        Self {
            workspace: workspace.into(),
            isolated: false,
            global_dir: None,
            settings_path: None,
            subagent: Default::default(),
            inherited_disabled_plugins: Arc::new(RwLock::new(Vec::new())),
            inherited_disabled_skills: Arc::new(RwLock::new(Vec::new())),
            inherited_disabled_agent_plugins: Arc::new(RwLock::new(Vec::new())),
            host_disabled_plugins: Vec::new(),
            host_options: HostOptions::default(),
            cli_theme: None,
            trust_files: Default::default(),
            mcp_reload_in_flight: Arc::new(AtomicBool::new(false)),
            llm_override: CliLlmOverride::default(),
            mock: false,
            max_steps: None,
            provider: None,
            model: None,
            default_provider: None,
            default_model: None,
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
            log_level: UiLogFilter::default(),
            side_panel_open: None,
            mouse_capture: None,
            resume_session: None,
            sessions_dir: None,
            restrict_to_workspace: false,
            check_for_updates: false,
            disabled_plugins: Vec::new(),
            startup_notices: Vec::new(),
            startup_logs: Arc::new(std::sync::Mutex::new(Vec::new())),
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
    pub subagent: mizar_session::delegation::SubagentSettings,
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
    agents: Option<Fiber>,
    agent_settings: mizar_session::delegation::SubagentSettings,
    schedule: Option<Fiber>,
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
            agents: None,
            agent_settings: Default::default(),
            schedule: None,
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
            subagent,
            flags,
            restrict_to_workspace,
            loop_tx,
            active_sid,
            approval_snap,
        } = context;
        let mut changed = false;

        for (handle, wanted, name) in [
            (
                &mut self.agents,
                flags.tui && flags.subagent,
                mizar_subagent::SERVICE_SUBAGENT,
            ),
            (
                &mut self.schedule,
                flags.tui && flags.schedule,
                mizar_schedule::SERVICE_SCHEDULE,
            ),
        ] {
            let changed_config = name == mizar_subagent::SERVICE_SUBAGENT
                && wanted
                && self.agent_settings != subagent;
            if wanted == handle.is_some() && !changed_config {
                continue;
            }
            if let Some(fiber) = handle.take() {
                fiber.dispose().await;
            }
            if wanted {
                let result = if name == mizar_subagent::SERVICE_SUBAGENT {
                    self.agent_settings = subagent.clone();
                    self.scope_ctx
                        .try_plugin(mizar_subagent::SubagentPlugin, subagent.clone())
                } else {
                    self.scope_ctx
                        .try_plugin(mizar_schedule::SchedulePlugin, ())
                };
                match result {
                    Ok(fiber) => {
                        if let Err(err) = fiber.wait_settled().await {
                            warnings.push(format!("{name}: {err}"));
                            fiber.dispose().await;
                        } else {
                            *handle = Some(fiber);
                        }
                    }
                    Err(err) => warnings.push(format!("{name}: {err}")),
                }
            }
            changed = true;
        }
        if changed {
            tasks::refresh(&self.scope_ctx, &app.session_id.clone(), app);
        }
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

fn settings_snapshot_from_app(
    app: &AppState,
    skills: Vec<mizar_client::settings::SkillSettingItem>,
) -> SettingsViewSnapshot {
    SettingsViewSnapshot {
        interaction_mode: app.interaction_mode,
        show_thinking: app.show_thinking,
        verbose_expanded: app.verbose_expanded,
        log_level: app.log_level,
        side_panel_open: app.side_panel.open,
        mouse_capture_enabled: app.viewport.mouse_capture_enabled,
        approval_mode: app.approval_mode,
        default_provider: app.default_provider.clone(),
        default_model: app.default_model.clone(),
        reasoning_effort: app.reasoning_effort,
        theme_preset_id: app.theme_preset.name().to_string(),
        skills,
    }
}

pub fn build_settings_entries(ctx: &Context, app: &AppState) -> Vec<SettingEntry> {
    let mut entries = mizar_client::settings::build_settings_entries(
        ctx,
        &settings_snapshot_from_app(app, Vec::new()),
    );
    if is_linux_console() {
        entries.retain(|entry| entry.key != "ui.mouseCapture");
    }
    entries
}

pub async fn build_settings_entries_async(
    ctx: &Context,
    app: &AppState,
    workspace: &Path,
) -> Vec<SettingEntry> {
    let mut skills = Vec::new();
    if let Some(reg) = ctx.get::<mizar_skills::SkillRegistry>("skills") {
        let disabled: std::collections::HashSet<String> =
            reg.disabled_skills().into_iter().collect();
        let all = reg
            .all_summaries(mizar_skills::SkillLookupOptions {
                cwd: Some(workspace.to_path_buf()),
                ..Default::default()
            })
            .await;
        for s in all {
            if matches!(&s.source, mizar_skills::SkillSource::Other(id) if id.starts_with("plugin:"))
            {
                continue;
            }
            let source = match &s.source {
                mizar_skills::SkillSource::ProjectMizar
                | mizar_skills::SkillSource::ProjectAgents => {
                    ui_text("项目", "project").to_string()
                }
                mizar_skills::SkillSource::UserMizar | mizar_skills::SkillSource::UserAgents => {
                    ui_text("全局", "global").to_string()
                }
                mizar_skills::SkillSource::Custom => ui_text("自定义", "custom").to_string(),
                mizar_skills::SkillSource::Bundled => ui_text("内置", "bundled").to_string(),
                mizar_skills::SkillSource::Runtime => ui_text("运行时", "runtime").to_string(),
                mizar_skills::SkillSource::Other(other) => other.clone(),
            };
            skills.push(mizar_client::settings::SkillSettingItem {
                enabled: !disabled.contains(&s.name),
                name: s.name,
                description: s.description,
                source,
            });
        }
    }
    let mut entries = mizar_client::settings::build_settings_entries(
        ctx,
        &settings_snapshot_from_app(app, skills),
    );
    if is_linux_console() {
        entries.retain(|entry| entry.key != "ui.mouseCapture");
    }
    entries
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
        return AppAction::RefreshSidePanelTools;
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
        let Some(finished_task) = task_state.finish_if_current(
            run_id,
            msg_session_id.as_deref(),
            &app.session_id,
            ActiveTaskKind::AgentRun,
        ) else {
            return AppAction::None;
        };
        let _ = (finished_task, res);
        app.apply_ui_event(event);
        app.can_resume_interrupted_turn =
            AgentLoop::inspect_recoverable_turn(active_session).is_some();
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
    ui_rx: mpsc::UnboundedReceiver<UiEvent>,
    job_changes: mpsc::Receiver<()>,
    skill_changes: watch::Receiver<u64>,
    approval_snap: Arc<RwLock<ApprovalSnapshot>>,
    host_ext: HostExtensionsRuntime,
    _logger_restore: LoggerRestoreGuard,
}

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
            sessions.get_for_resume(target_id).ok_or_else(|| {
                ui_format!(
                    "无法恢复会话 {target_id}。请在父会话中用 /agents 追问子代理。",
                    "Cannot resume session {target_id}. Use /agents in the parent session for subagents."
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

    // Keep pre-step warnings ahead of the first streamed token in the same queue.
    let log_tx = loop_tx.clone();
    ctx.logger().set_handler(move |record| {
        if record.level >= LogLevel::Warn {
            let _ = log_tx.send(LoopClientMsg::Bus(UiEvent::Log(to_ui_log_record(record))));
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
        let bus_tx = loop_tx.clone();
        let _ = subscribe_inbox_events_into(scope_ctx, move |ev| {
            let _ = bus_tx.send(LoopClientMsg::Bus(ev));
        })?;
    }
    if let Ok(agent_loop) = ctx.agent_loop() {
        let active = Arc::clone(&active_sid);
        let sessions_for_wake = Arc::clone(&sessions);
        agent_loop.set_wake_policy(Some(Arc::new(move |session_id: &str| {
            let active_id = active.read().unwrap().clone();
            if active_id == session_id {
                return true;
            }
            // Subagent children finish queued work independently while parent sessions stay foreground-gated.
            sessions_for_wake
                .get_loaded(session_id)
                .is_some_and(|s| s.header().is_subagent())
        })));
        let initial = active_sid.read().unwrap().clone();
        let _ = agent_loop.try_wake(&initial);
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
        app.push_startup_notice(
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
        app.push_startup_notice(lvl, msg);
    }
    if let Some(items) = startup_picker_items {
        if items.is_empty() {
            app.push_startup_notice(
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

    let (job_tx, job_changes) = mpsc::channel(1);
    for event in [
        mizar_subagent::EVENT_SUBAGENT_CHANGED,
        mizar_schedule::EVENT_SCHEDULE_CHANGED,
    ] {
        let tx = job_tx.clone();
        scope_ctx.on(event, move |_: &String| {
            let _ = tx.try_send(());
        })?;
    }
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
    let plugin_warnings = ctx
        .spine_plugins()
        .map(|plugins| plugins.startup_errors())
        .unwrap_or_default();
    for warning in &plugin_warnings {
        app.push_startup_notice(NoticeLevel::Warn, warning.clone());
    }
    for (level, msg) in &config.startup_notices {
        app.push_startup_notice(*level, msg.clone());
    }
    if config.sessions_dir.is_some() && ctx.session_persistence().is_none() {
        app.push_startup_notice(
            NoticeLevel::Error,
            ui_text(
                "会话持久化初始化失败，当前会话未落盘",
                "Storage initialization failed. Session not saved.",
            ),
        );
    }

    app.approval_mode = config.approval_mode;
    app.default_provider = config.default_provider.clone();
    app.default_model = config.default_model.clone();
    app.restrict_to_workspace = config.restrict_to_workspace;
    app.max_steps = config.max_steps;
    app.interaction_mode = config.interaction_mode;
    if let Some(v) = config.show_thinking {
        app.show_thinking = v;
    }
    if let Some(v) = config.verbose_expanded {
        app.verbose_expanded = v;
    }
    app.log_level = config.log_level;
    {
        let buffered: Vec<_> = config
            .startup_logs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain(..)
            .collect();
        for record in buffered {
            // Spine also reports these through startup_errors. Only deduplicate
            // the startup copy; the same warning at runtime is a new event.
            if record.name == "spine-plugins"
                && record.level == mizar_client_core::UiLogLevel::Warn
                && plugin_warnings.contains(&record.message)
            {
                continue;
            }
            if let Some((level, text)) = app.log_notice(&record) {
                app.push_startup_notice(level, text);
            }
        }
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
                subagent: config.subagent.clone(),
                restrict_to_workspace: config.restrict_to_workspace,
                loop_tx: &loop_tx,
                active_sid: &active_sid,
                approval_snap: &approval_snap,
            },
            &mut extension_warnings,
        )
        .await;
    for warning in extension_warnings {
        app.push_startup_notice(NoticeLevel::Warn, warning);
    }

    Ok(BootstrappedTui {
        app,
        active_session,
        active_sid,
        loop_tx,
        loop_rx,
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
    if let Some(schedule) =
        ctx.get::<mizar_schedule::ScheduleRuntime>(mizar_schedule::SERVICE_SCHEDULE)
    {
        schedule.shutdown();
    }
    if let Some(agents) =
        ctx.get::<mizar_subagent::SubagentRuntime>(mizar_subagent::SERVICE_SUBAGENT)
    {
        agents.shutdown().await;
    }
    if let Ok(agent_loop) = ctx.agent_loop() {
        agent_loop.shutdown().await;
    }
    if let Some(jobs) = ctx.get::<mizar_jobs::JobsRuntime>(mizar_jobs::SERVICE_JOBS) {
        jobs.shutdown().await;
    }
    tui_scope.dispose().await;
    loop_res?;

    let persisted = flush_session_on_exit(&ctx, &config, &boot.active_session).await?;
    Ok(TuiExitSummary {
        session_id: boot.app.session_id.clone(),
        persisted,
    })
}
