//! 客户端纯展示格式化与摘要工具函数（参数/结果摘要、家目录缩写、Diff 统计、Token 格式化等）。
//!
//! 迁移自 `mizar-tui-ui/src/app.rs`，供 TUI 与 Merak 共用。

use crate::{ui_format, ui_text};
use std::fmt::Write as _;

use serde_json::Value;
use unicode_width::UnicodeWidthChar;

use crate::types::ToolExtraMeta;

pub const MAX_ARGS_SUMMARY_COLS: usize = 512;
pub const MAX_PREVIEW_LINE_COLS: usize = 240;

pub fn short_id(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

pub fn format_tokens(count: u64) -> String {
    if count >= 1_000_000 {
        format!("{:.1}M", count as f64 / 1_000_000.0)
    } else if count >= 1_000 {
        format!("{:.1}k", count as f64 / 1_000.0)
    } else {
        count.to_string()
    }
}

pub fn truncate_display(s: &str, max_cols: usize) -> String {
    truncate_display_chars(s.chars(), max_cols)
}

pub fn truncate_display_chars(chars: impl Iterator<Item = char>, max_cols: usize) -> String {
    let mut out = String::new();
    let mut width = 0usize;
    for ch in chars {
        let ch = if ch == '\n' || ch == '\r' { ' ' } else { ch };
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if width + w > max_cols.saturating_sub(1) {
            out.push('…');
            return out;
        }
        out.push(ch);
        width += w;
    }
    out
}

pub fn single_line_text(s: &str) -> String {
    s.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_home_prefix_boundary(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, '"' | '\'' | '=' | '(' | ',' | ':' | ';' | '`')
}

fn is_home_suffix_boundary(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '/' | '\\' | '"' | '\'' | ')' | ',' | ':' | ';' | '&' | '|' | '`'
        )
}

/// 将文本中的用户家目录绝对路径缩写为 `~`（带边界检查，避免误替换同前缀用户名路径）。
pub fn abbreviate_home_with(text: &str, home: Option<&str>) -> String {
    let Some(raw_home) = home else {
        return text.to_string();
    };
    let home_trimmed = raw_home.trim_end_matches(['/', '\\']);
    if home_trimmed.is_empty() || home_trimmed == "/" {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut pos = 0usize;
    while pos < text.len() {
        let Some(rel) = text[pos..].find(home_trimmed) else {
            out.push_str(&text[pos..]);
            break;
        };
        let match_start = pos + rel;
        let match_end = match_start + home_trimmed.len();
        out.push_str(&text[pos..match_start]);

        let left_ok = match_start == 0
            || text[..match_start]
                .chars()
                .next_back()
                .is_some_and(is_home_prefix_boundary);
        let right_ok = match_end == text.len()
            || text[match_end..]
                .chars()
                .next()
                .is_some_and(is_home_suffix_boundary);

        if left_ok && right_ok {
            out.push('~');
            pos = match_end;
        } else if let Some(ch) = text[match_start..].chars().next() {
            out.push(ch);
            pos = match_start + ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

/// 使用当前系统家目录将路径或命令中的 `$HOME` 缩写为 `~`。
pub fn abbreviate_home_path(text: &str) -> String {
    let home = dirs::home_dir();
    abbreviate_home_with(text, home.as_deref().and_then(std::path::Path::to_str))
}

/// 判断是否为只读/检索/发现类工具（`Done` 态在默认折叠模式下单行收口）。
pub fn is_read_only_compact_tool(name: &str) -> bool {
    matches!(
        name,
        "read"
            | "grep"
            | "find"
            | "tool_search"
            | "list_mcp_resources"
            | "list_mcp_resource_templates"
            | "read_mcp_resource"
    )
}

pub fn bash_scope_label(exclude_from_context: bool) -> &'static str {
    if exclude_from_context {
        ui_text("仅本地", "local only")
    } else {
        ui_text("已入上下文", "in context")
    }
}

pub fn bash_inline_meta(
    exclude_from_context: bool,
    exit_code: Option<i32>,
    cancelled: bool,
) -> String {
    let scope = bash_scope_label(exclude_from_context);
    if cancelled {
        ui_format!("{scope} · 已取消", "{scope} · cancelled")
    } else if let Some(code) = exit_code
        && code != 0
    {
        ui_format!("{scope} · 退出码 {code}", "{scope} · exit {code}")
    } else {
        scope.to_string()
    }
}

pub fn format_bash_display(output: &str, exit_code: Option<i32>, cancelled: bool) -> String {
    let mut display = if output.trim().is_empty() {
        "(no output)".to_string()
    } else {
        output.to_string()
    };
    if cancelled {
        display.push_str("\n\nCommand aborted");
    } else if let Some(code) = exit_code
        && code != 0
    {
        let _ = write!(display, "\n\nCommand exited with code {code}");
    }
    display
}

/// 判断工具的主要参数是否为路径（窄宽度时优先保留首部前缀与尾部文件名）。
pub fn is_path_arg_tool(name: &str) -> bool {
    matches!(name, "read" | "edit" | "write" | "read_mcp_resource")
}

fn is_diff_header(line: &str) -> bool {
    line.starts_with("+++ ") || line.starts_with("--- ")
}

pub fn count_diff_stats(diff: &str) -> (usize, usize) {
    let mut adds = 0usize;
    let mut dels = 0usize;
    for line in diff.lines() {
        if is_diff_header(line) {
            continue;
        }
        if line.starts_with('+') {
            adds += 1;
        } else if line.starts_with('-') {
            dels += 1;
        }
    }
    (adds, dels)
}

pub fn format_diff_stat(adds: usize, dels: usize) -> Option<String> {
    if adds == 0 && dels == 0 {
        None
    } else {
        Some(format!("+{adds} -{dels}"))
    }
}

fn plural_unit(count: usize, singular: &str, plural: &str) -> String {
    if count == 1 {
        format!("1 {singular}")
    } else {
        format!("{count} {plural}")
    }
}

pub fn clean_bash_output_lines(content: &str, keep_error_footer: bool) -> Vec<&str> {
    bash_output_lines(content, keep_error_footer).collect()
}

fn bash_output_lines(
    content: &str,
    keep_error_footer: bool,
) -> impl DoubleEndedIterator<Item = &str> {
    content.lines().map(str::trim_end).filter(move |line| {
        let t = line.trim();
        if t.is_empty()
            || t == "(no output)"
            || t.starts_with("[Showing lines ")
            || t.starts_with("[Showing last ")
        {
            return false;
        }
        if !keep_error_footer
            && (t == "Command aborted"
                || t.starts_with("Command timed out after ")
                || t.starts_with("Command exited with code "))
        {
            return false;
        }
        true
    })
}

fn value_inline(val: &Value) -> String {
    match val {
        Value::String(s) => single_line_text(s),
        other => other.to_string(),
    }
}

/// 为展开态解析完整参数与附带脚本/写入正文。
pub fn format_expanded_tool_args(
    name: &str,
    args_summary: &str,
    extra: Option<&ToolExtraMeta>,
) -> (String, Vec<String>) {
    let Some(raw) = extra
        .map(|e| e.full_args.trim())
        .filter(|s| !s.is_empty() && *s != "{}")
    else {
        return (args_summary.to_string(), Vec::new());
    };

    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(raw) else {
        return (single_line_text(raw), Vec::new());
    };

    let other_args = |shown: &[&str]| -> Vec<String> {
        map.iter()
            .filter(|(key, _)| !shown.contains(&key.as_str()))
            .map(|(key, value)| format!("{key}={value}"))
            .collect()
    };
    if name == "bash"
        && let Some(cmd) = map.get("command").and_then(Value::as_str)
    {
        if cmd.contains('\n') {
            let mut extra_lines: Vec<String> = cmd
                .lines()
                .enumerate()
                .map(|(i, line)| {
                    if i == 0 {
                        format!("$ {line}")
                    } else {
                        format!("  {line}")
                    }
                })
                .collect();
            let first = single_line_text(cmd.lines().next().unwrap_or(""));
            extra_lines.extend(other_args(&["command"]));
            return (first, extra_lines);
        }
        return (cmd.trim().to_string(), other_args(&["command"]));
    }

    if name == "codemode"
        && let Some(code) = map.get("code").and_then(Value::as_str)
    {
        let n = code.lines().count().max(1);
        let mut extra_lines: Vec<String> = code.lines().map(ToString::to_string).collect();
        extra_lines.extend(other_args(&["code"]));
        return (format!("{n} lines"), extra_lines);
    }

    if name == "write"
        && let Some(path) = map.get("path").and_then(Value::as_str)
    {
        let mut extra_lines: Vec<String> = map
            .get("content")
            .and_then(Value::as_str)
            .map(|c| c.lines().map(ToString::to_string).collect())
            .unwrap_or_default();
        extra_lines.extend(other_args(&["path", "content"]));
        return (path.to_string(), extra_lines);
    }

    if name == "edit"
        && let Some(path) = map.get("path").and_then(Value::as_str)
    {
        return (path.to_string(), other_args(&["path"]));
    }

    if map.len() == 1
        && let Some(val) = map.values().next()
    {
        return (value_inline(val), Vec::new());
    }
    let pairs: Vec<String> = map
        .iter()
        .map(|(k, v)| format!("{k}={}", value_inline(v)))
        .collect();
    (pairs.join(", "), Vec::new())
}

pub fn summarize_tool_args(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "{}" {
        return String::new();
    }
    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) {
        if let Some(code) = map.get("code").and_then(Value::as_str) {
            let n = code.lines().count().max(1);
            let first = single_line_text(code.lines().next().unwrap_or(""));
            let summary = abbreviate_home_path(&format!("{n} lines: {first}"));
            return truncate_display(&summary, MAX_ARGS_SUMMARY_COLS);
        }
        if let (Some(pat), Some(path_val)) = (map.get("pattern"), map.get("path")) {
            let pat_s = value_inline(pat);
            let path_s = abbreviate_home_path(&value_inline(path_val));
            let combined = if path_s.is_empty() || path_s == "." {
                pat_s
            } else {
                format!("{pat_s} in {path_s}")
            };
            return truncate_display(&combined, MAX_ARGS_SUMMARY_COLS);
        }
        for priority_key in [
            "path", "file", "command", "query", "pattern", "uri", "server", "name",
        ] {
            if let Some(val) = map.get(priority_key) {
                let mut text = abbreviate_home_path(&value_inline(val));
                if priority_key == "path"
                    && map.get("edits").is_none()
                    && map.get("content").is_none()
                {
                    let off = map.get("offset").and_then(Value::as_u64);
                    let lim = map.get("limit").and_then(Value::as_u64);
                    text = match (off, lim) {
                        (Some(o), Some(l)) => {
                            format!("{text}:{o}-{}", o.saturating_add(l.saturating_sub(1)))
                        }
                        (Some(o), None) => format!("{text}:{o}+"),
                        (None, Some(l)) => format!("{text}:1-{l}"),
                        (None, None) => text,
                    };
                }
                return truncate_display(&text, MAX_ARGS_SUMMARY_COLS);
            }
        }
        let pairs: Vec<String> = map
            .iter()
            .take(3)
            .map(|(k, v)| format!("{k}={}", abbreviate_home_path(&value_inline(v))))
            .collect();
        return truncate_display(&pairs.join(", "), MAX_ARGS_SUMMARY_COLS);
    }
    let cleaned = abbreviate_home_path(&single_line_text(trimmed));
    truncate_display(&cleaned, MAX_ARGS_SUMMARY_COLS)
}

fn preview_head<'a>(lines: impl Iterator<Item = &'a str>, limit: usize) -> String {
    lines
        .take(limit)
        .map(|line| truncate_display(line, MAX_PREVIEW_LINE_COLS))
        .collect::<Vec<_>>()
        .join("\n")
}

fn preview_tail<'a>(lines: impl DoubleEndedIterator<Item = &'a str>, limit: usize) -> String {
    let mut tail: Vec<_> = lines
        .rev()
        .take(limit)
        .map(|line| truncate_display(line, MAX_PREVIEW_LINE_COLS))
        .collect();
    tail.reverse();
    tail.join("\n")
}

fn nonempty_lines(content: &str) -> impl DoubleEndedIterator<Item = &str> {
    content
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.is_empty())
}

fn format_limited_count(
    details: Option<&Value>,
    key: &str,
    singular: &str,
    plural: &str,
) -> Option<String> {
    let d = details?;
    let count = d.get(key)?.as_u64()?;
    if count == 0 {
        return Some(format!("0 {plural}"));
    }
    if d.get("limit_reached").and_then(Value::as_bool) == Some(true) {
        return Some(format!("{count}+ {plural}"));
    }
    Some(plural_unit(count as usize, singular, plural))
}

pub fn summarize_live_preview(preview: &str) -> String {
    preview_tail(nonempty_lines(preview), 2)
}

pub fn extract_inline_meta(
    name: &str,
    content: &str,
    details: Option<&Value>,
    is_error: bool,
) -> Option<String> {
    if is_error {
        if name == "bash"
            && let Some(d) = details
        {
            if d.get("cancelled").and_then(Value::as_bool) == Some(true) {
                return Some("cancelled".to_string());
            }
            if d.get("timed_out").and_then(Value::as_bool) == Some(true) {
                return Some("timeout".to_string());
            }
            if let Some(code) = d.get("exit_code").and_then(Value::as_i64)
                && code != 0
            {
                return Some(format!("exit {code}"));
            }
        }
        return None;
    }

    match name {
        "read" => {
            if let Some(d) = details
                && let Some(total) = d.get("total_lines").and_then(Value::as_u64)
            {
                if total == 0 {
                    return Some("empty".to_string());
                }
                let start = d.get("start_line").and_then(Value::as_u64).unwrap_or(1);
                let end = d.get("end_line").and_then(Value::as_u64).unwrap_or(total);
                let truncated = d.get("truncated").and_then(Value::as_bool).unwrap_or(false);
                if truncated || start > 1 || end < total {
                    return Some(format!("L{start}-{end}/{total}"));
                }
                return Some(plural_unit(total as usize, "line", "lines"));
            }
            if let Some(d) = details
                && d.get("has_more").and_then(Value::as_bool) == Some(true)
                && let Some(start) = d.get("start_line").and_then(Value::as_u64)
                && let Some(end) = d.get("end_line").and_then(Value::as_u64)
            {
                return Some(format!("L{start}-{end}+"));
            }
            if content.trim().is_empty() || content.trim() == "(empty file)" {
                Some("empty".to_string())
            } else {
                Some(plural_unit(content.lines().count(), "line", "lines"))
            }
        }
        "read_mcp_resource" | "list_mcp_resources" | "list_mcp_resource_templates" => {
            if content.trim().is_empty() {
                Some("empty".to_string())
            } else {
                Some(plural_unit(content.lines().count(), "line", "lines"))
            }
        }
        "grep" => {
            if let Some(meta) = format_limited_count(details, "matches", "match", "matches") {
                return Some(meta);
            }
            if content.trim_start().starts_with("No matches") {
                Some("0 matches".to_string())
            } else if !content.trim().is_empty() {
                Some(plural_unit(content.lines().count(), "line", "lines"))
            } else {
                None
            }
        }
        "find" => {
            if let Some(meta) = format_limited_count(details, "count", "file", "files") {
                return Some(meta);
            }
            if content.trim_start().starts_with("No files found") {
                Some("0 files".to_string())
            } else if !content.trim().is_empty() {
                let n = content.lines().filter(|l| !l.trim().is_empty()).count();
                Some(plural_unit(n, "file", "files"))
            } else {
                None
            }
        }
        "tool_search" => details
            .and_then(|d| d.get("loaded"))
            .and_then(Value::as_array)
            .map(|arr| format!("{} loaded", arr.len())),
        "edit" => details
            .and_then(|d| d.get("diff"))
            .and_then(Value::as_str)
            .and_then(|diff| {
                let (adds, dels) = count_diff_stats(diff);
                format_diff_stat(adds, dels)
            }),
        "write" => details
            .and_then(|d| d.get("lines"))
            .and_then(Value::as_u64)
            .map(|n| plural_unit(n as usize, "line", "lines")),
        "bash" => {
            let count = bash_output_lines(content, false).count();
            if count > 2 {
                Some(plural_unit(count, "line", "lines"))
            } else {
                None
            }
        }
        "codemode" => {
            let calls = details?.get("nested_calls")?.as_array()?;
            if calls.is_empty() {
                return None;
            }
            let count = calls.len();
            let failed = calls
                .iter()
                .filter(|c| matches!(c["status"].as_str(), Some("failed" | "✗")))
                .count();
            let meta = plural_unit(count, "call", "calls");
            Some(if failed == 0 {
                meta
            } else {
                ui_format!("{count} 次调用，{failed} 次失败", "{meta}, {failed} failed")
            })
        }
        _ => None,
    }
}

pub const CODEMODE_FAILURE_LINES: usize = 16;

/// Leave room for both the label and the last value of a long log line.
pub fn truncate_middle_display(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if text
        .chars()
        .filter_map(UnicodeWidthChar::width)
        .sum::<usize>()
        <= width
    {
        return text.to_owned();
    }
    if width < 3 {
        return truncate_display(text, width);
    }
    let left = width * 2 / 3;
    let mut head = truncate_display(text, left + 1);
    let tail = truncate_display_chars(text.chars().rev(), width - left);
    // Both slices include an ellipsis at the cut. Keep only the first one.
    head.extend(tail.chars().rev().skip(1));
    head
}

/// Live events have lengths so script text cannot masquerade as a section heading.
fn codemode_failure_preview(content: &str, details: Option<&Value>) -> Option<String> {
    let body = content
        .strip_prefix("[ERROR ")
        .and_then(|s| s.split_once('\n'))
        .map_or(content, |(_, body)| body);
    let lines: Vec<_> = body.lines().collect();
    let (summary, error, logs) =
        if let Some(layout) = details.and_then(|v| v.get("failure_sections")) {
            let count = |key: &str| usize::try_from(layout.get(key)?.as_u64()?).ok();
            let (summary, rest) = lines.split_at_checked(count("summary_lines")?)?;
            // Each subsequent section starts with a blank line and a heading.
            let (error, rest) = rest.get(2..)?.split_at_checked(count("error_lines")?)?;
            let logs = match count("output_lines")? {
                0 => &[][..],
                n => rest.get(2..)?.get(..n)?,
            };
            (summary, error, logs)
        } else {
            // JSONL replay and older runtimes only have the plain-text receipt.
            let start = lines.iter().position(|l| *l == "Script error:")?;
            let rest = &lines[start + 1..];
            let rest = match rest.last() {
                Some(line) if line.starts_with("[Truncated") => &rest[..rest.len() - 1],
                _ => rest,
            };
            let end = rest
                .windows(2)
                .position(|pair| pair == ["", "Full script error:"])
                .unwrap_or(rest.len());
            let rest = &rest[..end];
            let (error, logs) = rest
                .windows(2)
                .position(|pair| pair == ["", "Script output:"])
                .map_or((rest, &[][..]), |i| (&rest[..i], &rest[i + 2..]));
            (&lines[..start], error, logs)
        };
    let nonempty = |s: &&str| !s.trim().is_empty();
    let error: Vec<_> = error.iter().copied().filter(nonempty).collect();
    let logs: Vec<_> = logs.iter().copied().filter(nonempty).collect();
    let clip = |s: &str| truncate_middle_display(s, MAX_PREVIEW_LINE_COLS);
    // Keep three summary lines, the error and up to five recent logs. Reuse spare
    // rows for the stack, older output and finally the individual nested calls.
    let available = CODEMODE_FAILURE_LINES - 1 - usize::from(!logs.is_empty());
    let error_rows = error.len().min(available - 3 - logs.len().min(5));
    let log_rows = logs.len().min(available - 3 - error_rows);
    let mut out: Vec<_> = summary
        .iter()
        .copied()
        .filter(nonempty)
        .take(available - error_rows - log_rows)
        .map(clip)
        .collect();
    out.push("Script error:".into());
    let omitted = error.len() > error_rows;
    out.extend(
        error
            .into_iter()
            .take(error_rows - usize::from(omitted))
            .map(clip),
    );
    if omitted {
        out.push(ui_text("⋯ 已省略部分错误信息", "... error details omitted").to_string());
    }
    if !logs.is_empty() {
        let skip = logs.len() - log_rows;
        out.push(if skip == 0 {
            "Script output:".into()
        } else {
            ui_format!(
                "Script output:（已折叠前 {} 行）",
                "Script output: ({} earlier lines folded)",
                skip
            )
        });
        out.extend(logs.into_iter().skip(skip).map(clip));
    }
    Some(out.join("\n"))
}

pub fn summarize_tool_result(
    name: &str,
    content: &str,
    details: Option<&Value>,
    is_error: bool,
) -> String {
    if is_error {
        if name == "codemode"
            && content.lines().nth(CODEMODE_FAILURE_LINES).is_some()
            && let Some(preview) = codemode_failure_preview(content, details)
        {
            return preview;
        }
        if name == "bash" {
            let tail = preview_tail(bash_output_lines(content, true), 4);
            return if tail.is_empty() {
                preview_tail(nonempty_lines(content), 4)
            } else {
                tail
            };
        }
        return preview_head(content.lines().filter(|l| !l.trim().is_empty()), 4);
    }

    match name {
        "write" => String::new(),
        "edit" => details
            .and_then(|d| d.get("diff"))
            .and_then(Value::as_str)
            .map(|diff| {
                preview_head(
                    diff.lines()
                        .filter(|l| !is_diff_header(l) && l.starts_with(['+', '-'])),
                    8,
                )
            })
            .unwrap_or_default(),
        "bash" => preview_tail(bash_output_lines(content, false), 2),
        "codemode" => {
            let mut out = Vec::new();
            if let Some(calls) = details
                .and_then(|d| d.get("nested_calls"))
                .and_then(Value::as_array)
                && !calls.is_empty()
            {
                let mut line = calls
                    .iter()
                    .take(3)
                    .map(|c| {
                        let status = match c.get("status").and_then(Value::as_str) {
                            Some("succeeded") => "✓",
                            Some("failed") => "✗",
                            Some("unconfirmed") => "?",
                            Some(status) => status,
                            None => "?",
                        };
                        let cname = c.get("name").and_then(Value::as_str).unwrap_or("?");
                        format!("{status} {cname}")
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                if calls.len() > 3 {
                    let _ = write!(line, " … ({} calls)", calls.len());
                }
                out.push(truncate_display(&line, MAX_PREVIEW_LINE_COLS));
            }
            for l in content.lines().filter(|l| {
                let t = l.trim();
                !t.is_empty()
                    && !t.starts_with("Nested tool calls:")
                    && !t.starts_with("[Truncated to ")
            }) {
                if out.len() >= 2 {
                    break;
                }
                out.push(truncate_display(l, MAX_PREVIEW_LINE_COLS));
            }
            out.join("\n")
        }
        _ => preview_head(content.lines().filter(|l| !l.trim().is_empty()), 2),
    }
}
