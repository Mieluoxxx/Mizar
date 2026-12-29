use mizar_tool_search::TOOL_SEARCH_TOOL_NAME;
use mizar_tools::{ToolExposure, ToolLoadout, ToolLoadoutChanges};

use crate::schema_ts::{compact_output_shape, input_shape};

pub const CODEMODE_TOOL_NAME: &str = "codemode";
pub const CODEMODE_DESCRIPTION: &str = r#"Run an async JavaScript body in QuickJS (no Node, network or timers). Start with await api() to list available tools and MCP namespaces. api() returns a Promise<string> and rejects on unknown or ambiguous names or connection failures. Use await api("github") for a namespace, await api("tools.github.get_me") for a compact signature (add {full:true} for details) or await describeTool("read") for metadata. Returning ALL_TOOLS can exceed the output limit. Call await tools.name(args) or tools.mcp.github.get_me({}). Failures reject. Use Promise.allSettled for independent calls. Filter or aggregate in JavaScript before returning. Avoid raw tool responses and entire Promise.allSettled arrays. Logs and return values share an 8 KiB total inline limit across all prints—keep combined output under 8 KiB. If a truncated result includes an archive path, read only the relevant parts. Otherwise, request smaller chunks or filter the output. print(...args) and console.log(...args) print output and return undefined. store(key,value)/load(key) persist JSON in this session on success or exit()."#;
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

pub fn prepare_codemode_loadout(loadout: &ToolLoadout, only_mode: bool) -> ToolLoadoutChanges {
    let mut changes = ToolLoadoutChanges::default();
    let read_only = loadout.explicit_local_only
        && loadout
            .callable
            .iter()
            .all(|t| t.namespace.is_none() && t.annotations.read_only);
    let mut rules = if read_only && loadout.callable.is_empty() {
        vec!["Use await api() to check which tools are available before batching independent calls with Promise.allSettled.".into()]
    } else if read_only {
        changes.descriptions.insert(
            CODEMODE_TOOL_NAME.into(),
            "Run async JavaScript in QuickJS without Node, network or timers. Use await api() to list the available read-only tools and await describeTool(name) for arguments. Call await tools.name(args). Filter and aggregate results before returning. Logs and return values share an 8 KiB limit.".into(),
        );
        vec!["Batch independent lookups in one codemode script with Promise.allSettled and inspect failures. For file searches return only matching paths, line numbers and short excerpts.".into()]
    } else {
        vec![
            "Combine independent calls in one codemode script with Promise.allSettled and inspect rejections. Await dependent calls in order. Return only what the next decision needs. For example, to extract errors from settled Bash calls: return rs.map(r => r.status === 'fulfilled' ? r.value.output.split('\\n').filter(line => /error/i.test(line)).slice(0, 5) : String(r.reason))".into(),
            "Use JavaScript in codemode for geometry and numerical calculations. For visual or frontend work, build a minimal renderable version early, take a screenshot when possible, and refine it based on what you see.".into(),
        ]
    };
    if only_mode {
        prepare_only_mode(loadout, &mut changes, &mut rules);
    }
    changes
        .additional_guidelines
        .insert(CODEMODE_TOOL_NAME.into(), rules);
    changes
}

fn prepare_only_mode(
    loadout: &ToolLoadout,
    changes: &mut ToolLoadoutChanges,
    rules: &mut Vec<String>,
) {
    changes.hidden_declarations = loadout
        .declared
        .iter()
        .filter(|t| t.exposure != ToolExposure::ModelOnly || t.name == TOOL_SEARCH_TOOL_NAME)
        .map(|t| t.name.clone())
        .collect();

    for name in ["bash", "read", "write", "edit", "job", "grep", "find"] {
        let Some(tool) = loadout
            .callable
            .iter()
            .find(|t| t.name == name && t.namespace.is_none())
        else {
            continue;
        };
        if matches!(name, "bash" | "read" | "write" | "edit") {
            let shape = input_shape(tool);
            if shape.len() <= 512 {
                let ret = if name == "bash" {
                    "{ output: string; exit_code: number | null; timed_out: boolean; cancelled: boolean; full_output_path: string | null } | JobPage".to_string()
                } else {
                    compact_output_shape(tool, 160).unwrap_or_else(|| "unknown".into())
                };
                rules.push(format!("tools.{name}(args: {shape}): Promise<{ret}>"));
                rules.extend(tool.prompt_guidelines.iter().cloned());
                match name {
                    "bash" => rules.push("Bash runs in the session workspace. Omit cwd. Foreground returns { output, exit_code, timed_out, cancelled, full_output_path } (use allowFailure for expected nonzero exits); background returns a job page.".into()),
                    "read" => rules.push("Text reads return a line-numbered string directly (not an object); image reads attach images and return metadata—chain commands that produce images with tools.read({path}) in the same script instead of splitting turns. Batch independent reads with const rs = await Promise.allSettled(paths.map(path => tools.read({path}))).".into()),
                    _ => {}
                }
                continue;
            }
        }
        let summary = tool.prompt_snippet.as_deref().unwrap_or_else(|| {
            tool.description
                .split_once(". ")
                .map_or(tool.description.as_str(), |(first, _)| first)
        });
        let summary = summary
            .lines()
            .next()
            .unwrap_or_default()
            .chars()
            .take(160)
            .collect::<String>();
        rules.push(format!("tools.{name} — {summary}"));
    }
}
