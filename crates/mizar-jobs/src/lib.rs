pub mod log;
pub mod registry;
pub mod tool;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use cordis::{BoxError, BoxFuture, Cleanup, Context, CordisError, Inject, Plugin, Service};
use mizar_session::SessionStore;
use mizar_tools::ToolsContextExt;
use tokio_util::sync::CancellationToken;

pub use log::{DEFAULT_LOG_CAPACITY, DEFAULT_PAGE_BYTES, LogPage, MAX_PAGE_BYTES, MIN_PAGE_BYTES};
pub use registry::{
    ControllerGuard, DirectWaitGuard, ForegroundGuard, HOST_LOG_BUDGET, JobAction, JobEventPayload,
    JobRegistry, JobSettlement, JobSnapshot, JobStatus, MAX_ACTIVE_HOST, MAX_ACTIVE_PER_SESSION,
    MAX_TERMINAL_HOST, MAX_TERMINAL_PER_SESSION, OwnerToken, SettleCause, StopReason,
    TERMINAL_RETENTION, WaitOutcome, WaitReason, is_read_only_job_action, parse_job_args,
};
pub use tool::{JOB_TOOL_NAME, create_job_tool};

pub const SERVICE_JOBS: &str = "jobs";
pub const EVENT_JOB_STARTED: &str = "job/started";
pub const EVENT_JOB_FINISHED: &str = "job/finished";
pub const DEFAULT_INLINE_OUTPUT_BYTES: usize = 2048;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum JobNotificationMode {
    Off,
    Quiet,
    #[default]
    Wakeup,
}

impl JobNotificationMode {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Self::Off),
            "quiet" => Some(Self::Quiet),
            "wakeup" => Some(Self::Wakeup),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobsConfig {
    pub enabled: bool,
    pub notify: JobNotificationMode,
    pub max_consecutive_wakes: Option<usize>,
    pub inline_output_bytes: usize,
    pub promote_on_timeout: bool,
    pub max_active_per_session: usize,
}

impl Default for JobsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            notify: JobNotificationMode::Wakeup,
            max_consecutive_wakes: None,
            inline_output_bytes: DEFAULT_INLINE_OUTPUT_BYTES,
            promote_on_timeout: true,
            max_active_per_session: MAX_ACTIVE_PER_SESSION,
        }
    }
}

#[derive(Clone)]
pub struct JobsProducer {
    registry: Arc<JobRegistry>,
    producer_id: u64,
    closed: Arc<std::sync::atomic::AtomicBool>,
}

impl JobsProducer {
    pub fn id(&self) -> u64 {
        self.producer_id
    }

    pub fn is_open(&self) -> bool {
        !self.closed.load(Ordering::SeqCst)
    }

    pub async fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.registry.close_producer(self.producer_id).await;
    }

    pub fn registry(&self) -> Arc<JobRegistry> {
        Arc::clone(&self.registry)
    }

    pub fn owner_for(&self, session: &Arc<mizar_session::Session>) -> Result<OwnerToken, String> {
        self.registry.owner_for(session, self.producer_id)
    }
}

pub struct JobsRuntime {
    registry: Arc<JobRegistry>,
    config: Mutex<JobsConfig>,
    producer_seq: AtomicU64,
    shutdown: CancellationToken,
}

impl JobsRuntime {
    pub fn registry(&self) -> &Arc<JobRegistry> {
        &self.registry
    }

    pub fn config(&self) -> JobsConfig {
        self.config.lock().unwrap().clone()
    }

    pub fn update_config(&self, config: &JobsConfig) {
        self.registry.set_notification_config(
            config.notify,
            config.max_consecutive_wakes,
            config.inline_output_bytes,
        );
        *self.config.lock().unwrap() = config.clone();
    }

    pub fn new_producer(&self) -> JobsProducer {
        let producer_id = self.producer_seq.fetch_add(1, Ordering::SeqCst) + 1;
        self.registry.open_producer(producer_id);
        JobsProducer {
            registry: Arc::clone(&self.registry),
            producer_id,
            closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    fn session_registered(&self, session: &Arc<mizar_session::Session>) {
        self.registry.register_session(session)
    }

    /// Stop work from a revoked delegation while retaining in-memory conversation history.
    pub async fn stop_session_jobs(
        &self,
        session: &Arc<mizar_session::Session>,
    ) -> Result<(), String> {
        self.registry.shutdown_session(session).await?;
        self.registry.reopen(session);
        Ok(())
    }

    pub fn has_active_jobs(&self, session_id: &str) -> bool {
        self.registry.has_active_jobs(session_id)
    }

    pub fn has_jobs(&self, session_id: &str) -> bool {
        self.registry.has_jobs(session_id)
    }

    pub async fn shutdown(&self) {
        self.shutdown.cancel();
        self.registry.shutdown().await;
    }
}

#[derive(Clone, Copy, Default)]
pub struct JobsPlugin;

impl Plugin for JobsPlugin {
    type Config = JobsConfig;

    fn name(&self) -> Option<&str> {
        Some("jobs")
    }

    fn inject(&self) -> Inject {
        Inject::from(["sessions", "tools"])
    }

    fn apply(
        &self,
        ctx: Context,
        config: Self::Config,
    ) -> BoxFuture<'static, Result<Option<Cleanup>, BoxError>> {
        Box::pin(async move {
            if !config.enabled {
                return Ok(None);
            }
            let sessions = ctx.service::<SessionStore>("sessions")?;
            let tools = ctx.tools()?;
            let registry = Arc::new(JobRegistry::new(ctx.clone(), &config));
            let shutdown = CancellationToken::new();
            let runtime = Arc::new(JobsRuntime {
                registry: Arc::clone(&registry),
                config: Mutex::new(config.clone()),
                producer_seq: AtomicU64::new(0),
                shutdown: shutdown.clone(),
            });
            ctx.provide(SERVICE_JOBS, Arc::clone(&runtime))?;

            let tool = create_job_tool(Arc::clone(&registry));
            let controller_registry = Arc::clone(&registry);
            {
                let tools = Arc::clone(&tools);
                ctx.effect("jobs.tool", move || tools.register(tool).map(Some))?;
                ctx.effect("jobs.controller", move || {
                    let controller = controller_registry.attach_controller(JOB_TOOL_NAME);
                    Ok::<_, mizar_tools::ToolError>(Some(Cleanup::sync(move || drop(controller))))
                })?;
            }

            let store = Arc::clone(&sessions);
            let runtime_loaded = Arc::clone(&runtime);
            ctx.on(
                mizar_session::EVENT_SESSION_LOADED,
                move |ev: &mizar_session::SessionLoadedPayload| {
                    runtime_loaded.session_registered(&ev.session);
                },
            )?;
            let runtime_created = Arc::clone(&runtime);
            ctx.on(
                mizar_session::EVENT_SESSION_CREATED,
                move |ev: &mizar_session::SessionCreatedPayload| {
                    runtime_created.session_registered(&ev.session);
                },
            )?;
            let registry_unload = Arc::clone(&registry);
            ctx.on(
                mizar_session::EVENT_SESSION_UNLOADED,
                move |ev: &mizar_session::SessionUnloadedPayload| {
                    registry_unload.retire_session(&ev.session_id, &store);
                },
            )?;
            for session in sessions.list() {
                runtime.session_registered(&session);
            }

            let finished = Arc::clone(&registry);
            ctx.on(EVENT_JOB_FINISHED, move |ev: &JobEventPayload| {
                if !ev.awaited && ev.cause != Some(SettleCause::Teardown) {
                    finished.deliver_notice(&ev.job.id);
                }
            })?;
            let registry_steer = Arc::clone(&registry);
            ctx.on(
                mizar_agent_loop::EVENT_AGENT_INBOX_INSERTED,
                move |ev: &mizar_agent_loop::AgentInboxInsertedEvent| {
                    if ev.lane == mizar_agent_loop::InboxLane::NextStep
                        && ev.source == mizar_agent_loop::MessageSource::User
                    {
                        registry_steer.notify_steer(&ev.session_id);
                    }
                },
            )?;

            let claimed_registry = Arc::clone(&registry);
            ctx.on(
                mizar_agent_loop::EVENT_AGENT_INBOX_CLAIMED,
                move |ev: &mizar_agent_loop::AgentInboxClaimedEvent| {
                    claimed_registry.on_inbox_claimed(
                        &ev.session_id,
                        &ev.message_id,
                        ev.source.is_user(),
                    );
                },
            )?;

            let discarded_registry = Arc::clone(&registry);
            ctx.on(
                mizar_agent_loop::EVENT_AGENT_INBOX_DISCARDED,
                move |ev: &mizar_agent_loop::AgentInboxDiscardedEvent| {
                    discarded_registry.on_inbox_discarded(&ev.session_id, &ev.message_ids);
                },
            )?;

            let input_registry = Arc::clone(&registry);
            ctx.on(
                mizar_agent_loop::EVENT_AGENT_TURN_INPUT,
                move |ev: &mizar_agent_loop::AgentTurnInputEvent| {
                    input_registry.reset_wake_budget(&ev.session);
                },
            )?;

            let maintenance = Arc::clone(&registry);
            let timer_cancel = shutdown.clone();
            let timer = tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = timer_cancel.cancelled() => break,
                        _ = tokio::time::sleep(std::time::Duration::from_secs(10)) => maintenance.purge_expired(),
                    }
                }
            });
            ctx.effect("jobs.cleanup", move || {
                Ok::<_, CordisError>(Some(Cleanup::async_fn(move || async move {
                    shutdown.cancel();
                    registry.shutdown().await;
                    let _ = timer.await;
                })))
            })?;

            Ok(None)
        })
    }
}

impl Service for JobsRuntime {
    type Config = JobsConfig;

    fn service_name() -> &'static str {
        SERVICE_JOBS
    }

    fn plugin_name() -> &'static str {
        "JobsRuntime"
    }

    fn inject() -> Inject {
        Inject::from(["sessions", "tools"])
    }

    fn create(ctx: &Context, config: Self::Config) -> Result<Arc<Self>, CordisError> {
        Ok(Arc::new(Self {
            registry: Arc::new(JobRegistry::new(ctx.clone(), &config)),
            config: Mutex::new(config),
            producer_seq: AtomicU64::new(0),
            shutdown: CancellationToken::new(),
        }))
    }
}

pub trait JobsContextExt {
    fn jobs(&self) -> Result<Arc<JobsRuntime>, CordisError>;
}

impl JobsContextExt for Context {
    fn jobs(&self) -> Result<Arc<JobsRuntime>, CordisError> {
        self.service::<JobsRuntime>(SERVICE_JOBS)
    }
}

pub async fn unload_session_with_jobs(
    ctx: &Context,
    sessions: &Arc<SessionStore>,
    session_id: &str,
) -> mizar_session::PersistenceResult<bool> {
    let Some(session) = sessions.get_loaded(session_id) else {
        return Ok(false);
    };
    let jobs = ctx.get::<JobsRuntime>(SERVICE_JOBS);
    let agent_loop = ctx.get::<mizar_agent_loop::AgentLoop>("agentLoop");
    if let Some(agent_loop) = &agent_loop {
        agent_loop.close_session(&session.id);
    }
    let sessions = Arc::clone(sessions);
    tokio::spawn(async move {
        if let Some(rt) = &jobs
            && let Err(err) = rt.registry.shutdown_session(&session).await
        {
            if let Some(agent_loop) = &agent_loop {
                agent_loop.reopen_session(&session.id);
            }
            return Err(mizar_session::PersistenceError::Backend(err));
        }
        let instance = Arc::clone(&session);
        let result = tokio::task::spawn_blocking(move || sessions.unload_instance(&instance))
            .await
            .unwrap_or_else(|e| Err(mizar_session::PersistenceError::Backend(e.to_string())));
        if !matches!(result, Ok(true))
            && let Some(rt) = jobs
        {
            rt.registry.reopen(&session);
        }
        if !matches!(result, Ok(true))
            && let Some(agent_loop) = &agent_loop
        {
            agent_loop.reopen_session(&session.id);
        }
        result
    })
    .await
    .map_err(|e| {
        mizar_session::PersistenceError::Backend(format!("session unload task failed: {e}"))
    })?
}
