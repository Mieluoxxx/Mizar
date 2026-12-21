# 管理、调试与排错

## 内置 `plugin_manage` 工具

Agent 可直接调用以下动作：

- `list`：列出全部插件的状态（`id`、`origin`、`trust`、`enabled`、`skills_mounted`、`mcp_servers`、`hooks_events`、`js_tools`、`js_events`、`errors`）。
- `validate`：传 `path`（插件目录或 `plugin.json`）或 `id`，在隔离 `rquickjs` 沙箱干跑校验清单与 JS 导出（不挂载），返回 `jsTools` / `jsEvents` 或精确错误。
- `enable` / `disable`：传 `id`，更新 `settings.json` 的 `plugins.disabledPlugins` 并立即热重载。
- `reload`：重新扫描并热重载所有插件（新工具立即可调用）。

## CLI 与 TUI 入口

- 查看信任状态：`mizar trust status -C <workspace>`
- 授权项目插件：`mizar trust approve -C <workspace>`
- 撤销项目信任：`mizar trust revoke -C <workspace>`
- 查看插件状态：`mizar plugins -C <workspace>`
- TUI 开关：`/settings` → `[插件]` Tab（显示 `js(N)` / `skills` / `mcp` / `hooks` 与信任状态）
- 全量重载：`/reload`

## 常见报错排查

1. **`js skipped: project plugin ... is untrusted / modified`**
   - 执行 `mizar trust approve -C <workspace>`（修改过项目插件文件后需重新 approve）。
2. **`JS plugin must use export default { tools?: [...], events?: {...} }`**
   - 检查是否误用了 `module.exports`，改为 ES Module `export default { ... }`。
3. **`unsupported JS plugin event`**
   - JS 运行时插件仅支持 `agent/user-prompt-submit`、`tools/pre-execute`、`tools/post-execute`。需要 `SessionStart` / `Stop` 时改用 `hooks.json`。
4. **`plugin entry ... must be a relative path` / `escapes plugin root`**
   - 确保 `plugin.json` 的 `entry` 是插件目录内的相对路径，不含 `..` 且不指向目录外。
5. **`register JS tool ... failed`**
   - 与现有内置工具或其他插件工具重名；给工具加插件前缀（如 `my_plugin_xxx`）。
6. **`ctx.tools cannot be called during validation`**
   - `validate` 只做静态导入与导出检查，不要在模块顶层调用 `ctx.tools`，应写在 `run` 或 `events` 处理函数内部。
