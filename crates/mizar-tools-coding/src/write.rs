//! `write` 工具：创建或覆写文件，自动创建父目录，并发调用受 `with_file_mutation_queue` 同路径写锁保护。

use std::path::PathBuf;

use mizar_tools::mutation_queue::with_file_mutation_queue;
use mizar_tools::{ToolAnnotations, ToolDefinition, ToolExecutionMode, ToolOutput};
use serde_json::{Value, json};

use crate::path_utils::resolve_to_cwd_with_extra;

pub fn create_write_tool(cwd: PathBuf, restrict_to_workspace: bool) -> ToolDefinition {
    ToolDefinition::async_rich_tool(
        "write",
        "Write content to a file. Creates the file if it doesn't exist, overwrites if it does. Automatically creates parent directories.",
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Path to the file to write (relative or absolute)" },
                "content": { "type": "string", "description": "Complete content to write to the file" }
            },
            "required": ["path", "content"]
        }),
        move |mut args, call_ctx| {
            let cwd = cwd.clone();
            async move {
                let raw_path = args
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or("Missing required parameter: path")?.to_owned();
                let Some(Value::String(content)) = args.get_mut("content").map(Value::take) else {
                    return Err("Missing required parameter: content".into());
                };

                if call_ctx.cancel.is_cancelled() {
                    return Err("Operation aborted".into());
                }

                let (eff_cwd, eff_restrict, extra_dirs) =
                    call_ctx.resolve_workspace(&cwd, restrict_to_workspace);
                let target =
                    resolve_to_cwd_with_extra(&eff_cwd, &raw_path, eff_restrict, &extra_dirs)
                        .map_err(|e| -> cordis::BoxError { e.into() })?;

                let bytes = content.len();
                let lines = content.lines().count();

                const MAX_PATCH_CONTENT_BYTES: usize = 1024 * 1024;
                let (operation, old_content) = with_file_mutation_queue(&target, || async {
                    let (operation, old_content) = match tokio::fs::metadata(&target).await {
                        Ok(meta) => {
                            let old = if meta.len() <= MAX_PATCH_CONTENT_BYTES as u64 {
                                tokio::fs::read_to_string(&target).await.ok()
                            } else {
                                None
                            };
                            ("modify", old)
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => ("add", None),
                        Err(_) => ("modify", None),
                    };
                    if let Some(parent) = target.parent() {
                        tokio::fs::create_dir_all(parent).await?;
                    }
                    let result = tokio::fs::write(&target, &content).await;
                    crate::read::invalidate_index(&target).await;
                    result.map(|()| (operation, old_content))
                })
                .await?;

                let meta = json!({
                    "path": raw_path,
                    "bytes": bytes,
                    "lines": lines,
                });
                let mut details = meta.clone();
                details["abs_path"] = Value::String(target.display().to_string());
                details["operation"] = Value::String(operation.to_owned());
                if content.len() <= MAX_PATCH_CONTENT_BYTES {
                    details["new_content"] = Value::String(content);
                }
                if let Some(old) = old_content {
                    details["old_content"] = Value::String(old);
                }
                Ok(ToolOutput::text(format!(
                    "Successfully wrote {bytes} bytes ({lines} lines) to {raw_path}"
                ))
                .with_structured(meta)
                .with_details(details))
            }
        },
    )
    .with_execution_mode(ToolExecutionMode::Parallel)
    .with_annotations(ToolAnnotations {
        read_only: false,
        destructive: true,
        idempotent: true,
        open_world: false,
    })
    .with_output_schema(json!({
        "type": "object",
        "properties": {
            "path": { "type": "string" },
            "bytes": { "type": "integer" },
            "lines": { "type": "integer" }
        }
    }))
    .with_prompt_snippet("Create or overwrite files")
    .with_prompt_guidelines(vec!["Use write only for new files or complete rewrites.".into()])
}
