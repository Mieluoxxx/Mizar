# 插件包清单与发现规范

## 发现目录（按优先级）

1. 项目级：`<workspace>/.mizar/plugins/<id>/plugin.json`
2. 项目 `.mizar/settings.json` 中的 `plugins.extraPaths`，相对路径以工作区根目录为基准
3. 全局目录 `~/.mizar/plugins/<id>/plugin.json`（遵循 `MIZAR_HOME`）
4. 全局 `settings.json` 中的 `plugins.extraPaths`，相对路径以全局配置目录为基准

同 `id` 重复出现时，先发现的生效，后者被忽略并写入 `errors`。

## 目录结构

```text
<plugin-root>/
├── plugin.json     # 必需
├── index.js        # 可选，由 plugin.json 的 "entry" 字段指定
├── skills/         # 可选，遵循 SKILL.md 规范
├── mcp.json        # 可选，标准 mcpServers 结构
└── hooks.json      # 可选，Agent Plugins 1.1 跨进程生命周期钩子
```

## `plugin.json` 字段

```json
{
  "name": "my-plugin",
  "displayName": "My Plugin",
  "version": "0.1.0",
  "description": "What this plugin does",
  "entry": "index.js",
  "extensions": {}
}
```

- `name`：必需，合法插件 ID（校验规则见 `mizar_hooks::is_valid_plugin_id`）。
- `entry`：可选，**必须为包内相对路径**；拒绝绝对路径、`..` 穿越与 symlink 逃逸。
- `displayName` / `version` / `description`：可选，用于 `/settings` `[插件]` 展示。
- `extensions`：可选；存在 `dev.mizar` 键或 `dev.mizar/` 目录时标记 `has_mizar_ext: true`。

## `settings.json` 相关配置

```json
{
  "plugins": {
    "enabled": true,
    "includeProjectPlugins": true,
    "includeGlobalPlugins": true,
    "extraPaths": [],
    "disabledPlugins": ["some-plugin"],
    "componentFilters": {
      "some-plugin": {
        "skills": true,
        "mcp": true,
        "hooks": true,
        "js": true
      }
    }
  }
}
```

## 项目级信任门控

- 项目级插件的 `plugin.json`、`mcp.json`、`hooks.json`、hook 引用脚本与 `entry` JS 脚本会计算逐文件 SHA-256，与 `$MIZAR_HOME/project-trust.json` 比对。
- 未授权或文件变更后，`mcp` / `hooks` / `js` 均会被跳过并记录警告；纯文本 `skills/` 不受阻拦。
- 全局插件（`~/.mizar/plugins/`）与全局配置来源的 `extraPaths` 默认信任；项目配置来源的 `extraPaths` 按项目插件纳入同一信任门控，须经 `mizar trust approve` 授权。
