//! Mizar 会话后台任务管理器（`jobs` 服务）。
//!
//! 提供通用任务类型、注册表、脱敏增量日志环、`JobsPlugin` 与 `job` 工具。
//! 首个生产者由 `mizar-tools-coding` 提供，注册表只接收输出、停止请求及结算结果。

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
    HOST_LOG_BUDGET, JobAction, JobEventPayload, JobRegistry, JobSettlement, JobSnapshot,
    JobStatus, MAX_ACTIVE_HOST, MAX_ACTIVE_PER_SESSION, MAX_TERMINAL_HOST,
    MAX_TERMINAL_PER_SESSION, OwnerToken, StopReason, TERMINAL_RETENTION, WaitOutcome, WaitReason,
    is_read_only_job_action, parse_job_args,
};
pub use tool::{JOB_TOOL_NAME, create_job_tool};

pub const SERVICE_JOBS: &str = "jobs";
pub const EVENT_JOB_STARTED: &str = "job/started";
pub const EVENT_JOB_FINISHED: &str = "job/finished";

/// 通知模式：默认 `quiet`，终态摘要随下一次正常请求发给模型；`off` 关闭。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobNotificationMode {
    Quiet,
    Off,
}

impl JobNotificationMode {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "quiet" => Some(Self::Quiet),
            "off" => Some(Self::Off),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobsConfig {
    pub enabled: bool,
    pub notify: JobNotificationMode,
    pub max_active_per_session: usize,
}

impl Default for JobsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            notify: JobNotificationMode::Quiet,
            max_active_per_session: MAX_ACTIVE_PER_SESSION,
        }
    }
}

/// 生产者准入控制：每个编码工具代次持有唯一种子，卸载时关闭准入。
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

/// `"jobs"` Cordis 服务。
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

    pub fn update_notify(&self, mode: JobNotificationMode) {
        self.registry.set_notify_mode(mode);
        self.config.lock().unwrap().notify = mode;
    }

    /// 创建一代生产者令牌；`close()` 后该代不再允许创建新任务。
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

    pub fn has_active_jobs(&self, session_id: &str) -> bool {
        self.registry.has_active_jobs(session_id)
    }

    pub fn has_jobs(&self, session_id: &str) -> bool {
        self.registry.has_jobs(session_id)
    }

    /// 宿主在撤销其他服务之前停止接收并排空命令。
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

            // 注册 job 工具。
            let tool = create_job_tool(Arc::clone(&registry));
            {
                let tools = Arc::clone(&tools);
                ctx.effect("jobs.tool", move || {
                    Ok::<_, mizar_tools::ToolError>(Some(tools.register(tool)?))
                })?;
            }

            // 会话生命周期：加载时登记代次，卸载时清理已退休实例。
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

            // 插话打断等待：在 steer 成功入队后由 AgentLoop 广播。
            let registry_steer = Arc::clone(&registry);
            ctx.on(
                mizar_agent_loop::EVENT_AGENT_STEER,
                move |ev: &mizar_agent_loop::AgentSteerEvent| {
                    registry_steer.notify_steer(&ev.session_id);
                },
            )?;

            // 完成通知：下一次正常请求前追加一条简短摘要（quiet 模式）。
            let notify_registry = Arc::clone(&registry);
            ctx.on_with(
                mizar_agent_loop::EVENT_AGENT_REQUEST,
                move |ev: &mizar_agent_loop::AgentRequestEvent| {
                    if !notify_registry.is_notify_enabled() {
                        return;
                    }
                    let text = notify_registry.take_pending_notices(&ev.session);
                    if !text.is_empty() {
                        ev.session
                            .append(mizar_session::SessionEvent::context_notice(
                                "background-jobs",
                                text,
                            ));
                    }
                },
                cordis::EventOptions {
                    priority: 40,
                    ..Default::default()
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

/// 宿主共用的异步卸载入口：先排空所属后台任务，再执行同步卸载。
pub async fn unload_session_with_jobs(
    ctx: &Context,
    sessions: &Arc<SessionStore>,
    session_id: &str,
) -> mizar_session::PersistenceResult<bool> {
    let Some(session) = sessions.get_loaded(session_id) else {
        return Ok(false);
    };
    let jobs = ctx.get::<JobsRuntime>(SERVICE_JOBS);
    let sessions = Arc::clone(sessions);
    // 让排空和刷盘在同一任务中完成，即使调用者放弃等待也不会留下永久关闭的会话。
    tokio::spawn(async move {
        if let Some(rt) = &jobs {
            rt.registry
                .shutdown_session(&session)
                .await
                .map_err(mizar_session::PersistenceError::Backend)?;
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
        result
    })
    .await
    .map_err(|e| {
        mizar_session::PersistenceError::Backend(format!("session unload task failed: {e}"))
    })?
}
