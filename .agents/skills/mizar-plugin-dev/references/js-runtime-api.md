# QuickJS 运行时插件 API

由 `plugin.json` 的 `"entry": "index.js"` 指定，运行在 Mizar 内置的隔离 `rquickjs::AsyncRuntime` 沙箱中。

## 导出契约

必须使用 ES Module `export default { tools?, events? }`：

```js
export default {
  tools: [
    {
      name: "tool_name",
      description: "Clear description for the model",
      parameters: {
        type: "object",
        properties: {
          query: { type: "string", description: "Input text" }
        },
        required: ["query"]
      },
      async run(args, ctx) {
        const res = await ctx.tools.read({ path: "README.md" });
        return { query: args.query, preview: res.slice(0, 200) };
      }
    }
  ],
  events: {
    "agent/user-prompt-submit": async (ev, ctx) => null,
    "tools/pre-execute": async (ev, ctx) => null,
    "tools/post-execute": async (ev, ctx) => null
  }
};
```

## 工具校验规则

- `name`：匹配 `^[a-zA-Z0-9_-]{1,64}$`，同插件内不得重复；注册到 `ToolRuntime` 时与现有工具重名会挂载失败并记入 `errors`。
- `description`：非空字符串。
- `parameters`：JSON Schema 对象（缺省为 `{ "type": "object", "properties": {} }`）。
- `run(args, ctx)`：必须为函数（支持 `async`）。返回 `string` 直接作为工具文本输出；返回对象/数组自动 JSON 格式化；抛异常或 reject 转为工具错误。

## 支持的事件（仅限以下 3 个）

| 事件名 | 输入 `ev` 字段 | 返回值约定 |
| :--- | :--- | :--- |
| `agent/user-prompt-submit` | `event`, `session_id`, `prompt`, `is_subagent` | `{ deny: "原因" }` 拒收；或 `{ context: "文本" }` 附加提示上下文；`null` 忽略 |
| `tools/pre-execute` | `event`, `tool_name`, `tool_input`, `session_id`, `call_id` | `{ deny: "原因" }` 拦截工具；`null` 放行（**不会跳过人工审批**） |
| `tools/post-execute` | `event`, `tool_name`, `tool_input`, `tool_result`, `session_id`, `call_id` | `{ note: "文本" }` 附加 `ToolContextNote`；`null` 忽略 |

嵌套工具调用（`nested: true`）与已拦截结果（`blocked: true`）不会重复触发 JS `tools/pre-execute` 和 `tools/post-execute`，避免递归死循环。

## `ctx` 宿主对象

- `ctx.plugin`：`{ id, root }`
- `ctx.sessionId`：当前会话 ID（可能为 `null`）
- `ctx.tools.<name>(args)`：异步调用宿主任意已注册工具（底层走 `ToolRuntime::execute_nested`，**遵守审批、权限与取消**）。校验阶段（`validate`）不可调用。
- `console.log` / `warn` / `error`：最多采集 64 行输出到宿主 logger（`plugin:<id>`）。

## 沙箱限制

- 每次 `validate` / 工具调用 / 事件派发都在**全新的隔离 `AsyncRuntime`** 中运行，不保留跨调用内存状态。
- 内存上限：`16 MiB`；调用栈上限：`512 KiB`。
- 超时：`validate` `3s`、工具执行 `30s`、事件钩子 `5s`。
- 无 Node.js API、无直接文件系统/网络/定时器（文件读写与命令执行统一经 `ctx.tools.*`）。
