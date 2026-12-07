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
use mizar_codemode::CodemodePlugin;
use mizar_llm::LlmRuntime;
use mizar_llm_router::{LlmRouter, ProviderRouteConfig, RouterConfig};
use mizar_llm_types::{env_secret_values, sanitize_diagnostic_text};
use mizar_mcp::{McpManager, McpPluginConfig};
use mizar_session::{SERVICE_SESSION_PERSISTENCE, SessionPersistenceHandle};
use mizar_skills::{SkillRegistry, SkillsConfig, SkillsPlugin};
use mizar_tool_search::ToolSearchPlugin;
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

fn mock_route() -> (RouterConfig, String, Option<String>, bool) {
    let mut providers = BTreeMap::new();
    providers.insert("mock".to_string(), ProviderRouteConfig::mock());
    (
        RouterConfig { providers },
        "mock".to_string(),
        Some("mock-v1".to_string()),
        true,
    )
}

fn mount_plugin<P: cordis::Plugin>(
    ctx: &Context,
    name: &str,
    plugin: P,
    cfg: P::Config,
) -> Result<Fiber, String> {
    ctx.try_plugin(plugin, cfg)
        .map_err(|e| format!("failed to mount {name}: {e}"))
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
        mock_route()
    } else {
        let loaded = if cfg.isolated {
            load_mizar_config_isolated(&workspace)
        } else {
            load_mizar_config(&workspace)
        };
        let env_override = EnvLlmOverride::from_env(&CliLlmOverride::default()).unwrap_or_default();

        if let Some(resolved) = loaded.resolve_llm_router_with_env(env_override) {
            (
                resolved.router,
                resolved.active_provider,
                resolved.active_model,
                false,
            )
        } else {
            eprintln!("[W] mizar-bridge: no LLM route configured, falling back to offline mock");
            mock_route()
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

    mount_plugin(&app, "AgentSpinePlugin", AgentSpinePlugin, spine_cfg)?;

    if cfg.tools_mode == BridgeToolsMode::Coding {
        // 桥接进程自身已独立挂载 ToolSearch / Codemode / Skills / bridge-scope MCP，
        // 这里仅补挂内置编码工具插件，避免与热重载 MCP 或服务名冲突。
        let mut coding_cfg = CodingToolsConfig::new(&workspace);
        coding_cfg.preset = CodingToolsPreset::All;
        mount_plugin(&app, "CodingToolsPlugin", CodingToolsPlugin, coding_cfg)?;
    }

    mount_plugin(&app, "LlmRouter", LlmRouter::plugin(), router_cfg)?;
    mount_plugin(
        &app,
        "ToolSearchPlugin",
        ToolSearchPlugin,
        Default::default(),
    )?;
    mount_plugin(&app, "CodemodePlugin", CodemodePlugin, Default::default())?;
    mount_plugin(
        &app,
        "SkillRegistry",
        SkillRegistry::plugin(),
        Default::default(),
    )?;

    let mut skills_cfg = SkillsConfig::new(&workspace);
    skills_cfg.include_user_roots = !cfg.isolated;
    mount_plugin(&app, "SkillsPlugin", SkillsPlugin, skills_cfg)?;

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
    let mcp_fiber = mount_plugin(&scope_ctx, "McpManager", McpManager::plugin(), mcp_cfg)?;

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

    mount_plugin(
        &scope_ctx,
        "BridgePlugin",
        BridgePlugin {
            state: Arc::clone(&state),
        },
        (),
    )?;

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
