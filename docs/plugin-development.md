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
| `EVENT_TOOLS_POST_EXECUTE` (`"tools/post-execute"`) | `mizar-tools` | `waterfall` | `PostExecuteInput` → `BoxFuture<'static, ToolResult>` | 改写回执、追加 `additional_contexts`、重复调用拦截 |
| `EVENT_TOOLS_RESULT` (`"tools/result"`) | `mizar-tools` | `emit` | `&ToolResultEvent` | 只读审计工具执行结果 |
| `EVENT_AGENT_PREPARE_TURN` (`"agent/prepare-turn"`) | `mizar-agent-loop` | `serial` | `AgentPrepareTurnEvent` → `Option<()>` | 回合开始前预处理用户输入（如 `/<skill>` 展开） |
| `EVENT_AGENT_PRE_STEP` (`"agent/pre-step"`) | `mizar-agent-loop` | `serial` | `AgentPreStepEvent` → `Option<()>` | 每步发模型前注入上下文、剪枝、压缩、`@` 提及展开 |
| `EVENT_AGENT_CONTEXT_OVERFLOW` (`"agent/context-overflow"`) | `mizar-agent-loop` | `serial` | `AgentContextOverflowEvent` → `Option<bool>` | 捕获上下文溢出并尝试恢复（返回 `Some(true)` 触发本步重试） |
| `EVENT_AGENT_TURN_INPUT` / `TURN_END` / `STEP_END` | `mizar-agent-loop` | `emit` | 对应 `*Event` | 异步生成标题、轨迹采集、统计埋点 |
| `EVENT_SESSION_UNLOADED` (`"session/unloaded"`) | `mizar-session` | `emit` | `&SessionUnloadedPayload` | **释放按 `session_id` 持有的内存状态，防止长期驻留进程泄漏** |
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
| `"compaction"` | `CompactionRuntime` | `mizar-compaction` | `CompactionContextExt::compaction()` | 可选模块 |
| `"mcp"` | `McpManager` | `mizar-mcp` | `McpContextExt::mcp()` | 可选模块 |
| `"skills"` | `SkillRegistry` | `mizar-skills` | `SkillsContextExt::skills()` | 可选模块 |
| `"agentInstructions"` | `AgentInstructions` | `mizar-instructions` | `InstructionsContextExt::agent_instructions()` | 可选模块 |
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

## 八、实战 3：替换内置插件——以把上下文压缩替换为 `pi` 原生策略为例

Cordis 的核心价值之一是**可插拔替换**：只要摸清原组件的**事件契约**与**服务契约**，就可以把内置插件整块换掉，而不用改动 `mizar-agent-loop` 或 `mizar-session` 主干。下面以**替换上下文压缩引擎（`mizar-compaction`）并实现 `pi` 原生压缩策略**为例，给出完整的替换路径与参考实现。

### 8.1 先盘点内置 `mizar-compaction` 的耦合边界

查看 `crates/mizar-compaction/src/service.rs` 与全仓调用方，可以把它与系统的连接拆成三层：

| 耦合层 | 具体契约 | 消费方 | 替换要求 |
| :--- | :--- | :--- | :--- |
| **主循环事件契约（完全解耦）** | `EVENT_AGENT_PRE_STEP`（`serial`, `priority: -20`）、`EVENT_AGENT_CONTEXT_OVERFLOW`（`serial -> Option<bool>`）、`Session::compact_at(...)` | `mizar-agent-loop`、`mizar-session` | **必须实现**；主循环不直接依赖 `mizar-compaction` 类型 |
| **可观测事件契约（可选对齐）** | `EVENT_COMPACTION_START` / `EVENT_COMPACTION_PROGRESS` / `EVENT_COMPACTION_END` | `mizar-tui`（`exec --json` / 进度条）、`mizar-bridge`（`compaction.end`） | 建议复用这组事件，即可保留进度展示与 NDJSON 输出 |
| **强类型服务契约（`"compaction"`）** | `ctx.service::<CompactionRuntime>("compaction")` | `mizar-tui`（`/compact`、`/settings`）、`mizar-bridge`（`session.compact`、`compaction.set_config`） | **按具体 Rust 类型查找**；外部新结构体若注册为 `"compaction"`，旧调用方 downcast 会失败 |

由此衍生出**两种替换路线**：

1. **路线 A：旁路事件替换（零侵入，适合自有宿主 / 策略实验）**
   - 启动时关闭内置 `compaction`（`AgentSpineConfig.compaction = None` 或 `disabledPlugins: ["compaction"]`，或在运行期调 `ctx.spine_plugins()?.set_enabled("compaction", false).await?`）；
   - 挂载你自己的 `PiCompactionService::plugin()`（服务名设为 `"piCompaction"`，不与 `CompactionRuntime` 抢 `"compaction"` 类型槽），通过 `agent/pre-step`、`agent/context-overflow` 与 `Session::compact_at` 完整接管自动压缩与溢出恢复；
   - 如宿主需要手动 `/compact`，直接调 `ctx.pi_compaction()?.compact_now(...)`。
2. **路线 B：工作区原地替换（需要完整兼容 Mizar TUI `/compact`、`/settings` 与 `mizar bridge` RPC）**
   - 保留 `mizar-compaction` 的 `CompactionRuntime` 公开方法签名不变，在其内部将预算计算、切点选择与摘要生成切换为 `pi` 策略（或在 `CompactionConfig` 中增加策略枚举并在 `mizar-compaction` 内分派）。

### 8.2 Mizar 内置策略 vs `pi` 原生策略核心差异

在动手写代码前，先对齐 `pi` 原生上下文压缩引擎（`packages/coding-agent/src/core/compaction/compaction.ts`）的六个关键设计：

| 维度 | Mizar 内置（`mizar-compaction`） | `pi` 原生压缩策略 |
| :--- | :--- | :--- |
| **触发公式** | 先做 cache-aware 尾部剪枝，再按 `usable * 0.80` 触发 | **`contextTokens > contextWindow - reserveTokens`**（默认 `reserveTokens = 16_384`），无前置 tool-result 剪枝 |
| **Token 估算** | 按系统提示词 + 工具 + 可见条目综合估算 | 优先取**最近一条有效 `assistant.usage`**（忽略早于最新 `compaction` 的样本与全零样本）+ 其后尾部消息的 `ceil(chars / 4)`（单张图片按 `4800` chars = `1200` tokens） |
| **保留边界（`findCutPoint`）** | 按 `keep_recent_tokens` 切分并对齐工具对 | 从最新可见条目倒序累加至 **`>= keepRecentTokens`（默认 `20_000`）**；有效切点为 `User` / `Assistant` / `BashExecution` / `ContextNotice`，**严禁切在 `ToolResult` 上** |
| **Split Turn（腰斩回合）** | 钉住当前 turn 原始用户输入进 `<mizar-digest>` | 若单轮用户回合本身超过 `keepRecentTokens`、切点落在 `Assistant` 上，将前文拆成**历史摘要 + 回合前缀摘要**两次生成并拼接 |
| **摘要提示词与缓存** | 优先尾置指令复用主对话 KV Cache，失败回退纯净转写 | 独立序列化为 `<conversation>` 纯文本（跳过思考块、工具结果截断至 `2000` 字符），使用 **6 段式英文模板 + `<previous-summary>` 增量更新**，显式关闭提示词缓存（`CacheRetention::None`），拒绝工具调用 |
| **文件追踪** | `<mizar-digest>`（修改文件 + 执行命令 + 钉住输入） | 代码提取累计 `<read-files>`（只读未改）与 `<modified-files>`（`write`/`edit`）附在摘要末尾 |

### 8.3 完整示例：基于 `pi` 原生策略的替换插件（`PiCompactionService`）

下面给出路线 A 的完整插件实现，直接对接 Mizar 真实的 `cordis::Service`、`mizar-session`、`mizar-llm` 与 `mizar-agent-loop` API：

```rust
use std::collections::{BTreeSet, HashSet};
use std::sync::{Arc, Mutex};

use cordis::{BoxFuture, Context, CordisError, EventOptions, Inject, Service};
use futures::StreamExt;
use mizar_agent_loop::{
    AgentContextOverflowEvent, AgentPreStepEvent, EVENT_AGENT_CONTEXT_OVERFLOW,
    EVENT_AGENT_PRE_STEP,
};
use mizar_compaction::{
    CompactionEndEvent, CompactionOutcome, CompactionStartEvent, CompactionTrigger,
    EVENT_COMPACTION_END, EVENT_COMPACTION_START,
};
use mizar_llm::{
    BlockAssembler, CacheRetention, ContentBlock, FinishReason, GenerateOptions, LlmContextExt,
    LlmError, Message, ReasoningEffort, TokenUsage,
};
use mizar_session::{
    CompactionDigest, EVENT_SESSION_UNLOADED, Session, SessionEntry, SessionEvent,
    SessionUnloadedPayload,
};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

const ESTIMATED_IMAGE_CHARS: usize = 4_800; // pi: 1200 tokens/image
const TOOL_RESULT_MAX_CHARS: usize = 2_000; // pi: TOOL_RESULT_MAX_CHARS

const PI_SYSTEM_PROMPT: &str = "\
You are a context summarization assistant. Your task is to read a conversation between a user and an AI coding assistant, \
then produce a structured summary following the exact format specified. \
Do NOT continue the conversation. Do NOT respond to any questions in the conversation. ONLY output the structured summary.";

const PI_SUMMARIZATION_PROMPT: &str = "\
The messages above are a conversation to summarize. Create a structured context checkpoint summary that another LLM will use to continue the work.

Use this EXACT format:

## Goal
[What is the user trying to accomplish?]

## Constraints & Preferences
- [Constraints, preferences, or requirements mentioned by user, or \"(none)\"]

## Progress
### Done
- [x] [Completed tasks/changes]

### In Progress
- [ ] [Current work]

### Blocked
- [Issues preventing progress, if any]

## Key Decisions
- **[Decision]**: [Brief rationale]

## Next Steps
1. [Ordered list of what should happen next]

## Critical Context
- [Exact file paths, function names, error messages, or \"(none)\"]";

const PI_UPDATE_PROMPT: &str = "\
The messages above are NEW conversation messages to incorporate into the existing summary provided in <previous-summary> tags.
Update the existing structured summary: PRESERVE existing facts, ADD new progress/decisions/context, move completed items from In Progress to Done, and keep exact file paths/function names/errors.
Use the same 6 sections: Goal, Constraints & Preferences, Progress (Done/In Progress/Blocked), Key Decisions, Next Steps, Critical Context.";

const PI_TURN_PREFIX_PROMPT: &str = "\
The messages above are earlier context from an ongoing conversation. Later messages are stored separately and do not need to be reconstructed.

Create a concise checkpoint of the user's request and progress shown above:

## Original Request
[What did the user ask for?]

## Progress So Far
- [Key decisions and work completed in these messages]

## Context Needed to Continue
- [Information from these messages needed to understand the later work]";

#[derive(Debug, Clone)]
pub struct PiCompactionConfig {
    pub enabled: bool,
    /// pi 默认保留 16384 tokens 余量：当 contextTokens > contextWindow - reserveTokens 时触发
    pub reserve_tokens: u64,
    /// pi 默认保留最近 20000 tokens 原始上下文
    pub keep_recent_tokens: u64,
    pub default_context_window: u64,
}

impl Default for PiCompactionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            reserve_tokens: 16_384,
            keep_recent_tokens: 20_000,
            default_context_window: 128_000,
        }
    }
}

pub struct PiCompactionService {
    ctx: Context,
    config: PiCompactionConfig,
    /// 防止同一会话并发重入压缩
    in_flight: Mutex<HashSet<String>>,
}

impl PiCompactionService {
    /// 可供宿主手动触发（例如自定义 `/compact [focus]`）
    pub async fn compact_session(
        self: &Arc<Self>,
        session: &Arc<Session>,
        provider: Option<&str>,
        model: Option<&str>,
        trigger: CompactionTrigger,
        custom_instructions: Option<&str>,
        cancel: CancellationToken,
    ) -> Result<bool, LlmError> {
        if !self.config.enabled {
            return Ok(false);
        }
        {
            let mut guard = self.in_flight.lock().unwrap();
            if !guard.insert(session.id.clone()) {
                return Ok(false);
            }
        }
        let result = self
            .run_pi_compaction(
                session,
                provider,
                model,
                trigger,
                custom_instructions,
                cancel,
            )
            .await;
        self.in_flight.lock().unwrap().remove(&session.id);
        result
    }

    async fn run_pi_compaction(
        &self,
        session: &Arc<Session>,
        provider: Option<&str>,
        model: Option<&str>,
        trigger: CompactionTrigger,
        custom_instructions: Option<&str>,
        cancel: CancellationToken,
    ) -> Result<bool, LlmError> {
        let llm = self.ctx.llm().map_err(|e| LlmError::invalid_request(e.to_string()))?;
        let context_window = llm
            .model_route(provider, model)
            .and_then(|r| r.model)
            .and_then(|m| m.context_window)
            .unwrap_or(self.config.default_context_window);

        let (entries, previous_summary, tokens_before) = session.with_visible_entries(|vis| {
            let owned: Vec<SessionEntry> = vis.iter().map(|e| (*e).clone()).collect();
            let prev = owned.iter().rev().find_map(|e| match &e.event {
                SessionEvent::Compaction { summary, .. } => Some(summary.clone()),
                _ => None,
            });
            let est = estimate_pi_context_tokens(&owned);
            (owned, prev, est)
        });

        // 自动触发严格遵循 pi 公式：contextTokens > contextWindow - reserveTokens
        if trigger == CompactionTrigger::AutoThreshold
            && tokens_before <= context_window.saturating_sub(self.config.reserve_tokens)
        {
            return Ok(false);
        }

        // 溢出恢复时将保留目标降为 0，最大化腾出窗口
        let keep_target = if trigger == CompactionTrigger::Overflow {
            0
        } else {
            self.config.keep_recent_tokens
        };

        let Some(plan) = find_pi_cut_point(&entries, keep_target) else {
            return Ok(false);
        };

        self.ctx.emit(
            EVENT_COMPACTION_START,
            CompactionStartEvent {
                session_id: session.id.clone(),
                trigger,
                tokens_before,
                context_window,
            },
        );

        // 1. 生成历史摘要 +（如发生 Split Turn）回合前缀摘要
        let mut final_summary = if plan.is_split_turn && !plan.turn_prefix.is_empty() {
            let history_text = if plan.to_summarize.is_empty() {
                previous_summary
                    .clone()
                    .unwrap_or_else(|| "No prior history.".to_string())
            } else {
                call_pi_summarizer(
                    &llm,
                    provider,
                    model,
                    build_main_prompt(
                        &plan.to_summarize,
                        previous_summary.as_deref(),
                        custom_instructions,
                    ),
                    cancel.clone(),
                )
                .await?
            };
            let prefix_text = call_pi_summarizer(
                &llm,
                provider,
                model,
                format!(
                    "# Conversation\n{}\n\n# Instructions\n{PI_TURN_PREFIX_PROMPT}",
                    serialize_pi_conversation(&plan.turn_prefix)
                ),
                cancel,
            )
            .await?;
            format!("{history_text}\n\n---\n\n**Turn Context (split turn):**\n\n{prefix_text}")
        } else {
            call_pi_summarizer(
                &llm,
                provider,
                model,
                build_main_prompt(
                    &plan.to_summarize,
                    previous_summary.as_deref(),
                    custom_instructions,
                ),
                cancel,
            )
            .await?
        };

        // 2. 附加代码提取的 <read-files> 与 <modified-files>（pi 累计文件追踪策略）
        let (read_only, modified) = collect_pi_file_ops(&plan.to_summarize, &plan.turn_prefix);
        if !read_only.is_empty() {
            final_summary.push_str("\n\n<read-files>\n");
            final_summary.push_str(&read_only.join("\n"));
            final_summary.push_str("\n</read-files>");
        }
        if !modified.is_empty() {
            final_summary.push_str("\n\n<modified-files>\n");
            final_summary.push_str(&modified.join("\n"));
            final_summary.push_str("\n</modified-files>");
        }

        // 3. 写入 SessionEvent::Compaction，自动推进可见历史窗口
        let tokens_after = estimate_chars_tokens(final_summary.len())
            + entries
                .iter()
                .filter(|e| e.seq >= plan.first_kept_seq)
                .map(estimate_pi_entry_tokens)
                .sum::<u64>();

        let digest = CompactionDigest {
            modified_files: modified,
            ..CompactionDigest::default()
        };
        session.compact_at(
            final_summary.clone(),
            plan.first_kept_seq,
            Some(tokens_before),
            Some(tokens_after),
            digest,
        );

        self.ctx.emit(
            EVENT_COMPACTION_END,
            CompactionEndEvent {
                session_id: session.id.clone(),
                trigger,
                outcome: CompactionOutcome::Compacted,
                tokens_before,
                tokens_after,
                first_kept_seq: Some(plan.first_kept_seq),
                summary_preview: Some(final_summary.chars().take(120).collect()),
                skipped_reason: None,
            },
        );
        Ok(true)
    }
}

impl Service for PiCompactionService {
    type Config = PiCompactionConfig;

    fn service_name() -> &'static str {
        "piCompaction"
    }

    fn plugin_name() -> &'static str {
        "pi-compaction"
    }

    fn inject() -> Inject {
        Inject::from(["llm", "sessions"])
    }

    fn create(ctx: &Context, config: Self::Config) -> Result<Arc<Self>, CordisError> {
        Ok(Arc::new(Self {
            ctx: ctx.clone(),
            config,
            in_flight: Mutex::new(HashSet::new()),
        }))
    }

    fn init(self: Arc<Self>, ctx: &Context) -> BoxFuture<'static, Result<(), CordisError>> {
        let ctx = ctx.clone();
        Box::pin(async move {
            // 1. 步前自动水位检查（priority = -20，早于其他步前钩子）
            let rt_pre = Arc::clone(&self);
            ctx.on_serial_with::<AgentPreStepEvent, (), _, _>(
                EVENT_AGENT_PRE_STEP,
                move |ev: AgentPreStepEvent| {
                    let rt = Arc::clone(&rt_pre);
                    async move {
                        let _ = rt
                            .compact_session(
                                &ev.session,
                                ev.provider.as_deref(),
                                ev.model.as_deref(),
                                CompactionTrigger::AutoThreshold,
                                None,
                                ev.cancel,
                            )
                            .await;
                        None
                    }
                },
                EventOptions {
                    priority: -20,
                    prepend: false,
                },
            )?;

            // 2. 捕获上下文溢出：强制以 keep_recent_tokens = 0 压缩并返回 Some(true) 触发重试
            let rt_ov = Arc::clone(&self);
            ctx.on_serial::<AgentContextOverflowEvent, bool, _, _>(
                EVENT_AGENT_CONTEXT_OVERFLOW,
                move |ev: AgentContextOverflowEvent| {
                    let rt = Arc::clone(&rt_ov);
                    async move {
                        let ok = rt
                            .compact_session(
                                &ev.session,
                                ev.provider.as_deref(),
                                ev.model.as_deref(),
                                CompactionTrigger::Overflow,
                                None,
                                ev.cancel,
                            )
                            .await
                            .unwrap_or(false);
                        Some(ok)
                    }
                },
            )?;

            // 3. 会话卸载时清理每会话状态
            let rt_clean = Arc::clone(&self);
            ctx.on(
                EVENT_SESSION_UNLOADED,
                move |ev: &SessionUnloadedPayload| {
                    rt_clean.in_flight.lock().unwrap().remove(&ev.session_id);
                },
            )?;

            Ok(())
        })
    }
}

pub trait PiCompactionContextExt {
    fn pi_compaction(&self) -> Result<Arc<PiCompactionService>, CordisError>;
}

impl PiCompactionContextExt for Context {
    fn pi_compaction(&self) -> Result<Arc<PiCompactionService>, CordisError> {
        self.service::<PiCompactionService>("piCompaction")
    }
}

// ---------------------------------------------------------------------------
// pi 原生切点算法、Token 估算与独立无缓存摘要调用
// ---------------------------------------------------------------------------

struct PiCutPlan {
    first_kept_seq: u64,
    to_summarize: Vec<SessionEntry>,
    turn_prefix: Vec<SessionEntry>,
    is_split_turn: bool,
}

fn calc_usage_tokens(u: &TokenUsage) -> u64 {
    u.total_tokens.filter(|&v| v > 0).unwrap_or_else(|| {
        u.input_tokens
            + u.output_tokens
            + u.cache_read_tokens.unwrap_or(0)
            + u.cache_write_tokens.unwrap_or(0)
    })
}

/// pi 估算：优先取最近一条有效 assistant.usage + 后续尾部消息估算；若之前已发生过压缩则跳过陈旧样本。
fn estimate_pi_context_tokens(entries: &[SessionEntry]) -> u64 {
    let last_usage_idx = entries.iter().rposition(|e| {
        matches!(&e.event, SessionEvent::Assistant { usage: Some(u), .. } if calc_usage_tokens(u) > 0)
    });
    if let Some(idx) = last_usage_idx
        && let SessionEvent::Assistant { usage: Some(u), .. } = &entries[idx].event
    {
        let trailing: u64 = entries[idx + 1..].iter().map(estimate_pi_entry_tokens).sum();
        return calc_usage_tokens(u) + trailing;
    }
    entries.iter().map(estimate_pi_entry_tokens).sum()
}

fn estimate_chars_tokens(chars: usize) -> u64 {
    chars.div_ceil(4) as u64
}

fn estimate_pi_entry_tokens(entry: &SessionEntry) -> u64 {
    let chars = match &entry.event {
        SessionEvent::User { text, images, .. }
        | SessionEvent::ContextNotice { text, images, .. } => {
            text.len() + images.len() * ESTIMATED_IMAGE_CHARS
        }
        SessionEvent::Assistant { blocks, .. } => blocks
            .iter()
            .map(|b| match b {
                ContentBlock::Text { text } | ContentBlock::Reasoning { text } => text.len(),
                ContentBlock::ToolCall { name, arguments, .. } => name.len() + arguments.len(),
            })
            .sum(),
        SessionEvent::ToolResult { content, images, .. } => {
            content.len() + images.len() * ESTIMATED_IMAGE_CHARS
        }
        SessionEvent::BashExecution {
            command,
            output,
            exclude_from_context,
            ..
        } => {
            if *exclude_from_context {
                0
            } else {
                command.len() + output.len()
            }
        }
        SessionEvent::Compaction { summary, .. } => summary.len(),
        _ => 0,
    };
    estimate_chars_tokens(chars)
}

fn is_valid_cut_point(event: &SessionEvent) -> bool {
    matches!(
        event,
        SessionEvent::User { .. }
            | SessionEvent::Assistant { .. }
            | SessionEvent::BashExecution {
                exclude_from_context: false,
                ..
            }
            | SessionEvent::ContextNotice { .. }
    )
}

fn is_turn_start(event: &SessionEvent) -> bool {
    matches!(
        event,
        SessionEvent::User { .. }
            | SessionEvent::BashExecution {
                exclude_from_context: false,
                ..
            }
            | SessionEvent::ContextNotice { .. }
    )
}

/// pi `findCutPoint`：倒序累加直到 `>= keep_recent_tokens`，禁切 `ToolResult`，检测 Split Turn。
fn find_pi_cut_point(entries: &[SessionEntry], keep_recent_tokens: u64) -> Option<PiCutPlan> {
    let body: Vec<SessionEntry> = entries
        .iter()
        .filter(|e| !matches!(e.event, SessionEvent::Compaction { .. }))
        .cloned()
        .collect();
    if body.is_empty() {
        return None;
    }

    if keep_recent_tokens == 0 {
        let next_seq = body.last()?.seq + 1;
        return Some(PiCutPlan {
            first_kept_seq: next_seq,
            to_summarize: body,
            turn_prefix: Vec::new(),
            is_split_turn: false,
        });
    }

    let cut_points: Vec<usize> = body
        .iter()
        .enumerate()
        .filter_map(|(i, e)| is_valid_cut_point(&e.event).then_some(i))
        .collect();
    if cut_points.is_empty() {
        return None;
    }

    let mut acc = 0u64;
    let mut cut_idx = cut_points[0];
    for i in (0..body.len()).rev() {
        acc += estimate_pi_entry_tokens(&body[i]);
        if acc >= keep_recent_tokens {
            cut_idx = cut_points
                .iter()
                .copied()
                .find(|&c| c >= i)
                .unwrap_or(*cut_points.last().unwrap());
            break;
        }
    }
    if cut_idx == 0 {
        return None;
    }

    let starts_turn = is_turn_start(&body[cut_idx].event);
    let turn_start = if starts_turn {
        None
    } else {
        (0..cut_idx).rev().find(|&i| is_turn_start(&body[i].event))
    };

    let (to_summarize, turn_prefix, is_split_turn) = match turn_start {
        Some(ts) => (body[..ts].to_vec(), body[ts..cut_idx].to_vec(), true),
        None => (body[..cut_idx].to_vec(), Vec::new(), false),
    };

    Some(PiCutPlan {
        first_kept_seq: body[cut_idx].seq,
        to_summarize,
        turn_prefix,
        is_split_turn,
    })
}

fn serialize_pi_conversation(entries: &[SessionEntry]) -> String {
    let mut out = String::new();
    for entry in entries {
        match &entry.event {
            SessionEvent::User { text, .. } | SessionEvent::ContextNotice { text, .. } => {
                out.push_str("[User]: ");
                out.push_str(text);
                out.push_str("\n\n");
            }
            SessionEvent::Assistant { blocks, .. } => {
                // pi 策略：跳过 thinking/reasoning 块，只保留正文与工具调用参数
                for b in blocks {
                    match b {
                        ContentBlock::Text { text } if !text.is_empty() => {
                            out.push_str("[Assistant]: ");
                            out.push_str(text);
                            out.push_str("\n\n");
                        }
                        ContentBlock::ToolCall { name, arguments, .. } => {
                            out.push_str(&format!("[Assistant tool call]: {name}({arguments})\n\n"));
                        }
                        _ => {}
                    }
                }
            }
            SessionEvent::ToolResult { name, content, .. } => {
                let preview: String = content.chars().take(TOOL_RESULT_MAX_CHARS).collect();
                out.push_str(&format!("[Tool result ({name})]: {preview}\n\n"));
            }
            SessionEvent::BashExecution {
                command,
                output,
                exclude_from_context: false,
                ..
            } => {
                let preview: String = output.chars().take(TOOL_RESULT_MAX_CHARS).collect();
                out.push_str(&format!("[Bash `$ {command}`]: {preview}\n\n"));
            }
            _ => {}
        }
    }
    out
}

fn build_main_prompt(
    entries: &[SessionEntry],
    previous_summary: Option<&str>,
    custom_instructions: Option<&str>,
) -> String {
    let mut prompt = format!(
        "<conversation>\n{}\n</conversation>\n\n",
        serialize_pi_conversation(entries)
    );
    if let Some(prev) = previous_summary {
        prompt.push_str(&format!("<previous-summary>\n{prev}\n</previous-summary>\n\n"));
    }
    prompt.push_str(if previous_summary.is_some() {
        PI_UPDATE_PROMPT
    } else {
        PI_SUMMARIZATION_PROMPT
    });
    if let Some(focus) = custom_instructions.map(str::trim).filter(|s| !s.is_empty()) {
        prompt.push_str(&format!("\n\nAdditional focus: {focus}"));
    }
    prompt
}

fn collect_pi_file_ops(
    history: &[SessionEntry],
    prefix: &[SessionEntry],
) -> (Vec<String>, Vec<String>) {
    let mut read_set = BTreeSet::new();
    let mut mod_set = BTreeSet::new();
    for entry in history.iter().chain(prefix.iter()) {
        if let SessionEvent::Assistant { blocks, .. } = &entry.event {
            for b in blocks {
                if let ContentBlock::ToolCall { name, arguments, .. } = b
                    && let Ok(val) = serde_json::from_str::<Value>(arguments)
                    && let Some(path) = val.get("path").and_then(Value::as_str)
                {
                    match name.as_str() {
                        "read" => {
                            read_set.insert(path.to_string());
                        }
                        "write" | "edit" => {
                            mod_set.insert(path.to_string());
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    let read_only: Vec<String> = read_set.difference(&mod_set).cloned().collect();
    let modified: Vec<String> = mod_set.into_iter().collect();
    (read_only, modified)
}

async fn call_pi_summarizer(
    llm: &Arc<mizar_llm::LlmRuntime>,
    provider: Option<&str>,
    model: Option<&str>,
    prompt: String,
    cancel: CancellationToken,
) -> Result<String, LlmError> {
    let opts = GenerateOptions {
        messages: vec![
            Message::System {
                content: PI_SYSTEM_PROMPT.to_string(),
            }
            .into(),
            Message::user(prompt).into(),
        ],
        tools: Vec::new(),
        model: model.map(str::to_string),
        tool_choice: None,
        supports_images: Some(false),
        provider: provider.map(str::to_string),
        system: None,
        max_tokens: Some(8_192),
        temperature: None,
        reasoning_effort: Some(ReasoningEffort::Off),
        headers: Vec::new(),
        session_id: None,
        // pi 关键策略：一次性摘要请求不写 Prompt Cache
        cache_retention: Some(CacheRetention::None),
        cancel,
    };

    let mut stream = llm.stream_direct(opts)?;
    let mut asm = BlockAssembler::default();
    while let Some(chunk) = stream.next().await {
        asm.push(chunk?);
    }
    if asm.finish() == FinishReason::ToolCalls {
        return Err(LlmError::malformed("pi summarizer attempted to call a tool"));
    }
    let text: String = asm
        .blocks()
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("");
    if text.trim().is_empty() {
        return Err(LlmError::malformed("pi summarizer returned empty summary"));
    }
    Ok(text)
}
```

### 8.4 如何在宿主中完成替换装配

#### 方式 1：启动期禁用内置 `compaction` 并挂载 `PiCompactionService`

```rust
use std::path::PathBuf;
use cordis::{Context, Service};
use mizar_agent_spine::{AgentSpineConfig, AgentSpinePlugin};

async fn boot_with_pi_compaction(workspace: PathBuf) -> Result<(), Box<dyn std::error::Error>> {
    let ctx = Context::new();

    // 1. 显式关闭内置 mizar-compaction，防止两套压缩器同时监听 agent/pre-step 与 agent/context-overflow
    let mut spine_cfg = AgentSpineConfig::new(workspace);
    #[cfg(feature = "compaction")]
    {
        spine_cfg.compaction = None;
    }
    ctx.try_plugin(AgentSpinePlugin, spine_cfg)?;
    ctx.wait_services_ready(&["llm", "sessions", "tools", "systemPrompt", "agentLoop"])
        .await?;

    // 2. 在独立作用域挂载自定义 pi 压缩插件
    let scope = ctx.try_scope("custom-compaction")?;
    let fiber = scope
        .ctx()
        .try_plugin(PiCompactionService::plugin(), PiCompactionConfig::default())?;
    fiber.wait_settled().await?;

    Ok(())
}
```

#### 方式 2：运行期热替换（不停机切换压缩引擎）

利用 Cordis 的两拍卸载屏障（`L-Unload`）和 `SpinePlugins` 控制器，甚至可以在进程运行中途热切压缩策略：

```rust
use mizar_agent_spine::SpinePluginsContextExt;

// 先热卸载内置 mizar-compaction（自动撤销其 pre-step / overflow / write-guard 钩子）
ctx.spine_plugins()?.set_enabled("compaction", false).await?;

// 再挂载新的 PiCompactionService
let fiber = ctx.try_plugin(PiCompactionService::plugin(), PiCompactionConfig::default())?;
fiber.wait_settled().await?;
```

> **替换 `compaction` 时的两个注意点**
> 1. **绝不要让两套压缩插件同时处于 `Active` 状态**：二者都会监听 `agent/pre-step` 和 `agent/context-overflow`，同时开启会导致重复压缩或抢锁冲突。
> 2. **注意顺带卸载的附属守卫**：内置 `mizar-compaction` 同时在 `tools/pre-execute` 挂载了「压后陈旧整文件 `write` 写前读守卫」。关闭内置 `compaction` 后该守卫会一并下线；如果新策略仍需要该保护，可在你的插件 `init()` 中按第 5 节的 `tools/pre-execute` 瀑布流自行挂回。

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
   - `mizar-client`、`mizar-client-core`、`mizar-bridge` **严禁引入** `ratatui` / `termina` / `mizar-tui-ui`。

### 仓库工程规范与验证门禁

合入本仓库前，请逐项确认：

- **模块文件结构**：禁止使用 `mod.rs`，统一采用 `foo.rs` + `foo/bar.rs`。
- **错误处理**：公共错误统一用 `thiserror` 与 `cordis::BoxError`，不引入 `anyhow`；面向模型的工具错误优先构造 `ErrorDiagnostic` 以保留 `traceId`。
- **严禁编写 Rust 测试代码**：本仓库不建 `tests/`、不写 `#[cfg(test)]`、不加 `[dev-dependencies]`；行为验收通过在 [docs/stories.md](stories.md) 中增补用户故事并由真实终端/二进制黑盒实测完成。
- **必须全部通过静态门禁**（`clippy` 任何 warning 即失败）：

```sh
cargo check --locked -p mizar-agent-spine --no-default-features --all-targets
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
```
