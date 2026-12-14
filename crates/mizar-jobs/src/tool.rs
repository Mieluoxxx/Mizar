//! `job` 工具定义与执行：list / status / read / wait / kill。

use std::sync::Arc;
use std::time::Duration;

use mizar_tools::{ToolAnnotations, ToolDefinition, ToolExecutionMode, ToolOutput};
use serde_json::{Value, json};

use crate::registry::{
    JobAction, JobRegistry, JobSnapshot, StopReason, WaitOutcome, is_read_only_job_action,
    parse_job_args,
};

pub const JOB_TOOL_NAME: &str = "job";

/// 创建 `job` 工具；每次调用按当前调用会话的实例校验任务归属。
pub fn create_job_tool(registry: Arc<JobRegistry>) -> ToolDefinition {
    ToolDefinition::async_rich_tool(
        JOB_TOOL_NAME,
        "Manage background bash jobs for this session. Actions: list, status, read (incremental UTF-8 log page by absolute byte offset), wait (until exit, match, timeout or interrupted), kill (request stop). Output is redacted and bounded.",
        json!({
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ["list", "status", "read", "wait", "kill"] },
                "id": { "type": "string", "description": "Job ID returned by bash in background mode" },
                "offset": { "type": "integer", "minimum": 0, "description": "Absolute byte offset in redacted UTF-8 log (default 0)" },
                "limit": { "type": "integer", "minimum": 4, "maximum": 262144, "description": "Page size in bytes (default 16 KiB, 4 B to 256 KiB)" },
                "timeout": { "type": "number", "minimum": 0, "maximum": 60, "description": "Wait timeout in seconds (default 30, max 60; 0 checks once)" },
                "match": { "type": "string", "minLength": 1, "maxLength": 1024, "description": "Literal UTF-8 text to match from offset, up to 1024 bytes" }
            },
            "required": ["action"]
        }),
        move |args, call_ctx| {
            execute_job(args, call_ctx, Arc::clone(&registry))
        },
    )
    .with_execution_mode(ToolExecutionMode::Sequential)
    .with_annotations(ToolAnnotations {
        read_only: false,
        destructive: false,
        idempotent: true,
        open_world: false,
    })
    .with_read_only_with(is_read_only_job_action)
    .with_output_schema(job_output_schema())
    .with_prompt_snippet("Manage background bash jobs (list, status, read, wait, kill)")
    .with_prompt_guidelines(vec![
        "Use job.read/wait with the returned next_offset to follow background command output; the shared log is never consumed by reads.".into(),
    ])
}

async fn execute_job(
    args: Value,
    call_ctx: mizar_tools::ToolCallContext,
    registry: Arc<JobRegistry>,
) -> Result<ToolOutput, cordis::BoxError> {
    let action = parse_job_args(&args).map_err(cordis::BoxError::from)?;
    let Some(session_id) = call_ctx.session_id().map(str::to_string) else {
        return Err("job requires an active session".into());
    };
    let session = call_ctx
        .ctx
        .get::<mizar_session::SessionStore>("sessions")
        .and_then(|store| store.get_loaded(&session_id))
        .ok_or("job.not_found")?;
    let owner = registry.owner_for(&session, 0)?;
    let mut terminal_job: Option<String> = None;
    let out = match action {
        JobAction::List => {
            let jobs = registry.list(&owner).map_err(cordis::BoxError::from)?;
            let snapshots: Vec<Value> = jobs.iter().map(JobSnapshot::to_json).collect();
            let structured = json!({ "jobs": snapshots });
            let content = format_job_list(&jobs);
            ToolOutput::text(content).with_structured(structured)
        }
        JobAction::Status { id } => {
            let snapshot = registry
                .snapshot(&owner, &id)
                .map_err(cordis::BoxError::from)?;
            if snapshot.status.is_terminal() {
                terminal_job = Some(id.clone());
            }
            let structured = snapshot.to_json();
            ToolOutput::text(format_job_snapshot(&snapshot)).with_structured(structured)
        }
        JobAction::Read { id, offset, limit } => {
            let (snapshot, page) = registry
                .read(&owner, &id, offset, limit)
                .map_err(cordis::BoxError::from)?;
            if snapshot.status.is_terminal() {
                terminal_job = Some(id.clone());
            }
            let structured = page_json(&snapshot, &page, None);
            let content = format_page(&snapshot, &page, None);
            ToolOutput::text(content).with_structured(structured)
        }
        JobAction::Wait {
            id,
            timeout,
            offset,
            limit,
            matcher,
        } => {
            let wait_fut = registry.wait(
                &owner,
                &id,
                Duration::from_secs_f64(timeout),
                offset,
                limit,
                matcher.as_deref(),
            );
            tokio::pin!(wait_fut);
            let WaitOutcome {
                snapshot,
                page,
                reason,
                hit,
                blocked,
            } = tokio::select! {
                biased;
                _ = call_ctx.cancel.cancelled() => {
                    // 取消工具调用只注销等待者，不停止任务。
                    return Err("Operation aborted".into());
                }
                res = &mut wait_fut => res.map_err(cordis::BoxError::from)?,
            };
            if snapshot.status.is_terminal() {
                terminal_job = Some(id.clone());
            }
            let structured = page_json(&snapshot, &page, Some((reason, hit)));
            let content = format_page(&snapshot, &page, Some((reason, hit)));
            ToolOutput {
                content,
                is_error: false,
                structured_content: Some(structured),
                skip_repeat_count: blocked
                    && !snapshot.status.is_terminal()
                    && matches!(
                        reason,
                        crate::registry::WaitReason::Timeout
                            | crate::registry::WaitReason::Interrupted
                    ),
                ..ToolOutput::default()
            }
        }
        JobAction::Kill { id } => {
            let (snapshot, requested) = registry
                .request_stop(&owner, &id, StopReason::Killed)
                .map_err(cordis::BoxError::from)?;
            if snapshot.status.is_terminal() {
                terminal_job = Some(id.clone());
            }
            let mut structured = snapshot.to_json();
            if let Some(obj) = structured.as_object_mut() {
                obj.insert("requested".into(), json!(requested));
            }
            ToolOutput::text(structured.to_string()).with_structured(structured)
        }
    };
    // 只有直调工具结果实际送达终态快照时才撤销待发通知；嵌套脚本不算送达。
    if !call_ctx.exec.nested
        && let Some(id) = terminal_job
    {
        registry.mark_delivered(&id);
    }
    Ok(out)
}

fn object_schema(properties: Value) -> Value {
    let required: Vec<_> = properties.as_object().unwrap().keys().collect();
    json!({"type":"object","properties":properties,"required":required,"additionalProperties":false})
}

fn snapshot_fields() -> Value {
    json!({
            "id": { "type": "string" },
            "kind": { "type": "string" },
            "label": { "type": "string" },
            "status": { "type": "string" },
            "started_at": { "type": "integer" },
            "finished_at": { "type": ["integer", "null"] },
            "duration_ms": { "type": "integer" },
            "quiet_ms": { "type": "integer" },
            "exit_code": { "type": ["integer", "null"] },
            "signal": { "type": ["string", "null"] },
            "output_bytes": { "type": "integer" },
            "earliest_offset": { "type": "integer" },
            "output_incomplete": { "type": "boolean" }
    })
}

fn page_fields() -> Value {
    let mut fields = snapshot_fields();
    let page = json!({
            "output": { "type": "string" },
            "offset": { "type": "integer" },
            "next_offset": { "type": "integer" },
            "dropped_bytes": { "type": "integer" },
            "has_more": { "type": "boolean" },
            "eof": { "type": "boolean" }
    });
    fields
        .as_object_mut()
        .unwrap()
        .extend(page.as_object().unwrap().clone());
    fields
}

/// Bash 后台启动回执和 job.read 使用相同的返回结构。
pub fn page_schema() -> Value {
    object_schema(page_fields())
}

fn job_output_schema() -> Value {
    let snapshot = object_schema(snapshot_fields());
    let list = object_schema(json!({"jobs":{"type":"array","items":snapshot}}));
    let mut kill = snapshot_fields();
    kill["requested"] = json!({"type":"boolean"});
    let mut wait = page_fields();
    wait["reason"] = json!({"type":"string","enum":["exit","timeout","interrupted"]});
    let basic_wait = object_schema(wait.clone());
    wait["reason"] = json!({"const":"match"});
    wait["match_start"] = json!({"type":"integer"});
    wait["match_end"] = json!({"type":"integer"});
    json!({"oneOf":[list,snapshot,page_schema(),basic_wait,object_schema(wait),object_schema(kill)]})
}

pub fn page_json(
    snapshot: &JobSnapshot,
    page: &crate::log::LogPage,
    wait: Option<(crate::registry::WaitReason, Option<(usize, usize)>)>,
) -> Value {
    let mut value = snapshot.to_json();
    if let Some(obj) = value.as_object_mut() {
        obj.insert("output".into(), json!(page.output));
        obj.insert("offset".into(), json!(page.offset));
        obj.insert("next_offset".into(), json!(page.next_offset));
        obj.insert("dropped_bytes".into(), json!(page.dropped_bytes));
        obj.insert("has_more".into(), json!(page.has_more));
        obj.insert("eof".into(), json!(page.eof));
        if let Some((reason, hit)) = wait {
            obj.insert("reason".into(), json!(reason.as_str()));
            if reason == crate::registry::WaitReason::Match
                && let Some((start, end)) = hit
            {
                obj.insert("match_start".into(), json!(start));
                obj.insert("match_end".into(), json!(end));
            }
        }
    }
    value
}

fn format_job_list(jobs: &[JobSnapshot]) -> String {
    if jobs.is_empty() {
        return "No jobs".to_string();
    }
    jobs.iter()
        .map(|j| {
            format!(
                "{} [{}] {} {} output_bytes={}",
                j.id,
                j.status.as_str(),
                j.kind,
                j.label,
                j.output_bytes
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_job_snapshot(snapshot: &JobSnapshot) -> String {
    json!(snapshot.to_json()).to_string()
}

fn format_page(
    snapshot: &JobSnapshot,
    page: &crate::log::LogPage,
    wait: Option<(crate::registry::WaitReason, Option<(usize, usize)>)>,
) -> String {
    let mut header = format!(
        "job {} status={} offset={} next_offset={} has_more={} eof={}",
        snapshot.id,
        snapshot.status.as_str(),
        page.offset,
        page.next_offset,
        page.has_more,
        page.eof
    );
    if snapshot.status.is_terminal() {
        header.push_str(&format!(
            " exit_code={} signal={}",
            json!(snapshot.exit_code),
            json!(snapshot.signal)
        ));
    }
    if page.dropped_bytes > 0 || snapshot.output_incomplete {
        header.push_str(&format!(
            " dropped_bytes={} output_incomplete={}",
            page.dropped_bytes, snapshot.output_incomplete
        ));
    }
    if let Some((reason, hit)) = wait {
        header.push_str(&format!(" reason={}", reason.as_str()));
        if reason == crate::registry::WaitReason::Match
            && let Some((start, end)) = hit
        {
            header.push_str(&format!(" match={start}..{end}"));
        }
    }
    format!("{header}\n{}", page.output)
}
