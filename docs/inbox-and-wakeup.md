# 会话信箱、驱动原语与后台任务主动唤醒

已实现。本文说明 `AgentLoop` 的会话信箱与唤醒规则。[后台任务运行时](background-jobs.md) 介绍 Bash 与 job 工具协议，[用户故事](stories.md) 记录验收步骤。

---

## 1. 背景与总体边界

`AgentLoop` 统一管理输入排队、步间合并和空闲唤醒。`mizar-jobs` 在任务结算时投递消息，宿主决定允许哪些会话启动新回合。

### 长期架构边界

按[Cordis 范式](cordis-paradigm.md)和分层生长原则，明确以下边界：

- `mizar-jobs` 负责后台进程，`mizar-subagent` 管理独立子会话，`mizar-schedule` 管理单次与周期提醒。三者都向 `mizar-agent-loop` 的会话信箱投递消息。
- **不保留向后兼容**：旧的 `SteerInput`、`EVENT_AGENT_STEER`、`EVENT_AGENT_STEER_RETURNED`、`RunController::deferred_prompt` 等过渡结构直接由新信箱原语替代并删除，不留双轨兼容层。
- **遵循 crate 依赖红线**：`mizar-client-core`、`mizar-tui-ui`、`mizar-llm-types`、`mizar-trajectory-core`、`mizar-image` 保持零 `tokio` / `cordis`；`mizar-client` 与 `mizar-bridge` 保持零终端 UI 依赖。

---

## 2. 信箱对齐（`mizar-agent-loop`）

### 2.1 双队列模型

`AgentLoop` 在每个 `SessionSlot` 中维护一份内存信箱（随会话卸载或进程退出释放；信箱本身不单独落盘，消息被消费时落盘为常规 `SessionEvent`）：

| 队列 | 消费时机 | 用途 |
| --- | --- | --- |
| `next_step` | 1. 新回合进入 Step 1 之前（排空空闲期残留）；<br>2. 当前回合的工具批次执行完之后；<br>3. `calls.is_empty()` 准备收尾之前 | 用户插话（`steer`）、忙时插件通知（`inject`）、`quiet`/超预算降级后的静默通知 |
| `next_turn` | 当前回合完全结束并完成 `flush` 之后，或会话处于 `Idle` 状态时立即开启新回合 | 用户排队提示词、空闲时的任务完成唤醒（`followup`）、撞上收尾窗口顺延的 `steer` |

新回合首步落盘顺序（显式 `run_with_report` 与托管 Driver 行为完全一致）：
- 若 `next_step` 中存在空闲期积压的 `ContextNotice`（例如 `quiet` 或降级通知），且本轮入口为 用户输入，**先按到达顺序落盘积压的 `ContextNotice`，再落盘本轮 `User` 消息**（还原“任务先结束、用户后提问”的真实时间序，且绝不插在未配对的 `ToolCall` / `ToolResult` 之间）。
- 若本轮入口本身就是 插件消息（由 `followup` 唤醒），先落盘入口通知，再顺带排空 `next_step` 中同批积压的插件通知，合并进首步一次发给模型。

### 2.2 消息模型与落盘映射

```rust
pub type InboxMessageId = String;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InboxLane {
    NextStep,
    NextTurn,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MessageSource {
    /// 人类用户输入：可打断 `job.wait`，消费时重置连续唤醒预算，落盘为 `SessionEvent::User`。
    User,
    /// 插件或运行时合成消息：不打断 `job.wait`，不重置唤醒预算，落盘为 `SessionEvent::ContextNotice`。
    Plugin {
        kind: String,
        summary: Option<String>,
    },
}

#[derive(Debug, Clone)]
pub struct InboxMessage {
    pub id: InboxMessageId,
    pub source: MessageSource,
    pub text: String,
    pub images: Vec<ImageAttachment>,
    pub metadata: Option<Value>,
    /// 仅当该消息作为新回合入口时生效，用于覆盖会话默认路由/步数限制。
    pub run_options: Option<RunOptions>,
}
```

显式输入走 `TurnMode::New`，信箱入口走 `TurnMode::Inbox`，恢复走 `TurnMode::Resume`。新回合按消息来源区分处理。

- `MessageSource::User` 在新回合执行 `EVENT_AGENT_PREPARE_TURN`（文件提及、技能等），写入用户消息并广播 `EVENT_AGENT_TURN_INPUT`。
- `MessageSource::Plugin` 直接写入 `SessionEvent::ContextNotice`，跳过用户预处理与自动标题。模型投影为带来源的 `Message::Context`。适配器在原位置发送带 `<context-notice>` 标签的普通内容。来源只用于描述，不授予指令权限。
- `SessionTraceEvent::TurnStart.plugin` 标识插件回合。恢复检查只扫描本轮，普通会话中的技能目录、文件引用等通知不能充当回合入口。恢复复用原回合编号和已提交的工具结果。

同时扩展回合生命周期事件，使外围宿主（如 TUI 与 `mizar-bridge` 后端对接的 `megrez bot` 等外围应用）无需靠外部调用方猜测回合来源：
- `AgentTurnStartEvent` 携带 `trigger`（`User`、`Resume` 或 `Wakeup`）和可选 `wake_source`。TUI 根据插件来源显示处理状态。
- `AgentTurnEndEvent` 统一携带 `text`、`steps`、`usage`、`last_step_outcome`、`can_resume` 以及失败时的脱敏 `error_detail`，覆盖人类回合与自动唤醒回合的完整收尾信息。

### 2.3 信箱事件协议

消息立即可消费。每个会话在同一把槽锁内记录队列变化和待发事件，由一个调用方在锁外依次派发。即使回调重入，同一 ID 的 `inserted` 也先于 `claimed` 或 `discarded`。

| 事件名 | 载荷关键字段 | 消费方与语义 |
| --- | --- | --- |
| `agent/inbox-inserted` | `session_id`, `message_id`, `lane`, `source`, `preview` | `mizar-jobs` 仅在 `lane == NextStep && source == User` 时唤醒并打断 `job.wait`；UI/Bridge 可用于展示排队计数 |
| `agent/inbox-deferred` | `session_id`, `message_ids` | 收尾时未消费的用户插话按列出的顺序移到 `next_turn` 队首。沿用原 ID，暂停状态保持不变。 |
| `agent/inbox-claimed` | `session_id`, `message_id`, `source`, `turn` | 消息真正写入 `Session` 并进入模型上下文时广播；`mizar-jobs` 在 `source == User` 时清零该会话的连续唤醒计数 |
| `agent/inbox-discarded` | `session_id`, `message_ids`, `reason` | 主动撤回（`Removed`）、取消清空（`Cancelled`）或会话关闭（`SessionClosed`）时广播 |

### 2.4 撤回、退回与取消

- **精准撤回**：`AgentLoop::remove_inbox_message(&self, session_id: &str, message_id: &str) -> bool`。从 `next_step` 或 `next_turn` 中移除尚未被消费的消息，并广播 `agent/inbox-discarded (Removed)`。
- **步前落盘语义**：回合内消费 `next_step` 或新回合入口消费 `next_turn` 时，先从信箱取出、同步追加到 `Session`、再广播 `agent/inbox-claimed`。一旦写入 `Session` 便由持久化历史负责，不再退回信箱；尚未被取出的排队消息仍保留在信箱中。
- **取消语义**：`AgentLoop::cancel(&self, session_id: &str, keep_inbox: bool) -> bool`：
  - 取消当前 `Running` 或 `Maintenance` 令牌；
  - `keep_inbox == false` 时同时清空 `next_step` 与 `next_turn`（广播 `agent/inbox-discarded (Cancelled)`）并暂停自动执行；
  - `keep_inbox == true` 时保留未消费消息并暂停自动执行。用户新输入或显式恢复后继续。空闲且没有待处理消息时取消返回 `false`，不影响后续唤醒。

---

## 3. 补齐原语（`mizar-agent-loop`）

### 3.1 会话状态机（`SessionSlot`）

每个会话在 `AgentLoop` 中按四态流转。`SlotLease` 按代次释放独占权，旧任务退出不会覆盖新回合的状态。

```text
Idle ──(run / wake)─────────▶ Running
  │                              │
  │◀─────────────────────────────┘ 结束并刷盘
  │
  ├──(run_maintenance)──────▶ Maintenance
  │                              │
  │◀─────────────────────────────┘ 维护结束后检查 next_turn
  │
  └──(close_session)────────▶ Closed (拒绝一切新投递，清空信箱)
```

关键不变量：
- **单回合独占与会话代次绑定**：每个 `SessionSlot` 绑定 `Weak<Session>` 与单调递增的会话代次，同一会话任意时刻最多只有一个 `Running` 或 `Maintenance` 活动。`EVENT_SESSION_UNLOADED` 仅清理已退休实例，不按字符串 ID 误杀重载后的新会话实例。
- **收尾原子裁决**：在 `calls.is_empty()` 准备结束当前回合时，在锁内原子检查 `next_step`：
  - 若 `next_step` 非空：一次性取出全部累积消息，逐条落盘并广播 `agent/inbox-claimed`，**拦截回合结束并进入下一步**（同一批结束的多个后台任务只花 1 步，不拆成多轮）。
  - 若 `next_step` 为空：关闭当前回合的步间接收窗口，提交 `TurnEnd` 与 `session.flush_async()`。
- **维护互斥与唤醒**。`run_maintenance` 同步预占会话槽，TUI 的 `/compact`、`!` 和 `!!` 在派发任务前就能阻止并发回合。维护期间输入进入 `next_turn`，维护结束再检查队列与唤醒策略。
- 取消开始后关闭步间窗口。新插话与排队输入进入下一轮，等待旧回合收敛。已有消息留在信箱，取消后新到的用户指令可以重新激活会话。
- 错误、取消、步数耗尽或存在未配对工具调用时暂停自动续跑。用户显式恢复或提交新指令后，先为未确认的工具调用补录中断结果，再提交新上下文。
- 显式回合与 Driver 共用收尾流程。先记录结束轨迹并等待刷盘，再释放会话槽或为下一轮预占，最后广播结束事件。若正常回合刷盘失败，结束事件携带错误诊断。
- **Cordis 异步生命周期清理**：`AgentLoop` 通过 `ctx.effect("agent-loop.drivers", Cleanup::async_fn(...))` 托管后台 Driver 任务集合，并暴露 `AgentLoop::shutdown()`。停机顺序写死为：先关闭全局唤醒准入、取消并排空所有托管 Driver，再调用 `jobs.shutdown()` 回收后台进程，避免停机死锁或卸载期僵尸唤醒。

### 3.2 投递与唤醒原语

| 调用 | 可接收步间消息时 | 其他时机 |
| --- | --- | --- |
| `inject` | 进入 `next_step` | 同样排入 `next_step`，等待外部激活 |
| `try_inject_step` | 进入 `next_step` 并返回真 | 返回假，无消息和事件。ACP 继续按请求顺序排队 |
| `steer` | 进入 `next_step`，用户插话可打断等待 | 进入 `next_turn` 并请求唤醒 |
| `followup` | 进入 `next_turn` | 同样进入 `next_turn` 并请求唤醒 |
| `inject_or_followup` | 进入 `next_step`，返回 `Injected` | 插件在暂停期间静默排队。其他情况按预算选择 `Woke` 或 `QueuedQuiet` |
| `try_wake` | 不启动额外回合 | 空闲时检查 `next_turn`、暂停状态、恢复点和宿主策略 |

`Closed` 拒绝新消息。用户提交的新指令或显式恢复能解除暂停。插件通知和切换前台不会解除暂停。

### 3.3 空闲 Driver 与宿主唤醒策略（`WakePolicy`）

当 `steer`、`followup`、`inject_or_followup` 或 `try_wake` 请求唤醒空闲会话时，Driver 按以下规则启动。

1. 检查宿主配置的 `WakePolicy`（通过 `AgentLoopConfig` 或宿主注册的策略闭包 `can_wake(session_id) -> bool` 判定是否允许立即拉起）：
   - **允许时**：在 `AgentLoop` 托管的任务集合中异步拉起该会话的驱动循环，依次从 `next_turn` 弹出消息执行回合（每轮进入 Step 1 前按第 2.1 节顺序排空 `next_step` 残留），直到 `next_turn` 与 `next_step` 排空或遇到取消/错误。
   - **不允许时**，消息保留在 `next_turn`。宿主在条件满足时调用 `agent_loop.try_wake(session_id)`，例如 TUI 切回该会话时。
2. **默认 `RunOptions` 解析顺序**：
   - 优先使用该 `InboxMessage.run_options`；
   - 缺失字段回落到 `session.latest_selection()`（`provider` / `model` / `reasoning_effort`；若历史 provider 或其模型已不可用，则整体回落到当前默认路由）；
   - 再回落到 `AgentLoop` 的运行时默认路由（初值来自 `AgentLoopConfig`，支持宿主经 `set_default_route` 随 `router.reload` 动态更新）及 `max_steps` / `max_tokens` / `temperature`。
3. **工具环境兜底**：驱动启动前通过 `sessions.get_loaded(session_id)` 确认会话仍驻留；若需要恢复头信息 `cwd`，沿用现有会话加载时的 `ToolRuntime` 配置同步路径。

### 3.4 四大宿主对接矩阵

| 宿主 | `WakePolicy` | 对接方式与清理项 |
| --- | --- | --- |
| TUI | 仅当前会话 | 切走时保留有任务、活动回合或信箱消息的会话。后台通知显示待处理标记，切回后调用 `try_wake`。用户输入走 `steer` 或 `followup`，手动交接和本地 Bash 走 `run_maintenance`。 |
| Bridge | 所有已加载会话 | `turn.run` 和 `turn.resume` 预占会话槽后返回 `runId`，忙时拒绝。插话和排队分别用 `turn.steer`、`turn.followup`，按 `messageId` 追踪信箱事件。`turn.cancel` 保留信箱。统一监听 `agent.turn_start` 和 `agent.turn_end`，Driver 回合的 `runId` 为 `null`。 |
| ACP | 禁止空闲唤醒 | 请求显式驱动回合。将 `wakeup` 降为 `quiet`，保留忙时注入与显式关闭。 |
| `mizar exec` | 禁止空闲唤醒 | 同样限制唤醒，单次执行后依次关闭 AgentLoop 与 jobs。 |

---

### 3.5 交互式 TUI 的操作与生命周期

输入框上方按需显示插话、下一轮各一行和一行任务概览。点击子代理、后台任务或提醒数量打开对应面板。底部状态栏根据当前回合来源显示运行状态，并在空间足够时提示可用操作。未读通知按会话计数，切回时只唤醒未暂停的会话。

- **消息**。运行中按 Enter 排入下一轮，Ctrl+Enter 在步间插话。空草稿按 ↑ 展开，Enter 撤回编辑，Del 丢弃，Ctrl+Enter 将选中的下一轮消息改成插话，Alt+↑ 撤回最近一条。若已经领取，操作失败且不会再次发送。模型回答中断时，空输入框按 Enter 恢复可恢复的回合。
- 要继续子会话，请在父会话中使用 `/agents` 或 `subagent` 工具的 `send` 操作。Bridge 客户端调用 `subagent.send` 时传入父会话的 `sessionId` 和子会话的 `id`。普通 `/resume`、`--session`、ACP 恢复入口和 Bridge 的 `turn.run`、`turn.resume`、`turn.steer`、`turn.followup` 都会拒绝子会话 ID。Bridge 也禁止对该 ID 调用 `session.configure`、`session.set_tool_policy` 和 `tools.set_session_active`，子代理的工具权限由父会话派生。归档状态取最后一轮的结束原因，缺少结束记录时显示为已中断。
- **子代理**。输入 `/agents 检查 README 中的运行说明` 启动只读子代理。`/agents` 打开列表，N 新建，Enter 看详情，M 向选中的代理追问，K 后按 Y 停止。代理使用独立持久化的子 `Session`（`owner_session_id` / `root_session_id`），默认隐藏于用户会话列表、不继承父历史，仅可使用父会话允许的内置只读文件工具（`read`、`grep`、`find`）。创建或追问时，若父会话开放 `codemode`，子代理也能在沙箱内批量查询并筛选结果。启用 `codemode.onlyMode` 后只向子代理模型声明 `codemode`。沙箱沿用子会话的工具白名单，超长输出在内存中截断。无常驻协程，统一经 `agentLoop.followup` 按需唤醒；支持 `spawn` 时可选指定 `<provider>/<model>` 与 `reasoningEffort`（换模型重置继承档位，严格校验不静默降级）。每个父会话最多同时运行 128 个子代理（空闲不占槽位），切换前台父会话不会阻断已启动子代理完成排队追问，父会话卸载时会同步关闭并卸载所属子会话以释放写锁与内存。父会话接收最多 8192 个字符的报告或脱敏错误诊断；子代理不暴露手动 `handoff` 工具，保留运行时溢出/自动压缩保护并跳过 `idle_seal`。
- **定时提醒**。`/schedule 5m 检查编译结果` 设置一次提醒，`/schedule every 1h 汇总进度` 每小时提醒一次。支持整数 `s`、`m`、`h`、`d`。最短延迟 1 秒，最短重复间隔 10 秒，最长 366 天。每个会话同时最多 32 个提醒。每个计划只保留一条未领取消息，跨过多个周期不补发积压。`/schedule` 面板用 N 新建、Enter 查看、K 后按 Y 取消。
- **宿主**。交互式 TUI 和 Bridge 都挂载这两个插件。Bridge 在等待 Direct MCP 首轮目录后恢复会话唤醒，宿主可通过 `subagent.*` 与 `schedule.*` RPC 管理任务。模型工具分别为 `subagent`（`spawn` / `send` / `list` / `status` / `stop` / `models`，`prompt` 为统一指令字段）和 `schedule`（`create` / `list` / `cancel`）。工具调用受会话工具策略和审批约束。切换会话不会停止正在执行的子代理或计时器。退出、卸载会话或通过 `disabledPlugins` 禁用对应插件会清理任务。提醒不跨进程恢复；子代理会话已持久化，重启后可经 `list` / `send` 按 ID 继续追问，已经领取的通知随父会话保存。自动唤醒会发起模型请求，`jobs.maxConsecutiveWakes` 只限制 Bash 作业。

## 4. 对齐 jobs（`mizar-jobs`）

### 4.1 通知模式与配置（对齐 DeepSeek Harness）

扩展 `JobsSettings`（[settings.rs](../crates/mizar-agent-spine/src/config/settings.rs)）与 `JobsConfig`（[lib.rs](../crates/mizar-jobs/src/lib.rs)）：

```json
{
  "jobs": {
    "enabled": true,
    "notify": "wakeup",
    "maxConsecutiveWakes": null,
    "inlineOutputBytes": 2048,
    "promoteOnTimeout": true
  }
}
```

- `JobNotificationMode`：`Off` | `Quiet` | `Wakeup`；**默认 `"wakeup"`**（TUI / Bridge 启用空闲唤醒，ACP / `mizar exec` 由宿主 `WakePolicy` 自动限制为不拉起空闲回合，等效 `Quiet`）。
- `max_consecutive_wakes` 限制每个会话连续由后台任务唤醒的回合数，默认不限。项目配置省略该字段时继承全局值，显式写 `null` 时清除上限。启动和 `/reload` 使用相同规则。
- `inline_output_bytes: usize`：默认 **`2048`** 字节，`0` 表示从不内联正文。
- `promote_on_timeout: bool`：默认 **`true`**，控制普通前台 `bash` 超时后是否原地转为后台任务（见 4.5 节）。

### 4.2 结算事实与精确去重

扩展 `JobSettlement` 与 `JobEventPayload`（[registry.rs](../crates/mizar-jobs/src/registry.rs)）：

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettleCause {
    Producer,
    Killed,
    TimedOut,
    Teardown,
}

pub struct JobSettlement {
    pub exit_code: Option<i32>,
    pub signal: Option<String>,
    pub output_incomplete: bool,
    pub orphaned: bool,
    pub stop_reason: Option<StopReason>,
    pub cause: SettleCause,
}
```

结算时记录快照和结束原因，发布过的任务广播一次 `EVENT_JOB_FINISHED`。通知订阅器按以下规则处理。

1. 关闭通知、会话或插件卸载、未发布的预留任务跳过通知。模型直接调用 `job.kill` 并赢得停止竞争时，仅抑制该次停止导致的 `Killed` 终态。用户从 TUI 停止或嵌套脚本停止仍会通知。
2. 直调 `job.wait` 用 `DirectWaitGuard` 维护活跃计数。结算时 `awaited` 为真表示有等待者，暂缓投递。若等待返回终态，等待者一直保留到工具结果写入 Session，随后 `ToolDelivery` 确认送达并释放等待者。
3. 等待超时、插话打断且只返回运行中快照，或工具结果写入前被取消时，最后一个等待者释放后重新检查待发终态。这样既能覆盖结算竞争窗口，也能避免模型收到两次相同结果。
4. Codemode 嵌套调用可能不返回脚本内部读到的结果，因此不登记直调等待者，不确认送达，也不撤回通知。

### 4.3 投递、预算、内联与撤回

通过去重检查后，按以下规则组装并投递 `InboxMessage`（`source: MessageSource::Plugin { kind: "background-jobs", summary }`）：

1. **输出内联（利用 Mizar 非消耗式日志环的简化优势）**：
   - 若 `inline_output_bytes > 0` 且任务输出完整保留且不超过上限：从日志环拷贝终态输出片段直接内联到通知正文，省去模型额外一次 `job.read` 往返；
   - 若超过上限：仅附带状态、退出码、耗时与字节数摘要，提示 `Use job.read to inspect output.`。
   - 由于 Mizar 的 `job.read` 采用显式 `offset` 非消耗式重读，内联拷贝不会破坏或消耗日志环，因此**无需额外实现消费式游标的暂存与回滚逻辑**——即使包含通知的那一步被取消，日志依然完整保留在环中供随时重读。
2. **原子忙闲路由与唤醒预算**：
   - 在会话槽锁内决定投递位置。步间窗口开放时合并到当前轮，暂停时进入 `next_step` 等待用户激活，两种情况均跳过预算申请。
   - 其他情况下由 `claim_wake_for_message` 检查策略和预算。获准时预扣一次，进入 `next_turn` 并返回 `Woke`。否则静默进入 `next_step` 并返回 `QueuedQuiet`。
   - 用户输入写入会话时重置预算，显式输入由 `agent/turn-input` 覆盖，信箱中的用户消息由 `agent/inbox-claimed` 覆盖。插件消息不重置预算。
3. **已读撤回**
   - 投递前预分配消息 ID，并在 `notice_for_job` 和 `pending_notices` 中登记映射。投递失败、消息领取或丢弃后清理映射，丢弃未领取的唤醒通知时退回对应预算。
   - 直调 `job.read`、`job.status`、`job.wait` 或 `job.kill` 的终态结果写入会话后，通过 `remove_inbox_message` 撤回仍待领取的通知。

### 4.4 控制器准入门禁与卸载顺序

- **反向准入门禁 `attach_controller`**：
  - `JobRegistry` 提供 `attach_controller(name: &str) -> ControllerGuard`；
  - `JobsPlugin` 注册 `job` 工具的同时挂接控制器（由 Cordis `ctx.effect` 自动绑定生命周期）；
  - `JobRegistry::register()` 统一校验生产者、会话代次、控制器及容量。Bash 另检查该会话的 `job` 工具是否可调用，避免向无管理权限的模型发布任务。
- **先关闸门再停任务（防止卸载期反向唤醒）**：
  - 更新 `unload_session_with_jobs`（[lib.rs](../crates/mizar-jobs/src/lib.rs)）的执行顺序：
    1. `agent_loop.close_session(&session.id)`：原子将 `SessionSlot` 置为 `Closed`，清空信箱并阻断一切新唤醒；
    2. `jobs.shutdown_session(&session)`：以 `SettleCause::Teardown` 取消并排空所属后台任务；
    3. `sessions.unload_instance(&session)`：刷盘并释放写租约；
    4. 若第 3 步失败，重新开放 `agent_loop.reopen_session(&session.id)` 与 `jobs.reopen(&session)`。

### 4.5 前台超时转后台（`promoteOnTimeout`）与模型提示词对齐

对齐 DeepSeek Harness 的 `tool-bash` 与 `tool-jobs` 模型体验：

- **前台超时原地转后台（`promoteOnTimeout`）**：
  - 当组合已挂载 `jobs` 服务、控制器已挂接（`attach_controller` 生效）且 `promote_on_timeout == true` 时，普通前台 `bash` 命令达到超时不再直接杀掉进程，而是原地发布为后台 job，返回 `id`、当前状态和截至目前的输出预览，由模型按需使用 `job.read` / `job.wait` / `job.kill` 或等待完成通知。
  - 前台进程启动前通过 `track_foreground` 登记所属会话和生产者，参与卸载排空。登记不占后台名额，也不对 `job.list` 可见。
  - 若 `promote_on_timeout == false`、缺少 `jobs` 服务/控制器、或任务容量已满，则按原有前台超时逻辑终止进程。
  - 显式 `background: true` 与 `yieldMs` 保持原有语义不变。
- **`job` 工具系统提示词对齐**：
  - 更新 [mizar-jobs/src/tool.rs](../crates/mizar-jobs/src/tool.rs) 的 prompt guidelines：明确告知模型“后台任务完成后会在会话内主动通知你，不要 busy-poll 或 `sleep` 空等；优先推进独立工作，仅在真正阻塞依赖结果时调用 `job.wait`，给出最终答复前收集或终止不再需要的任务”。

---

## 5. 依赖边界与清理清单

### 跨 crate 依赖方向
- `mizar-agent-loop` **不依赖** `mizar-jobs`（零业务耦合，只暴露通用信箱与原语）。
- `mizar-jobs` 已有 `mizar-agent-loop` 依赖，通过可选查找 `ctx.get::<AgentLoop>("agentLoop")` 调用 `inject_or_followup` / `remove_inbox_message` / `close_session` / `reopen_session`。
- `mizar-client`、`mizar-tui`、`mizar-bridge`、`mizar-acp` 仅消费 `mizar-agent-loop` 的原语与事件，不直接拼装任务通知文本。

### 直接删除的过时结构（不留兼容层）
- `mizar-agent-loop`：`SteerInput`、`EVENT_AGENT_STEER`、`AgentSteerEvent`、`EVENT_AGENT_STEER_RETURNED`、`AgentSteerReturnedEvent`、`ActiveSessionState`。
- `mizar-jobs`：挂在 `EVENT_AGENT_REQUEST` 的轮询通知回调、`JobEntry::notice_pending`、`take_pending_notices`、`mark_delivered`。
- `mizar-client` / `mizar-tui`：`ActiveTask::deferred_prompt`、`RunController::defer_prompt_after_finish`、`ClientEvent::SteerReturned`。
- `mizar-bridge`：`BridgeState::active_runs` 重复会话运行锁、旧的 `turn.completed` 重复结束通知。

---

## 6. 验收

[用户故事](stories.md) 覆盖前台超时与显式后台命令的区别（S36、S38）、多任务通知、切换会话、取消恢复、合并与预算（S39 至 S39d）、分页和重读（S40）、中断恢复和 TUI 插话排队（S46、S47）。仓库静态门禁见 [AGENTS.md](../AGENTS.md)。
