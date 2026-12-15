# Cordis 原论文释义与 Mizar 架构基石

> **论文出处**：Yifan Shi（北京大学 / DeepSeek-AI）, Wei Zhang（北京大学）, Tianyi Cui（DeepSeek-AI），***A Programming Paradigm for Spatiotemporal Composability***，[arXiv:2608.25512](https://arxiv.org/abs/2608.25512)。
>
> 本文档提炼原论文的核心思想、形式化不变量与工程推论，并将其映射到 Mizar 的 `crates/cordis` 及 34-Crate 插件主线，作为人类与 AI 维护者理解与演进架构的权威依据。

---

## 一、为什么需要 Cordis：时空可组合性（§1–§2）

传统软件组合是**静态的**：函数调用、模块导入与依赖注入在编译期或启动期一次性固定。但在**插件系统**（§1.2.1）与**自演化 Agent Harness**（§1.2.2，论文明确以具备工具集、权限沙箱、会话持久化、上下文记忆与多 Agent 编排的运行时作为核心动机）中，组件必须在运行期持续加载、卸载、热替换与重配置。

工业界常见做法是用**进程重启**和**容器编排**做粗粒度替代（§1.2.3），但进程重启会丢弃本地缓存、连接与在途状态，容器边界又把本可进程内直接调用的组件交互拖成网络开销。

论文指出，真正的进程内**动态可组合性（Dynamic Composability）**需要同时满足两个正交维度（§1.1）：

| 维度 | 核心问题 | 静态对应物 | 动态场景的本质难点 | 论文的运行时机制 |
| :--- | :--- | :--- | :--- | :--- |
| **时间可组合性（Temporal Composability）** | 组件卸载后，如何将其对共享环境造成的所有修改**完整、安全地撤销**，且不破坏其他组件的贡献？ | 词法作用域（RAII / bracket） | 插件生命周期跨越词法边界，且多个组件交错修改共享状态 | **可逆效应（Revertible Effects, §3.1）** |
| **空间可组合性（Spatial Composability）** | 组件如何声明、发现并**响应式地管理**彼此之间的依赖拓扑？ | 编译期模块导入 | 依赖在运行期出现、消失或更换提供者身份 | **响应式协效应（Reactive Coeffects, §3.2）** |

> **关键认知（§2.3）**：经典的 Effect（描述计算如何**修改**环境）与 Coeffect（描述计算**依赖**环境什么）是编译期静态分析工具；Cordis 的突破在于把二者**具象化（reify）为运行时机制**，在动态组件进出时同样给出形式化保证。

---

## 二、核心理论与形式化不变量（§3–§4）

### 2.1 可逆效应（Revertible Effects, §3.1）

1. **扭曲复合幺半群 $\mathfrak{T}_\Gamma$（Definition 1）**：将状态变换 $f : \Gamma \to \Gamma$ 与其**单侧左逆** $g$ 配对（只需 $g \circ f = \mathrm{id}_\Gamma$，不要求 $f \circ g$）。复合规则为 $(f_1, g_1) \circ (f_2, g_2) := (f_1 \circ f_2,\ g_2 \circ g_1)$——正向按顺序执行，逆操作天然按 **LIFO（后进先出）** 累积。
2. **效应上下文与累加器（Definition 2–6, Theorem 4–7）**：定义 $\partial\Gamma := \Gamma \times (\Gamma \to \Gamma)$，每一步通过 $\mathrm{track}_\Gamma(f, g)(\gamma, \varphi) = (f(\gamma), \varphi \circ g)$ 记录逆操作；卸载时执行 $\mathrm{recover}_\Gamma(\gamma, \varphi) = (\varphi(\gamma), \mathrm{id}_\Gamma)$，守住**健全性不变量** $\varphi(\gamma) = \gamma_0$。
3. **效应函数 $\mathfrak{E}^*_\Gamma$ 与效应迭代器 $\mathfrak{I}^*_\Gamma$（Definition 8, 12, 17–18, Theorem 16）**：
   - 逆操作往往依赖执行时的具体上下文状态，因此不能提前写死，而必须在执行点返回：$e : \Gamma \to \Gamma \times (\Gamma \to \Gamma)$，并携带见证 $g(\delta) = \gamma$。
   - 一个组件的加载过程是连续多个可逆步骤组成的**效应迭代器** $\mathfrak{I}^*_\Gamma$：每一步产出一个新逆元并压入累加器，允许在步与步的边界中断并仅回滚已完成部分（对应 `ctx.effect` 与 generator/async 步进）。

### 2.2 响应式协效应（Reactive Coeffects, §3.2）

1. **协效应上下文与三态分类（Definition 19–22）**：依赖表是带类型族的偏函数 $\Sigma := (k : K) \rightharpoonup \mathcal{V}_k$。发布依赖 $\mathrm{set}(k, v)$ 本身就是一个可逆效应 $\mathfrak{E}^*_\Sigma$（自带删除该键的逆操作），因此**协效应与可逆效应在此合流**。组件声明依赖集合 $d \subseteq K$，满足谓词 $\sigma \models d := \forall k \in d.\ k \in \mathrm{dom}(\sigma)$；任意上下文变化对 $d$ 仅落入三类：`activating`、`deactivating` 或 `neutral`，驱动组件自动激活或停用。
2. **就地实现 vs 派生实现（Definition 23）**：
   - **就地实现（In-place）**：修改共享表并记录显式逆操作（如 `ctx.set` / `ctx.provide`）。
   - **派生实现（Derived）**：不改共享表，而是派生出覆盖了局部查找表的子上下文，丢弃子上下文即自动恢复。
3. **两大派生机制（Definition 24–27, §3.2.3）**：
   - **协效应隔离（`isolate`）**：引入 Realm 映射表 $\rho : K \rightharpoonup R$，解析路径变成两级 $k \to \rho(k) \to \sigma(\rho(k))$。同一个逻辑服务键在不同子树/会话里可绑定到完全独立的实例（用于多租户、沙箱、会话级隔离）。
   - **协效应拦截（`intercept`）**：为键附加满足幺半群 $(\mathcal{M}_k, \oplus_k, \epsilon_k)$ 的元数据 $\iota(k)$，读取时右偏合并组件声明元数据与上下文元数据 $d(k) \oplus_k \iota(k)$（外层上下文优先，可无侵入施加只读/路径限制等能力衰减策略，且不触发依赖重载）。

### 2.3 上下文范式与可交换性见证（The Context Paradigm, §3.3–§3.4）

- **统一上下文 $\Gamma^\infty$（Definition 28）**：将递归效应上下文与协效应上下文统一为单一自相似类型 $\Gamma^\infty := \mu\Gamma.\ \Gamma \times (\Gamma \to \Gamma) \times \Sigma$。**一切组件与环境的交互都必须经由该上下文中介**，形成树状嵌套控制结构（父节点聚合管理所有子节点效应）。
- **观测等价 $\simeq_k$（Definition 31–33）**：物理状态（如堆布局、自增分配器计数）不可能逐字节复原，因此所有“完整恢复”都定义在**接口可观测行为等价** $\simeq$ 之上。
- **效应独立性与协效应可交换性（Definition 40–47, Theorem 43, 45, 47）**：
  - 单个组件卸载按 LIFO 回滚即可；但**多个组件交错运行、任意顺序卸载**时，要求两个组件在共享键上的正向/逆向操作满足**可交换性（Commutativity）**。
  - **论文 §3.4.2（Page 29）的经典工程判据**：
    - **满足可交换的注册表**：每次注册分配**唯一标识（ID / token）**，逆操作**只移除该标识对应的条目**——无论之后谁再注册同名或异名条目，撤销旧条目都绝不会误删新条目。
    - **不满足可交换的反例**：按裸名称/裸元素删除的集合，以及位置敏感的有序中间件链（后者需要通过外层排序或依赖声明显式约束顺序）。

### 2.4 动态组合演算与五大元理论定理（Fiber Calculus, §4）

组件是三元组 $\mathfrak{C}_\Gamma := (d, p, e)$（依赖声明 $d$、可提供键集合 $p$、受限效应迭代器 $e$）。组件的每次实例化是一个带唯一原子身份 $n \in \mathfrak{N}$ 的 **Fiber** $\langle d, p, e, \pi, \sigma, \tau, \theta \rangle$，其四态状态机为 `Inactive` / `Reloading` / `Active` / `Unloading`（§4.4 扩展异步惯性 **Inertia** 与错误隔离状态 **`Failed`**）。

演算仅由 **3 条编排规则** 与 **6 条生命周期规则** 构成（§4.2）：

- **编排规则（外部意图）**：`O-Insert`（插入新 Fiber，同 Realm 下各 Fiber 声明的供给集合 $p$ 必须两两不相交）、**`O-Retire`**（仅置退休标志 $\tau_n \mapsto \top$，无前置条件）、**`O-Remove`**（仅在 $\tau_n = \top \land \theta_n = \mathrm{Inactive} \land \sigma_n = \varnothing \land \text{无子 Fiber}$ 时才可真正从注册表移除）。**严禁将 `O-Retire` 与 `O-Remove` 合并**，否则正在卸载的消费者会在依赖排空时丢踪或泄漏累加器。
- **生命周期规则（内部响应）**：
  - 激活：`L-Begin`（按当前 `Active` 提供者冻结**已提交视图** $\omega_n : d_n \to \mathfrak{N}$）→ `L-Iter` → `L-Finish`（转 `Active` 对外提供）。
  - 停用：`L-Divert`（激活中途目标视图变化，转入 `Unloading` 回滚已完成部分）/ `L-Leave`（`Active` → `Unloading`，**先停止对外提供，让新消费者无法再绑定，同时保留已有提供表与 $\omega$**）→ **`L-Unload`**（带核心守卫 $\neg\mathrm{relied}_n(\gamma)$：**必须等待所有在 $\omega_m$ 中绑定了 $n$ 的消费者全部退回 `Inactive` 后**，才执行 $n$ 的累加器逆操作并清空 $\omega_n$）。

基于此，论文证明了系统级五大定理（§4.3）：

| 定理 | 保障内容 | 成立前提 / 工程含义 |
| :--- | :--- | :--- |
| **Theorem 64 (Preservation)** | 任意规则步都保持注册表树形结构、供给互斥与提交视图良构 | `O-Retire` 与 `O-Remove` 分离、供给集合互斥 |
| **Theorem 68 & Corollary 69 (Recovery Exactness)** | 卸载某 Fiber $n$ 后，全系统可观测状态 $\simeq_K$ 等价于“$n$ 从未加载、仅运行了其他 Fiber 步骤”（Theorem 68/Corollary 69 假定 $n$ 自身派生子 Fiber 未执行外部步） | 效应均经 Context 中介（Confinement）+ 共享键满足可交换性见证 |
| **Theorem 70 (Ordering) & Theorem 71 (Resolution Coherence)** | 消费者一定在提供者 `Active` 之后激活、在提供者 `L-Unload` 之前完成卸载；且单个激活周期绝不横跨两个提供者身份 | 卸载屏障必须在 `dispose` 之前（Algorithm 5 Line 25）；提交视图 $\omega$ 持至 `dispose` 结束才清空 |
| **Theorem 73 (Progress)** | 编排停止后系统必然有限步收敛到静止态（`quiet`，不死锁） | 依赖优先关系 $\prec$ 无环、实例有限、迭代有界 |
| **Theorem 80 (Confluence)** | 在满足依赖完备提供的条件下，相同最终配置无论经历何种增删改顺序，静止态同构于从零直接加载该配置 | 使增量配置协调器（Reconciler, §5.2.1）在理论上完全健全 |

---

## 三、关键工程推论与 Rust 中的正确定位（§5–§7）

### 3.1 系统边界：边界内获取 vs 边界外提交（§6.1）
可逆效应只覆盖系统独占可控的边界内状态：
- **获取阶段（Acquisition，边界内）**：打开句柄、注册监听器、登记工具、启动受管子进程——在上下文内留记录，卸载时自动撤销/关闭。
- **发射/提交阶段（Emission，边界外）**：已发出的网络/RPC 帧、已写入的磁盘文件、应持久化保留的会话 JSONL——无法靠内存逆元自动抹去，必须采用**暂留提交（Withholding / Flush 屏障）**或**补偿动作（Compensation）**显式保障。

### 3.2 Service Multiplexing：独占绑定 vs Service Broker（§6.2）
当同一逻辑能力存在多个后端时，论文区分两种模式：
1. **独占绑定（Exclusive Binding）**：同时只允许一个提供者，替换会触发下游消费者重激活。
2. **服务代理（Service Broker）**：一个稳定的 Broker Fiber 暴露接口，多个后端提供者以**可逆效应**向 Broker 注册自身。热增删后端、负载均衡、滚动升级乃至**跨进程 RPC 桥接（Cross-Process Invocation）**都被 Broker 吸收，不会扰动下游消费者重载。

### 3.3 能力访问控制与沙箱（§6.3）
`inject` 声明本质上是**基于能力的访问控制（Capability-Based Security）**——未声明依赖在访问点即报错；结合 `intercept` 元数据可在不改提供者代码的前提下，对不同上下文施加细粒度权限约束（如只读路径限制）。

### 3.4 语言无关性与 Rust 的正确落法（§6.4 & §7.3）
论文直接点名讨论了 Rust，澄清了两个最容易被误解的问题：
1. **类型级依赖访问（§6.4, Page 73–74）**：论文明确指出，**Haskell 的 typeclass 与 Rust 的 `trait`（在提供者 crate 中为 `Context` 实现扩展 trait，即 `*ContextExt`）**以及 **Rust 过程宏生成类型化 accessor**，就是 Context Paradigm 在 Rust 中的正统类型表达，而非“对 TypeScript `declare module` 的拙劣模仿”。
2. **Rust RAII 与 Cordis 可逆效应是互补关系（§7.3, Page 81）**：
   > Rust 的所有权与 RAII 将资源释放绑定在**静态词法区域（lexical region）**内；Cordis 则针对**跨组件、非词法作用域的动态生命周期**撤销任意上下文操作。**词法级 RAII 适合单个组件内部的局部资源，Cordis 负责跨组件的时空可组合性，二者互补而非互相替代。**
3. **警惕误用他人 `Context`（§6.7, Page 76）**：因为库实现里的 `ctx` 只是普通变量，把某个短命组件的效应错误登记到长寿命（如根）`Context` 上，就会脱离自身 Fiber 生命周期造成泄漏。

---

## 四、论文概念 ↔ Mizar 源码映射与维护红线

Mizar 曾在 `v0.2.2`（`5d4faf3` / `00f1dc5`）尝试过“10-Crate 拍扁 + 静态 `MizarRuntime` 退出 `cordis`”，随后在 `v0.2.3`（`6b6e39e`, PR #51）明确回归 Cordis 主线并演进至当前 34-Crate 拓扑。**今后演进必须忠于 Cordis 范式，把力气花在补齐论文不变量与 Rust 类型化表达上，而非拆除 Cordis。**

| 论文概念（章节） | Mizar 现有映射 | 当前成熟度与演进方向 |
| :--- | :--- | :--- |
| **$\Gamma^\infty$ / Fiber / `ctx.effect`**（§3.1, §4, §5.1） | `crates/cordis/src/{context,fiber}.rs`（`Context`、`Fiber`、`DisposableList`） | 已对齐 `L-Unload` 两拍卸载屏障（先等依赖本 Fiber `provisions` 的消费者全部释出，再执行自身 disposables）、`O-Retire` / `O-Remove`（`Disposed` 后再摘出 `registry`）、`L-Divert` 止损与 `wait_services_ready` / `wait_all_settled` 收敛工具 |
| **Reactive Coeffects `inject` / `provide`**（§3.2, §5.1.2） | `crates/cordis/src/{reflect,service}.rs` + 各 crate `*ContextExt` | 已具备严格 `Active` 校验、基于 `reg_id` 的精准撤销与 `epoch` 计算、`Service` / `ServicePlugin<S>` 抽象，以及论文 §6.4 推荐的 Rust 扩展 trait（`*ContextExt`）强类型访问 |
| **Commutativity Witness**（§3.4.2 Def. 46） | `ReflectService`（`reg_id`）、`LlmRuntime`（`id`）、`ToolRuntime` | `ReflectService` 与 `LlmRuntime` 撤销严格比对注册编号，避免按裸名称误删覆盖后的新注册；支持热重载的注册表应统一遵守此原则 |
| **`isolate` / `intercept`**（§3.2.3, §4.4, §6.3） | `crates/cordis/src/{context,fiber,reflect}.rs`（`isolate`、`realm_of`） | 已落地创建时固定的服务隔离域表（`(name, realm)` 键，仅同域通知，`provisions` 与注入快照分离）；`intercept` 暂不提前建空壳，待业务需要服务层合并语义时再补 |
| **Service Broker & Cross-Process**（§6.2, §6.7） | `LlmRuntime`、`ToolRuntime`、`SkillRegistry`、`mizar-bridge`、`mizar-acp`、`mizar-tui` | 已契合 Broker 模型；`mizar-bridge` 与 `mizar-acp` 分别将单条连接挂载在 `try_scope("bridge-connection")` / `try_scope("acp-connection")` 专属子 `Fiber` 作用域（`mizar-acp` 同时用 `isolate("mcp", ...)` 隔离会话级 MCP）；`mizar-tui` 也已建立 `tui-session` 子作用域集中回收每次交互式运行的订阅与插件 |
| **Component Loader & Reconciliation**（§5.2.1） | `mizar-agent-spine`（`AgentSpinePlugin`） | 统一装配核心服务与受管扩展；通过 `identity` 与配置控制插件集合，保持声明式加载边界清晰 |
| **System Boundary（Emission）**（§6.1） | `mizar-session-jsonl`（写线程 + `lease.rs`）、`mizar-bridge` stdio 帧、文件工具 | 外部落盘与副作用不在 Fiber 回滚保证内，由显式 `flush` / `shutdown` 屏障、OS 内核 `flock` 写租约（`File::try_lock()` + `dev/ino` 校验，对齐 DeepSeek Harness `lease.ts`）与 `tools/pre-execute` 守卫兜底 |

### 给维护者（含 AI Agent）的五条不变量检查清单

1. **绝不为了“去胶水”而删除 `cordis` 或退回静态单例装配**：若发现状态泄漏或胶水痛点，先对照本文检查是哪个论文不变量被破坏了。
2. **先排空依赖方，再拆提供者自身**：任何提供者在 `Unloading` 时必须先退出可解析集合、等所有绑定其 UID 的消费者完成清理，最后才撤销自身资源并清空提交视图。
3. **注册逆元必须精准指向本次注册**：凡是支持覆写、重排序或热重载的注册表，一律发唯一代次 token，禁止按裸名称删除。
4. **效应必须装在对应寿命的 Fiber 上**：单次 TUI 挂载、单条 Bridge 连接、受管扩展各自持有子 Fiber，严禁把短寿命监听直接挂到根 `Context`。
5. **区分可逆资源与不可逆外部提交**：内存订阅、工具条目、子进程归 Cordis 逆元回收；磁盘 JSONL、外部工具副作用与 RPC 帧必须由显式屏障与前置守卫兜底。
