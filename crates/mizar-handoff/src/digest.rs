//! 确定性硬事实提取器与 0-LLM 紧急交接构造器。
//!
//! 核心不变量：
//! 1. 已修改文件（`write`/`edit`）与关键命令（`bash`/`BashExecution`）由代码直接从事件流提取，
//!    多轮交接之间从结构化 `HandoffDigest` 直接滚动，严禁从自然语言摘要反向解析；
//! 2. 若封存切点落在当前未完成 turn 中途，钉住该 turn 的最新用户输入原话并附 `[seq #N]` 句柄；
//! 3. 物理溢出或弱端点连续无视强制工具时，纯本地构造最小紧急交接单（0 LLM 调用）。

use std::collections::{HashMap, HashSet};

use mizar_llm::ContentBlock;
use mizar_session::{HandoffDigest, PinnedInput, SessionEntry, SessionEvent};
use serde_json::Value;

use crate::guards::extract_raw_path;

const MAX_MODIFIED_FILES: usize = 64;
const MAX_COMMANDS_RUN: usize = 32;
const MAX_PINNED_INPUT_CHARS: usize = 2_000;
const MAX_COMMAND_PREVIEW_CHARS: usize = 140;

/// 若封存边界跨越未完成回合，钉住该回合最新的用户输入原文，防止新上下文偏离用户原意。
pub fn collect_active_turn_pinned_inputs(
    sealed_entries: &[SessionEntry],
    previous_pinned: &[PinnedInput],
) -> Vec<PinnedInput> {
    let last_user = sealed_entries
        .iter()
        .rev()
        .find(|e| matches!(e.event, SessionEvent::User { .. }));

    let Some(last_user) = last_user else {
        return previous_pinned.to_vec();
    };

    let SessionEvent::User { text, .. } = &last_user.event else {
        return previous_pinned.to_vec();
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return previous_pinned.to_vec();
    }

    let (pinned_text, truncated) = if trimmed.chars().count() > MAX_PINNED_INPUT_CHARS {
        let mut s: String = trimmed.chars().take(MAX_PINNED_INPUT_CHARS).collect();
        s.push_str("\n...(truncated)");
        (s, true)
    } else {
        (trimmed.to_string(), false)
    };

    vec![PinnedInput {
        seq: last_user.seq,
        text: pinned_text,
        truncated,
    }]
}

/// 从上一份 `HandoffDigest` + 本次被封存的 `sealed_entries` 中确定性提取硬事实。
pub fn build_handoff_digest(
    previous: &HandoffDigest,
    sealed_entries: &[SessionEntry],
    pinned_inputs: Vec<PinnedInput>,
) -> HandoffDigest {
    let mut modified_files: Vec<String> = previous.modified_files.clone();
    let mut modified_set: HashSet<String> = modified_files.iter().cloned().collect();
    let mut commands_run: Vec<String> = previous.commands_run.clone();

    let mut calls_by_id: HashMap<String, (String, Value)> = HashMap::new();
    for entry in sealed_entries {
        match &entry.event {
            SessionEvent::Assistant { blocks, .. } => {
                for b in blocks {
                    if let ContentBlock::ToolCall {
                        id,
                        name,
                        arguments,
                    } = b
                    {
                        let parsed =
                            serde_json::from_str::<Value>(arguments).unwrap_or(Value::Null);
                        calls_by_id.insert(id.clone(), (name.clone(), parsed));
                    }
                }
            }
            SessionEvent::ToolResult {
                tool_call_id,
                name,
                is_error,
                ..
            } => {
                let Some((call_name, args)) = calls_by_id.get(tool_call_id) else {
                    continue;
                };
                let effective_name = if call_name.is_empty() {
                    name.as_str()
                } else {
                    call_name.as_str()
                };
                match effective_name {
                    "write" | "edit" if !*is_error => {
                        if let Some(path) = extract_raw_path(args) {
                            let p = path.to_string();
                            if modified_set.insert(p.clone()) {
                                modified_files.push(p);
                            }
                        }
                    }
                    "bash" => {
                        if let Some(cmd) = args
                            .get("command")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            let line = format_command_digest(cmd, *is_error, None);
                            push_bounded_unique_tail(&mut commands_run, line, MAX_COMMANDS_RUN);
                        }
                    }
                    _ => {}
                }
            }
            SessionEvent::BashExecution {
                command,
                exit_code,
                cancelled,
                exclude_from_context,
                ..
            } if !*exclude_from_context => {
                let is_err = *cancelled || exit_code.is_some_and(|c| c != 0);
                let line = format_command_digest(command, is_err, *exit_code);
                push_bounded_unique_tail(&mut commands_run, line, MAX_COMMANDS_RUN);
            }
            _ => {}
        }
    }

    if modified_files.len() > MAX_MODIFIED_FILES {
        let drop_n = modified_files.len() - MAX_MODIFIED_FILES;
        modified_files.drain(..drop_n);
    }

    HandoffDigest {
        modified_files,
        commands_run,
        pinned_inputs,
    }
}

/// 0-LLM 紧急交接构造器：用于 HTTP 400 上下文物理溢出或弱模型无视强制 `handoff` 时的瞬间解卡。
/// 返回 `(title, tags, summary, next_step)`。
pub fn build_emergency_handoff_payload(
    segment_id: &str,
    sealed_entries: &[SessionEntry],
    digest: &HandoffDigest,
    reason: &str,
) -> (String, Vec<String>, String, Option<String>) {
    let last_user_preview = sealed_entries.iter().rev().find_map(|e| match &e.event {
        SessionEvent::User { text, .. } => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(
                    trimmed
                        .lines()
                        .next()
                        .unwrap_or(trimmed)
                        .chars()
                        .take(80)
                        .collect::<String>(),
                )
            }
        }
        _ => None,
    });

    let title = match &last_user_preview {
        Some(preview) => format!("Emergency seal: {preview}"),
        None => format!("Emergency seal ({segment_id})"),
    };
    let tags = vec!["emergency".to_owned(), "overflow".to_owned()];

    let mut summary = format!(
        "Context window was sealed deterministically without an LLM call ({reason}).\n\
         All raw history in this segment remains intact and readable via `read(\"session://current#{segment_id}\")`."
    );
    if !digest.modified_files.is_empty() {
        summary.push_str(&format!(
            "\nRecorded {} modified file(s) in <mizar-digest>.",
            digest.modified_files.len()
        ));
    }
    if !digest.commands_run.is_empty() {
        summary.push_str(&format!(
            "\nRecorded {} recent command(s) in <mizar-digest>.",
            digest.commands_run.len()
        ));
    }
    let next_step = Some(format!(
        "Review <mizar-digest> (and read \"session://current#{segment_id}\" if exact earlier details are needed), then continue fulfilling the pinned user request."
    ));

    (title, tags, summary, next_step)
}

fn format_command_digest(command: &str, is_error: bool, exit_code: Option<i32>) -> String {
    let first_line = command
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or(command.trim());
    let truncated: String = first_line.chars().take(MAX_COMMAND_PREVIEW_CHARS).collect();
    let suffix = if let Some(code) = exit_code {
        format!(" [exit={code}]")
    } else if is_error {
        " [error]".to_string()
    } else {
        " [ok]".to_string()
    };
    format!("`{truncated}`{suffix}")
}

fn push_bounded_unique_tail(vec: &mut Vec<String>, item: String, max_len: usize) {
    if vec.last().is_some_and(|last| last == &item) {
        return;
    }
    vec.push(item);
    if vec.len() > max_len {
        let drop_n = vec.len() - max_len;
        vec.drain(..drop_n);
    }
}
