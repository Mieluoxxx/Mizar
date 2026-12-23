use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use agent_client_protocol::v2::{ConnectionTo, Responder, schema};
use agent_client_protocol::{Agent, Client, Error, RequestCancellation, Result, Stdio};
use cordis::{Context, Fiber};
use mizar_agent_loop::{AgentLoop, AgentLoopContextExt, InboxMessage, RunOptions};
use mizar_handoff::{HandoffRuntime, ManualHandoffOptions};
use mizar_llm_router::LlmRouter;
use mizar_session::{
    Session, SessionContextExt, SessionCreateOptions, SessionEvent, SessionHeader,
    SessionListQuery, SessionPersistenceContextExt, TitleSource,
};
use mizar_system_prompt::{PromptSection, SystemPrompt};
use mizar_tools::{SessionToolConfig, ToolsContextExt};
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::ACP_PROTOCOL_VERSION;
use crate::approval::{ApprovalRegistry, SessionApprovalEntry, register_approval_hook};
use crate::commands::{build_available_commands, parse_compact_command};
use crate::config_options::{
    AcpApprovalMode, SessionRuntimeOptions, apply_config_option, build_config_options,
};
use crate::foreground::ForegroundState;
use crate::mcp_session::{mount_session_mcp_fiber, parse_and_validate_mcp_servers};
use crate::projector::{ProjectorDeps, attach_event_projector};
use crate::prompt::{
    ACP_MESSAGE_ID_META_KEY, InsertionWaiters, KeyAdmission, ParsedPrompt, PromptKeys,
    map_turn_end_reason, parse_prompt_blocks,
};
use crate::replay::{ReplayGate, project_entries_for_replay};
use crate::runtime::{AcpCliConfig, StartedAcpRuntime, start_runtime};

const LIST_PAGE_SIZE: usize = 50;

struct ActiveSession {
    cwd: PathBuf,
    additional_directories: Vec<PathBuf>,
    options: SessionRuntimeOptions,
    foreground: ForegroundState,
    prompt_keys: PromptKeys,
    foreground_running: bool,
    cancel_epoch: u64,
    next_prompt_ticket: u64,
    held_prompts: VecDeque<u64>,
    turn_cancel: Option<CancellationToken>,
    mcp_fiber: Option<Fiber>,
    system_prompt_cleanup: Option<cordis::Cleanup>,
}

enum PromptAdmission {
    RunNow {
        message_id: schema::MessageId,
    },
    SteerNow {
        message_id: schema::MessageId,
    },
    Held {
        message_id: schema::MessageId,
        ticket: u64,
        cancel_epoch: u64,
    },
    RetryInserted(schema::MessageId),
    RetryPending {
        inserted: watch::Receiver<Option<schema::MessageId>>,
        withdrawn: Arc<AtomicBool>,
    },
}

#[derive(Clone)]
pub struct AcpAgent {
    app_ctx: Context,
    scope_ctx: Context,
    default_options: SessionRuntimeOptions,
    sessions: Arc<Mutex<HashMap<String, ActiveSession>>>,
    state_changed: Arc<Notify>,
    replay: ReplayGate,
    insertion_waiters: InsertionWaiters,
    approval_registry: ApprovalRegistry,
}

impl AcpAgent {
    fn new(runtime: &StartedAcpRuntime, connection: ConnectionTo<Client>) -> Result<Self> {
        let send_conn = connection.clone();
        let replay = ReplayGate::new(Arc::new(move |sid, update| {
            let _ = send_conn
                .send_notification(schema::UpdateSessionNotification::new(sid.clone(), update));
        }));

        let agent = Self {
            app_ctx: runtime.app.clone(),
            scope_ctx: runtime.connection_scope.ctx(),
            default_options: SessionRuntimeOptions {
                mode: runtime.default_approval_mode,
                provider: runtime.default_provider.clone(),
                model: runtime.default_model.clone(),
                reasoning_effort: runtime.default_reasoning_effort,
            },
            sessions: Arc::new(Mutex::new(HashMap::new())),
            state_changed: Arc::new(Notify::new()),
            replay,
            insertion_waiters: InsertionWaiters::default(),
            approval_registry: Arc::new(Mutex::new(HashMap::new())),
        };
        register_approval_hook(
            &agent.scope_ctx,
            connection,
            Arc::clone(&agent.approval_registry),
        )
        .map_err(|e| {
            Error::internal_error().data(format!("failed to register approval hook: {e}"))
        })?;

        let sessions_lookup = Arc::clone(&agent.sessions);
        let sessions_all = Arc::clone(&agent.sessions);
        attach_event_projector(ProjectorDeps {
            app_ctx: agent.app_ctx.clone(),
            scope_ctx: agent.scope_ctx.clone(),
            replay: agent.replay.clone(),
            insertion_waiters: agent.insertion_waiters.clone(),
            lookup_session: Arc::new(move |sid| {
                let guard = sessions_lookup.lock().unwrap();
                let s = guard.get(sid)?;
                Some((s.cwd.clone(), s.foreground.clone()))
            }),
            all_active_sessions: Arc::new(move || {
                let guard = sessions_all.lock().unwrap();
                guard
                    .iter()
                    .map(|(id, s)| (id.clone(), s.cwd.clone()))
                    .collect()
            }),
        })
        .map_err(|e| Error::internal_error().data(format!("failed to attach projector: {e}")))?;

        Ok(agent)
    }

    fn router(&self) -> Option<Arc<LlmRouter>> {
        self.app_ctx.get::<LlmRouter>("llmRouter")
    }

    fn agent_loop(&self) -> Result<Arc<AgentLoop>> {
        self.app_ctx
            .agent_loop()
            .map_err(|e| Error::internal_error().data(format!("agentLoop unavailable: {e}")))
    }

    fn session_store(&self) -> Result<Arc<mizar_session::SessionStore>> {
        self.app_ctx
            .sessions()
            .map_err(|e| Error::internal_error().data(format!("sessions unavailable: {e}")))
    }

    fn send_update(&self, session_id: &schema::SessionId, update: schema::SessionUpdate) {
        self.replay.emit(session_id, update);
    }

    fn make_foreground(&self, session_id: String) -> ForegroundState {
        let replay = self.replay.clone();
        let sid = schema::SessionId::new(session_id);
        ForegroundState::new(Arc::new(move |state| {
            replay.emit(&sid, schema::SessionUpdate::StateUpdate(state));
        }))
    }

    fn apply_session_tool_env(&self, session_id: &str, cwd: PathBuf, additional: Vec<PathBuf>) {
        if let Ok(tools) = self.app_ctx.tools() {
            tools.configure_session(
                session_id,
                SessionToolConfig {
                    cwd: Some(cwd),
                    extra_dirs: additional,
                    ..SessionToolConfig::default()
                },
            );
        }
    }

    fn sync_approval_entry(&self, session_id: &str) {
        let snapshot = {
            let guard = self.sessions.lock().unwrap();
            guard.get(session_id).map(|s| {
                (
                    s.options.mode,
                    s.cwd.clone(),
                    s.foreground.clone(),
                    s.turn_cancel.clone().unwrap_or_else(CancellationToken::new),
                )
            })
        };
        if let Some((mode, cwd, foreground, turn_cancel)) = snapshot {
            if let Ok(tools) = self.app_ctx.tools() {
                tools.update_session_config(session_id, |cfg| {
                    cfg.disable_codemode_disk_spill = mode == AcpApprovalMode::ReadOnly;
                });
            }
            let mut reg = self.approval_registry.lock().unwrap();
            let entry = reg
                .entry(session_id.to_owned())
                .or_insert_with(|| SessionApprovalEntry {
                    mode,
                    cwd: cwd.clone(),
                    foreground: foreground.clone(),
                    turn_cancel: turn_cancel.clone(),
                    always_allowed: HashSet::new(),
                    always_rejected: HashSet::new(),
                });
            entry.mode = mode;
            entry.cwd = cwd;
            entry.foreground = foreground;
            entry.turn_cancel = turn_cancel;
        } else {
            self.approval_registry.lock().unwrap().remove(session_id);
        }
    }

    fn prepare_system_prompt(
        &self,
        session_id: &str,
        prompt: Option<&schema::SystemPrompt>,
    ) -> Result<Option<(Arc<SystemPrompt>, PromptSection)>> {
        let Some(prompt) = prompt else {
            return Ok(None);
        };
        match &prompt.mode {
            schema::SystemPromptMode::Append => {}
            _ => {
                return Err(Error::invalid_params()
                    .data("unsupported systemPrompt mode (only `append` is advertised)"));
            }
        }
        if prompt.content.is_empty() {
            return Err(Error::invalid_params().data("systemPrompt.content must not be empty"));
        }
        let mut parts = Vec::with_capacity(prompt.content.len());
        for block in &prompt.content {
            match block {
                schema::ContentBlock::Text(text) => parts.push(text.text.as_str()),
                _ => {
                    return Err(Error::invalid_params()
                        .data("systemPrompt only supports `text` content blocks"));
                }
            }
        }
        let joined = parts.join("");
        let sys_prompt = self
            .app_ctx
            .get::<SystemPrompt>("systemPrompt")
            .ok_or_else(|| Error::internal_error().data("systemPrompt service unavailable"))?;
        let target_sid = session_id.to_owned();
        let section = PromptSection::new_contextual(
            format!("acp-client-system-prompt-{session_id}"),
            90,
            move |render_ctx| {
                (render_ctx.session_id == Some(target_sid.as_str())).then(|| joined.clone())
            },
        );
        Ok(Some((sys_prompt, section)))
    }

    async fn handle_initialize(
        &self,
        request: schema::InitializeRequest,
    ) -> Result<schema::InitializeResponse> {
        let session_caps = schema::SessionCapabilities::new()
            .delete(schema::SessionDeleteCapabilities::new())
            .title(schema::SessionTitleCapabilities::new())
            .additional_directories(schema::SessionAdditionalDirectoriesCapabilities::new())
            .system_prompt(schema::SessionSystemPromptCapabilities::new())
            .prompt(
                schema::PromptCapabilities::new()
                    .image(schema::PromptImageCapabilities::new())
                    .embedded_context(schema::PromptEmbeddedContextCapabilities::new()),
            )
            .mcp(
                schema::McpCapabilities::new()
                    .stdio(schema::McpStdioCapabilities::new())
                    .http(schema::McpHttpCapabilities::new()),
            );

        let caps = schema::AgentCapabilities::new().session(session_caps).auth(
            schema::AgentAuthCapabilities::new().status(schema::AuthStatusCapabilities::new()),
        );

        Ok(schema::InitializeResponse::new(
            request.protocol_version,
            schema::Implementation::new("mizar", env!("CARGO_PKG_VERSION")).title("Mizar"),
        )
        .capabilities(caps))
    }

    fn handle_auth_status(&self) -> schema::AuthStatusResponse {
        let configured = self
            .router()
            .is_some_and(|r| !r.config().providers.is_empty());
        let state = if configured {
            schema::AuthState::Authenticated
        } else {
            schema::AuthState::Unauthenticated
        };
        schema::AuthStatusResponse::new(state)
    }

    async fn handle_new_session(
        &self,
        request: schema::NewSessionRequest,
    ) -> Result<schema::NewSessionResponse> {
        require_absolute(&request.cwd)?;
        for dir in &request.additional_directories {
            require_absolute(dir)?;
        }
        let mcp_servers = parse_and_validate_mcp_servers(&request.mcp_servers, &request.cwd.0)?;

        let store = self.session_store()?;
        let session_id_str = Uuid::new_v4().to_string();
        let prompt = self.prepare_system_prompt(&session_id_str, request.system_prompt.as_ref())?;
        let available_commands =
            build_available_commands(&self.app_ctx, request.cwd.0.clone()).await;
        let mcp_fiber = mount_session_mcp_fiber(
            &self.scope_ctx,
            &session_id_str,
            request.cwd.0.clone(),
            mcp_servers,
        )
        .await?;

        let extra_dirs: Vec<PathBuf> = request
            .additional_directories
            .into_iter()
            .map(|p| p.0)
            .collect();
        // Publish the session only after validation and fallible setup succeed.
        store.create_with(SessionCreateOptions {
            id: Some(session_id_str.clone()),
            cwd: Some(request.cwd.0.display().to_string()),
            ..SessionCreateOptions::default()
        });
        let sys_cleanup = prompt.map(|(service, section)| service.section(section));
        self.apply_session_tool_env(&session_id_str, request.cwd.0.clone(), extra_dirs.clone());

        let options = self.default_options.clone();
        let foreground = self.make_foreground(session_id_str.clone());
        let config_options = build_config_options(self.router().as_deref(), &options);

        {
            let mut guard = self.sessions.lock().unwrap();
            guard.insert(
                session_id_str.clone(),
                ActiveSession {
                    cwd: request.cwd.0,
                    additional_directories: extra_dirs,
                    options,
                    foreground,
                    prompt_keys: PromptKeys::default(),
                    foreground_running: false,
                    cancel_epoch: 0,
                    next_prompt_ticket: 0,
                    held_prompts: VecDeque::new(),
                    turn_cancel: None,
                    mcp_fiber,
                    system_prompt_cleanup: sys_cleanup,
                },
            );
        }
        self.sync_approval_entry(&session_id_str);

        Ok(
            schema::NewSessionResponse::new(schema::SessionId::new(session_id_str))
                .config_options(config_options)
                .available_commands(available_commands),
        )
    }

    fn handle_list_sessions(
        &self,
        request: schema::ListSessionsRequest,
    ) -> Result<schema::ListSessionsResponse> {
        if let Some(cwd) = &request.cwd {
            require_absolute(cwd)?;
        }
        let offset: usize = match &request.cursor {
            None => 0,
            Some(cursor) => cursor
                .0
                .strip_prefix("offset:")
                .and_then(|n| n.parse::<usize>().ok())
                .ok_or_else(|| {
                    Error::invalid_params()
                        .data(format!("invalid session/list cursor `{}`", cursor.0))
                })?,
        };

        let store = self.session_store()?;
        let query = SessionListQuery {
            cwd: request.cwd.as_ref().map(|p| p.0.display().to_string()),
            limit: None,
            ..Default::default()
        };
        let mut headers = store
            .list_headers(&query)
            .map_err(|e| Error::internal_error().data(e.to_string()))?;

        let existing_ids: HashSet<String> = headers.iter().map(|h| h.id.clone()).collect();
        for s in store.list() {
            if s.is_ephemeral() || existing_ids.contains(&s.id) {
                continue;
            }
            let h = s.header();
            if h.is_subagent() {
                continue;
            }
            if let Some(filter) = &query.cwd
                && h.cwd.as_deref() != Some(filter.as_str())
            {
                continue;
            }
            headers.push(h);
        }
        headers.sort_by_key(|a| std::cmp::Reverse(a.updated_at_ms));

        if offset > headers.len() {
            return Err(Error::invalid_params().data("session/list cursor out of range"));
        }
        let page_end = (offset + LIST_PAGE_SIZE).min(headers.len());
        let next_cursor = (page_end < headers.len())
            .then(|| schema::SessionListCursor::new(format!("offset:{page_end}")));

        let active_dirs: HashMap<String, Vec<PathBuf>> = self
            .sessions
            .lock()
            .unwrap()
            .iter()
            .map(|(id, s)| (id.clone(), s.additional_directories.clone()))
            .collect();

        let items: Vec<schema::SessionInfo> = headers[offset..page_end]
            .iter()
            .filter_map(|h| header_to_session_info(h, active_dirs.get(&h.id)))
            .collect();

        let mut resp = schema::ListSessionsResponse::new(items);
        if let Some(cursor) = next_cursor {
            resp = resp.next_cursor(cursor);
        }
        Ok(resp)
    }

    async fn handle_resume_session(
        &self,
        request: schema::ResumeSessionRequest,
    ) -> Result<schema::ResumeSessionResponse> {
        require_absolute(&request.cwd)?;
        for dir in &request.additional_directories {
            require_absolute(dir)?;
        }
        let wants_replay = match &request.replay_from {
            None => false,
            Some(schema::ReplayFrom::Start(_)) => true,
            Some(_) => {
                return Err(Error::invalid_params().data("unsupported replayFrom cursor type"));
            }
        };
        let mcp_servers = parse_and_validate_mcp_servers(&request.mcp_servers, &request.cwd.0)?;

        let sid_str = request.session_id.0.to_string();
        let prompt = self.prepare_system_prompt(&sid_str, request.system_prompt.as_ref())?;
        let store = self.session_store()?;
        let session = store
            .get_for_resume(&sid_str)
            .ok_or_else(|| session_not_found(&request.session_id))?;

        let old_mcp = {
            let mut guard = self.sessions.lock().unwrap();
            guard.get_mut(&sid_str).and_then(|s| s.mcp_fiber.take())
        };
        if let Some(fiber) = old_mcp {
            fiber.dispose().await;
        }
        let new_mcp = mount_session_mcp_fiber(
            &self.scope_ctx,
            &sid_str,
            request.cwd.0.clone(),
            mcp_servers,
        )
        .await?;

        let extra_dirs: Vec<PathBuf> = request
            .additional_directories
            .into_iter()
            .map(|p| p.0)
            .collect();
        self.apply_session_tool_env(&sid_str, request.cwd.0.clone(), extra_dirs.clone());

        let all_entries = session.all_entries();
        let latest_sel = session.latest_selection();
        let title = session.header().title;

        let (options, foreground, old_cleanup) = {
            let mut guard = self.sessions.lock().unwrap();
            let entry = guard.entry(sid_str.clone()).or_insert_with(|| {
                let mut opts = self.default_options.clone();
                if let Some(sel) = &latest_sel {
                    if let Some(p) = &sel.provider {
                        opts.provider = p.clone();
                    }
                    if let Some(m) = &sel.model {
                        opts.model = m.clone();
                    }
                    if let Some(e) = sel.reasoning_effort {
                        opts.reasoning_effort = e;
                    }
                }
                ActiveSession {
                    cwd: request.cwd.0.clone(),
                    additional_directories: extra_dirs.clone(),
                    options: opts,
                    foreground: self.make_foreground(sid_str.clone()),
                    prompt_keys: PromptKeys::default(),
                    foreground_running: false,
                    cancel_epoch: 0,
                    next_prompt_ticket: 0,
                    held_prompts: VecDeque::new(),
                    turn_cancel: None,
                    mcp_fiber: None,
                    system_prompt_cleanup: None,
                }
            });
            entry.cwd = request.cwd.0.clone();
            entry.additional_directories = extra_dirs;
            entry.mcp_fiber = new_mcp;
            let old_cleanup = std::mem::replace(
                &mut entry.system_prompt_cleanup,
                prompt.map(|(service, section)| service.section(section)),
            );
            entry.prompt_keys.hydrate_from_entries(&all_entries);
            (entry.options.clone(), entry.foreground.clone(), old_cleanup)
        };
        remove_system_prompt(old_cleanup).await;
        self.sync_approval_entry(&sid_str);

        let sync_state = {
            let replay = self.replay.clone();
            let sid = request.session_id.clone();
            let foreground = foreground.clone();
            let title = title.clone();
            move || {
                if let Some(t) = title {
                    replay.emit(
                        &sid,
                        schema::SessionUpdate::SessionInfoUpdate(
                            schema::SessionInfoUpdate::new().title(t),
                        ),
                    );
                }
                replay.emit(
                    &sid,
                    schema::SessionUpdate::StateUpdate(foreground.current_snapshot()),
                );
            }
        };

        if wants_replay {
            let replay_updates = project_entries_for_replay(&all_entries);
            let replay_gate = self.replay.clone();
            let sid = request.session_id.clone();
            self.replay
                .run_replay(
                    &request.session_id,
                    move || async move {
                        for upd in replay_updates {
                            replay_gate.emit(&sid, upd);
                        }
                        Ok(())
                    },
                    sync_state,
                )
                .await?;
        } else {
            sync_state();
        }

        let config_options = build_config_options(self.router().as_deref(), &options);
        let available_commands =
            build_available_commands(&self.app_ctx, request.cwd.0.clone()).await;

        Ok(schema::ResumeSessionResponse::new()
            .config_options(config_options)
            .available_commands(available_commands))
    }

    async fn handle_close_session(
        &self,
        request: schema::CloseSessionRequest,
    ) -> Result<schema::CloseSessionResponse> {
        let sid_str = request.session_id.0.to_string();
        let exists = {
            let guard = self.sessions.lock().unwrap();
            guard.contains_key(&sid_str)
        };
        if !exists {
            return Err(session_not_found(&request.session_id));
        }

        self.cancel_session_work(&sid_str);
        self.wait_for_foreground_idle(&sid_str).await;

        let removed = {
            let mut guard = self.sessions.lock().unwrap();
            guard.remove(&sid_str)
        };
        self.approval_registry.lock().unwrap().remove(&sid_str);

        if let Some(mut active) = removed {
            active.foreground.dispose();
            remove_system_prompt(active.system_prompt_cleanup).await;
            if let Some(fiber) = active.mcp_fiber.take() {
                fiber.dispose().await;
            }
        }
        if let Ok(tools) = self.app_ctx.tools() {
            tools.clear_session_config(&sid_str);
        }
        if let Ok(store) = self.session_store() {
            let _ = mizar_jobs::unload_session_with_jobs(&self.app_ctx, &store, &sid_str).await;
        }
        Ok(schema::CloseSessionResponse::new())
    }

    async fn handle_delete_session(
        &self,
        request: schema::DeleteSessionRequest,
    ) -> Result<schema::DeleteSessionResponse> {
        let sid_str = request.session_id.0.to_string();
        let store = self.session_store()?;
        // Check ownership before closing anything. A cold delete must not replay
        // the session or run crash repair just to inspect its header.
        let visible = if let Some(session) = store.get_loaded(&sid_str) {
            !session.is_ephemeral() && !session.header().is_subagent()
        } else if let Some(storage) = self.app_ctx.session_persistence() {
            storage
                .load_header(&sid_str)
                .map_err(|e| Error::internal_error().data(e.to_string()))?
                .is_some_and(|header| !header.is_subagent())
        } else {
            false
        };
        if !visible {
            return Err(session_not_found(&request.session_id));
        }
        let is_active = self.sessions.lock().unwrap().contains_key(&sid_str);
        if is_active {
            let _ = self
                .handle_close_session(schema::CloseSessionRequest::new(request.session_id.clone()))
                .await?;
        }
        let deleted = store
            .delete(&sid_str)
            .map_err(|e| Error::internal_error().data(e.to_string()))?;
        if !deleted && !is_active {
            return Err(session_not_found(&request.session_id));
        }
        Ok(schema::DeleteSessionResponse::new())
    }

    fn handle_set_title(
        &self,
        request: schema::SetSessionTitleRequest,
    ) -> Result<schema::SetSessionTitleResponse> {
        let sid_str = request.session_id.0.to_string();
        let store = self.session_store()?;
        let session = store
            .get_for_resume(&sid_str)
            .ok_or_else(|| session_not_found(&request.session_id))?;

        let trimmed = request.title.trim().to_owned();
        if trimmed.is_empty() {
            session.clear_title();
        } else {
            session.set_title_with_source(trimmed.clone(), TitleSource::Manual);
        }
        Ok(schema::SetSessionTitleResponse::new(trimmed))
    }

    fn handle_set_config_option(
        &self,
        request: schema::SetSessionConfigOptionRequest,
    ) -> Result<schema::SetSessionConfigOptionResponse> {
        let sid_str = request.session_id.0.to_string();
        let router = self.router();
        let updated_opts = {
            let mut guard = self.sessions.lock().unwrap();
            let active = guard
                .get_mut(&sid_str)
                .ok_or_else(|| session_not_found(&request.session_id))?;
            apply_config_option(
                router.as_deref(),
                &mut active.options,
                &request.config_id,
                &request.value,
            )?;
            active.options.clone()
        };
        self.sync_approval_entry(&sid_str);

        if let Ok(store) = self.session_store()
            && let Some(session) = store.get_loaded(&sid_str)
        {
            session.record_selection(
                Some(updated_opts.provider.clone()),
                Some(updated_opts.model.clone()),
                Some(updated_opts.reasoning_effort),
            );
        }

        let config_options = build_config_options(router.as_deref(), &updated_opts);
        self.send_update(
            &request.session_id,
            schema::SessionUpdate::ConfigOptionUpdate(schema::ConfigOptionUpdate::new(
                config_options.clone(),
            )),
        );
        Ok(schema::SetSessionConfigOptionResponse::new(config_options))
    }

    fn cancel_session_work(&self, sid_str: &str) {
        let (turn_cancel, foreground) = {
            let mut guard = self.sessions.lock().unwrap();
            let Some(active) = guard.get_mut(sid_str) else {
                return;
            };
            active.cancel_epoch += 1;
            active.held_prompts.clear();
            (active.turn_cancel.clone(), active.foreground.clone())
        };
        foreground.cancel_actions();
        if let Some(cancel) = turn_cancel {
            cancel.cancel();
        }
        if let Ok(agent_loop) = self.agent_loop() {
            agent_loop.cancel(sid_str, true);
        }
        self.state_changed.notify_waiters();
    }

    async fn wait_for_foreground_idle(&self, sid_str: &str) {
        loop {
            let notified = self.state_changed.notified();
            let running = {
                let guard = self.sessions.lock().unwrap();
                guard.get(sid_str).is_some_and(|s| s.foreground_running)
            };
            if !running {
                return;
            }
            notified.await;
        }
    }

    fn admit_prompt(
        &self,
        request: &schema::PromptRequest,
        parsed: &ParsedPrompt,
    ) -> Result<PromptAdmission> {
        let sid_str = request.session_id.0.as_ref();
        let mut guard = self.sessions.lock().unwrap();
        let active = guard
            .get_mut(sid_str)
            .ok_or_else(|| session_not_found(&request.session_id))?;

        let message_id = if let Some(key) = &request.idempotency_key {
            match active.prompt_keys.admit(sid_str, key) {
                KeyAdmission::AlreadyInserted(id) => return Ok(PromptAdmission::RetryInserted(id)),
                KeyAdmission::JoinPending {
                    inserted,
                    withdrawn,
                } => {
                    return Ok(PromptAdmission::RetryPending {
                        inserted,
                        withdrawn,
                    });
                }
                KeyAdmission::New(message_id) => message_id,
            }
        } else {
            schema::MessageId::new(format!("acp-msg-{}", Uuid::new_v4()))
        };

        if !active.foreground_running && active.held_prompts.is_empty() {
            active.foreground_running = true;
            return Ok(PromptAdmission::RunNow { message_id });
        }

        let can_steer = parse_compact_command(&parsed.text).is_none()
            && active.held_prompts.is_empty()
            && self.app_ctx.agent_loop().is_ok();
        if can_steer {
            return Ok(PromptAdmission::SteerNow { message_id });
        }

        active.next_prompt_ticket += 1;
        let ticket = active.next_prompt_ticket;
        let cancel_epoch = active.cancel_epoch;
        active.held_prompts.push_back(ticket);
        Ok(PromptAdmission::Held {
            message_id,
            ticket,
            cancel_epoch,
        })
    }

    async fn wait_for_held_turn(
        &self,
        sid_str: &str,
        ticket: u64,
        cancel_epoch: u64,
        message_id: &schema::MessageId,
        request_cancel: RequestCancellation,
    ) -> Result<()> {
        loop {
            let notified = self.state_changed.notified();
            {
                let mut guard = self.sessions.lock().unwrap();
                let Some(active) = guard.get_mut(sid_str) else {
                    return Err(Error::request_cancelled().data("session was closed"));
                };
                if active.cancel_epoch != cancel_epoch {
                    active.held_prompts.retain(|&t| t != ticket);
                    active.prompt_keys.mark_withdrawn(message_id);
                    return Err(Error::request_cancelled().data("session was cancelled"));
                }
                if !active.foreground_running && active.held_prompts.front() == Some(&ticket) {
                    active.held_prompts.pop_front();
                    active.foreground_running = true;
                    return Ok(());
                }
            }
            tokio::select! {
                () = notified => {}
                () = request_cancel.cancelled() => {
                    let mut guard = self.sessions.lock().unwrap();
                    if let Some(active) = guard.get_mut(sid_str) {
                        active.held_prompts.retain(|&t| t != ticket);
                        active.prompt_keys.mark_withdrawn(message_id);
                    }
                    self.state_changed.notify_waiters();
                    return Err(Error::request_cancelled().data("prompt request was cancelled"));
                }
            }
        }
    }

    async fn wait_for_pending_retry(
        &self,
        mut inserted: watch::Receiver<Option<schema::MessageId>>,
        withdrawn: Arc<AtomicBool>,
        request_cancel: RequestCancellation,
    ) -> Result<schema::MessageId> {
        loop {
            if let Some(id) = inserted.borrow().clone() {
                return Ok(id);
            }
            if withdrawn.load(Ordering::Acquire) {
                return Err(
                    Error::request_cancelled().data("prompt was cancelled before insertion")
                );
            }
            tokio::select! {
                res = inserted.changed() => {
                    if res.is_err() {
                        return Err(Error::request_cancelled().data("prompt was cancelled before insertion"));
                    }
                }
                () = request_cancel.cancelled() => {
                    return Err(Error::request_cancelled().data("prompt retry was cancelled"));
                }
            }
        }
    }

    fn execute_prompt_turn(
        &self,
        session_id: schema::SessionId,
        message_id: schema::MessageId,
        parsed: ParsedPrompt,
        responder: Responder<schema::PromptResponse>,
        connection: &ConnectionTo<Client>,
    ) -> Result<()> {
        let sid_str = session_id.0.to_string();
        let store = match self.session_store() {
            Ok(s) => s,
            Err(err) => {
                self.release_foreground(&sid_str, None);
                return responder.respond_with_error(err);
            }
        };
        let Some(session) = store.get(&sid_str) else {
            self.release_foreground(&sid_str, None);
            return responder.respond_with_error(session_not_found(&session_id));
        };

        let (options, foreground, turn_cancel) = {
            let mut guard = self.sessions.lock().unwrap();
            let Some(active) = guard.get_mut(&sid_str) else {
                return responder.respond_with_error(session_not_found(&session_id));
            };
            let cancel = CancellationToken::new();
            active.turn_cancel = Some(cancel.clone());
            (active.options.clone(), active.foreground.clone(), cancel)
        };
        self.sync_approval_entry(&sid_str);

        if let Some(focus) = parse_compact_command(&parsed.text) {
            let meta = serde_json::json!({ ACP_MESSAGE_ID_META_KEY: message_id.0.as_ref() });
            session.append(SessionEvent::user_with_metadata(
                parsed.text.clone(),
                Vec::new(),
                Some(meta),
            ));
            if let Some(active) = self.sessions.lock().unwrap().get_mut(&sid_str) {
                active.prompt_keys.mark_inserted(&message_id);
            }
            responder.respond(schema::PromptResponse::new(message_id.clone()))?;
            self.send_update(
                &session_id,
                schema::SessionUpdate::UserMessage(
                    schema::UserMessage::new(message_id).content(parsed.echo_blocks),
                ),
            );
            foreground.start();

            let agent = self.clone();
            return connection.spawn(async move {
                let stop_reason = agent
                    .run_local_compact(&session, &options, focus, turn_cancel.clone())
                    .await;
                agent.release_foreground(&sid_str, Some(stop_reason));
                Ok(())
            });
        }

        let msg_id_str = message_id.0.to_string();
        let insert_rx = self
            .insertion_waiters
            .register(&sid_str, msg_id_str.clone(), None);
        let run_opts = RunOptions {
            provider: Some(options.provider.clone()),
            model: Some(options.model.clone()),
            reasoning_effort: Some(options.reasoning_effort),
            images: parsed.images,
            metadata: Some(serde_json::json!({ ACP_MESSAGE_ID_META_KEY: msg_id_str })),
            ..RunOptions::default()
        };

        let agent = self.clone();
        let input_text = parsed.text;
        let echo_blocks = parsed.echo_blocks;
        connection.spawn(async move {
            let agent_loop = match agent.agent_loop() {
                Ok(l) => l,
                Err(err) => {
                    agent.insertion_waiters.cancel_waiter(&msg_id_str);
                    agent.release_foreground(&sid_str, None);
                    return responder.respond_with_error(err);
                }
            };

            let loop_cancel = turn_cancel.clone();
            let loop_session = Arc::clone(&session);
            let waiters = agent.insertion_waiters.clone();
            let turn_handle = tokio::spawn(async move {
                let result = agent_loop
                    .run_with_report(Arc::clone(&loop_session), input_text, loop_cancel, run_opts)
                    .await;
                waiters.finish_turn(&loop_session.id, &agent_loop);
                result
            });

            let inserted = insert_rx.await.is_ok();
            if !inserted {
                let err = match turn_handle.await {
                    Ok(Err(e)) if e.is_cancelled() => {
                        Error::request_cancelled().data("prompt cancelled before insertion")
                    }
                    Ok(Err(e)) => Error::internal_error().data(e.to_string()),
                    Ok(Ok(_)) => Error::internal_error().data("prompt finished without insertion"),
                    Err(e) => Error::internal_error().data(format!("turn task panicked: {e}")),
                };
                agent.withdraw_prompt_key(&sid_str, &message_id);
                agent.release_foreground(&sid_str, None);
                return responder.respond_with_error(err);
            }

            if let Some(active) = agent.sessions.lock().unwrap().get_mut(&sid_str) {
                active.prompt_keys.mark_inserted(&message_id);
            }
            let _ = responder.respond(schema::PromptResponse::new(message_id.clone()));
            agent.send_update(
                &session_id,
                schema::SessionUpdate::UserMessage(
                    schema::UserMessage::new(message_id).content(echo_blocks),
                ),
            );
            foreground.start();

            let stop_reason = match turn_handle.await {
                Ok(Ok(report)) => map_turn_end_reason(&report.reason),
                Ok(Err(err)) => {
                    if err.is_cancelled() || turn_cancel.is_cancelled() {
                        schema::StopReason::Cancelled
                    } else {
                        schema::StopReason::Error(
                            schema::ErrorStopReason::new()
                                .error(schema::Error::internal_error().data(err.to_string())),
                        )
                    }
                }
                Err(join_err) => schema::StopReason::Error(schema::ErrorStopReason::new().error(
                    schema::Error::internal_error().data(format!("turn task failed: {join_err}")),
                )),
            };
            agent.release_foreground(&sid_str, Some(stop_reason));
            Ok(())
        })
    }

    async fn run_local_compact(
        &self,
        session: &Arc<Session>,
        options: &SessionRuntimeOptions,
        focus: Option<String>,
        cancel: CancellationToken,
    ) -> schema::StopReason {
        let Some(handoff) = self.app_ctx.get::<HandoffRuntime>("handoff") else {
            return schema::StopReason::Error(
                schema::ErrorStopReason::new()
                    .error(schema::Error::internal_error().data("handoff service is not enabled")),
            );
        };
        let agent_loop = match self.agent_loop() {
            Ok(agent_loop) => agent_loop,
            Err(err) => {
                return schema::StopReason::Error(
                    schema::ErrorStopReason::new()
                        .error(schema::Error::internal_error().data(err.to_string())),
                );
            }
        };
        let options = ManualHandoffOptions {
            provider: Some(options.provider.clone()),
            model: Some(options.model.clone()),
            focus,
        };
        let result = agent_loop
            .run_maintenance(&session.id, move |maintenance_cancel| {
                let session = Arc::clone(session);
                async move {
                    handoff
                        .handoff_now(session, options, maintenance_cancel)
                        .await
                }
            })
            .await;
        match result {
            Ok(Ok(_)) => schema::StopReason::EndTurn,
            Ok(Err(_)) | Err(_) if cancel.is_cancelled() => schema::StopReason::Cancelled,
            Ok(Err(err)) => schema::StopReason::Error(
                schema::ErrorStopReason::new()
                    .error(schema::Error::internal_error().data(err.to_string())),
            ),
            Err(err) if err.is_cancelled() => schema::StopReason::Cancelled,
            Err(err) => schema::StopReason::Error(
                schema::ErrorStopReason::new()
                    .error(schema::Error::internal_error().data(err.to_string())),
            ),
        }
    }

    fn withdraw_prompt_key(&self, sid_str: &str, message_id: &schema::MessageId) {
        if let Some(active) = self.sessions.lock().unwrap().get_mut(sid_str) {
            active.prompt_keys.mark_withdrawn(message_id);
        }
    }

    fn release_foreground(&self, sid_str: &str, stop_reason: Option<schema::StopReason>) {
        let foreground = {
            let mut guard = self.sessions.lock().unwrap();
            let Some(active) = guard.get_mut(sid_str) else {
                return;
            };
            active.foreground_running = false;
            active.turn_cancel = None;
            active.foreground.clone()
        };
        self.sync_approval_entry(sid_str);
        if stop_reason.is_some() || !foreground.is_idle() {
            foreground.finish_idle(stop_reason);
        }
        self.state_changed.notify_waiters();
    }

    fn handle_cancel_tool_call(&self, session_id: &schema::SessionId, call_id: &str) -> Result<()> {
        let sid_str = session_id.0.as_ref();
        if !self.sessions.lock().unwrap().contains_key(sid_str) {
            return Err(session_not_found(session_id));
        }
        if let Ok(agent_loop) = self.agent_loop() {
            let _ = agent_loop.cancel_tool_call(sid_str, call_id);
        }
        Ok(())
    }

    async fn dispose_all(&self) {
        let sids: Vec<String> = self.sessions.lock().unwrap().keys().cloned().collect();
        for sid in &sids {
            self.cancel_session_work(sid);
        }
        for sid in &sids {
            self.wait_for_foreground_idle(sid).await;
        }
        let drained: Vec<(String, ActiveSession)> = self.sessions.lock().unwrap().drain().collect();
        self.approval_registry.lock().unwrap().clear();
        for (sid, mut active) in drained {
            active.foreground.dispose();
            remove_system_prompt(active.system_prompt_cleanup).await;
            if let Some(fiber) = active.mcp_fiber.take() {
                fiber.dispose().await;
            }
            if let Ok(tools) = self.app_ctx.tools() {
                tools.clear_session_config(&sid);
            }
            if let Ok(store) = self.session_store() {
                let _ = mizar_jobs::unload_session_with_jobs(&self.app_ctx, &store, &sid).await;
            }
        }
    }
}

pub async fn run_acp(cfg: AcpCliConfig) -> std::result::Result<(), String> {
    let runtime = start_runtime(cfg).await?;
    let holder: Arc<Mutex<Option<AcpAgent>>> = Arc::new(Mutex::new(None));
    let runtime_arc = Arc::new(runtime);

    let ensure_agent = |holder: &Arc<Mutex<Option<AcpAgent>>>,
                        runtime_arc: &Arc<StartedAcpRuntime>,
                        conn: &ConnectionTo<Client>|
     -> Result<AcpAgent> {
        let mut guard = holder.lock().unwrap();
        if let Some(existing) = guard.as_ref() {
            return Ok(existing.clone());
        }
        let created = AcpAgent::new(runtime_arc, conn.clone())?;
        *guard = Some(created.clone());
        Ok(created)
    };

    let serve_result = Agent
        .v2()
        .name("mizar")
        .on_receive_request(
            {
                let holder = Arc::clone(&holder);
                let runtime_arc = Arc::clone(&runtime_arc);
                async move |request: schema::InitializeRequest,
                            responder: Responder<schema::InitializeResponse>,
                            connection: ConnectionTo<Client>| {
                    let agent = match ensure_agent(&holder, &runtime_arc, &connection) {
                        Ok(a) => a,
                        Err(err) => return responder.respond_with_error(err),
                    };
                    let resp = agent.handle_initialize(request).await;
                    responder.respond_with_result(resp)
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let holder = Arc::clone(&holder);
                async move |_request: schema::AuthStatusRequest,
                            responder: Responder<schema::AuthStatusResponse>,
                            _connection: ConnectionTo<Client>| {
                    let Some(agent) = holder.lock().unwrap().clone() else {
                        return responder
                            .respond_with_error(Error::invalid_request().data("not initialized"));
                    };
                    responder.respond(agent.handle_auth_status())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let holder = Arc::clone(&holder);
                async move |request: schema::NewSessionRequest,
                            responder: Responder<schema::NewSessionResponse>,
                            connection: ConnectionTo<Client>| {
                    let Some(agent) = holder.lock().unwrap().clone() else {
                        return responder
                            .respond_with_error(Error::invalid_request().data("not initialized"));
                    };
                    connection.spawn(async move {
                        let resp = agent.handle_new_session(request).await;
                        responder.respond_with_result(resp)
                    })
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let holder = Arc::clone(&holder);
                async move |request: schema::ListSessionsRequest,
                            responder: Responder<schema::ListSessionsResponse>,
                            _connection: ConnectionTo<Client>| {
                    let Some(agent) = holder.lock().unwrap().clone() else {
                        return responder
                            .respond_with_error(Error::invalid_request().data("not initialized"));
                    };
                    responder.respond_with_result(agent.handle_list_sessions(request))
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let holder = Arc::clone(&holder);
                async move |request: schema::ResumeSessionRequest,
                            responder: Responder<schema::ResumeSessionResponse>,
                            connection: ConnectionTo<Client>| {
                    let Some(agent) = holder.lock().unwrap().clone() else {
                        return responder
                            .respond_with_error(Error::invalid_request().data("not initialized"));
                    };
                    connection.spawn(async move {
                        let resp = agent.handle_resume_session(request).await;
                        responder.respond_with_result(resp)
                    })
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let holder = Arc::clone(&holder);
                async move |request: schema::CloseSessionRequest,
                            responder: Responder<schema::CloseSessionResponse>,
                            connection: ConnectionTo<Client>| {
                    let Some(agent) = holder.lock().unwrap().clone() else {
                        return responder
                            .respond_with_error(Error::invalid_request().data("not initialized"));
                    };
                    connection.spawn(async move {
                        let resp = agent.handle_close_session(request).await;
                        responder.respond_with_result(resp)
                    })
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let holder = Arc::clone(&holder);
                async move |request: schema::DeleteSessionRequest,
                            responder: Responder<schema::DeleteSessionResponse>,
                            connection: ConnectionTo<Client>| {
                    let Some(agent) = holder.lock().unwrap().clone() else {
                        return responder
                            .respond_with_error(Error::invalid_request().data("not initialized"));
                    };
                    connection.spawn(async move {
                        let resp = agent.handle_delete_session(request).await;
                        responder.respond_with_result(resp)
                    })
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let holder = Arc::clone(&holder);
                async move |request: schema::SetSessionTitleRequest,
                            responder: Responder<schema::SetSessionTitleResponse>,
                            _connection: ConnectionTo<Client>| {
                    let Some(agent) = holder.lock().unwrap().clone() else {
                        return responder
                            .respond_with_error(Error::invalid_request().data("not initialized"));
                    };
                    responder.respond_with_result(agent.handle_set_title(request))
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let holder = Arc::clone(&holder);
                async move |request: schema::SetSessionConfigOptionRequest,
                            responder: Responder<schema::SetSessionConfigOptionResponse>,
                            _connection: ConnectionTo<Client>| {
                    let Some(agent) = holder.lock().unwrap().clone() else {
                        return responder
                            .respond_with_error(Error::invalid_request().data("not initialized"));
                    };
                    responder.respond_with_result(agent.handle_set_config_option(request))
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let holder = Arc::clone(&holder);
                async move |request: schema::CancelToolCallRequest,
                            responder: Responder<schema::CancelToolCallResponse>,
                            _connection: ConnectionTo<Client>| {
                    let Some(agent) = holder.lock().unwrap().clone() else {
                        return responder
                            .respond_with_error(Error::invalid_request().data("not initialized"));
                    };
                    let res = agent
                        .handle_cancel_tool_call(&request.session_id, request.tool_call_id.0.as_ref())
                        .map(|()| schema::CancelToolCallResponse::new());
                    responder.respond_with_result(res)
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let holder = Arc::clone(&holder);
                async move |request: schema::CancelTerminalRequest,
                            responder: Responder<schema::CancelTerminalResponse>,
                            _connection: ConnectionTo<Client>| {
                    let Some(agent) = holder.lock().unwrap().clone() else {
                        return responder
                            .respond_with_error(Error::invalid_request().data("not initialized"));
                    };
                    let res = agent
                        .handle_cancel_tool_call(&request.session_id, request.terminal_id.0.as_ref())
                        .map(|()| schema::CancelTerminalResponse::new());
                    responder.respond_with_result(res)
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let holder = Arc::clone(&holder);
                async move |request: schema::PromptRequest,
                            responder: Responder<schema::PromptResponse>,
                            connection: ConnectionTo<Client>| {
                    let Some(agent) = holder.lock().unwrap().clone() else {
                        return responder
                            .respond_with_error(Error::invalid_request().data("not initialized"));
                    };
                    let parsed = match parse_prompt_blocks(&request.prompt) {
                        Ok(p) => p,
                        Err(err) => return responder.respond_with_error(err),
                    };
                    match agent.admit_prompt(&request, &parsed) {
                        Err(err) => responder.respond_with_error(err),
                        Ok(PromptAdmission::RetryInserted(message_id)) => {
                            responder.respond(schema::PromptResponse::new(message_id))
                        }
                        Ok(PromptAdmission::RetryPending {
                            inserted,
                            withdrawn,
                        }) => {
                            let cancel = responder.cancellation();
                            connection.spawn(async move {
                                let res = agent
                                    .wait_for_pending_retry(inserted, withdrawn, cancel)
                                    .await
                                    .map(schema::PromptResponse::new);
                                responder.respond_with_result(res)
                            })
                        }
                        Ok(PromptAdmission::RunNow { message_id }) => agent.execute_prompt_turn(
                            request.session_id,
                            message_id,
                            parsed,
                            responder,
                            &connection,
                        ),
                        Ok(PromptAdmission::SteerNow { message_id }) => {
                            let sid_str = request.session_id.0.to_string();
                            let msg_id_str = message_id.0.to_string();
                            let message = InboxMessage::user(parsed.text.clone(), parsed.images.clone())
                                .with_metadata(Some(serde_json::json!({ ACP_MESSAGE_ID_META_KEY: msg_id_str })));
                            let inbox_id = message.id.clone();
                            let mut steer_rx = agent.insertion_waiters.register(&sid_str, msg_id_str.clone(), Some(inbox_id.clone()));
                            let steered = agent.agent_loop().is_ok_and(|agent_loop| agent_loop.try_inject_step(&sid_str, message));
                            if steered {
                                let echo_blocks = parsed.echo_blocks;
                                let sid = request.session_id.clone();
                                let req_cancel = responder.cancellation();
                                return connection.spawn(async move {
                                    let inserted = tokio::select! {
                                        res = &mut steer_rx => res.is_ok(),
                                        () = req_cancel.cancelled() => {
                                            if agent.agent_loop().is_ok_and(|l| l.remove_inbox_message(&sid_str, &inbox_id)) {
                                                agent.insertion_waiters.cancel_waiter(&msg_id_str);
                                                false
                                            } else {
                                                // The loop already claimed the message. Its insertion decides the reply.
                                                steer_rx.await.is_ok()
                                            }
                                        }
                                    };
                                    if !inserted {
                                        agent.withdraw_prompt_key(&sid_str, &message_id);
                                        return responder.respond_with_error(
                                            Error::request_cancelled().data("steered prompt was not inserted"),
                                        );
                                    }
                                    if let Some(active) = agent.sessions.lock().unwrap().get_mut(&sid_str) {
                                        active.prompt_keys.mark_inserted(&message_id);
                                    }
                                    let _ = responder.respond(schema::PromptResponse::new(message_id.clone()));
                                    agent.send_update(
                                        &sid,
                                        schema::SessionUpdate::UserMessage(
                                            schema::UserMessage::new(message_id).content(echo_blocks),
                                        ),
                                    );
                                    Ok(())
                                });
                            }

                            agent.insertion_waiters.cancel_waiter(&msg_id_str);
                            let (ticket, cancel_epoch) = {
                                let mut guard = agent.sessions.lock().unwrap();
                                let Some(active) = guard.get_mut(&sid_str) else {
                                    return responder
                                        .respond_with_error(session_not_found(&request.session_id));
                                };
                                active.next_prompt_ticket += 1;
                                let t = active.next_prompt_ticket;
                                active.held_prompts.push_back(t);
                                (t, active.cancel_epoch)
                            };
                            let req_cancel = responder.cancellation();
                            let held_conn = connection.clone();
                            connection.spawn(async move {
                                match agent
                                    .wait_for_held_turn(
                                        &sid_str,
                                        ticket,
                                        cancel_epoch,
                                        &message_id,
                                        req_cancel,
                                    )
                                    .await
                                {
                                    Ok(()) => agent.execute_prompt_turn(
                                        request.session_id,
                                        message_id,
                                        parsed,
                                        responder,
                                        &held_conn,
                                    ),
                                    Err(err) => responder.respond_with_error(err),
                                }
                            })
                        }
                        Ok(PromptAdmission::Held {
                            message_id,
                            ticket,
                            cancel_epoch,
                        }) => {
                            let sid_str = request.session_id.0.to_string();
                            let req_cancel = responder.cancellation();
                            let held_conn = connection.clone();
                            connection.spawn(async move {
                                match agent
                                    .wait_for_held_turn(
                                        &sid_str,
                                        ticket,
                                        cancel_epoch,
                                        &message_id,
                                        req_cancel,
                                    )
                                    .await
                                {
                                    Ok(()) => agent.execute_prompt_turn(
                                        request.session_id,
                                        message_id,
                                        parsed,
                                        responder,
                                        &held_conn,
                                    ),
                                    Err(err) => responder.respond_with_error(err),
                                }
                            })
                        }
                    }
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            {
                let holder = Arc::clone(&holder);
                async move |notification: schema::CancelSessionNotification,
                            _connection: ConnectionTo<Client>| {
                    if let Some(agent) = holder.lock().unwrap().clone() {
                        agent.cancel_session_work(notification.session_id.0.as_ref());
                    }
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_to(Stdio::new())
        .await;

    let agent_to_dispose = holder.lock().unwrap().clone();
    if let Some(agent) = agent_to_dispose {
        agent.dispose_all().await;
    }
    if let Ok(agent_loop) = runtime_arc.app.agent_loop() {
        agent_loop.shutdown().await;
    }
    if let Some(jobs) = runtime_arc
        .app
        .get::<mizar_jobs::JobsRuntime>(mizar_jobs::SERVICE_JOBS)
    {
        jobs.shutdown().await;
    }
    runtime_arc.connection_scope.dispose().await;
    runtime_arc.app.fiber().dispose().await;

    let _ = ACP_PROTOCOL_VERSION;
    serve_result.map_err(|e| format!("ACP v2 server exited with error: {e}"))
}

async fn remove_system_prompt(cleanup: Option<cordis::Cleanup>) {
    match cleanup {
        Some(cordis::Cleanup::Sync(remove)) => remove(),
        Some(cordis::Cleanup::Async(remove)) => remove().await,
        None => {}
    }
}

fn require_absolute(path: &schema::AbsolutePath) -> Result<()> {
    if !path.0.is_absolute() {
        return Err(
            Error::invalid_params().data(format!("path must be absolute: {}", path.0.display()))
        );
    }
    Ok(())
}

fn session_not_found(session_id: &schema::SessionId) -> Error {
    Error::new(-32002, "Session not found")
        .data(serde_json::json!({ "sessionId": session_id.0.as_ref() }))
}

fn header_to_session_info(
    header: &SessionHeader,
    additional: Option<&Vec<PathBuf>>,
) -> Option<schema::SessionInfo> {
    let cwd = PathBuf::from(header.cwd.as_deref()?);
    if !cwd.is_absolute() {
        return None;
    }
    let mut info = schema::SessionInfo::new(
        schema::SessionId::new(header.id.clone()),
        schema::AbsolutePath::new(cwd),
    );
    if let Some(dirs) = additional
        && !dirs.is_empty()
    {
        info = info.additional_directories(
            dirs.iter()
                .filter(|p| p.is_absolute())
                .cloned()
                .map(schema::AbsolutePath::new),
        );
    }
    if let Some(title) = &header.title {
        info = info.title(title.clone());
    }
    if let Ok(millis) = i64::try_from(header.updated_at_ms)
        && let Some(dt) = chrono::DateTime::from_timestamp_millis(millis)
    {
        info = info.updated_at(dt.to_rfc3339());
    }
    Some(info)
}
