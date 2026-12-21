---
name: mizar-plugin-dev
description: 开发、校验、调试或启停 Mizar 插件包（Agent Plugins 1.1 与 QuickJS 运行时插件）时使用。涵盖 plugin.json 清单、index.js 运行时扩展（tools 与 events）、skills/mcp/hooks 组件、项目级信任门控、plugin_manage 工具及 /settings [插件] 管理。
---

# Mizar 插件开发指南

本技能只描述 Mizar 当前真实支持的插件契约（不编造未实现 API）。加载本技能本身**不授予修改权限**：只有当用户明确要求创建、修改、启用、禁用或调试插件时，才写入插件文件或调用带副作用的 `plugin_manage` 操作。

## 查事实顺序

1. 运行态先调用只读 `plugin_manage({ action: "list" })` 查看已发现插件、组件、信任状态与错误。
2. 需要精确字段或边界时，按下方索引读取 `references/` 中对应文档。
3. 涉及 Mizar 源码层行为时，再查 `docs/plugins.md` 及 `crates/mizar-plugins/src/`。

## 标准开发闭环

1. 确定作用域：
   - 个人/全局插件：`~/.mizar/plugins/<id>/`（默认信任，改完即可热挂载）
   - 项目级插件：`<workspace>/.mizar/plugins/<id>/`（须经 `mizar trust approve -C <ws>` 授权；改文件后须重新 approve）
2. 写入 `plugin.json` 与对应组件（可参考 `templates/js-plugin/`，**先复制再改**）。
3. 先干跑校验：`plugin_manage({ action: "validate", path: "<plugin-dir>" })`，修复所有语法、工具名或事件名报错。
4. 热挂载：`plugin_manage({ action: "reload" })`（或 `enable` / `disable`），再调用 `plugin_manage({ action: "list" })` 确认无错误且 `js_tools` / `js_events` / `mcp_servers` / `hooks_events` 已挂载。
5. 实测一次新工具或事件，并告知用户可随时在 `/settings` 的 `[插件]` Tab 启停。

## 按需阅读

| 任务 | 参考文档 |
| :--- | :--- |
| 目录结构、`plugin.json` 字段、`componentFilters`、信任门控 | `references/plugin-manifest.md` |
| 编写 QuickJS 运行时插件（`entry: "index.js"`、`tools`、`events`、`ctx.tools`） | `references/js-runtime-api.md` |
| 在插件包内挂载 `skills/`、`mcp.json`、`hooks.json` | `references/mcp-and-hooks.md` |
| `plugin_manage`、`mizar trust` / `mizar plugins`、排错与回滚 | `references/workflow-and-debug.md` |
| 最小 JS 插件模板 | `templates/js-plugin/plugin.json`, `templates/js-plugin/index.js` |

## 安全边界

- 项目级可执行文件（`plugin.json`、`mcp.json`、`hooks.json`、hook 引用脚本、`entry` JS 脚本）统一受 SHA-256 信任门控，不得绕过。
- JS 插件内部调用 `ctx.tools.<name>(args)` 统一走 `ToolRuntime::execute_nested`，仍受审批与权限约束。
- 禁止读取或向外泄漏宿主机敏感环境变量与凭证原文。
