//! Codemode JS 标识符转换、TypeScript 工具声明渲染与 `prepare_loadout` 预算筛选（对齐 `pi` `codemode/tool.ts`）。

use std::collections::{BTreeMap, HashMap, HashSet};

use mizar_tools::{ToolExposure, ToolLoadout, ToolLoadoutChanges, ToolRuntimeInfo};

use crate::schema_ts::{DEFAULT_INPUT_SCHEMA_MAX_CHARS, describe_output, render_tool_sample};

pub const CODEMODE_TOOL_NAME: &str = "codemode";
pub const DEFAULT_CODEMODE_INLINE_BUDGET: usize = 3000;
const CHARS_PER_TOKEN: usize = 4;

/// 将工具原始名转为合法 JS 标识符（如 `mcp__fff__grep` 原样可用，`-`/`.` 等替换为 `_`）。
pub fn to_codemode_identifier(name: &str) -> String {
    let mut out: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '$' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() || out.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        out.insert(0, '_');
    }
    out
}

fn render_tool_section(info: &ToolRuntimeInfo) -> String {
    let id = to_codemode_identifier(&info.name);
    let heading = if id == info.name {
        format!("### `{id}`")
    } else {
        format!("### `{id}` (`{}`)", info.name)
    };
    let sample = render_tool_sample(info, DEFAULT_INPUT_SCHEMA_MAX_CHARS);
    format!("{heading}\n{}", sample.trim())
}

struct CatalogEntry {
    name: String,
    section: String,
    cost: usize,
}

/// 轮询每个命名空间，保证各个命名空间都能按预算公平展示至少一部分工具。
fn select_catalog(
    groups: &[(Option<String>, Vec<CatalogEntry>)],
    budget_tokens: usize,
) -> Vec<String> {
    let mut queues: Vec<Vec<&CatalogEntry>> = groups
        .iter()
        .map(|(_, entries)| {
            let mut sorted: Vec<&CatalogEntry> = entries.iter().collect();
            sorted.sort_by_key(|e| e.cost);
            sorted
        })
        .collect();

    let mut shown = Vec::new();
    let mut remaining = budget_tokens;
    let mut active: Vec<usize> = (0..queues.len())
        .filter(|&i| !queues[i].is_empty())
        .collect();

    while !active.is_empty() {
        let mut next_active = Vec::new();
        for idx in active {
            if let Some(next) = queues[idx].first().copied()
                && next.cost <= remaining
            {
                remaining -= next.cost;
                shown.push(next.name.clone());
                queues[idx].remove(0);
                if !queues[idx].is_empty() {
                    next_active.push(idx);
                }
            }
        }
        active = next_active;
    }
    shown
}

/// 生成供模型读取的 `codemode` 工具说明书：使用说明 + 全局变量 + 预算内的 TypeScript 工具声明目录。
pub fn create_codemode_description(callable: &[ToolRuntimeInfo], inline_budget: usize) -> String {
    let intro = r#"Run JavaScript that calls other tools. Pass async JavaScript source without a Markdown code fence in the `code` argument. It runs as a QuickJS async function body with top-level `await` and `return`. No Node, file system, network, timers, or browser/Web APIs such as `URL`, `URLSearchParams`, `TextEncoder`, or `fetch`.
- `await tools.<name>({ ...args })` resolves to structured content or text and rejects on failure. Image results expose metadata to JavaScript and attach the images to the tool reply.
- Optional first line: `// @options: {"timeoutMs": 60000}`

Globals:
- `text(value)`, `console.log(...)`, and top-level `return` add output; `exit(msg?)` ends the script.
- `store(key, value)` and `load(key)` keep JSON values in session memory: writes are readable immediately within the same script, and are committed for subsequent codemode calls in the same session only when the script returns normally or calls `exit(...)`; uncaught errors, timeouts, or aborts discard staged writes and retain previously committed values.
- `ALL_TOOLS` is an array of tool metadata objects `{ name, id, description, inputSchema, outputSchema, namespace }` (`namespace` may be `null`); filter by `t.name` or `t.namespace` (e.g. `ALL_TOOLS.filter(t => t.namespace === "merak" || t.name.includes("ticket"))`).
- `await searchTools(query, { limit?, namespace? })`, `await describeTool(name)`, `await describeNamespace(name)`: find and inspect unlisted tools, such as MCP tools.

Recovery pattern:
- When a tool call is expensive or has remote side effects, split capture from post-processing: call the tool, save its receipt with `store(...)`, and return/exit cleanly first; validate or parse it in a later script so an error there (such as `URL is not defined`) still leaves the saved receipt readable via `load(...)`:
```js
// Call 1: fetch and commit receipt
const ticket = await tools.create_upload_ticket({ filename: "report.png" });
store("ticket", ticket);
return { ok: true };

// Call 2: read committed receipt and process safely without browser APIs
const saved = load("ticket");
```
- On failure, inspect `Nested calls` and `Session store` in the error reply before retrying: for a remote write marked `returned successfully` (meaning the tool call reported success; verify business state by read-back) or `unconfirmed` without a saved receipt, prefer reading back by business ID or reusing the tool's idempotency key rather than blindly re-issuing a side-effectful write."#;

    let local_direct: Vec<&ToolRuntimeInfo> = callable
        .iter()
        .filter(|t| {
            t.exposure == ToolExposure::Direct && !mizar_tool_search::is_external_mcp_tool(t)
        })
        .collect();
    if local_direct.is_empty() {
        return intro.to_string();
    }

    struct NamespaceCatalogGroup {
        name: Option<String>,
        description: Option<String>,
        entries: Vec<CatalogEntry>,
    }

    let mut grouped: BTreeMap<String, NamespaceCatalogGroup> = BTreeMap::new();
    for info in local_direct {
        let ns_key = info
            .namespace
            .as_ref()
            .map(|n| n.name.clone())
            .unwrap_or_default();
        let ns_desc = info.namespace.as_ref().and_then(|n| n.description.clone());
        let section = render_tool_section(info);
        let cost = section.len().div_ceil(CHARS_PER_TOKEN);
        grouped
            .entry(ns_key.clone())
            .or_insert_with(|| NamespaceCatalogGroup {
                name: (!ns_key.is_empty()).then_some(ns_key),
                description: ns_desc,
                entries: Vec::new(),
            })
            .entries
            .push(CatalogEntry {
                name: info.name.clone(),
                section,
                cost,
            });
    }

    let group_vec: Vec<(Option<String>, Vec<CatalogEntry>)> = grouped
        .values()
        .map(|g| {
            let clones = g
                .entries
                .iter()
                .map(|e| CatalogEntry {
                    name: e.name.clone(),
                    section: e.section.clone(),
                    cost: e.cost,
                })
                .collect();
            (g.name.clone(), clones)
        })
        .collect();

    let shown: HashSet<String> = select_catalog(&group_vec, inline_budget)
        .into_iter()
        .collect();

    let mut out = vec![intro.to_string(), "Nested tools:".to_string()];
    for g in grouped.values() {
        let visible: Vec<&CatalogEntry> = g
            .entries
            .iter()
            .filter(|e| shown.contains(&e.name))
            .collect();
        if let Some(ns) = &g.name {
            let listing = if visible.len() == g.entries.len() {
                ""
            } else if visible.is_empty() {
                " (tools not listed)"
            } else {
                " (some tools not listed)"
            };
            let mut header = format!("## {ns}{listing}");
            if let Some(d) = &g.description
                && !d.trim().is_empty()
            {
                header.push('\n');
                header.push_str(d.trim());
            }
            out.push(header);
        }
        for entry in visible {
            out.push(entry.section.clone());
        }
    }

    out.join("\n\n")
}

fn describe_script_call(tool: &ToolRuntimeInfo) -> String {
    let id = to_codemode_identifier(&tool.name);
    let out = describe_output(&tool.name, tool.output_schema.as_ref());
    format!(
        "{}\n\nCodemode: `tools.{id}(args)` resolves to {out}.",
        tool.description.trim()
    )
}

pub fn prepare_codemode_loadout(
    loadout: &ToolLoadout,
    hide_direct_in_only_mode: bool,
    inline_budget: usize,
) -> ToolLoadoutChanges {
    let mut descriptions = HashMap::new();
    if hide_direct_in_only_mode {
        descriptions.insert(
            CODEMODE_TOOL_NAME.to_string(),
            create_codemode_description(&loadout.callable, inline_budget),
        );
    } else {
        let callable_names: HashSet<&str> =
            loadout.callable.iter().map(|t| t.name.as_str()).collect();
        for tool in &loadout.declared {
            if callable_names.contains(tool.name.as_str()) {
                descriptions.insert(tool.name.clone(), describe_script_call(tool));
            }
        }
    }

    let hidden_declarations = if hide_direct_in_only_mode {
        loadout
            .declared
            .iter()
            .filter(|t| t.exposure == ToolExposure::Direct && t.name != CODEMODE_TOOL_NAME)
            .map(|t| t.name.clone())
            .collect()
    } else {
        Vec::new()
    };

    ToolLoadoutChanges {
        descriptions,
        hidden_declarations,
    }
}
