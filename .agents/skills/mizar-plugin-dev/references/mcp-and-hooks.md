# 插件包中的 Skills、MCP 与 Hooks

同一个插件包可同时包含 `index.js`、`skills/`、`mcp.json`、`hooks.json`，由 `PluginManager` 以可逆 Cordis 句柄统一挂载与卸载。

## `skills/`

- 遵循标准 `<name>/SKILL.md` 格式。
- 优先级（数值越小越优先）：
  - 项目 `.agents/skills`：`200` > 项目插件：`280`
  - 全局 `~/.agents/skills`：`500` > 全局插件：`520`
- 同名被用户 Skill 遮蔽时记入 `ShadowedSkill` 日志与快照。
- 插件来源的 Skill 由 `[插件]` Tab 整体控制启停，不在 `/settings` 的 `[Skills]` Tab 单独开关。

## `mcp.json`

- 使用标准 `mcpServers` 结构（支持 `stdio` 与 `http`）。
- 挂载到 `McpManager::register_source("plugin:<id>", entries)`，卸载/禁用时自动断开重连。
- 项目级插件的 `mcp.json` 受 `project-trust.json` 门控。
- 插件来源的 MCP server 由 `[插件]` Tab 整体控制启停，不在 `/settings` 的 `[MCP]` Tab 单独开关。

## `hooks.json`

- 跨进程隔离执行，非 shell 启动（`command` + `args` 分离，仅在 `args` 单次非递归展开 `${PLUGIN_ROOT}` / `${PLUGIN_DATA}`）。
- 最小环境变量白名单，不透传 `OPENAI_API_KEY` 等宿主机敏感变量；有硬超时与进程组 `killpg` 清理。
- `hooks.json` 支持 `SessionStart`、`UserPromptSubmit`、`PreToolUse`、`PostToolUse`、`Stop`。
- `index.js` 的 `events` 使用 `agent/user-prompt-submit`、`tools/pre-execute`、`tools/post-execute`。
- 适合需要调用外部语言/二进制工具的钩子；轻量逻辑优先用 `entry: "index.js"`。
