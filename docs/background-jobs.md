# P1 · Bash 与会话后台任务

状态为已实现。本文定义的行为由 `mizar-jobs`、`mizar-tools-coding` 与各宿主共同实现；配套清单见[插件清单](plugins.md)。

## 1. 用户体验

Agent 可以在编译期间继续读代码，随后从上次读到的位置提取错误。启动开发服务器时，可以等到日志出现就绪标记，再继续工作。首版只管理当前 Mizar 宿主中的非交互式进程。

接口采用 FX 的独立等待期限和执行期限。任务归属和通知参考 DeepSeek Harness。日志位置借鉴 Pi P4 的绝对字节游标，并让调用者显式保存位置，适配 QuickJS 的 `store` 提交规则。

**`yieldMs` 决定本次调用等多久，`timeoutMs` 决定命令能跑多久，两者都用毫秒。** 等待到期时 Bash 直接交还控制权。无需询问用户，也不会自动发起一次模型请求。Codemode 中的 `await` 在此处返回，下一行 JavaScript 随即执行。模型直调时，Agent Loop 仍会等同批工具全部返回再进入下一步。

```mermaid
sequenceDiagram
    participant C as 调用者
    participant B as Bash
    participant J as 会话任务管理器
    C->>B: cargo build，yieldMs=5000，timeoutMs=1800000
    B->>J: 预留任务名额，启动一次，持续收集输出
    alt 5 秒内完成
        J-->>B: 退出结果与输出
        B-->>C: 普通 Bash 结果
    else 5 秒后仍在运行
        J-->>B: 发布任务 ID 和输出快照
        B-->>C: ID、输出预览、下一读取位置
        C->>C: 阅读或编辑其他文件
        C->>J: job.read 或 job.wait
        J-->>C: 新输出、状态和读取位置
    end
```

### 三种启动方式

| Bash 参数 | 本次调用何时返回 | 命令期限 |
| --- | --- | --- |
| 只传 `command`，可选 `timeoutMs` | 退出、超时或取消 | 前台默认 120000 毫秒、上限 600000 毫秒 |
| `background: true` 或 `yieldMs: 0` | Shell 启动成功并登记后立即返回任务 ID | 默认无期限，可传正数 `timeoutMs` |
| `yieldMs: 5000` | 最多等 5 秒，提前完成则直接返回普通结果 | 按后台模式处理，可传 `timeoutMs: 1800000` 将总时长限制为 30 分钟 |

首版不为普通调用设置隐式 `yieldMs`。`yieldMs` 为 0 到 30,000 的整数。`background: true` 与正数 `yieldMs` 互斥。请求后台能力时，显式 `timeoutMs` 必须为有限、可表示的正数，允许超过 600000 毫秒。两种计时都从成功启动时开始，审批耗时单独计算，转后台不会重置期限。宿主退出、会话卸载仍会终止任务。

普通前台调用达到 `timeoutMs` 时，若 `jobs` 服务与 `job` 工具均可用、`jobs.promoteOnTimeout` 为 `true` 且当前会话仍有任务名额，则不终止已启动的进程，而是把同一子进程与管道原地转交给后台任务监督循环，返回任务 ID、当前快照和截至超时时的输出预览。转交只发生一次并保留已采集的输出；此后由任务取消令牌、`job.kill` 和会话清理负责停止，前台 `timeoutMs` 不再生效。配置关闭、服务或控制器缺失、名额已满时仍按原前台超时逻辑终止进程。显式 `background: true` 与 `yieldMs` 保持原有语义，不经过这条路径。

`yieldMs` 只影响本次 Bash 调用。保持 `ToolOutput.yield_turn = false`，[现有 Agent Loop](../crates/mizar-agent-loop/src/lib.rs) 会在该标志为真时结束整个回合。调用者无需等待的情况下直接使用 `background: true`，启动后通过 `job` 控制进程，不在命令尾部追加 `&`。

### 退出码与 `allowFailure`

`allowFailure` 默认为 `false`。普通前台结果及在等待窗口内完成的结果遵守同一规则。

| 结果 | 默认 | `allowFailure: true` |
| --- | --- | --- |
| Shell 正常退出且退出码为 0 | 返回结果 | 返回结果 |
| Shell 正常退出且退出码非零，例如 `rg` 无匹配 | 工具错误 | 返回原始 `exit_code` 和 `output` |
| 显式信号终止、超时且无法转后台、取消、启动或回收失败、审批拒绝 | 工具错误 | 工具错误 |

依据真实的退出状态和信号字段判断。Shell 显式 `exit 137` 与被 `SIGKILL` 终止可能产生相同的数字。缺失退出状态与内部哨兵值也不能视为正常退出。错误继续走工具现有路径，Codemode 收到拒绝的 Promise。

成功发布任务 ID 后，`job` 返回进程的实际状态和退出码。命令退出 1 不会让 `job.read` 或 `job.wait` 自身失败。`allowFailure` 不改写后台任务的终态。

## 2. 工具协议

### `bash`

`bash` 与 `job.wait` 仅接受毫秒参数 `timeoutMs`。传入旧的 `timeout` 会在执行前报错，迁移时将秒数乘以 1000。CLI 的 `mizar exec --timeout` 仍以秒为单位。

`api("bash")` 展示联合返回类型，脚本用 `"id" in result` 判断下一步。

```json
{
  "id": "job_7eca24b96456408a9245697f0557bde1",
  "status": "running",
  "output": "Compiling mizar-tools\n",
  "offset": 0,
  "next_offset": 22,
  "earliest_offset": 0,
  "output_bytes": 22,
  "dropped_bytes": 0,
  "has_more": false,
  "eof": false
}
```

示例只列启动回执。`yieldMs: 0` 即使遇到瞬间退出的命令，也会先发布任务 ID，再结算实际退出状态。正数等待窗口到期时，若已观测退出则先排空输出并返回普通结果。否则在同一临界区完成任务发布和首屏快照，之后的退出由任务管理器处理。首屏使用与 `job.read` 相同的分页规则，从逻辑位置 0 开始，保留后续重读能力。

直调的 `content` 写明任务 ID、状态、预览及续读位置。Codemode 的 `structured_content` 必须包含可用的 `output`，与 `outputSchema` 一致。UI 的 `details` 可另带展示信息。只有前台结果继续提供现有的 `full_output_path`，后台日志通过 `job` 访问。

### `job`

只新增一个工具。以下用 `job.read` 等简写表示 `tools.job({ action: "read", ... })`。每个动作单独校验参数，拒绝未知动作和不适用的字段。

| `action` | 参数 | 返回值与副作用 |
| --- | --- | --- |
| `list` | 无 | 当前会话可见的运行及保留中的终态任务摘要，按启动时间从新到旧排列，省略日志 |
| `status` | `id` | 最新任务快照，无等待、无日志 |
| `read` | `id, offset?, limit?` | 快照和一页输出，立即返回，不移动共享游标 |
| `wait` | `id, timeoutMs?, offset?, limit?, match?` | 等到终态、匹配、等待时间用尽或被新输入打断，附一页输出和 `reason` |
| `kill` | `id` | 请求停止，返回当前快照和 `requested`。已停止或已在停止时重复调用返回 `false` |

任务快照包含 `id`、`kind`、`label`、`status`、`started_at`、`finished_at`、`duration_ms`、`quiet_ms`、`exit_code`、`signal`、`output_bytes`、`earliest_offset`、`output_incomplete`。首版 `kind` 仅有 `bash`。时间戳用 Unix 毫秒，时长使用单调时钟。尚未取得的退出码、信号和结束时间为 `null`。`quiet_ms` 从最近一次收到输出算起，无输出时从启动算起。终态时冻结时长。

`job.wait` 的 `timeoutMs` 单位为毫秒，默认 30000、最大 60000，0 表示只检查一次。等待超时不会终止命令。`reason` 为 `exit`、`match`、`timeout` 或 `interrupted`。只有执行期限会导致 `status: "timed_out"`。取消工具调用走现有取消路径，仅注销等待者。等待采用变更通知和一次性定时器，先订阅再检查，避免错过最后一次输出。外层 [QuickJS 默认预算](../crates/mizar-codemode/src/sandbox.rs) 为 120 秒，多个 `wait` 共用这份预算。

`match` 使用最多 1024 字节的非空 UTF-8 字面文本，匹配从 `offset` 起已保留及随后到达的输出，允许跨块，返回匹配的起止字节位置。匹配不推进日志游标。已退出时优先报告 `exit`，仍返回最终快照。若尚未检查的数据已被淘汰，显式报告 `job.output_gap`。服务打印启动提示仅表明看到了该日志，应用健康检查独立处理。

`list` 返回 `{ jobs: [...] }`，其余动作在顶层返回快照字段。`read`、`wait` 追加 `output`、`offset`、`next_offset`、`dropped_bytes`、`has_more`、`eof`。`wait` 再追加 `reason`，命中时返回 `match_start` 和 `match_end`，采用左闭右开区间。`kill` 追加布尔值 `requested`。各分支均须在 `api("job")` 中可见。

### 增量读取

- `offset` 是脱敏后 UTF-8 日志中的绝对字节位置，默认 0。`limit` 默认 16 KiB，取值 4 字节至 256 KiB。按完整字符切页。超出当前末尾或落在保留区内字符中间的游标返回 `job.invalid_offset`。
- `offset` 返回本页实际起点，`next_offset` 指向本页之后。`has_more` 表示快照时仍有已写未返回的字节。`eof` 仅在任务终态且已读至日志末尾时为真。运行中暂时无输出时两者都为假。
- `earliest_offset` 表示最早可读位置。请求落在淘汰区时从这里开始，并返回 `dropped_bytes = earliest_offset - 请求位置`。`output_incomplete` 单独表示采集异常或排空超时，与正常滚动淘汰区分。
- 启动、等待和读取都服从同一字节坐标。UI、Bridge 和脚本互不消费对方的日志。日志保留期间，同一范围可以重读。Codemode 仅在成功或 `exit()` 时提交 `store`，脚本抛错后可从旧游标重新读取。

### 使用示例

启动编译，在同一次脚本调用中继续读取代码。这里把游标初始化为 0，下一次调用会包含启动预览中的内容。

```js
const task = await tools.bash({ command: "cargo build", background: true })
store("build", { id: task.id, offset: 0 })
const manifest = await tools.read({ path: "Cargo.toml", limit: 10 })
return { id: task.id, manifest }
```

后续脚本按需等待并分页读取。即使脚本在启动后、保存任务 ID 前失败，也可以用 `job.list` 找回已经发布的任务。

```js
const build = load("build")
const page = await tools.job({ action: "wait", ...build, timeoutMs: 10000 })
store("build", { id: build.id, offset: page.next_offset })
return { status: page.status, exit: page.exit_code, output: page.output,
         more: page.has_more, eof: page.eof, dropped: page.dropped_bytes }
```

## 3. 生命周期与资源归属

```text
预留名额 → starting → running → completed / failed / signaled
                   ↘ stopping → killed / timed_out
无法确认进程归属或最终清理结果 → orphaned
```

- **启动**时，后台请求先完成策略检查、审批和原子名额预留，再启动 Shell。`starting` 记录仅内部可见。启动失败释放名额并返回工具错误。仅允许有活跃会话且具备同一套管理工具的调用创建任务。名额不足时在启动前返回 `job.capacity`，保留已有任务。启用 jobs 时，普通前台调用在启动前登记取消令牌并参与会话、生产者及宿主卸载时的排空。登记对列表不可见，不占用后台配额。仅当达到超时并成功原地转后台时，才在该时点原子预留名额，预留失败则回退原超时终止逻辑。
- **发布 ID** 前后，子进程和管道始终由同一个执行者持有。若在正数等待窗口内完成，直接释放预留名额，不发布 ID、事件或通知。等待窗口内由当前调用负责取消。成功发布 ID 后，改由会话持有独立取消令牌。发布前取消要停止并回收，发布后取消脚本或结束回合不停止已交给会话的任务。切换所有权与取消在同一把状态锁下裁决，锁内不进行 I/O。
- **结束**时，正常退出 0 为 `completed`，非零退出为 `failed`，外部信号为 `signaled`。停止请求先检查真实退出状态，已退出则保留原结果。否则首个停止原因决定 `killed` 或 `timed_out`。Unix 对仍由执行者持有的独立进程组先请求正常终止，1 秒后升级为强制终止。其他平台明确报告可用的清理范围。禁止凭客户端传入的 PID 或已回收的历史 PID 操作进程。
- **排空输出**和进程退出是两个独立条件。执行者等待两者完成，沿用 [Bash](../crates/mizar-tools-coding/src/bash.rs) 的 200 ms 退出后宽限。超时关闭残留管道并标记 `output_incomplete`。最终结果只结算一次，随后唤醒等待者并发送终态事件。`orphaned` 表示无法确认清理，保留诊断和容量占用，直到确认回收或宿主关闭。
- **管理范围**限于本次启动的命令及可控制的进程组。自行脱离进程组的守护进程不提供托管保证。进程已产生的文件变更不受 QuickJS `store` 回滚影响。

### 会话和宿主

| 场景 | 处理 |
| --- | --- |
| 返回脚本、结束回合、切换视图 | 后台任务继续。TUI 在切走有任务的持久化会话时延后自动卸载，终态保留期结束后重新检查该会话仍非活动且无新任务，再走原卸载流程 |
| `session.unload`、删除会话、ACP 释放会话 | 停止接收新任务，取消并排空所属任务，再释放会话和日志。活动回合仍遵守宿主现有卸载限制 |
| 插件卸载、Bridge 断开、宿主正常退出 | 关闭准入，并发停止与回收所属任务，最后撤销订阅和服务。清理时间纳入宿主关停预算 |
| 单次 `mizar exec` | 同一进程内可跨步骤运行，退出后不保活。需要结果的命令应在最终答复前完成等待 |
| 重载同一会话 ID 或重启宿主 | 不恢复历史进程、控制权和日志游标。旧 ID 不能操作新任务 |

任务归属于本次加载的会话实例，登记时持有弱引用和唯一代次。`job` 只接受不透明、不可复用的 ID，并以当前调用的会话实例校验。跨会话、已过期和不存在的 ID 统一返回 `job.not_found`。需要任务时只检查已加载会话，避免查询触发归档恢复。

[会话卸载](../crates/mizar-session/src/lib.rs) 为同步执行，`session/unloaded` 在释放写租约后才广播，载荷含 `session_id` 和被卸载的 `session` 实例。各宿主统一通过共用的异步卸载入口 `unload_session_with_jobs`，在活动回合检查之后、同步卸载之前完成任务排空。事件用于兜底清理已经退休的实例，不按字符串 ID 清空新实例。若刷盘失败，重新开放仍驻留实例的准入，已终止任务不会重启。[TUI 会话切换](../crates/mizar-tui/src/runner/event_loop.rs) 的延迟卸载同样经过该入口。

### 资源预算

每会话默认最多 8 个活动任务，每宿主最多 32 个。`starting`、`running`、`stopping` 都计入。每任务保留最近 1 MiB 脱敏输出，终态最多保留 30 分钟，每会话最多保留 16 条终态记录，宿主最多 128 条。宿主日志总预算 64 MiB，达到上限时从最旧的终态任务开始淘汰记录和日志。写入和结算时检查容量，空闲时每 10 秒清理一次过期记录。第一版后台日志不额外写无界临时文件。以上均为初始设计值，按实际编译负载复核。

## 4. Cordis 装配、审批与通知

### 组件职责

按[仓库的 Cordis 约束](cordis-paradigm.md)，`mizar-jobs` 容纳通用类型、注册表、本地日志环、`JobsPlugin` 和 `job` 工具。首个生产者由 `mizar-tools-coding` 提供，注册表只接收输出、停止请求及结算结果。`jobs` 不反向依赖 Bash，核心 `cordis` 不增加业务逻辑。

| 组件 | 实现职责 |
| --- | --- |
| `JobsPlugin` | 注入 `sessions` 和 `tools`，提供 `jobs` 服务与 `JobsContextExt`。同一 Fiber 登记管理工具、事件订阅和异步清理，按注册令牌撤销 |
| `CodingToolsPlugin` | 通过 `try_inject(["jobs"])` 绑定可选服务，持有本代生产者令牌。服务缺席时保留前台 Bash。解绑时关闭该代准入并回收所属任务 |
| `mizar-tools-coding` | 从 `run_bash` 抽出共享的启动、管道采集和回收逻辑。前台继续使用现有显示、溢写与结构化输出。超时转后台时先将已采集输出按任务日志的脱敏规则补入日志环，再把同一子进程、管道与监督循环交给后台任务，停止前台预览回调并删除未交付的临时文件 |
| `mizar-agent-spine` | 仅在 `coding` feature 的可写编码模式装配可选模块 `jobs`，保留 `--no-default-features`。工具和服务可用性跟随插件实际状态 |
| `mizar-bridge` | [Bridge 的 coding 模式](../crates/mizar-bridge/src/runtime.rs) 单独挂载编码工具，并在其中显式挂载一次 `JobsPlugin`。`none` 模式不增加工具。转发带会话标识的 `job.started` 和 `job.finished`，不逐块推送完整日志 |
| `mizar-client` / `mizar-tui` / `mizar-acp` | 接入审批、卸载和用户取消。纯 UI 只消费轻量状态数据，保持原有依赖边界 |

`ctx.effect` 登记的资源和任务按代次回收。服务卸载先退出可解析集合，等待使用者释放，再进行提供者自身的清理。关停时并发处理进程，避免按任务数累加等待。[当前 exec 清理](../crates/mizar-tui/src/exec.rs) 有 3 秒总预算，进程排空须在此之前启动，超出预算要记录未确认清理的任务。

### 工具可用性与审批

- 允许 Bash 的默认编码环境额外声明一个 `job` 工具。`--read-only` 不装配，显式 `-t bash` 不隐式扩大为 `bash,job`。未启用控制工具时，后台请求在启动前报 `job.unavailable`，普通前台命令不受影响。`onlyMode` 依据 [ToolRuntime](../crates/mizar-tools/src/lib.rs) 实际可调用目录判断。任务开始和结束都不改动工具声明。
- `bash` 的审批保持现状，展示后台意图和执行期限。`job` 的静态注解保守标记为非只读。为当前注册的工具定义增加按参数判定只读的可选回调，由 Client、exec 和 ACP 共用。只有成功解析的 `list/status/read/wait` 视为只读，`kill` 沿用风险操作审批。未知参数拒绝执行。不能根据工具名对扩展注册的同名工具放行。
- 启动时冻结工作目录、环境和脱敏规则。对合并输出做流式 UTF-8 解码与跨块脱敏后再写日志环。标签、通知、错误和预览同样脱敏，禁止把原始敏感日志写入会话或临时文件。任务 ID 与简短标签用于列表，默认不回显完整命令和环境。
- 工具策略改变时按新策略检查后续访问。若移除管理能力，宿主仍可通过会话清理路径回收任务。显式终止仅作用于当前实例拥有的任务。

### 等待、插话与重复调用

- 在 [AgentLoop::steer](../crates/mizar-agent-loop/src/lib.rs) 成功入队后、释放队列锁后，通知该会话正在等待的调用。使用会话代次内的插话序号，订阅后复查队列，覆盖消息恰好先到的情况。`job.wait` 返回 `interrupted` 和当前快照。已有前台命令及运行中任务不因插话而停止。Agent Loop 继续按原顺序记录工具结果和用户输入。
- [现有重复调用守卫](../crates/mizar-trajectory/src/guard.rs) 按名称及规范化参数计数。只对内置 `job.wait` 中确实阻塞过、最终正常超时或被插话打断的调用跳过本次计数。由执行器传递内部标记，避免凭外部工具返回的 JSON 豁免。对零等待、连续查询、无效参数和审批拒绝保留原有规则。外层重复的 Codemode 脚本继续适用原有守卫。

### 完成通知

默认采用 `wakeup`。项目或全局 `.mizar/settings.json` 可配置 `{"jobs":{"enabled":true,"notify":"wakeup","maxConsecutiveWakes":null,"inlineOutputBytes":2048,"promoteOnTimeout":true}}`，`notify` 也可设为 `quiet` 或 `off`。

- **忙时注入**：当前回合仍可接收步间消息时，终态通知进入 `next_step`，在工具批次结束或收尾前与同批任务合并消费，不额外唤醒。
- **空闲唤醒**：会话空闲且宿主 `WakePolicy` 允许时，通知进入 `next_turn` 并拉起 follow-up 回合；TUI 后台会话锁存唤醒，切回后由宿主重放。ACP 与 `mizar exec` 将 `wakeup` 降为 `quiet`，保留 `off`。`quiet` 允许忙时注入，空闲时等待下一轮显式输入。
- **内联与摘要**：输出不超过 `inlineOutputBytes` 且完整保留时直接内联；否则仅附状态、退出码、耗时和字节数并提示使用 `job.read`。`0` 表示从不内联。
- **防重与预算**：模式为 `off`、卸载清理（`teardown`）、直调 `job.kill` 停掉、以及直调工具已把终态返回模型的任务不再播报。直调 `job.wait` 拿到终态后，等待者随 `ToolDelivery` 保留至工具结果写入会话才确认送达；插话打断、超时不返回终态或工具调用被取消时，通知会自动补发。嵌套脚本读取和停止不计为直调送达。`maxConsecutiveWakes` 限制单会话连续由任务唤醒的回合数，用户新输入后清零。项目未设置时继承全局值，显式 `null` 清除上限。暂停期间完成的任务静默进入 `next_step`，不扣预算。
- **撤回**：直调 `job.read` / `job.status` / `job.wait` / `job.kill` 的终态快照写入会话时，撤回仍留在信箱中的对应待领通知；已经进入会话历史的消息不重复补发。

通知通过 `AgentLoop::inject_or_followup` 投递为 `background-jobs` 的插件 `ContextNotice`，不走用户输入预处理。卸载会话先关闭 `AgentLoop` 会话槽阻断唤醒，再排空任务，最后释放会话；排空失败时重新开放准入。

## 5. 实施与验收顺序

| 阶段 | 交付与可观测验收结果 |
| --- | --- |
| A · 退出码 | Agent 通过真实 CLI 直调和 Codemode 运行无匹配的搜索、显式非零退出、超时及取消。只有正常非零退出可由 `allowFailure` 放行 |
| B · 显式后台 | Agent 在临时工作区启动长命令，读取文件后再查询、分页、重读和终止。两个会话互不可见，启动失败和容量耗尽无额外进程。脚本抛错后可从 `list` 找回任务，旧游标可重用。同步接入卸载和审批 |
| C · 有限等待 | Agent 分别运行短命令、超过 `yieldMs` 的命令和超过执行期限的命令。检查同一命令只写一次启动标记，等待超时仍在运行，显式后台命令到达执行期限后停止。普通前台超时默认转交原进程，另验证关闭转交时的终止路径。分别检查跨块匹配、UTF-8 字符和脱敏值分块、日志淘汰、取消与退出竞争。连续三次真正阻塞的等待不触发重复提醒，用户插话能打断等待并保留进程 |
| D · 通知与宿主 | Agent 用 Bridge 核对事件次数、同 ID 重载、断连和卸载。Computer Use 在 TUI 验证切换会话后编译继续、切回能读结果、主动停止和退出无残留。默认空闲自动唤醒，`quiet` 等待下一步，`off` 不发送摘要 |

每阶段实施时更新对应的[用户故事](stories.md)和[插件清单](plugins.md)，执行仓库静态门禁。首版不做 PTY、stdin、跨宿主保活、服务重启或 `proc://` 协议。
