use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use cordis::{Context, Fiber, Service};
use mizar_agent_loop::AgentLoopContextExt;
use mizar_agent_spine::{
    AgentSpinePlugin,
    host::{HostOptions, HostProfile, assemble_host},
};
use mizar_codemode::CodemodePlugin;
use mizar_instructions::{AgentInstructions, InstructionsConfig};
use mizar_jobs::JobsPlugin;
use mizar_llm::LlmRuntime;
use mizar_llm_router::LlmRouter;
use mizar_llm_types::{env_secret_values, sanitize_diagnostic_text};
use mizar_mcp::{McpManager, McpPluginConfig};
use mizar_session::{SERVICE_SESSION_PERSISTENCE, SessionPersistenceHandle};
use mizar_skills::{SkillRegistry, SkillsConfig, SkillsPlugin};
use mizar_tool_search::ToolSearchPlugin;
use mizar_tools_coding::{CodingToolsConfig, CodingToolsPlugin, CodingToolsPreset};

use crate::bridge_plugin::{ActiveRoute, BridgePlugin, BridgeState};
use crate::rpc::RpcPeer;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BridgeToolsMode {
    #[default]
    None,
    Coding,
}

impl BridgeToolsMode {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "none" => Ok(Self::None),
            "coding" => Ok(Self::Coding),
            other => Err(format!(
                "invalid --tools-mode \"{other}\": expected none or coding"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Coding => "coding",
        }
    }
}

#[derive(Debug, Clone)]
pub struct BridgeCliConfig {
    pub workspace: PathBuf,
    pub sessions_dir: Option<PathBuf>,
    pub isolated: bool,
    pub no_instructions: bool,
    pub mock: bool,
    pub tools_mode: BridgeToolsMode,
    pub identity: Option<String>,
    pub personality: Option<String>,
}

pub(crate) struct StartedRuntime {
    pub(crate) app: Context,
    pub(crate) bridge_scope: Fiber,
    pub(crate) state: Arc<BridgeState>,
}

impl StartedRuntime {
    pub(crate) async fn wait_for_initial_catalog(&self) {
        if let Some(mcp) = self.state.ctx.get::<McpManager>("mcp") {
            mcp.wait_for_initial_catalog(None).await;
        }
    }

    pub(crate) fn restore_wakeups(&self) {
        if let Ok(agent_loop) = self.app.agent_loop() {
            agent_loop.set_wake_policy(Some(Arc::new(|_| true)));
            agent_loop.set_record_selection(true);
            if let Some(sessions) = self.app.get::<mizar_session::SessionStore>("sessions") {
                for session in sessions.list() {
                    agent_loop.try_wake(&session.id);
                }
            }
        }
    }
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

pub(crate) async fn start_runtime(
    cfg: BridgeCliConfig,
    peer: RpcPeer,
) -> Result<StartedRuntime, String> {
    let app = Context::new();
    app.logger().set_handler(|rec| {
        let secrets = env_secret_values();
        let clean = sanitize_diagnostic_text(&rec.message, &secrets);
        eprintln!("[{}] {} {}", rec.tag, rec.name, clean);
    });

    let workspace = cfg
        .workspace
        .canonicalize()
        .unwrap_or_else(|_| cfg.workspace.clone());

    let host = assemble_host(
        &workspace,
        HostProfile::Bridge,
        &HostOptions {
            isolated: cfg.isolated,
            mock: cfg.mock,
            ..Default::default()
        },
    )
    .map_err(|errors| {
        errors
            .into_iter()
            .map(|e| e.message)
            .collect::<Vec<_>>()
            .join("; ")
    })?;
    for d in host.diagnostics {
        eprintln!("[{}] {}", d.source, d.message);
    }
    let resolved = host.resolved;
    let route = ActiveRoute::from_resolved(&resolved);
    let mut spine_cfg = host.spine;
    spine_cfg.identity = cfg.identity;
    spine_cfg.personality = cfg.personality;
    let sessions_dir = cfg.sessions_dir.filter(|_| !cfg.isolated);
    spine_cfg.sessions_dir = sessions_dir.clone();
    let jobs_cfg = spine_cfg.jobs.take();
    let result = async {
        mount_plugin(&app, "AgentSpinePlugin", AgentSpinePlugin, spine_cfg)?;

        if cfg.tools_mode == BridgeToolsMode::Coding {
            if let Some(jobs) = jobs_cfg.filter(|j| j.enabled) {
                mount_plugin(&app, "JobsPlugin", JobsPlugin, jobs)?;
            }
            let mut coding_cfg = CodingToolsConfig::new(&workspace);
            coding_cfg.preset = CodingToolsPreset::All;
            coding_cfg.managed_bins = !cfg.isolated;
            mount_plugin(&app, "CodingToolsPlugin", CodingToolsPlugin, coding_cfg)?;
        }

        mount_plugin(&app, "LlmRouter", LlmRouter::plugin(), resolved.router)?;
        mount_plugin(
            &app,
            "ToolSearchPlugin",
            ToolSearchPlugin,
            Default::default(),
        )?;
        mount_plugin(&app, "CodemodePlugin", CodemodePlugin, Default::default())?;

        let mut skills_cfg = SkillsConfig::new(&workspace);
        host.loaded.apply_skills_config(&mut skills_cfg);
        // Plugin bundles can register providers as soon as the registry exists.
        if skills_cfg.enabled {
            mount_plugin(
                &app,
                "SkillRegistry",
                SkillRegistry::plugin(),
                Default::default(),
            )?;
            mount_plugin(&app, "SkillsPlugin", SkillsPlugin, skills_cfg)?;
        }

        let mut instructions_cfg = InstructionsConfig::new(&workspace);
        host.loaded.apply_instructions_config(&mut instructions_cfg);
        // Bridge mounts instructions separately from the spine's coding modules.
        if cfg.no_instructions
            || host
                .loaded
                .settings
                .disabled_plugins
                .iter()
                .any(|id| id == "instructions")
        {
            instructions_cfg.enabled = false;
        }
        mount_plugin(
            &app,
            "AgentInstructions",
            AgentInstructions::plugin(),
            instructions_cfg,
        )?;
        let mut delegation = host.loaded.settings.subagent.clone().unwrap_or_default();
        // The stdio host has no interactive tool approval responder.
        if host
            .loaded
            .settings
            .ui
            .as_ref()
            .and_then(|u| u.approval_mode.as_deref())
            .is_some_and(|s| s.trim().eq_ignore_ascii_case("ask"))
        {
            delegation.max_mode = mizar_session::delegation::SubagentMode::ReadOnly;
            delegation.default_mode = delegation.max_mode;
        }
        mount_plugin(
            &app,
            "SubagentPlugin",
            mizar_subagent::SubagentPlugin,
            delegation,
        )?;
        mount_plugin(&app, "SchedulePlugin", mizar_schedule::SchedulePlugin, ())?;

        let bridge_scope = app
            .try_scope("bridge-connection")
            .map_err(|e| format!("failed to create bridge scope: {e}"))?;
        let scope_ctx = bridge_scope.ctx();

        let trust_files = mizar_agent_spine::WorkspaceTrustFiles::default();
        if !cfg.isolated {
            trust_files.set_project_paths(&host.loaded.project_plugins_extra_paths);
        }
        let mcp_cfg = McpPluginConfig {
            workspace: workspace.clone(),
            global_config_dir: None,
            skip_global_config: cfg.isolated,
            load_config_files: !cfg.isolated,
            only_servers: None,
            servers: Default::default(),
            auto_enable_codemode: true,
            background_connect: true,
            trust_files_provider: (!cfg.isolated).then(|| trust_files.provider()),
        };
        let mcp_fiber = mount_plugin(&scope_ctx, "McpManager", McpManager::plugin(), mcp_cfg)?;

        let state = BridgeState::new(
            app.clone(),
            scope_ctx.clone(),
            peer,
            workspace,
            trust_files,
            cfg.isolated,
            cfg.tools_mode,
            route,
            Some(mcp_fiber),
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
        if let Some(ref dir) = sessions_dir
            && app
                .get::<SessionPersistenceHandle>(SERVICE_SESSION_PERSISTENCE)
                .is_none()
        {
            return Err(format!(
                "session persistence failed to initialize for {}",
                dir.display()
            ));
        }

        if let Some(llm) = app.get::<LlmRuntime>("llm") {
            llm.set_default_provider(Some(resolved.active_provider));
        }

        Ok(StartedRuntime {
            app: app.clone(),
            bridge_scope,
            state,
        })
    }
    .await;
    if result.is_err() {
        app.fiber().dispose().await;
    }
    result
}
