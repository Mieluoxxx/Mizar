//! Thin coordinator delegating subagent turns to `mizar-agent-loop`
//! over persisted child sessions owned by a parent conversation.
mod workspace;
use cordis::{BoxError, BoxFuture, Cleanup, Context, Inject, Plugin};
mod activity;
pub use activity::{Activity, ActivityLog, Operation, ToolActivity};
use mizar_agent_loop::{
    AgentLoop, AgentRetryEvent, AgentStepStartEvent, AgentTextDeltaEvent, AgentToolCallEvent,
    AgentToolResultEvent, AgentToolUpdateEvent, AgentTurnEndEvent, AgentTurnSettlingEvent,
    AgentUsageEvent, EVENT_AGENT_RETRY, EVENT_AGENT_STEP_START, EVENT_AGENT_TEXT_DELTA,
    EVENT_AGENT_TOOL_CALL, EVENT_AGENT_TOOL_RESULT, EVENT_AGENT_TOOL_UPDATE, EVENT_AGENT_TURN_END,
    EVENT_AGENT_TURN_SETTLING, EVENT_AGENT_USAGE, InboxMessage, TurnEndReason,
};
use mizar_llm::{LlmRuntime, ModelInfo, ReasoningEffort};
use mizar_session::delegation::{Delegation, SubagentMode, SubagentSettings, WorkspaceKind};
use mizar_session::{
    EVENT_SESSION_UNLOADED, Session, SessionCreateOptions, SessionHeader, SessionListQuery,
    SessionSelection, SessionStore, SessionUnloadedPayload,
};
use mizar_tools::{ToolDefinition, ToolExposure, ToolOutput, ToolRuntime, ToolsContextExt};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio_util::sync::CancellationToken;
pub use workspace::SpawnOptions;

pub const SERVICE_SUBAGENT: &str = "subagent";
pub const EVENT_SUBAGENT_CHANGED: &str = "subagent/changed";
const MAX_ACTIVE: usize = 128;
const MAX_PROMPT_BYTES: usize = 32768;
const MAX_DETAIL_BYTES: usize = 8192;
const MAX_REPORT_CHARS: usize = 8192;
const MAX_TITLE_CHARS: usize = 96;

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentState {
    Running,
    Completed,
    Interrupted,
    Cancelled,
    Failed,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentInfo {
    pub id: String,
    pub task: String,
    pub status: AgentState,
    pub action: String,
    pub model: String,
    pub tokens: u64,
    pub elapsed_ms: u64,
    pub detail: ActivityLog,
    #[serde(flatten)]
    pub delegation: Delegation,
    pub cwd: Option<String>,
    pub changed_files: Vec<String>,
}

struct LiveChild {
    owner_id: String,
    info: SubagentInfo,
    start: Instant,
    active: bool,
    stop_requested: bool,
    checkpoint: Option<(u64, Result<String, String>)>,
}

impl LiveChild {
    fn snapshot(&self) -> SubagentInfo {
        let mut info = self.info.clone();
        if self.active {
            info.elapsed_ms = self.start.elapsed().as_millis() as u64;
        }
        info
    }
}

#[derive(Default)]
struct State {
    workers: HashMap<String, LiveChild>,
    pending_sends: HashMap<String, std::sync::Weak<CancellationToken>>,
    // Outlives the worker: a resumed session must wait even after the old instance is gone.
    layer_ops: HashMap<String, CancellationToken>,
    closed: bool,
}

impl State {
    // Reserve synchronously, including from unload callbacks, before scheduling the subprocess.
    fn layer_operation(
        &mut self,
        id: &str,
    ) -> impl Future<Output = tokio_util::sync::DropGuard> + use<> {
        self.layer_ops.retain(|_, done| !done.is_cancelled());
        let done = CancellationToken::new();
        let previous = self.layer_ops.insert(id.to_owned(), done.clone());
        let release = done.drop_guard();
        async move {
            if let Some(previous) = previous {
                previous.cancelled().await;
            }
            release
        }
    }
}

fn truncate_tail_bytes(buf: &mut String, max_bytes: usize) {
    if buf.len() > max_bytes {
        let cut = buf.ceil_char_boundary(buf.len() - max_bytes);
        buf.drain(..cut);
    }
}

fn summarize_task(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(MAX_TITLE_CHARS)
        .collect()
}

fn format_selection(sel: &SessionSelection) -> String {
    format_route(sel.provider.as_deref(), sel.model.as_deref())
}

fn format_route(provider: Option<&str>, model: Option<&str>) -> String {
    match (provider, model) {
        (Some(p), Some(m)) if !p.is_empty() && !m.is_empty() => format!("{p}/{m}"),
        (_, Some(m)) if !m.is_empty() => m.to_owned(),
        (Some(p), _) if !p.is_empty() => p.to_owned(),
        _ => String::new(),
    }
}

fn format_efforts(efforts: &[ReasoningEffort]) -> String {
    efforts
        .iter()
        .map(|e| e.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

fn format_turn_error(message: &str, ev: &AgentTurnEndEvent) -> String {
    let mut parts = Vec::new();
    if let Some(diag) = &ev.error_detail {
        parts.push(diag.format_for_model());
    } else if !message.trim().is_empty() {
        parts.push(message.trim().to_owned());
    } else {
        parts.push("error".to_owned());
    }
    if !ev.text.trim().is_empty() && ev.text.trim() != message.trim() {
        parts.push(ev.text.trim().to_owned());
    }
    parts.join("\n")
}

fn truncate_report(text: &str) -> String {
    if text.chars().count() > MAX_REPORT_CHARS {
        format!(
            "{}\n[Report truncated. Use subagent status for details.]",
            text.chars().take(MAX_REPORT_CHARS).collect::<String>()
        )
    } else {
        text.to_owned()
    }
}

pub struct SubagentRuntime {
    settings: SubagentSettings,
    ctx: Context,
    sessions: Arc<SessionStore>,
    agent: Arc<AgentLoop>,
    tools: Arc<ToolRuntime>,
    llm: Arc<LlmRuntime>,
    shutdown: CancellationToken,
    state: Mutex<State>,
    workspace_tasks: tokio_util::task::TaskTracker,
    admission: tokio::sync::RwLock<()>,
}

impl SubagentRuntime {
    fn parent(&self, sid: &str) -> Result<Arc<Session>, String> {
        self.sessions
            .get_loaded(sid)
            .filter(|s| !s.is_ephemeral() && !s.header().is_subagent())
            .ok_or_else(|| "A loaded parent session is required".into())
    }

    fn changed(&self, sid: &str) {
        self.ctx.emit(EVENT_SUBAGENT_CHANGED, sid.to_string());
    }

    fn check_prompt(text: &str) -> Result<(), String> {
        if text.trim().is_empty() || text.len() > MAX_PROMPT_BYTES {
            Err("Expected a prompt of 1–32768 bytes".into())
        } else {
            Ok(())
        }
    }

    fn clear_child_tools(&self, child_id: &str) {
        // Revoke before invoking an external CLI. No agent or tool lock spans the subprocess.
        let configured = self.tools.clear_session_config(child_id);
        let layer = {
            let mut st = self.state.lock().unwrap();
            (configured
                && st
                    .workers
                    .get(child_id)
                    .is_some_and(|w| w.info.delegation.workspace == WorkspaceKind::Layerfs))
            .then(|| st.layer_operation(child_id))
        };
        if let Some(ready) = layer {
            let id = child_id.to_owned();
            let ctx = self.ctx.clone();
            self.workspace_tasks.spawn(async move {
                let _operation = ready.await;
                if let Err(e) = workspace::close_layer(&id).await {
                    ctx.logger_named(SERVICE_SUBAGENT)
                        .warn(format!("LayerFS {id}: {e}"));
                }
            });
        }
        self.tools.reset_session_activations(child_id);
    }

    fn parent_dir(&self, parent: &Session) -> Result<PathBuf, String> {
        let cwd = self
            .tools
            .session_config(&parent.id)
            .and_then(|cfg| cfg.cwd.clone())
            .or_else(|| parent.header().cwd.map(PathBuf::from))
            .or_else(|| self.sessions.default_cwd().map(PathBuf::from))
            .ok_or("Parent workspace unavailable")?;
        cwd.canonicalize()
            .map_err(|e| format!("Parent workspace unavailable: {e}"))
    }

    fn apply_child_tool_policy(&self, parent_id: &str, child_id: &str, d: &Delegation, cwd: &Path) {
        let mut cfg = self
            .tools
            .session_config(parent_id)
            .as_deref()
            .cloned()
            .unwrap_or_default();
        cfg.disable_codemode_disk_spill = true;
        cfg.cwd = Some(cwd.to_path_buf());
        if d.workspace != WorkspaceKind::Shared || d.mode == SubagentMode::Edit {
            cfg.restrict_to_workspace = Some(true);
            cfg.extra_dirs.clear();
        }

        let restricted = d.mode != SubagentMode::Inherit;
        // The sandbox sees callable tools even when onlyMode hides their declarations.
        let mut names: Vec<_> = self
            .tools
            .list_callable(Some(parent_id))
            .into_iter()
            .filter(|t| {
                if matches!(
                    t.name.as_str(),
                    "subagent" | "schedule" | "handoff" | "tool_search"
                ) {
                    return false;
                }
                d.mode == SubagentMode::Inherit
                    || (t.supports_restricted_delegation
                        && t.namespace.is_none()
                        && ((t.annotations.read_only
                            && matches!(t.name.as_str(), "read" | "grep" | "find" | "ls"))
                            || (d.mode == SubagentMode::Edit
                                && matches!(t.name.as_str(), "write" | "edit"))))
            })
            .map(|t| t.name)
            .collect();
        if self.tools.declared_infos(Some(parent_id)).iter().any(|t| {
            t.supports_restricted_delegation
                && t.name == "codemode"
                && t.namespace.is_none()
                && t.exposure == ToolExposure::ModelOnly
        }) {
            names.push("codemode".into());
        }
        cfg.delegation = Some(Arc::new(mizar_tools::delegation::DelegatedTools::new(
            parent_id,
            &names,
            d.write_scope.iter().map(PathBuf::from).collect(),
            d.mode == SubagentMode::Edit,
            restricted,
        )));
        self.tools.configure_session(child_id, cfg);
        self.tools.set_active_tools(child_id, &names);
    }

    fn check_capacity_locked(
        &self,
        st: &State,
        owner_id: &str,
        mode: SubagentMode,
    ) -> Result<(), String> {
        if st.closed || self.shutdown.is_cancelled() {
            return Err("Subagent service closed".into());
        }
        let active = st
            .workers
            .iter()
            .filter(|(id, w)| w.owner_id == owner_id && (w.active || self.agent.is_busy(id)));
        let max = self.settings.max_active.min(MAX_ACTIVE);
        if active.clone().count() >= max {
            return Err(format!(
                "Up to {max} subagents may run at once per parent session"
            ));
        }
        if mode != SubagentMode::ReadOnly
            && active
                .filter(|(_, w)| w.info.delegation.mode != SubagentMode::ReadOnly)
                .count()
                >= self.settings.max_writers
        {
            return Err(format!(
                "Up to {} writable subagents may run at once per parent session",
                self.settings.max_writers
            ));
        }
        Ok(())
    }

    fn list_owned_headers(&self, owner_id: &str) -> Vec<SessionHeader> {
        self.sessions
            .list_headers(&SessionListQuery {
                owner_session_id: Some(owner_id.to_owned()),
                include_subagents: true,
                ..Default::default()
            })
            .unwrap_or_default()
    }

    fn find_model_info(&self, provider: Option<&str>, model: Option<&str>) -> Option<ModelInfo> {
        self.llm.model_route(provider, model).and_then(|r| r.model)
    }

    fn resolve_route(
        &self,
        parent: &Session,
        model_arg: Option<&str>,
        effort_arg: Option<ReasoningEffort>,
    ) -> Result<SessionSelection, String> {
        let parent_sel = parent.latest_selection().unwrap_or_default();
        let (provider, model, model_changed, model_info) = match model_arg {
            Some(raw) => {
                let trimmed = raw.trim();
                let Some((prov, model_id)) = trimmed.split_once('/') else {
                    return Err(
                        "Invalid model format; expected <provider>/<model> (use action=\"models\" to list available models)"
                            .into(),
                    );
                };
                if prov.is_empty() || model_id.is_empty() {
                    return Err(
                        "Invalid model format; expected <provider>/<model> (use action=\"models\" to list available models)"
                            .into(),
                    );
                }
                let providers = self.llm.provider_infos();
                let Some(prov_info) = providers.iter().find(|p| p.id == prov) else {
                    let available = providers
                        .iter()
                        .map(|p| p.id.as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    return Err(if available.is_empty() {
                        format!("Unknown provider \"{prov}\"; no LLM providers are registered")
                    } else {
                        format!("Unknown provider \"{prov}\"; available providers: {available}")
                    });
                };
                // Fail fast against populated catalogs while allowing uncatalogued custom model IDs.
                let info = if prov_info.models.is_empty() {
                    None
                } else {
                    let Some(found) = prov_info.models.iter().find(|m| m.id == model_id) else {
                        return Err(format!(
                            "Unknown model \"{prov}/{model_id}\" (use action=\"models\" to list available models)"
                        ));
                    };
                    Some(found.clone())
                };
                let changed = parent_sel.provider.as_deref() != Some(prov)
                    || parent_sel.model.as_deref() != Some(model_id);
                (
                    Some(prov.to_owned()),
                    Some(model_id.to_owned()),
                    changed,
                    info,
                )
            }
            None => {
                let providers = self.llm.provider_infos();
                let live = parent_sel
                    .provider
                    .as_deref()
                    .is_some_and(|p| self.llm.is_model_live(p, parent_sel.model.as_deref()));
                if live {
                    let info = self.find_model_info(
                        parent_sel.provider.as_deref(),
                        parent_sel.model.as_deref(),
                    );
                    (
                        parent_sel.provider.clone(),
                        parent_sel.model.clone(),
                        false,
                        info,
                    )
                } else {
                    let default_prov = self
                        .llm
                        .default_provider()
                        .or_else(|| providers.first().map(|p| p.id.clone()));
                    let default_model_info = self.find_model_info(default_prov.as_deref(), None);
                    let default_model = self
                        .llm
                        .default_model(default_prov.as_deref())
                        .or_else(|| default_model_info.as_ref().map(|m| m.id.clone()));
                    (default_prov, default_model, true, default_model_info)
                }
            }
        };

        let reasoning_effort = match effort_arg {
            Some(effort) => {
                if let Some(info) = &model_info
                    && !info.reasoning_efforts.is_empty()
                    && !info.reasoning_efforts.contains(&effort)
                {
                    let label = format_route(provider.as_deref(), model.as_deref());
                    return Err(format!(
                        "Model {label} does not support reasoningEffort \"{}\"; supported: {}",
                        effort.as_str(),
                        format_efforts(&info.reasoning_efforts)
                    ));
                }
                Some(effort)
            }
            // Reset inherited effort when switching models so an incompatible parent setting does not leak.
            None if model_changed => None,
            None => parent_sel.reasoning_effort,
        };

        Ok(SessionSelection {
            provider,
            model,
            reasoning_effort,
        })
    }

    pub fn list_models(&self) -> Value {
        let mut models = Vec::new();
        for provider in self.llm.provider_infos() {
            for model in provider.models {
                let efforts: Vec<&'static str> =
                    model.reasoning_efforts.iter().map(|e| e.as_str()).collect();
                models.push(json!({
                    "id": format!("{}/{}", provider.id, model.id),
                    "reasoningEfforts": efforts,
                }));
            }
        }
        json!({ "models": models })
    }

    pub fn is_owned_child_of(&self, child_id: &str, parent_id: &str) -> bool {
        if self
            .state
            .lock()
            .unwrap()
            .workers
            .get(child_id)
            .is_some_and(|w| w.owner_id == parent_id)
        {
            return true;
        }
        self.sessions
            .get_loaded(child_id)
            .is_some_and(|s| s.header().owner_session_id.as_deref() == Some(parent_id))
    }

    pub async fn spawn_delegated(
        self: &Arc<Self>,
        sid: &str,
        task: String,
        model: Option<String>,
        reasoning_effort: Option<ReasoningEffort>,
        options: SpawnOptions,
    ) -> Result<String, String> {
        // The caller may be a resumed turn that the host aborts. Keep ownership of
        // checkout and rollback until the external resources are accounted for.
        let stop = self.shutdown.child_token();
        let _cancel_on_drop = stop.clone().drop_guard();
        let runtime = self.clone();
        let sid = sid.to_owned();
        self.workspace_tasks
            .spawn(async move {
                runtime
                    .prepare_child(&sid, task, model, reasoning_effort, options, &stop)
                    .await
            })
            .await
            .map_err(|e| e.to_string())?
    }

    async fn prepare_child(
        &self,
        sid: &str,
        task: String,
        model: Option<String>,
        reasoning_effort: Option<ReasoningEffort>,
        options: SpawnOptions,
        stop: &CancellationToken,
    ) -> Result<String, String> {
        Self::check_prompt(&task)?;
        let _admission = self.admission.read().await;
        let parent = self.parent(sid)?;
        let parent_dir = self.parent_dir(&parent)?;
        let delegation = options.resolve(&self.settings, &parent_dir)?;
        let selection = self.resolve_route(&parent, model.as_deref(), reasoning_effort)?;
        let id = format!("subagent-{}", uuid::Uuid::new_v4().simple());

        {
            let st = self.state.lock().unwrap();
            self.check_capacity_locked(&st, &parent.id, delegation.mode)?;
        }

        let cwd =
            workspace::open(&id, &delegation, &parent_dir, None, &self.settings, stop).await?;
        // Slow external setup can outlive the owning session.
        if stop.is_cancelled()
            || !self
                .sessions
                .get_loaded(sid)
                .is_some_and(|current| Arc::ptr_eq(&current, &parent))
        {
            workspace::discard_empty(&id, &delegation, &cwd).await;
            return Err("Parent session closed during workspace setup".into());
        }
        let parent_header = parent.header();
        let root_id = parent_header
            .root_session_id
            .unwrap_or_else(|| parent.id.clone());
        let title = summarize_task(&task);
        let child = self.sessions.create_with(SessionCreateOptions {
            id: Some(id.clone()),
            cwd: Some(cwd.display().to_string()),
            delegation: Some(delegation.clone()),
            title: Some(if title.is_empty() {
                "Subagent".into()
            } else {
                title
            }),
            owner_session_id: Some(parent.id.clone()),
            root_session_id: Some(root_id),
            ..Default::default()
        });
        child.record_selection(
            selection.provider.clone(),
            selection.model.clone(),
            selection.reasoning_effort,
        );
        self.apply_child_tool_policy(&parent.id, &id, &delegation, &cwd);

        let mut detail = ActivityLog::default();
        detail.push(Activity::Prompt(task.clone()));
        let model_label = format_selection(&selection);
        let info = SubagentInfo {
            delegation: delegation.clone(),
            cwd: child.header().cwd,
            changed_files: vec![],
            id: id.clone(),
            task: task.clone(),
            status: AgentState::Running,
            action: String::new(),
            model: model_label,
            tokens: 0,
            elapsed_ms: 0,
            detail,
        };
        let admitted = {
            let mut st = self.state.lock().unwrap();
            self.check_capacity_locked(&st, &parent.id, delegation.mode)
                .map(|()| {
                    st.workers.insert(
                        id.clone(),
                        LiveChild {
                            owner_id: parent.id.clone(),
                            info,
                            start: Instant::now(),
                            active: true,
                            stop_requested: false,
                            checkpoint: None,
                        },
                    );
                })
        };
        if let Err(err) = admitted {
            self.clear_child_tools(&id);
            let _ = self.sessions.unload_instance(&child);
            workspace::discard_empty(&id, &delegation, &cwd).await;
            return Err(err);
        }

        // Send as user input so AgentLoop clears any paused state and records the task as the child's turn prompt.
        let msg = InboxMessage::user(task, Vec::new()).with_internal_delegation(true);
        if let Err(err) = self.agent.followup_unless_cancelled(&id, msg, stop) {
            self.state.lock().unwrap().workers.remove(&id);
            self.clear_child_tools(&id);
            let _ = self.sessions.unload_instance(&child);
            workspace::discard_empty(&id, &delegation, &cwd).await;
            return Err(err.to_string());
        }
        self.changed(&parent.id);
        Ok(id)
    }

    pub fn list(&self, sid: &str) -> Vec<SubagentInfo> {
        let headers = self.list_owned_headers(sid);
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        {
            let st = self.state.lock().unwrap();
            for (id, w) in &st.workers {
                if w.owner_id == sid {
                    seen.insert(id.clone());
                    out.push(w.snapshot());
                }
            }
        }
        for header in headers {
            if seen.contains(&header.id) {
                continue;
            }
            let model = self
                .sessions
                .peek_selection(&header.id)
                .map(|s| format_selection(&s))
                .unwrap_or_default();
            out.push(SubagentInfo {
                delegation: header.delegation.unwrap_or_default(),
                cwd: header.cwd,
                changed_files: vec![],
                id: header.id,
                task: header.title.unwrap_or_else(|| "Subagent".into()),
                status: match header.last_turn_reason.as_deref() {
                    Some("completed" | "yielded") => AgentState::Completed,
                    Some("cancelled") => AgentState::Cancelled,
                    Some("error" | "truncated" | "max_steps") => AgentState::Failed,
                    _ => AgentState::Interrupted,
                },
                action: String::new(),
                model,
                tokens: 0,
                elapsed_ms: 0,
                detail: ActivityLog::default(),
            });
        }
        out.sort_by(|a, b| {
            let rank = |s: AgentState| usize::from(s != AgentState::Running);
            rank(a.status)
                .cmp(&rank(b.status))
                .then_with(|| a.id.cmp(&b.id))
        });
        out
    }

    pub fn has_pending(&self, sid: &str) -> bool {
        let st = self.state.lock().unwrap();
        st.workers
            .iter()
            .any(|(id, w)| w.owner_id == sid && (w.active || self.agent.is_busy(id)))
    }

    pub fn send(
        self: &Arc<Self>,
        sid: &str,
        id: &str,
        text: String,
    ) -> BoxFuture<'static, Result<(), String>> {
        // Reserve before the TUI schedules the future, so a subsequent stop also
        // covers submissions that have not been polled yet.
        let generation = {
            let mut st = self.state.lock().unwrap();
            st.pending_sends
                .retain(|_, pending| pending.strong_count() != 0);
            let pending = st.pending_sends.entry(id.to_owned()).or_default();
            pending.upgrade().unwrap_or_else(|| {
                let token = Arc::new(self.shutdown.child_token());
                *pending = Arc::downgrade(&token);
                token
            })
        };
        let runtime = self.clone();
        let (sid, id) = (sid.to_owned(), id.to_owned());
        Box::pin(async move { runtime.send_pending(&sid, &id, text, &generation).await })
    }

    async fn send_pending(
        &self,
        sid: &str,
        id: &str,
        text: String,
        stop: &CancellationToken,
    ) -> Result<(), String> {
        Self::check_prompt(&text)?;
        let _admission = self.admission.read().await;
        if stop.is_cancelled() {
            return Err("Subagent follow-up cancelled".into());
        }
        let parent = self.parent(sid)?;

        // Load from persistence when continuing a child session created before a restart.
        let child = self
            .sessions
            .get(id)
            .ok_or_else(|| "Unknown agent".to_owned())?;
        if child.header().owner_session_id.as_deref() != Some(parent.id.as_str()) {
            return Err("Unknown agent".into());
        }

        let header = child.header();
        let delegation = header.delegation.unwrap_or_default();
        let parent_dir = self.parent_dir(&parent)?;
        workspace::validate(&delegation, &self.settings, &parent_dir)?;
        if delegation.workspace != WorkspaceKind::Shared && header.cwd.is_none() {
            return Err("Missing saved workspace".into());
        }
        let _layer = if delegation.workspace == WorkspaceKind::Layerfs {
            // Do not reserve behind another operation until ready. A cancelled caller
            // must never release the previous generation's unmount barrier.
            loop {
                let pending = {
                    let mut st = self.state.lock().unwrap();
                    if !st
                        .workers
                        .get(id)
                        .is_some_and(|w| w.active || self.agent.is_busy(id))
                    {
                        self.check_capacity_locked(&st, &parent.id, delegation.mode)?;
                    }
                    if let Some(done) = st.layer_ops.get(id).filter(|t| !t.is_cancelled()) {
                        Err(done.clone())
                    } else {
                        Ok(st.layer_operation(id))
                    }
                };
                match pending {
                    Ok(ready) => break Some(ready.await),
                    Err(done) => stop
                        .run_until_cancelled(done.cancelled())
                        .await
                        .ok_or("Subagent follow-up cancelled")?,
                }
            }
        } else {
            None
        };
        let cwd = workspace::open(
            id,
            &delegation,
            &parent_dir,
            header.cwd.as_deref(),
            &self.settings,
            stop,
        )
        .await?;
        if !self
            .sessions
            .get_loaded(sid)
            .is_some_and(|s| Arc::ptr_eq(&s, &parent))
            || !self
                .sessions
                .get_loaded(id)
                .is_some_and(|s| Arc::ptr_eq(&s, &child))
        {
            return Err("Session closed during workspace setup".into());
        }
        let prev = {
            let mut st = self.state.lock().unwrap();
            if stop.is_cancelled() {
                return Err("Subagent follow-up cancelled".into());
            }
            if st.closed {
                return Err("Subagent service closed".into());
            }
            let is_active = st
                .workers
                .get(id)
                .is_some_and(|w| w.active || self.agent.is_busy(id));
            if !is_active {
                self.check_capacity_locked(&st, &parent.id, delegation.mode)?;
            }
            let model_label = child
                .latest_selection()
                .map(|s| format_selection(&s))
                .unwrap_or_default();
            let entry = st
                .workers
                .entry(id.to_owned())
                .or_insert_with(|| LiveChild {
                    owner_id: parent.id.clone(),
                    info: SubagentInfo {
                        delegation: delegation.clone(),
                        cwd: header.cwd,
                        changed_files: vec![],
                        id: id.to_owned(),
                        task: child
                            .header()
                            .title
                            .unwrap_or_else(|| summarize_task(&text)),
                        status: AgentState::Running,
                        action: String::new(),
                        model: model_label,
                        tokens: 0,
                        elapsed_ms: 0,
                        detail: ActivityLog::default(),
                    },
                    start: Instant::now(),
                    active: false,
                    stop_requested: false,
                    checkpoint: None,
                });
            let prev = (
                entry.active,
                entry.info.status,
                entry.start,
                entry.stop_requested,
                entry.info.detail.step,
            );
            entry.owner_id.clone_from(&parent.id);
            entry.stop_requested = false;
            if !entry.active {
                entry.start = Instant::now();
                entry.active = true;
                entry.info.status = AgentState::Running;
                entry.info.detail.step = 0;
            }
            entry.info.detail.push(Activity::Prompt(text.clone()));
            prev
        };

        if !prev.0 {
            self.apply_child_tool_policy(&parent.id, id, &delegation, &cwd);
        }
        let _ = self.agent.reopen_session(id);
        let msg = InboxMessage::user(text, Vec::new()).with_internal_delegation(true);
        if let Err(err) = self.agent.followup_unless_cancelled(id, msg, stop) {
            let mut st = self.state.lock().unwrap();
            if stop.is_cancelled() {
                return Err("Subagent follow-up cancelled".into());
            }
            if let Some(entry) = st.workers.get_mut(id) {
                (
                    entry.active,
                    entry.info.status,
                    entry.start,
                    entry.stop_requested,
                    entry.info.detail.step,
                ) = prev;
                entry.info.detail.entries.pop_back();
            }
            return Err(err.to_string());
        }
        self.changed(&parent.id);
        Ok(())
    }

    pub fn stop(&self, sid: &str, id: &str) -> bool {
        if !self.is_owned_child_of(id, sid) {
            return false;
        }
        let was_active = {
            let mut st = self.state.lock().unwrap();
            let pending = st.pending_sends.remove(id).and_then(|weak| weak.upgrade());
            if let Some(stop) = &pending {
                stop.cancel();
            }
            st.workers.get_mut(id).is_some_and(|w| {
                if w.active {
                    w.stop_requested = true;
                    true
                } else {
                    false
                }
            }) || pending.is_some()
        };
        let cancelled = self.agent.cancel(id, false);
        if !cancelled && !was_active {
            return false;
        }
        let mut st = self.state.lock().unwrap();
        if let Some(w) = st.workers.get_mut(id) {
            w.active = false;
            w.info.status = AgentState::Cancelled;
            w.info.elapsed_ms = w.start.elapsed().as_millis() as u64;
            w.info.action.clear();
        }
        drop(st);
        self.changed(sid);
        true
    }

    fn update(&self, id: &str, f: impl FnOnce(&mut LiveChild)) {
        let mut st = self.state.lock().unwrap();
        let Some(w) = st.workers.get_mut(id) else {
            return;
        };
        f(w);
        let owner_id = w.owner_id.clone();
        drop(st);
        self.changed(&owner_id);
    }

    fn handle_turn_end(&self, ev: &AgentTurnEndEvent) {
        let header = ev.session.header();
        let Some(owner_id) = header.owner_session_id else {
            return;
        };
        let child_id = ev.session.id.as_str();
        let (stop_requested, checkpoint) = {
            let mut st = self.state.lock().unwrap();
            let Some(worker) = st.workers.get_mut(child_id) else {
                return;
            };
            let checkpoint = worker
                .checkpoint
                .take()
                .filter(|(turn, _)| *turn == ev.turn)
                .map(|(_, result)| result);
            (std::mem::take(&mut worker.stop_requested), checkpoint)
        };
        let (state, status_str, reply) =
            if stop_requested || matches!(ev.reason, TurnEndReason::Cancelled) {
                let text = if ev.text.trim().is_empty() {
                    "Subagent cancelled.".to_owned()
                } else {
                    ev.text.clone()
                };
                (AgentState::Cancelled, "cancelled", text)
            } else {
                match &ev.reason {
                    TurnEndReason::Completed | TurnEndReason::Yielded => {
                        (AgentState::Completed, "completed", ev.text.clone())
                    }
                    TurnEndReason::Error { message } => {
                        (AgentState::Failed, "failed", format_turn_error(message, ev))
                    }
                    TurnEndReason::Truncated | TurnEndReason::MaxSteps => {
                        let text = if ev.text.trim().is_empty() {
                            ev.reason.as_str().to_owned()
                        } else {
                            format!("{} — {}", ev.reason.as_str(), ev.text)
                        };
                        (AgentState::Failed, "failed", text)
                    }
                    TurnEndReason::Cancelled => unreachable!(),
                }
            };

        let (state, status_str, reply) = if let Some(result) = checkpoint {
            match result {
                Ok(commit) => (
                    state,
                    status_str,
                    format!("{reply}\nLayerFS {child_id} @ {commit}"),
                ),
                Err(err) => (
                    AgentState::Failed,
                    "failed",
                    format!("{reply}\nLayerFS checkpoint failed. Live mount retained: {err}"),
                ),
            }
        } else {
            (state, status_str, reply)
        };
        let still_busy = !stop_requested && self.agent.is_busy(child_id);
        let (task_summary, workspace_note) = {
            let mut st = self.state.lock().unwrap();
            // A late checkpoint must not recreate an unloaded worker.
            let Some(entry) = st.workers.get_mut(child_id) else {
                return;
            };
            if still_busy {
                entry.active = true;
                entry.info.status = AgentState::Running;
            } else {
                entry.active = false;
                entry.info.status = state;
                entry.info.elapsed_ms = entry.start.elapsed().as_millis() as u64;
            }
            entry.info.action.clear();
            entry.info.detail.step = ev.steps;
            entry.info.detail.reply(&reply);
            let note = match entry.info.delegation.workspace {
                WorkspaceKind::Shared => String::new(),
                other => format!(
                    "Isolated {}: {} (not merged into the parent)\n",
                    other.as_str(),
                    entry.info.cwd.as_deref().unwrap_or("")
                ),
            };
            (summarize_task(&entry.info.task), note)
        };

        if !stop_requested
            && !self.shutdown.is_cancelled()
            && let Some(parent) = self.sessions.get_loaded(&owner_id)
        {
            let body = format!(
                "[subagent {status_str}] {task_summary}\n{child_id}\n{workspace_note}{}",
                truncate_report(&reply)
            );
            let message = InboxMessage::plugin(SERVICE_SUBAGENT, Some(task_summary), body);
            let _ = self
                .agent
                .deliver_notification(&parent, message, &self.shutdown);
        } else if !still_busy && self.sessions.get_loaded(&owner_id).is_none() {
            self.clear_child_tools(child_id);
            let _ = self.sessions.unload_instance(&ev.session);
            return;
        }
        self.changed(&owner_id);
    }

    fn handle_session_unloaded(&self, ev: &SessionUnloadedPayload) {
        if ev.session.header().is_subagent() {
            let child_id = &ev.session.id;
            self.clear_child_tools(child_id);
            self.state.lock().unwrap().workers.remove(child_id);
            return;
        }
        let owner_id = &ev.session.id;
        let removed_ids: Vec<String> = {
            let st = self.state.lock().unwrap();
            st.workers
                .iter()
                .filter(|(_, w)| &w.owner_id == owner_id)
                .map(|(id, _)| id.clone())
                .collect()
        };
        let mut owned_children: Vec<Arc<Session>> = self
            .sessions
            .list()
            .into_iter()
            .filter(|s| s.header().owner_session_id.as_deref() == Some(owner_id.as_str()))
            .collect();
        for child_id in removed_ids {
            let _ = self.agent.close_session(&child_id);
            self.clear_child_tools(&child_id);
            self.state.lock().unwrap().workers.remove(&child_id);
            if !owned_children.iter().any(|s| s.id == child_id)
                && let Some(child) = self.sessions.get_loaded(&child_id)
            {
                owned_children.push(child);
            }
        }
        for child in owned_children {
            let _ = self.agent.close_session(&child.id);
            self.clear_child_tools(&child.id);
            let _ = self.sessions.unload_instance(&child);
        }
    }

    async fn invoke(self: &Arc<Self>, sid: &str, args: Value) -> Result<ToolOutput, BoxError> {
        let id = || args["id"].as_str().ok_or("Missing id");
        let value = match args["action"].as_str() {
            Some("models") => self.list_models(),
            Some("spawn") => {
                let prompt = args["prompt"].as_str().ok_or("Missing prompt")?;
                let model = match args.get("model") {
                    None | Some(Value::Null) => None,
                    Some(v) => Some(v.as_str().ok_or("model must be a string")?.to_owned()),
                };
                let effort = match args.get("reasoningEffort") {
                    None | Some(Value::Null) => None,
                    Some(v) => {
                        let raw = v.as_str().ok_or("reasoningEffort must be a string")?;
                        Some(ReasoningEffort::parse(raw).ok_or_else(|| {
                            format!(
                                "Invalid reasoningEffort \"{raw}\"; valid values: {}",
                                format_efforts(&ReasoningEffort::ALL)
                            )
                        })?)
                    }
                };
                let mut options = args.as_object().ok_or("Expected spawn arguments")?.clone();
                for key in ["action", "prompt", "model", "reasoningEffort", "id"] {
                    options.remove(key);
                }
                let child_id = self
                    .spawn_delegated(
                        sid,
                        prompt.to_owned(),
                        model,
                        effort,
                        serde_json::from_value(Value::Object(options))?,
                    )
                    .await?;
                json!({ "id": child_id })
            }
            Some("send") => {
                if ["mode", "workspace", "writeScope", "model"]
                    .iter()
                    .any(|key| args.get(*key).is_some_and(|v| !v.is_null()))
                    || args.get("reasoningEffort").is_some_and(|v| !v.is_null())
                {
                    return Err(
                        "Delegation and model options are only supported for action=\"spawn\""
                            .into(),
                    );
                }
                let prompt = args["prompt"].as_str().ok_or("Missing prompt")?;
                self.send(sid, id()?, prompt.to_owned()).await?;
                json!({ "queued": true })
            }
            Some("stop") => json!({ "stopped": self.stop(sid, id()?) }),
            Some("list") => {
                let agents = self
                    .list(sid)
                    .into_iter()
                    .map(|w| {
                        let task = w.task.chars().take(120).collect::<String>();
                        json!({ "id": w.id, "task": task, "status": w.status, "model": w.model,"mode":w.delegation.mode,"workspace":w.delegation.workspace,"cwd":w.cwd })
                    })
                    .collect::<Vec<_>>();
                json!({ "agents": agents })
            }
            Some("status") => {
                let child_id = id()?;
                let worker = self
                    .list(sid)
                    .into_iter()
                    .find(|w| w.id == child_id)
                    .ok_or("Unknown agent")?;
                json!(worker)
            }
            _ => return Err("Invalid subagent action".into()),
        };
        Ok(ToolOutput::text(value.to_string()).with_structured(value))
    }

    pub async fn shutdown(&self) {
        self.shutdown.cancel();
        // No in-flight send may reopen a slot after revocation.
        let _admission = self.admission.write().await;
        let tracked_ids: Vec<_> = {
            let mut st = self.state.lock().unwrap();
            if st.closed {
                return;
            }
            st.closed = true;
            st.workers.keys().cloned().collect()
        };
        // Tasks queued before shutdown may still need to acquire the read lock
        // to observe the closed state and return.
        drop(_admission);
        for id in &tracked_ids {
            self.agent.close_session(id);
        }
        self.workspace_tasks.close();
        self.workspace_tasks.wait().await;
        let jobs = self
            .ctx
            .get::<mizar_jobs::JobsRuntime>(mizar_jobs::SERVICE_JOBS);
        for id in tracked_ids {
            if let Some(jobs) = &jobs
                && let Some(child) = self.sessions.get_loaded(&id)
                && let Err(e) = jobs.stop_session_jobs(&child).await
            {
                self.ctx
                    .logger_named(SERVICE_SUBAGENT)
                    .warn(format!("Stopping jobs for {id}: {e}"));
            }
            self.clear_child_tools(&id);
        }
        self.workspace_tasks.wait().await;
    }
}

#[derive(Clone, Copy)]
pub struct SubagentPlugin;

impl Plugin for SubagentPlugin {
    type Config = SubagentSettings;

    fn name(&self) -> Option<&str> {
        Some(SERVICE_SUBAGENT)
    }

    fn inject(&self) -> Inject {
        Inject::from(["tools", "sessions", "agentLoop", "llm"])
    }

    fn apply(
        &self,
        ctx: Context,
        settings: SubagentSettings,
    ) -> BoxFuture<'static, Result<Option<Cleanup>, BoxError>> {
        Box::pin(async move {
            let tools = ctx.tools()?;
            let runtime = Arc::new(SubagentRuntime {
                settings: settings.clone(),
                ctx: ctx.clone(),
                agent: ctx.service("agentLoop")?,
                sessions: ctx.service("sessions")?,
                tools: tools.clone(),
                llm: ctx.service("llm")?,
                shutdown: CancellationToken::new(),
                state: Mutex::default(),
                workspace_tasks: tokio_util::task::TaskTracker::new(),
                admission: Default::default(),
            });
            ctx.provide(SERVICE_SUBAGENT, runtime.clone())?;

            let r = runtime.clone();
            ctx.on(
                EVENT_SESSION_UNLOADED,
                move |ev: &SessionUnloadedPayload| {
                    r.handle_session_unloaded(ev);
                },
            )?;

            let r = runtime.clone();
            ctx.on(EVENT_AGENT_STEP_START, move |ev: &AgentStepStartEvent| {
                if ev.session.header().is_subagent() {
                    r.update(&ev.session.id, |w| {
                        w.active = true;
                        w.info.status = AgentState::Running;
                        let route = format_route(ev.provider.as_deref(), ev.model.as_deref());
                        if !route.is_empty() {
                            w.info.model = route;
                        }
                        w.info.detail.commit_text();
                        w.info.detail.step = ev.step;
                        w.info.action = format!("#{}", ev.step);
                    });
                }
            })?;

            let r = runtime.clone();
            ctx.on(EVENT_AGENT_TEXT_DELTA, move |ev: &AgentTextDeltaEvent| {
                if let Some(w) = r.state.lock().unwrap().workers.get_mut(&ev.session.id)
                    && w.active
                {
                    w.info.detail.text(&ev.text);
                }
            })?;

            let r = runtime.clone();
            ctx.on(EVENT_AGENT_RETRY, move |ev: &AgentRetryEvent| {
                if ev.reset_draft && ev.session.header().is_subagent() {
                    r.update(&ev.session.id, |w| w.info.detail.draft.clear());
                }
            })?;

            let r = runtime.clone();
            ctx.on(EVENT_AGENT_TOOL_UPDATE, move |ev: &AgentToolUpdateEvent| {
                if ev.name == "codemode" && ev.session.header().is_subagent() {
                    r.update(&ev.session.id, |w| {
                        w.info.detail.preview(&ev.tool_call_id, &ev.preview)
                    });
                }
            })?;

            let r = runtime.clone();
            ctx.on(EVENT_AGENT_TOOL_CALL, move |ev: &AgentToolCallEvent| {
                if ev.session.header().is_subagent() {
                    r.update(&ev.session.id, |w| {
                        w.info.action.clone_from(&ev.call.name);
                        w.info.detail.start(ev);
                    });
                }
            })?;

            let r = runtime.clone();
            ctx.on(EVENT_AGENT_TOOL_RESULT, move |ev: &AgentToolResultEvent| {
                if ev.session.header().is_subagent() {
                    let changes = r
                        .tools
                        .session_config(&ev.session.id)
                        .and_then(|cfg| cfg.delegation.as_ref().map(|d| d.take_changes()))
                        .unwrap_or_default();
                    r.update(&ev.session.id, |w| {
                        w.info.detail.finish(ev);
                        for path in changes {
                            w.info
                                .detail
                                .push(Activity::Progress(format!("  + {path}")));
                            if !w.info.changed_files.contains(&path) {
                                w.info.changed_files.push(path);
                            }
                        }
                    });
                }
            })?;

            let r = runtime.clone();
            ctx.on(EVENT_AGENT_USAGE, move |ev: &AgentUsageEvent| {
                if ev.session.header().is_subagent() {
                    r.update(&ev.session.id, |w| {
                        w.info.tokens += ev
                            .usage
                            .total_tokens
                            .unwrap_or(ev.usage.input_tokens + ev.usage.output_tokens);
                    });
                }
            })?;

            let r = runtime.clone();
            ctx.on_parallel(
                EVENT_AGENT_TURN_SETTLING,
                move |ev: AgentTurnSettlingEvent| {
                    let r = r.clone();
                    async move {
                        if !ev
                            .session
                            .header()
                            .delegation
                            .is_some_and(|d| d.workspace == WorkspaceKind::Layerfs)
                        {
                            return Ok::<_, BoxError>(());
                        }
                        let id = &ev.session.id;
                        let ready = {
                            let mut st = r.state.lock().unwrap();
                            if st.closed || !st.workers.contains_key(id) {
                                return Ok(());
                            }
                            st.layer_operation(id)
                        };
                        let _operation = ready.await;
                        let result = workspace::checkpoint(id).await;
                        if r.sessions
                            .get_loaded(id)
                            .is_some_and(|s| Arc::ptr_eq(&s, &ev.session))
                            && let Some(child) = r.state.lock().unwrap().workers.get_mut(id)
                        {
                            child.checkpoint = Some((ev.turn, result));
                        }
                        Ok(())
                    }
                },
            )?;
            let r = runtime.clone();
            ctx.on(EVENT_AGENT_TURN_END, move |ev: &AgentTurnEndEvent| {
                if ev.session.header().is_subagent()
                    && !r.shutdown.is_cancelled()
                    && r.sessions
                        .get_loaded(&ev.session.id)
                        .is_some_and(|s| Arc::ptr_eq(&s, &ev.session))
                {
                    r.handle_turn_end(ev);
                }
            })?;

            let r = runtime.clone();
            let tool = ToolDefinition::async_rich_tool(
                SERVICE_SUBAGENT,
                "Delegate a self-contained task to a persisted child agent session. Results arrive automatically in this session.",
                json!({
                    "type": "object",
                    "properties": {
                        "action": {
                            "type": "string",
                            "enum": ["spawn", "send", "list", "status", "stop", "models"]
                        },
                        "id": {
                            "type": "string",
                            "description": "Child agent session ID (required for status, send, stop)"
                        },
                        "prompt": {
                            "type": "string",
                            "minLength": 1,
                            "maxLength": MAX_PROMPT_BYTES,
                            "description": "Task or follow-up prompt of 1–32768 UTF-8 bytes (required for spawn, send)"
                        },
                        "mode": {"type":"string","enum":["read_only","edit","inherit"],"description":"Spawn only. Use the least authority required. Inherit permits parent shell and external tools."},
                        "workspace":{"type":"string","enum":["shared","worktree","layerfs"],"description":"Spawn only. Worktree starts from Git HEAD. LayerFS forks the configured project main. Isolated changes are not applied to the parent."},
                        "writeScope":{"type":"array","items":{"type":"string"},"minItems":1,"description":"Only for edit mode. Relative files or directories this child may change."},
                        "model": {
                            "type": "string",
                            "description": "Optional <provider>/<model> for spawn only (use action=\"models\" to list); omit to inherit parent model"
                        },
                        "reasoningEffort": {
                            "type": "string",
                            "description": "Optional reasoning effort for spawn only (off, low, medium, high, xhigh, max); omit to inherit parent effort on the same model or reset when switching models"
                        }
                    },
                    "required": ["action"],
                    "additionalProperties": false
                }),
                move |args, call| {
                    let r = r.clone();
                    async move {
                        let sid = call.session_id().ok_or("Missing session")?;
                        if args["action"] == "spawn" {
                            call.cancel.run_until_cancelled(r.invoke(sid, args)).await
                                .ok_or("Subagent creation cancelled")?
                        } else {
                            r.invoke(sid, args).await
                        }
                    }
                },
            )
            .with_read_only_with(|args| {
                matches!(args["action"].as_str(), Some("list" | "status" | "models"))
            })
            .with_prompt_snippet(
                "Delegate self-contained tasks to persisted child sessions",
            )
            .with_prompt_guidelines(vec![
                format!("Subagents start without parent conversation history. Default mode {}, maximum {}, workspace {}. Use read_only for research. Codemode follows the same tool limits. For edits, assign disjoint writeScope paths and read existing files before writing. Never request more authority than required.", settings.default_mode.as_str(),settings.max_mode.as_str(),settings.workspace.as_str()),
                format!("At most {} subagents ({} writers) may run at once per parent session. Idle or completed children do not occupy active slots.", settings.max_active.min(MAX_ACTIVE),settings.max_writers.min(settings.max_active).min(MAX_ACTIVE)),
                "Completion notices arrive automatically in this session; do not busy-poll status or sleep while waiting.".into(),
                "Omit model and reasoningEffort unless a specific route is requested; use action=\"models\" to inspect available models and supported efforts.".into(),
                "Use send to continue an existing child session (persisted across restarts) instead of spawning a duplicate.".into(),
                "Never delegate a subagent completion notice again.".into(),
            ]);
            ctx.effect("subagent.tool", move || tools.register(tool).map(Some))?;
            Ok(Some(Cleanup::async_fn(move || async move {
                runtime.shutdown().await;
            })))
        })
    }
}
