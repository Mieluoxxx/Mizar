use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cordis::{Context, CordisError, Service};
use mizar_agent_loop::{AgentLoop, AgentLoopConfig};
use mizar_agent_spine::{
    CliLlmOverride, EnvLlmOverride, load_mizar_config, load_mizar_config_isolated,
};
use mizar_codemode::{CodemodeConfig, CodemodePlugin};
use mizar_compaction::{CompactionConfig, CompactionRuntime};
use mizar_llm::LlmRuntime;
use mizar_llm_router::{LlmRouter, ProviderRouteConfig, RouterConfig};
use mizar_mcp::{McpManager, McpPluginConfig};
use mizar_session::{SessionContextExt, SessionStore};
use mizar_session_jsonl::{JsonlPersistenceConfig, JsonlPersistencePlugin};
use mizar_skills::{SkillRegistry, SkillRegistryConfig, SkillsConfig, SkillsPlugin};
use mizar_system_prompt::{DEFAULT_RUNTIME_PROTOCOL, SystemPrompt, SystemPromptConfig};
use mizar_tool_search::{ToolSearchConfig, ToolSearchPlugin};
use mizar_tools::ToolRuntime;
use mizar_trajectory::{
    RepeatGuardConfig, RepeatToolGuardPlugin, TrajectoryConfig, TrajectoryRuntime,
};
use tokio::sync::Notify;

use crate::bridge_plugin::{BridgePlugin, BridgeState};
use crate::rpc::RpcPeer;

#[derive(Debug, Clone)]
pub struct BridgeCliConfig {
    pub workspace: PathBuf,
    pub sessions_dir: Option<PathBuf>,
    pub isolated: bool,
    pub mock: bool,
    pub identity: Option<String>,
    pub personality: Option<String>,
}

pub struct StartedRuntime {
    pub app: Context,
    pub state: Arc<BridgeState>,
    pub active_provider: String,
    pub active_model: Option<String>,
}

fn mock_router_config() -> RouterConfig {
    let mut providers = BTreeMap::new();
    providers.insert("mock".to_string(), ProviderRouteConfig::mock());
    RouterConfig { providers }
}

pub async fn start_runtime(
    cfg: BridgeCliConfig,
    peer: RpcPeer,
    shutdown: Arc<Notify>,
) -> Result<StartedRuntime, String> {
    let app = Context::new();
    // Keep stdout exclusive for NDJSON JSON-RPC 2.0 frames.
    app.logger().set_handler(|rec| {
        eprintln!("[{}] {} {}", rec.tag, rec.name, rec.message);
    });

    let workspace = cfg
        .workspace
        .canonicalize()
        .unwrap_or_else(|_| cfg.workspace.clone());
    let default_cwd = workspace.display().to_string();

    app.try_plugin(LlmRuntime::plugin(), ())
        .map_err(|e| format!("failed to mount LlmRuntime: {e}"))?;

    if let Some(ref sessions_dir) = cfg.sessions_dir {
        app.try_plugin(
            JsonlPersistencePlugin,
            JsonlPersistenceConfig::new(sessions_dir.clone()),
        )
        .map_err(|e| format!("failed to mount JsonlPersistencePlugin: {e}"))?;
    }

    app.try_plugin(SessionStore::plugin(), ())
        .map_err(|e| format!("failed to mount SessionStore: {e}"))?;
    app.try_inject(["sessions"], move |c| {
        let cwd = default_cwd.clone();
        async move {
            if let Ok(sessions) = c.sessions() {
                sessions.set_default_cwd(Some(cwd));
            }
            Ok::<_, CordisError>(())
        }
    })
    .map_err(|e| format!("failed to configure SessionStore default_cwd: {e}"))?;

    app.try_plugin(ToolRuntime::plugin(), ())
        .map_err(|e| format!("failed to mount ToolRuntime: {e}"))?;

    app.try_plugin(
        SystemPrompt::plugin(),
        SystemPromptConfig {
            identity: cfg.identity.clone(),
            personality: cfg.personality.clone(),
            runtime_protocol: Some(DEFAULT_RUNTIME_PROTOCOL.to_string()),
        },
    )
    .map_err(|e| format!("failed to mount SystemPrompt: {e}"))?;

    let (router_cfg, active_provider, active_model, mock_mode) = if cfg.mock {
        (
            mock_router_config(),
            "mock".to_string(),
            Some("mock-v1".to_string()),
            true,
        )
    } else {
        let loaded = if cfg.isolated {
            load_mizar_config_isolated(&workspace)
        } else {
            load_mizar_config(&workspace)
        };
        let env_override = EnvLlmOverride::from_env(&CliLlmOverride {
            provider: None,
            model: None,
            protocol: None,
            base_url: None,
            reasoning_effort: None,
            context_window: None,
        })
        .unwrap_or_else(|_| EnvLlmOverride::from_lookup(|_| None).expect("empty env lookup"));

        if let Some(resolved) = loaded.resolve_llm_router_with_env(env_override) {
            (
                resolved.router,
                resolved.active_provider,
                resolved.active_model,
                false,
            )
        } else {
            eprintln!("[W] mizar-bridge: no LLM route configured, falling back to offline mock");
            (
                mock_router_config(),
                "mock".to_string(),
                Some("mock-v1".to_string()),
                true,
            )
        }
    };

    app.try_plugin(
        AgentLoop::plugin(),
        AgentLoopConfig {
            provider: Some(active_provider.clone()),
            model: active_model.clone(),
            ..AgentLoopConfig::default()
        },
    )
    .map_err(|e| format!("failed to mount AgentLoop: {e}"))?;

    app.try_plugin(LlmRouter::plugin(), router_cfg)
        .map_err(|e| format!("failed to mount LlmRouter: {e}"))?;

    app.try_plugin(CompactionRuntime::plugin(), CompactionConfig::default())
        .map_err(|e| format!("failed to mount CompactionRuntime: {e}"))?;

    app.try_plugin(ToolSearchPlugin, ToolSearchConfig::default())
        .map_err(|e| format!("failed to mount ToolSearchPlugin: {e}"))?;

    app.try_plugin(CodemodePlugin, CodemodeConfig::default())
        .map_err(|e| format!("failed to mount CodemodePlugin: {e}"))?;

    app.try_plugin(SkillRegistry::plugin(), SkillRegistryConfig::default())
        .map_err(|e| format!("failed to mount SkillRegistry: {e}"))?;

    let mut skills_cfg = SkillsConfig::new(&workspace);
    skills_cfg.include_user_roots = !cfg.isolated;
    app.try_plugin(SkillsPlugin, skills_cfg)
        .map_err(|e| format!("failed to mount SkillsPlugin: {e}"))?;

    let mcp_cfg = McpPluginConfig {
        workspace: workspace.clone(),
        global_config_dir: None,
        skip_global_config: cfg.isolated,
        load_config_files: !cfg.isolated,
        servers: Default::default(),
        auto_enable_codemode: true,
        background_connect: true,
    };
    let mcp_fiber = app
        .try_plugin(McpManager::plugin(), mcp_cfg)
        .map_err(|e| format!("failed to mount McpManager: {e}"))?;

    app.try_plugin(TrajectoryRuntime::plugin(), TrajectoryConfig::default())
        .map_err(|e| format!("failed to mount TrajectoryRuntime: {e}"))?;

    app.try_plugin(RepeatToolGuardPlugin, RepeatGuardConfig::default())
        .map_err(|e| format!("failed to mount RepeatToolGuardPlugin: {e}"))?;

    let state = BridgeState::new(
        app.clone(),
        peer,
        workspace,
        cfg.isolated,
        mock_mode,
        active_provider.clone(),
        active_model.clone(),
        Some(mcp_fiber),
        shutdown,
    );

    app.try_plugin(
        BridgePlugin {
            state: Arc::clone(&state),
        },
        (),
    )
    .map_err(|e| format!("failed to mount BridgePlugin: {e}"))?;

    wait_for_core_services(&app).await?;

    if let Some(llm) = app.get::<LlmRuntime>("llm") {
        llm.set_default_provider(Some(active_provider.clone()));
    }

    Ok(StartedRuntime {
        app,
        state,
        active_provider,
        active_model,
    })
}

async fn wait_for_core_services(ctx: &Context) -> Result<(), String> {
    if ctx.get::<AgentLoop>("agentLoop").is_none()
        || ctx.get::<SessionStore>("sessions").is_none()
        || ctx.get::<LlmRuntime>("llm").is_none()
        || ctx.get::<SystemPrompt>("systemPrompt").is_none()
    {
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let tx = Arc::new(Mutex::new(Some(tx)));
        let probe = ctx
            .try_inject(
                ["agentLoop", "sessions", "llm", "systemPrompt"],
                move |_| {
                    let tx = Arc::clone(&tx);
                    async move {
                        if let Some(sender) = tx.lock().unwrap().take() {
                            let _ = sender.send(());
                        }
                        Ok::<_, CordisError>(())
                    }
                },
            )
            .map_err(|e| format!("probe inject failed: {e}"))?;

        let wait_res = tokio::time::timeout(Duration::from_secs(5), rx).await;
        probe.dispose().await;
        wait_res
            .map_err(|_| "timed out waiting for core services".to_string())?
            .map_err(|_| "core service probe dropped".to_string())?;
    }

    let mut seen = std::collections::HashSet::new();
    loop {
        let mut waited = false;
        for fiber in ctx
            .registry()
            .values()
            .into_iter()
            .flat_map(|rt| rt.fibers())
        {
            let new = fiber.uid().is_some_and(|uid| seen.insert(uid));
            if new
                || matches!(
                    fiber.state(),
                    cordis::FiberState::Loading | cordis::FiberState::Unloading
                )
            {
                let _ = fiber.wait_settled().await;
                waited = true;
            }
        }
        if !waited {
            break;
        }
    }
    Ok(())
}
