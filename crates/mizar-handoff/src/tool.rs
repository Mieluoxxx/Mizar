//! 常驻 `handoff` 工具定义：主模型主动或按水位指引封存当前工作段，并附带 `title`、`tags`、交接摘要与下一步。

use std::sync::Arc;

use mizar_tools::{ToolAnnotations, ToolDefinition, ToolExecutionMode, ToolOutput};
use serde_json::{Value, json};

use crate::service::{HandoffRuntime, StagedHandoffInput};

pub const HANDOFF_TOOL_NAME: &str = "handoff";

const MAX_TAGS: usize = 6;
const MAX_TAG_LEN: usize = 32;
const MAX_TITLE_CHARS: usize = 120;

/// 规范化 `handoff` 工具参数（模型调用与 `/compact` 强制调用共用同一解析校验）。
pub(crate) fn parse_handoff_args(args: &Value) -> Result<StagedHandoffInput, String> {
    let title = args
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Missing required non-empty parameter: title".to_owned())?
        .chars()
        .take(MAX_TITLE_CHARS)
        .collect::<String>();

    let summary = args
        .get("summary")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Missing required non-empty parameter: summary".to_owned())?
        .to_owned();

    let next_step = args
        .get("next_step")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    let mut tags = Vec::new();
    if let Some(arr) = args.get("tags").and_then(Value::as_array) {
        for item in arr {
            let Some(raw) = item.as_str() else {
                continue;
            };
            let normalized = normalize_tag(raw);
            if !normalized.is_empty() && !tags.contains(&normalized) {
                tags.push(normalized);
                if tags.len() >= MAX_TAGS {
                    break;
                }
            }
        }
    }

    Ok(StagedHandoffInput {
        title,
        tags,
        summary,
        next_step,
    })
}

fn normalize_tag(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.trim().chars() {
        if out.chars().count() >= MAX_TAG_LEN {
            break;
        }
        if ch.is_whitespace() || ch == '_' || ch == '-' || ch == '/' {
            if !out.is_empty() && !prev_dash {
                out.push('-');
                prev_dash = true;
            }
        } else if ch.is_alphanumeric() || !ch.is_ascii() {
            for lower in ch.to_lowercase() {
                out.push(lower);
            }
            prev_dash = false;
        }
    }
    out.trim_matches('-').to_owned()
}

pub(crate) fn handoff_tool_schema() -> mizar_llm::ToolSchema {
    mizar_llm::ToolSchema {
        name: HANDOFF_TOOL_NAME.to_owned(),
        description: HANDOFF_TOOL_DESCRIPTION.to_owned(),
        parameters: handoff_tool_parameters(),
    }
}

const HANDOFF_TOOL_DESCRIPTION: &str = "Seal the current work segment into a named, tagged handoff checkpoint and start a fresh context window. Use when finishing a distinct task phase or when reminded about context budget. Earlier details remain readable via read(\"session://current#<id>\").";

fn handoff_tool_parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "title": {
                "type": "string",
                "description": "Concise 1-line title summarizing the work segment being sealed"
            },
            "tags": {
                "type": "array",
                "items": { "type": "string" },
                "maxItems": 6,
                "description": "1-6 short retrieval tags (e.g. [\"tui\", \"termina\", \"scroll\"])"
            },
            "summary": {
                "type": "string",
                "description": "Concrete handoff note: goal, confirmed findings/decisions, active constraints, and remaining open items. Modified files and commands are attached automatically."
            },
            "next_step": {
                "type": "string",
                "description": "Immediate next action to execute after this handoff"
            }
        },
        "required": ["title", "summary"]
    })
}

pub(crate) fn create_handoff_tool(runtime: Arc<HandoffRuntime>) -> ToolDefinition {
    ToolDefinition::async_rich_tool(
        HANDOFF_TOOL_NAME,
        HANDOFF_TOOL_DESCRIPTION,
        handoff_tool_parameters(),
        move |args, call_ctx| {
            let runtime = Arc::clone(&runtime);
            async move {
                let input = parse_handoff_args(&args)?;
                let session_id = call_ctx
                    .session_id()
                    .ok_or("handoff requires an active session context")?;
                let result = runtime.stage_model_handoff(session_id, input)?;
                let meta = json!({
                    "segment_id": result.segment_id,
                    "title": result.title,
                    "tags": result.tags,
                });
                Ok(ToolOutput::text(result.message)
                    .with_structured(meta.clone())
                    .with_details(meta))
            }
        },
    )
    .with_execution_mode(ToolExecutionMode::Sequential)
    .with_annotations(ToolAnnotations {
        read_only: true,
        destructive: false,
        idempotent: false,
        open_world: false,
    })
}
