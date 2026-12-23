mod catalog;
pub mod declarations;
mod discovery;
mod output;
pub mod sandbox;
pub mod schema_ts;
mod store;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use cordis::{BoxError, BoxFuture, Cleanup, Context, DisposableHandle, Inject, Plugin};
use mizar_tools::{
    ToolAnnotations, ToolDefinition, ToolExecutionMode, ToolExposure, ToolRuntime, ToolsContextExt,
};
use serde_json::{Value, json};
use tokio::sync::Semaphore;

pub use declarations::{
    CODEMODE_DESCRIPTION, CODEMODE_TOOL_NAME, prepare_codemode_loadout, to_codemode_identifier,
};
pub use sandbox::{CodemodeNestedCall, DEFAULT_CODEMODE_TIMEOUT_MS};

pub const SERVICE_CODEMODE: &str = "codemode";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodemodeConfig {
    pub enabled: Option<bool>,
    pub only_mode: bool,
    pub max_workers: usize,
    pub timeout_ms: u64,
}

impl Default for CodemodeConfig {
    fn default() -> Self {
        Self {
            enabled: None,
            only_mode: false,
            max_workers: 2,
            timeout_ms: DEFAULT_CODEMODE_TIMEOUT_MS,
        }
    }
}

fn effective_worker_limit(config: &CodemodeConfig) -> usize {
    std::env::var("MIZAR_CODEMODE_MAX_WORKERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(config.max_workers)
        .clamp(1, Semaphore::MAX_PERMITS)
}

pub struct CodemodeRuntime {
    ctx: Context,
    tools: Arc<ToolRuntime>,
    config: Mutex<CodemodeConfig>,
    timeout_ms: Arc<AtomicU64>,
    only_mode: Arc<AtomicBool>,
    worker_sem: Arc<Semaphore>,
    worker_limit: Mutex<usize>,
    store: Arc<store::SessionStore>,
    handle: Mutex<Option<DisposableHandle>>,
    update_lock: tokio::sync::Mutex<()>,
}

impl CodemodeRuntime {
    fn register_tool(&self, config: &CodemodeConfig) -> Result<(), String> {
        let tools = Arc::clone(&self.tools);
        let store_for_exec = Arc::clone(&self.store);
        let sem_for_exec = Arc::clone(&self.worker_sem);
        let only_mode = Arc::clone(&self.only_mode);
        let timeout_ms = Arc::clone(&self.timeout_ms);
        let only_mode_default = config.only_mode;
        let exposure = if config.enabled == Some(false) {
            ToolExposure::Hidden
        } else {
            ToolExposure::ModelOnly
        };
        let default_active = config.enabled.unwrap_or(only_mode_default);
        let def = ToolDefinition::async_rich_tool(
            CODEMODE_TOOL_NAME,
            CODEMODE_DESCRIPTION,
            json!({
                "type": "object",
                "properties": {
                    "code": {
                        "type": "string",
                        "description": "Async JavaScript code to run in the QuickJS sandbox."
                    }
                },
                "required": ["code"]
            }),
            move |args, call_ctx| {
                let store = Arc::clone(&store_for_exec);
                let sem = Arc::clone(&sem_for_exec);
                let timeout_ms = timeout_ms.load(Ordering::Relaxed);
                async move {
                    let code = args
                        .get("code")
                        .and_then(Value::as_str)
                        .ok_or("缺少 code 参数")?
                        .to_string();
                    let rt = call_ctx.ctx.tools()?;
                    sandbox::run_script(code, call_ctx, rt, store, sem, timeout_ms).await
                }
            },
        )
        .with_exposure(exposure)
        .with_default_active(default_active)
        .with_execution_mode(ToolExecutionMode::Sequential)
        .with_annotations(ToolAnnotations::default())
        .with_prepare_loadout(move |loadout| {
            Some(prepare_codemode_loadout(
                loadout,
                only_mode.load(Ordering::Relaxed),
            ))
        })
        .with_prompt_snippet(
            "Execute sandboxed JavaScript to compose multiple tools in one turn",
        )
        .with_prompt_guidelines(vec![
            "Combine independent calls in one codemode script with Promise.allSettled and inspect rejections. Await dependent calls in order. Return only what the next decision needs. For example, to extract errors from settled Bash calls: return rs.map(r => r.status === 'fulfilled' ? r.value.output.split('\\n').filter(line => /error/i.test(line)).slice(0, 5) : String(r.reason))".into(),
            "Use JavaScript in codemode for geometry and numerical calculations. For visual or frontend work, build a minimal renderable version early, take a screenshot when possible, and refine it based on what you see.".into(),
        ]);
        let handle = self
            .ctx
            .effect("codemode.register", move || {
                Ok::<_, mizar_tools::ToolError>(Some(tools.register_stable_loadout(def)?))
            })
            .map_err(|err| err.to_string())?;
        *self.handle.lock().unwrap() = Some(handle);
        Ok(())
    }

    fn adjust_workers(&self, previous: usize, next: usize) -> Result<(), String> {
        if next > previous {
            self.worker_sem.add_permits(next - previous);
        } else if next < previous {
            let need = previous - next;
            let removed = self.worker_sem.forget_permits(need);
            if removed < need {
                if removed > 0 {
                    self.worker_sem.add_permits(removed);
                }
                return Err(format!(
                    "cannot shrink maxWorkers from {previous} to {next} while {} worker(s) are active",
                    need - removed
                ));
            }
        }
        *self.worker_limit.lock().unwrap() = next;
        Ok(())
    }

    pub fn config(&self) -> CodemodeConfig {
        self.config.lock().unwrap().clone()
    }

    pub async fn patch_config(
        &self,
        patch: impl FnOnce(&mut CodemodeConfig) -> Result<(), String>,
    ) -> Result<(bool, CodemodeConfig), String> {
        let _guard = self.update_lock.lock().await;
        let mut next = self.config.lock().unwrap().clone();
        patch(&mut next)?;
        let updated = self.update_config_locked(next.clone()).await?;
        Ok((updated, next))
    }

    pub async fn update_config(&self, next: CodemodeConfig) -> Result<bool, String> {
        let _guard = self.update_lock.lock().await;
        self.update_config_locked(next).await
    }

    async fn update_config_locked(&self, next: CodemodeConfig) -> Result<bool, String> {
        let (previous, changed, reregister) = {
            let cfg = self.config.lock().unwrap();
            let previous = cfg.clone();
            let reregister =
                previous.enabled != next.enabled || previous.only_mode != next.only_mode;
            let changed = previous != next;
            (previous, changed, reregister)
        };
        if !changed {
            return Ok(false);
        }
        let previous_limit = *self.worker_limit.lock().unwrap();
        let next_limit = effective_worker_limit(&next);
        self.adjust_workers(previous_limit, next_limit)?;
        *self.config.lock().unwrap() = next.clone();
        self.timeout_ms.store(next.timeout_ms, Ordering::Relaxed);
        self.only_mode.store(next.only_mode, Ordering::Relaxed);
        if !reregister {
            return Ok(true);
        }
        let stale = self.handle.lock().unwrap().take();
        if let Some(handle) = stale {
            handle.dispose().await;
        }
        if let Err(err) = self.register_tool(&next) {
            *self.config.lock().unwrap() = previous.clone();
            self.timeout_ms
                .store(previous.timeout_ms, Ordering::Relaxed);
            self.only_mode.store(previous.only_mode, Ordering::Relaxed);
            let _ = self.adjust_workers(next_limit, previous_limit);
            if let Err(rollback) = self.register_tool(&previous) {
                return Err(format!("{err}; rollback failed: {rollback}"));
            }
            return Err(err);
        }
        Ok(true)
    }
}

#[derive(Default, Clone, Copy)]
pub struct CodemodePlugin;

impl Plugin for CodemodePlugin {
    type Config = CodemodeConfig;

    fn name(&self) -> Option<&str> {
        Some("codemode")
    }

    fn inject(&self) -> Inject {
        Inject::from(["tools"])
    }

    fn apply(
        &self,
        ctx: Context,
        config: Self::Config,
    ) -> BoxFuture<'static, Result<Option<Cleanup>, BoxError>> {
        Box::pin(async move {
            let tools = ctx.tools()?;
            let session_store = Arc::new(store::SessionStore::default());
            let cleanup = Arc::clone(&session_store);
            ctx.on(
                mizar_session::EVENT_SESSION_UNLOADED,
                move |ev: &mizar_session::SessionUnloadedPayload| {
                    let sid = &ev.session_id;
                    cleanup.unload(sid);
                },
            )?;
            static POOL: std::sync::Mutex<std::sync::Weak<Semaphore>> =
                std::sync::Mutex::new(std::sync::Weak::new());
            let worker_sem = {
                let mut pool = POOL.lock().unwrap();
                pool.upgrade().unwrap_or_else(|| {
                    let limit = effective_worker_limit(&config);
                    let sem = Arc::new(Semaphore::new(limit));
                    *pool = Arc::downgrade(&sem);
                    sem
                })
            };
            let runtime = Arc::new(CodemodeRuntime {
                ctx: ctx.clone(),
                tools,
                config: Mutex::new(config.clone()),
                timeout_ms: Arc::new(AtomicU64::new(config.timeout_ms)),
                only_mode: Arc::new(AtomicBool::new(config.only_mode)),
                worker_limit: Mutex::new(effective_worker_limit(&config)),
                worker_sem,
                store: session_store,
                handle: Mutex::new(None),
                update_lock: tokio::sync::Mutex::new(()),
            });
            runtime.register_tool(&config)?;
            ctx.provide(SERVICE_CODEMODE, Arc::clone(&runtime))?;
            Ok(None)
        })
    }
}
