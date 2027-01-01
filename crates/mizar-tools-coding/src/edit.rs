use std::path::PathBuf;

use mizar_tools::mutation_queue::with_file_mutation_queue;
use mizar_tools::{
    FileModifyOp, ToolAnnotations, ToolDefinition, ToolExecutionMode, ToolOutput, ToolProfile,
    file_modify_result_projection, normalize_lexical,
};
use serde_json::{Value, json};

use crate::edit_diff::{
    EditOp, apply_edits_to_normalized_content, detect_line_ending, normalize_to_lf, render_diff,
    strip_bom,
};
use crate::path_utils::resolve_to_cwd_with_extra;

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct EditArgs {
    path: String,
    #[serde(default)]
    replace_all: bool,
    edits: Vec<Replacement>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Replacement {
    old_text: String,
    new_text: String,
    replace_all: Option<bool>,
}

pub fn create_edit_tool(
    cwd: PathBuf,
    restrict_to_workspace: crate::RestrictFlag,
) -> ToolDefinition {
    let profile_cwd = cwd.clone();
    ToolDefinition::async_rich_tool(
        "edit",
        "Edit a single file using exact text replacement. Supports multiple disjoint edits in one atomic call via edits[]. Every edits[].oldText is matched against the original file and must be unique unless replaceAll=true.",
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "path": { "type": "string", "description": "Path to the file to edit (relative or absolute)" },
                "replaceAll": { "type": "boolean", "description": "Replace all occurrences when oldText appears multiple times (default: false)" },
                "edits": {
                    "type": "array",
                    "minItems": 1,
                    "description": "One or more non-overlapping targeted replacements matched against the original file",
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "properties": {
                            "oldText": { "type": "string", "description": "Exact text in the original file to replace" },
                            "newText": { "type": "string", "description": "Replacement text" },
                            "replaceAll": { "type": "boolean", "description": "Replace all occurrences of this oldText (overrides top-level replaceAll)" }
                        },
                        "required": ["oldText", "newText"]
                    }
                }
            },
            "required": ["path", "edits"]
        }),
        move |args, call_ctx| {
            let cwd = cwd.clone();
            let restrict_to_workspace = restrict_to_workspace.load(crate::restrict_order());
            async move {
                if call_ctx.cancel.is_cancelled() {
                    return Err("Operation aborted".into());
                }
                let EditArgs { path: raw_path, replace_all, edits } = serde_json::from_value(args)
                    .map_err(|e| format!("Invalid edit arguments: {e}"))?;
                if edits.is_empty() {
                    return Err("edits must contain at least one replacement.".into());
                }
                let edits: Vec<_> = edits.into_iter().map(|edit| EditOp {
                    old_text: edit.old_text,
                    new_text: edit.new_text,
                    replace_all: edit.replace_all.unwrap_or(replace_all),
                }).collect();
                let (eff_cwd, eff_restrict, extra_dirs) =
                    call_ctx.resolve_workspace(&cwd, restrict_to_workspace);
                let target =
                    resolve_to_cwd_with_extra(&eff_cwd, &raw_path, eff_restrict, &extra_dirs)
                        .map_err(|e| -> cordis::BoxError { e.into() })?;
                let edit_count = edits.len();

                let result = with_file_mutation_queue(&target, || async {
                    crate::delegation::check(&call_ctx, &eff_cwd, &target).await.map_err(|e| e.to_string())?;
                    let raw = tokio::fs::read_to_string(&target).await.map_err(|e| {
                        if e.kind() == std::io::ErrorKind::NotFound {
                            format!("File not found: {}", target.display())
                        } else {
                            e.to_string()
                        }
                    })?;

                    let (bom, content_no_bom) = strip_bom(&raw);
                    let line_ending = detect_line_ending(content_no_bom);
                    let normalized = normalize_to_lf(content_no_bom);
                    let applied =
                        apply_edits_to_normalized_content(&normalized, &edits, &raw_path)?;

                    let (diff, first_changed_line, compact) =
                        render_diff(&raw_path, &applied.base_content, &applied.new_content, 4);
                    const MAX_PATCH_CONTENT_BYTES: usize = 1024 * 1024;
                    let patch_contents = (applied.base_content.len() <= MAX_PATCH_CONTENT_BYTES
                        && applied.new_content.len() <= MAX_PATCH_CONTENT_BYTES)
                        .then(|| (applied.base_content.clone(), applied.new_content.clone()));

                    let mut final_text = if line_ending == "\r\n" {
                        applied.new_content.replace('\n', "\r\n")
                    } else { applied.new_content };
                    if !bom.is_empty() { final_text.insert_str(0, bom); }
                    let write = tokio::fs::write(&target, final_text).await;
                    crate::read::invalidate_index(&target).await;
                    write.map_err(|e| e.to_string())?;
                    crate::delegation::written(&call_ctx, &target).await;

                    Ok::<_, String>((
                        diff, compact,
                        first_changed_line,
                        applied.used_fuzzy_match,
                        applied.replacements_applied,
                        patch_contents,
                    ))
                })
                .await
                .map_err(|e| -> cordis::BoxError { e.into() })?;

                let (diff, (compact_diff, diff_truncated), first_changed_line, used_fuzzy_match, replacements_applied, patch_contents) = result;
                let mut details = json!({
                    "path": raw_path,
                    "edits_applied": edit_count,
                    "replacements_applied": replacements_applied,
                    "first_changed_line": first_changed_line,
                    "used_fuzzy_match": used_fuzzy_match,
                    "diff_truncated": diff_truncated,
                });
                details["diff"] = Value::String(diff);
                details["abs_path"] = Value::String(target.display().to_string());
                details["operation"] = Value::String("modify".to_owned());
                if let Some((old_content, new_content)) = patch_contents {
                    details["old_content"] = Value::String(old_content);
                    details["new_content"] = Value::String(new_content);
                }

                let mut summary = if replacements_applied == edit_count {
                    format!("Successfully replaced {edit_count} block(s) in {raw_path}.")
                } else {
                    format!(
                        "Successfully applied {edit_count} edit(s) ({replacements_applied} replacement(s)) in {raw_path}."
                    )
                };
                if !compact_diff.is_empty() {
                    summary.push_str("\n\n");
                    summary.push_str(&compact_diff);
                }

                Ok(ToolOutput::text(summary).with_details(details))
            }
        },
    )
    .with_execution_mode(ToolExecutionMode::Parallel)
    .with_annotations(ToolAnnotations {
        read_only: false,
        destructive: true,
        idempotent: false,
        open_world: false,
    })
    .with_profile_projector(move |args| {
        let raw = args.get("path").and_then(Value::as_str)?;
        let abs = if std::path::Path::new(raw).is_absolute() {
            normalize_lexical(std::path::Path::new(raw))
        } else {
            normalize_lexical(&profile_cwd.join(raw))
        };
        Some(ToolProfile::file_modify(vec![FileModifyOp::Edit {
            path: abs.to_string_lossy().to_string(),
        }]))
    })
    .with_profile_result_projector(file_modify_result_projection)
    .with_restricted_delegation()
    .with_prompt_snippet("Make precise file edits with exact text replacement, including multiple disjoint edits in one call")
    .with_prompt_guidelines(vec![
        "Use edit for targeted changes. Batch changes to one file in a single call.".into(),
        "Each edits[].oldText must exactly and uniquely match the original file. Keep matches short and non-overlapping; merge nearby changes without including large unchanged regions.".into(),
    ])
}
