use std::collections::HashSet;
use std::sync::{Arc, Mutex};

#[cfg(any(
    feature = "coding",
    feature = "hooks",
    feature = "model-prompts",
    feature = "plugins",
    feature = "trajectory"
))]
use cordis::Service;
use cordis::{Context, CordisError, Fiber};
use thiserror::Error;
use tokio::sync::Mutex as AsyncMutex;

#[cfg(feature = "hooks")]
use mizar_hooks::{HooksBroker, HooksConfig};
#[cfg(feature = "coding")]
use mizar_instructions::{AgentInstructions, InstructionsConfig};
#[cfg(feature = "coding")]
use mizar_jobs::{JobsConfig, JobsPlugin};
#[cfg(feature = "coding")]
use mizar_mcp::{McpManager, McpPluginConfig};
#[cfg(feature = "model-prompts")]
use mizar_model_prompts::{ModelPrompts, ModelPromptsConfig};
#[cfg(feature = "plugins")]
use mizar_plugins::{PluginManager, PluginsConfig};
#[cfg(feature = "coding")]
use mizar_skills::{SkillRegistry, SkillRegistryConfig, SkillsConfig, SkillsPlugin};
#[cfg(feature = "coding")]
use mizar_tool_search::{ToolSearchConfig, ToolSearchPlugin};
#[cfg(feature = "coding")]
use mizar_tools_coding::{CodingToolsConfig, CodingToolsPlugin};
#[cfg(feature = "trajectory")]
use mizar_trajectory::{
    RepeatGuardConfig, RepeatToolGuardPlugin, TrajectoryConfig, TrajectoryRuntime,
};

use crate::config::normalize_disabled_plugins;

pub const SERVICE_SPINE_PLUGINS: &str = "spinePlugins";
pub const EVENT_SPINE_PLUGINS_CHANGE: &str = "spinePlugins/change";

const PROTECTED_MODULES: &[(&str, &str, &str)] = &[
    (
        "llm",
        "模型运行时",
        "提供流式模型调用与协议适配器注册（核心内核服务）",
    ),
    (
        "sessions",
        "会话存储",
        "管理只追加会话日志、分支与持久化桥接（核心内核服务）",
    ),
    (
        "tools",
        "工具运行时",
        "管理全局工具注册表与三段执行管线（核心内核服务）",
    ),
    (
        "systemPrompt",
        "系统提示词",
        "按权重聚合与构建系统提示词段落（核心内核服务）",
    ),
    (
        "agentLoop",
        "Agent 主循环",
        "驱动模型流式推理与工具并发/串行执行循环（核心内核服务）",
    ),
    (
        "spinePlugins",
        "模块控制器",
        "管理内置 Cordis 模块热启停与自保护策略（核心内核服务）",
    ),
    (
        "codemode",
        "脚本执行沙箱",
        "默认内置的 QuickJS 沙箱工具编排运行时（核心受保护模块）",
    ),
    (
        "handoff",
        "上下文交接",
        "分段交接、缓存感知去重清理与写前读守卫（开关在 [交接] 中控制）",
    ),
    (
        "session-title",
        "会话标题",
        "后台自动概括与维护会话标题（开关在 [标题] 中控制）",
    ),
];

const KNOWN_OPTIONAL_IDS: &[&str] = &[
    "jobs",
    "tools-coding",
    "tool-search",
    "mcp",
    "skills",
    "instructions",
    "hooks",
    "plugins",
    "model-prompts",
    "trajectory",
    "repeat-guard",
];

pub const KNOWN_HOST_EXTENSION_IDS: &[&str] = &[
    "subagent",
    "schedule",
    "file-mentions",
    "local-bash",
    "approval-gate",
    "tui",
    "tui-emphasis",
    "tui-side-panel",
    "tui-timeline-rail",
    "tui-trajectory-view",
    "tui-selection",
    "tui-clipboard",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpinePluginsChangeEvent {
    pub id: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpineModuleStatus {
    pub id: String,
    pub label: String,
    pub description: String,
    pub protected: bool,
    pub enabled: bool,
}

#[derive(Debug, Error)]
pub enum SpinePluginError {
    #[error("未知内置模块 `{0}`")]
    UnknownModule(String),
    #[error("核心受保护模块 `{0}` 禁止禁用")]
    ProtectedModule(String),
    #[error("模块 `{id}` 生命周期切换失败：{reason}")]
    Lifecycle { id: String, reason: String },
    #[error(transparent)]
    Cordis(#[from] CordisError),
}

#[derive(Clone)]
pub(crate) enum ModuleSpec {
    #[cfg(feature = "coding")]
    Jobs(JobsConfig),
    #[cfg(feature = "coding")]
    ToolsCoding(CodingToolsConfig),
    #[cfg(feature = "coding")]
    ToolSearch(ToolSearchConfig),
    #[cfg(feature = "coding")]
    Mcp(McpPluginConfig),
    #[cfg(feature = "coding")]
    Skills(SkillsConfig),
    #[cfg(feature = "coding")]
    Instructions(InstructionsConfig),
    #[cfg(feature = "hooks")]
    Hooks(HooksConfig),
    #[cfg(feature = "plugins")]
    Plugins(PluginsConfig),
    #[cfg(feature = "model-prompts")]
    ModelPrompts(ModelPromptsConfig),
    #[cfg(feature = "trajectory")]
    Trajectory(TrajectoryConfig),
    #[cfg(feature = "trajectory")]
    RepeatGuard(RepeatGuardConfig),
}

impl ModuleSpec {
    pub(crate) fn meta(&self) -> (&'static str, &'static str, &'static str) {
        match *self {
            #[cfg(feature = "coding")]
            Self::Jobs(_) => ("jobs", "后台任务", "管理会话后台命令与增量日志 (job)"),
            #[cfg(feature = "coding")]
            Self::ToolsCoding(_) => (
                "tools-coding",
                "基础编程工具",
                "提供 read / bash / edit / write / grep / find 编程工具",
            ),
            #[cfg(feature = "coding")]
            Self::ToolSearch(_) => (
                "tool-search",
                "延迟工具检索",
                "按需检索与激活延迟工具及 MCP 工具 (tool_search)",
            ),
            #[cfg(feature = "coding")]
            Self::Mcp(_) => (
                "mcp",
                "MCP 客户端",
                "连接外部 MCP 服务器并暴露其工具与提示词",
            ),
            #[cfg(feature = "coding")]
            Self::Skills(_) => (
                "skills",
                "技能加载器",
                "发现并按需激活全局与项目级 Skill 扩展",
            ),
            #[cfg(feature = "coding")]
            Self::Instructions(_) => (
                "instructions",
                "项目指令",
                "自动发现并注入 AGENTS.md / CLAUDE.md 指令规范",
            ),
            #[cfg(feature = "hooks")]
            Self::Hooks(_) => (
                "hooks",
                "外部 Hooks Broker",
                "以隔离进程运行 Agent Plugins 1.1 hooks.json 五类生命周期钩子",
            ),
            #[cfg(feature = "plugins")]
            Self::Plugins(_) => (
                "plugins",
                "统一插件包管理",
                "发现并按信任门控挂载 Agent Plugins 1.1 插件包（skills / mcp / hooks / QuickJS）",
            ),
            #[cfg(feature = "model-prompts")]
            Self::ModelPrompts(_) => (
                "model-prompts",
                "模型提示词",
                "按模型 ID 前缀最长匹配注入 ~/.mizar/prompt/<id>.md 高权重提示词",
            ),
            #[cfg(feature = "trajectory")]
            Self::Trajectory(_) => (
                "trajectory",
                "轨迹采集",
                "记录模型/工具执行轨迹并生成异常与状态投影",
            ),
            #[cfg(feature = "trajectory")]
            Self::RepeatGuard(_) => (
                "repeat-guard",
                "重复调用守卫",
                "拦截连续重复的失败工具调用，防止死循环",
            ),
        }
    }
}

struct ModuleSlot {
    meta: (&'static str, &'static str, &'static str),
    spec: ModuleSpec,
    fibers: Vec<Fiber>,
}

fn module_status(
    (id, label, description): (&str, &str, &str),
    protected: bool,
    enabled: bool,
) -> SpineModuleStatus {
    SpineModuleStatus {
        id: id.to_string(),
        label: label.to_string(),
        description: description.to_string(),
        protected,
        enabled,
    }
}

impl ModuleSlot {
    fn id(&self) -> &'static str {
        self.meta.0
    }

    fn is_enabled(&self) -> bool {
        !self.fibers.is_empty()
            && self.fibers.iter().all(|f| {
                matches!(
                    f.state(),
                    cordis::FiberState::Pending
                        | cordis::FiberState::Loading
                        | cordis::FiberState::Active
                )
            })
    }

    fn status(&self) -> SpineModuleStatus {
        module_status(self.meta, false, self.is_enabled())
    }
}

pub fn is_protected_module_id(id: &str) -> bool {
    PROTECTED_MODULES.iter().any(|(pid, _, _)| *pid == id)
}

fn is_known_optional_id(id: &str) -> bool {
    KNOWN_OPTIONAL_IDS.contains(&id)
}

fn mount_module_spawn(ctx: &Context, spec: &ModuleSpec) -> Result<Vec<Fiber>, CordisError> {
    let _ = ctx;
    match *spec {
        #[cfg(feature = "coding")]
        ModuleSpec::Jobs(ref cfg) => Ok(vec![ctx.try_plugin(JobsPlugin, cfg.clone())?]),
        #[cfg(feature = "coding")]
        ModuleSpec::ToolsCoding(ref cfg) => {
            Ok(vec![ctx.try_plugin(CodingToolsPlugin, cfg.clone())?])
        }
        #[cfg(feature = "coding")]
        ModuleSpec::ToolSearch(ref cfg) => Ok(vec![ctx.try_plugin(ToolSearchPlugin, cfg.clone())?]),
        #[cfg(feature = "coding")]
        ModuleSpec::Mcp(ref cfg) => Ok(vec![ctx.try_plugin(McpManager::plugin(), cfg.clone())?]),
        #[cfg(feature = "coding")]
        ModuleSpec::Skills(ref cfg) => {
            let reg_fiber =
                ctx.try_plugin(SkillRegistry::plugin(), SkillRegistryConfig::default())?;
            let plugin_fiber = match ctx.try_plugin(SkillsPlugin, cfg.clone()) {
                Ok(f) => f,
                Err(err) => {
                    tokio::spawn(reg_fiber.dispose());
                    return Err(err);
                }
            };
            Ok(vec![reg_fiber, plugin_fiber])
        }
        #[cfg(feature = "coding")]
        ModuleSpec::Instructions(ref cfg) => Ok(vec![
            ctx.try_plugin(AgentInstructions::plugin(), cfg.clone())?,
        ]),
        #[cfg(feature = "hooks")]
        ModuleSpec::Hooks(ref cfg) => Ok(vec![ctx.try_plugin(HooksBroker::plugin(), cfg.clone())?]),
        #[cfg(feature = "plugins")]
        ModuleSpec::Plugins(ref cfg) => {
            Ok(vec![ctx.try_plugin(PluginManager::plugin(), cfg.clone())?])
        }
        #[cfg(feature = "model-prompts")]
        ModuleSpec::ModelPrompts(ref cfg) => {
            Ok(vec![ctx.try_plugin(ModelPrompts::plugin(), cfg.clone())?])
        }
        #[cfg(feature = "trajectory")]
        ModuleSpec::Trajectory(ref cfg) => Ok(vec![
            ctx.try_plugin(TrajectoryRuntime::plugin(), cfg.clone())?,
        ]),
        #[cfg(feature = "trajectory")]
        ModuleSpec::RepeatGuard(ref cfg) => {
            Ok(vec![ctx.try_plugin(RepeatToolGuardPlugin, cfg.clone())?])
        }
    }
}

async fn wait_fiber(id: &str, fiber: &Fiber) -> Result<(), SpinePluginError> {
    fiber
        .wait_settled()
        .await
        .map_err(|err| SpinePluginError::Lifecycle {
            id: id.to_string(),
            reason: err.to_string(),
        })
}

async fn dispose_fibers(fibers: Vec<Fiber>) {
    for fiber in fibers.into_iter().rev() {
        fiber.dispose().await;
    }
}

async fn mount_module_and_wait(
    ctx: &Context,
    id: &str,
    spec: &ModuleSpec,
) -> Result<Vec<Fiber>, SpinePluginError> {
    #[cfg(feature = "coding")]
    if let ModuleSpec::Skills(cfg) = spec {
        let reg_fiber = ctx.try_plugin(SkillRegistry::plugin(), SkillRegistryConfig::default())?;
        if let Err(err) = wait_fiber(id, &reg_fiber).await {
            reg_fiber.dispose().await;
            return Err(err);
        }
        let plugin_fiber = match ctx.try_plugin(SkillsPlugin, cfg.clone()) {
            Ok(f) => f,
            Err(err) => {
                reg_fiber.dispose().await;
                return Err(err.into());
            }
        };
        if let Err(err) = wait_fiber(id, &plugin_fiber).await {
            dispose_fibers(vec![reg_fiber, plugin_fiber]).await;
            return Err(err);
        }
        return Ok(vec![reg_fiber, plugin_fiber]);
    }

    let fibers = mount_module_spawn(ctx, spec)?;
    for fiber in &fibers {
        if let Err(err) = wait_fiber(id, fiber).await {
            dispose_fibers(fibers).await;
            return Err(err);
        }
    }
    Ok(fibers)
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ProtectedMountState {
    pub(crate) codemode: bool,
    pub(crate) handoff: bool,
    pub(crate) session_title: bool,
}

impl ProtectedMountState {
    fn is_mounted(self, id: &str) -> bool {
        match id {
            "codemode" => self.codemode,
            "handoff" => self.handoff,
            "session-title" => self.session_title,
            _ => true,
        }
    }
}

pub struct SpinePlugins {
    ctx: Context,
    slots: Mutex<Vec<ModuleSlot>>,
    startup_errors: Vec<String>,
    protected_mounted: ProtectedMountState,
    op_lock: AsyncMutex<()>,
}

impl SpinePlugins {
    pub(crate) fn initialize(
        ctx: Context,
        specs: Vec<ModuleSpec>,
        raw_disabled: Vec<String>,
        protected_mounted: ProtectedMountState,
    ) -> Result<Arc<Self>, CordisError> {
        let normalized_disabled = normalize_disabled_plugins(raw_disabled);
        let available_ids: HashSet<&str> = specs.iter().map(|s| s.meta().0).collect();
        let mut disabled_set: HashSet<String> = HashSet::new();
        let mut startup_errors = Vec::new();
        let logger = ctx.logger_named("spine-plugins");

        for id in normalized_disabled {
            if is_protected_module_id(&id) {
                if protected_mounted.is_mounted(&id) {
                    let msg = format!(
                        "核心受保护模块 `{id}` 禁止禁用，已忽略 disabledPlugins 中的屏蔽项"
                    );
                    logger.warn(msg.clone());
                    startup_errors.push(msg);
                }
            } else if available_ids.contains(id.as_str()) {
                disabled_set.insert(id);
            } else if !is_known_optional_id(&id) && !KNOWN_HOST_EXTENSION_IDS.contains(&id.as_str())
            {
                let msg = format!("未知内置模块 `{id}`，已忽略 disabledPlugins 中的配置");
                logger.warn(msg.clone());
                startup_errors.push(msg);
            }
        }

        let mut slots = Vec::with_capacity(specs.len());
        for spec in specs {
            let meta = spec.meta();
            let fibers = if disabled_set.contains(meta.0) {
                Vec::new()
            } else {
                mount_module_spawn(&ctx, &spec)?
            };
            slots.push(ModuleSlot { meta, spec, fibers });
        }

        let this = Arc::new(Self {
            ctx: ctx.clone(),
            slots: Mutex::new(slots),
            startup_errors,
            protected_mounted,
            op_lock: AsyncMutex::new(()),
        });
        #[cfg(feature = "plugins")]
        {
            let weak = Arc::downgrade(&this);
            let _ = ctx.on::<PluginsConfig, _>(
                mizar_plugins::EVENT_PLUGINS_CONFIG_CHANGED,
                move |cfg: &PluginsConfig| {
                    if let Some(sp) = weak.upgrade() {
                        sp.update_plugins_config(cfg.clone());
                    }
                },
            )?;
        }
        Ok(this)
    }

    fn is_protected_mounted(&self, id: &str) -> bool {
        self.protected_mounted.is_mounted(id)
    }

    pub fn startup_errors(&self) -> Vec<String> {
        self.startup_errors.clone()
    }

    pub fn list(&self) -> Vec<SpineModuleStatus> {
        let mut out: Vec<SpineModuleStatus> = PROTECTED_MODULES
            .iter()
            .filter(|(pid, _, _)| self.is_protected_mounted(pid))
            .map(|&m| module_status(m, true, true))
            .collect();
        let slots = self.slots.lock().unwrap();
        out.extend(slots.iter().map(ModuleSlot::status));
        out
    }

    pub fn optional_modules(&self) -> Vec<SpineModuleStatus> {
        let slots = self.slots.lock().unwrap();
        slots.iter().map(ModuleSlot::status).collect()
    }

    pub fn get(&self, id: &str) -> Option<SpineModuleStatus> {
        if let Some(&entry) = PROTECTED_MODULES.iter().find(|(pid, _, _)| *pid == id) {
            return self
                .is_protected_mounted(id)
                .then(|| module_status(entry, true, true));
        }
        let slots = self.slots.lock().unwrap();
        slots.iter().find(|s| s.id() == id).map(ModuleSlot::status)
    }

    pub fn is_protected(&self, id: &str) -> bool {
        is_protected_module_id(id)
    }

    pub fn is_enabled(&self, id: &str) -> bool {
        if is_protected_module_id(id) {
            return self.is_protected_mounted(id);
        }
        self.slots
            .lock()
            .unwrap()
            .iter()
            .find(|s| s.id() == id)
            .is_some_and(ModuleSlot::is_enabled)
    }

    pub fn disabled_ids(&self) -> Vec<String> {
        let slots = self.slots.lock().unwrap();
        normalize_disabled_plugins(
            slots
                .iter()
                .filter(|s| !s.is_enabled())
                .map(|s| s.id().to_string()),
        )
    }

    #[cfg(feature = "hooks")]
    pub async fn update_hooks_config(&self, config: HooksConfig) {
        let _op = self.op_lock.lock().await;
        if let Some(broker) = self.ctx.get::<HooksBroker>(mizar_hooks::SERVICE_HOOKS) {
            broker.set_config(config.clone());
        }
        for slot in self.slots.lock().unwrap().iter_mut() {
            if let ModuleSpec::Hooks(stored) = &mut slot.spec {
                *stored = config;
                break;
            }
        }
    }

    #[cfg(feature = "coding")]
    pub async fn update_coding_config(
        &self,
        preset: mizar_tools_coding::CodingToolsPreset,
        restrict: bool,
    ) -> Result<bool, String> {
        let _op = self.op_lock.lock().await;
        let changed = if let Some(runtime) = self
            .ctx
            .get::<mizar_tools_coding::CodingToolsRuntime>(mizar_tools_coding::SERVICE_CODING_TOOLS)
        {
            runtime.update_settings(preset, restrict).await?
        } else {
            false
        };
        // Keep the workspace and host-provided tool installers across remounts.
        for slot in self.slots.lock().unwrap().iter_mut() {
            if let ModuleSpec::ToolsCoding(stored) = &mut slot.spec {
                stored.preset = preset;
                stored.restrict_to_workspace = restrict;
                break;
            }
        }
        Ok(changed)
    }

    #[cfg(feature = "coding")]
    pub async fn update_jobs_config(&self, config: JobsConfig) -> Result<bool, SpinePluginError> {
        let _op = self.op_lock.lock().await;
        enum Change {
            Unchanged,
            Disabled,
            LiveUpdate,
            Remount {
                old_fibers: Vec<Fiber>,
                spec: Box<ModuleSpec>,
            },
        }

        let change = {
            let mut slots = self.slots.lock().unwrap();
            let Some(slot) = slots.iter_mut().find(|s| s.id() == "jobs") else {
                return Err(SpinePluginError::UnknownModule("jobs".to_string()));
            };
            let ModuleSpec::Jobs(old) = &slot.spec else {
                return Err(SpinePluginError::UnknownModule("jobs".to_string()));
            };
            if *old == config {
                Change::Unchanged
            } else {
                let live_update = old.enabled == config.enabled
                    && old.max_active_per_session == config.max_active_per_session;
                let enabled = !slot.fibers.is_empty();
                slot.spec = ModuleSpec::Jobs(config.clone());
                if !enabled {
                    Change::Disabled
                } else if live_update {
                    Change::LiveUpdate
                } else {
                    Change::Remount {
                        old_fibers: std::mem::take(&mut slot.fibers),
                        spec: Box::new(slot.spec.clone()),
                    }
                }
            }
        };

        match change {
            Change::Unchanged => Ok(false),
            Change::Disabled => Ok(false),
            Change::LiveUpdate => {
                if let Some(runtime) = self
                    .ctx
                    .get::<mizar_jobs::JobsRuntime>(mizar_jobs::SERVICE_JOBS)
                {
                    runtime.update_config(&config);
                }
                Ok(true)
            }
            Change::Remount { old_fibers, spec } => {
                dispose_fibers(old_fibers).await;
                let fibers = mount_module_and_wait(&self.ctx, "jobs", &spec).await?;
                if let Some(slot) = self
                    .slots
                    .lock()
                    .unwrap()
                    .iter_mut()
                    .find(|s| s.id() == "jobs")
                {
                    slot.fibers = fibers;
                }
                Ok(true)
            }
        }
    }

    #[cfg(feature = "coding")]
    pub fn update_skills_config(&self, update: impl FnOnce(&mut SkillsConfig)) {
        let mut slots = self.slots.lock().unwrap();
        if let Some(slot) = slots.iter_mut().find(|s| s.id() == "skills")
            && let ModuleSpec::Skills(cfg) = &mut slot.spec
        {
            update(cfg);
        }
    }

    #[cfg(feature = "plugins")]
    pub fn update_plugins_config(&self, config: PluginsConfig) {
        let mut slots = self.slots.lock().unwrap();
        if let Some(slot) = slots.iter_mut().find(|s| s.id() == "plugins")
            && let ModuleSpec::Plugins(cfg) = &mut slot.spec
        {
            *cfg = config;
        }
    }

    pub async fn set_enabled(&self, id: &str, enabled: bool) -> Result<bool, SpinePluginError> {
        if is_protected_module_id(id) {
            if !self.is_protected_mounted(id) {
                return Err(SpinePluginError::UnknownModule(id.to_string()));
            }
            if !enabled {
                return Err(SpinePluginError::ProtectedModule(id.to_string()));
            }
            return Ok(false);
        }

        let _op = self.op_lock.lock().await;

        enum Action {
            Noop(Vec<Fiber>),
            Disable(Vec<Fiber>),
            Enable {
                old_fibers: Vec<Fiber>,
                spec: Box<ModuleSpec>,
            },
        }

        let action = {
            let mut slots = self.slots.lock().unwrap();
            let Some(slot) = slots.iter_mut().find(|s| s.id() == id) else {
                return Err(SpinePluginError::UnknownModule(id.to_string()));
            };
            let currently_enabled = slot.is_enabled();
            if currently_enabled == enabled {
                let stale = if !enabled {
                    std::mem::take(&mut slot.fibers)
                } else {
                    Vec::new()
                };
                Action::Noop(stale)
            } else if !enabled {
                Action::Disable(std::mem::take(&mut slot.fibers))
            } else {
                Action::Enable {
                    old_fibers: std::mem::take(&mut slot.fibers),
                    spec: Box::new(slot.spec.clone()),
                }
            }
        };

        match action {
            Action::Noop(stale) => {
                dispose_fibers(stale).await;
                return Ok(false);
            }
            Action::Disable(fibers) => {
                dispose_fibers(fibers).await;
            }
            Action::Enable { old_fibers, spec } => {
                dispose_fibers(old_fibers).await;
                let fibers = mount_module_and_wait(&self.ctx, id, &spec).await?;
                if let Some(slot) = self.slots.lock().unwrap().iter_mut().find(|s| s.id() == id) {
                    slot.fibers = fibers;
                }
            }
        }
        self.ctx.emit(
            EVENT_SPINE_PLUGINS_CHANGE,
            SpinePluginsChangeEvent {
                id: id.to_string(),
                enabled,
            },
        );
        Ok(true)
    }
}

pub trait SpinePluginsContextExt {
    fn spine_plugins(&self) -> Result<Arc<SpinePlugins>, CordisError>;
}

impl SpinePluginsContextExt for Context {
    fn spine_plugins(&self) -> Result<Arc<SpinePlugins>, CordisError> {
        self.service::<SpinePlugins>(SERVICE_SPINE_PLUGINS)
    }
}
