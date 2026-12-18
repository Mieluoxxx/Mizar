# Mizar Cordis 原生插件开发指南

本文面向希望为 Mizar 编写 **Rust 原生 Cordis 插件**的开发者（无论是往 Mizar 工作区新增内置能力，还是将 Mizar 嵌入自有 Rust 宿主并扩展定制逻辑）。

> **配套阅读**
> - 架构理论与形式化不变量：[docs/cordis-paradigm.md](cordis-paradigm.md)（`arXiv:2608.25512` 释义）
> - 现有 Crate 清单与依赖拓扑：[docs/plugins.md](plugins.md)
> - 仓库硬边界与 CI 门禁：[AGENTS.md](../AGENTS.md)

---

## 一、先确认：什么时候需要写原生 Cordis 插件？

Mizar 的 Cordis 插件是 **Rust 编译期 Crate 插件**（不加载 `.so` / `.dylib` / WASM 动态库）。动手前先对照下表选择最轻的扩展方式：

| 诉求 | 推荐方式 | 是否需要改 Rust 源码 |
| :--- | :--- | :--- |
| 接入外部 API / 数据库 / 现有工具服务 | **MCP Server**（`mcp.json`） | 否 |
| 封装领域工作流、规范或提示词剧本 | **Skill**（`SKILL.md`） | 否 |
| 外部桌面端 / Node / Python 宿主注册自定义工具回调 | **`mizar bridge` + `@mizar/sdk`**（`tools.register` / `tool.invoke`） | 否 |
| 拦截工具管线、注入动态系统提示词、监听 Agent 步进、新增进程内共享服务、定制审批或观测逻辑 | **原生 Cordis 插件（本文）** | 是 |

---

## 二、5 分钟建立 Cordis 心智模型

Cordis 的核心只有四个概念，理解它们就能避开 90% 的坑：

1. **`Context`（上下文中介）**：插件与运行时的全部交互（读服务、注册副作用、发/收事件、挂载子插件）都必须经过 `apply` 收到的 `ctx`，而不能绕开它操作全局静态变量。
2. **`Fiber`（插件实例与生命周期状态机）**：每次调用 `ctx.plugin(P, cfg)` 都会创建一个 `Fiber`，状态在 `Inactive` / `Reloading` / `Active` / `Unloading`（以及错误隔离态 `Failed`）之间流转。
3. **`inject` / `provide`（响应式服务依赖）**：
   - `provide` 发布一个服务（按 `camelCase` 服务名登记）；
   - `inject` 声明本插件依赖哪些服务——**所有依赖全部 `Active` 后才会执行 `apply`**；任一依赖下线或重载，本插件会自动卸载并等待重新激活。
4. **`ctx.effect`（可逆效应与 LIFO 回收）**：
   - 插件在 `apply` 中造成的环境修改（注册工具、挂事件监听、注入提示段、启动后台任务）都应登记在当前 `ctx` 上并返回 `Cleanup`；
   - 当 Fiber 卸载时，Cordis 先执行**两拍卸载屏障（`L-Unload`）**——先停止对外提供服务、等所有依赖本插件的下游消费者全部退回 `Inactive`，再按 **LIFO（后进先出）** 顺序撤销本插件的全部效应。

> **关键原则**：所有通过 `ctx.on*` / `ctx.provide` / `ctx.effect` / `ctx.try_plugin` / `ctx.try_inject` 挂载的资源都会自动绑定到该 `ctx` 对应的 Fiber 上。**绝不要把短寿命组件的效应错误登记到根 `Context`**，否则卸载时不会回收。

---

## 三、原生插件的三种写法

Cordis 在 `crates/cordis` 中提供三种统一抽象，均通过 `ctx.plugin(...)` 或 `ctx.try_plugin(...)` 挂载。

### 3.1 `impl Plugin`（最常用：工具、钩子、提示词插件）

适合**消费已有服务**、注册工具、监听事件或注入系统提示词的插件（定义见 `crates/cordis/src/registry.rs`）：

```rust
use cordis::{BoxError, BoxFuture, Cleanup, Context, Inject, Plugin, ValidationError};

#[derive(Debug, Clone, Default)]
pub struct MyPluginConfig {
    pub enabled: bool,
}

#[derive(Default, Clone, Copy)]
pub struct MyPlugin;

impl Plugin for MyPlugin {
    type Config = MyPluginConfig;

    /// 插件展示名，统一使用 kebab-case
    fn name(&self) -> Option<&str> {
        Some("my-plugin")
    }

    /// 强依赖的服务列表，统一使用 camelCase 服务名
    fn inject(&self) -> Inject {
        Inject::from(["tools"])
    }

    /// 可选：在挂载与配置热更新前校验配置
    fn validate(&self, _config: &Self::Config) -> Result<(), ValidationError> {
        Ok(())
    }

    /// 依赖就绪后触发。返回 Ok(None) 或 Ok(Some(Cleanup))
    fn apply(
        &self,
        ctx: Context,
        config: Self::Config,
    ) -> BoxFuture<'static, Result<Option<Cleanup>, BoxError>> {
        Box::pin(async move {
            let _ = (ctx, config);
            Ok(None)
        })
    }
}
```

> **具名结构体身份**：实现 `Plugin` 的结构体默认以 `TypeId::of::<Self>()` 作为 `PluginKey`，方便宿主通过 `ctx.registry().has(&MyPlugin)` 查询。

### 3.2 `impl Service` + `*ContextExt`（对外提供新服务）

当插件需要向其他插件暴露强类型共享能力时，实现 `cordis::Service` 并为 `Context` 提供扩展 trait（定义见 `crates/cordis/src/service.rs`）：

```rust
use std::sync::Arc;
use cordis::{BoxFuture, Context, CordisError, Inject, Service};

#[derive(Debug, Clone, Default)]
pub struct MetricsConfig {
    pub prefix: String,
}

pub struct MetricsService {
    prefix: String,
}

impl MetricsService {
    pub fn record(&self, name: &str) {
        let _ = (&self.prefix, name);
    }
}

impl Service for MetricsService {
    type Config = MetricsConfig;

    /// 服务注册名（camelCase），其他插件在 inject() 中声明此名称
    fn service_name() -> &'static str {
        "metrics"
    }

    /// 插件展示名（可选重写，默认取结构体短类型名）
    fn plugin_name() -> &'static str {
        "metrics-service"
    }

    fn inject() -> Inject {
        Inject::default()
    }

    /// 构造后框架会自动执行 `ctx.provide(Self::service_name(), instance)`
    fn create(_ctx: &Context, config: Self::Config) -> Result<Arc<Self>, CordisError> {
        Ok(Arc::new(Self {
            prefix: config.prefix,
        }))
    }

    /// 可选异步初始化：完成后 Fiber 才进入 ACTIVE 并通知下游消费者
    fn init(self: Arc<Self>, ctx: &Context) -> BoxFuture<'static, Result<(), CordisError>> {
        let ctx = ctx.clone();
        Box::pin(async move {
            let _ = ctx.logger_named("metrics");
            Ok(())
        })
    }
}

/// 强类型访问扩展（遵循 Cordis 论文 §6.4 推荐的 Rust trait 模式）
pub trait MetricsContextExt {
    fn metrics(&self) -> Result<Arc<MetricsService>, CordisError>;
}

impl MetricsContextExt for Context {
    fn metrics(&self) -> Result<Arc<MetricsService>, CordisError> {
        self.service::<MetricsService>("metrics")
    }
}

// 挂载方式：ctx.plugin(MetricsService::plugin(), MetricsConfig::default());
```

### 3.3 `PluginDef`（轻量闭包插件）

如果不想为宿主侧的一次性胶水逻辑定义结构体，可以用 `cordis::PluginDef`：

```rust
use cordis::{Context, Inject, PluginDef};
use mizar_tools::ToolsContextExt;

let plugin = PluginDef::<()>::new("quick-hook", |ctx: Context, ()| async move {
    let tools = ctx.tools()?;
    let _ = tools.list_all();
    Ok::<_, cordis::CordisError>(())
})
.inject(Inject::from(["tools"]));

ctx.try_plugin(plugin, ())?;
```

同步逻辑可直接用 `PluginDef::<()>::sync("name", |ctx, ()| { ... })`。

---

## 四、实战 1：编写一个自定义工具插件

下面演示一个完整的工具插件范例，涵盖：
- 配置校验（`ValidationError` / `ValidationIssue`）；
- 使用 `ToolDefinition::async_rich_tool` 接入取消令牌、会话工作区解析、进度推送与结构化输出；
- 设置 `ToolExposure`、`ToolExecutionMode` 与 `ToolAnnotations`；
- 通过 `ctx.try_inject(["systemPrompt"], ...)` **可选注入**系统提示词（即使未挂载 `SystemPrompt` 也不会阻塞或报错）；
- 通过 `ctx.effect` 托管全部逆元，保证热卸载干净回滚。

> **文案语言约定**：工具发给模型的 `description`、JSON Schema `parameters`、`prompt_snippet` 与 `prompt_guidelines` **必须保持英文**；Rust 文档注释（`//!` / `///`）与面向终端用户的报错使用**中文**。

```rust
use std::path::PathBuf;
use std::sync::Arc;

use cordis::{
    BoxError, BoxFuture, Cleanup, Context, CordisError, Inject, Plugin, ValidationError,
    ValidationIssue,
};
use mizar_system_prompt::{PromptSection, SystemPrompt};
use mizar_tools::{
    ToolAnnotations, ToolCallContext, ToolDefinition, ToolError, ToolExecutionMode, ToolExposure,
    ToolOutput, ToolsContextExt,
};
use serde_json::{Value, json};

#[derive(Debug, Clone)]
pub struct ProjectStatsConfig {
    pub default_workspace: PathBuf,
    pub max_files: usize,
}

impl Default for ProjectStatsConfig {
    fn default() -> Self {
        Self {
            default_workspace: PathBuf::from("."),
            max_files: 10_000,
        }
    }
}

#[derive(Default, Clone, Copy)]
pub struct ProjectStatsPlugin;

impl Plugin for ProjectStatsPlugin {
    type Config = ProjectStatsConfig;

    fn name(&self) -> Option<&str> {
        Some("tool-project-stats")
    }

    fn inject(&self) -> Inject {
        Inject::from(["tools"])
    }

    fn validate(&self, config: &Self::Config) -> Result<(), ValidationError> {
        if config.max_files == 0 {
            return Err(ValidationError::new(vec![
                ValidationIssue::new("tool-project-stats: `max_files` must be >= 1")
                    .at(["maxFiles"]),
            ]));
        }
        Ok(())
    }

    fn apply(
        &self,
        ctx: Context,
        config: Self::Config,
    ) -> BoxFuture<'static, Result<Option<Cleanup>, BoxError>> {
        Box::pin(async move {
            let tools = ctx.tools()?;
            let def = build_stats_tool(config.default_workspace, config.max_files);

            // 1. 通过 ctx.effect 托管工具注册；Fiber 卸载时自动调用 rt.register 返回的 Cleanup
            let rt = Arc::clone(&tools);
            let tool_handle = ctx.effect("tool-project-stats.register", move || {
                Ok::<_, ToolError>(Some(rt.register(def)?))
            })?;

            // 2. 可选注入 systemPrompt：不放进顶层 inject()，避免无 SystemPrompt 环境下无法激活
            let prompt_fiber = ctx.try_inject(["systemPrompt"], move |c| async move {
                let sp = c.service::<SystemPrompt>("systemPrompt")?;
                c.effect("tool-project-stats.prompt", move || {
                    Ok::<_, CordisError>(Some(sp.section(PromptSection::new(
                        "project_stats_guide",
                        35, // 紧随 coding_tools (30) 之后，位于 runtime_protocol (40) 之前
                        || {
                            Some(
                                "Use `project_stats` when you need a quick file count summary."
                                    .to_string(),
                            )
                        },
                    ))))
                })?;
                Ok::<_, CordisError>(())
            })?;
            if ctx.get::<SystemPrompt>("systemPrompt").is_some() {
                prompt_fiber.wait_settled().await?;
            }

            // 若还有显式资源，可返回 Cleanup；已通过 ctx.effect 登记的句柄也会随 Fiber 自动释放
            Ok(Some(Cleanup::async_fn(move || async move {
                tool_handle.dispose().await;
            })))
        })
    }
}

fn build_stats_tool(default_workspace: PathBuf, max_files: usize) -> ToolDefinition {
    let schema = json!({
        "type": "object",
        "properties": {
            "subdir": {
                "type": "string",
                "description": "Optional relative subdirectory inside the workspace."
            }
        },
        "additionalProperties": false
    });

    ToolDefinition::async_rich_tool(
        "project_stats",
        "Count files in the workspace or a subdirectory.",
        schema,
        move |args: Value, call_ctx: ToolCallContext| {
            let default_ws = default_workspace.clone();
            async move {
                // 优先遵循每会话的 cwd / restrict_to_workspace 隔离配置
                let (cwd, _restrict, _extra_dirs) = call_ctx.resolve_workspace(&default_ws, false);
                let target = args
                    .get("subdir")
                    .and_then(Value::as_str)
                    .map(|rel| cwd.join(rel))
                    .unwrap_or(cwd);

                // 长耗时操作应配合 cancel 令牌与进度推送
                if call_ctx.cancel.is_cancelled() {
                    return Ok(ToolOutput::error("Operation cancelled"));
                }
                call_ctx.emit_update(format!("Scanning {}", target.display()), None);

                let mut count = 0usize;
                if let Ok(entries) = std::fs::read_dir(&target) {
                    for entry in entries.flatten() {
                        if call_ctx.cancel.is_cancelled() || count >= max_files {
                            break;
                        }
                        if entry.path().is_file() {
                            count += 1;
                        }
                    }
                }

                Ok(ToolOutput::text(format!(
                    "Found {count} top-level files in {}",
                    target.display()
                ))
                // 供 codemode 脚本直接消费的 JSON
                .with_structured(json!({ "path": target, "files": count }))
                // 供 TUI/客户端渲染的附加细节（不拼进模型纯文本）
                .with_details(json!({ "scanned": count })))
            }
        },
    )
    .with_exposure(ToolExposure::Direct)
    .with_execution_mode(ToolExecutionMode::Parallel)
    .with_annotations(ToolAnnotations {
        read_only: true, // 只读工具在 ApprovalMode::Ask 下会自动豁免交互审批
        idempotent: true,
        ..ToolAnnotations::default()
    })
    .with_prompt_snippet("Count files in the workspace")
    .with_prompt_guidelines(vec![
        "Prefer `project_stats` over spawning a shell loop for quick counts.".into(),
    ])
}
```

### 工具定义关键选项速查

| 构造方法 / Builder | 说明 |
| :--- | :--- |
| `ToolDefinition::sync_tool` / `async_tool` | 简单文本返回工具，入参为 `(Value, ToolExecution)`，返回 `Result<String, E>` |
| `ToolDefinition::async_rich_tool` | 完整上下文工具，入参为 `(Value, ToolCallContext)`，返回 `Result<ToolOutput, BoxError>` |
| `.with_exposure(...)` | `Direct`（直连+脚本）、`ModelOnly`（仅直连）、`Codemode`（脚本可调）、`Deferred`（经 `tool_search` 按需激活）、`Hidden`（屏蔽） |
| `.with_execution_mode(...)` | `Sequential`（默认，串行）或 `Parallel`（同批并行执行，只读/无副作用工具建议开启） |
| `.with_annotations(...)` | `read_only`、`destructive`、`idempotent`、`open_world`（兼容 MCP 注解；`read_only: true` 会豁免 `ApprovalGatePlugin` 的 `Ask` 弹窗） |
| `ToolOutput::diagnostic(diag)` | 返回带 `traceId` / `code` / `hint` 的可追溯错误诊断，与后台日志同源 |
| `ToolOutput::with_yield_turn(true)` | 工具执行并写回会话后让 Agent Loop 优雅让出当前回合，不再发起下一步模型请求 |
| `ToolCallContext::extra_env()` / `redaction_pairs()` | 读取会话级环境变量与 `secretEnv` 脱敏对（如果工具自己拼装输出或启动子进程） |

> 源码参考：`crates/mizar-tools-coding/src/lib.rs`（`CodingToolsPlugin`）、`crates/mizar-tool-search/src/lib.rs`（`ToolSearchPlugin`）。

---

## 五、实战 2：挂载生命周期钩子与三段工具管线

### 5.1 Cordis 五种事件分发模式

| 分发方法 | 监听方法 | 语义 | 适用场景 |
| :--- | :--- | :--- | :--- |
| `ctx.emit(name, payload)` | `ctx.on` / `ctx.on_with` / `ctx.on_signal` | 同步广播，无返回值 | 观测、日志、轨迹、状态同步 |
| `ctx.bail(name, payload)` | `ctx.on_bail` | 同步短路：首个返回 `Some(R)` 的监听者胜出 | 同步决策/查找 |
| `ctx.serial(name, payload).await` | `ctx.on_serial` / `ctx.on_serial_with` | 异步串行执行；首个返回 `Some(R)` 短路（全返回 `None` 则顺序跑完所有监听者） | 步前上下文注入、溢出恢复 |
| `ctx.parallel(name, payload).await` | `ctx.on_parallel` | 异步并发执行，聚合所有错误 | 并行刷盘、并行广播 |
| `ctx.waterfall(name, input, inner)` | `ctx.on_waterfall` / `ctx.on_waterfall_with` | 洋葱模型中间件：接收 `(input, next)`，可改写入参、拦截短路或改写返回值 | 工具三段管线、LLM 流/请求头拦截 |

`on_with` / `on_serial_with` / `on_waterfall_with` 可传入 `EventOptions { priority: i32, prepend: bool }` 控制顺序（**`priority` 数值越小越先执行**，默认 `0`）。

### 5.2 全仓核心扩展钩子速查表

| 事件常量（事件名） | 所在 Crate | 模式 | 入参 → 返回值 | 典型用途 |
| :--- | :--- | :--- | :--- | :--- |
| `EVENT_TOOLS_PRE_EXECUTE` (`"tools/pre-execute"`) | `mizar-tools` | `waterfall` | `ToolExecution` → `BoxFuture<'static, PreExecuteDecision>` | 审批拦截、写前读护栏、策略拒止 |
| `EVENT_TOOLS_EXECUTE` (`"tools/execute"`) | `mizar-tools` | `waterfall` | `ToolExecution` → `BoxFuture<'static, ToolResult>` | 包裹工具执行（计时、mock、重试、隔离） |
| `EVENT_TOOLS_POST_EXECUTE` (`"tools/post-execute"`) | `mizar-tools` | `waterfall` | `PostExecuteInput` → `BoxFuture<'static, ToolResult>` | 改写回执、追加 `additional_contexts` |
| `EVENT_TOOLS_RESULT` (`"tools/result"`) | `mizar-tools` | `emit` | `&ToolResultEvent` | 只读审计工具执行结果 |
| `EVENT_AGENT_PREPARE_TURN` (`"agent/prepare-turn"`) | `mizar-agent-loop` | `serial` | `AgentPrepareTurnEvent` → `Option<()>` | 回合开始前预处理用户输入（如 `IdleSeal` 闲置自动封段、`/<skill>` 展开） |
| `EVENT_AGENT_PRE_STEP` (`"agent/pre-step"`) | `mizar-agent-loop` | `serial` | `AgentPreStepEvent` → `Option<()>` | 每步发模型前注入上下文、去重清理、交接水位引导、`@` 提及展开 |
| `EVENT_AGENT_REQUEST` (`"agent/request"`) | `mizar-agent-loop` | `serial` | `AgentRequestEvent` → `Option<()>` | 请求发往模型前追加上下文。异步任务完成时通过信箱投递，详见[会话信箱](inbox-and-wakeup.md) |
| `EVENT_AGENT_POST_TOOLS` (`"agent/post-tools"`) | `mizar-agent-loop` | `serial` | `AgentPostToolsEvent` → `Option<()>` | 单步工具批次落盘后的原子收口（`mizar-handoff` 封段交接、`RepeatToolGuardPlugin` 步级空转检测与提醒） |
| `EVENT_AGENT_INBOX_INSERTED` / `CLAIMED` / `DISCARDED` (`"agent/inbox-*"`) | `mizar-agent-loop` | `emit` | 对应 `AgentInbox*Event` | 追踪会话信箱投递、写入上下文与撤回/取消（如 `mizar-jobs` 打断 `job.wait` 并按用户消息重置唤醒预算） |
| `EVENT_AGENT_CONTEXT_OVERFLOW` (`"agent/context-overflow"`) | `mizar-agent-loop` | `serial` | `AgentContextOverflowEvent` → `Option<bool>` | 捕获上下文溢出并尝试恢复（返回 `Some(true)` 触发本步重试） |
| `EVENT_SUBAGENT_CHANGED` / `EVENT_SCHEDULE_CHANGED` | `mizar-subagent` / `mizar-schedule` | `emit` | `String` | 父会话 ID。TUI 合并刷新信号，按当前会话读取任务快照。 |
| `EVENT_JOB_STARTED` / `EVENT_JOB_FINISHED` | `mizar-jobs` | `emit` | `JobEventPayload` | 发布和结算快照。结算时 `cause` 标识结束原因，`awaited` 表示仍有直调等待者，实际交付由工具结果写入会话确认。 |
| `EVENT_AGENT_TURN_START` / `TURN_INPUT` / `TURN_END` / `STEP_END` | `mizar-agent-loop` | `emit` | 对应 `*Event` | 起始事件含 `trigger`，用户输入触发标题生成，回合结束事件统一报告结果、用量、恢复状态与错误诊断 |
| `EVENT_HANDOFF_START` / `PROGRESS` / `END` (`"handoff/*"`) | `mizar-handoff` | `emit` | 对应 `Handoff*Event` | 监听上下文分段交接进度与结果（TUI 状态栏、Bridge `handoff.*`、`exec` NDJSON） |
| `EVENT_JOB_STARTED` / `FINISHED` (`"job/*"`) | `mizar-jobs` | `emit` | 对应 `Job*Event` | 监听会话后台任务启动与终态（Bridge `job.*`、宿主观测） |
| `EVENT_SESSION_UNLOADED` (`"session/unloaded"`) | `mizar-session` | `emit` | `&SessionUnloadedPayload` | 释放已卸载实例的内存状态。载荷含 `session_id` 和原 `session`，支持区分同 ID 重载的实例 |
| `EVENT_LLM_STREAM` (`"llm/stream"`) | `mizar-llm` | `waterfall` | `GenerateOptions` → `BoxChunkStream` | 拦截/包装模型流式请求与响应 |
| `EVENT_ROUTER_HEADERS` (`"llm-router/request-headers"`) | `mizar-llm-router` | `waterfall` | `RouterHeaderInput` → `RouterHeaderInput` | 动态追加或改写上游 HTTP 请求头（如签名、Trace Header） |

### 5.3 示例：工具前置安全拦截 + 会话卸载清理

```rust
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use cordis::{BoxError, BoxFuture, Cleanup, Context, EventOptions, Inject, Next, Plugin};
use mizar_session::{EVENT_SESSION_UNLOADED, SessionUnloadedPayload};
use mizar_tools::{EVENT_TOOLS_PRE_EXECUTE, PreExecuteDecision, ToolExecution};

#[derive(Default, Clone, Copy)]
pub struct BashRateLimitPlugin;

impl Plugin for BashRateLimitPlugin {
    type Config = usize; // 单会话允许的最大 bash 调用次数

    fn name(&self) -> Option<&str> {
        Some("bash-rate-limit")
    }

    fn inject(&self) -> Inject {
        Inject::from(["tools"])
    }

    fn apply(
        &self,
        ctx: Context,
        max_calls: Self::Config,
    ) -> BoxFuture<'static, Result<Option<Cleanup>, BoxError>> {
        Box::pin(async move {
            let counters: Arc<Mutex<HashMap<String, usize>>> = Arc::new(Mutex::new(HashMap::new()));

            // 1. 在 tools/pre-execute 瀑布流拦截 bash 调用
            let counters_exec = Arc::clone(&counters);
            ctx.on_waterfall_with(
                EVENT_TOOLS_PRE_EXECUTE,
                move |exec: ToolExecution,
                      next: Next<ToolExecution, BoxFuture<'static, PreExecuteDecision>>| {
                    let counters = Arc::clone(&counters_exec);
                    Box::pin(async move {
                        if exec.name == "bash"
                            && let Some(sid) = exec.session_id.as_deref()
                        {
                            let mut map = counters.lock().unwrap();
                            let count = map.entry(sid.to_string()).or_insert(0);
                            if *count >= max_calls {
                                return PreExecuteDecision::deny(format!(
                                    "当前会话 bash 调用次数已达上限（{max_calls}）"
                                ));
                            }
                            *count += 1;
                        }
                        next.call(exec).await
                    })
                },
                EventOptions {
                    priority: -10, // 早于默认优先级 (0) 的审批钩子执行
                    prepend: false,
                },
            )?;

            // 2. 监听 session/unloaded，及时回收该会话的内存计数
            let counters_clean = Arc::clone(&counters);
            ctx.on(EVENT_SESSION_UNLOADED, move |ev: &SessionUnloadedPayload| {
                counters_clean.lock().unwrap().remove(&ev.session_id);
            })?;

            Ok(None)
        })
    }
}
```

> 源码参考：`crates/mizar-client/src/approval.rs`（`ApprovalGatePlugin`）、`crates/mizar-trajectory/src/guard.rs`（`RepeatToolGuardPlugin`）、`crates/mizar-client/src/mentions.rs`（`FileMentionsPlugin`）。

---

## 六、全仓内置服务与 `*ContextExt` 速查表

在插件中读取已声明的依赖服务时，**优先使用对应 crate 提供的 `<Name>ContextExt` 扩展方法**（底层走 `ctx.service::<T>(name)`，附带 `MissingInject` / `InactiveService` 校验）：

| 服务名（`inject` 字符串） | Rust 服务类型 | 所在 Crate | 扩展 Trait / 方法 | 级别 |
| :--- | :--- | :--- | :--- | :--- |
| `"llm"` | `LlmRuntime` | `mizar-llm` | `LlmContextExt::llm()` | 核心（受保护） |
| `"sessions"` | `SessionStore` | `mizar-session` | `SessionContextExt::sessions()` | 核心（受保护） |
| `"tools"` | `ToolRuntime` | `mizar-tools` | `ToolsContextExt::tools()` | 核心（受保护） |
| `"systemPrompt"` | `SystemPrompt` | `mizar-system-prompt` | `SystemPromptContextExt::system_prompt()` | 核心（受保护） |
| `"agentLoop"` | `AgentLoop` | `mizar-agent-loop` | `AgentLoopContextExt::agent_loop()` | 核心（受保护） |
| `"spinePlugins"` | `SpinePlugins` | `mizar-agent-spine` | `SpinePluginsContextExt::spine_plugins()` | 核心（受保护） |
| `"sessionPersistence"` | `SessionPersistenceHandle` | `mizar-session` | `SessionPersistenceContextExt::session_persistence()` | 可选（持久化） |
| `"llmRouter"` | `LlmRouter` | `mizar-llm-router` | `LlmRouterContextExt::llm_router()` | 路由插件 |
| `"handoff"` | `HandoffRuntime` | `mizar-handoff` | `HandoffContextExt::handoff()` | 可选模块 |
| `"jobs"` | `JobsRuntime` | `mizar-jobs` | `JobsContextExt::jobs()` | 可选模块 |
| `"mcp"` | `McpManager` | `mizar-mcp` | `McpContextExt::mcp()` | 可选模块 |
| `"skills"` | `SkillRegistry` | `mizar-skills` | `SkillsContextExt::skills()` | 可选模块 |
| `"agentInstructions"` | `AgentInstructions` | `mizar-instructions` | `InstructionsContextExt::agent_instructions()` | 可选模块 |
| `"modelPrompts"` | `ModelPrompts` | `mizar-model-prompts` | `ModelPromptsContextExt::model_prompts()` | 可选模块 |
| `"sessionTitle"` | `SessionTitleRuntime` | `mizar-session-title` | `SessionTitleContextExt::session_title()` | 可选模块 |
| `"trajectory"` | `TrajectoryRuntime` | `mizar-trajectory` | `TrajectoryContextExt::trajectory()` | 可选模块 |

**强依赖 vs 可选依赖的区分**：
- **强依赖**：写进 `fn inject(&self)`，然后在 `apply()` 里调 `ctx.tools()?`（底层 `ctx.service`）。
- **可选依赖**：不要写进顶层 `inject()`；
  - 若只需在事件回调里顺手读一次，用 `ctx.get::<T>("serviceName")`（返回 `Option<Arc<T>>`，不校验 `inject`）；
  - 若希望该可选服务未来热挂载时自动补挂一段逻辑（例如向 `SystemPrompt` 注册段落），用 `ctx.try_inject(["systemPrompt"], |c| async move { ... })`。

---

## 七、装配、挂载与热重载

### 7.1 场景 A：嵌入自建 Rust 宿主（推荐外部项目使用）

在自有应用中复用 `AgentSpinePlugin`，并在独立子作用域中挂载你的自定义插件：

```rust
use std::path::PathBuf;
use cordis::Context;
use mizar_agent_spine::{AgentSpineConfig, AgentSpinePlugin};

async fn boot_custom_host(workspace: PathBuf) -> Result<(), Box<dyn std::error::Error>> {
    let ctx = Context::new();

    // 1. 装配核心 Spine（AgentSpineConfig::new 不预装编码工具，保持最小表面）
    let spine_cfg = AgentSpineConfig::new(workspace.clone());
    ctx.try_plugin(AgentSpinePlugin, spine_cfg)?;
    ctx.wait_services_ready(&["llm", "sessions", "tools", "systemPrompt", "agentLoop"])
        .await?;

    // 2. 为自定义插件建立专属子作用域，便于统一热卸载
    let scope = ctx.try_scope("custom-extensions")?;
    let plugin_fiber = scope.ctx().try_plugin(
        ProjectStatsPlugin,
        ProjectStatsConfig {
            default_workspace: workspace,
            max_files: 5_000,
        },
    )?;
    plugin_fiber.wait_settled().await?;

    // 3. 运行期热更新配置（会先 validate，再卸载旧效应并按新配置重跑 apply）
    plugin_fiber
        .update(ProjectStatsConfig {
            default_workspace: PathBuf::from("."),
            max_files: 20_000,
        })
        .await?;

    // 4. 优雅退出：整个子作用域的插件、工具、钩子按 LIFO 完整撤销
    scope.dispose().await;
    Ok(())
}
```

**多租户 / 沙箱服务隔离**：如果同一进程内需要为不同连接或租户挂载彼此隔离的 `"tools"` 或 `"sessions"` 实例，使用 `ctx.isolate("tools", "tenant-a")` 派生独立 Realm 子上下文（`provide` / `get` / `inject` 均仅在同 Realm 内匹配）。

### 7.2 场景 B：将新插件合入 Mizar 工作区

如果要作为 Mizar 内置插件合入本仓库，请按以下清单操作：

1. **新建 Crate**：在 `crates/mizar-<name>/` 下创建包（根 `Cargo.toml` 已用 `members = ["crates/*"]` 自动收录）。
2. **统一 Workspace 依赖与 Lints**：
   - 新增第三方库统一加入根 `Cargo.toml` 的 `[workspace.dependencies]`；
   - 把新 crate 自身也加入根 `[workspace.dependencies]`（`mizar-<name> = { path = "crates/mizar-<name>" }`）；
   - 子 crate 的 `Cargo.toml` 遵循统一模板：
     ```toml
     [package]
     name = "mizar-my-plugin"
     version.workspace = true
     edition.workspace = true
     license.workspace = true

     [dependencies]
     cordis = { workspace = true }
     mizar-tools = { workspace = true }
     serde = { workspace = true }
     serde_json = { workspace = true }
     thiserror = { workspace = true }

     [lints]
     workspace = true
     ```
3. **接入 `mizar-agent-spine`（如需支持 `disabledPlugins` 与 TUI `/settings` 热启停）**：
   - 在 `crates/mizar-agent-spine/Cargo.toml` 中挂在合适的可选 Cargo feature 下（保证 `--no-default-features` 仍可编译）；
   - 在 `crates/mizar-agent-spine/src/plugins.rs` 中将新模块加入 `KNOWN_OPTIONAL_IDS`、`ModuleSpec` 及其 `meta()` / 挂载分支；
   - 在 `crates/mizar-agent-spine/src/lib.rs` 的 `AgentSpineConfig` 与 `AgentSpinePlugin::apply` 中透传配置。
4. **同步更新架构清单**：在 [docs/plugins.md](plugins.md) 登记新 crate 的服务名、`inject` 与依赖关系。

---

## 八、实战 3：替换内置插件——以替换上下文分段交接（`mizar-handoff`）为例

Cordis 的核心价值之一是**可插拔替换**：只要摸清原组件的**事件契约**与**服务契约**，就可以把内置插件整块换掉，而不用改动 `mizar-agent-loop` 或 `mizar-session` 主干。下面以**替换内置上下文分段交接引擎（`mizar-handoff`）**为例，给出耦合边界盘点、最小可编译插件骨架与两种装配方式。

### 8.1 先盘点内置 `mizar-handoff` 的耦合边界

查看 `crates/mizar-handoff/src/service.rs` 与全仓调用方，可以把它与系统的连接拆成三层：

| 耦合层 | 具体契约 | 消费方 | 替换要求 |
| :--- | :--- | :--- | :--- |
| **主循环事件契约（完全解耦）** | `EVENT_AGENT_PREPARE_TURN`（`serial`, `priority: -50`，用于 0-LLM 闲置封段 `IdleSeal`）、`EVENT_AGENT_PRE_STEP`（`serial`, `priority: -20`，去重清理与水位引导）、`EVENT_AGENT_POST_TOOLS`（`serial`，工具批次结束后原子提交交接）、`EVENT_AGENT_CONTEXT_OVERFLOW`（`serial -> Option<bool>`，溢出恢复）与 `Session::handoff_at(...)` | `mizar-agent-loop`、`mizar-session` | **按需实现**；主循环不直接依赖 `mizar-handoff` 类型 |
| **工具与守卫契约（可选复用）** | `handoff` 常驻工具、`tools/pre-execute` / `tools/post-execute` 写前读守卫（拦截图面外/封存后 `>50` 行整文件 `write`）与 `EVENT_SESSION_UNLOADED` 清理 | `mizar-tools`、`mizar-session` | 若希望保留封存后防误写保护，需在自研插件中自行挂回守卫 |
| **可观测事件契约（可选对齐）** | `EVENT_HANDOFF_START` / `EVENT_HANDOFF_PROGRESS` / `EVENT_HANDOFF_END` | `mizar-tui`（状态栏、`exec --json`）、`mizar-bridge`（`handoff.*`）、`mizar-acp`（`compaction_update`） | 复用这组事件即可保留宿主进度展示与事件流输出 |
| **强类型服务契约（`"handoff"`）** | `ctx.service::<HandoffRuntime>("handoff")` | `mizar-tui`（`/compact`、`/settings`）、`mizar-bridge`（`session.compact`、`session.context_pressure`、`handoff.set_config`）、`mizar-acp`（`/compact`） | **按具体 Rust 类型查找**；外部新结构体若注册为 `"handoff"`，旧调用方 downcast 会失败 |

由此衍生出**两种替换路线**：

1. **路线 A：旁路事件替换（零侵入，适合自有宿主 / 策略实验）**
   - 启动时关闭内置 `handoff`（`AgentSpineConfig.handoff = None` 或 `disabledPlugins: ["handoff"]`，或在运行期调 `ctx.spine_plugins()?.set_enabled("handoff", false).await?`）；
   - 挂载你自己的 `CustomHandoffService::plugin()`（服务名设为 `"customHandoff"`，不与 `HandoffRuntime` 抢 `"handoff"` 类型槽），通过 `agent/prepare-turn`、`agent/pre-step`、`agent/post-tools`、`agent/context-overflow` 与 `Session::handoff_at` 接管自动分段与溢出恢复；
   - 如宿主需要手动触发交接，直接调你自研服务的入口方法。
2. **路线 B：工作区原地替换（需要完整兼容 Mizar TUI `/compact`、ACP `/compact` 与 `mizar bridge` RPC）**
   - 保留 `mizar-handoff` 的 `HandoffRuntime` 公开方法签名不变，在其内部调整预算公式、水位策略或摘要生成实现（参考 `crates/mizar-handoff/src/{budget,pruning,digest,service}.rs`）。

### 8.2 路线 A 最小可编译骨架：`CustomHandoffService`

下面给出路线 A 的核心骨架，直接对接 Mizar 真实的 `cordis::Service`、`mizar-agent-loop`、`mizar-session` 与 `mizar-handoff` 公开事件/类型：

```rust
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use cordis::{BoxFuture, Context, CordisError, EventOptions, Inject, Service};
use mizar_agent_loop::{
    AgentContextOverflowEvent, AgentPreStepEvent, EVENT_AGENT_CONTEXT_OVERFLOW,
    EVENT_AGENT_PRE_STEP,
};
use mizar_handoff::{
    EVENT_HANDOFF_END, EVENT_HANDOFF_START, HandoffEndEvent, HandoffOutcome, HandoffStartEvent,
    HandoffTrigger, build_emergency_handoff_payload, build_handoff_digest,
    collect_active_turn_pinned_inputs, estimate_session_context_tokens,
};
use mizar_session::{
    EVENT_SESSION_UNLOADED, HandoffDigest, HandoffKind, SegmentMeta, Session,
    SessionUnloadedPayload,
};

#[derive(Debug, Clone)]
pub struct CustomHandoffConfig {
    /// 超过该估算 token 阈值时自动在步前原地封存旧历史。
    pub seal_threshold_tokens: u64,
    /// 供状态事件展示的上下文窗口大小。
    pub context_window: u64,
}

impl Default for CustomHandoffConfig {
    fn default() -> Self {
        Self {
            seal_threshold_tokens: 96_000,
            context_window: 128_000,
        }
    }
}

pub struct CustomHandoffService {
    cfg: CustomHandoffConfig,
    /// 记录各会话最近一次自动封存的边界序号，卸载时随 session/unloaded 回收。
    last_sealed_seq: Arc<Mutex<HashMap<String, u64>>>,
}

impl Service for CustomHandoffService {
    type Config = CustomHandoffConfig;

    const NAME: &'static str = "customHandoff";

    fn inject() -> Inject {
        Inject::from(["sessions"])
    }

    fn create(_ctx: Context, cfg: Self::Config) -> Result<Arc<Self>, CordisError> {
        Ok(Arc::new(Self {
            cfg,
            last_sealed_seq: Arc::new(Mutex::new(HashMap::new())),
        }))
    }

    fn init(self: Arc<Self>, ctx: Context) -> BoxFuture<'static, Result<(), CordisError>> {
        Box::pin(async move {
            // 1. 监听会话卸载，防止长驻进程按 session_id 泄漏状态
            let tracker = Arc::clone(&self.last_sealed_seq);
            ctx.on(EVENT_SESSION_UNLOADED, move |ev: &SessionUnloadedPayload| {
                tracker.lock().unwrap().remove(&ev.session_id);
            })?;

            // 2. 步前检查上下文估算水位，超阈值时执行 0-LLM 原地封段并广播标准 handoff 事件
            let svc = Arc::clone(&self);
            let pre_ctx = ctx.clone();
            ctx.on_serial_with::<AgentPreStepEvent, (), _, _>(
                EVENT_AGENT_PRE_STEP,
                move |ev: AgentPreStepEvent| {
                    let svc = Arc::clone(&svc);
                    let pre_ctx = pre_ctx.clone();
                    async move {
                        let tokens = estimate_session_context_tokens(&ev.session, "", 0);
                        if tokens >= svc.cfg.seal_threshold_tokens {
                            svc.seal_emergency(
                                &pre_ctx,
                                &ev.session,
                                HandoffTrigger::AutoForced,
                                tokens,
                                "threshold-reached",
                            );
                        }
                        None
                    }
                },
                EventOptions {
                    priority: -20,
                    ..Default::default()
                },
            )?;

            // 3. 物理上下文溢出时立即 0-LLM 封存并返回 Some(true) 触发主循环重试
            let svc_ov = Arc::clone(&self);
            let ov_ctx = ctx.clone();
            ctx.on_serial::<AgentContextOverflowEvent, bool, _, _>(
                EVENT_AGENT_CONTEXT_OVERFLOW,
                move |ev: AgentContextOverflowEvent| {
                    let svc = Arc::clone(&svc_ov);
                    let ov_ctx = ov_ctx.clone();
                    async move {
                        let tokens = estimate_session_context_tokens(&ev.session, "", 0);
                        let sealed = svc.seal_emergency(
                            &ov_ctx,
                            &ev.session,
                            HandoffTrigger::Overflow,
                            tokens,
                            "context-overflow",
                        );
                        Some(sealed)
                    }
                },
            )?;

            Ok(())
        })
    }
}

impl CustomHandoffService {
    fn seal_emergency(
        &self,
        ctx: &Context,
        session: &Arc<Session>,
        trigger: HandoffTrigger,
        tokens_before: u64,
        reason: &str,
    ) -> bool {
        let visible = session.visible_entries();
        let (Some(first), Some(last)) = (visible.first(), visible.last()) else {
            return false;
        };
        let seg_id = session.next_segment_id();
        let pinned = collect_active_turn_pinned_inputs(&visible);
        let digest = build_handoff_digest(&HandoffDigest::default(), &visible, pinned);
        let (title, tags, summary, next_step) =
            build_emergency_handoff_payload(&seg_id, &visible, &digest, reason);
        let meta = SegmentMeta {
            id: seg_id.clone(),
            kind: HandoffKind::Emergency,
            title: title.clone(),
            tags: tags.clone(),
            seq_start: first.seq,
            seq_end: last.seq,
        };
        let first_kept_seq = last.seq.saturating_add(1);

        let _ = ctx.emit(
            EVENT_HANDOFF_START,
            &HandoffStartEvent {
                session_id: session.id.clone(),
                trigger,
                tokens_before,
                context_window: self.cfg.context_window,
            },
        );
        let seq = session.handoff_at(
            meta,
            summary,
            next_step,
            first_kept_seq,
            Some(tokens_before),
            None,
            digest,
        );
        let tokens_after = estimate_session_context_tokens(session, "", 0);
        self.last_sealed_seq
            .lock()
            .unwrap()
            .insert(session.id.clone(), seq);
        let _ = ctx.emit(
            EVENT_HANDOFF_END,
            &HandoffEndEvent {
                session_id: session.id.clone(),
                trigger,
                outcome: HandoffOutcome::Sealed,
                segment_id: Some(seg_id),
                title: Some(title),
                tags,
                tokens_before,
                tokens_after,
                first_kept_seq: Some(first_kept_seq),
                summary_preview: None,
                skipped_reason: None,
            },
        );
        true
    }
}
```

> 完整的双阶段交接实现（含 `handoff` 工具声明、`agent/prepare-turn` 的 0-LLM 闲置封段 `IdleSeal`、`agent/post-tools` 原子提交、cache-aware 去重清理以及 `write` 写前读守卫）可直接参考 `crates/mizar-handoff/src/service.rs`。

### 8.3 两种挂载与切换方式

#### 方式 1：启动期关闭内置 `handoff` 并挂载自研服务

```rust
use std::path::PathBuf;
use cordis::Context;
use mizar_agent_spine::{AgentSpineConfig, AgentSpinePlugin};

async fn boot_with_custom_handoff(workspace: PathBuf) -> Result<(), Box<dyn std::error::Error>> {
    let ctx = Context::new();

    // 1. 显式关闭内置 mizar-handoff，防止两套引擎同时监听 agent/pre-step 与 agent/context-overflow
    let mut spine_cfg = AgentSpineConfig::new(workspace);
    #[cfg(feature = "handoff")]
    {
        spine_cfg.handoff = None;
    }
    ctx.try_plugin(AgentSpinePlugin, spine_cfg)?;
    ctx.wait_services_ready(&["llm", "sessions", "tools", "systemPrompt", "agentLoop"])
        .await?;

    // 2. 在独立作用域挂载自定义交接插件
    let scope = ctx.try_scope("custom-handoff")?;
    let fiber = scope
        .ctx()
        .try_plugin(CustomHandoffService::plugin(), CustomHandoffConfig::default())?;
    fiber.wait_settled().await?;

    Ok(())
}
```

#### 方式 2：运行期热替换（不停机切换）

利用 Cordis 的两拍卸载屏障（`L-Unload`）和 `SpinePlugins` 控制器，可以在进程运行中途热切上下文引擎：

```rust
use mizar_agent_spine::SpinePluginsContextExt;

// 先热卸载内置 mizar-handoff（自动撤销其 prepare-turn / pre-step / post-tools / overflow / write-guard 钩子与 handoff 工具）
ctx.spine_plugins()?.set_enabled("handoff", false).await?;

// 再挂载新的 CustomHandoffService
let fiber = ctx.try_plugin(CustomHandoffService::plugin(), CustomHandoffConfig::default())?;
fiber.wait_settled().await?;
```

> **替换 `handoff` 时的两个注意点**
> 1. **绝不要让两套交接插件同时处于 `Active` 状态**：二者都会监听 `agent/pre-step` 和 `agent/context-overflow`，同时开启会导致重复封段或状态冲突。
> 2. **注意顺带卸载的附属守卫**：内置 `mizar-handoff` 同时在 `tools/pre-execute` / `tools/post-execute` 挂载了「未读或封存后 `>50` 行整文件 `write` 写前读守卫」。关闭内置 `handoff` 后该守卫会一并下线；若新策略仍需该保护，请在插件 `init()` 中按第 5 节的 `tools/pre-execute` 瀑布流自行挂回。

---

## 九、常见坑点与上线前自检清单

### 高频踩坑点

1. **漏写 `inject()` 导致工具静默消失**
   - 在 `apply()` 里调用 `ctx.tools()?` 却没在 `inject()` 声明 `"tools"` 时，框架**不会 panic**，而是返回 `CordisError::MissingInject` 并将该 Fiber 置为 `Failed`。务必在开发期调用 `fiber.wait_settled().await?` 或观察日志，不要吞掉挂载状态。
2. **把短寿命效应登记到根 `Context`**
   - 嵌套回调里如果捕获了 `root_ctx` 而不是当前 Fiber 的 `ctx`（或 `try_scope` 的子 `ctx`），插件卸载时这些监听/工具不会随 Fiber 回收。
3. **自定义注册表按裸名删除破坏可交换性**
   - 如果你的 Service 内部维护类似 `HashMap<String, Handler>` 的注册表并支持热重载，每次注册请发放递增的唯一 `reg_id`，`Cleanup` 卸载时**只删除匹配该 `reg_id` 的条目**，避免旧 Fiber 延迟卸载误删新 Fiber 的同名注册（见 `docs/cordis-paradigm.md` §2.3）。
4. **忘记监听 `session/unloaded`**
   - 在长驻进程（如 TUI 切换会话、`mizar bridge` 多会话宿主）中，任何按 `session_id` 缓存状态的 `HashMap` 都必须监听 `EVENT_SESSION_UNLOADED` 清理对应条目。
5. **破坏编译隔离红线**
   - 五大纯核心 crate（`mizar-client-core`、`mizar-tui-ui`、`mizar-trajectory-core`、`mizar-image`、`mizar-llm-types`）**严禁引入** `tokio` / `cordis` / `reqwest` / `rquickjs`；
   - `mizar-client`、`mizar-client-core`、`mizar-bridge` 与 `mizar-acp` **严禁引入** `ratatui` / `termina` / `mizar-tui-ui`。

### 仓库工程规范与验证门禁

合入本仓库前，请逐项确认：

- **模块与插件边界**：跨 crate 仅依赖公开契约，不得暴露内部实现、绕过 `Context` 跨插件直连，或让核心层反向依赖可选插件；插件间运行时协作统一通过 Cordis 服务注入（`inject` / `try_inject`）与事件完成。
- **模块文件结构**：禁止使用 `mod.rs`，统一采用 `foo.rs` + `foo/bar.rs`。
- **错误处理**：公共错误统一用 `thiserror` 与 `cordis::BoxError`，不引入 `anyhow`；面向模型的工具错误优先构造 `ErrorDiagnostic` 以保留 `traceId`。
- **严禁编写 Rust 测试代码**：本仓库不建 `tests/`、不写 `#[cfg(test)]`、不加 `[dev-dependencies]`；行为验收通过在 [docs/stories.md](stories.md) 中增补用户故事并由真实终端/二进制黑盒实测完成。
- **必须全部通过静态门禁**（`clippy` 任何 warning 即失败）：

```sh
python3 scripts/lint-arch.py
cargo check --locked -p mizar-agent-spine --no-default-features --all-targets
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
```
