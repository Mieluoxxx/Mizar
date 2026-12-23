pub mod config;
#[cfg(all(feature = "router", feature = "coding"))]
pub mod host;
pub mod plugins;

use std::path::PathBuf;

#[cfg(feature = "plugins")]
pub use config::WorkspaceTrustFiles;
pub use config::{
    CONFIG_DIR_NAME, CliLlmOverride, CodemodeSettings, DEFAULT_MAX_SOUL_BYTES, EnvLlmOverride,
    EnvProviderKind, HandoffSettings, InstructionsSettings, JobsSettings, LoadedMizarConfig,
    SOUL_FILE_NAME, SessionTitleSettings, SettingsConfig, SkillsSettings, ToolSearchSettings,
    UiSettings, load_mizar_config, load_mizar_config_isolated, load_mizar_config_with_global,
    normalize_disabled_plugins, normalize_session_title_thinking_level, parse_context_window,
    patch_settings_file, persist_plugin_toggle, persist_string_list_toggle,
    resolve_default_sessions_dir, resolve_global_config_dir, resolve_project_config_dir,
};
#[cfg(feature = "router")]
pub use config::{LlmRouteError, ResolvedLlmRouter};
#[cfg(feature = "handoff")]
pub use mizar_handoff::{
    ContextPressureReport, DEFAULT_PROVIDER_SWITCH_CONFIRM_TOKENS, EVENT_HANDOFF_END,
    EVENT_HANDOFF_PROGRESS, EVENT_HANDOFF_START, HandoffConfig, HandoffContextExt, HandoffEndEvent,
    HandoffError, HandoffOutcome, HandoffProgressEvent, HandoffReport, HandoffRuntime,
    HandoffStartEvent, HandoffTrigger, ManualHandoffOptions, ProviderSwitchColdStart,
};
#[cfg(feature = "hooks")]
pub use mizar_hooks::{HooksBroker, HooksConfig, HooksContextExt, SERVICE_HOOKS};
#[cfg(feature = "coding")]
pub use mizar_instructions::{
    AGENT_INSTRUCTIONS_SECTION_ID, AgentInstructions, InstructionScopeKind, InstructionScopeStatus,
    InstructionsConfig, InstructionsContextExt, SessionInstructionsReport,
};
#[cfg(feature = "model-prompts")]
pub use mizar_model_prompts::{
    BUILTIN_MODEL_PROMPTS, DEFAULT_MAX_FILE_BYTES as MODEL_PROMPTS_DEFAULT_MAX_FILE_BYTES,
    MODEL_PROMPTS_SECTION_ID, MODEL_PROMPTS_SECTION_ORDER, ModelPromptEntry, ModelPromptSource,
    ModelPrompts, ModelPromptsConfig, ModelPromptsContextExt, PLUGIN_MODEL_PROMPTS,
    SERVICE_MODEL_PROMPTS,
};
#[cfg(feature = "plugins")]
pub use mizar_plugins::{
    EVENT_PLUGINS_CONFIG_CHANGED, PluginComponentFilter, PluginEntryStatus, PluginManager,
    PluginOrigin, PluginSnapshot, PluginsConfig, PluginsContextExt, SERVICE_PLUGINS,
    ShadowedSkillReport, collect_workspace_trust_files, discover_plugin_dirs, load_bundle,
};
#[cfg(feature = "session-title")]
pub use mizar_session_title::{
    DEFAULT_REFRESH_INTERVAL_TURNS, ParsedModelTitle, SERVICE_SESSION_TITLE, SessionTitleConfig,
    SessionTitleContextExt, SessionTitleError, SessionTitleRuntime, SessionTitleType,
    format_session_title, parse_model_ref, parse_model_title_output,
};
pub use plugins::{
    EVENT_SPINE_PLUGINS_CHANGE, KNOWN_HOST_EXTENSION_IDS, SERVICE_SPINE_PLUGINS, SpineModuleStatus,
    SpinePluginError, SpinePlugins, SpinePluginsChangeEvent, SpinePluginsContextExt,
    is_protected_module_id,
};

use cordis::{BoxError, BoxFuture, Cleanup, Context, Plugin, Service};
use mizar_agent_loop::{AgentLoop, AgentLoopConfig};
#[cfg(feature = "coding")]
use mizar_codemode::{CodemodeConfig, CodemodePlugin};
use mizar_llm::LlmRuntime;
#[cfg(feature = "coding")]
use mizar_mcp::McpPluginConfig;
use mizar_session::{SessionContextExt, SessionStore};
#[cfg(feature = "jsonl")]
use mizar_session_jsonl::{JsonlPersistenceConfig, JsonlPersistencePlugin};
#[cfg(feature = "coding")]
use mizar_skills::SkillsConfig;
use mizar_system_prompt::{DEFAULT_RUNTIME_PROTOCOL, SystemPrompt, SystemPromptConfig};
#[cfg(feature = "coding")]
use mizar_tool_search::ToolSearchConfig;
use mizar_tools::{ToolRuntime, ToolsContextExt};
#[cfg(feature = "coding")]
use mizar_tools_coding::{CodingToolsConfig, CodingToolsPreset, EnsureBinFn};
#[cfg(feature = "trajectory")]
use mizar_trajectory::{RepeatGuardConfig, TrajectoryConfig};

use plugins::ModuleSpec;

#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum AgentToolsMode {
    None,
    #[cfg(feature = "coding")]
    Coding {
        coding: CodingToolsConfig,
        tool_search: ToolSearchConfig,
        codemode: CodemodeConfig,
        mcp: McpPluginConfig,
        skills: SkillsConfig,
        instructions: InstructionsConfig,
    },
}

#[derive(Debug, Clone)]
pub struct AgentSpineConfig {
    pub workspace: PathBuf,
    pub identity: Option<String>,
    pub personality: Option<String>,
    pub agent: AgentLoopConfig,
    pub tools_mode: AgentToolsMode,
    pub include_tools: Option<Vec<String>>,
    pub enable_tools: Vec<String>,
    pub exclude_tools: Vec<String>,
    #[cfg(feature = "trajectory")]
    pub trajectory: Option<TrajectoryConfig>,
    #[cfg(feature = "trajectory")]
    pub repeat_guard: Option<RepeatGuardConfig>,
    #[cfg(feature = "handoff")]
    pub handoff: Option<HandoffConfig>,
    #[cfg(feature = "model-prompts")]
    pub model_prompts: Option<ModelPromptsConfig>,
    #[cfg(feature = "session-title")]
    pub session_title: Option<SessionTitleConfig>,
    pub sessions_dir: Option<PathBuf>,
    #[cfg(feature = "coding")]
    pub jobs: Option<mizar_jobs::JobsConfig>,
    #[cfg(feature = "hooks")]
    pub hooks: Option<HooksConfig>,
    #[cfg(feature = "plugins")]
    pub plugins: Option<PluginsConfig>,
    pub disabled_plugins: Vec<String>,
    pub blocked_modules: Vec<&'static str>,
}

impl AgentSpineConfig {
    pub fn new(workspace: impl Into<PathBuf>) -> Self {
        let workspace = workspace.into();
        Self {
            workspace: workspace.clone(),
            identity: None,
            personality: None,
            agent: AgentLoopConfig::default(),
            tools_mode: AgentToolsMode::None,
            include_tools: None,
            enable_tools: Vec::new(),
            exclude_tools: Vec::new(),
            #[cfg(feature = "trajectory")]
            trajectory: Some(TrajectoryConfig::default()),
            #[cfg(feature = "trajectory")]
            repeat_guard: Some(RepeatGuardConfig::default()),
            #[cfg(feature = "handoff")]
            handoff: Some(HandoffConfig::default()),
            #[cfg(feature = "model-prompts")]
            model_prompts: Some(ModelPromptsConfig::default()),
            #[cfg(feature = "session-title")]
            session_title: Some(SessionTitleConfig::default()),
            sessions_dir: None,
            #[cfg(feature = "coding")]
            jobs: Some(mizar_jobs::JobsConfig::default()),
            #[cfg(feature = "hooks")]
            hooks: Some(HooksConfig::default()),
            #[cfg(feature = "plugins")]
            plugins: Some(PluginsConfig {
                workspace,
                enabled: true,
                include_project_plugins: true,
                include_global_plugins: true,
                ..Default::default()
            }),
            disabled_plugins: Vec::new(),
            blocked_modules: Vec::new(),
        }
    }

    #[cfg(feature = "coding")]
    pub fn coding(workspace: impl Into<PathBuf>) -> Self {
        let ws = workspace.into();
        #[cfg_attr(not(feature = "plugins"), allow(unused_mut))]
        let mut mcp = McpPluginConfig::new(&ws);
        #[cfg(feature = "plugins")]
        {
            mcp.trust_files_provider = Some(mizar_mcp::TrustFilesCallback::new(
                crate::collect_workspace_trust_files,
            ));
        }
        let tools_mode = AgentToolsMode::Coding {
            coding: CodingToolsConfig::new(&ws),
            tool_search: ToolSearchConfig::default(),
            codemode: CodemodeConfig::default(),
            mcp,
            skills: SkillsConfig::new(&ws),
            instructions: InstructionsConfig::new(&ws),
        };
        Self {
            tools_mode,
            ..Self::new(ws)
        }
    }

    pub fn with_sessions_dir(mut self, path: impl Into<PathBuf>) -> Self {
        self.sessions_dir = Some(path.into());
        self
    }

    pub fn with_disabled_plugins<I, S>(mut self, ids: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.disabled_plugins = ids.into_iter().map(Into::into).collect();
        self
    }

    #[cfg(feature = "coding")]
    pub fn with_coding_preset(mut self, preset: CodingToolsPreset) -> Self {
        if let AgentToolsMode::Coding { coding, .. } = &mut self.tools_mode {
            coding.preset = preset;
        }
        self
    }

    #[cfg(feature = "coding")]
    pub fn with_ensure_bin(mut self, ensure_bin: EnsureBinFn) -> Self {
        if let AgentToolsMode::Coding { coding, .. } = &mut self.tools_mode {
            coding.ensure_bin = Some(ensure_bin);
        }
        self
    }
}

#[derive(Default, Clone, Copy)]
pub struct AgentSpinePlugin;

impl Plugin for AgentSpinePlugin {
    type Config = AgentSpineConfig;

    fn name(&self) -> Option<&str> {
        Some("agent-spine")
    }

    fn apply(
        &self,
        ctx: Context,
        config: Self::Config,
    ) -> BoxFuture<'static, Result<Option<Cleanup>, BoxError>> {
        Box::pin(async move {
            let default_cwd = config.workspace.display().to_string();
            ctx.try_plugin(LlmRuntime::plugin(), ())?;
            #[cfg(feature = "jsonl")]
            if let Some(sessions_dir) = config.sessions_dir {
                ctx.try_plugin(
                    JsonlPersistencePlugin,
                    JsonlPersistenceConfig::new(sessions_dir),
                )?;
            }
            #[cfg(not(feature = "jsonl"))]
            let _ = config.sessions_dir;
            ctx.try_plugin(SessionStore::plugin(), ())?;
            ctx.try_inject(["sessions"], move |c| {
                let cwd = default_cwd.clone();
                async move {
                    if let Ok(sessions) = c.sessions() {
                        sessions.set_default_cwd(Some(cwd));
                    }
                    Ok::<_, cordis::CordisError>(())
                }
            })?;
            ctx.try_plugin(ToolRuntime::plugin(), ())?;
            let inc = config.include_tools;
            let exc = config.exclude_tools;
            let enable = config.enable_tools;
            ctx.try_inject(["tools", "sessions"], move |c| {
                let inc = inc.clone();
                let exc = exc.clone();
                let enable = enable.clone();
                async move {
                    let rt = c.tools()?;
                    let sessions = c.sessions()?;
                    if inc.is_none() {
                        let restore = rt.clone();
                        let additions = enable.clone();
                        c.on(
                            mizar_session::EVENT_SESSION_LOADED,
                            move |ev: &mizar_session::SessionLoadedPayload| {
                                if let Some(mut names) = ev.session.active_tools() {
                                    for name in &additions {
                                        if !names.contains(name) {
                                            names.push(name.clone());
                                        }
                                    }
                                    restore.restore_active_tools(&ev.session.id, names);
                                }
                            },
                        )?;
                    }
                    rt.set_tool_selection(inc, exc);
                    for name in enable {
                        rt.set_global_active_override(&name, true);
                    }
                    c.on(
                        mizar_tools::EVENT_SESSION_TOOLS_CHANGED,
                        move |id: &String| {
                            if let Some(session) = sessions.get_loaded(id) {
                                session.record_active_tools(rt.active_tool_snapshot(id));
                            }
                        },
                    )?;
                    Ok::<_, cordis::CordisError>(())
                }
            })?;
            ctx.try_plugin(
                SystemPrompt::plugin(),
                SystemPromptConfig {
                    identity: config.identity,
                    personality: config.personality,
                    runtime_protocol: Some(DEFAULT_RUNTIME_PROTOCOL.to_string()),
                },
            )?;
            ctx.try_plugin(AgentLoop::plugin(), config.agent)?;

            #[cfg_attr(
                not(any(
                    feature = "coding",
                    feature = "hooks",
                    feature = "model-prompts",
                    feature = "plugins",
                    feature = "trajectory"
                )),
                allow(unused_mut)
            )]
            let mut specs: Vec<ModuleSpec> = Vec::new();

            #[cfg(feature = "model-prompts")]
            if let Some(mp_cfg) = config.model_prompts {
                specs.push(ModuleSpec::ModelPrompts(mp_cfg));
            }

            #[cfg_attr(
                not(any(feature = "coding", feature = "handoff", feature = "session-title")),
                allow(unused_mut)
            )]
            let mut protected_mounted = plugins::ProtectedMountState::default();

            #[cfg(feature = "handoff")]
            if let Some(handoff_cfg) = config.handoff {
                ctx.try_plugin(HandoffRuntime::plugin(), handoff_cfg)?;
                protected_mounted.handoff = true;
            }

            #[cfg(feature = "coding")]
            if let AgentToolsMode::Coding {
                coding,
                tool_search,
                codemode,
                mcp,
                skills,
                instructions,
            } = config.tools_mode
            {
                let mut codemode = codemode;
                codemode.allow_disk_spill &= coding.preset != CodingToolsPreset::ReadOnly;
                ctx.try_plugin(CodemodePlugin, codemode)?;
                protected_mounted.codemode = true;
                let mut jobs_cfg = config.jobs.unwrap_or_else(|| mizar_jobs::JobsConfig {
                    enabled: false,
                    ..Default::default()
                });
                jobs_cfg.enabled &= coding.preset != CodingToolsPreset::ReadOnly;
                specs.push(ModuleSpec::Jobs(jobs_cfg));
                specs.extend([
                    ModuleSpec::ToolsCoding(coding),
                    ModuleSpec::ToolSearch(tool_search),
                    ModuleSpec::Mcp(mcp),
                    ModuleSpec::Skills(skills),
                    ModuleSpec::Instructions(instructions),
                ]);
            }

            #[cfg(feature = "hooks")]
            if let Some(hooks_cfg) = config.hooks {
                specs.push(ModuleSpec::Hooks(hooks_cfg));
            }

            #[cfg(feature = "plugins")]
            if let Some(plugins_cfg) = config.plugins {
                specs.push(ModuleSpec::Plugins(plugins_cfg));
            }

            #[cfg(feature = "session-title")]
            if let Some(st_cfg) = config.session_title {
                ctx.try_plugin(SessionTitleRuntime::plugin(), st_cfg)?;
                protected_mounted.session_title = true;
            }

            #[cfg(feature = "trajectory")]
            {
                if let Some(traj_cfg) = config.trajectory {
                    specs.push(ModuleSpec::Trajectory(traj_cfg));
                }
                if let Some(guard_cfg) = config.repeat_guard {
                    specs.push(ModuleSpec::RepeatGuard(guard_cfg));
                }
            }

            specs.retain(|spec| !config.blocked_modules.contains(&spec.meta().0));
            let controller = SpinePlugins::initialize(
                ctx.clone(),
                specs,
                config.disabled_plugins,
                protected_mounted,
            )?;
            ctx.provide(SERVICE_SPINE_PLUGINS, controller)?;
            Ok(None)
        })
    }
}
