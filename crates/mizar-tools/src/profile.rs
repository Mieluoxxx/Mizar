use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::ToolResult;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolProfile {
    pub name: String,
    pub input: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum FileModifyOp {
    Edit { path: String },
    Write { path: String },
    Delete { path: String },
    Move { from: String, to: String },
}

impl ToolProfile {
    pub fn shell(command: impl Into<String>) -> Self {
        Self {
            name: "shell".to_string(),
            input: json!({ "command": command.into() }),
            result: None,
        }
    }

    pub fn file_modify(operations: Vec<FileModifyOp>) -> Self {
        let ops = serde_json::to_value(operations).unwrap_or_else(|_| json!([]));
        Self {
            name: "file.modify".to_string(),
            input: json!({ "operations": ops }),
            result: None,
        }
    }

    pub fn mcp(name: impl Into<String>, arguments: Value) -> Self {
        Self {
            name: "mcp".to_string(),
            input: json!({
                "name": name.into(),
                "arguments": arguments,
            }),
            result: None,
        }
    }

    pub fn with_result(mut self, result: Value) -> Self {
        self.result = Some(result);
        self
    }
}

pub type ToolProfileProjector = Arc<dyn Fn(&Value) -> Option<ToolProfile> + Send + Sync>;
pub type ToolProfileResultProjector = Arc<dyn Fn(&ToolResult) -> Option<Value> + Send + Sync>;

pub fn file_modify_result_projection(result: &ToolResult) -> Option<Value> {
    if result.is_error {
        Some(json!({ "error": result.content }))
    } else {
        Some(json!({}))
    }
}

pub fn shell_result_projection(result: &ToolResult) -> Option<Value> {
    let exit_code = result
        .details
        .as_ref()
        .and_then(|d| d.get("exitCode").or_else(|| d.get("exit_code")))
        .and_then(Value::as_i64)
        .unwrap_or(if result.is_error { 1 } else { 0 });
    Some(json!({
        "output": result.content,
        "exit_code": exit_code,
    }))
}
