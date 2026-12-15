//! 固定声明；可变目录仅在沙箱内按需读取。
use mizar_tools::{ToolExposure, ToolLoadout, ToolLoadoutChanges};

pub const CODEMODE_TOOL_NAME: &str = "codemode";
pub const CODEMODE_DESCRIPTION: &str = r#"Run an async JavaScript body in QuickJS (no Node, network or timers). Use await api() for the index, await api("github") for a namespace, await api("tools.github.get_me") for a compact signature (add {full:true} for details) or await describeTool("read") for metadata. Returning ALL_TOOLS can exceed the output limit. Call await tools.name(args) or tools.mcp.github.get_me({}). Failures reject. Use Promise.allSettled for independent calls. Use return for results. print(value) and console.log(...) print output and return undefined. store(key,value)/load(key) persist JSON in this session on success or exit()."#;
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

pub fn prepare_codemode_loadout(
    loadout: &ToolLoadout,
    hide_direct_in_only_mode: bool,
) -> ToolLoadoutChanges {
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
        descriptions: Default::default(),
        hidden_declarations,
    }
}
