# Mizar 用户故事验收清单

本仓库不编写 Rust 单元测试或集成测试代码。所有行为回归通过真实环境下的用户故事验收：

- **UI 类故事**：由 Computer Use 在真实终端或浏览器中通过键盘/鼠标与视觉画面验收。
- **CLI / 运行时类故事**：由独立上下文的 Agent 直接编译运行真实 `mizar` 二进制文件，操作真实文件系统与配置进行黑盒验证。

每条故事只约束「前置条件 → 用户操作 → 可观测结果」，不绑定内部 crate 结构或私有实现。

---

## S1. TUI 交互主循环与流式渲染（Computer Use）

- **前置条件**：已配置可用模型 API Key，工作区存在可读取的代码文件。
- **操作步骤**：
  1. 在真实终端启动 `mizar`，缩放终端窗口宽度（窄屏/宽屏切换）。
  2. 发送需要调用工具（如读取文件并输出 Markdown 表格 + 中文说明）的提示词。
  3. 再次发送一条长输出请求，在流式输出途中按下 `Esc`。
  4. 在备用屏中显示满屏中文、组合字符、表情、链接和代码块，保持高度 30 行，反复切换 110 → 80 → 110 → 120 → 110 列。滚回历史后再切换宽度，接着输入中文。
  5. 发送一条含连续编号、中英混排、网址和空格的长消息。向上翻页记住首个可读行的文字，反复切换 110 → 80 → 110 → 74 → 110 列。再跨软换行选中文字，切换宽度后复制；在回答流式追加时重复。
  6. 分别选中有序列表的 `1.`、含 80 位数字的单列表格后的正文，以及 72 位连续数字和其后的第一个空格（后接两个空格和 `tail`）。正向、反向拖选后，在 110 → 80 → 110 列间切换并复制。再选择空格到词尾，或仅选择三个空格。
  7. 在超过 100 条消息的历史中，用 `Shift + 左键` 选中首尾之间的全部消息，缩窄后再次复制。另在流式回答显示完整 Mermaid 图时缩窄窗口，按 `F3`，在生成结束前恢复原宽。
  8. 91 列下显示两列等长的表格，每格 55 个连续字符。选中左格续行前五个字符，再切换到 90、76 列。另在输入区保留草稿，只选第 6 步的三个空格，缩到 80 列后依次按 `Ctrl+C` 和 `Esc`，再恢复到 110 列。
  9. 在同一张两列表格的第一行从左格第 36 个字符选到右格第 5 个字符，记下复制结果。在 91 → 76 → 91 列间切换并重新复制，反向拖选再做一次。
  10. 选择十列表格首格的 `AB` 或末格的 `ST`，将终端从 91 列缩至 24 列，再恢复。也从 24 列的折行中选择末格后放宽。再将首格改为「中文」，选中「中」，切换 91 → 25 → 24 → 91 列。
- **可观测结果**：
  - 流式文本与工具卡片正常渲染，无错位、重影或花屏；中文与表格边框对齐清晰。
  - 只切换宽度时，普通对话不在新内容出现前整屏清空。恢复宽度后没有残字或重复行，表情后的网址不丢字符、不重复；补画链接后输入光标仍在输入行。
  - 回看历史时，刚才读到的文字仍在首个可读行，恢复原宽后不逐次漂移；选区跟随原文，复制时不插入续行竖线或吞掉折行处的空格。跟随最新消息时仍停在底部。
  - 列表编号和表格后的正文选区不变。以空格结尾时只复制数字，起点落在空格时保留选中的前导空格，仅选空格时不复制相邻字符。长选区两次复制内容一致，图表保持源码视图。
  - 改变邻列或本列宽度后仍复制左格的原五个字符。空格选区隐藏后按一次 `Esc`，草稿保持原样，恢复宽度也不再出现选区。
  - 左格选中文字换到下一行，右格仍在上一行。两段文字分别高亮，正反向选择复制出的内容和原来的分隔符保持不变。
  - 表格切换为纯文本或恢复边框时，所选单元格里的文字仍然高亮，复制结果不变。25 列下首格仅容一列，汉字被裁掉时不高亮填充符，仍可复制「中」，汉字再次可见时高亮自动恢复。
  - 按 `Esc` 后立即停止生成并恢复可输入状态，状态栏正确提示中断，程序不崩溃、不死锁。

### 思考摘要的段落间距（Computer Use + 独立 Agent）

- 用本地 Responses 端点分别返回单段摘要、同一条目中的两段摘要、连续两个独立摘要条目。在每次 `response.reasoning_summary_part.done` 后暂停，再继续输出正文或调用工具。另让上游直接返回以多个换行和空格结束的思考内容。
- 检查 Bridge 的 `agent.reasoning_delta` 和会话记录。单段结束时没有额外换行事件，同条目内两段之间保留一个空行。上游提供的尾部空白保留在原始内容中。
- 在 TUI 检查流式输出和完成后的画面，按 `Ctrl+O` 收起再展开，最后恢复同一会话。单行摘要收起显示 1 行，展开时末尾没有空竖线，与正文或工具卡片只隔一行。独立摘要各自起行，段落间距在恢复会话后保持一致。
- 先返回只有空格的独立摘要，再返回一条单行摘要。展开后没有空白首行，收起显示 1 行，恢复会话后保持一致。若同一条摘要先收到缩进、再收到正文，保留该缩进。

### S1a. 按分类速查快捷键与命令（Computer Use，#95）

- 分别以 `MIZAR_TUI_LANG=zh` 和 `MIZAR_TUI_LANG=en` 启动 `mizar --mock --isolated`，使用 80 × 24 终端。
- 清空草稿后按 `?`。弹窗居中，最大宽度 64 列。顶部有常用、编辑、视图、命令、鼠标五个分类，当前分类加粗并带下划线。首屏能看到消息、队列和控制三组，功能居左，快捷键靠右对齐。按 `Enter` 不展开说明，也不执行操作。
- 用 `←`、`→` 和 `Shift+Tab`、`Tab` 前后切换分类，首尾循环，弹窗位置和尺寸不变。在编辑页找到 `Ctrl+Y` 和 `Ctrl+G`，在视图页找到 `Ctrl+T`，在鼠标页找到双击、三击和跨屏拖选。
- 点击命令分类，用 `↑`、`↓`、`j`、`k` 或滚轮滚动，用 `PgUp`、`PgDn` 翻页。分类栏和底部提示始终固定。可查到 `!cmd`、`!!cmd`、`/jobs` 和其他内置斜杠命令。按 `End` 后继续向下滚动，再按一次 `↑` 即可回滚。按 `Home` 回到开头。
- 缩至 40 列、28 列再拉宽。确认快捷键完整、中文不压住边框，窄屏下优先使用短文案，放不下时按键移到下一行。切换分类后从顶部显示。按 `Esc` 关闭，通过 `/help` 重新打开，默认回到常用页。`q` 和 `?` 也能关闭。

### S1b. 欢迎页、命令回执与输入框复制（Computer Use）

- 在支持鼠标捕获和 OSC 52 的终端启动 `mizar --mock --isolated`，保持终端聚焦。空输入时星空有动画，打开 `/trace` 后轨迹页静止，空闲时终端不再每 66 毫秒收到重绘输出；按 `Esc` 返回后动画恢复。
- 在 120 列终端的欢迎页检查空光标位于第 60 列，提示文字居中显示在下方。输入 `你`、`你好`、`你好，世界`，首字应分别从第 60、59、56 列开始。按左右键只移动光标，退格后文字向中心收拢。拖选并复制后继续输入，旧选区高亮应消失。发送消息后，底部输入区保持左对齐。
- 换到 121 列的欢迎页，输入 63 个 ASCII 字符，光标应紧跟末字且不遮住它。再输入两个字符，续行应从首行左侧开始。粘贴带缩进的多行草稿，整段按最长行居中，复制时缩进和空行保持原样。
- 在 120 列欢迎页输入 `abcdef`，左移两次，按 `Ctrl+K`，拖选 `bc` 后按 `Ctrl+Y`。确认 `abcdef` 恢复，旧高亮消失，剪贴板仍是 `bc`。再选中 `abcde` 中的 `bc`，将终端调到 121 列，旧高亮应消失。
- 在 121 列欢迎页输入 `❤️`、60 个连续数字和 `XY`，确认末尾 `Y` 完整显示，复制整行与原文一致。按 `Home` 后右移一次，光标应越过整个心形。退格应删除整个心形，保留全部数字和 `XY`。
- 粘贴 601 个 ASCII 字符形成折叠块，再单独粘贴一个组合附加符 U+0301。退格一次后，占位符应保留右括号，按 `Ctrl+E` 能展开原文。重复操作并改用左移一次后按 Delete，确认同样保留完整占位符。
- 在欢迎页输入 `foo bar│baz`，按 `Home` 再按三次右箭头，将光标停在空格上。鼠标拖选整行，粘贴到纯文本编辑器，确认得到原文，空格和手动输入的竖线都保留。清空草稿。
- 在 120 列终端的欢迎页输入一段超过 64 列的单行文本，第 64 列为空格。跨行拖选并粘贴，确认保留空格且不增加换行。再粘贴包含手动空行的草稿，确认复制后空行数量不变。
- 在 80 列终端发送超过 76 列且正文含 `┃` 的连续文本。跨行拖选整条消息，粘贴后应与原文一致，不混入说话人竖线和缩进。再发送 72 个连续数字、三个空格和 `tail`，跨行复制时应保留三个空格，单独复制第二行应只得到 `tail`。
- 将 `ui.logLevel` 设为 `warn`，在 `disabledPlugins` 添加未知模块后启动。确认告警只显示一次，欢迎页仍保留。收到新版本提示也应保留欢迎页。进入聊天后检查告警记录。用自定义 `MIZAR_VERSION` 构建，欢迎页和对话页的版本均应与 `mizar --version` 一致。
- 依次执行 `/theme invalid`、`/approval ask` 和 `/approval`。消息区依次显示主题警告、切换确认和当前审批模式，均可回看。执行 `/new` 后回到欢迎页，只显示新会话提示；再执行 `/approval` 能看到新的模式回执。

## S2. `@` 文件提及补全与本地 `!bash` 模式（Computer Use）

- **前置条件**：当前目录存在嵌套子目录、代码文件与图片文件。
- **操作步骤**：
  1. 在输入框输入 `@`，通过方向键浏览目录补全，选中文件并附带行号范围发送；输入无效/不存在的 `@` 路径发送。
  2. 输入 `!echo hello && sleep 5` 启动本地 bash 命令，中途按 `Esc` 取消，再执行 `!pwd`。
- **可观测结果**：
  - `@` 补全弹窗列表与目录钻取正常，发送后文件内容作为上下文展开，恢复会话时折起展示不刷屏。
  - `!` 前缀命令直接在本地执行并实时显示输出，取消后进程终止；正常命令结果可被后续对话感知且不污染核心状态。

## S3. 会话持久化、恢复与分叉（Agent + Computer Use）

独立 Agent 在目录 A 完成一轮，将 `session.configure` 的 cwd 改为 B 后卸载。重启 Bridge，按 A 查询无该会话，按 B 查询及不带过滤条件查询均只出现一次。对旧版本留下的同类会话重复检查。在 A 创建 cwd 为 `.` 的会话，再从 B 启动进程，按 B 查询不应看到该会话。再创建 `proj` 和 ` proj ` 两个目录，用后者作为相对 cwd，重启后仅按带空格的目录查询能命中，恢复的路径保留首尾空格。

在 A 传入尚不存在的相对工作目录 `missing-proj`，完成首轮并卸载。保持目录不存在，在重启前后分别用原相对路径和对应绝对路径调用 `session.list`，均应只命中该会话一次。从 B 启动后用同名相对路径不应命中。

- **前置条件**：使用真实 JSONL 会话存储目录。
- **操作步骤**：
  1. 运行一轮包含工具调用的对话后正常退出 `mizar`。
  2. 重启并通过 `-s <id>` 恢复该会话，检查历史消息与上下文统计，再继续提问。
  3. 从历史节点创建分叉（fork），在分叉中发送新消息，切回原分支对比记录。
- **可观测结果**：
  - 重启后历史消息、工具执行记录与 token/成本统计完整保留。
  - 原分支与分叉分支历史互不污染；若前序运行被强行中断导致悬空 tool_call，恢复后仍可正常继续对话而不报错。

### S3a. 恢复模型与思考档位（Agent + Computer Use，#91）

在临时工作区配置两个可记录请求的本地 Responses 供应商。默认使用第一个供应商的模型 A，思考强度为 `high`。第二个供应商有模型 B、C，通过 `modelOverrides` 将 B 的 `thinkingLevelMap.off` 设为 `null`，将 C 的 `off` 映射为 `low`。

| 操作 | 可观测结果 |
| --- | --- |
| 查看 CLI 帮助、ACP `thought_level`、TUI `/effort`、Shift+Tab 轮换及 `/settings`。再向各入口和 Bridge `turn.run`、`llm.complete` 显式传入 `minimal`。 | 可选档位为 `off`、`low`、`medium`、`high`、`xhigh`、`max`，可按模型能力缩减。`minimal` 被拒绝。`--minimal` 仍可选择精简工具集。 |
| 用 `exec --provider second --model B --reasoning-effort off` 完成一轮，再分别用 `exec -s <id>`、`exec -c` 继续，带上 `--ndjson --trace-out <path>`。让 A 缺少凭据后重复恢复。 | 历史消息完整，`session` 事件、导出轨迹和实际请求均指向第二个供应商的 B。请求省略 `reasoning`。A 的凭据不影响恢复。 |
| 用 `-s` 恢复时仅指定 `--reasoning-effort medium`，再用 `-c` 恢复并显式选 C 和 `off`。分别从 TUI 与 ACP 恢复该会话。 | 首次仍请求 B，发送 `medium`。随后请求 C，界面显示 `off`，实际发送 `low`。换到未声明 `off` 映射的 A 并选择 `off`，实际发送 `none`。 |
| 让保存的供应商不可用，再次用 `exec -s <id>` 恢复。 | 返回启动错误，默认供应商未收到请求。显式传入可用的 `--provider` 与 `--model` 可以继续。 |

## S4. `mizar exec` 非交互 CLI 契约（Agent）

- **前置条件**：构造临时工作区与 mock/真实端点，同时在用户全局配置目录放入干扰配置（如全局 MCP/skills）。
- **操作步骤**：
  1. 分别通过位置参数、`--prompt-file <path>`、管道 `stdin` 调用 `mizar exec`，验证 `--json` 与多轮 `-s <id>` 输出。
  2. 以隔离模式（忽略个人全局配置）运行 `mizar exec`。
  3. 传入错误 API Key / 含 Bearer Token 的自定义 Header 触发认证或网络错误。
- **可观测结果**：
  - 非 JSON 模式下 `stdout` 仅输出干净的最终结果；`--json` 逐行输出 NDJSON，末行的 `type` 为 `result`。
  - 隔离模式不加载全局 MCP/skills/指令；错误路径返回非零退出码，且日志/错误信息中 API Key 与 Bearer Token 被脱敏。

### S4a. 单一命令树与输入输出（独立 Agent）

前置：本地构建、空工作区和独立 MIZAR_HOME。执行以下操作并同时记录进程退出码、stdout 与 stderr。

1. 核对 `--help`、`exec --help`、`bridge --protocol-version`。根不列出 exec 专属选项，桥接返回 3.0。非 TTY 裸启动、未知位置参数、非法主题、错误工作区、`update --version -f`、`install-tools --bad`、同时传 -c 和 -s、exec 传 -r 均退出 2；离线下 `update --version=1.2.3 --check` 进入更新逻辑而非解析失败。
2. 运行 `mizar e --mock --output-format json hello`，再分别加入未知参数、缺失的 prompt 文件、无效路由。stdout 始终能整体 JSON.parse 成一个 result，exit_code 等于进程状态。换 --ndjson 后每行可单独解析且只有一个末行 result。
3. 分别管道输入、强制 -、提示词叠加管道；核对 JSONL，叠加时只有管道部分带 stdin 标签，管道内技能手势不展开。非法 UTF-8 和超过 8 MiB 返回 2。保持管道未关闭，超时返回 124，分别发 HUP、INT、TERM 返回 129、130、143 且 trace 可读；第二次信号立即退出。提前关闭事件流读端，静默退出 141。

### S4b. 资源隔离与审批（独立 Agent）

前置：全局 ask、项目 auto 且指定 sessionsDir，项目配置两个可观测启动的 MCP 服务（先 `mizar trust approve` 批准项目信任）。运行 `exec --mock --read-only -t '*' --isolated 目录`，只有 read、grep、find、codemode 可见，两服务均未启动，未写 JSONL。叠加 --only-mcp a 只启动 a，codemode 仍保留但沙箱内同样受白名单约束。撤掉隔离和只读，问「读取 README」应放行，问「执行 pwd」应拒绝并提示 --no-approve；显式传该参数后 pwd 成功，两个 settings 文件不变。

### S4c. 预算交接与恢复（独立 Agent + Computer Use）

前置：含 README.md 的临时目录、可写 JSONL 目录、三协议录制端点。运行 `mizar exec --mock --read-only --approve --no-mentions --max-steps 2 -o handoff '读取 README'`。退出 3，正文与文件含交接总结，stderr 可复制 -s 命令并保留限制，续跑时会话 ID 相同且预算重置。Computer Use 验证 TUI 的 -r 只打开选择器，退出提示同样携带限制。

分别用预算 1、2、4 回放。预算 1 无工具正常完成，有工具执行后即停。后两组持续请求工具直到最后一步，检查系统段与声明不因预算变化，预警和收尾仅追加到请求尾部。最后一步三协议均禁止工具；即使网关同时返回正文和调用也不执行，JSONL 仅有真实正文与告警，无临时指令或悬空调用。额外回放 max_tokens 截断，退出 3 且 stdout、JSON text、输出文件均保留正文。

## S5. 编码工具链、安全边界与插件热开关（Agent）

独立 Agent 在本地回放端点让 `edit` 将 `old-name` 改为 `new-name`，原文为 `const label = "Ａ"; // old—name`。应仅改变注释，保留全角 Ａ 和行尾空格。再混合一条精确编辑，确认两处都按原始区间替换。显式包含两个行尾空格时，替换后仍应只有两个空格。对两行 `ㄱㅏ—x` 和 `가—x` 搜索 `ㄱㅏ-x` 应报告两处命中并保持文件不变。另在文件首行放置 U+0600 和一个行尾空格，第二行的破折号模糊替换应成功且首行不变。

在第一行写入 `x` 和两个空格，第二行写入 `old—name`。将 `  \nold-name` 替换为 `  \nnew-name`（`\n` 表示实际换行）。再分别用一个和零个前导空格重复操作，每次都从原文件开始。三次的第一行均应保留恰好两个空格，第二行应为 `new-name`。

将行末仅带一个不换行空格（U+00A0）的 `foo` 用带一个普通空格的 `foo ` 匹配并改为 `bar `。文件应只剩一个普通空格。再用跨行编辑覆盖首个换行前的全角空格（U+3000），确认不会重复写入，未指定的相邻空白应保持原字节。

- **前置条件**：准备包含普通文件与指向工作区外部的 symlink 的临时目录。在项目设置中选用 `toolsPreset: "all"`，使独立 `grep` 工具参与本故事。
- **操作步骤**：
  1. 让 Agent 端到端串联使用 `read`、`write`、`edit`、`grep`、`bash` 完成一次文件创建与精确修改。
  2. 开启 `restrictToWorkspace`，让工具尝试通过 `..` 或外部 symlink 读写工作区外文件。
  3. 分别尝试禁用受保护的 `tools` / `codemode` 模块和可选的 `jobs` 模块，再重新启用 `jobs`，重启或刷新后检查各项状态。
- **可观测结果**：
  - 正常文件读写与局部编辑成功且内容精确；工作区外路径与 symlink 逃逸被拒绝并返回明确错误。
  - 受保护模块（含 `codemode`）禁止被关闭，可选模块禁用后对应能力消失、重新启用后恢复可用。

## S6. 长会话自动 Compaction 压缩（Agent）

- **前置条件**：工作区根目录存在 `AGENTS.md`（含特定项目约束）。
- **操作步骤**：
  1. 连续多轮读取大文件与工具输出，使上下文逼近模型窗口上限以触发自动 compaction（或手动执行压缩）。
  2. 压缩完成后继续提问，验证 `AGENTS.md` 中的约束以及压缩检查点保留的路径、符号与当前进展是否依然被准确继承。
- **可观测结果**：
  - 触发压缩后对话可无感继续，Token 占用显著回落，项目指令与压缩恢复句柄仍然生效，完整历史事件继续保存在持久化 JSONL 日志中。

## S7. 多协议 LLM 路由与 MCP / Codemode（Agent）

- **前置条件**：配置 OpenAI Completions / Responses / Anthropic Messages 三种协议的模型配置与本地 stdio MCP 测试服务；另由独立上下文的 Agent 在临时工作区、专用 JSONL 会话目录中用 `mizar exec` 连接可记录请求并回放固定工具调用的本地模型端点（所有 `store()` 与 `load()` 步骤放在同一个进程、同一个会话里），核对下一条模型请求与落盘 JSONL。
- **操作步骤**：
  1. 在同一工作区内分别切换三种协议的模型完成一次包含工具调用的对话。
  2. 启用 stdio MCP 服务，通过 `tool_search` 发现延迟工具，并通过 `codemode` 脚本调用工具。
  3. 按下表在 `codemode` 中执行抛错、超时、超预算日志及 `store()`/`load()` 用例，核对模型请求、工具回执、工作区文件与落盘 JSONL。
- **可观测结果**：
  - 三种协议均能正确流式接收文本、推理与工具调用；MCP 工具可被发现、调用且暴露策略（hidden/codemode/deferred）生效。
  - 脚本异常与超时会迅速干净地返回错误给模型，不会拖垮或卡死宿主进程；下一条模型请求和落盘 JSONL 两处都能看到包含 `Session store`、`Nested calls` 与 `Script error` 的恢复摘要。

| 操作 | 预期结果 |
| --- | --- |
| 先存入 `marker=before`。下一段脚本写入临时文件，把 `marker` 改为 `after`，然后抛错 | 回执显示 `write` 返回成功，文件确实写入，下一段 `load('marker')` 读到 `before` |
| 在第一次工具调用前抛错 | 回执显示启动了 0 个子调用，并保留原始错误 |
| 完成一次工具调用后触发脚本超时 | 回执保留该工具的已返回状态，并说明暂存值已丢弃 |
| 检查工具声明并执行 `print("hello"); return [typeof print("world"), typeof console.log("end")]` | 声明明确两个打印函数均返回 `undefined`。三条日志按顺序出现，返回数组的两项均为字符串 `"undefined"` |
| 分别执行 `return typeof text`、`const text = "ok"; print(text)`、`const print = 1; return print` 和 `const tools = await api(); print("index", tools, 42, undefined)` | 旧全局名的类型为 `"undefined"`。局部变量可遮蔽同名沙箱绑定，返回 `1`，最后一段依次打印标签、目录、数字和 `undefined`。下一段可正常使用 `tools` 和 `print`。同一作用域两次 `const x` 仍报 JS 语法错误。 |
| 执行 `console.log("before"); throw new Error("boom")`，再在另一段脚本中打印 `before`、成功调用 `read`、打印 `after`，最后执行 `print("marker").slice(0, 1)` | 下一条模型请求与 JSONL 中，第一段保留 `boom` 和 `before`，第二段保留 `read` 成功状态、真实的 `slice` 异常以及依次出现的 `before`、`after`、`marker` |
| 检查工具声明和系统提示，分别让脚本返回含标题恰好 8 KiB 和超过 8 KiB 的单行文本 | 声明说明日志和返回值共用预算，系统提示给出筛选并发结果的示例。恰好达到上限时完整返回。允许归档时，超限预览和路径合计不超过 8 KiB，打开路径可读到完整文本。 |
| 分别打印 3000 行短日志、超过 8 KiB 的多行日志、含中文与 emoji 的超长单行，在首尾放不同标记后抛错 | 失败回执含诊断头不超过 2000 行、8 KiB，保留子调用摘要、错误原因、首尾标记和中间省略提示。字符完整、首尾无重复，提示路径中的归档保留全部日志。改为成功返回时仍按原策略保留开头 |
| 在 `--read-only` 下打印首尾含不同标记的超长 UTF-8 单行后抛错，再试一条超长日志后接多条短日志 | 回执保留真实首尾与中间省略提示，末尾短日志按序出现，不重复前缀，不产生归档文件 |
| 在 Unix 让 `XDG_RUNTIME_DIR` 不可用，运行超限的 Codemode，再让缓存目录也不可用并执行输出超过 400 行的 Bash 命令 | 依次使用可用的缓存目录、系统临时目录下的用户私有子目录。完整归档可读，目录权限为 `0700`，文件权限为 `0600`，Bash 成功执行的结果仍为成功 |
| 打印一行短日志后抛出超过 8 KiB 的异常 | 错误摘要和短日志均可见，完整异常可从归档读取，异常末尾不会被当成日志 |
| 分别通过正常返回和 `exit()` 结束脚本 | 后续调用都能读到已提交的值 |
| 在 `queueMicrotask` 回调中抛错（分别在 `await` 期间与返回后的微任务收尾阶段触发），或在微任务中死循环超时、调用 `exit()` | 微任务抛错不会静默丢失且返回真实 JS 错误消息，暂存值被丢弃；先吞掉 `exit()` 后微任务抛错仍按失败回滚；微任务超时报告超时错误；微任务调用 `exit()` 按正常退出提交暂存值 |

## S8. 随工具声明生成的系统提示词与可选 `personality`（Agent）

独立上下文的 Agent 在临时工作区放一份带标记的 `AGENTS.md`。用 `mizar exec --isolated` 连接可记录请求并回放工具调用的本地模型端点。逐步比对出站系统提示词与同一请求的工具声明。

| 操作 | 可观测结果 |
| --- | --- |
| 以默认设置发送请求。让模型读取文件，比较两步的系统提示。 | 身份以 `You are a coding assistant running inside Mizar` 开头，并要求跟随用户语言。默认提示中没有工程哲学或性格段，但默认声明并包含 `codemode`。`<tools>` 列出已声明工具，`<rules>` 含 bash 文件操作建议、read 和 write 的使用范围、edit 的批量编辑与精确唯一匹配要求。结尾依次为并行执行独立调用、简洁回复、写清路径。声明相同时，两步提示逐字节相同。 |
| 在项目 `settings.json` 中分别省略 `personality`、设为空串、设为纯空白，再设为一段可识别的文字。 | 前三次系统提示逐字节相同。第四次的文字仅出现一次，介于身份与 `<tools>` 之间。四组均在 `</rules>` 之后说明 `<environment_context>`、`<project_instructions>`、`<skill_content>`、`<mizar-handoff>`，再出现项目文件的实际标记。 |
| 用 `--tools read,bash,grep,find`、`--read-only`、`--tools codemode` 分别启动。 | 同时声明 shell 和独立搜索时，规则允许用 grep/find 单独搜索，也允许用 bash 写管道。只读预设仍含 read 指南。仅声明 codemode 时，`<rules>` 含其 `Promise.allSettled` 编排指南。每条规则只出现一次。 |

## S9. 流中断、单步重试、压缩恢复与无头退出（Agent + Computer Use）

前置条件为隔离的临时工作区、可记录请求并顺序回放 HTTP/SSE 的本地端点，以及专用 JSONL 会话目录。Agent 用 `mizar exec --json --trace-out <path>` 核对请求、进程退出码、标准输出和标准错误。Computer Use 在真实终端观察同一组输入。

| 操作 | 可观测结果 |
| --- | --- |
| 将 `MIZAR_RETRY_MAX_RETRIES` 设为 3、`MIZAR_RETRY_MAX_MID_THINKING` 设为 1。在同一步依次返回首字前 503、仅含思考和用量的断流、正常回答。重复此场景，让第三次请求也在思考后断流。 | 首轮 3 次请求只计 1 个 Step，只有一次步开始和结束，最终用量只来自成功请求。耗尽时，轨迹的步骤明细与会话汇总都计入最后一次尝试的用量。第二轮抵达思考重试上限后终止。比对重试请求与会话日志，历史中只有原始用户输入和实际完成的回答。轨迹中的重试记录标记为 `LogOnly`，下次请求的消息体不含这些诊断。 |
| 在 TUI 观察一段明显不同于最终回答的失败思考，等待退避，再观察新尝试的首个 delta。另在退避中按 Esc。 | 失败思考、渐显尾部和本步速率统计一起清空。底部状态栏显示旋转的“重试 X/Y (Zs)…”。新输出或步结束后恢复。聊天区没有重试通知，取消等待后不再请求。 |
| 分别在首段正文、工具调用的首个分块后断流。另在已有部分正文时主动取消。 | 断流只发出一次请求，没有执行残缺工具，没有失败的助手消息落盘。主动取消时保留已有正文，恢复会话后可见。 |
| 依次回放数值及日期 `Retry-After`、`retry-after-ms: 0`、`x-should-retry: false`、全零与混合的 `x-ratelimit-limit-*`。另在 200、正常结束但无正文的响应上分别加禁止重试和超长等待头。给 402/429 的错误文本加上 `context window`，另回放裸 413 与 HTML。 | 请求间隔满足服务端的等待值。超过 `max_retry_after` 立即结束。显式禁止、硬配额、过大载荷及畸形响应不触发退避。普通限流可重试，402/429 不会启动上下文压缩。 |
| 保持连接但不回响应头，再分别只发送 SSE 注释、`ping` 或空 delta。Completions 返回 `finish_reason` 后保持连接并省略 `[DONE]`。 | 设置 `MIZAR_LLM_IDLE_TIMEOUT_SECS=10` 后，无进展请求在约 10 秒超时。Completions 在约 3 秒宽限期后正常结束。宽限期内收到的用量仍被采纳。 |
| Responses 仅回 `[DONE]`。Messages 在缺 `stop_reason` 或工具块仍打开时回 `message_stop`。Completions 在 `tool_calls` 前发送截断或语法损坏的参数。再分别以 `max_output_tokens`、`max_tokens`、`length` 截断未完成的工具。 | 缺协议终态或未闭合调用表现为传输错误，语法损坏表现为畸形响应，均无工具副作用。正常的长度截断报告 `truncated`，即使同一响应中有已闭合的调用，也没有工具执行或回放。带内数字和字符串状态码以及网关明文错误遵守相同的回放边界。 |
| 先手动压缩一段长对话，让前缀摘要返回空包装。另在有重复文件读取、可产生净剪枝的会话触发溢出，让干净转录先超窗、随后在长度上限截断。在没有可剪内容及主动取消时重复后一个场景。 | 空包装触发转录兜底，超窗后的字符预算逐次折半。半截摘要没有进入检查点。已有净缩减时主循环在原 Step 以新历史和工具声明重试。无净缩减或用户取消时不报告剪枝恢复。 |
| 在开启自动标题的终端会话中，让主请求正常完成。标题请求先返回 503，再给出合法标题。换新会话，让标题请求收到超过 15 秒的 `Retry-After`。 | 第一轮最多重试一次并更新标题。第二轮保留原有标题，主回答正常显示，聊天区没有后台请求失败通知。 |
| 分别让 `exec --json` 完成、截断、达到最大步数、被取消、超时及遇到上游错误。通过只读权限或路径冲突触发写失败，让正常回答在落盘时失败，并在写失败时再次发送 SIGINT/SIGTERM。 | 逐行读取标准输出，每一行都能单独解析为 JSON。末行是唯一的 `type: "result"`。正常完成退出 0，落盘失败是 `storage`、退出 1，标准输出没有成功回答。超时和信号分别保留 124、130、143。同时发生的存储错误可在标准错误中看到。每次重试在标准输出产生一条 `retry`，`-v` 下在标准错误显示脱敏详情。 |

## S10. 按需工具、MCP 缓存与多模态工具回执（Agent）

独立上下文的 Agent 使用本地构建的 `mizar exec --json`。准备临时工作区、专用 JSONL 会话目录、可记录三种协议请求并回放工具调用的本地 HTTP 服务，以及能延迟握手并返回图片的 MCP 服务。逐行解析标准输出的 NDJSON，用 `call_id` 将 `tool_call` 与 `tool_result` 配对，检查 `images`、`is_error` 和末行 `type: "result"` 的用量。普通场景加 `--isolated`。恢复场景使用专用的 `MIZAR_HOME` 和会话目录，启动新进程并传 `-s <id>`。

| 操作 | 可观测结果 |
| --- | --- |
| 空配置启动，记录首个模型请求。依次改用 `toolsPreset: "all"`、`--tools read,bash,grep`、`--read-only`。 | 默认声明的编码工具为 `read`、`bash`、`edit`、`write` 与默认激活的 `codemode`。引导允许用 bash 执行 `ls`、`rg`、`find`。`all` 增加两个独立搜索工具，显式名单只声明所选项，只读预设提供 `read`、`grep`、`find`（`codemode` 仍保留可用）。提供独立搜索工具时仍允许 shell 管道。 |
| 配置一个默认 `codemode` 服务，另一个服务仅用 `toolExposure` 将某个工具设为 `codemode`。等待模型首个请求再让这两个服务完成握手，第二步用沙箱检索并调用新工具。在 `settings.json` 写入 `disabledPlugins: ["codemode"]` 或在 TUI `/settings` 切换 `[运行]` 下的「Codemode Only 模式」（`codemode.onlyMode`）。 | 无须等待握手，首个请求已声明 `codemode`。连接前后，该工具完整 JSON 声明和按配置名排序的 `<mcp_servers>` 段落逐字节相同。第二步可取得远端结果。`disabledPlugins: ["codemode"]` 保留受保护模块，隐藏工具并提示改用 `excludeTools`。`/settings` 的 `[插件]` 中不再出现 `codemode`。移除旧关闭开关并重载后，开启 `codemode.onlyMode`，其余直连声明隐藏，仅保留 `codemode`，沙箱说明不变，并即时生效且持久化到 `settings.json`。系统提示按会话可调用范围展示常用本地工具，`await api()` 仍可发现完整目录。 |
| 直接和通过 `codemode` 分别调用 `bash`，生成含首中尾标记的多行输出、超长单行、非 UTF-8 字节（≤ 64 KiB 但触发展示截断）、跨过 1 MiB 边界的 UTF-8 字符以及被信号终止的命令（如 `kill -9 $$`）；另让模型直调未在当前步声明的工具。 | 模型直读保留首尾和省略提示，显示预算为 20 KiB、400 行、每行 768 字节。脚本能取到显示中省略的文字和原始末尾换行，最多 1,048,576 字节，边界上的半个字符被舍弃。落盘文件（含 ≤ 64 KiB 截断场景）与完整命令输出逐字节一致；信号终止时 `exit_code` 为 `128 + sig`、`is_error` 为真且显示信号提示。未声明的直调工具直接返回错误而不执行，不影响 `codemode` 内部嵌套调用。 |
| 让视觉模型在一批调用里读取无扩展名 PNG、文本文件并调用返回图片的 MCP 工具。分别使用 Messages、Responses 和 Chat Completions，并换成目录未登记的模型。 | Messages 的 `tool_result.content` 依次为文本块和 base64 图块，Responses 的 `function_call_output.output` 依次为 `input_text` 和 `input_image`。Completions 按调用顺序先写完所有 `tool` 字符串回执，有图的回执结尾为 `(see attached image)`。紧接的一条合成 `user` 按相同顺序携带全部图像。三种协议的纯文本回执均为字符串，未知模型也收到图片。 |
| 读取旋转 JPEG、动图和长边超过 2048 像素的图片，再读超 32 MiB、超 1 亿像素和非图片二进制文件。让 MCP 返回损坏图片、超过 20 张不同图片，再由沙箱并行调用读图工具。 | 方向、首帧、原始和最终尺寸可核对。超限或非图片二进制返回错误。MCP 损坏块变为简短说明，多图只保留前 20 张并提示截断。沙箱读到文本或元数据，模型在外层回执中收到相应附件，脚本结果和工具说明中均无图片 base64。 |
| 在视觉模型会话中同时产生用户图片和工具图片，再以三个协议分别切换到模型目录声明仅支持文本的模型并恢复会话。 | 出站用户和工具消息都出现 `[image omitted: current model does not support image input]`，原文本和工具调用 ID 保留，请求中没有图片块、data URL 或合成图片消息。原会话附件仍可供视觉模型回放。 |
| 用 Completions 新建会话，开启 `supersedeReads`，读取图片、替换该路径的图片并重读。检查下一请求、重启后恢复，再用 `--trace-out` 观察一次靠剪枝恢复的溢出。另恢复旧版本生成的纯文本工具会话。 | 旧回执替换为 `[Superseded by a newer read of this file]`，发出的图片只有最新版本。JSONL 日志与 Blob 存储保留原图和追加的剪枝标记，恢复后的请求仍只有新图。即使替换文本比原描述长，轨迹中的上下文估算仍因移除图片而下降。旧记录无需迁移，回放的工具文字完整。 |

## S11. 热缓存保护、压缩边界与无头流式观测（Agent + Computer Use）

独立上下文的 Agent 使用本地构建的 `mizar`、临时工作区、专用 JSONL 会话目录与可暂停的本地 HTTP 回放端点。端点保存收到的 JSON 请求，能回放工具批次、可预测的六项用量、检查点摘要与单次 503。

| 操作 | 可观测结果 |
| --- | --- |
| 在启用缓存的 Responses 路由上，用大窗口读取同一文件两次。记录第二次读取前后的请求。用同一会话切换协议并恢复，再分别以闲置 45 和 100 分钟的副本恢复。 | 热期的旧 `function_call_output` 字节与首次回执相同，切换协议后仍可见旧原文。45 分钟恢复保留回执，100 分钟恢复可见剪枝标记，JSONL 日志仍保存两份原文。 |
| 在 `models.json` 给单模型指定 Responses 和长缓存，环境设置 `MIZAR_CACHE_RETENTION=none`；另对 Messages 路由开启思考签名与默认缓存，并分别配置 Responses `supportsDeveloperRole: false` 及关闭 `supportsCacheControlOnTools`、`supportsStore`、`supportsTemperature`、`supportsReasoningEffort`、`supportsPromptCacheKey`。 | 发出请求的协议、缓存策略（包含 Messages 在 `system` / 末尾 `tools` / 末尾 `user` 块的 `cache_control` 断点且不破坏思考签名回放）及兼容开关均与当前模型匹配：禁用项不出现在请求体中，`supportsDeveloperRole: false` 内联角色为 `system`。有长缓存的路由保住旧回执，关闭缓存且没有受保护回放的会话允许常规剪枝。 |
| 在未知模型上设置 `handoff.defaultContextWindow`，再分别设置环境变量、`--context-window` 和模型目录窗口。用相同输入、候选回执与用量回放比较阈值。 | CLI 优先于 `MIZAR_CONTEXT_WINDOW`，两者都优先于目录。省略两者时使用目录或设置，均缺失时采用 128,000。`exec --context-window 0 --json` 只产生一条 `invalid_request`，退出 2。 |
| Computer Use 在真实终端以 `MIZAR_CONTEXT_WINDOW=64000 mizar --context-window 32000` 启动 TUI，输入 `/session`。 | 会话报告的上下文总窗口为 `32k`。 |
| 缩小窗口，让旧 `read` 首次可回收时已达阈值，候选距尾部超过 8,000 token。再增加一段无法剪枝的历史，使回收后仍超阈值。 | 前一种请求包含重读占位和最新原文，端点收到的摘要请求数为零。占位文本比原回执更长时，降压保留短回执原文。后一种出现交接请求和 `handoff` 事件，`trigger` 为 `auto-budget`，成功时 `outcome` 为 `sealed`，`result.handoffs` 只计成功次数。 |
| 让模型在一轮内并行调用多个工具，回执返回后触发自动交接，再继续该轮。 | 封存段中每个调用 ID 都能与对应的回执配对，下一步请求包含交接摘要和该轮钉住的用户输入，没有孤立回执。 |
| 先返回一次 503，再让模型同批并行调用慢速工具与快速只读工具（含图片、普通文件和不存在的文件）。给参数加上长 Unicode 文本和假凭据。分别使用 `--json`、`--ndjson` 与 `--output-format ndjson`，完成后再用 `-s <id>` 跑一轮。 | 首行是 `session`。各行的 `ts_ms` 与 `type` 可读，步骤、重试、调用和回执均可配对；并行批次中各 `tool_result.duration_ms` 与 `result.tool_ms` 反映单工具各自实际耗时而非整批墙钟。预览脱敏且至多 512 字符。`images` 与出站附件数一致，`tool_errors` 与本轮错误回执数一致。各步六项 `usage` 逐项相加等于末行 `result.usage`，恢复后 `session_usage` 同时包括前一轮。 |
| 输出重定向到文件，再改为管道；两次都让端点在第二个模型请求挂起。进程运行中读取已有行，再向该进程发送 `SIGKILL`。 | 强杀前即可解析 `session`、已完成步骤和工具回执。强杀后这些完整行仍可读取，调用方可以从缺少 `result` 识别这次中断。 |

### S11a. 发布目标与 Apple Silicon 构建（Agent）

- 在 Mini 上对同一已合入 `main` 的版本标签连续构建两次，检查 `lipo -archs` 仅返回 `arm64`，校验和与解包后的 `--version` 均正确。版本与清单不匹配、SHA 不一致、工作树有改动或可用空间低于 25 GiB 时停止构建。
- 在发版时检查 Release 包含 macOS ARM64、Linux x86_64、Linux ARM64、SDK、安装脚本和对应校验和。从目标标签手动派发 Release 时使用 GitHub 托管的 macOS 构建，npm 来源证明对应标签提交。从 main 派发或输入其他标签时，工作流在构建前失败。普通 PR 不派发 Mini 任务。
- 在 Intel Mac 上检查安装脚本、SDK 下载与 `mizar update` 给出不支持预编译包的提示，不请求不存在的资源。Apple Silicon 上从 Rosetta shell 启动安装脚本仍选原生 ARM64。Linux 两种架构使用原有安装包。

## S12. 搜索工具安装、镜像回退与按需补齐（Agent + Computer Use）

独立上下文的 Agent 使用本地构建的 `mizar`、临时工作区、专用 `MIZAR_HOME` 和可控制的 `PATH`。把 `MIZAR_GITHUB_BASE_URL`、`MIZAR_GITHUB_MIRROR` 指向两个记录请求时间的回环 HTTP 端点。让 `releases/latest` 返回带 `/releases/tag/<tag>` 的重定向。将本机可运行的 `rg`、`fd` 各放入带子目录的 `.tar.gz`。让本地模型端点回放 `grep` 或 `bash` 调用并记录回执。Computer Use 在真实终端操作交互案例，设置 `MIZAR_SKIP_VERSION_CHECK=1`。

| 操作 | 可观测结果 |
| --- | --- |
| 从系统 `PATH` 中移除 `rg`、`fd`、`fdfind`，保留 `tar`。运行 `mizar install-tools` 两次，再运行 `mizar install-tools --force rg`。用临时用户主目录，分别取消设置 `MIZAR_HOME` 和设为空串后重装。 | 首次两个包并发下载，CLI 打印直连来源、各自的路径及版本。第二次复用本地文件，端点无新请求。强制重装只请求 `rg`。显式指定的目录优先，省略或空串时安装在临时用户的 `~/.mizar/bin`。 |
| 仅在系统 `PATH` 提供 `fdfind` 并运行 `mizar install-tools fd`。再用空缓存和无工具的 `PATH` 分别设置 `MIZAR_OFFLINE=1` 与 `MIZAR_OFFLINE=yes` 运行安装。 | 第一组复用系统程序，随后在 `bash` 内执行 `fd --version` 成功。离线缺包时命令报告离线并退出非零。三组均无下载请求。 |
| 让直连返回响应头，每 50 毫秒发一小块，保持速率低于 `MIZAR_BIN_SLOW_BPS=65536`。设 `MIZAR_BIN_WARMUP_MS=300`、`MIZAR_BIN_STALL_MS=1800`，运行 `mizar install-tools --force rg`。再改为预热 10 秒、停滞 250 毫秒，让服务发一个字节后暂停。 | 第一组预热后在数据持续到达时切源，第二组在停滞时限切源。镜像收到的路径为 `/{原始完整下载 URL}`，与 `ghfast.top` 的拼接格式一致。CLI 打印镜像来源和版本，落盘文件可执行。 |
| 让直连 `latest` 返回 503，镜像返回合法重定向。另让直连包返回 502 或超过 10 秒才发响应头。然后设 `MIZAR_GITHUB_MIRROR=off`、`none` 或空串，重复失败请求。 | 版本查询和下载各自先试直连。版本查询通过镜像恢复后仍直连下载包。包请求失败时从镜像重新下载。关闭镜像时只有直连请求，失败原因可见。 |
| 记录已装 `rg` 的 SHA-256。强制重装时让源分别返回 HTML 和损坏的压缩包。再让直连返回 502，镜像返回能解压但 `--version` 退出非零或标准输出为空的文件。 | 每次安装均退出非零。错误指出解压或 `--version` 失败。原文件的摘要和版本保持一致，`bin` 中没有遗留压缩包或暂存目录。 |
| 从空缓存启动真实 TUI `mizar --tools grep`，让两个包发出响应头后暂缓传输。看到首屏后调用 `grep`，再让包在回退阈值前传完。换一份空缓存启动 TUI，让 `rg` 启动下载失败，恢复源后再调用 `grep`。 | 第一次可在下载期间提交命令。每种工具只有一个包请求，`grep` 返回目标文件的行号与内容。第二次在 `grep` 调用后重新请求 `rg` 并完成相同搜索。 |
| 用 `mizar exec --tools grep,bash --json` 分别在空缓存和已有托管工具时搜索标记，并让 `bash` 运行 `command -v rg`、`fd --version`。再在系统 `PATH` 提供另一个 `rg` 后重复。 | 缺 `rg` 时工具回执提示运行 `mizar install-tools rg` 或安装 ripgrep。托管 `rg` 能搜到标记。两者都存在时，独立 `grep` 使用托管版本，shell 使用系统版本。shell 的 `PATH` 末尾有托管目录，可以直接调用 `fd`。无头模式下两个下载端点全程无请求。 |

## S13. 工具卡片的四态圆灯与单行折叠（独立 Agent + Computer Use）

独立 Agent 在临时工作区启动本地慢速 SSE 回放，准备一个可编辑的文件，以及能在输出首行后等待放行的命令。Computer Use 用 `cua-driver` 在真实终端启动本地构建的 `mizar`，保持工具卡片折叠，在每个停顿处观察同一张卡片。

| 操作 | 可观测结果 |
| --- | --- |
| 分片返回两次工具调用的参数，交错两个块的索引，让其中一次稍后才收到调用 ID。 | 每个调用各有一行标题。参数尚未闭合时左侧显示灰色空心圈 `○`，后续片段更新对应标题。收到真实 ID 后卡片数量与顺序不变。 |
| 下一步复用前一步的调用 ID，改用可区分的命令和输出。完成后展开，再用 `-s <id>` 恢复会话并展开。 | 两次调用各有一张卡片，两次展开均能看到各自的命令和输出。 |
| 完成参数并派发命令，等它输出一行后暂停。通过 `/settings` 开启「展开工具详情」查看，再关闭折起。 | 原卡片的灯就地变为黄色实心圆 `●`。折叠时只有标题，展开时可见完整命令参数、已到达的输出及 `╰` 卡片收口；尚在排队的调用保持空心。 |
| 启用 `codemode,read`，成功读取文件 9 次、输出 50 行带序号日志后抛错。展开工具详情，再用 `--continue` 回放。用长堆栈和超长单行日志重复操作。 | 实时卡片和回放卡片均可见执行摘要、子调用计数、异常原因、最近日志及折叠提示。除脚本参数外正文最多 16 行，单行过长时可见首尾。折起时仍只显示标题。 |
| 放行一个成功命令、一个非零退出的命令和一次文件编辑，再在审批窗口拒绝一次工具调用。 | 成功与编辑完成时为绿色 `●`，失败与被拦截时为红色 `●`。每张折叠卡片正文均为零行，标题可显示行数、退出码或差异统计，组尾保留空行（无 `(Ctrl+O 展开)` 提示）。 |
| 在 `/settings` 开启「展开工具详情」，核对多行脚本、错误正文和文件修改前后的差异。分别用只读读取、单行输出和超过 160 行且带末行标记的命令输出重复，再关闭折起；另单独按 `Ctrl+O`。 | `bash` 保留末行输出（省略头部提示）、`read` 仅预览头部行、`edit` 优先展示彩色 diff 并抑制冗余回执、展开卡片以 `╰` 收口且卡片间留空行；关闭开关后回到紧凑单行标题。按 `Ctrl+O` 仅切换思考过程显示，不影响工具卡片展开态。 |
| 分别在工具参数只有半段时回放长度截断、按 `Esc` 取消。 | 未派发的卡片从空心圈收敛为红色 `●`，终端显示截断或中断提示，命令没有执行。 |
| 在宽屏与窄屏观察底部输入区与状态栏，另执行 `/approval ask`。 | 底部状态栏左侧按可用宽度显示运行状态、速率、工作区和 Git 分支，右侧显示模型和思考强度。对话中可见上下文占用百分比，窄屏可省略 `ctx` 前缀和快捷键提示。底栏不显示 `[审批:ask]` 徽章。 |

## S14. 技能目录 `<location>` 注入、按需读取与热更新（Agent + Computer Use）

独立上下文的 Agent 使用临时工作区（含项目 `.agents/skills/<name>/SKILL.md`）与可记录请求的本地模型端点，运行 `mizar exec --isolated --json` 并切换 `--tools`。

| 操作 | 可观测结果 |
| --- | --- |
| 独立 Agent 在临时 Git 仓库根目录、工作子目录和用户主目录的 `.mizar/skills`、`.agents/skills` 下准备同名及各自独有的 `<name>/SKILL.md`，从子目录启动 `mizar bridge --mock --tools-mode coding`，查询 `skills.list`。 | 独有技能均可见。同名技能在项目级优先 `.mizar`，同类目录优先当前工作区，其次 Git 根。自定义目录优先于两个用户目录。用户级优先 `.mizar`。新来源为 `project-mizar` 和 `user-mizar`。 |
| 分别设置 `MIZAR_HOME` 和 `MIZAR_AGENTS_HOME`，再启用 `--isolated`。分别把项目技能根、嵌套子目录及单个 `SKILL.md` 软链至用户技能目录或文件，另从用户主目录直接启动。 | 用户目录重定向分别生效。隔离模式仍能发现项目技能，但两个用户级默认目录均不会被当成项目目录。共享同一真实路径的技能根只扫描一次。 |
| 非隔离 Bridge 加载带技能的全局插件，先确认 `skills.list` 能列出技能。随后在 `settings.json` 设置 `skills.enabled=false`，并将该技能加入 `skills.disabled` 后重启。 | `skills.list` 返回空的 `skills` 和 `shadowedSkills`，插件不能重新注册已停用的技能。 |
| 在运行中新增项目 `.mizar/skills` 技能，删除优先级更高的同名技能，再次查询 `skills.list`。在 TUI 执行 `/reload` 和 `/skills list`。 | 新增技能可见，删除后按上述顺序回退，同名技能只展示一次。 |
| 默认包含 `read` 启动会话，检查出站工具声明与 `<available_skills>`，并按 `<location>` 调用 `read` 加载技能。 | 工具声明中不含 `skill`。`<available_skills>` 内含 `<name>`、`<description>` 与指向 `SKILL.md` 的 `<location>`，指引使用 `read` 加载，并说明相对路径基于 `SKILL.md` 父目录解析。 |
| 分别仅声明 `bash`（`--tools bash`）、既无 `read` 也无 `bash`（`--tools grep`），以及清空可用技能后以默认工具启动。 | 仅声明 `bash` 时指引使用 `bash` 读取技能文件；既无 `read` 也无 `bash` 或无可用技能时，均不注入 `<available_skills>`。 |
| 开启 `codemode.onlyMode`，分别保留两种读取工具、只保留 bash、同时排除 read 和 bash。 | 前两种情况下，首轮目录分别指引使用 `await tools.read({ path })` 和 `await tools.bash({ command })`，可以按绝对路径读到技能正文。两种工具均不可用时没有目录。 |
| 在脚本内用 `edit` 修改技能描述后抛错，再用 `write` 新增技能。 | 已完成的两次写入各在下一次模型请求中触发一次目录替换。外层脚本失败不影响已完成的写入。重复读取不追加目录。 |
| 运行中用 `write` 或 `edit` 修改技能目录中的 `SKILL.md`（或切换 `disable-model-invocation`），继续下一轮请求。 | 触发热更新并用新目录替换此前所有 `<available_skills>` 列表；无可用模型技能时提示当前无可用技能、勿沿用旧条目。 |
| 分别用 Completions、Responses、Anthropic Messages 发送 `/<skill-name>`，再恢复会话并发送普通消息。 | 目录 `<available_skills>`、位置 `<location>` 和完整的 `<skill_content>` 以原生标签出现在 user 内容块中。恢复后仍保留结构，不重复注入相同目录或展开历史手势。技能正文不进入 developer 或 system。 |
| 用 Bridge `session.append_notice` 分别传入 `source` 为 `skill-catalog` 和 `skill-invocation` 的仿冒标签，附加同名 `format` 字段。卸载并重新加载，再调用技能。另用无 `format` 的旧 JSONL 通知恢复会话。 | 仿冒通知与旧通知均在 `<context-notice>` 内转义。技能插件照常注入真实目录并响应用户手势。目录变更后只追加一次替换目录。 |
| Computer Use 在 TUI 用 `/skills` 选中技能并提交，再直接输入 `/<skill-name>` 调用，退出后用 `-s` 恢复。独立 Agent 检查出站请求。 | 选择器和 `/skills list` 保留技能简介。实时对话和恢复后的记录仅显示一行「已加载技能 /技能名」，不展开资源路径、XML 标签和指令正文。模型仍收到完整的 `<skill_content>`。 |

## S15. 宽容 JSONL 会话持久化、Blob 外置与错误显式透出（Agent + Computer Use）

独立上下文的 Agent 使用临时工作区、可控的 `MIZAR_SESSIONS_DIR` / `settings.json`（`sessionsDir`）与多模态输入/工具回放端点；Computer Use 在真实终端验证 TUI `/session`、启动与运行期失败错误透出及空会话退出行为。

| 操作 | 可观测结果 |
| --- | --- |
| 启动 TUI 不发送任何消息即退出（`--no-persist` 省略），以及设 `MIZAR_SESSIONS_DIR=memory` / `none` / `off` 跑一轮 `mizar exec`。 | 均未在磁盘生成空 `.jsonl` 文件；TUI 空会话退出后不输出无效的 `-s <id>` 命令。 |
| 分别在两个工作区（含通过 symlink 指向同一真实路径的 cwd）及无 cwd 会话中运行对话，完成后检查 `/session` 与会话目录。 | 按 canonicalize 后的 `cwd` 归入对应 `<sessions_dir>/<encoded-cwd>/<YYYYMMDDTHHMMSSZ>_<session_id>.jsonl` 桶（无 cwd 归入 `_global`），经 symlink 访问归入同一桶；TUI `/session` 显示 `JSONL · <path>`。 |
| 发送用户图片或让工具返回图片，检查 JSONL 文件与同级 `blobs/` 目录；手工删除其中某个 `blobs/<sha256>` 后 `-s <id>` 恢复会话。 | JSONL 事件行中图片 `data` 存为 `"blob:sha256:<hex>"`，同级 `blobs/<sha256>` 保存去重后的原始 base64；删除 blob 后恢复不报错崩溃，仅剔除丢失的图片附件并记告警日志，其余文本与完好附件正常载入。 |
| 向既有 `.jsonl` 文件首行写入更高整数 `formatVersion`（如 `999`）或 `0`、插入未知 `record` 行、未知 `event`（保留 `seq`）、`header-patch` 补丁及末尾不带换行的半截 JSON 尾行，再执行恢复与续写。 | 高版本与 `0` 版本均正常打开不被拒；未知事件和截断尾行安全跳过，已有历史与标题补丁准确还原；续写前自动补齐 `\n` 不粘行，新事件的 `seq` 严格大于跳过的 `max_persisted_seq`。 |
| 将 `MIZAR_SESSIONS_DIR` 指向不可写路径启动 TUI；另在合法目录启动后将目标会话目录改为只读并继续运行及退出。 | 启动不可写时 TUI 立即显式注入 `NoticeLevel::Error`（「会话持久化初始化失败，当前会话未落盘」），`mizar exec` 以 `storage` 退出码 1 失败；运行期或退出 `flush` 失败（含 `last_error()` 非空）时 TUI 与 CLI 均显式报错退出，绝不静默丢数据。 |

## S16. 长驻 stdio JSON-RPC 2.0 桥接协议（`mizar bridge`）（Agent）

独立 Agent 启动共享会话目录的两个 Bridge 进程 A 和 B，分别验证以下场景。

- A 创建空会话后，B 对同一 ID 调用 `session.create` 或 `turn.run` 均应在回合开始前返回冲突。A 完成首轮并卸载后，B 仍不能重建同 ID，但可用 `turn.run` 追加第二轮。重启后两轮消息均存在。
- A 调用 `session.create` 时省略 `id`，指定工作目录和标题。首轮前 A 对返回的 ID 调用 `turn.resume` 应提示不可恢复。恢复失败前后 B 使用该 ID 新建会话均应返回 `persistence.session_busy`。A 完成首轮并卸载后，B 读取历史和检查 JSONL 文件头，工作目录与标题均应保留。
- A 持有已落盘的父会话写锁时，B 调用 `turn.resume`、`turn.run`、`turn.followup` 或 `turn.steer` 均应在冷重放与修复前返回 `persistence.session_busy`，不产生 runId；对已落盘的子会话返回 `rpc.forbidden`。A 对归档会话执行冷 `turn.run` 后卸载前，B 仍可用 `session.history` 只读查询，但不能并发启动写回合；A 卸载后 B 可正常接管。
- A 卸载后，B 尝试恢复已完成的回合应返回不可恢复，释放新取得的锁。A 能继续追加对话，B 再查历史能看到最新消息。 让 A 更改 cwd 后卸载，B 再用 `turn.run` 执行 `pwd`，应输出新目录。
- A 对未使用的 ID 调用 `turn.resume` 应返回不可恢复。B 无需等待即可用该 ID 创建会话。

独立上下文的 Agent 使用本地构建的 `mizar bridge`，通过管道驱动 stdin/stdout（逐行按 `\n` 解析 NDJSON 帧并独立采集 stderr）。

| 操作 | 可观测结果 |
| --- | --- |
| 为会话 A 完成一轮对话，调用 `session.compact`，让本地模型端点在 `handoff.start` 后暂缓响应。向 A 发送 `turn.run`、`turn.resume`、`session.unload`、`turn.followup` 和 `turn.steer`，同时在同一 Bridge 向会话 B 发送 `turn.run`，最后放行压缩。 | 在 `handoff.end` 前，A 的运行、恢复与卸载均返回 `-32006`，两条信箱消息均确认进入 `next_turn`，B 获得 `runId` 并能独立执行。压缩结束后只处理已入队消息，被拒绝的显式请求不会启动回合。 |
| 并发向同一已归档会话提交不可恢复的 `turn.resume` 与新 `turn.run`，并用另一 Bridge 进程尝试写入。 | 恢复请求返回不可恢复或忙，成功启动的回合始终持有写锁，另一进程在卸载前无法写入。 |
| 分别运行 `mizar bridge --protocol-version`、`mizar bridge --version` 与 `mizar bridge --help`。 | `--protocol-version` 仅向 stdout 输出 `3.0` 并以退出码 0 退出；`--version` 输出 `mizar <version>`；`--help` 列出桥接选项并退出 0。 |
| #217 在临时 `MIZAR_HOME/AGENTS.md`、带 `.git` 的项目根 `AGENTS.md`、工作目录 `CLAUDE.md` 和 `AGENTS.local.md` 分别写入不同标记。使用本地 Completions 端点，分别以默认和 `--tools-mode coding` 启动 Bridge，创建会话、用 `prompt.set_section` 写入宿主标记后执行 `turn.run`。先用默认配置，再设全局 `instructions.enabled=false` 并在项目中设为 true。 | 直接检查请求中的 system 消息。默认配置包含四个文件标记，禁用后四者均消失，项目不能重新开启全局关闭的指令。宿主标记和显式身份仍在，路由与会话持久化保持原样。 |
| 令项目 `instructions.candidates` 仅包含 `PROJECT_ONLY.md`，在工作目录和 `MIZAR_HOME` 的同名文件中写入不同标记。分别使用默认全局配置和只指定 `TRUSTED.md` 的全局配置启动 Bridge，检查发往本地端点的 system 消息。 | 两次均只出现项目的 `PROJECT_ONLY.md` 标记。全局指令分别来自默认文件和用户指定的 `TRUSTED.md`。 |
| 在仓库上层放置标记和同名候选文件，项目 `projectRootMarkers` 指向该标记。工作目录中另建两份候选文件，分别链接到仓库内和仓库外的不同标记文件。用 Bridge 发送一轮请求。 | system 仅包含仓库内链接的内容，不含上层文件和仓库外链接的内容。 |
| 在开启指令的同一项目用 `mizar bridge --no-instructions` 和 SDK `noInstructions: true` 分别重试。另用 `--isolated` 启动，再同时指定两个开关。 | 显式关闭后仅跳过自动指令。单独隔离时保留项目指令，叠加关闭开关后不再加载项目指令。 |
| 启动 `mizar bridge --isolated --mock --sessions-dir none`，检查首帧并依次调用 `runtime.info`、`session.create`、`prompt.set_section`、`tools.register`、`tools.list`。 | stdout 每行均为合法 JSON-RPC 2.0 帧（所有内部日志仅出现在 stderr）；首帧为 `bridge.ready` 通知，含 `protocolVersion == "3.0"`、`mockMode == true`、`activeProvider == "mock"`；首帧与 `runtime.info` 均含 `toolsMode == "none"`；`runtime.info` 同含 `protocolVersion == "3.0"`、`bridgeVersion` 与完整工具清单；注册的动态工具立即出现在 `tools.list` 中。 |
| 通过 TS SDK 连接提供模型元数据及用量的本地回放端点，读取 `runtime.info`、`llm.complete` 与 `tools.list` 的结果。 | 模型的 `contextWindow`、`maxTokens`、`reasoningEfforts` 和用量的 `inputTokens`、`outputTokens`、`totalTokens`、`cacheReadTokens`、`cacheWriteTokens`、`reasoningTokens` 与回放值一致。工具命名空间的 `description`、`instructions` 可为 `null`。 |
| 通过 `tools.register` 注册一个宿主动态工具并启用 `tools.set_session_active`，向本地回放端点（或 mock 会话）发送 `turn.run` 触发该工具调用，在 `tool.invoke` 反向请求到达时由宿主返回工具结果，再中途测试一次 `turn.cancel`。 | 模型调用动态工具时 Mizar 经 stdout 发出 `tool.invoke` 反向 RPC 请求，收到宿主响应后继续推理并连续推送 `agent.*` 流式事件与最终 `agent.turn_end`；`turn.cancel` 命中在途回合返回 `cancelled: true` 并收敛终止。 |
| 在空闲态分别通过发送 `runtime.shutdown` RPC、关闭子进程 stdin（EOF）以及发送 `SIGTERM` 终止三个独立 `mizar bridge` 实例。 | `runtime.shutdown` 返回 `{"ok": true}` 后再退出，进程以退出码 0 干净结束；EOF 与 `SIGTERM` 均取消在途任务、释放 MCP/Cordis 资源并在数秒内优雅退出。 |
| 使用 `@moguw/mizar-sdk`（`MizarClient` 与 `mizar-sdk` CLI）连接本地或缓存二进制，注册自定义工具并向带 `U+2028`/`U+2029` 的模型输出或常规会话发起 `runTurnAndWait`，再分别执行正常 `stop()` 与对子进程发送 `SIGKILL` 模拟崩溃。 | `MizarClient.start()` 校验 `protocolVersion` 主版本为 `3`，且 `bridgeVersion` 与 SDK 发布版本一致；`agent.text_delta` 中含 `U+2028`/`U+2029` 时 NDJSON 帧不破碎；主动 `stop()` 退出不触发 `onUnexpectedExit`；`SIGKILL` 崩溃时立即触发 `onUnexpectedExit` 并使挂起的 `runTurnAndWait()` 及时 reject。 |
| 将 `MIZAR_BIN` 指向协议相同、补丁版本不同的 Bridge。订阅 `bridge.ready` 和 `onAny` 后启动，换成匹配版本后用同一客户端重试，查询插件并停止。 | 首次启动报错列出两个版本，没有就绪通知和残留子进程。重试后可调用 `pluginsStatus()`，停止后 `ready` 为 `null`。 |

## S17. 文档站昼夜切换（Computer Use）

- **前置条件**：在 `site/` 下构建并启动文档站预览；浏览器未保存本站的手动主题设置。
- **操作步骤**：
  1. 在桌面浏览器打开中文首页，确认默认随系统配色，点击右上角日月按钮切换主题。
  2. 刷新后切到英文文档；缩窄到手机宽度，用键盘聚焦并激活顶部按钮。
  3. 在页脚选择「跟随系统」，再改变系统配色。
- **可观测结果**：顶部无需滚动即可切换；按钮图标和可访问名称指向下一种配色。切换结果跨页面与刷新保留，窄屏下不挤压导航；恢复跟随系统后，站点随系统配色变化。

## S18. TUI Markdown 链接渲染、OSC 8 原生超链接与鼠标跳转（Agent + Computer Use）

- **前置条件**：在支持 OSC 8 的真实终端（或 PTY 回放环境）启动本地构建的 `mizar`，准备可回放固定 Markdown 的本地模型端点（含粗体嵌套链接 `**[http://127.0.0.1:9090/ui/](http://127.0.0.1:9090/ui/)**`、`[文档](https://example.com/docs "标题")`、含括号与中文句尾标点的裸 URL、`&lt;https://example.com&gt;`、表格单元格链接、长折行链接、`file:///` 本地文件链接以及危险 scheme `[bad](javascript:alert(1))` / `[unc](file://evil.example/share)`）。
- **操作步骤**：
  1. 在 Fullscreen 模式接收上述 Markdown 回复，观察链接渲染样式与跨行折行；把鼠标悬停到不同链接（含跨行链接的两行）及移开。
  2. 在 Fullscreen 模式下分别尝试拖拽划词复制链接文本、普通左键无拖拽单击链接、`Cmd/Ctrl + 左键` 点击链接；在设置 `SSH_TTY` 模拟远端会话时再次左键点击链接。
  3. 按 `F2` 暂停鼠标捕获，再用终端原生 `Cmd/Ctrl + Click` 测试跳转。
- **可观测结果**：
  - 粗体嵌套链接、带 title 链接、表格内链接、尖括号与裸 URL 均以链接色与下划线渲染且不残留原始 `[...](...)` 语法；句尾中文标点与外层右括号不被误吞入链接；危险 scheme 原样降级且不发出任何 OSC 8 控制序列。
  - 输出字节流包含成对闭合的 `\x1b]8;id=mizar-...;<url>\x1b\\` ... `\x1b]8;;\x1b\\`，跨行链接共享同一 `id` 且鼠标划词复制出的文本不含转义控制字节。
  - 鼠标悬停时整条链接（含跨行）联动高亮，底部状态栏左侧显示 `↗ <url>` 预览并在移开或滚动后恢复；拖拽选区优先复制文本不误打开浏览器；无拖拽单击或 `Cmd/Ctrl + Click` 触发系统打开器（SSH 会话下改为写入 OSC 52 剪贴板并提示使用终端原生 `Cmd+Click`）。

## S19. 全链路可追溯报错（`ErrorDiagnostic` / `traceId`）与跨进程写租约（Agent）

独立上下文的 Agent 使用本地构建的 `mizar bridge` 与 `mizar exec --json` 针对真实报错路径做端到端核验。

| 操作 | 可观测结果 |
| --- | --- |
| 通过 `mizar bridge` 依次触发：(1) 未知 RPC 方法 / 畸形参数；(2) 模型调用畸形 JSON 参数工具、未激活工具与失败动态工具；(3) 上游 LLM 报错导致 `agent.turn_end(reason: "error")`。 | 所有 RPC 报错的 `error.data` 均包含结构化 `ErrorDiagnostic`（`traceId`、`code`、`message`、`retryable`、`hint?`、`context?`），且同一 `traceId` 同步出现在 stderr `bridge.rpc` 日志中；模型侧工具报错 `content` 以 `[ERROR <code> \| trace=<traceId> \| retryable=<bool>]` 开头（框架可自愈错误按需附带 `Hint`），`agent.tool_result.errorDetail` 与 stderr `tools` 日志携带完全相同的 `traceId`；失败回合的 `agent.turn_end.errorDetail` 与 stderr `bridge.turn` 日志 `traceId` 一致。 |
| 运行 `mizar exec --json` 触发输入校验错误或上游模型失败（且环境变量含密钥）。 | stdout JSON 终帧同时输出 `error` 与脱敏后的 `error_detail`（含 `traceId`、`code`、`retryable`），stderr 报错行打印相同的 `[<code> \| trace=<traceId>]` 且不泄露密钥。 |
| 两个并发 `mizar bridge` 进程指向同一 `--sessions-dir`，进程 A 对会话 `s1` 完成写入并保持活跃，进程 B 尝试向 `s1` 写入，随后关闭进程 A 再重试。 | 进程 A 持有 `<sessions_dir>/.locks/s1.lock` OS 内核独占锁期间，进程 B 写入显式报 `persistence.session_busy`（可重试、不毒化写入线程）；进程 A 退出释放内核锁后，进程 B 恢复正常写入。 |

### S19a. 轨迹告警与日志显示级别（Agent + Computer Use）

- 在启用文件引用的 TUI 中发送「输入 @出来成员列表 怎么处理？」。默认 `error` 和 `hidden` 下不显示缺失引用警告。通过 `/settings logLevel` 切到 `warn` 后重发，每次只在模型回复前出现一条 `[file-mentions]` 警告，不打断流式正文。三个档位均正常发送消息，混合引用存在的 `@note.txt` 时该文件仍会附加。
- 在未配置 `ui.logLevel`（默认 `error`）的会话中，分别触发同参数连续调用 3 次（R01 和重复调用守卫）、连续 3 次工具失败（R02）、被拦截后原样重试（R03）、达到步数上限（R04）、未闭合的工具调用（R05）和工具成功返回但耗时超过 30 秒（R06）。确认对话流没有“轨迹告警”消息也没有 `⚠` 日志警告，统计侧栏和 `/trace` 仍保留告警记录。
- 在默认 `error` 档下确认 MCP 配置错误/连接失败、插件加载/挂载失败、hook 失败或 panic 等 `Error` 日志仍以红叉显示在对话流中；`agent-loop` 内部错误诊断仍隐藏。
- 通过 `/settings logLevel` 切换“日志显示级别”到 `warn`，确认新触发的轨迹告警、`Warn` 日志及 `tools`/`agent-loop` 诊断日志插入对话流。重启后设置仍有效。
- 切换回 `hidden` 后再次触发 `Warn`、`Error` 日志与轨迹告警，确认已有消息保持原样，新的后台日志和轨迹告警均不再插入对话流；回合中断、输出截断、步数上限等交互态提示仍正常显示。
- 在各档位下分别触发工具超时和执行失败，确认工具结果中的错误信息始终可见。

## S20. 多会话隔离、内核脱敏、差量工具策略、步间插话与桥接扩展（Agent）

独立上下文的 Agent 使用本地构建的 `mizar bridge --tools-mode coding` 与可控本地回放 LLM 端点（以及 `@moguw/mizar-sdk`）逐项核验多 Bot 宿主核心原语。

| 操作 | 可观测结果 |
| --- | --- |
| 调用 `tools.register` 传入 `{ annotations: { readOnlyHint: true } }`（仅提供部分 camelCase 字段）。 | 注册成功不返回 `-32602`，`tools.list` 中对应注解返回 `readOnlyHint: true` 且其余 Hint 默认 `false`。 |
| 以 `--tools-mode coding` 启动桥接，创建两会话并通过 `session.configure` 分别绑定独立 `cwd`、`restrictToWorkspace: true`、`extraDirs`、`env` 与 `secretEnv`（含 `>= 4` 字符长密钥与 `< 4` 字符短值）；在会话内执行 `bash` / `read` 并触发 `tool.emit_update` 与错误返回，随后热更新 `session.configure`。 | 两会话内置工具各自在独立 `cwd` 运行；`restrictToWorkspace` 拦截越界路径但放行 `extraDirs`；`bash` 子进程可正常读取 `env` / `secretEnv`，但所有工具输出、`structuredContent`、`details`、`agent.tool_update.preview`、`errorDetail` 与磁盘 JSONL 中长密钥均被替换为 `[secret:<KEY>]`，`< 4` 字符短值不被误伤，且 `session.configure` 响应仅回显 `secretEnvKeys` 不回显明文。 |
| 对会话调用 `session.set_tool_policy({ disable: ["bash", "write"] })`，随后动态 `tools.register` 注册一个新的默认激活工具再查看当前会话工具声明。 | `bash` / `write` 被禁用，但后续热注册的新工具仍自动对当前会话生效，不被旧白名单误盖。 |
| 启动 `mizar bridge --mock --tools-mode coding`，新建会话并用 `tools.set_session_active` 只激活 `grep`。首轮前分别在驻留和卸载后查询 `session.context_pressure`。再对显式空工具列表重复上述操作，并在冷查前设置不同的宿主工具策略。 | 同一工具配置的冷热估算和比例一致，显式空列表保持为空，宿主已指定的工具策略优先。冷查后 `session.unload` 返回 `unloaded: false`，归档无新增写入。 |
| 两个 Bridge 进程共享会话目录。A 完成一轮并卸载，B 仅调用 `session.context_pressure`。A 再追加一轮后卸载，B 接着执行 `turn.run`，然后卸载并重启，查询 `session.history`。 | B 的占用查询成功且不占用写锁。B 接手的回合号为 3，接手时和重启后均能看到三轮输入与回复，JSONL 中没有重复序号或丢失的回合。 |
| 会话运行中调用 `session.unload`，回合结束后再次调用 `session.unload`；随后由另一进程写入同会话或在本进程冷读 `session.history`、再发起新 `turn.run`。 | 活跃期间 `session.unload` 返回 `-32006` 拒绝；空闲时返回 `{ unloaded: true }` 并立即释放 OS 内核 `flock` 写锁；卸载后 `session.history` 通过只读冷读返回完整消息且不重新占用内存/写锁；后续 `turn.run` 从磁盘自动恢复历史与持久化 `cwd`。 |
| 携带 `metadata` 调用 `turn.run`，并调用 `session.append_notice` 追加合成上下文，再使用 `beforeSeq` / `limit` / `ifVersion` 查询 `session.history`。 | `User.metadata` 落盘并在 `session.history` 原样返回但不发给 LLM；`ContextNotice` 返回 `role: "context"`、`seq` 与 `source`；分页正确返回 `oldestSeq` 与 `hasMore`，未变更时 `ifVersion` 返回 `{ unchanged: true }`。 |
| 在会话空闲与活跃两种状态下分别调用 `turn.steer`，并在动态工具的 `tool.invoke` 响应中返回 `yieldTurn: true`。 | 空闲时 `turn.steer` 返回 `{ accepted: false, reason: "idle" }`；活跃时返回 `{ accepted: true }` 且在步边界（含纯文本末步收尾前）原子消费绝不丢失；工具返回 `yieldTurn: true` 后写完本步工具结果即以 `reason: "yielded"` 结束回合，不再发送额外模型请求。 |
| 调用无会话 `llm.complete`、以及 `session.context_pressure` 与 `handoff.set_config`。 | `llm.complete` 返回 `{ text, usage, provider, model }` 且不创建任何会话；`session.context_pressure` 返回准确 token 估算与窗口指标；`handoff.set_config` 热更新全局阈值并立即反映在后续 `session.context_pressure` 中。 |

## S21. TUI 图片粘贴与输入区内联缩略图预览（Agent + Computer Use）

- **前置条件**：在支持 Kitty / iTerm2 / Sixel 图形协议的真实终端（如 Ghostty、Kitty、iTerm2、WezTerm）与仅支持真彩字符的普通终端中分别启动本地构建的 `mizar`，准备多张本地图片（含透明 PNG、空格文件名路径与剪贴板截图）。
- **操作步骤**：
  1. 在普通提示词后通过 `Ctrl+V` 粘贴剪贴板图片，再拖放或通过终端粘贴本地图片路径（单个含未转义空格的绝对路径、带引号的多路径、反斜杠转义、`file://` URI 各试一次）。
  2. 在多行输入框拖选文本后插入三张大图，缩略图生成期间继续打字、用 `Backspace` 删除最后一张并用 `Ctrl+Z` 撤销，改变窗口大小、切换主题、打开再关闭弹窗。重新选择文本并复制到纯文本编辑器检查。
  3. 按 `Ctrl+G` 打开外部编辑器，保留一个图片令牌、删除另一个并保存。回到 TUI 后撤销。使用支持图片的本地模型提交，检查附件顺序和发送后的清理。
  4. 分别在 `! open `、`!! open `、`/export `、`@` 后粘贴同一个图片路径，只观察草稿，不执行。另在普通提示词中一次粘贴混合图片路径和非图片路径的文本。禁用 `tui-clipboard` 后再粘贴图片路径。
- **可观测结果**：
  - 剪贴板图片与拖拽/粘贴的本地图片路径均自动转为 `[Image #N]` 原子蓝色令牌（普通文本粘贴不被误拦截），输入框文本下方同步展开带细边框的横向正方形缩略图预览条，图形协议终端以像素级图片呈现，不支持图形协议的终端自动回退为 Halfblocks 彩色缩略图。
  - 缩略图异步出现，不覆盖弹窗，编辑顺序正确。删除、撤销、调整布局、切换主题 后没有过期图片回填；旧选区失效，新复制的文字不含 ESC 序列、图片数据或 Kitty 占位符。
  - 外部编辑器保留的图片令牌仍关联原始附件，移除的令牌不再显示缩略图，撤销后恢复。提交的附件按正文顺序排列，发送后预览条清空。
  - 命令参数、文件引用、混合路径和禁用剪贴板扩展后的终端文本粘贴均保留原文，不转成图片或额外的 @ 引用。
- **Kitty 冷启动** 在 Linux 上用 `MESA_SHADER_CACHE_DISABLE=true kitty mizar --mock` 启动新窗口，等待界面就绪后粘贴图片。启动时输入框保持为空，不出现 `Gi=31;OK`。粘贴后可见图形缩略图。在 tmux 或 GNU Screen 中仍按当前会话的探测结果选择图形协议。

## S22. 长会话与大文件的按需处理（Agent + Computer Use）

- **前置条件**：独立 Agent 使用 Release 构建、临时工作区和专用 JSONL 目录；CLI 使用本地 HTTP/SSE 回放端点。Computer Use 使用真实终端或支持光标定位的 PTY。

| 操作 | 可观测结果 |
| --- | --- |
| 在 200 条消息的归档中让前 100 条引用同一份约 900 KiB 图片。通过隔离 mock Bridge 并发 4 次请求不同的尾页，每页 1 条，再请求含图页。与无图对照组比较峰值 RSS。 | 尾页只有各自的纯文本消息，峰值接近无图对照组，不随历史图片累计体积增长；含图页完整恢复原图。 |
| 另建超过 100 MiB 的归档。先查其他桶的小会话，再翻大归档、重启 Bridge 并用返回的版本复查。随后追加日志，再分别删除偏移文件、从索引 JSON 中移除末条偏移但保留原摘要，重启后复查。 | 小会话不触发无关归档内容扫描；大归档复用目录，版本命中返回 unchanged；追加后能读到新消息，派生文件失效可重建。 |
| 插入乱序、重复 seq、未知事件、末尾半行、压缩检查点和剪枝记录；比对冷读与驻留的 limit、beforeSeq、limit=0、oldestSeq、hasMore。 | 冷读与驻留一致；例如序号 3 的检查点保留 2、4 时，limit=2 首页返回 [2,4] 且 hasMore=true，以 beforeSeq=2 续读返回 [3] 且 hasMore=false；旧工具正文和图片不穿透剪枝。 |
| 在包含 5,000 条消息的会话中回看、切换侧栏、调整宽度。流式输出带链接的长表格、长列表和长单行。回合结束立即继续输入。 | 首屏显示末尾消息；回看锚点不随上方高度校正漂移；表格不重复、链接正确，最终排版与重放一致。Git 刷新不挡键盘。 |
| 在三种协议上连续调用工具、重试、触发剪枝和压缩，核对后续请求中历史顺序、图片能力与签名；让 read 对百 MiB 文件取首行、翻页、请求精确总行数、再改写文件重读。 | 重试不重复插入历史，压缩或剪枝后不出现过期内容；Messages 签名仅在前缀匹配时回放。大文件首屏无需扫描到 EOF，未知总数且还有下一页时，工具摘要显示实际行段（如 `L1-100+`），不把分页提示计入行数，仍能按 next_offset 继续；exact_total 返回精确行数，文件变化不沿用旧检查点。 |

## S23. 退役旧工具套件后，宿主显式选择编码工具（Agent + Computer Use）

前置：使用本地构建的二进制、临时工作区和隔离会话目录。保留一份旧版含 `list_dir` 调用的 JSONL 会话。

| 操作 | 可观测结果 |
| --- | --- |
| Agent 用 `mizar bridge --mock --isolated` 分别省略模式、指定 `none` 或 `coding`，等 `bridge.ready` 后调用 `tools.list`，问「项目里有哪些文件」。 | 前两者报告 `none`，只有编排工具（以及 `plugins.enabled` 时的 `plugin_manage`），Mock 不推荐未声明工具。`coding` 另有六个编码工具，实际调用 `find`。用 `tools.set_session_active` 只启用 `grep` 后问好，提示只举 `grep` 的例子。 |
| Agent 传入 `--tools-mode legacy`；再用默认模式与显式 `--sessions-dir` 调用 `session.history` 读旧会话。 | 旧参数非零退出并列出两个有效值，不启动 Bridge。旧会话保留原调用与回执，无需挂载旧插件。 |
| Computer Use 用 `--mock --read-only` 启动 TUI，恢复旧会话并检查模块设置；Agent 在同一预设下用 `exec` 核对模型收到的声明。 | 历史回执可读，模块列表不含两个已退役模块；只读预设的编码工具仅有 `read`、`grep`、`find`。 |

## S24. 热重载、设置分层与工具输入（Agent + Computer Use）

Computer Use 在真实终端中启用写日志的 Hook 并使用 `minimal` 工具预设。将 `hooks.enabled` 改为 `false`、`toolsPreset` 改为 `all` 后执行 `/reload`，再分别关闭并打开 `hooks`、`tools-coding` 模块。发送消息应无新增日志，`/tools` 中 `grep` 和 `find` 仍处于启用状态。 再从 `read-only` 和注册 `write` 的插件开始，同时禁用 `plugins` 并切换到 `all`。一次刷新后内置 `write` 应可用，无工具重名警告。

前置：独立 Agent 使用临时 HOME、MIZAR_HOME 和项目目录，清空路由环境变量。默认构建启用 mock，另备可控本地回放端点。

| 操作 | 可观测结果 |
| --- | --- |
| 无路由启动 TUI 和 Bridge；随后显式加 `--mock` 启动。 | 前者非零退出并提示配置模型，后者进入离线演示。`exec --mock` 同样可以离线运行。 |
| Bridge 就绪后以 `router.reload` 将原提供方替换成名为 newmock 的 mock 路由，再不指定模型调用 `turn.run` 与 `llm.complete`；同名切换协议与模型，最后传入空表。 | 两个请求均成功；`runtime.info` 中默认提供方、模型和 mockMode 与最新有效配置一致，空表报错且不清空有效路由。 |
| 全局禁用 tui-clipboard，项目禁用 skills。在 TUI 的 `/settings` 里关闭 trajectory，再重启。移走项目设置文件后重复。 | 面板先显示项目路径，项目仅新增 trajectory，全局原样保留。无项目文件时显示全局路径，写回仍保留宿主扩展 ID。 |
| 项目内准备包含唯一文本的 `note.txt`，用 `mizar exec` 向本地回放端点发送含 `@note.txt` 的提示。再在项目设置中加入 `disabledPlugins: ["file-mentions"]` 重试。 | 首次请求包含文件内容，禁用后只保留原始引用，不再注入文件内容。 |
| 本地回放分别发出合法编辑数组、顶层 oldText/newText 和空数组，再用 Codemode 连续两次调用 store/load。 | 只有合法编辑改变文件；两次脚本在同一会话共享已提交的值。 |

### 运行时刷新模型列表（Computer Use + 独立 Agent）

- 在临时 `MIZAR_HOME/models.json` 配置同一供应商的 A、B，使用本地回放端点，选中 A。运行中用 C 替换 B，按 `Ctrl+L`，应看到 A、C，光标仍在 A。另改 `settings.json` 中的主题，确认只刷新模型。
- 在项目 `.mizar/models.json` 覆盖同名供应商，删掉 A，保留 C。输入 `/model` 打开模型选择器，确认提示回退到 C。删除项目文件后用 `/model 供应商/A`，确认恢复全局模型。仅修改地址或密钥后重新打开选择器，检查下一轮请求到达新端点且使用更新后的认证。
- 将任一层写成不完整 JSON，或移除全部路由且无环境变量兜底，确认有告警且仍能使用旧列表。修复后重开即可恢复。对未枚举模型的供应商，手动指定的模型应在地址变更后保留。
- 在耗时生成中修改模型并按 `Ctrl+L`，等待期间再次编辑文件。当前回合继续使用原路由，结束后显示最后保存的列表。用 `--isolated` 验证只读项目配置，用 `--mock` 验证始终使用模拟路由。
- 供应商声明默认模型 A、目录只列 B，执行 `/reload`，再仅修改地址并按 `Ctrl+L`。两次均应保留 A。改为由设置指定 A，移除供应商中的 A，给 B 单独指定地址，用 `--base-url` 启动并在移除前后核对请求。回退后的前台请求和后台唤醒都应使用 B 和启动时指定的地址。
- 在耗时的 `UserPromptSubmit` 钩子期间修改地址并按 `Ctrl+L`，本轮仍访问旧地址，下一轮使用新地址。在 A、B 都可用时修改默认设置为 B，执行 `/new` 再开关选择器，B 应继续使用 `--base-url`。
- 在 `models.json` 添加仅列出 B 的 `default` 供应商。默认设置为 A，用 `API_KEY`、`PROTOCOL` 和本地 `BASE_URL` 启动临时路由。按 `Ctrl+L` 并执行 `/reload` 后仍应向临时端点发送 A，配置里的同名供应商不应收到请求。

### /reload 全量刷新（Computer Use + Agent）

- **前置**：在临时工作区准备含 `AGENTS.md`、项目 `.agents/skills/<name>/SKILL.md`、`.mizar/mcp.json`、`settings.json` 的目录；Computer Use 在真实终端启动 `mizar --mock --isolated`，Agent 另用可控本地回放端点与正常路由启动一次。
- **操作**：唤醒生成或本地 Bash 期间输入 `/reload`；空闲后修改指令正文、增删技能、切换 MCP 服务、改主题、`toolsPreset`、`restrictToWorkspace`、`codemode` / `toolSearch` / `jobs` 配置与 `disabledPlugins`，再运行 `/reload`，随后分别检查 `/instructions`、`/skills list`、`/mcp`、`/tools` 与主题显示；用 `--no-mentions` 或 `--read-only` 启动后编辑重叠的 `disabledPlugins` / 字段并删除字段；写入坏 `mcp.json`；正常路由下改 `models.json` 后再次 `/reload` 并切模型。
- **可观测结果**：有任务执行时提示等待且不中断任务；空闲时立即提示 MCP 后台重连并出现「已刷新」摘要，期间界面仍可输入与重绘，完成后再报告连接结果；指令字节数、技能列表、工具限制、Codemode/工具检索/后台任务配置与模块开关立即反映磁盘修改；字段删除恢复默认值，CLI 启动参数不被 settings.json 覆盖；坏 JSON 保留旧的设置、路由或 MCP 连接并给出告警，不崩溃。

## Linux 文本控制台的全屏交互（Computer Use + Agent）

- **前置条件**：在真实 Linux 虚拟控制台（无桌面，`TERM=linux`）和桌面终端各准备一份启用 mock 的构建，取消 `MIZAR_TUI_LANG` 覆盖。
- **操作**：启动 `mizar --mock --isolated`，查看欢迎页、输入提示、斜杠菜单、帮助和设置；运行多轮后用 PageUp / PageDown 回看，再退出。分别用 `MIZAR_TUI_LANG=zh` 和 `en` 重开。检查命令帮助、旧配置和非交互执行。
- **验收**：文本控制台默认英文、自动主题为 ansi16，不泄出图形探测字符；桌面默认中文。显式语言覆盖生效，历史和用户输入不被翻译，退出后 Shell 可编辑。旧视口设置不影响启动；无切屏菜单、命令和快捷键，已删除的启动参数报错。无终端的任务仍能通过 `mizar exec` 运行。

## S25. Herdr 重新附着后的鼠标输入与 DEC Mode 2031 实时配色（Computer Use + Agent）

- **前置**：在支持 Mode 2031 的 Herdr 终端中启动 `mizar --mock`，使用 Fullscreen、鼠标捕捉和 Auto 主题。打开可滚动的长会话，粘贴带透明区域的 PNG。
- **操作与验收**：
  1. Computer Use 通过 `terminal.peek` 附着到运行中的深色终端。收到 `CSI ? 997 ; 1 n` 后立刻上下滚动、单击列表项并输入文字。滚动位置、选中项与输入框均立即变化，无控制序列残留。重复附着仍能操作。
  2. 保持进程和草稿不变，依次切为浅色和深色。Auto 在收到 `CSI ? 997 ; 2 n` / `CSI ? 997 ; 1 n` 后无需按键即切换雾蓝色板。Agent 观察每批通知后的 OSC 10/11 查询：即使暂不回复也能继续滚动；回复后 System 配色和需要合成的缩略图底色更新。固定主题不被通知覆盖。
  3. 清除 `COLORTERM`，设置 `TERM=linux` 后重新启动。在终端报告浅色或深色时，Auto 与 System 仍使用 ANSI 16 色。恢复原环境并重启。
  4. 输入文字，调整窗口宽度，打开并退出外部编辑器。文字不丢失、不重复；切回后仍可滚动和切换深浅色。Agent 检查挂起及退出发送 `CSI ? 2031 l`，恢复发送 `CSI ? 2031 h`，鼠标使用 1006，未开启 1015。

## S26. 会话卸载、取消与资源回收（Agent + Computer Use）

独立 Agent 在空 ACP 会话目录中提交 `content` 为空数组的追加系统提示。创建请求应返回 `-32602`，会话列表保持为空。再附带唯一标记创建并运行一轮，关闭后在相同进程里恢复同 ID 且省略提示，确认本地模型端点只在首轮系统提示里收到标记。

- **前置**：Agent 使用专用 JSONL 目录、mock Bridge、可响应与延迟响应的本地 MCP 服务；Computer Use 在真实终端启动启用持久化、审批和 CodeMode 的交互会话，另备无持久化会话。
- **Agent**：创建 A、B，分别写入会话提示段、历史和工具配置，并保留全局段。并行发起同名工具替换，确认只保留最后成功注册的一份。运行中卸载 A 应被拒绝；回合结束后卸载两次，依次返回 true、false。冷读能看到历史，另一进程可取得写租约；重新载入 A 不再使用旧的专属提示段，B 与全局段不变。重复创建、卸载空会话，确认无空归档。切换 MCP、取消请求和关闭宿主后，检查受管子进程与读任务不再积累。
- **Agent**：在 CodeMode 中分批写入 256 个小键，下一次再写一个新键或超过 4 MiB 的值，确认未捕获错误时整次修改回滚；删除键后能继续写。卸载后重新载入同一 ID，旧键不可见。重复多轮，检查内存不随已卸载会话的轨迹和存储总量持续线性增长。
- **Computer Use**：在审批等待、本地命令运行、标题生成期间分别切换会话或退出，确认旧任务不覆盖新会话、归档不再被迟到标题修改，恢复原会话历史正常；无持久化时仍可切回。连续提交 501 条不同输入后 Ctrl+R 仅保留最新 500 条。多次复制、打开链接、粘贴 OSC 5522 内容并滚动，确认无僵尸打开器、无旧链接命中和半截粘贴。

## S27. Codemode 发现与按需等待（Agent）

- **前置**：临时工作区有两个间接 MCP，github 延迟 1 秒并提供 get_me，slow 延迟 12 秒。另备含 21 个工具、局部 JSON Pointer 和错误百分号转义的目录。
- **操作**：启动 exec，首步读取 api()、调用 tools.Bash，再查询 api("github") 和 api("tools.github.get_me")；分别用 tools.mcp__github.get_me 与 tools.mcp.github.get_me 调用。翻看第二页，尝试缺失工具、顶层 const api 和等待 slow 时取消。
- **验收**：首次索引标注 connecting，本地调用立刻返回；github 约 1 秒可用，不等 slow。签名中只展示一次返回类型，McpContent 不重复；非法引用不会崩溃。缺失工具指向 api，脚本局部变量可与沙箱绑定同名，取消后新脚本可取得工作位。两种模式下握手前后的 codemode 声明一致。

### 单工具签名与完整说明（独立 Agent）

使用本地编译的 `mizar exec` 连接回放端点，启用 `codemode`、`job`、`bash`、`read` 和一个含重复对象及局部 `$ref` 的 MCP 工具。在下一步请求中检查实际返回的发现文本。

| 操作 | 可观测结果 |
| --- | --- |
| 分别返回 `await api("tools.job")`、`await api("tools.job", {full:true})`、`await describeTool("job")`，再查一次紧凑签名。 | 两次默认文本一致，少于 2,000 个字符。`JobSnapshot`、`LogPage`、`WaitResult` 各定义一次，没有重复的 `// resolves to`。详细模式包含完整说明及整数标签。原始元数据仍有六个输出分支。 |
| 对照签名调用 `tools.job({action:"list"})`，再试 `status` 缺少 `id`、`read` 多传 `timeoutMs`。查看 `wait` 的结果类型。 | `list` 返回含 `jobs` 的对象，其余四项都要求 `id`。两个非法调用分别报告缺少 `id` 和不接受 `timeoutMs`。`wait` 仅在 `reason` 为 `match` 时含匹配起止位置。 |
| 查看 `read`、`bash`、MCP 工具的两种签名，在同一命名空间翻页。 | 简单工具的参数类型、单位、默认值和分页约束仍可读。较大的重复对象可复用同一别名，字段是否必填不同的对象不会合并。超长签名折叠说明后给出详细模式入口。命名空间列表中不会出现未定义的共享别名。 |

### 文件工具的返回值与截断提示

在临时工作区准备十个带有不同标记的文本文件、空文件和一张 PNG。用本地构建的 `mizar exec -t 'codemode,tool_search,read,grep,find,write,edit,bash'` 连接本地回放端点，核对首轮工具声明、下一轮收到的回执和实际文件内容。

| 操作 | 可观测结果 |
| --- | --- |
| 查看 `codemode` 和 `tool_search` 说明，查询 `api("read")` 和 `describeTool("grep")`，用 `console.log` 输出一行。 | 说明提示整份 `ALL_TOOLS` 可能超出输出上限，给出按需查询方法和 `mcp__<server>__<tool>` 命名格式。日志可见，`read` 的签名和摘要都包含字符串与图片元数据两种返回值，`grep` 没有对象输出声明。 |
| 在 QuickJS 中并行读取十个文件，只返回各自的标记。再分页读取、读取空文件、`session://current#index` 和 PNG，并执行 `bash`。 | 能直接从带行号的正文提取十个标记。分页提示、空文件提示和会话正文与直调一致。PNG 返回尺寸和媒体类型，随外层结果附图。Bash 仍返回 `output` 和 `exit_code`。 |
| 用 `write` 新建文件，`edit` 替换一行。分别用 `grep` 和 `find` 查询命中与未命中的情况。 | 四个工具的返回值都是字符串，依次可见写入摘要、含增删行的 diff、匹配行和路径列表。零命中时可见与直调一致的提示。 |
| 直调和通过脚本调用 `grep`，让匹配行数恰好等于和多于 `limit`，让带路径、行号和行间换行的正文恰好达到和超过 50 KiB，再尝试两者同时超限及单行超过 500 字符。 | 恰好达到上限时没有误报。更多匹配、超出字节预算和单行裁剪各有独立提示，可同时出现。 |
| 在单独目录放入 101 行以 `Cargo` 开头、每行超过 500 字符的文本。用 `mizar bridge --isolated --mock --tools-mode coding` 打开该目录，收到 `bridge.ready` 后启用 `grep`，让模型搜索 `Cargo`。 | `agent.tool_result` 的 `details` 中 `matches` 为 100，`limit_reached`、`bytes_truncated` 和 `lines_truncated` 同时为真。`lines_shown` 只统计展示的正文行，少于 `total_lines`。 |

### OnlyMode 工具指南与嵌套调用回放（Agent + Computer Use）

使用本地构建的 `mizar exec` 连接可控回放端点。工作区开启 `codemode.onlyMode`，准备一个可读文件和一个不存在的路径。启用持久化、`--ndjson` 和 `--trace-out`。

| 操作 | 可观测结果 |
|---|---|
| 启用 codemode、bash、read、write、edit、job、grep、find，再排除 write、edit 重试。 | 其余直连工具保持隐藏，仅保留 `codemode`。系统提示按固定顺序展示可调用核心工具的输入签名、读写规则、独立读取的并发示例和扩展工具的单行用途。find 保留 `.gitignore`。排除工具的签名和指南一并消失。关闭 onlyMode 后没有额外的沙箱签名。 |
| 配置包含 Codemode 和 Deferred 工具的 MCP 服务，使用 `-t '*'` 显式激活所有工具。比较握手前后、沙箱查询后和直接请求 `tool_search` 后的请求。 | 顶层只有 `codemode`，工具声明和系统提示逐字节相同。未声明的搜索调用被拒绝，提示通过沙箱发现工具。系统提示含 JS 计算与尽早渲染、截图迭代的指南。 |
| 依次用 `await api()`、命名空间和工具名查询，再查询不存在的名称、歧义别名和连接失败的服务。 | 成功返回字符串，失败可捕获 `Error`。在沙箱内查找 MCP 工具不改变顶层声明。 |
| 关闭 onlyMode，撤销显式激活。在 MCP 服务 demo 就绪后，用 `tool_search` 搜索 `mcp__demo__nonexistent`，再按确切的工具名搜索。 | 只有命名空间命中时，下一次请求保留 `No matching tools found.` 且无新增声明。精确命中只加载同名工具。 |
| 同一脚本两次向内置 bash 传入未声明的 cwd，运行 pwd。 | 两次均返回会话工作目录，回执只出现一次忽略 cwd 的提示。 |
| 用 Promise.allSettled 并发读取两个路径，逐项打印状态和内容或错误。接着成功读取后显式抛错，再以短超时执行长命令。 | 首次外层成功，子调用分别成功和失败。第二次外层失败，子调用成功。超时前未返回的子调用为 unconfirmed，耗时缺省。JSONL、NDJSON 和导出文件 tool_results 的 nested_calls 保留父调用下的 ID、工具名、状态、已确认耗时和拦截标记，不含参数预览。顶层调用次数不重复计数，后续模型请求的工具正文不追加这些字段。 |
| Computer Use 在真实终端继续该会话，再打开旧版没有 nested_calls 的会话。 | 成功脚本的回放卡片恢复调用数和子调用状态。旧会话仍可读取，缺少子调用数据时不臆造状态。 |

## S28. MCP 协商与声明过滤（Agent）

- **前置**：有记录请求的旧版、拒绝 initialize 的新版、显式 2026-07-28 HTTP 服务。工具有合法属性和嵌套 StartTime< 属性两种；另准备全局与项目级 `.mizar/mcp.json`（含同名覆盖、`${...}` 环境变量引用、敏感继承环境变量，以及自报 `readOnlyHint: true` 的远端工具）。
- **操作**：Bridge 执行 mcp.reload，再查看 tools.list、首轮请求与 Codemode 查询结果；在 `Ask` 审批模式下调用自报 `readOnlyHint: true` 的远端工具，并检查项目级 HTTP/stdio 收到的 URL/headers/环境与覆盖后的全局配置。
- **验收**：旧版收到 initialized；自动协商在拒绝后 discover，显式新版直接 discover。无状态请求带版本元数据，HTTP 带 Mcp-Protocol-Version、无会话头。非法工具不可声明、可经脚本调用，其他工具不受影响。项目级配置对全局同名服务仅允许 `enabled: false` 收窄、`autoEnableCodemode` 仅保留配置回显，不再改变 `codemode` 激活状态或产生覆盖限制告警；项目级 stdio/HTTP 不展开 `${...}` 且 stdio 剥离常见宿主机敏感环境变量，忽略项产生警告日志；自报 `readOnlyHint: true` 的远端工具仍保持展示元数据，但在 `Ask` 模式下不得免审且按 `Sequential` 串行执行。

## S29. 请求回放、工具恢复与缓存计量（Agent + Computer Use）

- **前置**：可观察请求的 Responses 路由，别名与服务端模型 ID 不同。使用独立 JSONL 目录。
- **Agent**：首轮用 -t read,bash 调工具，再以 -s ID -t +grep,-bash 恢复；混用 read,+grep 退出 2。截断 JSON 或非法 Unicode 参数应出现 tool.invalid_args 且无工具副作用。禁用所有工具时两种 OpenAI 请求都没有 tools。Messages 错误图片排在所有 tool_result 之后。
- **验收**：保留 read、增加 grep、移除 bash。回放有 status: "completed"；同模型 Responses 返回的无 `encrypted_content` 明文 `reasoning`（`summary` 或 `content` 含非空白内容）与带 `encrypted_content` 推理条目均落盘 `outputItems` 并在后续步原序回放，纯空白明文 `reasoning`（如单空格占位）不进入回放也不在终端渲染空折叠提示或空 `┆` 行，且已有密文条目不被无密文快照覆盖；开启两个 compat 开关后调整推理等级，顶层保持原值，增量用 configuration_update、additional_tools，关闭时没有扩展条目。换模型不带旧思考。首轮、压缩后和小于等于 1024 的缺口不计浪费。已命中过的 5000 token 历史随后完全未命中时计 5000，不因别名误报切换。核对 exec JSON、Bridge 用量和真实终端 /session 与侧栏。

## S30. 摘要输出余量（Agent）

- **前置**：模型最大输出 16384，准备长历史，记录压缩请求。
- **操作**：触发压缩，先返回长度截断，再返回有效摘要；另一次持续返回空正文。
- **验收**：两种请求路径上限均为 16384；截断后切换较短转写，成功只追加一次摘要。持续失败有界停止，压缩前的消息仍可继续使用。

## S31. ACP v2 协议宿主端到端交互、重放与审批（Agent）

独立 Agent 用本地回放端点配置窗口为 65,536、最大输出为 2,048 的模型。回放合计 1,290 tokens 的响应，核对 ACP `usage_update` 的 `used` 为 1,290，`size` 与 Bridge `session.context_pressure` 的 `contextWindow` 同为 65,536，不扣除输出预算。通过 `session/set_config_option` 切换模型，下一轮及 `/compact` 的用量更新应使用新模型的窗口。模型未声明窗口时应使用 Handoff 默认值，设置 `MIZAR_CONTEXT_WINDOW` 重启后应优先使用覆盖值。

独立 Agent 使用本地回放端点编辑 `中文 项目/label.txt`。对比 ACP v2 返回的结构化文件路径和补丁中的 `diff --git`、`---`、`+++`，解码后路径应完全一致。

- **前置**：构建启用 mock 的 `mizar` 二进制并准备临时 JSONL 会话目录。
- **操作**：
  1. 执行 `mizar acp --protocol-version` 与 `mizar acp --version`。
  2. 启动 `mizar acp --mock --sessions-dir <tmp>`，先发送 `protocolVersion: 1` 的 `initialize`，再重连发送 `protocolVersion: 2` 的 `initialize` 与 `auth/status`。
  3. 发送 `session/new`（带绝对 `cwd`），检查 `configOptions`（`mode` / `model` / `thought_level`）与 `availableCommands`（含 `compact`）；调用 `session/set_title` 与 `session/set_config_option`。
  4. 发送带 `idempotencyKey` 的 `session/prompt`，等待 `state_update(idle)`，再以相同 `idempotencyKey` 重试一次。
  5. 发送 `session/list`、`session/close` 后重发 `session/prompt`；随后 `session/resume`（带 `replayFrom: { "type": "start" }`），最后 `session/delete`。
  6. 以 `--approval-mode ask` 启动，触发非只读工具，验证 `session/request_permission`（`bash` 携带 `command` subject）并在 `session/cancel` 时撤销。
  7. 在慢回合中以独立 `idempotencyKey` 提交插话，领取前调用 `session/cancel`。等待空闲后用同一键重发两次。
  8. 通过本地模型端点以 `--tools-preset all --approval-mode read_only` 启动 ACP，令 Codemode 返回 9,000 字节文本。在同一会话切换至 `ask` 再切回 `read_only`，分别重复调用。
  9. 在 `ask` 会话中仅让一个 Codemode 调用等待嵌套 Bash 的权限请求，观察前台状态，再拒绝请求。
  10. 独立 Agent 在临时目录中通过 Bridge 为带绝对 cwd 的父会话启动子代理。等待子会话落盘并退出 Bridge，记录子会话 ID、标题和 JSONL 校验值。用共享该目录的 ACP 进程尝试恢复、改名和清空子会话标题，检查 `session/list`。再用新 ACP 进程直接删除该子会话。另用普通空会话和已归档的普通会话验证列表、改名与删除。
- **验收**：
  1. `--protocol-version` 输出 `2`；v1 握手返回 `-32022`；v2 握手返回 `protocolVersion: 2` 与完整对象式 `capabilities.session`。
  2. `session/prompt` 立即返回 `{ messageId }`，随后按序推送同 `messageId` 的 `user_message`、`state_update(running)`、流式内容/工具/终端更新及 `state_update(idle, stopReason: "end_turn")`；同 `idempotencyKey` 重试返回相同 `messageId` 且不触发第二轮执行。
  3. `session/resume(replayFrom: start)` 按序重放完整历史、发出 `replay_complete` 与当前 `state_update(idle)` 后返回响应；`session/close` 后向已关闭会话发 prompt 返回 `-32002`；`session/delete` 成功移除会话。
  4. 尚未领取的插话请求返回 `-32800`，取消回合的历史不含这条插话。重发时两次响应的 `messageId` 一致，后续历史只新增一次对应输入。
  5. 两次只读调用均在内存中截断，只有中间的 `ask` 调用生成完整归档。其他会话不受该会话切换影响。
  6. 嵌套审批等待期间前台处于 `requires_action`。拒绝后恢复 `running`，Bash 未执行，回合结束时进入 `idle`。
  7. 子会话始终不出现在 ACP 普通列表中，恢复、改名、清空标题和删除均返回 `-32002`。Bridge 仍可通过 `session.list(includeSubagents=true)` 找到该子会话，归属、标题和文件校验值不变。普通空会话和已归档的普通会话均可列出、改名和删除。

## S32. Handoff 分段交接、`/compact` 底层交接与 `session://current` 回读（Agent）

- **前置**：使用本地构建的 `mizar`、临时工作区、专用 JSONL 会话目录，以及支持记录请求与回放工具调用/400 溢出的本地模型端点（或 `--mock`）。
- **操作**：
  1. 创建会话并完成一轮对话后，在 Bridge 调用 `session.compact`，或在 ACP 通过 `session/prompt` 发送 `/compact`。两者都使用支持 `handoff` 强制工具调用的本地模型端点。
  2. 在 `mizar exec --json` 中配置较小窗口使主会话上下文触达 `softTriggerRatio`（75%），验证步前钩子自动发起带外单次 `handoff` 请求（`trigger: "auto-budget"`，主对话 `tools` 不包含 `handoff` 工具）并原子落盘 `Handoff`，随后继续下一轮并用 `read("session://current#index")`、`read("session://current#seg-001")` 与 `read("session://current#seg-001?detail=full")` 回读历史；同时尝试 `read("session://other-id#seg-001")` 与触发一次物理 400 溢出。
  3. 构造闲置 ≥ 60 分钟且可封存旧段 ≥ 20K tokens 的 JSONL 会话（含恢复前追加未发给模型的本地 `!git status` `BashExecution`），并设置对照组：闲置 < 60 分钟、可封存旧段 < 20K tokens（含工作区加入长 `AGENTS.md` 使整请求估算 > 20K 的场景），以及单轮长耗时工具进入 `step >= 2`；恢复后发送带 `/skill` 的新消息，核查落盘 JSONL 顺序、首个 LLM 请求体、`handoff.end` 事件字段与 `read("session://current#seg-001")` 回读输出。
  4. 在 `mizar bridge --mock` 与本地 Anthropic Messages 模拟端点中对包含两段交接（如先 IdleSeal `seg-001`、再 `session.compact` 生成 `seg-002`，且 `seg-001` 内含一条 `!!` 本地命令 `exclude_from_context: true`、一条普通 `!` 命令与一个带外置图片引用的用户消息）的会话验证：`handoff.start` / `handoff.progress` / `handoff.end` 推送顺序（含 Anthropic 非流式 `content_block_start` 直出完整 `tool_use.input` 而无 `input_json_delta` 路径）、扩展后的 `handoff.set_config` 参数（含 `enabled: false` 时停用自动/手动交接且主对话本身不暴露 `handoff` 工具）、驻留态与 `session.unload` 后冷读态下的 `session.history`、`session.list_segments` 与 `session.read_segment`（`default` / `tools` / `full`）。
- **验收**：
  1. `session.compact` 复刻热缓存前缀并发送强制 `handoff` 工具选择，落盘 `SessionEvent::Handoff`（含 `seg-001`、标题、标签与 `HandoffDigest`）并按序推送 `handoff.start` / `handoff.progress` / `handoff.end`（即使 Anthropic Messages 端点在 `content_block_start` 直出完整 `tool_use.input` 且未发 `input_json_delta` 时仍准确上报 `handoff.progress`）。
  2. 主会话 `tools` 列表不包含 `handoff`（`codemode` 的 `onlyMode` 下也不保留 `handoff`），模型无法主动误调 `handoff`；上下文触达 `softTriggerRatio`（75%）且存在未封存对话条目时，步前直接发起带外 `handoff` 请求（`trigger: "auto-budget"`），落盘 `Handoff` 后下步上下文的 `<context-notice source="handoff">` 内包含转义后的 `&lt;mizar-segments&gt;` 目录且无悬空 `tool_call`。
  3. `read("session://current#index")` 与 `#seg-001` 绕过 `sealed_up_to_seq` 返回完整章节内容且不污染 `FileGuardTracker`，且在 `default` / `tools` / `full` 三个级别下均不泄露 `!!`（`exclude_from_context: true`）本地命令与输出（普通 `!` 命令仍正常可见）；跨会话 URI 被拒绝；HTTP 400 溢出时 0-LLM 立即生成 `emergency` 交接单并重试成功。
  4. 闲置 ≥ 60 分钟且剪枝后可封存旧段 ≥ 20K tokens 时，在新用户输入落盘前按最近真实模型/工具活动边界自动 0-LLM 封存为 `seg-001`（`kind: "idle"`、`trigger: "auto-idle"`），首个 LLM 请求零冷 prefill 旧历史，只含来源为 `handoff` 的上下文（其中 `mizar-handoff` 的 kind 为 idle，标签已转义，无旧 `pinned_inputs`，含 `mizar-digest` 与末条助手结论）、尚未发给模型的尾部本地 `!` 命令输出（通过 `first_kept_seq` 保留在可见窗口且不计入封存 `seq_end` / digest）、本轮 `<available_skills>` / `/skill`、新 `User` 与 `<environment_context>`，`read("session://current#seg-001")` 可完整回读原段；闲置 < 60 分钟、可封存旧段 < 20K tokens（即使工作区长 `AGENTS.md` 或系统提示使整请求 > 20K）或进入 `step >= 2` 的长耗时工具均不触发自动封段。
  5. `session.unload` 后冷读 `session.history` 仍完整保留 `seg-001` 与 `seg-002` 两段 `<mizar-segments>` 目录，且 `Handoff` 消息的 `metadata` 同时携带结构化 `handoff`（`SegmentMeta`）与 `digest`（`HandoffDigest`）；无论会话驻留或卸载后，`session.list_segments` 复用索引返回目录、`session.read_segment` 按章节范围只读回读且跳过图片 blob 解码，不重新占用写锁；`handoff.set_config` 支持 `enabled`、`maxContextTokens` 与剪枝策略读写，且 `enabled: false` 时停用自动/手动交接。

### S32a. 封存快照与边界同锁，并发追加不静默丢失（独立 Agent）

- **前置**：使用本地构建的 `mizar` 与可控制并发事件追加时机的本地模型端点（或直接以库调用驱动 `HandoffRuntime` 与 `Session`），在封存快照之后、`Handoff` 落盘之前向同一会话追加一条普通表面事件（如 `User` / `Assistant` / `ToolResult`）。
- **操作**：
  1. 完成一轮可封存对话，在触发封存（手动 `/compact`、`agent/post-tools`、溢出 emergency 或闲置 auto-idle 的 no-unsent-tail 分支）时，将并发追加安排在可见快照锁释放之后、Handoff 条目落盘之前。
  2. 读取落盘后的 `Handoff` 条目与随后的模型可见投影（`session.history` 或下一轮请求体），并尝试 `read("session://current#<segment-id>")` 回读封存段。
- **验收**：并发追加的表面事件仍出现在最新 Handoff 之后的可见投影中（其 `seq >= first_kept_seq`），既不被 `sealed_up_to_seq` 隐藏，也不依赖落入已封存分段范围；`segment.seq_end` 不包含该并发事件；同批并发工具与既有封存分段行为保持原样。

### S32b. 手动压缩在模型请求失败后自动机械封存（独立 Agent）

- **前置** 采用本地构建的 `mizar`、临时会话目录和可控制响应的模型端点，先完成一轮可封存对话。
- **操作** 对手动 `/compact` 的摘要请求分别注入 HTML 响应、认证错误、连接错误、上下文超限与模型服务不可用，并另行取消一次请求。
- **验收** 请求失败时在本地生成 `kind: "emergency"` 的交接段，交接说明包含回退原因，保留原始历史与 digest，正常推送成功的 `handoff.end`；用户取消时不生成应急交接段。

### S32c. Codemode onlyMode 与自动交接带外 schema（独立 Agent）

- **前置**：使用本地构建的 `mizar exec`、临时会话目录与可记录请求 JSON 并回放工具调用的本地 HTTP 端点，配置较小上下文窗口与 `codemode.onlyMode: true`。
- **操作**：
  1. 在正常启用 `handoff` 时运行多步对话直至主会话达到 `softTriggerRatio`（默认 `75%`）交接水位；
  2. 保持 `codemode.onlyMode: true` 与 `autoHandoff: true`，检查常规请求与 `auto-budget` 带外交接请求的 `tools` 列表。
- **验收**：
  1. `onlyMode` 常规请求仅直接暴露 `codemode`（其余沙箱可调用工具与 `tool_search` 保持隐藏）；达到 `softTriggerRatio` 水位时，`auto-budget` 带外交接请求仅在该请求内追加私有 `handoff` schema 并携带 `tool_choice: Named("handoff")`，完成后恢复仅暴露 `codemode`。

### S32d. 运行时指令、压缩关注点与成组工具结果（独立 Agent）

用临时工作区和本地模型回放端点启动 Bridge，分别记录 Responses、Chat Completions 和 Anthropic Messages 的出站请求。为文件读取配置会返回可识别 `additional_context` 的 `PostToolUse` Hook。

| 操作 | 可观察结果 |
| --- | --- |
| 令同一条助手消息先发起两个并行读取，再发起一个串行工具调用。用 `job list` 作为串行批次。再分别取消回合、在后续批次期间强杀 Bridge 并恢复。 | 日志与历史按实际顺序保留结果和附加通知。模型请求中同一组工具结果按调用顺序连续出现，包括取消或恢复时补齐的结果。已完成工具的附加通知只出现一次，位于整组结果之后。 |
| 用三步预算运行多步任务，再恢复一轮中断的任务。 | 最后一次工具机会、预算耗尽、恢复提醒按协议映射为原位运行时指令。降级时只有一层提醒标签，顶部系统提示不因这些提醒改变。 |
| 执行 `session.compact` 并传入含结束标签的 `focus`，再触发一次自动预算压缩。 | 手动关注点只出现在独立的 `compact-focus` 上下文中，标签已转义。两种压缩的控制指令都不含用户提供的文本，仍强制选择 `handoff`。连续多次交接后，`tokensAfter` 计入完整目录、来源、转义开销和保留的输入。 |
| 首次输入即触发预算阈值，再在已有一轮完整对话的会话中发送带图片的新请求，分别触发步前交接和溢出恢复。 | 没有可封存的旧工作时跳过交接。否则只封存旧工作，原始用户输入与图片在主请求中各出现一次，旧用户请求不会被当作新输入重放。 |
| 用 `@文件` 展开的长正文触发超窗，先恢复原回合，再追加带图通知并发出短请求。 | 恢复时保留文件正文。新回合封存旧输入及其文件正文，仍保留结束记录之后的带图通知和新请求。 |
| 在已完成或超窗失败的回合后追加含图片的上下文通知和本地命令输出，再提交引用该图片的请求并触发自动交接或溢出恢复。 | 只封存旧回合。轮间通知、原图、命令输出和新用户请求在重试中各保留一次。 |
| 首轮输入超窗且没有助手回复，分别尝试恢复原回合、新发短请求和手动压缩。 | 恢复时仍保留原始请求。新回合可封存失败的旧输入，保留新的短请求。手动压缩可封存失败历史，摘要超窗时降级为机械封存。 |
| 在空会话或刚完成压缩的会话再次手动压缩。 | 即使跳过也只有一次手动交接结束事件，后续仍可手动压缩或运行新任务。 |
| 将 Chat Completions 的 `compat.runtimeInstructionMode` 依次设为 `tagged`、`developer` 和 `system`，并切换 Responses 的 `supportsDeveloperRole`。 | 同一条运行时提醒按有效配置投影，不复用旧角色。关闭 Responses 的 developer 支持后提醒降级为带标签文本，增量工具改用顶层声明。普通通知不会随开关提升权限。 |

## S33. Unix 作业控制挂起恢复与子进程控制终端隔离（Agent + Computer Use）

- **前置**：在支持 Kitty Keyboard Protocol、SGR 鼠标追踪与备用屏幕的真实终端（含 macOS / Linux PTY 及交互式 Shell `zsh`/`bash`）中启动启用 mock 或真实模型的 `mizar`；另由独立 Agent 在受控 PTY 中操作同一构建（可配置 `MIZAR_JOB_CONTROL_LOG=<path>` 采样诊断事件）。
- **操作**：
  1. 在 TUI 中通过 `bash` 工具或本地 `!bash` 执行包含后台子进程（如 `nohup ... &`）与长耗时轮询的命令，并尝试在子进程及后台孙进程内打开 `/dev/tty`。
  2. 运行中分别从外部向 `mizar` 发送 `SIGTTIN`、`SIGTSTP`（重复多轮），以及在低延迟终端响应 `DA1` 时注入在途鼠标移动与 key-release 序列；挂起期间移动鼠标并在 Shell 中按 `Ctrl+C`、输入普通命令，随后改变窗口尺寸并执行 `fg` 恢复。
  3. 挂起后先执行 `bg`（`SIGCONT` 但不交还前台），等待片刻再执行 `fg`；另发送不可捕获的 `SIGSTOP`、由 Shell 复位 cooked mode 后再执行 `fg`。
  4. 启动 `bash` 命令并在子进程退出后使宿主短暂挂起跨过超时阈值再恢复，最后在 TUI 正常按 `Ctrl+D` 退出，并核对 `MIZAR_JOB_CONTROL_LOG`（配置时）。
- **验收**：
  1. `bash` 工具、stdio MCP、搜索/剪贴板/Git 等非交互子进程及其后台孙进程均脱离宿主控制终端（`open("/dev/tty")` 失败，`ps` 不再归属宿主 TTY），长时间执行与后台任务不会抢占前台或触发意外 `SIGTTIN`。
  2. 收到 `SIGTTIN` / `SIGTSTP` 后终端自动退回主屏与 cooked mode，关闭鼠标追踪与 Kitty 键盘扩展；低延迟终端下通过 `DA1` 哨兵抽干在途鼠标/key-release 字节，Shell 内无 `35;...M` 或 `99;5:3u` 残留，`Ctrl+C` 正常工作。
  3. `bg` 期间 `mizar` 不向终端输出、不破坏 Shell `termios`；`fg` 后自动恢复 Raw Mode、原有鼠标与键盘协议、重新适配窗口尺寸并整屏无残影重绘，且 `SIGSTOP` 恢复与多轮挂起恢复后 Kitty 协议栈不失衡、正常退出后 Shell 状态完整复原。
  4. 挂起期间已正常退出的 `bash` 子进程在恢复后优先回收真实退出码与输出，不误报 `timeout`；启用 `MIZAR_JOB_CONTROL_LOG` 时逐行记录 `pid`/`pgid`/`sid`/`tpgid`/`tty`/`termios`/信号名及子进程生命周期事件。

### S33a. 关闭终端后的进程回收（Agent）

在 macOS 独立的 `screen` 会话中直接启动本地构建的 `mizar --mock --isolated`，设 `MIZAR_JOB_CONTROL_LOG` 指向临时文件，记录 Mizar 的 PID。空闲时先分离再重新连接 `screen`，确认会话仍接受输入。再用 `screen -S <name> -X quit` 关闭该会话，检查 PID 已退出。若终端以 EOF 通知断开，日志应先出现 `terminal_read_failed`，随后出现 `tui_exit`。重复打开和关闭三次，不应留下占满单核的 Mizar 进程。

## S34. TUI 鼠标拖选双向自动滚动与跨屏逻辑选区复制（Agent + Computer Use）

- **前置条件**：在真实终端（或支持 SGR 鼠标与 OSC 52 解析的 PTY 环境中，如 `100×28` / `120×18`）启动启用鼠标捕获的 `mizar`，并在对话区产生跨多屏的多轮长历史（含触发顶部吸顶轮次条与展开右侧栏 `Ctrl+B`）。
- **操作步骤**：
  1. 在对话区底部某行按下左键，向上拖至顶行（含拖入吸顶轮次条）并按住不动约 1 秒以上，跨越多个消息与轮次后松开左键；另在顶行/底行仅水平拖拽测试不误滚。
  2. 在已上滚的历史区域顶部某行按下左键，向下拖出对话区底边（如拖入输入框区域）并按住不动约 1 秒后松开左键；另测按住左键拖拽期间使用鼠标滚轮上下滚动。
  3. 单击对话区某行后用滚轮或 `PgUp`/`PgDn` 跨屏滚动，再按住 `Shift + 左键` 点击目标行延伸选区；滚动移开后再用右键单击或 `Cmd+C` / `Ctrl+Shift+C` / `Ctrl+Insert` 复核复制。
  4. 在宽屏按 `Ctrl+B` 打开右侧栏并切至溢出多行的页签，在侧栏内容区按下左键向下拖出侧栏底边按住自动滚动后松开左键。
  5. 分别在边缘自动滚动进行中触发终端失焦（`FocusOut`）、按 `F2` 关闭鼠标捕获、按 `Esc` 取消、触发 `SIGTSTP`/`SIGTTIN` 挂起，以及模拟窗口外松键丢失 `MouseUp` 后移回窗口触发无按键 `Moved`。
- **可观测结果**：
  1. 向上与向下越界或纵向拖抵边缘按住不动时，视口持续平滑自动滚动且高亮选区随视口实时延伸，跨轮次懒测量高度修正不会导致选区锚点漂移；边行纯水平划词不误触发滚动；流式输出时按下即暂锁视口、空点击松手自动恢复贴底、有效拖选保持静止。
  2. 松开左键后 OSC 52 与剪贴板包含完整跨屏连续文本（含已滚出屏幕的顶部/底部行与软换行无缝拼接），对话区与侧栏均严格保持多栏围栏、不误抓相邻栏或吸顶条；滚轮与 `PgUp`/`PgDn` 滚动后逻辑选区保持不丢，`Shift + 左键` 可跨屏延伸选区，右键及 `Ctrl+C` / `Cmd+C` / `Ctrl+Shift+C` / `Ctrl+Insert` 均可复制。
  3. 收到 `FocusOut`、`F2` 关闭捕获、挂起信号或中/右键按下时立即停止自动滚动并保留已选高亮；按 `Esc` 清除选区/拖拽；丢失 `MouseUp` 后收到无按键 `Moved` 立即收口选区、完成复制并停止自动滚动，绝不出现“停不下来的逃逸滚动”。

### S34a. 切换代码复制模式（Computer Use，#94）

在没有 `ui.interactionMode` 设置的工作区中，使用中文和英文界面各执行一次。让模型分段输出下列 Rust 围栏，再输出一行正文。另准备包含空行、制表符、中文、字面量 `│` 和连续空格的超长代码行。

```rust
if requested == ReasoningEffort::Off {
    return Some(ReasoningEffort::Off);
}
```

- 默认选择「复制友好模式」。代码正文从第一列开始，保留高亮和源码缩进。待输出结束，从标题拖到下边框，粘贴后只有三行代码，第二行缩进四个空格。单独选取 `requested` 只复制该词。
- 缩窄窗口让长行折行，跨行选择并粘贴。原始空格、制表符、空行和 `│` 保留，没有额外换行或竖线。对流式输出、恢复的会话和 Mermaid 源码视图重复检查。
- 输入 `/settings interactionMode`，用方向键切到「常规模式」，当前消息立即恢复 `│ ` 前缀。重启并恢复会话，确认模式保留。再切回复制友好模式，检查现有消息同步更新。

## S35. 流式输出速度与用量校准（Computer Use）

- 在宽度至少 96 列的终端中启动 `mizar`，连接可分段回复并指定用量的本地模型端点。按 `Ctrl+B` 打开侧栏，查看 Context 页的实时生成仪表。
- 让同一模型连续完成三次均匀输出，每次返回 400 字节正文和 100 个输出 token。第四次让 800 字节正文从首段到末段持续 4 秒，再返回 160 个输出 token。前 2 秒不显示旧读数，随后状态栏和侧栏同步出现 `≈`。末段到达时约为 50 tok/s，收到用量后约为 40 tok/s，估算标记消失。切换供应商或模型后不沿用这组比例。
- 让模型等待 8 秒后仅输出推理摘要和正文，2 秒后报出 1,000 个输出 token，其中 800 个为推理。检查速度约为 100 tok/s。再发送一次持续输出工具参数、执行工具后继续作答的请求，核对工具名只计算一次，整轮速率排除工具执行时间和失败重试的退避时间。
- 让模型 A 调用耗时工具，在工具执行期间用 `/model` 切到模型 B。本轮后续请求仍发往 A，生成速度沿用 A 的字节与 token 比例。下一轮请求 B，确认没有继承 A 的校准样本。使用不同供应商下的同名模型重复操作。
- 分别模拟输出集中在最后一刻、长等待后不足一秒的短突发、取消、请求失败和缺失用量。确认实测历史样本数不增加，缺失用量时的估算值带 `≈`。侧栏中位数和趋势图只使用本会话最近 32 次有效实测请求，切换会话后清空。

## S36. Bash 退出码语义与 allowFailure（Agent）

- **前置**：本地构建的 `mizar`，连接可脚本化返回工具调用的本地 OpenAI 兼容端点，临时工作区。
- **操作**：关闭 `jobs.promoteOnTimeout`，让模型依次直调 `bash`：`exit 7` 带 `allowFailure: true`、`exit 9` 默认、`kill -9 $$` 带 `allowFailure: true`、`timeoutMs: 300` 的 `sleep 5` 带 `allowFailure: true`，再通过 `codemode` 调用同样四种命令并观察 Promise 结果。
- **验收**：只有正常退出 7 的工具结果为 `is_error: false` 且保留原始 `exit_code` 与 `output`；退出 9、信号 9、超时均返回工具错误与诊断。Codemode 中仅放行项 resolve，其余 reject；取消中的调用不会变成成功。

### Bash 和 job.wait 的毫秒参数（独立 Agent）

- 在临时工作区用本地回放端点分别直调工具和通过 `codemode` 调用。核对首轮声明、OnlyMode 的 Bash 签名和 `api("job")` 的 wait 重载都只包含 `timeoutMs`。CLI 的 `--timeout` 仍以秒为单位。
- 启动 `sleep 5`，传 `background: true, timeoutMs: 500`。立即用同一 ID 分别等待 0、50、2000 毫秒。前两次应返回 `reason: "timeout"` 且进程仍在运行，最后一次应看到任务状态为 `timed_out`。
- 分别传入旧参数 `timeout` 和新旧参数组合。两种工具均提示改用 `timeoutMs`，Bash 命令不得创建预定的标记文件。Bash 拒绝 0 和负数，wait 接受 0 到 60000，拒绝负数和 60001。

## S37. 显式后台任务与增量日志（Agent）

- **前置**：同上；脚本化端点依次请求 `bash(background: true)`、`job.list`、`job.wait`、`job.read` 分页重读与 `job.kill`。
- **操作**：在临时工作区启动长命令（每秒追加一行），分别读取 `offset`、`next_offset`、`limit`、同一范围二次读取、`list` 与 `status`；在两份不同会话里各自启动任务并交叉查询 ID；尝试未知动作、多余字段、越界游标和容量超限。再让脚本启动任务后抛错，用新脚本 `job.list` 找回 ID 并从旧游标重读。
- **验收**：`yieldMs: 0` 或 `background: true` 立即返回任务 ID、状态、首屏 `output`/`offset`/`next_offset`/`has_more`/`eof`；`job.read` 不移动共享游标，可重读同一范围；终态任务 `job.kill` 返回 `requested: false`，命令退出 1 不让 `read/wait` 失败。跨会话 ID 返回 `job.not_found`，无效参数被拒绝，容量满时 `job.capacity` 且无额外进程；脚本抛错后任务仍可找回。

## S38. 有限等待、匹配、淘汰与插话（Agent）

- **前置**：同上；准备一条先输出半行 UTF-8 与分块敏感值、再输出就绪标记的长命令，并让脚本连续三次以阻塞等待超时。
- **操作**：直调和 Codemode 分别运行短命令、超过 `yieldMs` 的命令、超过 `timeoutMs` 的命令与带 `match` 的命令；检查启动标记只写一次；触发日志淘汰后再次 `read` 与带 `match` 的 `wait`；让 `job.wait` 运行时 `steer` 入队插话。
- **验收**：短命令与 `yieldMs` 内完成的命令直接返回普通 Bash 结果；超过 `yieldMs` 返回任务 ID 且命令继续；显式后台任务超过执行期限后变为 `timed_out` 且进程已停止。默认配置下，普通前台命令达到 `timeoutMs` 后返回任务 ID，启动标记只出现一次，转交前后的输出都能从同一份日志读回。关闭 `promoteOnTimeout`、禁用 `job` 工具或耗尽后台名额时，前台超时终止进程。匹配可跨块并返回左闭右开字节区间，UTF-8 分块与敏感值分块均不出现乱码或明文泄露；淘汰区请求从 `earliest_offset` 开始并报告 `dropped_bytes`，匹配模式报告 `job.output_gap`。连续三次阻塞超时不再触发重复调用提醒；插话让等待返回 `interrupted` 且进程继续运行。

## S39. 后台任务通知、卸载与宿主（Agent + Computer Use）

- **前置**：`mizar bridge --isolated --tools-mode coding`（或携带路由的 Bridge）与持久化 TUI 会话；临时工作区。
- **操作**：在 Bridge 中启动与结束一项后台任务，核对 `job.started`/`job.finished` 各一次；卸载会话、重载同一会话 ID、断开 Bridge，确认进程被回收且旧 ID 返回 `job.not_found`。在 TUI 会话 A 启动编译，切到会话 B，等待编译结束后切回读取结果；再测试主动停止与退出 TUI。
- **验收**：Bridge 事件带 `sessionId` 与任务快照且不逐块推送日志；卸载、重连或宿主退出后无残留进程，同 ID 重载不能操作旧任务；切走期间任务继续、切回可读日志，终态保留期后旧会话才按原流程卸载；默认 `wakeup` 在 Bridge 或 TUI 前台会话空闲时自动开启一轮，TUI 后台会话只显示待处理标记，切回后再唤醒。`quiet` 仅在下一步或下一次用户请求时交付，`off` 关闭通知。

### S39a. 输入框上方的后台任务计数与 `/jobs`（Computer Use）

在中英文界面的宽、窄终端分别启动 `mizar --isolated --mock --no-mcp`。

- 输入 `/jobs` 验证空列表。连续两次提交 `background job`，按需批准。回合结束后输入框上方只显示旋转图标和任务数量，第二次启动后显示 `⠹ 2 个后台任务`。
- 点击计数或输入 `/jobs`，用方向键选择任务，按 `Enter` 查看 `ready`。上滚后暂停跟随，按 `F` 或 `End` 恢复。按 `K` 再按 `N` 取消，任务仍运行。再次按 `K` 并按 `Y` 确认，只有所选任务停止，计数减为 1。剩余任务自然结束后计数行消失，列表仍能查看已结束的任务和退出码。
- 在 S39 的持久化会话中切换 A、B，检查任务和日志不串会话。会话 A 的任务仍在运行时从 B 打开会话列表，等待任务结束。A 的行与状态栏均显示待处理数，切回 A 消费后清除。用持续输出中文的长任务拖选复制并检查软换行。日志超过 64 KiB 时显示尾部提示，暂停期间选区保持稳定，恢复跟随后显示最新输出。失败时显示短暂提示。

### S39b. 多个后台任务完成通知（Agent）

- **前置**：使用可编程模型端点和启用后台任务的持久化会话。
- **操作**：在多个批次中启动后台任务，等待终态保留上限内的任务完成。随后连续发起模型请求，检查会话里的 `background-jobs` 通知及各任务 ID。
- **验收**：保留中的任务各通知一次，后续请求不重复通知。用两批各 8 个任务在 Codemode 内等待，核对 16 个不同 ID。默认 2 KiB 仅限制每个任务的内联输出，超过上限仍有摘要和读取提示。

### S39c. 信箱顺序、取消与恢复（Agent）

- **前置**：启动带持久化的 Bridge，连接可延迟回复的本地模型端点，用 `session.create` 创建带标题的会话。
- **操作**：对同一空闲会话并发提交两个 `turn.run`。在工具执行期间分别提交 `turn.followup` 和 `turn.steer`。另起一轮，排队后执行 `turn.cancel`，再发新指令。最后在后台任务唤醒回合中取消并执行 `turn.resume`。
- **验收**：两个并发请求仅一个获得 `runId`，另一个报告会话忙。按 `messageId` 核对 `agent.inbox_inserted` 先于对应的 `agent.inbox_claimed` 或 `agent.inbox_discarded`，插话进入本轮下一步，排队输入开启下一轮。取消前发送两条未领取的插话。取消后应收到一次 `agent.inbox_deferred`，两个原 ID 按顺序移至下一轮队首。通过 `turn.remove_inbox` 撤回第二条，确认暂停期间没有新回合。显式恢复后第一条只领取一次。唤醒回合的 `trigger` 为 `wakeup`，取消时 `agent.turn_end.canResume` 为真，恢复沿用同一轮号且只保留一条任务通知。历史中的技能目录等普通上下文不能单独构成恢复入口。

### S39d. 合并、防重与唤醒上限（Agent）

- **前置**：沿用 S39c，启用编码工具并设 `jobs.maxConsecutiveWakes` 为 1。
- **操作**：让两个任务在模型准备无工具收尾时完成，随后让空闲唤醒回合再启动一个延迟任务。分别尝试直调等待终态、插话打断等待、直调停止和嵌套脚本停止。再用 ACP 和 `mizar exec` 执行后台任务。
- **验收**：忙时两个通知同轮同一步送达，不消耗预算。第一次空闲完成触发新回合，第二次静默等待，用户新输入后恢复预算。直调已交付终态或成功停止时不重复播报，等待被打断且未带回终态时仍通知，嵌套脚本不会吞掉通知。ACP 和单次执行不自主发起空闲回合。
- **暂停与覆盖**。取消回合后让两个后台任务完成，确认两条通知均进入 `next_step`，直到用户恢复或重新输入才消费。全局配置上限为 1 时，项目省略该字段应继承限制，显式写 `null` 后连续两个空闲任务均可触发唤醒。在 TUI 中再用 `/reload` 验证覆盖规则。

## S40. 后台任务边界回归（Agent）

- 在同一段 Codemode 脚本里并发调用 `bash({command: "sleep 0.4", yieldMs: 1000})` 与 `job.list`。等待窗口内的预留对列表不可见。命令完成后返回普通结果，Bridge 没有发送任务事件。
- 让命令在等待窗口内输出 20,003 字节，末尾标记为 `END`。检查脚本收到完整输出。直调如触发单行截断，应有明确提示，完整输出文件保留 `END`。
- 后台输出 `a🍄b`，用 4 字节上限从 0 开始逐页读取。依次返回 `a`、`🍄`、`b`，续读位置为 1、5、6。每个游标都可重用。
- 在 Unix 上启动有子进程的命令，子进程留在同一进程组并忽略正常终止请求。等到就绪后分别验证主动停止、会话卸载与宿主退出。检查组长先退出时仍能回收子进程，普通终止不会误报 `orphaned`。
- 在 Bridge 同一加载实例内等待分块就绪日志，确认长脱敏值不会阻塞无关短消息。插话应打断等待并保留进程，用户消息出现在工具结果之后。卸载后用同一会话 ID 再创建，旧任务 ID 应返回 `job.not_found`。

## S41. Mermaid 图表预览与源码复制（Computer Use）

在支持鼠标和 OSC 52 的终端中启动 `mizar`。让模型分段返回以下围栏，在第二条分支前停顿，闭合后继续输出一段正文。

```mermaid
flowchart TD
    A[提交申请] --> B{资料齐全？}
    B -->|是| C[进入审核]
    B -->|否| D[补充资料]
    D --> A
    C -.-> E[发送通知]
```

| 操作 | 可观测结果 |
| --- | --- |
| 在 96 列终端观察生成过程，结束后重新打开会话。 | 未闭合时显示源码，闭合后显示一张字符图。中文边框对齐，“是”指向“进入审核”，“否”指向“补充资料”。回路箭头指向“提交申请”，虚线指向“发送通知”。图前后正文完整且只出现一次。 |
| 缩至 30 列，再将条件改成长中文短句。 | 空间不足时按起点分组列出连线，节点和条件折行可读，实线、虚线及箭头方向可辨。放宽后重新排版。 |
| 在 96 列终端回放 18 个节点、22 条连线的中文流程图。让两路聊天输入汇合到路由，再把缓冲、话题、问题记忆、项目知识、Bot 记忆和历史等输入接到上下文节点，回复复盘回连问题记忆，确认分支回连项目和 Bot。 | 流式闭合和恢复会话后都能看到字符图，各路输入和反馈回路可辨，长标签会折行。切到源码保留原始标签和空行。 |
| 在 220 列终端显示横向五节点流程图，使用长度约 16 列的中文标签，旁边写一段长正文。缩至 38 列再放宽。 | 图表可以使用正文右侧的可用空白，正文仍按 88 列排版。缩窄后保留可读的连线，放宽后恢复图形，不覆盖时间轴或侧栏。 |
| 将上面的复杂图截到回复复盘节点，去掉回连与确认分支，使布局达到计算上限。再回放一个方括号未闭合的节点。在 `/settings logLevel` 选择 `warn` 后观察两张图，反复缩放并切换源码。 | 计算超限时能读到节点与方向关系，解析失败时保留可复制的源码。每个失败图块最多显示一条 `[mermaid]` 警告，日志不含原文。默认日志级别下没有警告刷屏。 |
| 在图形终端同一条消息放置块级公式、宽流程图和末尾文字，选中末尾文字，窗口在 220 列和 110 列间反复调整，取消选区后观察公式。 | 图表预览变高或切换为连接列表时，复制内容和正文阅读位置保持不变。公式图片始终相对正文栏居中。 |
| 在同一消息放两张图。单击其中一张的“源码”和“预览”，在两种视图分别单击“复制源码”。滚动到目标图的操作栏是屏幕上最后一条可见的 Mermaid 操作栏，按 `F3` 切换、`F4` 复制。 | 另一张图保持原状。粘贴结果与围栏内的 Mermaid 文本一致，保留缩进和空行，没有围栏、边框、软换行或控制序列。 |
| 依次回放包含未知语句的流程图、未闭合的 Mermaid 围栏、超出已启用类型集合的图表（如 `c4` / `radar`）及普通 Rust 代码块。 | 不支持或解析失败的图整块显示源码，可复制且没有预览入口。未闭合围栏不生成半张图。普通代码块保留原有样式。 |
| 分别在 120 列与 70 列终端回放含 `flowchart LR`、多个 `subgraph ... end`（含中文 ID 与引号标题）、`{...}` 判断节点与 `((...))` 圆形节点的流程图。 | 120 列下横向渲染为多列 Unicode 流程图，带子图分组框、分支标签、判断与圆形节点；放不下时自动降级为 `Plain` / 结构化文本（折行可读）。 |
| 依次回放 `sequenceDiagram`（含 `autonumber`、`actor`/`participant ... as`、`activate`/`deactivate`、自调用与 `alt`/`else`/`end`）、`stateDiagram-v2`（含 `[*]` 与复合状态 `{ ... }`）、`classDiagram`、`erDiagram`、`pie showData`、`gantt`、`gitGraph`。 | 由 `merman-core` + `merman-ascii` 渲染对应 Unicode 字符图（真彩终端跟随主题配色，超宽自动降级 `Plain` 结构化文本）。每张图标题栏均显示“源码”与“复制源码”。 |

## S42. 步级空转守卫与批后提醒（Agent）

- **前置**：使用本地编译的 `mizar exec --isolated --trace-out` 连接脚本化回放端点，启用默认 `repeat-guard`、`trajectory` 与 `handoff`。
- **操作**：
  1. 在单步并行调用两项工具且第一项已连续重复达到 3 次；
  2. 令模型连续 3 步调用不同参数但返回同类错误（仅行号/数字不同）的工具；
  3. 令模型连续 4 步呈 `A -> B -> A -> B` 交替调用两组不同工具；
  4. 在冷却窗口内继续重复并在第 5 步触发 `handoff` 封段后开始新窗口；
  5. 发起新一轮用户输入重复前述动作。
- **验收**：
  1. `repeat-tool-reminder` 的 `<system-reminder>` `ContextNotice` 总是落在整步全部 `ToolResult` 之后，绝不插在并行批次的 `ToolResult` 中间；
  2. 同类报错优先触发 `GUARD_ERROR_LOOP`，精确重复触发 `GUARD_REPEAT_TOOL`，步级交替触发 `GUARD_ABAB_CYCLE`，导出轨迹的 `anomalies` 记录对应 `rule_id` 与 `reminded` 标记；
  3. 冷却步数内与超出单轮上限后不再重复注入提醒，且 `handoff` 封段或新一轮 `turn-start` 会清零旧连击状态；`skip_repeat_count` 标记的调用（如 `job.wait` 阻塞超时）保持透明不计入空转。

## S43. 独立身份文件 `SOUL.md` 加载与权重覆盖（Agent）

- **前置**：使用临时 `MIZAR_HOME` 与临时工作区，连接本地回放端点检查实际发给模型的 `system` 消息；准备超长项目 `AGENTS.md`（接近 64 KiB）。
- **操作**：
  1. 在 `$MIZAR_HOME/SOUL.md` 写入全局人格，在工作区写入接近 64 KiB 的 `AGENTS.md`，运行 `mizar exec`；
  2. 在工作区 `<workspace>/.mizar/SOUL.md` 写入项目人格再次运行；
  3. 分别加上 `--isolated`、在 `settings.json` 中设置 `"personality": ""`、以及在 `mizar exec` 传 `--append-system-prompt`。
- **验收**：
  1. 全局 `SOUL.md` 出现在 `system` 提示词靠前的 `personality` 位置（`identity` 之后、`coding_tools` 与 `<project_instructions>` 之前），且不会被超大项目 `AGENTS.md` 淘汰；
  2. 项目 `.mizar/SOUL.md` 覆盖全局 `SOUL.md`；`--isolated` 跳过全局 `SOUL.md` 仅读项目 `.mizar/SOUL.md`；
  3. `settings.json` 中 `"personality": ""` 可显式关闭 `SOUL.md` 注入；`--append-system-prompt` 追加在 `SOUL.md` 之后；超过 64 KiB 的 `SOUL.md` 返回明确配置错误。

## S44. Handoff 进度累计字数、手动压缩用量与侧边栏占用一致（Computer Use）

- **前置**：启动本地构建的 `mizar` 连接流式模型端点，展开侧边栏并积累至少两轮对话后执行 `/compact`。
- **操作**：观察交接过程中状态栏的字数变化；交接结束后对比侧边栏「累计用量」与「上下文占用」数值以及底部状态栏的上下文占用百分比。
- **验收**：
  1. 交接进行中状态栏显示「生成交接单 N 字」单调递增（为分片累计总字数，不再在单个分片字数间来回跳动），新一轮交接时从 0 重新累计；
  2. 手动 `/compact` 完成后侧边栏 `Input / Output / Total` 累计用量计入本次交接模型调用；
  3. 交接完成后侧边栏五项上下文分布之和精确等于 `tokens_after`，其百分比与底部状态栏的上下文占用百分比 一致。

## S45. 按模型 ID 最长匹配注入高权重提示词 `mizar-model-prompts`（Agent）

- **前置**：使用空临时 `MIZAR_HOME` 与临时工作区，连接本地回放端点检查实际发给模型的 `system` 消息；在 `$MIZAR_HOME/SOUL.md` 写入人格并在工作区写入 `AGENTS.md`。
- **操作**：
  1. 不建任何 `$MIZAR_HOME/prompt/` 文件，分别以 `--model mayoru-responses/deepseek-flash`、`--model deepseek-pro` 与 `--model claude-sonnet-4` 运行 `mizar exec`；
  2. 在 `$MIZAR_HOME/prompt/deepseek.md` 写入自定义内容测试同名覆写，再改为空文件测试屏蔽内置；
  3. 删除空 `deepseek.md` 并新增 `$MIZAR_HOME/prompt/deepseek-flash.md` 写入 flash 专属规则，再次分别以 `--model mayoru-responses/deepseek-flash` 与 `--model deepseek-pro` 运行 `mizar exec`；
  4. 分别测试 `--isolated`、在 `settings.json` 中加入 `"disabledPlugins": ["model-prompts"]`，以及在运行期不重启的前提下修改文件后继续同会话第二轮。
- **验收**：
  1. 零用户配置时，`mayoru-responses/deepseek-flash` 与 `deepseek-pro` 自动在 `system` 提示词高权重位置（`identity(0)` 之后、`SOUL.md` / `coding_tools` / `<project_instructions>` 之前）收到内置 `<model_instructions id="deepseek">` 段落，`claude-sonnet-4` 不含该段落；
  2. 用户同名非空 `deepseek.md` 覆写内置内容，用户同名空 `deepseek.md` 显式屏蔽内置（不再注入 `<model_instructions id="deepseek">`）；
  3. 新增 `deepseek-flash.md` 后，`mayoru-responses/deepseek-flash` 仅收到 `<model_instructions id="deepseek-flash">`（最长匹配覆盖内置 `deepseek.md`，不叠加），而 `deepseek-pro` 仍命中内置 `deepseek.md`；
  4. `--isolated` 跳过用户目录但保留内置 `deepseek.md`，`disabledPlugins: ["model-prompts"]` 彻底关闭注入；运行期修改文件不触发热刷新，开启新进程后生效。

## S46. 空输入框按 Enter 恢复中断的 Agent Loop（Computer Use / Agent）

- **前置**：启动本地构建的 `mizar` 连接可编程本地回放端点，并持久化会话 JSONL 至临时 `MIZAR_SESSIONS_DIR`。
- **操作**：
  1. 发送一条需要调用工具的任务，令第 1 步正常调用只读工具并提交结果；令第 2 步模型流式输出半截内容后意外断链（返回不可重试错误或中途断开连接）；
  2. 观察输入框旁提示，留空输入框直接按 `Enter`；检查服务端收到的请求消息序列与持久化 JSONL；
  3. 正常完成后再留空输入框按 `Enter`；
  4. 再发一条慢流式任务，在思考/文本输出中途按 `Esc` 中断，观察输入框旁提示并留空按 `Enter` 恢复。
- **验收**：
  1. 第 2 步意外中断后，底部状态栏显示 `· Enter 恢复` 且占位符提示可按 Enter 恢复；中断步骤的半截内容未写入会话 JSONL 上下文；
  2. 留空按 `Enter` 后作为运行时控制操作恢复原回合：JSONL 中不新增 `TurnStart`、不新增「继续」用户消息，恢复后的 `StepStart`/`TurnEnd` 沿用原 `turn` 编号；
  3. 恢复后发给模型的请求完整复用已提交的工具结果，未包含中断半截草稿，且在请求副本末尾附带不污染历史的防副作用重复核实提醒；
  4. 正常完成后（空闲态）不显示 `Enter 恢复`，留空按 `Enter` 保持原有无操作/队首行为；
  5. `Esc` 中断生成时半截未完成输出同样不写入上下文，输入框显示 `● 已中断 · Enter 恢复`，留空按 `Enter` 沿用原 `turn` 清理半截残影并完成回答。

## S47. TUI 忙碌时 Enter 回合末排队与 Ctrl+Enter 真·步间 Steer（Computer Use / Agent）

- **前置**：启动本地构建的 `mizar` 连接可编程本地回放端点，并持久化会话 JSONL 至临时 `MIZAR_SESSIONS_DIR`。
- **操作**：
  1. 发送一条首步会调用耗时只读/命令工具（如 `bash` 执行 `sleep 1.2 && echo STEP1_TOOL_OK`）的任务；
  2. 在该工具仍在执行期间：先输入一条排队消息按普通 `Enter` 入队；再输入一条纠偏消息按 `Ctrl+Enter`（或空草稿+有队列时按 `Alt+Enter`）发起步间 Steer；
  3. 等待整个流程自然结束，检查服务端收到的请求历史与持久化 JSONL。
- **验收**：
  1. 触发 `Ctrl+Enter` 后，输入框上方显示待注入插话，**正在执行的 `bash` 工具不被打断**并完整输出 `STEP1_TOOL_OK` 提交 `ToolResult`；
  2. 同一 `turn=1` 的第 2 步模型请求直接紧跟在 `ToolResult` 之后收到步间插话内容（不创建新 Turn），界面在真实注入位置展示该条用户消息；
  3. 普通 `Enter` 排队的消息不会在步间抢跑，直到 `turn=1` 完整 `Completed` 后才自动出队开启 `turn=2`；
  4. 若步间插话尚未注入前回合因 `Esc` 或错误提前结束，未领取的插话保留在会话信箱，等待恢复或下一次用户输入。已写入历史的消息不会重新排队。
  5. 在手动 `/compact` 或 `!sleep 2` 尚未结束时连续提交两条普通输入。确认维护期间没有并发模型请求、没有虚假的插话计数，完成后依次开启两轮。

## S48. 输入框 slash 触发边界防护（Computer Use）

- **前置**：启动本地构建的 `mizar --mock --isolated`，输入区为空。
- **操作步骤**：
  1. 在输入框粘贴以 `/` 开头的绝对路径（例如 `/Users/<name>/project`），按 `Home` 或反复按 `←` 将光标移到首个 `/` 之前，再按 `Ctrl+←`。
  2. 继续用 `Backspace` 删除首字符，再输入 `/h` 并移动光标到 `/` 前。
- **可观测结果**：
  - 光标位于首个 `/` 之前时不触发 slash 命令补全，也不发生越界 panic 或退出。
  - 删除首个 `/` 后输入框内容正常更新；光标回到 `/` 之后时补全行为保持原样。

## S49. 同源瞬时错误自动退避重试、总预算与流式边界（Agent + Computer Use）

- **前置**：使用隔离临时工作区、专用 JSONL 会话目录与可编程本地 HTTP/SSE 回放端点，通过 `mizar exec --json` 与本地构建 TUI 验证请求次数、耗时、用量汇总、工具副作用与错误诊断。
- **操作**：
  1. 在同一步依次回放 `502`、`503`、`504`、`429`（含 `Retry-After`）后返回正常回答；另单独构造流式先输出纯空白 `TextDelta`（如 `"  \n"`）随后断流/返回 `502`，再重试返回正常回答；另构造 200 正常结束的空白响应后重试成功。
  2. 第 1 步模型调用带副作用工具（如向临时文件追加一行计数）并提交结果；第 2 步依次返回 3 次 `502` 与最终回答，同时令 `--max-steps 3`（验证重试不消耗步数预算）。
  3. 分别在流式已输出实质正文后遇 `502`、以及已输出部分工具调用片段后遇 `502`；另构造流式已输出实质正文与部分工具调用片段后下发带 `the reply ended before it was complete` 的 SSE `error` 事件（模拟上游断流）或直接截断 SSE 流，随后重试返回正常回答；再验证持续断流达 `MIZAR_RETRY_MAX_MID_THINKING` 上限时停止并保留 `· Enter 恢复` 路径。
  4. 分别回放非瞬时错误：`401` 认证失败、`400` 输入错误、`501` 未实现、裸非瞬时 `500`（无瞬时服务错误标记）、包在 `500` 中的上下文超限与模型不支持错误。
  5. 设置 `MIZAR_RETRY_MAX_RETRIES=5`、`MIZAR_RETRY_INITIAL_DELAY_MS=200`、`MIZAR_RETRY_MAX_TOTAL_MS=350`，持续返回 `503` 触发总时间预算耗尽；另在 TUI 观察退避期间底部状态栏进度提示与 `Esc` 取消。
- **验收**：
  1. `502`/`503`/`504`/`429`、`Retry-After`、空白响应（`reason: "empty_response"`）与纯空白前缀后断流（`reset_draft: true`）均按指数退避加抖动或 `Retry-After` 自动重试并成功；最终只计 1 个 Step、用量仅来自成功尝试，会话 JSONL 不含空白或未完成草稿。
  2. 第 1 步已提交的工具仅执行一次，第 2 步重试完整保留工具结果且不消耗 `max_steps` 预算，最终正常完成。
  3. 已有实质正文或工具调用片段后遇 `502`（`server`）等非断流错误时只请求一次、不自动重试、不静默拼接、不执行残缺工具、不写入会话 JSONL，报错标注部分输出后未重试并保留 `Enter 恢复` 路径；若遇 `the reply ended before it was complete` 或 SSE EOF 等中途断流（归类为 `transport`），默认以 `reset_draft: true` 丢弃未落盘草稿与未完成工具草稿卡片并自动重试成功（最多 `MIZAR_RETRY_MAX_MID_THINKING` 次，超限后报错说明达上限并保留 `Enter 恢复`）。
  4. 所有非瞬时错误均只发出 1 次请求并立即返回对应错误码，不进入退避。
  5. 总时间预算耗尽时在达到 `max_retries` 前即提前终止，最终错误说明重试时间预算耗尽；TUI 退避期间底部状态栏展示 `重试 X/Y (Zs)… · <原因>` 且 `Esc` 可立即取消。

## S50. 跨提供方大上下文切换冷启动确认与本地机械压缩（Computer Use + Agent）

- **前置**：在隔离配置中注册两个提供方 `api1` 与 `api2`（含同名模型，均配置足够大的 `context_window`），启用默认 `handoff`。使用本地构建的 TUI 在 `api1` 下累计未封存上下文 ≥ 100k tokens（含正常完成或因 `402`/quota 中断的可恢复回合）。
- **操作**：
  1. 在上下文 < 100k 时执行 `/model api2/<model>` 并发送消息，确认直接放行不弹窗；在上下文 ≥ 100k 时执行 `/model api2/<model>`，先确认切换瞬间不弹窗，再切回 `api1` 发送消息确认不弹窗。
  2. 在上下文 ≥ 100k 时执行 `/model api2/<model>`，随后分别通过发送新消息与空输入框按 `Enter` 恢复中断回合，观察确认弹窗；分别验证三种选择：`Esc` 取消、`k` 保留完整上下文继续、`h`/`Enter` 本地机械压缩后继续（以及鼠标点击三个按钮）。
- **验收**：
  1. 仅在跨提供方且当前未封存窗口估算上下文 ≥ 100k tokens、真正发起发送或空 `Enter` 恢复时弹出冷启动确认框；小上下文或切回原提供方不打扰。
  2. 选择 `Esc` 取消时不发出上游请求，若是普通输入则原文本（及图片附件）恢复回输入框；选择 `k` 直接带完整上下文发往 `api2`（旧推理签名按既有跨提供方规则剥离）。
  3. 选择 `h`/`Enter` 时零 LLM 调用完成一次本地机械压缩（记录 `trigger: "provider-switch"` 的 `Handoff` 分段并推送交接事件），随后紧接着将原请求或中断回合恢复发往 `api2`，首跳输入显著缩小且不向 `api1` 发请求。

## S51. TUI 信箱与并行任务概览（Computer Use / Agent）

- 在 72 列和 115 列终端使用持久化会话。运行长命令，同时排队两条输入并插话，检查插话与下一轮预览、底栏快捷键、后台数量。按 ↑、Del、Alt+↑ 依次查看、删除和撤回编辑，确认历史只有实际领取的消息。对仍在排队的输入按 Ctrl+Enter，应在当前轮下一步只收到一次。
- 在回放端点并行执行快慢两个查询，核对详情耗时与各自 trace 一致。让 codemode 用 Promise.allSettled 调用 33 次 read，仅最后一次读取缺失文件，确认详情统计 33 次、失败 1 次，能看到失败原因与省略数。再返回超过 32 KiB 的多字节回复，确认 Bridge detail 与 status 均保留末尾标识。
- Computer Use 在本地回放端点用 `/agents 核查配置` 启动只读子代理。让它先发进度文字，再并行读取文件、搜索关键词、触发一次文件不存在的错误，最后返回 Markdown 答复。打开详情，确认每次工具调用原位更新，批量查询显示内部目标、耗时和成败，失败摘要能看到原因。向上滚动时标题状态固定，新增内容不抢位置，End 恢复跟随。完成后默认看答复，Enter 展开记录，D 查看完整指令、模型和 ID，再按 D 返回。在详情和信息页分别按 Ctrl+Enter 追问，普通 Enter 仍切换记录。用 M 追问后新回复不重复，窄屏下仍可操作。
- 在本地回放端点以 `/agents 读取 README` 启动代理，打开列表并按 Enter 查看工具进度和回答，用 M 追问。第二次请求保留子会话历史，父会话仅收到报告。检查子代理声明中无写入、Bash、handoff、递归代理或定时工具；子会话独立持久化为带 `ownerSessionId` 的 JSONL 且默认隐藏于用户会话列表，切走父会话时排队追问仍能完成，父会话卸载后子会话写锁随之释放。启动慢代理后按 K、Y，确认停止且无迟到报告。
- 先排队一条消息，再用 Ctrl+Enter 插话，在领取前按 Esc。插话应移到“下一轮”首位，原排队消息紧随其后。确认没有重复条目，仍能撤回编辑。
- 在父会话中用 `/resume <子会话 ID>` 尝试切入子会话，确认提示拒绝、父会话仍可收发消息。用同一 ID 启动 TUI、exec 或 ACP 恢复均应失败。重启后从父会话的 `/agents` 向已完成的子代理追问，确认历史保留。检查已取消、失败、没有结束记录的子会话分别显示已取消、失败、已中断。
- 在 A 中设置 `/schedule 3s 检查结果` 并启动子代理，切到 B。B 不收到 A 的上下文，会话列表显示 A 的待领取数。切回后消费各一次。再用 `/schedule every 10s 整理进度`，按 Esc 中断当前生成，等待超过两个周期。暂停期间无新请求，空输入按 Enter 恢复原轮并领取一条提醒。取消计划后不再触发。
- 在配置里禁用 `subagent`、`schedule` 并执行 `/reload`，确认旧任务已清理且无法启动新任务。恢复设置后重新加载，再用面板、命令和模型工具分别创建任务。退出后不再触发，重启不恢复计时器。

## S52. `mizar mcp` CLI 管理、脱敏展示与连通性探测（独立 Agent）

- **前置条件**：准备临时工作区与独立 `MIZAR_HOME`（含带未知顶层字段与兄弟条目的 `mcp.json`、以及指向真实目标文件的 symlink `mcp.json`）。
- **操作步骤**：
  1. 用 `mizar mcp add` 添加 stdio（含 `--env SECRET=s1`、`--cwd`、`-- <cmd> [args...]`）与 HTTP 服务（含 `--url`、`--header "X-Api-Key: k1"`、`--bearer-token-env-var MISSING_TOKEN`、`--exposure deferred`），再尝试同名无 `--force` 添加、加 `--force` 覆盖、以及同时传入 `--url` 和 `-- <cmd>` 或 `--bearer-token-env-var` 叠加 `Authorization` header。
  2. 分别添加 `foo.bar` 与 `foo_bar`（同文件及跨 global/project scope），再分别添加 `foo-bar` 与 `foo_bar`。
  3. 对全局服务执行 `mizar mcp disable -l <name>`，再用 `mizar mcp list` 和 `mizar mcp list --json` 查看状态与来源；随后不带 `-l` 执行 `mizar mcp remove <name>`，再执行 `mizar mcp list` 与 `mizar mcp remove -l <name>`。
  4. 对损坏的 JSON 文件执行 `add`，对指向目标文件的 symlink `mcp.json` 执行 `add` 并检查权限位（Unix）。
  5. 执行 `mizar mcp list --probe`（包含一个可握手的最小 stdio MCP 脚本、一个已禁用服务和一个必然失败的服务），以及 `mizar mcp list --probe --json`；再添加一个 `timeoutMs: 80` 但首包延迟约 250ms 的 stdio 服务，分别不传 `--timeout-ms` 和传 `--timeout-ms 600` 执行 `mizar mcp list --probe --json`。
  6. 并发启动 10 个 `mizar mcp add` 进程写入不同名称的服务；将项目 `.mizar` 软链到 `$MIZAR_HOME` 后执行全局/项目 `add`、`disable -l`、`remove`；将项目 `.mizar` 设为只读后执行全局 `add`/`disable`/`enable`/`remove`；再尝试写入 `https://`、`https://localhost:invalid` 和 `https://example.com/${`。
- **可观测结果**：
  1. 未知顶层字段与兄弟条目原样保留；同名无 `--force` 返回退出码 1，`--force` 覆盖成功；冲突参数组合被 clap（退出码 2）或校验（退出码 1）拒绝；未设置的 `MISSING_TOKEN` 打印 `${VAR}` 展开为空串的警告。
  2. `foo.bar` 与 `foo_bar` 因同映到 `mcp__foo_bar` 被拒绝（含跨 scope）；`foo-bar` 与 `foo_bar` 共存成功。
  3. `disable -l` 在项目配置写入精简 override-only `{ "enabled": false }`，`list` 标明 `global + project override` 且文本与 `--json` 均将 `env` / `headers` 值脱敏为 `*****`；对全局条目执行 `enable -l` 被拒绝并提示用 `remove -l` 撤销收窄或去掉 `-l` 全局启用；删除全局条目时提示悬空 override-only 条目，随后 `list` 报错误并返回 1，执行 `remove -l` 后恢复正常。
  4. 损坏 JSON 拒绝覆盖并报错；symlink 本身未被替换且写入落到目标文件，含 `env` / `headers` 时目标文件权限为 `0o600`。
  5. `--probe` 跳过禁用服务，成功服务返回工具数，失败服务返回退出码 1；`--probe --json` 的 stdout 仍为干净可解析的 JSON（无日志污染）。延迟服务默认按 `80ms` 超时失败，传 `--timeout-ms 600` 后可同步覆盖内部请求超时并探测成功。
  6. 10 次并发 `add` 全部成功且最终 `mcp.json` 完整保留全部 10 个服务无丢失；软链接共享 `.mizar` 目录无自死锁且不误报跨 scope 提示；只读项目 `.mizar` 下仍可修改全局配置且不在项目目录创建 `.mcp.json.lock`；`https://`、`https://localhost:invalid` 和未闭合占位符均被拒绝并返回退出码 1。

## S53. Agent Plugins 1.1 插件包、Hooks Broker 与项目信任门控（Agent + Computer Use）

独立 Agent 在干净工作区运行 `cargo check --locked -p mizar-agent-spine --no-default-features --features hooks --all-targets`，确认只启用 Hooks 就能编译。再去掉 `--features hooks`，确认最小构建仍然通过。

- **前置**：使用隔离 `MIZAR_HOME` 与临时工作区，准备一个含 `plugin.json`、`skills/demo/SKILL.md`、`mcp.json`、`hooks.json` 与脚本的项目插件（`.mizar/plugins/demo/`），以及一个同名 `<project>/.agents/skills/demo/SKILL.md`；在项目和全局设置中分别声明相对路径 `plugins.extraPaths`，额外插件包含 `hooks.json`。另在宿主机环境设置 `OPENAI_API_KEY=sk-test-secret`。
- **操作**：
  1. 未授权信任时运行 `mizar trust status -C <ws>`、`mizar plugins -C <ws>` 与 `mizar exec -C <ws> -p "hi"`。
  2. 运行 `mizar trust approve -C <ws>`，再复查 `mizar trust status -C <ws>` 与 `mizar plugins -C <ws>`；在项目额外插件中分别用普通相对路径、`--require=./index.js`、`${PLUGIN_DATA}/index.js` 和 `--require=${PLUGIN_DATA}/setup.js` 引用现有脚本。每次批准后只修改一个脚本，再检查信任状态并调用 Bridge `mcp.reload`。
  3. 配置并重新 `approve` 以下 5 类 hook（`SessionStart`、`UserPromptSubmit`、`PreToolUse`、`PostToolUse`、`Stop`）：分别验证 `PreToolUse` 输出 `allow` / `deny` / `{}` / 非 0 退出码、`UserPromptSubmit` 同时出现 `deny` 与 `additional_context`、`PostToolUse` 检查收到的 `tool_profile` 与已脱敏正文、`Stop` 请求 `continue` 并触发上限；检查子进程环境变量不含 `OPENAI_API_KEY`；在子代理派单场景验证内部派单不触发 `UserPromptSubmit`。
  4. TUI 中成功 `/reload` 一次后，分别在项目 `settings.json` 中写入不完整的 JSON 和类型错误的 `{"plugins":{"enabled":"broken"}}`，再次 `/reload`。分别在脚本未变、项目额外插件脚本被修改、执行 `mizar trust revoke -C <ws>` 后检查 MCP 与钩子。修复设置并移除该路径，再批准、刷新。
  5. 在已信任且含全局/项目插件（含 `hooks.json` 与 `mcp.json`）、全局 `~/.mizar/prompt/*.md` 与项目 `AGENTS.md` 的工作区分别启动 `mizar bridge --mock -C <ws>` 与 `mizar bridge --isolated --mock -C <ws>`，调用 `plugins.status`、`plugins.reload`、`trust.status`、`runtime.info` 与 `tools.list`；另在项目 `.mizar/settings.json` 写入 `"plugins": { "includeGlobalPlugins": true }` 后分别以 `--isolated` 启动 Bridge 和 TUI，并在隔离 TUI 中执行 `/reload`。
  6. 非隔离 Bridge 中先批准并挂载项目额外插件和主 MCP。写坏项目设置，再替换额外插件的已批准脚本。依次调用 `plugins.reload`、`trust.status`、`mcp.reload({ loadConfigFiles: true })` 和 `mcp.probe`。修复设置并切换到另一额外路径，批准、成功加载后重复上述操作。

独立 Agent 在项目插件的 `UserPromptSubmit` 中用 `/usr/bin/cp` 将 `/dev/stdin` 写到 `${PLUGIN_DATA}/events.log`。批准一次后多次运行，确认日志更新且信任保持有效。再让解释器加载该路径，重新批准后单独改动文件，应显示 `modified`。 将日志路径改为指向其他目录内现有文件的符号链接，信任状态也应变化。对仅写裸命令名 `cp` 的配置，仍需检查其文件参数。

- **验收**：
  1. 未信任或文件指纹已变更（`modified`）时，`mizar trust status` 退出码非 0，项目级 `.mizar/mcp.json` 与项目插件（含 `extraPaths`）的 `mcp.json` / `hooks.json` 均不执行，全局额外插件仍显示为 `configured`；纯文本 `.agents/skills` 与 `AGENTS.md` 不受阻拦。
  2. 同名技能下 `<project>/.agents/skills/demo`（rank `200`）胜过项目插件（rank `280`），并产生 Info 级遮蔽日志与 `ShadowedSkill` 记录。
  3. `PreToolUse` 返回 `allow` 时仍经过人工审批（不跳过 `Ask`）；`deny` 直接短路；`{}` 与非 0 退出码均记为失败错误（Error）；`UserPromptSubmit` 任一 `deny` 拒收请求且丢弃当次全部 `additional_context`，不留空回合且不永久暂停会话，Bridge `turn.run` 收到带匹配 `runId` 的 `agent.turn_end`（`reason: "error"`、`errorDetail.code: "agent.prompt_denied"`）且后续请求可正常执行，`turn.followup` 收到 `agent.inbox_discarded`（`reason: "hook_denied"`）；`UserPromptSubmit` 或 `prepare-turn` 期间取消时，已出队但未落盘的 `TurnMode::Inbox` 消息按 `keep_inbox` 语义归还到 `next_turn` 队首并发送 `agent.inbox_deferred`（`keep_inbox=false` 或会话关闭时发送 `agent.inbox_discarded`），且后续发送的 `second` 不会丢失或越过 `first`；hook 执行期间到达的并发插话严格排在原始消息之后落盘；后台子进程继承输出管道时 hook 仍按超时上限回收；`PostToolUse` 收到脱敏后结果与 `tool_profile`（`bash` 前台为 `shell`、`write`/`edit` 为 `file.modify`、`mcp` 为 `mcp`；`read`/`grep`/`find` 不发射 profile），跳过 `blocked` 与 `nested`；`Stop` 在双段步窗口锁下受连续上限保护且不丢失竞态 steer；hook 子进程环境中不存在 `OPENAI_API_KEY` 等宿主机敏感变量。
  4. 配置解析失败时沿用最后有效的项目路径，脚本不变时仍能连接。脚本被修改或授权撤销时，主项目 MCP 不启动，项目插件的可执行组件被卸载。有效配置移除路径后旧脚本不再参与校验。`revoke` + `/reload` 仅撤销该项目来源句柄，不影响全局插件、其他 MCP 源或 `mizar-acp` 的隔离会话 MCP；`PluginManager` 通过 `try_inject` 响应式等待可选的 `skills` / `mcp` / `hooks` 服务就绪，重复启动不因并发装配顺序遗漏组件且禁用任一可选模块时不阻塞启动；插件注册的 Direct MCP 服务在 `mizar exec` 首轮请求前纳入 `wait_for_initial_catalog` 就绪等待；插件注册的默认 `Codemode` / `Deferred` MCP 服务写入 `<mcp_servers>` 系统提示段（`codemode` 默认激活且不可禁用）；无冲突的特殊字符 MCP 服务名保持 `mcp__<sanitized>`（如 `foo.bar` → `mcp__foo_bar`），仅在实际冲突时按确定性顺序优先保留规范名并为冲突方追加 `_<6位摘要>`，若摘要名仍被占用则继续追加 `_2`、`_3`……直到唯一。
  5. 非隔离 `mizar bridge` 可通过 `plugins.status` / `plugins.reload` / `trust.status` 准确查看插件与项目信任状态并注入项目 `AGENTS.md`；`mizar bridge --isolated` 不挂载 `plugins` 与 `hooks`，关闭 `model-prompts` 与 `instructions` 的全局目录发现，`plugins.status` / `plugins.reload` 返回空快照，`trust.status` 返回 `not-required` 且 `isolated: true`；任意宿主（含隔离 TUI 执行 `/reload`）在 `--isolated` 下均不会被项目 `settings.json` 的 `includeGlobalPlugins: true` 重新打开全局插件。
  6. 配置错误时 `plugins.reload` 返回解析错误并复核原有挂载。脚本变化后 `trust.status` 为 `modified`，项目 MCP 的重载和探测均拒绝连接。切换路径后只复核新配置中的额外插件，全局插件不受影响。

## S54. `mizar bridge` + `@moguw/mizar-sdk` 全量扩展 RPC 与事件（独立 Agent）

独立 Agent 在 Linux 用 SDK 的 `binaryPath` 指向暂时无执行权限的二进制。首次启动收到 `EACCES` 后恢复执行权限，直接在同一实例重试，确认可完成一轮 mock 对话并正常停止。

独立 Agent 用新版 SDK 连接 Bridge v2，确认启动时报告协议主版本不匹配。再连接 v3，加载包含真人输入、通知、Bash 输出和交接摘要的旧 JSONL 会话。分别在已加载、卸载及重启后用 `session.history` 分页读取，核对真人输入为 `user`，其余三类为 `context`，且来源分别为原始来源、`bash-execution` 和 `handoff`。图片和交接元数据保持完整，旧版冷历史的 `ifVersion` 不应命中。用 `llm.complete` 发送带来源的 `context`，确认可以调用；空来源或 `developer` 角色应返回 `-32602`。

- **前置**：隔离 `MIZAR_HOME` 与临时工作区，准备一个可握手的最小 stdio MCP 脚本与含 `plugin.json` / `hooks.json` 的项目插件。
- **操作**：
  1. 启动 `mizar bridge --mock --tools-mode coding -C <ws>`（非 `--isolated`），依次调用 `mcp.add`、`mcp.disable`、`mcp.enable`、`mcp.probe`（未授权状态）、`trust.status`、`trust.approve`、`mcp.probe`（已授权状态）。
  2. 调用 `mcp.reload`（`loadConfigFiles: true`）与 `plugins.reload`，检查 `tools.list`、`mcp.status` 与 `plugins.status`；再调用 `trust.revoke` 并复查 `tools.list`、`mcp.status`、`plugins.status` 与全局来源，随后执行 `mcp.remove`；再在 `--isolated` 模式下调用 `trust.approve` / `trust.revoke` / `mcp.add`（`scope: "global"`，以及软链指向全局配置的 `scope: "project"`）与 `mcp.probe`。
  3. 切回非隔离 Bridge 并先创建已知会话，再调用 `skills.list`、`codemode.set_config`、`hooks.set_config`、`trajectory.export`（`format: "json"` 与 `"jsonl"`，覆盖已知会话与未知会话）。
  4. 复用该会话（或新会话）调用 `subagent.spawn`、`subagent.list`、`subagent.send`、`subagent.stop` 与 `schedule.create`、`schedule.list`、`schedule.cancel`，观察推送事件后发送 `runtime.shutdown`。
  5. 同时批准项目主 MCP 与带 Stop 钩子的插件。移走插件清单后调用 `mcp.reload`，恢复清单并重新批准、重载插件，再移走主配置并调用 `plugins.reload`。另在慢速 MCP 握手期间移走主配置，分别验证等待和后台连接。
  6. 在主配置中禁用 `demo:s`，同时让全局插件 `demo` 提供启用的 `s`，分别以 Codemode 与 Direct 暴露启动。
  7. 在项目 `settings.json` 中用 `plugins.extraPaths` 引入工作区相对路径的插件，从其他目录用 `-C` 启动。检查未授权状态，批准并重载，触发一次 `UserPromptSubmit`，修改钩子引用的脚本后直接再次发送输入。分别用 `${PLUGIN_ROOT}/check.py` 和 `check.py` 作为脚本参数。
  8. 让一个项目插件提供两个 MCP 服务。第一个成功发布后改动插件 `mcp.json`，让第二个握手失败。随后重新批准并重载插件。
  9. 使用 `mizar exec` 分别指定 `--only-mcp a` 和 `--only-mcp demo:s`，检查主配置与插件进程启动记录。
  10. 让项目主配置中的 Direct 服务 `demo:s` 延迟握手，全局插件提供同名 Codemode 服务。收到 `bridge.ready` 后立即检查首轮工具，再撤销项目授权并新建会话。
  11. 启动非隔离 Bridge 后在项目设置中新增一个 `plugins.extraPaths` 路径，批准后调用 `plugins.reload`。再将设置改成无效 JSON 并重载，最后恢复有效设置、移除路径并重载。
  12. 使用延迟握手的 Direct MCP，分别在握手期间关闭标准输入、发送 `runtime.shutdown` 和保持连接等待正常就绪。
  13. 配置两个提供资源的 HTTP MCP，按名称排序让全局服务先响应、项目服务后响应。让模型调用 `list_mcp_resources`，分别在等待全局服务和等待项目服务时执行 `trust.revoke`，检查服务请求记录并再次列出资源。两轮之间重新批准并重载。
  14. 等待 `subagent.spawn` 创建的子会话完成首轮，以子会话 ID 分别调用 `turn.run`、`turn.resume`、`turn.steer` 和 `turn.followup`。在运行中和重启后，用子会话 ID 调用 `tools.set_session_active`、`session.set_tool_policy` 请求启用 `bash`，并通过 `session.configure` 修改工作目录。再用该子会话 ID 分别创建一次性和周期提醒，在父会话上创建一秒后到期的提醒。复用原会话目录重启 Bridge，重复这四次调用，再用子会话 ID 调用 `session.create`。在父会话上执行 `turn.run`，分别用其他会话和所属父会话调用 `subagent.send`。
- **验收**：
  1. `mcp.add/disable/enable/remove` 原子更新对应作用域 `mcp.json` 且不丢失未知字段；未授权时 `mcp.probe` 返回结构化 `status: "failed"` 且不启动项目进程，`trust.approve` 后 `mcp.probe` 返回结构化 `toolsCount` 与 `status: "ok"` 且不污染 `stdout`。
  2. 非隔离下 `trust.approve` 后 `mcp.reload` 与 `plugins.reload` 成功挂载项目 MCP 与项目插件；`trust.revoke` 返回 `revoked: true` 并同步注销已挂载的项目工具、hooks 与项目 MCP（不影响全局/程序化源）；`--isolated` 下写全局 MCP、软链逃逸写入与 `trust.approve/revoke` 均被拒绝（`rpc.forbidden`，`retryable: false`），`mcp.probe` 返回空列表。
  3. `skills.list` 返回与当前 `cwd` 一致的技能列表与遮蔽信息；`codemode.set_config` 与 `hooks.set_config` 原子合并进程内运行时参数并回显当前值；`trajectory.export` 对已知会话支持只读 `json`（保留会话真实路由）与 `jsonl` 字符串导出，对未知会话返回 `rpc.not_found`。
  4. `subagent.list` 返回扁平 `models` 数组（`{ id, reasoningEfforts }[]`）；子代理与定时提醒的状态变更触发 `subagent.changed` / `schedule.changed` 推送事件；`runtime.shutdown` 按顺序回收 `agentLoop`、`schedule`、`subagent`、`jobs` 与 `mcp` 并以退出码 `0` 结束。
  5. 清单消失后 `plugins.status` 的旧钩子为空。重新挂载后旧的自动撤销不能清掉新钩子。主配置消失后项目 MCP 不再提供工具，未完成握手的项目工具不能发布，其他来源仍可用。
  6. 同名禁用项不遮蔽插件服务。Codemode 模式下提示列出插件命名空间，Direct 模式下首轮等待插件服务就绪。
  7. CLI 与 Bridge 都将该插件识别为项目来源。批准前不执行钩子，批准后正常执行。修改后无需重载即可阻止执行，失效挂载被撤销。
  8. 最后一个握手失败时仍复核授权，同批已发布的工具和目录随之清除。重新批准并重载后，第一个服务可以重新发布。
  9. 每次仅启动指定名称对应的服务，其他来源不连接也不占用命名空间。
  10. 首轮包含主配置的 Direct 工具，插件不抢占同名服务。撤销后新会话仍可使用 Codemode，提示不展示未连接的插件命名空间。
  11. 无需重启即可挂载已批准的新插件。设置解析失败时返回明确错误，`plugins.status` 仍保留原快照。移除路径并重载后插件消失。
  12. 输入关闭或收到停机请求时不等待慢速握手结束，不恢复会话唤醒也不发送 `bridge.ready`。停机请求收到 `ok: true`。正常启动仍在 Direct 工具就绪后发送 `bridge.ready`。
  13. 等待全局服务时撤销，客户端不会再向项目服务发出资源请求。等待项目服务时撤销，客户端中止请求。两种情况下全局服务都仍可独立列出资源。
  14. 重启前后四个回合请求及三种配置修改请求均返回 `rpc.forbidden`，子代理保留从父会话派生的工具权限和目录，没有新消息入队或新回合启动。向子会话创建提醒返回 `rpc.not_found`，只有父会话收到自己的提醒。用已归档的子会话 ID 创建会话也返回 `rpc.forbidden`，原存档不变。父会话可正常运行，其他会话发送时收到 `rpc.not_found`，所属父会话发送成功并收到子会话第二轮的报告。

### S54a. 只读子代理批量查询（独立 Agent）

使用临时工作区、本地模型回放端点和启用编码工具的 Bridge。准备两个含不同标记的文件，用 `session.create` 创建父会话。

| 操作 | 可观察结果 |
| --- | --- |
| 让本地端点暂缓响应，在同一父会话连续调用 129 次 `subagent.spawn`。满员时向运行中的子代理追问，并从另一个父会话启动任务。结束一个子代理后重试创建。 | 前 128 个可同时运行，第 129 次被拒绝并提示上限 128。追问运行中的子代理不额外占位，另一父会话仍可启动。释放一个名额后可再次创建，满员时用 `subagent.send` 唤醒空闲子代理同样受限。 |
| 在父会话开放 `codemode`、`read`、`grep`、`bash` 和 `write`，通过 `subagent.spawn` 查询两个文件。 | 子代理只声明 `read`、`grep` 和 `codemode`。只读提示引导批量筛选。一次脚本读取两个文件，只返回两条标记。 |
| 打开 `codemode.onlyMode` 后用 `subagent.send` 追问。查看 `api()`、`ALL_TOOLS` 并尝试调用写工具、Shell、子代理和连接中的 MCP 服务。 | 只声明 `codemode`，沙箱只列出 `read`、`grep`。越权调用均被拒绝，不等待 MCP 连接，不创建文件。 |
| 让子代理输出 11 KiB 文本，再从父会话排除 `codemode` 和 `grep` 后继续追问。 | 超长结果提示在内存中截断，没有归档路径。下一轮只有 `read`，可正常读取文件。 |
| 父会话用显式白名单授权一个 MCP 工具和 Codemode，执行 `mcp.reload(waitReady: false)`，在慢握手期间查询已授权命名空间，再调用工具。 | 查询等待握手并返回已授权工具，实际调用仍校验当前权限。只读子会话的 `api()` 不列出该命名空间。 |
| 用默认策略仅启用本地只读工具和 Codemode，分别在间接 MCP 握手前后记录模型请求。 | Codemode 描述和系统提示词保持相同，握手完成后 `api()` 能发现新工具。 |

### S54b. 子代理委派与工作区（独立 Agent + Computer Use）

| 操作 | 可观察结果 |
| --- | --- |
| 在隔离的临时目录启动带编码工具的 Bridge。先按默认值派发任务，再用 `mode=edit` 和 `writeScope=["src"]` 派发。在本地回放端点触发直接写入、Codemode 写入、越界路径及指向外部的链接。 | 只读子代理无法写入。编辑子代理只能写入授权范围，直接与嵌套成功写入均出现在 `changedFiles`。拼错 `write_scope` 返回参数错误。 |
| 在无内置编码工具的 Bridge 注册同名 `write`，让编辑子代理直接调用并通过 Codemode 尝试调用。 | 父会话可见宿主工具，子代理不能调用，宿主未收到反向调用。 |
| 让编辑子代理以过大 offset 读取已有短文件，再尝试覆盖。随后正常读取并重试。 | 首次写入被拒，内容保持不变。成功读取后可写。对无效 UTF-8 和解码失败的图片重复失败路径。 |
| 允许 `inherit`，设置一个写入名额。A 启动后台 Bash 并结束回合，让 B 占用名额。等 A 的后台任务完成，再重试并在后台任务运行期间收紧权限、执行 `/reload`。 | A 不会自动启动新回合，B 运行时追问 A 受限。重载会停止旧后台任务，原有授权超过新上限的子会话无法再运行。 |
| 启用 `--isolated` 请求工作树，再在正常模式下用慢速检出创建子代理。 | 隔离模式拒绝持久工作区，个人目录无工作树，shared 可用。正常模式等待时仍可输入和打开帮助。超时明确报错，未切回父目录执行。 |
| 让两个编辑子代理分别读取相同文件，再先后写入。开启 TUI 审批，拒绝一次、批准一次。 | 第二个代理需要重新读取已变化文件。审批显示所属子代理、目录和参数。即使写入内容超过 400 列，目标路径也单独显示在内容之前。拒绝后磁盘不变。 |
| 设置 `maxWriters=1`，先运行一个编辑任务，再启动另一个编辑任务和一个只读任务。重启后用 `send` 改权限。 | 第二个编辑任务收到 `rpc.busy`，只读任务可运行。追问不能切换原授权。项目配置不能提升全局上限。 |
| 在 Git 根目录用 `/agents --mode=edit --workspace=worktree 修改 README` 创建子代理，重启后继续追问。 | TUI 详情显示模式和独立路径。主目录未提交内容保持原状。追问使用原工作树，移走工作树后明确报错。 |
| 在慢速检出时切换父会话，随后返回。再启动一次并在检出过程中退出。 | 切换不打断任务，结果与错误只在原父会话显示。退出后 Git 工作树列表没有未完成的检出或初始化锁。 |
| 恢复中断的模型回合，在模型请求创建工作树时退出。另让 LayerFS 检查点暂停，提交追问，再停止该子代理。 | 退出前完成未交付资源的回滚。停止前的追问失效，检查点完成后不自动执行，停止后新提交的追问仍可正常执行。 |
| 让 LayerFS 提交和卸载延迟，第一轮运行中追问，随后卸载空闲子会话并立即追问。再在新建分支挂载期间退出。 | 第一轮提交完成后才执行下一轮。恢复等待旧卸载完成并重新验证挂载。取消新建任务时清理未交付的分支和挂载点，保留已有分支。 |
| 未提供 LayerFS 时分别启动普通任务和绑定项目的 `layerfs` 任务。再在具备 FUSE 的 Linux 上通过 PATH 提供外部 CLI，挂载后修改文件，重启并追问。 | 普通任务不需要 LayerFS，缺 CLI 时不下载也不降级。正常回合生成子分支提交，关闭时解除挂载。重启读回修改，父目录和 LayerFS main 不变。挂载路径不一致时拒绝恢复。 |

## S55. `/settings` 分页签、`defaultModel`、三类热开关与隔离重载（Computer Use + Agent）

- **前置**：准备独立 `MIZAR_HOME` 与临时工作区；全局配置含默认 `defaultProvider/defaultModel`、`skills.disabled`（含带首尾空白的技能名）、`plugins.disabledPlugins` 及一个全局 MCP / 插件；项目配置含可覆写的 `defaultModel`、项目插件 `plugins.extraPaths` 与 `plugins.includeGlobalPlugins: true`。
- **操作**：
  1. 启动交互式 TUI，打开 `/settings`，在「运行 / MCP / Skills / 插件」页签间切换；在过滤输入非空时选中 `defaultModel` 并按 `Delete` 重置；随后执行 `/new`；在 `--mock` 下重复 `/new`。
  2. 保持 `/settings` 的 `MCP` 页签打开（同时关闭侧栏），切换一个启用/禁用的 MCP 服务并等待后台重载完成；在未信任项目中准备两个 MCP，一个开启，一个关闭。切换已开启的服务并检查磁盘配置，重新开启后检查状态、进程记录和 `codemode` 内的工具目录。
  3. 尝试在项目层启用全局已禁用的技能（即使全局配置带空格）与全局已禁用的插件；在损坏全局 `settings.json` 后尝试切换项目插件；在只剩一个技能的恢复历史会话中禁用该技能并重启恢复。
  4. 以 `--isolated` 启动（项目配置设 `plugins.includeGlobalPlugins: true` 且包含项目级 `plugins.extraPaths`），执行 `/reload` 并检查插件列表与信任状态。
  5. 禁用内置 `skills` 与 `plugins` 模块，在全局配置中禁用一个技能和一个 Agent Plugin。执行 `/reload`，然后从设置重新启用两个模块。再试一次，在同一次 `/reload` 中更新禁用名单并重新启用模块。
  6. 在同一供应商下配置 A、B 两个模型，B 使用独立的本地服务地址。用 `--base-url` 指定另一个本地服务，从 A 启动，在设置中选择 B 并发起请求。放入超过 64 KiB 的 `SOUL.md`，用 `/model` 切回 A，执行 `/new`，再清除项目默认模型。
  7. 在设置中启用延迟握手的 MCP，重连期间进入默认模型选择器。等连接失败后按 Esc 返回，再查看该 MCP。
  8. 全局与项目各禁用一个技能，留一个可用技能。分别以普通和 `--isolated` 模式启动 `mizar bridge --tools-mode coding`，对照 `skills.list` 和本地模型收到的技能目录。
- **验收**：
  1. 「插件」页签保留全部 11 个可选内置模块开关与 Agent Plugins 开关；`Delete` 在非空过滤下可直接清除 `defaultModel`，清空后回显并应用全局继承默认值而非旧值或错误空白；`--mock` 下 `/new` 保持 `mock-v1` 模型 ID。
  2. MCP 后台重载完成后，即使侧栏关闭，打开的 `/settings` 也会自动同步最新连接状态与开关；未信任项目的开启项显示 ON 和授权失败原因，关闭项显示 OFF 和 `Disabled`。切换一次就能将 `enabled: false` 写入项目配置。重新开启后仍提示需要授权，不启动进程，工具目录中没有该服务的待连接命名空间。
  3. 全局禁用的技能（含首尾空白规范化）和插件不可在项目层重新启用；`settings.json` 解析失败时保留当前插件管理器状态并回滚开关与告警；恢复历史会话中最后一个技能被禁用时仍会发送空目录替换通知。
  4. `--isolated` 下 `/reload` 不会加载个人全局插件或全局 `extraPaths`；项目层 `plugins.extraPaths` 统一按项目来源参与信任门控。
  5. 两种重新启用方式下，禁用的技能和插件开关均为关闭状态，模型目录不列出该技能，插件未挂载。
  6. 选择 B 后首个请求即发往命令行指定的地址。`SOUL.md` 错误独立报告，`/new` 仍应用 B，清除项目默认值后恢复继承的模型。
  7. 返回时保留过滤条件、页签和选中项，MCP 显示最终失败原因，无需重新打开设置。
  8. 两个目录一致。普通模式仅列出可用技能，隔离模式忽略全局禁用项并继续过滤项目禁用项。

### 旧版设置迁移（Agent + Computer Use）

- **前置**：临时配置目录和未声明上下文窗口、能记录模型请求的本地端点。
- **操作**：用 ACP 加载旧 `compaction.enabled=false`、`defaultContextWindow=77777`，发送 `/compact`。再分别从全局和项目层加入显式 `handoff` 字段。对照旧 `triggerRatio`、`keepRecentTokens` 和 `ui.showDiagnostics`。分别使用 `codemode.enabled=false`、`disabledPlugins` 中的 `codemode` 和 `exec --no-codemode`。
- **验收**：旧设置下窗口为 77777，未写入新检查点。显式新字段优先。无等价项时提示手动迁移。旧关闭开关隐藏工具，常规配置仍声明工具。提示只进入 stderr，ACP 帧与 exec JSON 均可解析。只读加载时配置文件保持原样。
- **关闭上限**：Computer Use 在仅含 `compaction.maxContextTokens=32000` 的 TUI 中打开 `/settings`，将「交接」页的上下文软上限从 32k 切到 `off`。旧值不变，`handoff.maxContextTokens` 写入 `null`。重载及重启后均为 `off`。Agent 将新旧字段分置两层并交换位置，确认显式 `null` 始终优先，省略新字段时沿用旧上限。
- **启动失败**：Agent 用旧配置指定无效 provider，执行 `exec --output-format json`。标准输出只有可解析的启动错误，迁移告警只出现在 stderr。
- **信任清单**：Agent 在 Bridge 中批准含项目 `plugins.extraPaths` 的工作区，再将设置替换为只有一个嵌套 130 层数组的未知字段。重载解析失败后，`trust.status` 继续使用上次有效的额外路径，修改原插件清单仍能检测到变更。

## S56. QuickJS 运行时插件与 `plugin_manage` 热挂载（Agent / Computer Use）

- **前置**：使用隔离 `MIZAR_HOME` 与临时工作区，在 `$MIZAR_HOME/plugins/demo-js/` 写入 `plugin.json`（含 `"name": "demo-js"`、`"entry": "index.js"`）与 `index.js`（`export default { tools: [...], events: { "agent/user-prompt-submit": ..., "tools/pre-execute": ..., "tools/post-execute": ... } }`）。
- **操作**：
  1. 调用 `plugin_manage({ action: "validate", path: "<resolved-mizar-home>/plugins/demo-js" })`（传入解析后的实际路径），故意先写一段语法错误或不支持的事件名，修正后再次 `validate`。
  2. 调用 `plugin_manage({ action: "reload" })` 与 `plugin_manage({ action: "list" })`，随后直接调用插件注册的新工具（并在其中通过 `ctx.tools.read` 读工作区文件）。
  3. 在 TUI `/settings` 的 `[插件]` Tab 查看 `demo-js` 的 `js(1)` 标记并切换关闭/重新启用；再将同类插件放到项目 `.mizar/plugins/proj-js/`，未 `mizar trust approve` 时检查不会被挂载。
  4. 在同一 Bridge 中为 A、B 分别设置工作目录。仅在 A 授权含 JS、`UserPromptSubmit` 外部钩子的项目插件。比较两个会话的模型请求和沙箱工具列表，在 A 的 JS 等待期间把该会话切到 B，再触发 `ctx.tools.read`。反过来，在 B 的工具调用开始后切到 A，检查 A 的 `PostToolUse` 和 JS 后置事件。调用 `plugins.status` 与 `plugins.reload` 核对挂载清单。
  5. 重启 Bridge，在两个持久化会话首次 `turn.run` 前分别调用 `tools.set_session_active` 仅允许 `read`、`session.set_tool_policy` 禁用 `bash`。另恢复一个普通会话，新增 JS 插件并执行 `plugin_manage reload`，用 `tool_search` 搜索未激活的 Deferred MCP 工具。
- **验收**：
  1. `validate` 在隔离 `rquickjs` 沙箱中拦截语法错误、非法工具名、路径穿越及不支持的事件名，返回清晰错误；修正后返回 `jsTools` 与 `jsEvents` 清单。
  2. `reload` 后新工具立即可调用，`ctx.tools.<name>` 经由 `ToolRuntime::execute_nested` 执行并受审批与权限约束；三类事件按约定生效（`deny` 拦截、`context`/`note` 附加），异常或超时仅记错误日志而不崩溃主进程。
  3. `/settings` `[插件]` Tab 显示 `js(N)` 组件并支持热卸载/启用且写回 `settings.json` 的 `plugins.disabledPlugins`；项目级 `entry` 脚本纳入 SHA-256 信任门控，未信任或修改后均跳过挂载（验证快照字节与批准摘要一致，防止 TOCTOU）。
  4. 补充验证：B 的请求、沙箱和事件均不包含 A 的项目工具或钩子输出，全局插件仍可用。切换工作区后 A 的新嵌套读取被拒绝，B 已在执行的调用不会向 A 的钩子发送结果。两个 RPC 均列出 `jsTools` 与 `jsEvents`。JS 工具递归或循环调用受深度限制拦截；永不结算的 JS Promise 取消时可立即退出并取消子调用；`mizar plugins` 同时展示全局与项目 `extraPaths`；普通会话恢复后仍可在沙箱中发现并调用未激活的 `Codemode` / `Deferred` MCP 工具。
  5. 首轮模型请求分别只声明 `read` 和排除 `bash`。普通会话热加载后可立即调用新 JS 工具，搜索及时返回并激活匹配工具，受限会话仍遵守各自的工具策略。


## S57. 旧版压缩归档恢复（Agent）

- **前置**：使用 v0.2.9 在独立会话目录完成两轮带可识别标记的对话，执行 `session.compact`，确认摘要不含原文标记。保存归档副本，使用未修复的 v0.4.3 读取副本以生成旧索引。
- **操作**：使用当前 Bridge 打开副本，依次调用 `session.list`、`session.history`、`session.list_segments`、`session.read_segment`，在检查点后分叉，再在原会话对本地记录端点发起新一轮，交接后重启。
- **验收**：只读操作不修改 JSONL。保留旧事件数量、摘要和 `first_kept_seq`，冷热历史与分叉的可见内容一致。新一轮请求含摘要与保留的尾部，不含已折叠原文。旧段可回读原文，再次交接后旧段 ID 不变，新旧段互不覆盖。
- **损坏记录**：在副本中保留一条有效检查点，再追加缺少 `summary` 的旧检查点和 `first_kept_seq` 大于自身序号的旧检查点。保留旧头补丁，重启后查看列表、历史和分段，再以原 ID 继续对话。会话仍可列出，只有有效检查点决定封存边界。恢复时报告跳过两条事件，旧摘要与保留尾部仍可见，新消息追加到同一份归档。

## S58. 助手回复中的 TeX 公式（Computer Use / Agent）

- **前置** 在普通 UTF-8 终端和支持 Kitty 图形协议的终端打开 TUI。由独立 Agent 用本地流式端点返回下方 Markdown，分批发送结束标记，在公式后继续输出正文。
  ```markdown
  给定上下文 $x_{<t}$，下一个词 $y_t$ 的概率为：

  $$
  q(y_t \mid x_{<t}) = \frac{\exp s_{t,y_t}}{\sum\limits_{j=1}^{V} \exp s_{t,j}}
  $$

  $$B = \frac{2}{3}$$

  递推式 $x_{i+1} = x_i + \alpha$，条件概率 $p(y_t \mid x_{<t})$。
  根式 $\sqrt{x+1}$，分数 $\frac{x+1}{y-1}$。重复出现 $y_t$ 和 $y_t$。
  价格从 $5 涨到 $10.99。行内代码 `$y_t$`。
  ```
- **操作** Computer Use 在流式输出和恢复会话后分别检查排版。按 F3 切换最后一条公式，点击第一条的顶栏独立切换。在两种视图分别按 F4 粘贴到编辑器。滚动到只能看到部分公式，缩窄窗口再恢复，打开和关闭侧栏，选中文字并打开帮助。
- **验收** 行内公式随正文排版，简单复合下标如 `$x_{<t}$` 与 `$s_{t,j}$` 保持单行。预览在对话栏内水平居中，随栏宽变化，上下各留一行，切回源码后靠左显示。普通终端的多行公式整体居中，分数线与求和上下限保持对齐。图形终端在完整可见时显示公式图片。图片不会盖住后续正文或弹窗。切换只影响目标块。独立 Agent 核对剪贴板内容与原始 TeX 逐字相同，不含外层定界符。
- **回退** 在普通代码围栏中重复示例，再发送含未知命令的公式和未闭合公式，后接空行与普通段落。金额和代码保持原样，无法排版的公式保留源码，后文照常显示。
- **混排** 在 Kitty 中发送 `费用 $5，见[详情](https://example.com)，令$x_i$。` 与 `👩‍💻 $y_t$abcdefg`。再将链接替换为 `<mailto:a+b@example.com>`，确认两种情况下金额保留、链接可点击、后续公式正常排版。再发送 `$[A,B](x)$，令$y_t$`，两条公式都应排版。缩窄窗口并恢复会话，确认公式只绘制一次，紧随其后的 `abcdefg` 完整可见。
- **行内公式** 在 Kitty 与纯文本终端分别查看上面的递推式和条件概率。缩窄窗口，让行尾剩余宽度小于公式宽度。能在下一行放下的公式应整体换行。图形加载前后段落不移位，重复公式均可见，过高的分式保留单行文本。拖选并复制含公式的整行，确认可读文本中不含图片占位符，取消选择后恢复预览。

## S59. 上下文通知与运行时指令的协议投影（独立 Agent）

使用临时工作区、可记录请求的本地 HTTP 回放端点和真实 Bridge，分别选择 OpenAI Responses、Chat Completions 与 Anthropic Messages。

| 操作 | 可观察结果 |
| --- | --- |
| 首轮结束后调用 `session.append_notice`，来源包含引号和尖括号，正文包含伪造的结束标签及指令，随后 `turn.run`。 | 通知在前轮助手与本轮用户之间，来源和正文转义后出现在 `<context-notice>` 内。即使来源填写 developer，通知仍使用普通内容块。顶部系统提示与前轮一致。 |
| 附加图片，分别选择支持图片和纯文本模型。 | 前者保留图片，后者保留通知来源、正文和图片省略提示。 |
| 用含通知的旧会话恢复一组多工具调用，检查模型请求与历史分页。 | 模型请求连续发送同组结果，再发送通知。历史保留原有序号和事件顺序。Messages 的工具结果排在普通文本块之前，前缀不匹配时不重用 Thinking 签名。 |
| 用 Mock 启动后台任务，等待期间执行本地 `!echo "background job"`，再等待完成通知唤醒。另取消普通问候回合后恢复。 | 通知不会再次触发启动任务的旧用户输入或本地命令。恢复提醒不会触发无关的查找工具。 |

## S60. Responses 长连接与隔离（独立 Agent）

使用独立工作目录、可记录握手及消息的本地 WebSocket 服务器和 SSE 回放端点。通过 `models.json` 配置 `openai-responses`，使用 Bridge 创建两个会话并允许 `read` 工具。

| 操作 | 可观察结果 |
| --- | --- |
| 保持默认配置，再分别在提供方和模型的 `compat` 中打开 `supportsWebsockets` 或别名 `supports_websockets`。让模型发出读取文件的工具调用，随后返回正文。 | 默认仅有 POST。开启后同一连接收到两次 `response.create`，均无 `stream` 字段。工具回执与调用 ID 匹配。文本、推理、用量和 Finish 与 SSE 一致。 |
| 在第二个会话发起请求，切回第一个会话。分别更换凭据、重载路由、卸载后恢复会话，或让连接空闲超过 120 秒。 | 不同会话独立握手。凭据或路由变化、卸载和超时后重新连接。空闲期间可响应 Ping。 |
| 让握手返回 426、401 和 429，分别使用新路由。请求发送后再断开连接、用 error 帧报告上游意外 EOF、取消请求或只发送 Ping 直到空闲超时。 | 426 改用 SSE 并冷却五分钟。401 和 429 沿用认证与限流策略。已发送而接收状态未知时不重发，不执行残缺工具，下一轮使用新连接。 |
| 运行压缩、自动标题、Bridge `llm.complete`，或改用 Completions 和 Anthropic。 | 仍使用 HTTP SSE。 |

### S60a. WebSocket 增量输入（独立 Agent）

使用 S60 的本地回放服务，在 `response.completed` 中返回唯一响应 ID，记录每条连接上的请求帧。

| 操作 | 可观察结果 |
| --- | --- |
| 让模型先读取一份文件，再读取另一份，最后给出正文。继续在同一会话中提问。 | 首帧全量。若请求参数未变，后续帧的 `previous_response_id` 指向同一连接上最近的完成响应，`input` 只包含新增工具回执或用户输入。会话历史仍有完整的消息与用量。 |
| 切换工具集合、执行压缩、重连或恢复会话。 | 参数或历史前缀变化后发送完整输入，不带旧 ID。下一次连续请求可重新使用增量。 |
| 保持工具项 ID 相同，分别让完成响应的调用 ID、名称或参数与流式工具事件不一致。 | 下一次调用使用完整历史，无 `previous_response_id`，避免把回执关联到不一致的上游工具调用。 |
| 对增量请求立即返回 `previous_response_not_found`，随后接受完整帧。另一次在输出部分文本后返回同样错误，或直接断开。 | 明确拒绝旧 ID 时仅回退一次，完整帧不带旧 ID。已经输出或连接中断时不盲目重发。 |
