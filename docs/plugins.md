# Mizar 插件与模块清单

本文档介绍 `crates/` 下各 crate 的分层作用，以及它们在 **Cordis 运行时（`inject` / `provide` 服务）** 与 **Cargo 包依赖** 两个维度上的依赖关系。

目前仓库为纯 Virtual Workspace，唯一的终端入口为 `crates/mizar-tui/src/main.rs`（`mizar-tui`），通过 `mizar-agent-spine` 按需装配 Agent 能力，经跨端共享层（`mizar-client-core` / `mizar-client`）连接纯前端工作台 `mizar-tui-ui`（同时可供无头与外围宿主直嵌复用）。**纯模型/纯 UI/纯客户端契约层**与**异步插件宿主层**已彻底解耦。

---

## 一、底层微内核与纯类型/核心层（无 `tokio` / 无 HTTP / 无重运行时）

底层 crate 提供数据结构、纯逻辑或微内核抽象。

| Crate | 类型 | 作用 | 内部 Crate 依赖 |
| :--- | :--- | :--- | :--- |
| **`cordis`** | 插件微内核框架 | 提供 `Context` 上下文树、`Fiber` 生命周期状态机（`L-Unload` 两拍卸载屏障与 `O-Remove`）、`effect` 记账与倒序清理、`Service` 抽象、`inject`/`provide`（`reg_id` 可交换性见证）、`isolate` 服务隔离域、`try_scope` 子作用域与 5 种事件分发模式（`emit` / `parallel` / `serial` / `bail` / `waterfall`） | 无 |
| **`mizar-llm-types`** | 纯 Schema / SSE Core | 定义统一消息、`ContentBlock`、`BlockAssembler`、错误分类、全栈可追溯错误诊断 `ErrorDiagnostic` / `ToDiagnostic`（含凭据脱敏）与流式 `SseParser`（零 `tokio` / `cordis` / `reqwest`） | 无 |
| **`mizar-image`** | 共享图片处理库 | 按文件头识别 PNG、JPEG、WebP、GIF。解码前校验 1 亿像素上限，再校正 EXIF 方向、提取动图首帧，按 2048 像素长边和 5 MB base64 预算生成 `ImageAttachment` | `mizar-llm-types` |
| **`mizar-trajectory-core`** | 纯轨迹建模与检测 | 轨迹事件模型、折叠快照、三泳道时间轴建模与异常检测规则（零 `tokio` / `cordis` / 运行时插件依赖） | `mizar-llm-types` |
| **`mizar-client-core`** | 纯客户端契约与算法层 | 前端无关的共享纯数据结构与算法：`HostExtensionFlags`（12 个宿主扩展开关）、`PromptQueue`（按信箱消息 ID 更新的待发预览与选择状态）、`TpsLedger`（解码吞吐账本）、`WorkspaceFileCache`（`.gitignore` 感知后台索引）、`ClientEvent` 统一事件、`mentions` 解析、`reveal` 平滑吐字、`tool_format` 摘要与纯 DTO（零 `tokio` / `cordis` / `reqwest` / `rquickjs` / `ratatui` / `termina`） | `mizar-llm-types` |
| **`mizar-tui-ui`** | 纯终端工作台前端（Unix 同步探测使用 `libc`，与剪贴板共用借用 fd 读取；输入历史最多 500 条） | `AppState` 状态机、`TuiFeatures` 插件特性开关、`pi-emphasis` 视觉语法、虚拟化 Markdown/代码渲染、`diff_view` 差异视图、`image_preview` 缩略图缓存、双栏侧栏、TimelineRail、Overlay、主题与轨迹全屏视图（零 `tokio` / `cordis` / `reqwest` / `rquickjs`） | `mizar-client-core`、`mizar-image`、`mizar-llm-types`、`mizar-trajectory-core` |

---

## 二、核心基础服务插件（向 `Context` 提供服务）

以下 4 个插件实现了 `cordis::Service`，负责向容器注册核心能力，均不依赖其他运行时服务：

| Crate | 插件 / 服务结构体 | 提供服务名 | 作用 | 运行时服务依赖（`inject`） | 内部 Crate 依赖 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **`mizar-llm`** | `LlmRuntime` | `"llm"` | 抽象 LLM 服务：重导出 `mizar-llm-types`，提供 `llm/stream` 拦截通道。按目标适配器的模型目录推断视觉能力，显式 `GenerateOptions.supports_images` 优先。目录缺项时允许图片 | 无 | `cordis`、`mizar-llm-types` |
| **`mizar-session`** | `SessionStore` | `"sessions"` | 会话成功刷盘、释放写租约并摘除内存实例后，锁外广播 `session/unloaded`（`SessionUnloadedPayload { session_id, session }`）；空卸载不广播。各 Fiber 清理对应内存状态，AgentLoop 按实例识别已退休的会话，避免同 ID 重载时误清理；不删除归档。会话事件日志管理：以只追加日志保存对话、工具调用与回放状态。用户消息和工具回执可带图片，剪枝投影同时移除旧回执的文本和附件。定义 `SessionPersistence` 持久化 trait 占位 `"sessionPersistence"` | 无 | `cordis`、`mizar-llm` |
| **`mizar-system-prompt`** | `SystemPrompt` | `"systemPrompt"` | 按 `order` 与 `PromptRenderContext { session_id, provider, model, archived_tools }` 拼接插件段落，冷读估算时工具指南和 Schema 共用归档工具快照，并以 `reg_id` 实现可交换卸载。`identity`（0）给出 Mizar 身份与回复语言，可选高权重 `model_prompts`（10）按目标模型注入特化指令，显式配置的非空 `personality`（20）排在工具指南（30）之前，Spine 提供 `runtime_protocol`（40）说明消息与系统提示词中的上下文标签 | 无 | `cordis` |
| **`mizar-tools`** | `ToolRuntime` | `"tools"` | 工具注册表与三段执行管线（`tools/pre-execute` → `tools/execute` → `tools/post-execute`），生成工具 Schema 并统一派发执行。每次工具回执最多保留 20 张图片，超限会在正文说明。定义 `ToolExposure` / `ToolExecutionMode` / `ToolAnnotations` | 无 | `cordis`、`mizar-llm` |

---

## 三、LLM HTTP 客户端、协议适配器与路由插件

HTTP 传输实现收敛在 `mizar-llm-http`，其余协议与路由插件运行时均注入 `"llm"` 服务：

| Crate | 插件 / 服务结构体 | 插件名 / 提供服务 | 作用 | 运行时服务依赖（`inject`） | 内部 Crate 依赖 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **`mizar-llm-http`** | 工具库（非插件） | — | 共享异步 `reqwest` 客户端、超时控制与 SSE 流驱动封装（隔离重型 TLS/HTTP 依赖图） | — | `mizar-llm` |
| **`mizar-llm-completions`** | `CompletionsPlugin` | `"llm-completions"` | **OpenAI Chat Completions 兼容协议适配器**：支持 OpenAI、DeepSeek、OpenRouter、Qwen、vLLM 等端点及 `CompletionsCompat` 方言开关（思考格式、`max_tokens` 字段等） | `["llm"]` | `cordis`、`mizar-llm`、`mizar-llm-http` |
| **`mizar-llm-responses`** | `ResponsesPlugin` | `"llm-responses"` | **OpenAI Responses 协议适配器**：对接 `/responses` 接口，默认 SSE。`compat.supportsWebsockets` 允许 Agent 按会话复用 WebSocket，连接归适配器管理。增量基线仅存于当前连接，按最近的回放 ID、非输入参数及编码后输入与输出前缀匹配，不从存档恢复。会话槽关闭时取消连接作用域，路由替换时旧适配器释放空闲连接。默认将 `System` 作为 `developer` 内联 `input` 首位以命中 Prompt Cache（`supportsDeveloperRole: false` 降级为 `system`，可选顶层 `instructions`），受 `supportsStore`/`supportsTemperature`/`supportsReasoningEffort`/`supportsPromptCacheKey` 门控字段，保序回放 `outputItems` 并解析文本、思考摘要、函数调用与 `usage` 流式事件 | `["llm"]` | `cordis`、`mizar-llm`、`mizar-llm-http` |
| **`mizar-llm-messages`** | `MessagesPlugin` | `"llm-messages"` | **Anthropic Messages 协议适配器**：对接 `/v1/messages`，自动处理 `system` 抽取、连续 `tool_result` 合并、`thinking` 签名与前缀摘要校验，并在计算 `prefixDigest` 后注入 `system` / 末尾 `tools`（受 `supportsCacheControlOnTools` 门控）/ 末尾 `user` 块的 `cache_control` 断点以保住签名思考回放 | `["llm"]` | `cordis`、`mizar-llm`、`mizar-llm-http` |
| **`mizar-llm-mock`** | `MockAdapter` | 由 `LlmRouter` 装配 | **离线演示**：TUI、exec 或 Bridge 显式指定 `--mock`，只演示已声明的 `read` / `find` / `grep` / `bash`（固定 `pwd`）。宿主默认启用 `mock` feature，构建时可用 `--no-default-features` 排除该依赖。 | 无独立插件 | `mizar-llm` |
| **`mizar-llm-retry`** | 策略与流收集库 | — | 提供 `RetryConfig`、带抖动的退避、可取消等待和 `collect_with_retry`。主循环、交接运行时和标题生成各自持有请求的重试预算 | — | `mizar-llm` |
| **`mizar-llm-router`** | `LlmRouter` | `"llmRouter"`（服务） | **多提供方声明式路由与热重载插件**：将多路由配置（`~/.mizar/models.json`）映射到上述协议适配器，支持 `api` 选择、`apiKeyEnv` 与 `$VAR` / `${VAR}` / `!command` 动态解析、`models` / `modelOverrides` 目录、请求头扩展钩子，并暴露 `apply_config` 原子热更新接口（**当前无内置文件监听**，需宿主在配置变更时主动调用） | `["llm"]` | `cordis`、`mizar-llm`、`mizar-llm-http`、`mizar-llm-completions`、`mizar-llm-responses`、`mizar-llm-messages`、`mizar-llm-mock` |

视觉模型接收用户和工具图片。Anthropic 将工具的文本和图片放在 `tool_result.content` 数组，Responses 使用 `function_call_output.output` 数组。Chat Completions 先发出同一批的所有 `role: "tool"` 回执，再用一条 `role: "user"` 消息按顺序附图。纯文本工具回执沿用原来的字符串格式。目标模型仅支持文本时，三种协议都在序列化前将图片替换为 `[image omitted: current model does not support image input]`。

---

### 回合历史与协议编码

- `TurnHistory` 只在一个 Agent 回合中持有；每步追加新增可见事件，发生 Handoff 或 Prune 后按最新窗口重建。普通断流重试沿用同一步的历史，溢出恢复后重新取快照。
- `mizar-llm-types::RequestMessage` 共享不可变消息。协议、路由、模型、图片能力都一致时，`mizar-llm-http::WireArray` 复用其中已编码的独立 JSON 片段。Messages 仍按当前前缀校验思考签名，最后才注入 cache_control。HTTP 仍发送完整请求。
- Rust 接入迁移：`GenerateOptions.messages` 的元素由 `Message` 改为 `RequestMessage`，构造用 `message.into()`，模式匹配用 `message.as_ref()`。`ImageAttachment.data` 改用 `Arc<String>`；推荐使用 `ImageAttachment::new`。JSON 和图片 Blob 格式不变。

## 四、工具插件

以下插件中，4.1–4.4、4.8 与 4.9（`mizar-plugins` 的 `plugin_manage` 与 QuickJS 插件注册工具）向 `"tools"` 运行时注册可执行工具并注入 `"tools"` 服务；**4.5 `mizar-skills`、4.6 `mizar-instructions` 与 4.7 `mizar-model-prompts` 是例外**：`mizar-skills` 不注册工具（按会话可用的读取方式注入 `<available_skills>` 与展开 `/<name>` 手势），`mizar-instructions` 向 `"systemPrompt"` 注入可重载动态段落（TUI `/reload` 重新发现磁盘指令），`mizar-model-prompts` 向 `"systemPrompt"` 注入可重载动态段落（TUI `/reload` 重新扫描模型提示词目录），`mizar-handoff` 提供 `"handoff"` 服务（不向主对话注册常驻工具），全部通过步前/轮前/溢出事件钩子执行缓存感知去重清理、达阈值自动带外交接（`auto-budget`）、60 分钟闲置 0-LLM 自动封段（`IdleSeal`）、0-LLM 溢出紧急交接与写前读守卫。TUI `/reload` 统一刷新 `settings.json`、`models.json`、`SOUL.md`、MCP 配置、技能目录、指令文件、工具/codemode/toolSearch/jobs 配置与模块启用状态；MCP 在后台重连并在完成时报告结果，新配置解析失败时保留现有连接；字段从 `settings.json` 删除会恢复默认值，CLI 显式参数仍优先于配置。

工具的可达性由 `mizar-tools` 的 **`ToolExposure`** 统一控制：

| `ToolExposure` | 直接声明给模型 | 可被 `codemode` 脚本调用 | 沙箱发现 | 典型使用者 |
| :--- | :--- | :--- | :--- | :--- |
| `Direct` | ✓ 激活后 | ✓ 激活后 | `onlyMode` 预算内的本地工具 | `read` / `bash` / `edit` / `write` / `grep` / `find` |
| `ModelOnly` | ✓ 激活后 | ✗（自身是编排工具） | — | `tool_search`、`codemode` |
| `Codemode` | 激活后可声明 | ✓ | 通过沙箱检索 | MCP 工具默认、`codemode` 内部依赖的工具 |
| `Deferred` | 激活后可声明 | ✓ | 通过 `api()` / `searchTools()` 发现 | MCP 工具可选项 |
| `Hidden` | ✗ | ✗ | ✗ | 显式屏蔽（`exclude_tools`） |

激活与排除的优先级依次为（`mizar-tools` 的 `is_default_active`）：**`global_active_overrides`** > **`include_tools` 通配白名单** > **`auto_default_active`**（`tool_search` 随可搜索工具激活） > 工具的 `default_active`；任何情况下 `ToolExposure::Hidden` 与命中 `exclude_tools` 的工具都不可激活。混合模式下显式激活的工具会在下一次请求中参与声明。`onlyMode` 下 `codemode` 隐藏沙箱可调用工具与 `tool_search` 的顶层声明，仅保留 `codemode` 直接声明（`mizar-handoff` 仅在带外交接请求中追加私有 schema）。`codemode` 对外声明 `readOnlyHint: false`。内置客户端和 ACP 审批插件放行外层编排，嵌套宿主调用经 `execute_nested()` 逐次审批。ACP 使用外层调用 ID 关联等待审批的前台任务。两种模式下脚本都可以发现并调用未激活的 `Codemode` / `Deferred` 工具。

<a id="tool-migration"></a>

**0.3.0 工具迁移**

- Responses 原生及跨路由 function_call 回放补齐 `status: "completed"`。模型段仅跟随路由；跨模型不回放推理。仅显式启用 compat.supportsConfigurationUpdate 或 compat.supportsAdditionalTools 时才基于历史生成 configuration_update 或 additional_tools。上下文分段管理已由 `mizar-handoff` 取代原 `mizar-compaction`。
- 工具策略：AgentSpine 通过 `try_inject(["tools", "sessions"])` 接入 tools/session-changed，激活集合按变化记入仅日志事件 ActiveTools。恢复时先应用快照再叠加 CLI 相对修饰；绝对白名单替代快照，二者混用退出 2。
- 路由：TUI 与 Bridge 缺少路由时退出，不隐式进入演示。`models.json` 与 `router.reload` 采用 `api`、`name`、`authHeader` 和 `compat.supportsUsageInStreaming`，模型级 `api` 也使用完整协议名。重载保留同名提供方，否则选 `default` 或按名称排序的首项；Bridge `router.reload` 的模型取新提供方的 `model` 或 `models[0].id`，TUI `/reload` 在当前提供方仍包含当前模型时保留当前模型，否则回落新提供方默认模型。空表或解析失败不替换当前路由。
- 工具：`edit` 只接受非空 `edits[]`，使用 `oldText`、`newText` 和可选 `replaceAll`。Codemode 只用插件持有的共享会话存储。SSE 入口 `spawn_encoded_sse_stream` 接受字节请求体；JSONL 使用持久化服务，Markdown 使用富文本接口。

- Rust：移除对 `legacy` feature 和 `AgentToolsMode::Legacy` 的引用。`AgentSpineConfig::new(workspace)` 不预装工具；启用 `coding` feature 后，用 `AgentSpineConfig::coding(workspace).with_coding_preset(CodingToolsPreset::ReadOnly)` 选择只读编码工具。工作区限制需另设 `coding.restrict_to_workspace = true`。
- Bridge / SDK：默认 `none` 不挂载编码工具。需要只读能力时可由宿主按需注册；`coding` 会启用全部六个编码工具，包括写入和命令执行。旧模式参数报错，不自动转换。
- 配置：从 `disabledPlugins` 移除 `tool-fs`、`tool-time`，否则启动时会按未知模块告警并忽略。更新工具策略与提示词：读文件用 `read`，查找文件用 `find`；二者参数与输出不同于 `read_file`、`list_dir`。需要 `get_time` 的宿主自行提供时间。旧会话无需改写。

### 4.1 核心编码工具集

Bash 的后台执行、日志续读与会话清理见[后台任务设计](background-jobs.md)。`mizar-jobs` 提供 `"jobs"` 服务与 `job` 工具，随 `coding` feature 的可写编码模式装配；`--read-only` 不装配，Bridge 的 `coding` 模式显式挂载一次。

| Crate | 插件结构体 | 插件名 | 注册工具 | `inject` | 作用 | 内部 Crate 依赖 |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **`mizar-tools-coding`** | `CodingToolsPlugin` | `"tools-coding"` | `read`、`bash`、`edit`、`write`、`grep`、`find` | `["tools"]`，可选 `sessions`、`systemPrompt`、`jobs` | 默认 `MinimalCoding` 声明前四项。`All` 或 `--tools` 可启用独立的 `grep` 和 `find`，`ReadOnly` 提供 `read`、`grep` 和 `find`。文本可按行分页读取，读图按文件头识别并检查 32 MiB 输入上限。`edit` 支持批量局部替换。按会话声明生成 `<tools>` 和 `<rules>`。`bash` 给模型展示首尾摘要（20 KiB、400 行、每行 768 字节），给脚本的 `structured_content.output` 最多 1 MiB，前台截断时用 `full_output_path` 返回完整输出。配置了会话脱敏规则时，预览和溢写使用流式脱敏后的文本。`yieldMs` 内完成沿用前台输出，发布后解除预览并移除未交付的临时文件。编码工具解绑时停止本代后台任务；被 Unix 信号终止时退出码记为 `128 + sig` 并提示信号编号 | `cordis`、`mizar-image`、`mizar-jobs`、`mizar-session`、`mizar-system-prompt`、`mizar-tools` |

`<tools>` 按声明顺序列出工具与 `prompt_snippet`。`<rules>` 根据 `bash`、`grep`、`find` 的可用性给出搜索建议，再按原顺序收集各工具的 `prompt_guidelines` 并去重，最后提示并行执行独立调用、简洁回复和写清文件路径。

`grep` 先在 `$MIZAR_HOME/bin`（默认 `~/.mizar/bin`）查找可执行的 `rg`，再查系统 `PATH`。两处都缺失时才调用宿主提供的 `ensure_bin`。`bash` 把同一托管目录追加在子进程 `PATH` 末尾，保留系统工具优先级。独立 `find` 优先使用 `fd`，不可用时由 Rust 的 `ignore` 遍历目录。`fd` 也供 shell 命令使用，本地解析兼容 Debian 的 `fdfind`。

文本 `read` 对大于 1 MiB 的普通文件按请求范围渐进建行号索引。未到 EOF、尚无完整索引时，响应省略 `total_lines`，使用 `has_more` 和 `next_offset` 继续读取。需要精确总行数的调用方可传 `exact_total: true`。小文件、到达 EOF 或已知总行数时仍返回精确计数。

### 4.2 后台任务、子代理与定时提醒

| Crate | 服务 / 插件结构体 | 提供服务名 / 插件名 | 注册工具 | `inject` | 作用 | 内部 Crate 依赖 |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **`mizar-subagent`** | `SubagentRuntime` / `SubagentPlugin` | `"subagent"` | `subagent`（`spawn`、`send`、`list`、`status`、`stop`、`models`） | `["tools", "sessions", "agentLoop", "llm"]`，可选 `jobs` | 交互式 TUI 与 Bridge 挂载。创建默认只读的持久化子会话（`owner_session_id` / `root_session_id`，默认隐藏于用户会话列表），无常驻协程，统一经 `agentLoop.followup` 按需唤醒。授权变更时关闭会话槽，通过可选的后台任务服务停止关联任务。创建和追问时按已保存的授权与父会话权限限制直接调用及 `codemode`。支持共享目录、Git 工作树及用户自备的 LayerFS CLI，禁用沙箱输出落盘。支持 `spawn` 指定 `<provider>/<model>` 与 `reasoningEffort`（换模型重置继承档位、严格校验不静默降级），聚合公开文本与工具调用事件供 TUI 展示执行记录，在 `agent/turn-settling` 异步等待 LayerFS 检查点，再通过 `agent/turn-end` 将结果与脱敏错误详情回写父会话信箱。 | `cordis`、`mizar-agent-loop`、`mizar-jobs`、`mizar-llm`、`mizar-session`、`mizar-tools` |
| **`mizar-schedule`** | `ScheduleRuntime` / `SchedulePlugin` | `"schedule"` | `schedule`（`create`、`list`、`cancel`） | `["tools", "sessions", "agentLoop"]` | 交互式 TUI 与 Bridge 挂载。会话内单次与周期提醒（单会话上限 32 条，1s–366d），重复到期合并，随卸载（同步 cancel `stop`）或退出清理。 | `cordis`、`mizar-agent-loop`、`mizar-session`、`mizar-tools` |
| **`mizar-jobs`** | `JobsRuntime` / `JobsPlugin` | `"jobs"` / `"jobs"` | `job`（`list`、`status`、`read`、`wait`、`kill`） | `["sessions", "tools"]` | **会话后台任务管理器**：预留名额、任务归属与会话代次校验、状态机（`starting` / `running` / `stopping` / `completed` / `failed` / `signaled` / `killed` / `timed_out` / `orphaned`）、每任务 1 MiB 脱敏增量日志环、绝对字节游标分页、跨块字面匹配等待、插话打断、终态摘要通知与按时间/容量淘汰。预留记录仅供监督任务访问。发布与结算分别广播 `job/started` 和 `job/finished`。结算监听器按需查找 `agentLoop`，忙时注入、空闲时按策略唤醒。直调终态工具结果写入会话后通过 `ToolDelivery` 确认送达。首版 `kind` 仅 `bash`。提供宿主共用的异步卸载入口 `unload_session_with_jobs` | `cordis`、`mizar-agent-loop`、`mizar-session`、`mizar-tools` |

### 4.3 工具发现与 JS 编排

| Crate | 插件结构体 | 插件名 | 注册工具 | `inject` | 作用 | 内部 Crate 依赖 |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **`mizar-tool-search`** | `ToolSearchPlugin` | `"tool-search"` | `tool_search` | `["tools"]` | **BM25 工具发现**：对 `Codemode` / `Deferred` 暴露等级的工具建索引（名称权重 4.0、命名空间 2.0），顶层搜索忽略公共词 `mcp`，要求命中过半去重有效词，有精确名称匹配时只激活精确项。沙箱 `searchTools()` 只检索，不激活。`default_limit` 默认 8 | `cordis`、`mizar-tools` |
| **`mizar-codemode`** | `CodemodePlugin` | `"codemode"` | `codemode` | `["tools"]` | **内置受保护** QuickJS 编排工具（不可禁用，默认激活为 `ModelOnly`）。工具进入会话声明时，`<rules>` 收录它用 `Promise.allSettled` 批量调用、串联工具和裁剪输出的指南。固定声明。`onlyMode`（可在 TUI `/settings` 的 `[运行]` 中切换为「Codemode Only 模式」并写入 `codemode.onlyMode`）隐藏 `tool_search` 及所有可在沙箱调用的工具声明（包括已激活的 MCP 工具），借助 `ToolLoadoutChanges.additional_guidelines` 从会话可调用的本地工具生成系统提示。bash、read、write、edit 常驻紧凑输入与返回签名，job、grep、find 只列用途。只读工具预设或 ACP 会话处于 `read_only` 时，超限输出仅在内存中截断，失败日志保留首尾。允许归档时，Unix 依次尝试运行目录、缓存目录和系统临时目录中的用户私有子目录（目录 `0700`，文件 `0600`）。脚本可用局部变量遮蔽沙箱绑定，`print(...args)` 按顺序格式化所有参数。`api()` 返回 `Promise<string>`，未知或歧义名称以及连接失败会拒绝并给出 `Error`。`await api()` 列可用工具与连接状态，`await api("github")` 显示命名空间，`await api("tools.github.get_me")` 显示紧凑签名，`await api("tools.github.get_me", {full:true})` 展开说明和约束。`describeTool()` 保留原始 Schema。`job` 通过 `ToolOverloads` 提供按 action 区分的参数与返回类型。成员支持扁平或点分路径，仅唯一匹配时忽略大小写和标点。脚本接收图片元数据，宿主随外层结果附图。进程共享并发槽（`MIZAR_CODEMODE_MAX_WORKERS` 优先于 `codemode.maxWorkers`，默认 2），超时 120 秒，取消传递给嵌套调用。宿主 `store` 每会话最多 256 键、4 MiB（键与 JSON 原文的 UTF-8 字节总和），超限报错，卸载后清空 | `cordis`、`mizar-session`、`mizar-tool-search`、`mizar-tools` |

### 4.4 MCP 接入

| Crate | 服务结构体 | 提供服务名 | 注册工具 | `inject` | 作用 | 内部 Crate 依赖 |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **`mizar-mcp`** | `McpManager` | `"mcp"` | `mcp__<server>__<tool>`、`list_mcp_resources`、`list_mcp_resource_templates`、`read_mcp_resource` | `["tools"]`，可选 `systemPrompt` | 合并全局与项目 `mcp.json`，项目同名条目仅允许 `enabled: false` 收窄（`LoadedMcpEntry.override_source` 记录覆盖来源）。`config::edit` 提供配置校验（含 `reqwest::Url` 静态 URL 解析与 `${VAR}` 占位符校验）、同文件与跨 scope `mcp_namespace()` 冲突检测、`serde_json::Map` 局部补丁（保留未知字段与 override-only 结构）、独立 `.mcp.json.lock` 排他锁（规范化父目录与软链接后按路径去重排序，Unix 下再按 `(dev, ino)` 兜底防自死锁；写全局不碰项目目录，写项目有序获取全局协调锁并在全局不可写时优雅跳过）、跟随 symlink 与 Unix `0o600`（含 `env`/`headers` 时）原子写回，以及悬空 override 检测与未设置 `${VAR}` 告警。`autoEnableCodemode` 保留兼容解析，不再控制激活。主配置和插件都先按白名单过滤，再为启用项预留服务名（含 Direct）。同名冲突时只保留先注册的来源，撤销后其他来源需重新注册。项目插件在整批握手结束时复核授权，包括最后一次握手失败的情况。每个 MCP 客户端独立控制工具调用和资源请求的取消，撤销项目授权后旧客户端也不能继续发送请求。`<mcp_servers>` 按配置名排序，描述取自配置。stdio 和 Streamable HTTP 后台握手、工具发现和远端 instructions 不改变这段摘要。MCP `image` 块经解码、校验、压缩后作为附件返回，损坏图片返回文本说明。`McpManager::reload()` 重新读取配置文件、重建命名空间与提示词段落并重连服务；卸载关闭连接 | `cordis`、`mizar-image`、`mizar-llm`、`mizar-llm-http`、`mizar-system-prompt`、`mizar-tools` |

MCP 的 `protocol` 默认 `auto`，先走旧握手；拒绝 initialize 后改发 server/discover。显式 `2026-07-28` 跳过握手，逐请求传 `_meta` 和 HTTP 版本头，不复用 session ID。输入 schema 中各层 properties 名仅允许 1–64 位 ASCII 字母、数字及下划线、点、连字符。不合规工具保留为不可直接声明的脚本工具，搜索激活与白名单不能绕过。脚本收到去除 `_meta` 和图片载荷的 CallToolResult，内容类型 McpContent 每次答复只声明一次。Bridge 注册和查询支持 `outputSchema`，查询还返回 `declarable`。

`SessionEvent::ToolResult.nested_calls` 保存父调用内的子调用 ID、工具名、终态、已确认耗时和拦截标记，省略参数预览和返回正文。NDJSON、轨迹导出和终端回放复用该摘要。它不进入模型消息，子调用耗时不重复累加到顶层耗时。旧会话缺省为空。

ToolRuntime 通过代次绑定的 watch 发布命名空间，MCP 每个服务独立完成登记或报告错误。无参数索引不等待，脚本只在具名发现或调用成员时等待；取消、超时与卸载结束等待。后台握手完成前后，`codemode` 的声明和 `<mcp_servers>` 的字节相同。混合模式开启自动激活时，`tool_search` 根据已配置的间接命名空间提前声明，目录连接后不再插入新声明。无头 `exec` 显式选择直连 MCP 工具时会等待远端工具清单，确保第一步即可调用。

### 4.5 技能系统

| Crate | 服务 / 插件结构体 | 提供服务名 / 插件名 | 注册工具 | `inject` | 作用 | 内部 Crate 依赖 |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **`mizar-skills`** | `SkillRegistry` + `SkillsPlugin` | `"skills"` / `"skills-plugin"` | —（不注册工具） | `["tools", "skills"]` | **渐进式技能发现与目录注入**：Bridge 在 `skills.enabled=false` 时同时跳过注册表与技能插件，防止插件包再次注册技能。扫描分层技能根（项目 `.mizar/skills` → 项目 `.agents/skills` → 自定义目录 → 用户 `~/.mizar/skills` → 用户 `~/.agents/skills` → 内置包），解析 `SKILL.md` frontmatter，按 rank 升序仲裁同名技能；当会话可直接或通过 `codemode` 调用 `read` 或 `bash` 时通过合成消息注入含 `<location>`（`SKILL.md` 绝对路径）的 `<available_skills>` 目录并支持热失效——通过 `tools/result` 监听直调和嵌套的 `write` / `edit`，成功写入技能路径时自动刷新缓存，广播 `skills/change`；同时保留 `/<name>` 手势直接展开 `<skill_content>` | `cordis`、`mizar-agent-loop`、`mizar-llm`、`mizar-session`、`mizar-tools` |

### 4.6 工作区指令系统

| Crate | 服务结构体 | 提供服务名 / 插件名 | 注册工具 | `inject` | 作用 | 内部 Crate 依赖 |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **`mizar-instructions`** | `AgentInstructions` | `"agentInstructions"` / `"agent-instructions"` | —（不注册工具） | `["systemPrompt"]` | **启动期静态 `AGENTS.md` / `CLAUDE.md` 发现与系统提示词注入**：启动期一次性扫描 `~/.mizar/`（`MIZAR_HOME`）与 `~/.agents/`（`MIZAR_AGENTS_HOME`）以及由 `.git` 项目根到工作区的祖先链；默认候选 `AGENTS.md` / `CLAUDE.md` 与 `.local.md` 变体。同组按去空白 SHA-256 摘要去重、不同内容并存；超预算时**优先淘汰最宽泛的祖先**以保住近目录指令，并在正文做 UTF-8 安全截断。默认 `max_bytes` 65 536、`max_source_bytes` 1 MiB；通过 `ctx.effect` 向 `SystemPrompt` 注入动态段落，运行期不做每步磁盘 `stat`；仅 TUI `/reload` 显式重新发现并替换快照，保持 KV Cache 前缀稳定 | `cordis`、`mizar-agent-loop`、`mizar-session`、`mizar-system-prompt`、`mizar-tools` |

### 4.7 模型特化提示词

| Crate | 服务结构体 | 提供服务名 / 插件名 | 注册工具 | `inject` | 作用 | 内部 Crate 依赖 |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **`mizar-model-prompts`** | `ModelPrompts` | `"modelPrompts"` / `"model-prompts"` | —（不注册工具） | `["systemPrompt"]` | **内置默认 + 用户覆盖的模型特化高权重提示词**：二进制内置官方模型家族模板（如 `deepseek.md`，随 `mizar update` 同步更新），启动时叠加扫描 `$MIZAR_HOME/prompt/*.md`（默认 `~/.mizar/prompt/*.md`，`--isolated` 跳过个人目录但保留内置；单文件上限 `65 536` 字节；用户同名非空文件覆写内置，同名空文件显式屏蔽内置），运行期不做每步磁盘 IO，仅 TUI `/reload` 显式重新扫描以稳住 KV Cache；匹配时对目标模型 ID 取最后一个 `/` 后的末段并转小写，做精确或边界分隔符（`-`/`_`/`.`/`:`/`@`）前缀匹配，多条同时命中时按**最长匹配覆盖**；通过 `ctx.effect` 向 `SystemPrompt` 注入高权重段落（`order = 10`，紧跟 `identity(0)` 之后、高于 `personality(20)` 与 `coding_tools(30)`），以 `<model_instructions id="...">` 包裹 | `cordis`、`mizar-system-prompt` |

### 4.8 上下文分段交接

| Crate | 服务 / 插件结构体 | 提供服务名 / 插件名 | 注册工具 | `inject` | 作用 | 内部 Crate 依赖 |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **`mizar-handoff`** | `HandoffRuntime` | `"handoff"` / `"HandoffRuntime"` | 无（纯被动机制触发，不向主对话暴露 `handoff` 工具） | `["llm", "sessions", "tools", "systemPrompt"]` | 以被动式框架分段交接彻底取代旁路摘要压缩与模型工具：轮前（`agent/prepare-turn`，`priority = -50`）对闲置 ≥ 60 分钟且未封存旧历史 ≥ 20k tokens 的会话执行 0-LLM 原地自动封段（`kind: "idle"`，`handoff.idleSealMinutes` / `handoff.idleSealMinTokens` 可配）；步前先做 cache-aware 去重清理（重复 `read` 与零命中搜索，保护 `SKILL.md` 与 `session://`）；主会话上下文达到 `softTriggerRatio`（默认 75%）且存在未封存对话条目时，在步前直接发起带外单次 LLM 交接请求（私有 `handoff` schema + `ToolChoice::Named("handoff")`，`trigger: "auto-budget"`），避免模型在主对话误调 `handoff` 并保持工具列表稳定；subagent 达到 `hardTriggerRatio`（默认 90%）或带外请求失败/物理溢出（HTTP 400）时直接 0-LLM 紧急交接兜底；`/compact [focus]` 共用同一条带外通道（`trigger: "manual"`）；历史原文继续保留并通过 `read("session://current#index" \| "session://current#<id>[?detail=tools\|full]")` 按需回读；保留 `tools/pre-execute` 写前读护栏（`priority = -100`） | `cordis`、`mizar-agent-loop`、`mizar-llm`、`mizar-llm-retry`、`mizar-session`、`mizar-system-prompt`、`mizar-tools` |

### 4.9 外部 Hooks 与统一插件包（Agent Plugins 1.1）

| Crate | 服务结构体 | 提供服务名 / 插件名 | 注册工具 | `inject` | 作用 | 内部 Crate 依赖 |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **`mizar-hooks`** | `HooksBroker` | `"hooks"` / `"HooksBroker"` | —（不注册工具） | `["tools"]` | **Agent Plugins 1.1 跨进程 Hooks Broker**：按来源管理插件级 `hooks.json`，项目钩子通过 `register_scoped_source` 绑定工作区并在启动进程前复核授权，非 shell 启动（`command` + `args` 分离、仅在 `args` 单次非递归展开 `${PLUGIN_ROOT}` / `${PLUGIN_DATA}`）。项目授权指纹包含参数直接引用或以 `--选项=路径` 引用的现有文件（含插件数据目录中的文件），最小环境变量白名单，stdin 独立任务写入关闭 EOF，stdout/stderr 并发有界读取，硬超时与 Unix 进程组 `killpg` 清理，严格校验封闭输出 JSON（`{}` 判错、非 0 退出码一律失败）。挂载五类事件：`agent/session-start`、`agent/user-prompt-submit`（任一 `deny` 丢弃同次全部上下文）、`tools/pre-execute`（`priority = -50`，`allow` 不跳过人工审批，默认跳过 `nested`）、`tools/post-execute`（前置脱敏后派发，默认跳过 `blocked` 与 `nested`）、`agent/stop`（双段步窗口锁与 `continuation_active` 上限） | `cordis`、`mizar-agent-loop`、`mizar-tools` |
| **`mizar-plugins`** | `PluginManager` | `"plugins"` / `"PluginManager"` | `plugin_manage` | `["tools"]` | **统一 Agent Plugins 1.1 插件包管理器**：依次发现项目默认目录、项目 `plugins.extraPaths`、全局默认目录、全局 `plugins.extraPaths`，同名 ID 保留首个来源。项目额外路径相对工作区根目录解析并受项目信任门控，全局额外路径相对全局配置目录解析；校验 `plugin.json`（容忍 `extensions` 与 `dev.mizar/`，支持可选 `entry` 指向包内 QuickJS 运行时插件脚本，导出 `export default { tools?: [...], events?: {...} }`）；项目级可执行文件（`.mizar/mcp.json`、插件 `plugin.json` / `mcp.json` / `hooks.json` / `entry` 脚本 / 引用脚本）统一经 `mizar_tools::trust::ProjectTrustStore`（`$MIZAR_HOME/project-trust.json`，`canonical_root` + 逐文件 SHA-256 摘要）门控；以 Cordis 可逆句柄分别挂载至 `SkillRegistry`（项目插件 rank `280` 低于 `.agents/skills` `200`，全局插件 rank `520` 低于 `~/.agents/skills` `500`）、`McpManager::register_source`、`HooksBroker::register_source` 与隔离 `rquickjs` 运行时（工具执行与 `agent/user-prompt-submit` / `tools/pre-execute` / `tools/post-execute` 事件，通过 `ctx.tools.<name>` 走完整 `ToolRuntime` 审批管线）；内置 `plugin_manage` 工具（`list` / `validate` / `enable` / `disable` / `reload`）支持 Agent 自检与热挂载；支持 `mizar trust` / `mizar plugins` CLI、TUI `/settings` `[插件]` 开关与 `/reload` | `cordis`、`mizar-agent-loop`、`mizar-hooks`、`mizar-mcp`、`mizar-skills`、`mizar-tools` |

---

## 五、会话持久化与标题管理

| Crate | 插件结构体 | 插件名 | 提供服务名 | `inject` | 作用 | 内部 Crate 依赖 |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **`mizar-session-jsonl`** | `JsonlPersistencePlugin` | `"session-persistence-jsonl"` | `"sessionPersistence"` | 无 | **宽容单会话 JSONL 持久化 + Blob 外置 + OS 内核 `flock` 写租约**：按 canonicalize 后的 `cwd` 分桶存储（`<sessions_dir>/<encoded-cwd>/<YYYYMMDDTHHMMSSZ>_<session_id>.jsonl`），无 `cwd` 归入 `_global`；启动期执行可写探针，初始化/写入失败显式暴露给宿主；**惰性落盘**（空会话不建空文件，首次非空追加或 `fork` 才写盘）；首次写入会话前通过 `<sessions_dir>/.locks/<session_id>.lock` 获取 OS 内核非阻塞文件锁（`File::try_lock` + Unix `dev/ino` 校验），跨进程冲突返回 `PersistenceError::SessionBusy` 且不毒化写线程，进程退出由内核自动释放；`fork` 拒绝重复会话 ID 或覆盖既有文件；用户/上下文/工具图片 base64 经纯 Rust RFC 6234 SHA-256 摘要原子外置到同级 `blobs/<sha256>`（`blob:sha256:<hex>` 引用，缺失仅剔除丢失附件并告警）；Single-Writer 后台线程通过 `mpsc` 顺序追加与 `flush` 同步屏障保障有序落盘并暴露 `last_error`；宽容读取跳过空行/未知记录/崩溃截断尾行且严禁用整数版本号拒开。默认目录 `~/.mizar/sessions`（`MIZAR_SESSIONS_DIR` 可覆盖，设为 `none`/`off`/`memory` 关闭落盘） | `cordis`、`chrono`、`mizar-llm-types`、`mizar-session` |
| **`mizar-session-title`** | `SessionTitleRuntime` | `"session-title"` | `"sessionTitle"` | `["llm", "sessions"]` | **后台异步会话标题自动生成**：订阅 `agent/turn-input`（仅提取 `SessionEvent::User` 消息），首轮输入及每隔 `refresh_interval_turns`（默认 20）轮异步生成 `MMDD｜TYPE｜Topic` 标题（`FEA/DES/FIX/OPT/REL/EXP/DOC/RES`）；自动跳过 `Offline Mock` 并尊重人工 `/rename` 所有权（`TitleSource::Manual`）与并发改名保护；失败静默不重试并保留 `derive_session_title` 兜底清洗标题；提供 `regenerate_now` 供 `/rename` 无参手动重生成 | `cordis`、`mizar-agent-loop`、`mizar-llm`、`mizar-llm-retry`、`mizar-session` |

---

按 ID 查找时用目录版本刷新各桶文件名索引，重名仍按最新会话头仲裁。派生索引在列举会话或退出时合并落盘，不在 JSONL 刷盘屏障前定时写入。Bridge 归档分页与章节冷读首次按宽容读取规则建立可见事件偏移表、全量 `SegmentMeta` 目录与已封存章节行偏移；分页只恢复选中页未剪枝的附件，确保冷读历史时 `<mizar-segments>` 章节目录完整；`load_segments` 直接复用缓存索引、`load_segment` 仅按章节 `seq` 范围定位并跳过图片 blob 解码。最近 8 份目录在进程内复用，至少 1 MiB 的日志还会生成可删除的同名 `.jsonl.offsets-v3` 文件，按日志大小、修改时间及索引自身的 SHA-256 校验，不替代原日志。分页的 `beforeSeq` 使用上一页的 `oldestSeq`：交接检查点在逻辑首位，不按其写入序号排序。其他存储后端可实现 `SessionPersistence::load_history` / `load_segments` / `load_segment`，缺省回退到完整加载。

## 六、Agent 编排与观测

| Crate | 插件 / 服务结构体 | 插件名 / 提供服务 | 作用 | 运行时服务依赖（`inject`） | 内部 Crate 依赖 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **`mizar-agent-loop`** | `AgentLoop` | `"AgentLoop"` / 提供 `"agentLoop"` | **Agent 主循环**：管理[会话信箱](inbox-and-wakeup.md)的 `next_step` 与 `next_turn`，统一处理 `inject`、`steer`、`followup`、维护互斥和按宿主策略自动唤醒。串联「记录用户输入 → 拼装提示词与历史 → 流式调模型 → 执行工具并写回会话 → 直到最终回答」，同一步内重试首字前或仅有思考的瞬时断流，通过 `agent/retry` 通知客户端清理草稿；overflow 交接恢复后按 `session_id` 刷新系统提示词与声明工具；直调工具强制校验当前步公布白名单并独立统计各工具真实耗时（`duration_ms`）；`max_steps` 默认 `None` 不限步数，靠模型收敛、重复守卫与 `CancellationToken` 终止 | `["llm", "tools", "sessions", "systemPrompt"]` | `cordis`、`mizar-llm`、`mizar-llm-retry`、`mizar-session`、`mizar-system-prompt`、`mizar-tools` |
| **`mizar-trajectory`** | `TrajectoryRuntime` + `RepeatToolGuardPlugin` | `"trajectory"`（服务）/ `"repeat-tool-guard"` | **轨迹观测运行时与步级空转守卫**：基于 `mizar-trajectory-core` 模型与检测器提供 `"trajectory"` 服务，订阅会话与 `agent/*` 事件实时采集 `TraceEvent`（广播 `trajectory/anomaly`），支持结构化 `TrajectoryExport`（`mizar exec --trace-out` / `MIZAR_TRACE_OUT`）与可选 `{export_dir}/{session_id}.jsonl` 落盘；`RepeatToolGuardPlugin` 挂载在 `agent/post-tools`（`priority = 20`，位于 `mizar-handoff` 之后），单步所有工具结果落盘后按优先级统一检测同类报错连击、精确重复调用与 `A -> B -> A -> B` 步级振荡，以带冷却与单轮上限的 `ContextNotice`（`<system-reminder>`）提醒模型调整策略，遇 `handoff` 封段自动清零 | 无（全部通过事件订阅接入） | `cordis`、`mizar-agent-loop`、`mizar-llm`、`mizar-session`、`mizar-tools`、`mizar-trajectory-core` |

---

## 七、装配与接入层

| Crate | 插件 / 入口 | 插件名 / 形态 | 作用 | 运行时服务依赖（`inject`） | 内部 Crate 依赖 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **`mizar-agent-spine`** | `AgentSpinePlugin` / `SpinePlugins` | `"agent-spine"` / 提供服务 `"spinePlugins"` | **核心装配套件与模块控制器**：先挂载核心内核服务（含按 `jsonl` feature 与 `sessions_dir` 挂载的 `sessionPersistence`），再按顺序通过 `SpinePlugins`（`SpinePluginsContextExt`）管理内置可选模块（`jobs`、`tools-coding`、`tool-search`、`mcp`、`skills`、`instructions`、`hooks`、`plugins`、`model-prompts`、`trajectory`、`repeat-guard`）的 `Fiber` 生命周期与运行期热启停（`set_enabled`）；对 `llm` / `sessions` / `tools` / `systemPrompt` / `agentLoop` / `spinePlugins` / `codemode` / `handoff` / `session-title` 实施 Gate 2 自保护（严禁禁用；`handoff` 与 `session-title` 的功能开关在配置 `handoff.enabled` / `sessionTitle.enabled` 中控制；未编译或未挂载的受保护模块不报告启用且 `set_enabled` 返回 `UnknownModule`），同时识别 `KNOWN_HOST_EXTENSION_IDS` 12 个官方宿主/TUI 扩展 ID 以避免 `disabledPlugins` 误报未知模块警告。支持 Cargo features（`coding` / `handoff` / `hooks` / `plugins` / `jsonl` / `model-prompts` / `session-title` / `trajectory` / `router`）裁剪（`--no-default-features` 仅拉起核心服务），并将配置加载与路由解析拆分为 `config.rs` + `config/{settings,route}.rs`（提供 `load_mizar_config` / `patch_settings_file` / `persist_string_list_toggle` 原子读写与 `plugins_config` 隔离约束，并自动按「项目 `<workspace>/.mizar/SOUL.md` > 全局 `~/.mizar/SOUL.md`」加载独立人格文件注入 `SystemPrompt` 的 `personality` 段 `order = 20`，不与 64 KiB 项目指令预算竞争，`settings.json` 的 `personality` 字段可覆盖或以空串关闭） | 无（自身负责装配与控制） | `cordis`、`mizar-agent-loop`、`mizar-llm`、`mizar-session`、`mizar-system-prompt`、`mizar-tools` 及按 Cargo features 选配的后端 crate |
| **`mizar-client`** | `FileMentionsPlugin`、`ApprovalGatePlugin` 与宿主运行时模块 | `"file-mentions"` / `"approval-gate"`（前端无关宿主运行时） | **跨端宿主运行时（零 `ratatui` / `termina` / `mizar-tui-ui`）**：供 `mizar-tui` 与外围嵌入式宿主共用。内置两个标准 Cordis 插件——`FileMentionsPlugin`（`mentions`：在 `agent/pre-step` 展开 `@` 文件/目录/图片引用为 `ContextNotice`）与 `ApprovalGatePlugin`（`approval`：在 `tools/pre-execute` 拦截高危工具执行并等待决策）；并提供前端无关运行时子模块：`images`（重导出 `mizar-image` 的共享管线）、`session_view`（只读会话投影/模型选择优先级解析/会话信息报告）、`settings`（设置条目构建、热更新与 `SpinePlugins` 启停原子写回）、`local_bash`（`!` / `!!` 本地 Shell 执行与会话审计）、`events`（核心服务等待、事件订阅与 `LoopClientMsg` / `RunController` 代次控制）以及 `workspace`（`WorkspacePanelSnapshot` 工具/MCP/指令/Git/轨迹聚合） | `FileMentionsPlugin` 依赖 `["llm"]`；`ApprovalGatePlugin` 依赖 `["tools"]`；其余运行时工具按需访问 `agentLoop`、`sessions`、`spinePlugins`、`handoff`、`sessionTitle`、`instructions`、`mcp`、`skills`、`trajectory` | `cordis`、`mizar-agent-loop`、`mizar-agent-spine`、`mizar-client-core`、`mizar-image`、`mizar-instructions`、`mizar-llm`、`mizar-mcp`、`mizar-session`、`mizar-session-title`、`mizar-skills`、`mizar-tools`、`mizar-tools-coding`、`mizar-trajectory` |
| **`mizar-bridge`** | `BridgePlugin`（`mizar bridge` 后端库） | `"mizar-bridge-plugin"` / 无终端 UI 依赖 | **长驻 stdio NDJSON JSON-RPC 2.0 桥接宿主运行时**（零 `ratatui` / `termina` / `mizar-tui-ui`）：复用 `AgentSpinePlugin` 统一装配核心服务与 JSONL 持久化（`--isolated` 时禁用 `plugins` / `hooks` 并关闭 `model-prompts` 与 `instructions` 的全局目录发现），支持 `--tools-mode <none\|coding>` 按需挂载内置工具（`coding` 模式补挂 `JobsPlugin` 与 `CodingToolsPlugin`，避免与连接级 MCP 冲突），挂载 `ToolSearchPlugin`、`CodemodePlugin`、`SkillRegistry` / `SkillsPlugin`、`AgentInstructions`、`SubagentPlugin`、`SchedulePlugin`，并在专属子作用域 `try_scope("bridge-connection")` 下挂载 `BridgePlugin` 与 `McpManager`（`mcp.reload` 同样留在连接作用域内）。恢复唤醒并发送 `bridge.ready` 前等待 Direct 服务完成首轮握手，纯 Codemode 配置允许后台连接。等待期间关闭输入或调用 `runtime.shutdown` 可取消启动。非隔离 Bridge 的 `plugins.reload` 重新读取全局和项目插件设置，解析失败时保留原挂载。按宿主隔离策略继承路由和 `jobs` 策略，跳过 `settings.json` 中的 `handoff` 等项（宿主启动后按需调 `handoff.set_config` / `codemode.set_config` / `hooks.set_config`）；向外部宿主（如 Megrez）暴露 v3.0（`protocolVersion: "3.0"`）53 个正向 RPC（含 `session.*`、`handoff.set_config`、`mcp.{reload,status,add,remove,enable,disable,probe}`、`plugins.{status,reload}`、`trust.{status,approve,revoke}`、`skills.list`、`trajectory.export`、`codemode.set_config`、`hooks.set_config`、`subagent.{list,spawn,send,stop}`、`schedule.{create,list,cancel}`、`turn.*`、`llm.complete`）、25 个推送事件（新增 `subagent.changed` / `schedule.changed`，全链路 `ErrorDiagnostic` / `errorDetail` 与会话级 `secretEnv` 自动脱敏）及反向 `tool.invoke`（支持 `yieldTurn`），支持优雅关闭（先停 `agentLoop`、`schedule`、`subagent`、`jobs`，再卸载 `mcp`）；内部日志脱敏至 `stderr`，`stdout` 独占合法 JSON-RPC 帧 | 注入 `["llm", "sessions", "tools", "systemPrompt", "agentLoop"]`；按需访问 `"handoff"`、`"mcp"`、`"plugins"`、`"hooks"`、`"codemode"`、`"skills"`、`"trajectory"`、`"subagent"`、`"schedule"`、`"llmRouter"` | `cordis`、`futures`、`mizar-agent-loop`、`mizar-agent-spine`、`mizar-codemode`、`mizar-handoff`、`mizar-hooks`、`mizar-instructions`、`mizar-jobs`、`mizar-llm`、`mizar-llm-router`、`mizar-llm-types`、`mizar-mcp`、`mizar-plugins`、`mizar-schedule`、`mizar-session`、`mizar-skills`、`mizar-subagent`、`mizar-system-prompt`、`mizar-tool-search`、`mizar-tools`、`mizar-tools-coding`、`mizar-trajectory` |
| **`mizar-acp`** | `AcpAgent`（`mizar acp` 后端库） | ACP v2 stdio 宿主 / 无终端 UI 依赖 | **原生 ACP v2（Agent Client Protocol v2）stdio JSON-RPC 2.0 宿主**（零 `ratatui` / `termina` / `mizar-tui-ui`）：基于官方 `agent-client-protocol` Rust SDK（`unstable_protocol_v2`）与 `AgentSpinePlugin`（`HostProfile::Acp`）装配，连接级事件投影器与审批钩子统一挂在 `try_scope("acp-connection")` 子作用域，会话级 `mcpServers`（`stdio` / `http`）通过 `isolate("mcp", ...)` 子作用域独立隔离；完整实现 ACP v2 基线 7 方法（`session/new` / `list` / `resume` / `close` / `prompt` / `cancel` / `update`）、异步 Prompt 生命周期（`ForegroundState` 四态/三态机、`idempotencyKey` SHA-256 跨重启幂等、忙碌期 `AgentLoop::steer` 与有序排队）、`ReplayGate`（`replayFrom: start` + `replay_complete` + 实时事件保序缓冲）、`tools/pre-execute` 权限审批（`session/request_permission` + `command`/`tool_call` subject + `$/cancel_request` 精确撤销）、无 `a/` `b/` 绝对路径 `git_patch` 结构化 Diff、Agent 自有只读终端展示流（`terminal_update` / `terminal_output_chunk` + `\r\n` 归一化 + `terminal/cancel` / `tool_call/cancel`）、`configOptions`（`mode` / `model` / `thought_level`）、`availableCommands`（skills + `/compact`）、`session/delete`、`session/set_title`、`auth/status`、`usage_update`、`compaction_update` 与 `session_info_update`；日志脱敏输出 `stderr`，`stdout` 独占 ACP 帧 | 按需访问 `llm` / `sessions` / `tools` / `systemPrompt` / `agentLoop` / `handoff` / `skills` / `llmRouter` | `agent-client-protocol`、`base64`、`chrono`、`cordis`、`futures`、`mizar-agent-loop`、`mizar-agent-spine`、`mizar-handoff`、`mizar-image`、`mizar-jobs`、`mizar-llm`、`mizar-llm-router`、`mizar-llm-types`、`mizar-mcp`、`mizar-session`、`mizar-session-title`、`mizar-skills`、`mizar-system-prompt`、`mizar-tools`、`mizar-tools-coding`、`similar` |
| **`mizar-tui`** | 可执行文件 `mizar`（含 `TuiEmphasisPlugin`） | 终端与无头 CLI 入口 / `"tui-emphasis"` | **薄终端宿主适配器**：解析 CLI 参数并装配 `AgentSpinePlugin`，同时提供交互式 TUI、非交互无头单次执行（`mizar exec` / `-p` / `--prompt-file`）与长驻 JSON-RPC 桥接子命令（`mizar bridge`）。TUI 模式（`runner.rs` + `runner/{event_loop,hyperlink_backend,terminal_io,actions}.rs` 与 `runner/actions/*`）将事件订阅、审批门禁、`@` 引用展开、图片处理、本地 Bash、会话投影与配置热写回全部委托给 `mizar-client` / `mizar-client-core`，自身专注终端 I/O、系统/OSC 5522 剪贴板（`clipboard`）、`mizar-tui-ui` 渲染桥接，以及按 `HostExtensionFlags` 控制 `TuiEmphasisPlugin`（`tui_reply_guidance` 系统提示词挂载）、`FileMentionsPlugin`、`SubagentPlugin`、`SchedulePlugin`、审批钩子与各前端特性开关（若 `disabledPlugins` 包含 `"tui"` 则直接拒绝启动而不进入终端 raw mode），支持欢迎画布、`!` / `!!` 本地 Bash 模式、可取消的 `/compact [focus]` 手动交接、`/resume` 交互式会话选择器与 `/rename [title]` 改名/重生成，以及 `/settings`（`/config`）实时切换；无头 `exec` 模式复用同套装配，支持 `--provider` / `--model` / `--protocol`/ `--base-url` / `--reasoning-effort` / `--max-steps` / `--timeout` / `--isolated`，校验路由与凭据，事件流报告重试；TUI 与无头模式都支持 `--context-window <tokens>`，TUI 的 `/session` 与侧栏使用生效窗口。文本模式保留最终正文，`--output-format json` 仅输出一个 result；`exec --json`、`--ndjson` 和 `--output-format ndjson` 使用下述事件流。私有 `mcp_cli` 模块实现 `mizar mcp {add,remove,list,enable,disable}`（支持 `-l/--local`、`--force`、`--header`、`--bearer-token-env-var`、`--env`、`--cwd`、`--exposure`、`--protocol`、`--timeout-ms`、`--json` 默认脱敏、`--probe` 限并发与总超时握手探测，遵循 `MIZAR_HOME`）。CLI 同时支持 `--workspace/-C`、`--minimal`、`--read-only`、`--tools/-t`、`--exclude-tools/-xt`、`--approve`、`--continue/-c`、`--session/-s ID`、`--resume/-r`（仅 TUI 选择器）、`--no-persist`、`--no-instructions`、`--theme`、`mizar bridge`、`mizar acp`、`mizar update` 与 `mizar install-tools` | `["agentLoop", "sessions", "llm"]`（启动前 `wait_for_services` 探测；`TuiEmphasisPlugin` 注入 `["systemPrompt"]`；按需访问 `spinePlugins`、`handoff`、`sessionTitle`、`skills`、`mcp`、`instructions`、`trajectory`、`llmRouter`、`tools`） | `mizar-bridge`、`mizar-acp`、`mizar-client`、`mizar-subagent`、`mizar-schedule`、`mizar-client-core`、`mizar-tui-ui`、`mizar-agent-spine` 及宿主桥接 crate |

`mizar-tui` 负责 `rg` 和 `fd` 的下载。非隔离交互式 TUI 挂载后在后台并发补齐两个工具。TUI 的 `grep` 通过 `AgentSpineConfig::with_ensure_bin` 复用同一次 `rg` 安装。无头 `exec` 只使用已有工具。`mizar install-tools [--force] [rg|fd ...]` 默认处理两者，显式指定名字可只装一项。`--force` 把指定工具重新安装到托管目录。命令打印来源、路径及 `--version` 输出。

托管工具安装器支持 Apple Silicon Mac 以及 Linux 的 x86_64 和 aarch64，Linux 使用 musl 发行包。安装器从 `releases/latest` 的重定向取 tag。源码构建的 Intel Mac 可通过系统包管理器安装 `rg` 和 `fd`。版本查询失败、下载响应头超过 10 秒、HTTP 错误、慢速或停滞都可触发镜像回退。每次下载限时 120 秒，压缩包和提取的单个二进制各限 64 MiB。安装器用系统 `tar` 在独立暂存目录提取目标文件，运行 `--version`，退出码为 0 且标准输出含非空白内容时才原子替换目标。

| 工具安装环境变量 | 取值及默认行为 |
| --- | --- |
| `MIZAR_OFFLINE` | 设为 `1`、`true`、`yes` 或 `on` 时只查本地，缺失时报告离线状态。 |
| `MIZAR_GITHUB_BASE_URL` | 默认为 `https://github.com`。 |
| `MIZAR_GITHUB_MIRROR` | 默认为 `https://ghfast.top`。镜像请求地址为 `{mirror}/{原始完整 URL}`。设为 `off`、`none` 或空串可关闭。 |
| `MIZAR_BIN_SLOW_BPS`、`MIZAR_BIN_WARMUP_MS` | 默认预热 5,000 毫秒。直连平均速率低于 65,536 字节/秒时，转到已启用的镜像。 |
| `MIZAR_BIN_STALL_MS` | 连续收不到新字节的时限，默认为 8,000 毫秒。 |

`mizar exec` 的 NDJSON 标准输出每行是一条带 `type` 和 `ts_ms` 的 JSON 对象，每行写完即刷新。会话和路由就绪时发送 `session`。`step_start` 和 `step_end` 标记模型调用，`step_end` 给出耗时、首 token 延迟和该步最终尝试的 `usage`。`tool_call` 携带单行脱敏参数预览，最多 512 个字符。`tool_result` 给出调用 ID、工具名、错误状态、单工具真实执行耗时（并行批次中各自独立计时，而非整批墙钟）和图片张数。`retry` 记录尝试次数、等待毫秒数、原因及是否撤销草稿。`handoff` 报告触发原因、结果、段 ID、标题/标签和前后 token 数。

启用持久化时，`result` 在会话写入完成或报告存储错误后输出。`reason`、`exit_code`、`text` 和错误时的 `error` 描述终态。本轮指标包括 `steps`、`duration_ms`、`llm_ms`、`ttft_ms`、`tool_ms`、`tool_calls`、`tool_errors`、`retries`、`handoffs` 和 `usage`。`session_id`、`resumed`、`session_turns`、`session_steps` 和 `session_usage` 对应整个会话。用量分为 `input_tokens`、`output_tokens`、`total_tokens`、`cache_read_tokens`、`cache_write_tokens`、`reasoning_tokens`。`input_tokens` 是未命中缓存的输入，`total_tokens` 合计净输入、缓存读写和输出，推理用量是输出的细分。缓存指标：`cache_hit_rate` 为读缓存占全部输入的百分比，`history_reuse_rate` 按相邻 prompt 较小值加权。无可比数据为 null。首轮、剪枝和交接后重置基线；有缓存活动且缺口超过 1024 才记入 `cache_missed_tokens`，模型变化仅按 provider 与返回的 responseModel（缺省用请求模型 ID）判断。Bridge `agent.usage` 与 `agent.turn_end` 使用 camelCase。输入错误返回 `invalid_request`，启动错误返回 `startup`。

---

### CLI、宿主策略与预算

- 只有 `mizar-tui/src/cli.rs` 解析命令树（clap 4）。Bridge 库只接受 `BridgeCliConfig` / `BridgeToolsMode`，由 `run_bridge` 执行；协议探测仍是 `mizar bridge --protocol-version`。各宿主共用 `mizar-agent-spine::host::assemble_host`，按 `HostProfile` 返回配置和带来源的诊断。InteractiveTui 投递启动通知，HeadlessExec 在配置错误时退出，Bridge 继承路由并单独装配指令服务，复用 `LoadedMizarConfig::apply_instructions_config` 读取指令配置，不套用个人工具、人格、步数或会话目录。
- 项目不能把全局 ask 降为 auto、解除工作区限制或放宽全局工具白名单。审批参数 `--approve` / `--no-approve` 只覆盖本次运行。无头 ask 在 `tools/pre-execute` 拒绝非只读调用，不能靠禁用审批插件绕过。全局工具过滤也作用于恢复的会话策略和嵌套调用。只读模式封闭到 `read`、`grep`、`find`、`codemode`，不装配写工具、默认 MCP 和本地 Bash；显式 `--only-mcp` 才另放行指定命名空间。服务器白名单在连接前同时过滤主配置和插件服务（如 `--only-mcp demo:s`）；禁用 MCP 不等待首轮目录。
- `--isolated` 不加载用户配置、指令、技能与托管二进制，不持久化，即便项目设置了 sessionsDir。项目配置仍生效。资源可独立关闭：`--no-mcp`、`--no-skills`、`--no-mentions`、`--no-instructions`、`--no-persist`。恢复提示使用 `-s ID` 并携带启动限制。
- `CompletionRequest<C>` 由无运行时依赖的类型层定义，`GenerateOptions` 绑定取消令牌。Agent Loop 在固定系统段声明请求预算（含重试），倒数第二次（预算至少 3）临时提醒，最后一次（至少 2）保留工具列表并要求 `ToolChoice::None`。Completions / Responses 发送字符串 none，Messages 发送类型对象。两条临时消息都不入历史；收尾拒绝执行工具，保留模型总结并写入 TurnNotice，返回 MaxSteps。预算 1 的首步仍能执行工具，之后绝不补发请求。
- exec 退出码：成功 0、运行或启动错误 1、用法或输入路径错误 2、MaxSteps / Truncated 3、超时 124、HUP 129、INT 130、断管 141、TERM 143。超时包含 stdin；首次信号取消并刷新结果和轨迹，第二次立即退出。

### TUI 宿主与 UI 的边界

- 全屏历史先按估计行高定位，精排视口和邻近行，回看以消息和行内偏移为锚点。流式表格缓存完整行和列宽，长未闭合块使用分块预览，结束后按完整 Markdown 排版。Git 快照由后台任务合并刷新。

- 每次交互式运行建立 `tui-session` 子作用域，集中回收该会话的订阅与插件。`runner/actions/paste.rs` 在后台读取图片，`runner/event_loop.rs` 最多并发执行两个缩略图任务。UI 在绘制时登记需求，不执行文件 I/O 或解码；嵌入宿主需要取出 `ImagePreviewStore::next_job()`，后台执行后将结果交给 `complete`，返回 true 时重绘。
- Rust 接入迁移：`AppState` 的屏幕与滚动字段移至 `viewport`，统计与动画移至 `metrics`，命中区域与缓冲移至 `frame`，版本计数移至 `revisions`。例如 `app.scroll_from_top` 改为 `app.viewport.scroll_from_top`。原 `markdown` 中的 Diff 公开接口仍可用。处理 `AppAction` 的宿主应处理新增的 `PastePathCandidate(String)`，未识别时保留原文。

## 八、依赖拓扑简图

```text
┌─ 前端与跨端宿主接入层 ──────────────────────────────────────────────────────────┐
│  crates/mizar-tui (CLI + 终端宿主适配)        外围宿主直嵌（无头 / 外部应用）   │
│    ├─► crates/mizar-tui-ui                          │                           │
│    │     └─► mizar-client-core / mizar-llm-types / mizar-trajectory-core        │
│    ├─► crates/mizar-bridge（长驻 stdio JSON-RPC 2.0 桥接，零终端 UI 依赖）      │
│    ├─► crates/mizar-acp（原生 ACP v2 stdio 宿主，零终端 UI 依赖）               │
│    └────────────────────────┬───────────────────────┘                           │
│                             v                                                   │
│  crates/mizar-client（前端无关宿主运行时：零 ratatui / termina / mizar-tui-ui）│
│    ├─► crates/mizar-client-core ──► mizar-llm-types                             │
│    └─► crates/mizar-agent-spine（feature-gated 装配层 + spinePlugins）          │
└─────────────────────────────┬───────────────────────────────────────────────────┘
                              v
┌─ 编排与观测层 ─────────────────────────────────────────────────────────────┐
│  mizar-agent-loop      mizar-trajectory ──► mizar-trajectory-core          │
│  (agentLoop)         (trajectory + repeat-tool-guard)                      │
│  mizar-session-jsonl (sessionPersistence) │ mizar-session-title (sessionTitle) │
└───────────────────────────────┬────────────────────────────────────────────┘
                                v
┌─ 工具与上下文管理插件层 ───────────────────────────────────────────────────┐
│  coding: mizar-tools-coding / mizar-jobs / mizar-tool-search / mizar-codemode │
│  extra : mizar-mcp / mizar-skills                                          │
│  ctx   : mizar-handoff / mizar-instructions / mizar-model-prompts          │
└───────────────────────────────┬────────────────────────────────────────────┘
                                v
┌─ 基础服务与模型层 ─────────────────────────────────────────────────────────┐
│  mizar-llm (llm) ──► mizar-llm-types                                       │
│  mizar-llm-router ──► mizar-llm-http + completions/responses/messages/mock │
│  mizar-llm-retry │ mizar-session │ mizar-system-prompt │ mizar-tools       │
└───────────────────────────────┬────────────────────────────────────────────┘
                                v
        [ cordis 微内核：Context / Fiber / effect / 五种事件分发 ]
```

**编译隔离边界**：
- 终端 I/O 统一使用 `termina` 0.4：`mizar-tui-ui` 管理同步终端模式与启动探测；`mizar-tui` 在后台线程等待 `EventReader` 就绪，终端断开时结束事件循环并刷新会话。交互界面使用全屏视口。Linux 文本控制台（`TERM=linux` 或直接连接 `/dev/ttyN`）默认英文、自动主题使用 ANSI 16 色，跳过图形、主题和增强键盘协议探测。可用 `MIZAR_TUI_LANG=en` 或 `zh` 指定界面语言，不改变消息内容。`ratatui` 与 `ratatui-image` 禁用默认后端，宿主直接实现支持 OSC 8 的 `Backend`。
- `mizar-client-core`、`mizar-tui-ui`、`mizar-llm-types`、`mizar-trajectory-core`、`mizar-image` 均不依赖 `tokio`、`cordis`、`reqwest`、`rquickjs`（其中 `mizar-client-core` **亦禁止**依赖 `ratatui` / `termina`）；修改 UI 状态、渲染或交互逻辑时，只需重编极轻量的 `mizar-tui-ui` 与薄宿主 `mizar-tui`。
- `mizar-client`、`mizar-client-core`、`mizar-bridge` 与 `mizar-acp` **严禁引入 `ratatui`、`termina` 或 `mizar-tui-ui`**，确保外围宿主直嵌、无头桥接与 ACP v2 模式零终端依赖。

---

## 九、配置字段速查

全局 `~/.mizar/` 与项目 `<workspace>/.mizar/` 会按目录顺序叠加，后者覆盖前者（`excludeTools`、`customDirs` 与 `disabledPlugins` 是合并/追加而非覆盖）。目录可用 `MIZAR_HOME` 改写。Spine 与 MCP 使用 `mizar_tools::config` 统一解析目录和环境变量。TUI `/settings` 在启动时有项目设置文件就写项目，否则写全局，面板显示目标；`/reload` 会重新读取并应用全部字段，删除字段恢复默认值，CLI 显式参数继续优先于配置。模块只增删当前 ID，项目不能启用全局禁用的模块。

`settings.json`（`SettingsConfig`，camelCase，全部字段可选）：

| 字段 | 类型 | 作用 |
| :--- | :--- | :--- |
| `defaultProvider` / `defaultModel` | string | 默认提供方与模型（TUI `/settings` `[运行]` 可修改并同步切换当前会话） |
| `reasoningEffort` | string | 思考强度 `off`、`low`、`medium`、`high`、`xhigh`、`max` |
| `maxSteps` | number | 单轮工具步数上限，省略则不限 |
| `personality` | string | 在身份定位之后插入用户指定的沟通风格。省略、空串和纯空白均占 0 字节 |
| `toolsPreset` | `minimal` / `minimal-coding` / `all` / `read-only` / `readonly` | 默认 `minimal`，可用 `--minimal` 或 `--read-only` 覆盖项目配置 |
| `tools` | string[] | 工具白名单（支持 `*` 通配） |
| `excludeTools` | string[] | 工具黑名单（支持 `*` 通配，多级目录累加） |
| `disabledPlugins` | string[] | 声明式屏蔽内置可选 Cordis 模块 ID 或官方客户端/TUI 扩展 ID（全局 + 项目合并去重排序；支持 TUI `/settings` `[插件]` 运行期热启停并原子回写；受保护核心服务忽略并告警） |
| `restrictToWorkspace` | bool | 将文件工具限制在工作区内（**默认 `false`**） |
| `sessionsDir` | string | JSONL 会话持久化目录；等价环境变量 `MIZAR_SESSIONS_DIR`（`none` / `off` / `memory` 关闭） |
| `codemode` | object | `onlyMode`（默认 `false`，TUI `/settings` `[运行]` 可切换）/ `maxWorkers` / `timeoutMs` |
| `toolSearch` | object | `autoEnable` / `defaultLimit` |
| `skills` | object | `enabled` / `customDirs` / `bundledDir` / `catalogDescriptionMaxLength` / `disabled`（按 Skill 名禁用，TUI `/settings` `[Skills]` 可切换） |
| `instructions` | object | `enabled` / `candidates` / `localCandidates` / `projectRootMarkers` / `maxBytes` / `maxSourceBytes` |
| `handoff` | object | `enabled` / `autoHandoff` / `defaultContextWindow`（未知模型默认窗口 `128000`）/ `maxContextTokens`（可选软上限，默认 `null`）/ `softTriggerRatio`（默认 `0.75`）/ `hardTriggerRatio`（默认 `0.90`）/ `idleSealMinutes`（默认 `60`，`0` 关闭 0-LLM 闲置自动封段）/ `idleSealMinTokens`（默认 `20000`）/ `supersedeReads` / `dropUseless` |
| `jobs` | object | `enabled`（默认 `true`）/ `notify`（`"wakeup"` 默认，忙时注入、空闲唤醒，宿主禁止唤醒时静默；可选 `"quiet"` / `"off"`）/ `maxConsecutiveWakes`（默认不封顶，项目省略时继承全局值，显式 `null` 清除上限）/ `inlineOutputBytes`（默认 `2048`，`0` 关闭内联）/ `promoteOnTimeout`（默认 `true`，前台 `bash` 超时后原地转后台；服务或名额不可用时回退原超时终止） |
| `sessionTitle` | object | `enabled`（默认 `true`）/ `model`（可选 `provider/model`，省略则跟随当前会话模型）/ `thinkingLevel`（默认 `"low"`） |
| `hooks` | object | `enabled` / `timeoutMs` / `maxStdoutBytes` / `maxStderrBytes` / `runNestedToolCalls`（Agent Plugins `hooks.json` 外部进程生命周期钩子） |
| `plugins` | object | `enabled`（默认 `true`，`false` 时卸载 `plugin_manage` 且不挂载插件）/ `includeProjectPlugins` / `includeGlobalPlugins` / `extraPaths`（全局默认可信、项目须审批）/ `disabledPlugins` / `componentFilters`（`skills` / `mcp` / `hooks` / `js`） |
| `ui` | object | `theme` / `interactionMode`（默认 `copy-friendly`，可选 `normal`） / `showThinking` / `verboseExpanded` / `logLevel`（默认 `error`，可选 `hidden` / `error` / `warn`） / `sidePanelOpen` / `mouseCapture` / `approvalMode`（可通过 TUI `/settings` 交互修改并自动保存） |

### 客户端宿主与 TUI 扩展模块 ID（`disabledPlugins`）

`mizar-agent-spine` 在 `KNOWN_HOST_EXTENSION_IDS` 中登记了以下 **12 个官方客户端宿主与 TUI 扩展模块 ID**。`SpinePlugins::initialize` 会将其识别为合法已知扩展（不触发未知模块告警或启动错误），由 `mizar-client-core::HostExtensionFlags::from_disabled_plugins`、`mizar-tui-ui::TuiFeatures` 及客户端宿主按开关控制挂载：

| 扩展 ID | 常量名（`mizar-client-core`） | 作用域 | 受 `"tui"` 级联 | 控制的能力与禁用效果 |
| :--- | :--- | :--- | :--- | :--- |
| `file-mentions` | `PLUGIN_FILE_MENTIONS` | 跨端宿主扩展 | ✗ 独立 | `mizar-client::FileMentionsPlugin`（在 `agent/pre-step` 自动展开用户输入中的 `@` 文件/目录/图片引用并注入 `ContextNotice`） |
| `subagent` | `PLUGIN_SUBAGENT` | TUI 子代理 | ✓ | 禁用时停止子代理并撤销工具。 |
| `schedule` | `PLUGIN_SCHEDULE` | TUI 定时提醒 | ✓ | 禁用时清理未触发的提醒和未领取的投递。 |
| `local-bash` | `PLUGIN_LOCAL_BASH` | 跨端宿主扩展 | ✗ 独立 | 本地 `!`（进上下文）/ `!!`（仅本地展示）Shell 命令模式与 `mizar-client::local_bash` 执行 |
| `approval-gate` | `PLUGIN_APPROVAL_GATE` | 跨端宿主扩展 | ✗ 独立 | `mizar-client::ApprovalGatePlugin`（`tools/pre-execute` 高危工具审批拦截与决策桥接） |
| `tui` | `PLUGIN_TUI` | 终端宿主总开关 | 总开关 | 控制交互式 `mizar-tui` 工作台启用，并**级联关闭全部 6 个 `tui-*` 子扩展**（不影响 `file-mentions` / `local-bash` / `approval-gate` 等跨端核心能力） |
| `tui-emphasis` | `PLUGIN_TUI_EMPHASIS` | 终端 UI / 提示词 | ✓ 级联关闭 | `mizar-tui::TuiEmphasisPlugin` 注入 `tui_reply_guidance` 系统提示词与 `pi-emphasis` 回复视觉语法渲染（禁用后不再向模型注入终端胶囊/图标引导规则） |
| `tui-side-panel` | `PLUGIN_TUI_SIDE_PANEL` | 终端 UI 扩展 | ✓ 级联关闭 | 右侧四页签分栏面板（`Context` / `Files` / `Tools` / `Stats`、`Ctrl+B`、分割线拖拽与侧栏/Git 采样） |
| `tui-timeline-rail` | `PLUGIN_TUI_TIMELINE_RAIL` | 终端 UI 扩展 | ✓ 级联关闭 | 2 列语义对话时间轴导轨、顶部吸顶回合提示与导轨点击跳转 |
| `tui-trajectory-view` | `PLUGIN_TUI_TRAJECTORY_VIEW` | 终端 UI 扩展 | ✓ 级联关闭 | `Ctrl+T` / `/trace` 全屏三泳道轨迹分析场景（WaveBand + Timeline/Hotspots + Inspector） |
| `tui-selection` | `PLUGIN_TUI_SELECTION` | 终端 UI 扩展 | ✓ 级联关闭 | 全屏应用级鼠标文本选区（字符/词/行粒度、多栏围栏复制） |
| `tui-clipboard` | `PLUGIN_TUI_CLIPBOARD` | 终端 UI 扩展 | ✓ 级联关闭 | `Ctrl+V` 系统剪贴板、SSH OSC 5522 图片/文件/文本读取粘贴和终端图片路径自动识别（关闭后仍可粘贴纯文本） |

> **无头 / 外围宿主直嵌说明**：外围宿主内置 Mizar 时，只需在配置中设置 `disabledPlugins: ["tui"]`，即可一键级联禁用全部 `tui` 与 `tui-*` 终端扩展（含终端 `tui_reply_guidance` 系统提示词注入），同时完整保留 `file-mentions`、`local-bash`、`approval-gate` 以及后端 `AgentSpinePlugin` 全部核心能力。

`models.json` 为 `RouterConfig`（`providers` 映射），字段细节见 `crates/mizar-llm-router/src/config.rs` 顶部注释；`mcp.json` 使用标准 `mcpServers` 结构，保留兼容字段 `autoEnableCodemode`（`codemode` 已常驻激活，不再影响激活状态）以及每个 Server 的 `exposure` 与 `toolExposure`。

> **注意**：`restrictToWorkspace` 默认关闭且 `TuiConfig::approval_mode` 默认为 `Auto`，即开箱状态下 `bash` / `write` / `edit` 可触达工作区外路径且无审批弹窗；需要沙箱感时请显式开启 `restrictToWorkspace` 并搭配 `--approve`（或通过 `/settings` / `/approval ask` 运行期开启审批）。
