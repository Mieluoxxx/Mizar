mod catalog;
pub mod declarations;
mod discovery;
mod output;
pub mod sandbox;
pub mod schema_ts;
mod store;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use cordis::{BoxError, BoxFuture, Cleanup, Context, Inject, Plugin};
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
    pub only_mode: bool,
    pub max_workers: usize,
    pub timeout_ms: u64,
    pub allow_disk_spill: bool,
}

impl Default for CodemodeConfig {
    fn default() -> Self {
        Self {
            only_mode: false,
            max_workers: 2,
            timeout_ms: DEFAULT_CODEMODE_TIMEOUT_MS,
            allow_disk_spill: true,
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
    tools: Arc<ToolRuntime>,
    timeout_ms: Arc<AtomicU64>,
    only_mode: Arc<AtomicBool>,
    allow_disk_spill: Arc<AtomicBool>,
    worker_sem: Arc<Semaphore>,
    config: Mutex<CodemodeConfig>,
}

impl CodemodeRuntime {
    pub fn only_mode(&self) -> bool {
        self.only_mode.load(Ordering::Relaxed)
    }

    pub fn set_only_mode(&self, enabled: bool) {
        let mut config = self.config.lock().unwrap();
        if config.only_mode != enabled {
            config.only_mode = enabled;
            self.only_mode.store(enabled, Ordering::Relaxed);
            drop(config);
            self.tools.invalidate_declarations();
        }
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
                    "cannot shrink maxWorkers from {previous} to {next} while workers are busy"
                ));
            }
        }
        Ok(())
    }

    pub fn config(&self) -> CodemodeConfig {
        self.config.lock().unwrap().clone()
    }

    pub async fn patch_config(
        &self,
        patch: impl FnOnce(&mut CodemodeConfig) -> Result<(), String>,
    ) -> Result<(bool, CodemodeConfig), String> {
        let mut current = self.config.lock().unwrap();
        let mut next = current.clone();
        patch(&mut next)?;
        if *current == next {
            return Ok((false, next));
        }

        // A busy pool must reject the whole patch before publishing any settings.
        self.adjust_workers(
            effective_worker_limit(&current),
            effective_worker_limit(&next),
        )?;
        let declarations_changed = current.only_mode != next.only_mode;
        self.timeout_ms.store(next.timeout_ms, Ordering::Relaxed);
        self.allow_disk_spill
            .store(next.allow_disk_spill, Ordering::Relaxed);
        self.only_mode.store(next.only_mode, Ordering::Relaxed);
        *current = next.clone();
        drop(current);
        if declarations_changed {
            self.tools.invalidate_declarations();
        }
        Ok((true, next))
    }

    pub async fn update_config(&self, next: CodemodeConfig) -> Result<bool, String> {
        self.patch_config(|cfg| {
            *cfg = next;
            Ok(())
        })
        .await
        .map(|(updated, _)| updated)
    }
}

fn register_codemode_tool(
    ctx: &Context,
    tools: Arc<ToolRuntime>,
    store_for_exec: Arc<store::SessionStore>,
    sem_for_exec: Arc<Semaphore>,
    only_mode: Arc<AtomicBool>,
    timeout_ms: Arc<AtomicU64>,
    allow_disk_spill: Arc<AtomicBool>,
) -> Result<(), String> {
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
            let allow_spill = allow_disk_spill.load(Ordering::Relaxed)
                && !call_ctx.session_config.as_ref().is_some_and(|cfg| cfg.disable_codemode_disk_spill);
            async move {
                let code = args
                    .get("code")
                    .and_then(Value::as_str)
                    .ok_or("缺少 code 参数")?
                    .to_string();
                let rt = call_ctx.ctx.tools()?;
                sandbox::run_script(code, call_ctx, rt, store, sem, timeout_ms, allow_spill).await
            }
        },
    )
    .with_exposure(ToolExposure::ModelOnly)
    .with_default_active(true)
    .with_execution_mode(ToolExecutionMode::Sequential)
    // Keep public readOnlyHint conservative because codemode can orchestrate mutating nested calls
    // (and Bridge hosts do not install a built-in approval gate). Hosts that enforce nested approval
    // via tools/pre-execute exempt the outer orchestrator directly in their approval hooks.
    .with_annotations(ToolAnnotations {
        read_only: false,
        destructive: false,
        idempotent: false,
        open_world: false,
    })
    .with_prepare_loadout(move |loadout| {
        Some(prepare_codemode_loadout(
            loadout,
            only_mode.load(Ordering::Relaxed),
        ))
    })
    .with_prompt_snippet("Execute sandboxed JavaScript to compose multiple tools in one turn")
    .with_prompt_guidelines(vec![
        "Combine independent calls in one codemode script with Promise.allSettled and inspect rejections. Await dependent calls in order. Return only what the next decision needs. For example, to extract errors from settled Bash calls: return rs.map(r => r.status === 'fulfilled' ? r.value.output.split('\\n').filter(line => /error/i.test(line)).slice(0, 5) : String(r.reason))".into(),
        "Use JavaScript in codemode for geometry and numerical calculations. For visual or frontend work, build a minimal renderable version early, take a screenshot when possible, and refine it based on what you see.".into(),
    ]);
    ctx.effect("codemode.register", move || {
        Ok::<_, mizar_tools::ToolError>(Some(tools.register_stable_loadout(def)?))
    })
    .map_err(|err| err.to_string())?;
    Ok(())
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
            let timeout_ms = Arc::new(AtomicU64::new(config.timeout_ms));
            let only_mode = Arc::new(AtomicBool::new(config.only_mode));
            let allow_disk_spill = Arc::new(AtomicBool::new(config.allow_disk_spill));
            register_codemode_tool(
                &ctx,
                Arc::clone(&tools),
                session_store,
                Arc::clone(&worker_sem),
                Arc::clone(&only_mode),
                Arc::clone(&timeout_ms),
                Arc::clone(&allow_disk_spill),
            )?;
            let runtime = Arc::new(CodemodeRuntime {
                tools,
                timeout_ms,
                only_mode,
                allow_disk_spill,
                config: Mutex::new(config),
                worker_sem,
            });
            ctx.provide(SERVICE_CODEMODE, runtime)?;
            Ok(None)
        })
    }
}
