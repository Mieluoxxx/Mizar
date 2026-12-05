use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use cordis::{Context, Fiber, Service};
use mizar_agent_loop::AgentLoopConfig;
use mizar_agent_spine::{
    AgentSpineConfig, AgentSpinePlugin, AgentToolsMode, CliLlmOverride, EnvLlmOverride,
    load_mizar_config, load_mizar_config_isolated,
};
use mizar_codemode::{CodemodeConfig, CodemodePlugin};
use mizar_llm::LlmRuntime;
use mizar_llm_router::{LlmRouter, ProviderRouteConfig, RouterConfig};
use mizar_llm_types::{env_secret_values, sanitize_diagnostic_text};
use mizar_mcp::{McpManager, McpPluginConfig};
use mizar_session::{SERVICE_SESSION_PERSISTENCE, SessionPersistenceHandle};
use mizar_skills::{SkillRegistry, SkillRegistryConfig, SkillsConfig, SkillsPlugin};
use mizar_tool_search::{ToolSearchConfig, ToolSearchPlugin};
use mizar_tools_coding::{CodingToolsConfig, CodingToolsPlugin, CodingToolsPreset};
use tokio::sync::Notify;

use crate::bridge_plugin::{BridgePlugin, BridgeState};
use crate::rpc::RpcPeer;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BridgeToolsMode {
    #[default]
    None,
    Legacy,
    Coding,
}

impl BridgeToolsMode {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "none" => Ok(Self::None),
            "legacy" => Ok(Self::Legacy),
            "coding" => Ok(Self::Coding),
            other => Err(format!(
                "invalid --tools-mode \"{other}\": expected none, legacy, or coding"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Legacy => "legacy",
            Self::Coding => "coding",
        }
    }
}

#[derive(Debug, Clone)]
pub struct BridgeCliConfig {
    pub workspace: PathBuf,
    pub sessions_dir: Option<PathBuf>,
    pub isolated: bool,
    pub mock: bool,
    pub tools_mode: BridgeToolsMode,
    pub identity: Option<String>,
    pub personality: Option<String>,
}

pub struct StartedRuntime {
    pub app: Context,
    pub bridge_scope: Fiber,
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
        let secrets = env_secret_values();
        let clean = sanitize_diagnostic_text(&rec.message, &secrets);
        eprintln!("[{}] {} {}", rec.tag, rec.name, clean);
    });

    let workspace = cfg
        .workspace
        .canonicalize()
        .unwrap_or_else(|_| cfg.workspace.clone());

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

    let mut spine_cfg = AgentSpineConfig::new(&workspace);
    spine_cfg.tools_mode = match cfg.tools_mode {
        BridgeToolsMode::None | BridgeToolsMode::Coding => AgentToolsMode::None,
        BridgeToolsMode::Legacy => AgentToolsMode::Legacy,
    };
    spine_cfg.identity = cfg.identity;
    spine_cfg.personality = cfg.personality;
    spine_cfg.sessions_dir = cfg.sessions_dir.clone();
    spine_cfg.session_title = None;
    spine_cfg.agent = AgentLoopConfig {
        provider: Some(active_provider.clone()),
        model: active_model.clone(),
        ..AgentLoopConfig::default()
    };

    app.try_plugin(AgentSpinePlugin, spine_cfg)
        .map_err(|e| format!("failed to mount AgentSpinePlugin: {e}"))?;

    if cfg.tools_mode == BridgeToolsMode::Coding {
        // 桥接进程自身已独立挂载 ToolSearch / Codemode / Skills / bridge-scope MCP，
        // 这里仅补挂内置编码工具插件，避免与热重载 MCP 或服务名冲突。
        let mut coding_cfg = CodingToolsConfig::new(&workspace);
        coding_cfg.preset = CodingToolsPreset::All;
        app.try_plugin(CodingToolsPlugin, coding_cfg)
            .map_err(|e| format!("failed to mount CodingToolsPlugin: {e}"))?;
    }

    app.try_plugin(LlmRouter::plugin(), router_cfg)
        .map_err(|e| format!("failed to mount LlmRouter: {e}"))?;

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

    let bridge_scope = app
        .try_scope("bridge-connection")
        .map_err(|e| format!("failed to create bridge scope: {e}"))?;
    let scope_ctx = bridge_scope.ctx();

    let mcp_cfg = McpPluginConfig {
        workspace: workspace.clone(),
        global_config_dir: None,
        skip_global_config: cfg.isolated,
        load_config_files: !cfg.isolated,
        servers: Default::default(),
        auto_enable_codemode: true,
        background_connect: true,
    };
    let mcp_fiber = scope_ctx
        .try_plugin(McpManager::plugin(), mcp_cfg)
        .map_err(|e| format!("failed to mount McpManager: {e}"))?;

    let state = BridgeState::new(
        app.clone(),
        scope_ctx.clone(),
        peer,
        workspace,
        cfg.isolated,
        mock_mode,
        cfg.tools_mode,
        active_provider.clone(),
        active_model.clone(),
        Some(mcp_fiber),
        shutdown,
    );

    scope_ctx
        .try_plugin(
            BridgePlugin {
                state: Arc::clone(&state),
            },
            (),
        )
        .map_err(|e| format!("failed to mount BridgePlugin: {e}"))?;

    tokio::time::timeout(
        Duration::from_secs(5),
        app.wait_services_ready(&["agentLoop", "sessions", "llm", "systemPrompt"]),
    )
    .await
    .map_err(|_| "timed out waiting for core services".to_string())?
    .map_err(|e| format!("core services failed to become ready: {e}"))?;
    app.wait_all_settled().await;

    if let Some(ref dir) = cfg.sessions_dir
        && app
            .get::<SessionPersistenceHandle>(SERVICE_SESSION_PERSISTENCE)
            .is_none()
    {
        app.fiber().dispose().await;
        return Err(format!(
            "session persistence failed to initialize for {}",
            dir.display()
        ));
    }

    if let Some(llm) = app.get::<LlmRuntime>("llm") {
        llm.set_default_provider(Some(active_provider.clone()));
    }

    Ok(StartedRuntime {
        app,
        bridge_scope,
        state,
        active_provider,
        active_model,
    })
}
