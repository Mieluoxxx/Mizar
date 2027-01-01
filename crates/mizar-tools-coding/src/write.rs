use std::path::PathBuf;

use mizar_tools::mutation_queue::with_file_mutation_queue;
use mizar_tools::{
    FileModifyOp, ToolAnnotations, ToolDefinition, ToolExecutionMode, ToolOutput, ToolProfile,
    file_modify_result_projection, normalize_lexical,
};
use serde_json::{Value, json};

use crate::path_utils::resolve_to_cwd_with_extra;

pub fn create_write_tool(
    cwd: PathBuf,
    restrict_to_workspace: crate::RestrictFlag,
) -> ToolDefinition {
    let profile_cwd = cwd.clone();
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
            let restrict_to_workspace = restrict_to_workspace.load(crate::restrict_order());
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
                    crate::delegation::check(&call_ctx, &eff_cwd, &target).await?;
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
                    if result.is_ok() { crate::delegation::written(&call_ctx, &target).await; }
                    result.map(|()| (operation, old_content))
                })
                .await?;

                let mut details = json!({
                    "path": raw_path,
                    "bytes": bytes,
                    "lines": lines,
                    "abs_path": target.display().to_string(),
                    "operation": operation,
                });
                if content.len() <= MAX_PATCH_CONTENT_BYTES {
                    details["new_content"] = Value::String(content);
                }
                if let Some(old) = old_content {
                    details["old_content"] = Value::String(old);
                }
                Ok(ToolOutput::text(format!(
                    "Successfully wrote {bytes} bytes ({lines} lines) to {raw_path}"
                ))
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
    .with_profile_projector(move |args| {
        let raw = args.get("path").and_then(Value::as_str)?;
        let abs = if std::path::Path::new(raw).is_absolute() {
            normalize_lexical(std::path::Path::new(raw))
        } else {
            normalize_lexical(&profile_cwd.join(raw))
        };
        Some(ToolProfile::file_modify(vec![FileModifyOp::Write {
            path: abs.to_string_lossy().to_string(),
        }]))
    })
    .with_profile_result_projector(file_modify_result_projection)
    .with_restricted_delegation()
    .with_prompt_snippet("Create or overwrite files")
    .with_prompt_guidelines(vec!["Use write only for new files or complete rewrites.".into()])
}
