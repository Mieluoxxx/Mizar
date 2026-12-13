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

const MAX_IDLE_SEAL_TAGS: usize = 4;
const MAX_IDLE_SEAL_TAG_LEN: usize = 24;
const MAX_IDLE_SEAL_TOPIC_CHARS: usize = 160;
const MAX_IDLE_SEAL_CONCLUSION_CHARS: usize = 600;
const MAX_IDLE_SEAL_SUMMARY_CHARS: usize = 1_200;

/// 0-LLM 闲置超时自动封段构造器：在新一轮用户输入落盘前确定性封存已冷缓存的旧历史，
/// 返回 `(title, tags, summary, next_step)`。
pub fn build_idle_seal_payload(
    segment_id: &str,
    sealed_entries: &[SessionEntry],
    digest: &HandoffDigest,
    idle_ms: u128,
    tokens_before: u64,
) -> (String, Vec<String>, String, Option<String>) {
    let last_user_text = sealed_entries.iter().rev().find_map(|e| match &e.event {
        SessionEvent::User { text, .. } => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then_some(trimmed)
        }
        _ => None,
    });

    let title = match last_user_text.and_then(|text| {
        text.lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map(|line| line.chars().take(80).collect::<String>())
    }) {
        Some(preview) => format!("Idle seal: {preview}"),
        None => format!("Idle seal ({segment_id})"),
    };

    let tags = build_idle_seal_tags(sealed_entries, digest);

    let user_turns = sealed_entries
        .iter()
        .filter(|e| matches!(e.event, SessionEvent::User { .. }))
        .count();
    let idle_str = format_idle_duration(idle_ms);

    let mut summary = format!(
        "Session idle for {idle_str}; sealed ~{tokens_before} est. tokens ({user_turns} turn(s)) deterministically without an LLM call (0-LLM).\n\
         Full raw history remains intact and readable via `read(\"session://current#{segment_id}\")`."
    );

    if let Some(user_text) = last_user_text {
        let collapsed = collapse_whitespace(user_text);
        if !collapsed.is_empty() {
            let topic = truncate_head_chars(&collapsed, MAX_IDLE_SEAL_TOPIC_CHARS);
            summary.push_str("\nLast user topic: ");
            summary.push_str(&topic);
        }
    }

    if let Some(conclusion) = extract_last_assistant_conclusion(sealed_entries) {
        summary.push_str("\nLast assistant conclusion:\n");
        summary.push_str(&conclusion);
    }

    if summary.chars().count() > MAX_IDLE_SEAL_SUMMARY_CHARS {
        summary = truncate_head_chars(&summary, MAX_IDLE_SEAL_SUMMARY_CHARS);
    }

    (title, tags, summary, None)
}

fn build_idle_seal_tags(sealed_entries: &[SessionEntry], digest: &HandoffDigest) -> Vec<String> {
    let mut tags = vec!["idle".to_owned()];
    let mut seen: HashSet<String> = HashSet::from(["idle".to_owned()]);
    let max_total_tags = 1 + MAX_IDLE_SEAL_TAGS;

    let mut push_path_tag = |raw_path: &str| -> bool {
        if tags.len() >= max_total_tags {
            return true;
        }
        if let Some(tag) = extract_module_tag(raw_path)
            && seen.insert(tag.clone())
        {
            tags.push(tag);
        }
        tags.len() >= max_total_tags
    };

    for path in &digest.modified_files {
        if push_path_tag(path) {
            return tags;
        }
    }

    for entry in sealed_entries {
        let SessionEvent::Assistant { blocks, .. } = &entry.event else {
            continue;
        };
        for block in blocks {
            if let ContentBlock::ToolCall {
                name, arguments, ..
            } = block
                && name == "read"
                && let Ok(val) = serde_json::from_str::<Value>(arguments)
                && let Some(raw_path) = extract_raw_path(&val)
                && push_path_tag(raw_path)
            {
                return tags;
            }
        }
    }

    tags
}

fn extract_module_tag(raw_path: &str) -> Option<String> {
    let trimmed = raw_path.trim().trim_start_matches('@');
    if trimmed.is_empty() || trimmed.contains("://") {
        return None;
    }
    let normalized = trimmed.replace('\\', "/");
    let is_abs =
        normalized.starts_with('/') || normalized.as_bytes().get(1).is_some_and(|&b| b == b':');
    let segments: Vec<&str> = normalized
        .split('/')
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
        .collect();
    if segments.is_empty() {
        return None;
    }

    // 优先识别 monorepo 容器目录（如 crates/<name>/...、packages/<name>/...）下的顶层模块名。
    for (idx, seg) in segments.iter().enumerate() {
        let lower = seg.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "crates" | "packages" | "apps" | "libs" | "services" | "modules" | "sdk"
        ) && idx + 1 < segments.len()
        {
            let candidate = segments[idx + 1];
            let stem = if idx + 2 == segments.len() {
                strip_file_extension(candidate)
            } else {
                candidate
            };
            if let Some(slug) = normalize_slug(stem) {
                return Some(slug);
            }
        }
    }

    let raw_candidate = if !is_abs {
        if segments.len() >= 2 {
            segments[0]
        } else {
            strip_file_extension(segments[0])
        }
    } else if segments.len() >= 2 {
        let parent = segments[segments.len() - 2];
        if matches!(
            parent.to_ascii_lowercase().as_str(),
            "src" | "lib" | "bin" | "tmp" | "var" | "home" | "users" | "etc"
        ) && segments.len() >= 3
        {
            segments[segments.len() - 3]
        } else {
            parent
        }
    } else {
        strip_file_extension(segments[0])
    };

    normalize_slug(raw_candidate)
}

fn strip_file_extension(name: &str) -> &str {
    match name.rsplit_once('.') {
        Some((stem, _)) if !stem.is_empty() => stem,
        _ => name,
    }
}

fn normalize_slug(raw: &str) -> Option<String> {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !out.is_empty() && !prev_dash {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= MAX_IDLE_SEAL_TAG_LEN {
            break;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    (!out.is_empty()).then_some(out)
}

fn format_idle_duration(idle_ms: u128) -> String {
    let total_mins = idle_ms / 60_000;
    if total_mins >= 24 * 60 {
        let days = total_mins / (24 * 60);
        let hours = (total_mins % (24 * 60)) / 60;
        if hours > 0 {
            format!("{days}d {hours}h")
        } else {
            format!("{days}d")
        }
    } else if total_mins >= 60 {
        let hours = total_mins / 60;
        let mins = total_mins % 60;
        if mins > 0 {
            format!("{hours}h {mins}m")
        } else {
            format!("{hours}h")
        }
    } else if total_mins > 0 {
        format!("{total_mins}m")
    } else {
        format!("{}s", idle_ms / 1_000)
    }
}

fn collapse_whitespace(text: &str) -> String {
    let mut out = String::new();
    for word in text.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

fn truncate_head_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let keep = max_chars.saturating_sub(3);
    let mut s: String = text.chars().take(keep).collect();
    s.push_str("...");
    s
}

fn extract_last_assistant_conclusion(sealed_entries: &[SessionEntry]) -> Option<String> {
    let full_text = sealed_entries.iter().rev().find_map(|entry| {
        let SessionEvent::Assistant { blocks, .. } = &entry.event else {
            return None;
        };
        let joined = blocks
            .iter()
            .filter_map(|b| b.as_text())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        (!joined.is_empty()).then_some(joined)
    })?;

    if full_text.chars().count() <= MAX_IDLE_SEAL_CONCLUSION_CHARS {
        return Some(full_text);
    }

    // 优先从末尾按自然段向前回溯收集结论段，保持语义完整。
    let paragraphs: Vec<&str> = full_text
        .split("\n\n")
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    let mut picked: Vec<&str> = Vec::new();
    let mut chars_used = 0usize;
    for para in paragraphs.iter().rev() {
        let p_len = para.chars().count();
        let sep = if picked.is_empty() { 0 } else { 2 };
        if chars_used + sep + p_len <= MAX_IDLE_SEAL_CONCLUSION_CHARS {
            picked.push(para);
            chars_used += sep + p_len;
        } else {
            break;
        }
    }
    if !picked.is_empty() {
        picked.reverse();
        return Some(picked.join("\n\n"));
    }

    // 单段超长时截取末尾窗口并附加省略前缀。
    let keep = MAX_IDLE_SEAL_CONCLUSION_CHARS.saturating_sub(3);
    let chars: Vec<char> = full_text.chars().collect();
    let start = chars.len().saturating_sub(keep);
    let tail: String = chars[start..].iter().collect();
    Some(format!("...{}", tail.trim_start()))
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
