//! 核心编码工具套件：`read` / `write` / `edit` / `bash` / `grep` / `find`。

pub mod bash;
pub mod edit;
pub mod edit_diff;
pub mod find;
pub mod grep;
pub mod managed_bins;
pub mod path_utils;
pub mod read;
pub mod write;

use std::collections::HashSet;
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use cordis::{BoxError, BoxFuture, Cleanup, Context, DisposableHandle, Inject, Plugin};
use mizar_system_prompt::{PromptSection, SystemPrompt};
use mizar_tools::{ToolDefinition, ToolRuntime, ToolRuntimeInfo, ToolsContextExt};

pub const SERVICE_CODING_TOOLS: &str = "toolsCoding";

pub type RestrictFlag = Arc<AtomicBool>;

pub(crate) fn restrict_order() -> Ordering {
    Ordering::Relaxed
}

pub use bash::create_bash_tool;
pub use edit::create_edit_tool;
pub use find::create_find_tool;
pub use grep::create_grep_tool;
pub use managed_bins::{EnsureBinFn, mizar_bin_dir, resolve_managed_bin};
pub use read::create_read_tool;
pub use write::create_write_tool;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CodingToolsPreset {
    /// 全部 6 个内置编码工具：`read`、`write`、`edit`、`bash`、`grep`、`find`。
    All,
    /// `pi` 极简默认 4 件套：`read`、`bash`、`edit`、`write`。
    #[default]
    MinimalCoding,
    /// 纯只读套件：`read`、`grep`、`find`。
    ReadOnly,
}

#[derive(Clone)]
pub struct CodingToolsConfig {
    pub workspace: PathBuf,
    /// 是否将文件工具（read/write/edit/grep/find）限制在 workspace 目录内部（默认 false，不设审批流）。
    pub restrict_to_workspace: bool,
    pub preset: CodingToolsPreset,
    /// 是否向 `SystemPrompt` 贡献可用工具与工作目录段落。
    pub inject_system_prompt: bool,
    pub ensure_bin: Option<EnsureBinFn>,
    /// 是否查找个人配置目录下的托管工具。
    pub managed_bins: bool,
}

impl fmt::Debug for CodingToolsConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodingToolsConfig")
            .field("workspace", &self.workspace)
            .field("restrict_to_workspace", &self.restrict_to_workspace)
            .field("preset", &self.preset)
            .field("inject_system_prompt", &self.inject_system_prompt)
            .field("ensure_bin", &self.ensure_bin.is_some())
            .finish()
    }
}

impl CodingToolsConfig {
    pub fn new(workspace: impl Into<PathBuf>) -> Self {
        Self {
            workspace: workspace.into(),
            restrict_to_workspace: false,
            preset: CodingToolsPreset::default(),
            inject_system_prompt: true,
            ensure_bin: None,
            managed_bins: true,
        }
    }
}

pub fn build_coding_tools(config: &CodingToolsConfig) -> Vec<ToolDefinition> {
    let restrict = Arc::new(AtomicBool::new(config.restrict_to_workspace));
    build_coding_tools_with_sessions(config, None, Default::default(), restrict)
}

fn build_coding_tools_with_sessions(
    config: &CodingToolsConfig,
    sessions_slot: Option<read::SessionsSlot>,
    producers: bash::ProducerSlot,
    restrict: RestrictFlag,
) -> Vec<ToolDefinition> {
    let cwd = config.workspace.clone();
    let mut tools = vec![read::create_read_tool_with_sessions(
        cwd.clone(),
        Arc::clone(&restrict),
        sessions_slot,
    )];
    if config.preset != CodingToolsPreset::ReadOnly {
        tools.extend([
            bash::create_bash_with_jobs(cwd.clone(), config.managed_bins, producers),
            create_edit_tool(cwd.clone(), Arc::clone(&restrict)),
            create_write_tool(cwd.clone(), Arc::clone(&restrict)),
        ]);
    }
    let search_active = config.preset != CodingToolsPreset::MinimalCoding;
    tools.push(
        create_grep_tool(
            cwd.clone(),
            Arc::clone(&restrict),
            config.ensure_bin.clone(),
            config.managed_bins,
        )
        .with_default_active(search_active),
    );
    tools.push(
        create_find_tool(cwd, restrict, config.managed_bins).with_default_active(search_active),
    );
    tools
}

/// 根据当前会话已声明工具构建 `tools_guide` 系统提示词段落（纯英文静态模板）。
pub fn build_tools_guide(declared: &[ToolRuntimeInfo]) -> String {
    let has = |name: &str| declared.iter().any(|info| info.name == name);
    let mut lines = Vec::new();
    if !declared.is_empty() {
        lines.push("<tools>".into());
        for info in declared {
            match info
                .prompt_snippet
                .as_deref()
                .and_then(|s| s.lines().next())
            {
                Some(snippet) => lines.push(format!("- `{}`: {snippet}", info.name)),
                None => lines.push(format!("- `{}`", info.name)),
            }
        }
        lines.push("</tools>\n".into());
    }

    lines.push("<rules>".into());
    let mut seen = HashSet::new();
    let mut add_rule = |rule: &str| {
        if seen.insert(rule.to_owned()) {
            lines.push(format!("- {rule}"));
        }
    };
    if has("bash") {
        let searches: Vec<_> = ["grep", "find"]
            .into_iter()
            .filter(|name| has(name))
            .collect();
        if searches.is_empty() {
            add_rule("Use bash for file operations like ls, rg, find.");
        } else {
            add_rule(&format!(
                "You may use {} for standalone searches, or bash for pipelines and compound commands.",
                searches.join("/")
            ));
        }
    }
    for rule in declared.iter().flat_map(|tool| &tool.prompt_guidelines) {
        add_rule(rule);
    }
    add_rule("Maximize parallel tool calls for independent operations.");
    add_rule("Be concise in your responses.");
    add_rule("Show file paths clearly when working with files.");
    lines.push("</rules>".into());
    lines.join("\n")
}

pub struct CodingToolsRuntime {
    ctx: Context,
    tools: Arc<ToolRuntime>,
    config: Mutex<CodingToolsConfig>,
    restrict: RestrictFlag,
    sessions_slot: read::SessionsSlot,
    producers: bash::ProducerSlot,
    handles: Mutex<Vec<DisposableHandle>>,
    update_lock: tokio::sync::Mutex<()>,
}

impl CodingToolsRuntime {
    fn build_handles(&self, config: &CodingToolsConfig) -> Result<Vec<DisposableHandle>, String> {
        let defs = build_coding_tools_with_sessions(
            config,
            Some(Arc::clone(&self.sessions_slot)),
            Arc::clone(&self.producers),
            Arc::clone(&self.restrict),
        );
        let mut handles = Vec::with_capacity(defs.len());
        for def in defs {
            let key = format!("tools-coding.{}", def.name);
            let rt = Arc::clone(&self.tools);
            match self.ctx.effect(key, move || {
                Ok::<_, mizar_tools::ToolError>(Some(rt.register(def)?))
            }) {
                Ok(handle) => handles.push(handle),
                Err(err) => {
                    for handle in handles {
                        drop(handle.dispose());
                    }
                    return Err(err.to_string());
                }
            }
        }
        Ok(handles)
    }

    pub async fn update_settings(
        &self,
        preset: CodingToolsPreset,
        restrict_to_workspace: bool,
    ) -> Result<bool, String> {
        let _guard = self.update_lock.lock().await;
        let (previous, next, preset_changed) = {
            let mut cfg = self.config.lock().unwrap();
            let preset_changed = cfg.preset != preset;
            let changed = preset_changed || cfg.restrict_to_workspace != restrict_to_workspace;
            if !changed {
                return Ok(false);
            }
            let previous = cfg.clone();
            cfg.preset = preset;
            cfg.restrict_to_workspace = restrict_to_workspace;
            (previous, cfg.clone(), preset_changed)
        };
        self.restrict
            .store(restrict_to_workspace, Ordering::Relaxed);
        if !preset_changed {
            return Ok(true);
        }
        let stale = std::mem::take(&mut *self.handles.lock().unwrap());
        for handle in stale {
            handle.dispose().await;
        }
        match self.build_handles(&next) {
            Ok(handles) => {
                *self.handles.lock().unwrap() = handles;
                Ok(true)
            }
            Err(err) => {
                *self.config.lock().unwrap() = previous.clone();
                self.restrict
                    .store(previous.restrict_to_workspace, Ordering::Relaxed);
                if let Ok(handles) = self.build_handles(&previous) {
                    *self.handles.lock().unwrap() = handles;
                }
                Err(err)
            }
        }
    }
}

#[derive(Default, Clone, Copy)]
pub struct CodingToolsPlugin;

impl Plugin for CodingToolsPlugin {
    type Config = CodingToolsConfig;

    fn name(&self) -> Option<&str> {
        Some("tools-coding")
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
            let sessions_slot: read::SessionsSlot = Arc::new(Mutex::new(None));
            let slot_for_inject = Arc::clone(&sessions_slot);
            let sessions_fiber = ctx.try_inject(["sessions"], move |c| {
                let slot = Arc::clone(&slot_for_inject);
                async move {
                    let store = c.service::<mizar_session::SessionStore>("sessions")?;
                    *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(store);
                    let clear_slot = Arc::clone(&slot);
                    c.effect("tools-coding.sessions", move || {
                        Ok::<_, cordis::CordisError>(Some(Cleanup::sync(move || {
                            *clear_slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
                        })))
                    })?;
                    Ok::<_, cordis::CordisError>(())
                }
            })?;
            if ctx.get::<mizar_session::SessionStore>("sessions").is_some() {
                sessions_fiber.wait_settled().await?;
            }
            let producers: bash::ProducerSlot = Default::default();
            let slot = Arc::clone(&producers);
            let jobs_fiber = ctx.try_inject([mizar_jobs::SERVICE_JOBS], move |c| {
                let slot = Arc::clone(&slot);
                async move {
                    let jobs = c.service::<mizar_jobs::JobsRuntime>(mizar_jobs::SERVICE_JOBS)?;
                    c.effect("tools-coding.jobs", move || {
                        let producer = jobs.new_producer();
                        *slot.lock().unwrap() = Some(producer.clone());
                        Ok::<_, cordis::CordisError>(Some(Cleanup::async_fn(move || async move {
                            slot.lock().unwrap().take();
                            producer.close().await;
                        })))
                    })?;
                    Ok::<_, cordis::CordisError>(())
                }
            })?;
            if ctx
                .get::<mizar_jobs::JobsRuntime>(mizar_jobs::SERVICE_JOBS)
                .is_some()
            {
                jobs_fiber.wait_settled().await?;
            }
            let restrict = Arc::new(AtomicBool::new(config.restrict_to_workspace));
            let runtime = Arc::new(CodingToolsRuntime {
                ctx: ctx.clone(),
                tools: Arc::clone(&tools),
                config: Mutex::new(config.clone()),
                restrict,
                sessions_slot,
                producers,
                handles: Mutex::new(Vec::new()),
                update_lock: tokio::sync::Mutex::new(()),
            });
            *runtime.handles.lock().unwrap() = runtime.build_handles(&config)?;
            ctx.provide(SERVICE_CODING_TOOLS, Arc::clone(&runtime))?;

            if config.inject_system_prompt {
                let tools_ref = Arc::clone(&tools);
                let prompt_fiber = ctx.try_inject(["systemPrompt"], move |c| {
                    let tools = Arc::clone(&tools_ref);
                    async move {
                        let sp = c.service::<SystemPrompt>("systemPrompt")?;
                        c.effect("tools-coding.system-prompt", move || {
                            Ok::<_, cordis::CordisError>(Some(sp.section(
                                PromptSection::new_contextual(
                                    "coding_tools",
                                    30,
                                    move |render_ctx| {
                                        let declared = tools.declared_infos(render_ctx.session_id);
                                        Some(build_tools_guide(&declared))
                                    },
                                ),
                            )))
                        })?;
                        Ok::<_, cordis::CordisError>(())
                    }
                })?;
                if ctx.get::<SystemPrompt>("systemPrompt").is_some() {
                    prompt_fiber.wait_settled().await?;
                }
            }

            Ok(None)
        })
    }
}
