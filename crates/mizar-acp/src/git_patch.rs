//! ACP v2 结构化文件差异与绝对路径 `git_patch` 生成器。
//!
//! 遵循 ACP v2 Diff 规范：所有路径均为原生绝对路径、不带 Git 默认 `a/` `b/` 前缀，
//! 单 patch 上限 1 MiB，前 8000 字节含 NUL 字节时按二进制文件处理并省略文本 patch。

use std::path::Path;

use agent_client_protocol::v2::schema;
use similar::TextDiff;

pub const DIFF_PATCH_MAX_BYTES: usize = 1024 * 1024;
const BINARY_PROBE_LENGTH: usize = 8000;
const NO_NEWLINE_MARKER: &str = "\\ No newline at end of file";
const REGULAR_FILE_MODE: &str = "100644";
const CONTEXT_RADIUS: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileChangeOp {
    Add,
    Modify,
    Delete,
}

/// 根据操作类型与变更前后文本构建 ACP v2 `Diff`。
pub fn build_v2_diff(
    op: FileChangeOp,
    abs_path: &Path,
    old_content: Option<&str>,
    new_content: Option<&str>,
) -> schema::Diff {
    let path = schema::AbsolutePath::new(abs_path.to_path_buf());
    let is_binary = old_content.is_some_and(looks_binary) || new_content.is_some_and(looks_binary);

    let file_type = if is_binary {
        schema::DiffFileType::Binary
    } else {
        schema::DiffFileType::Text
    };

    let change = match op {
        FileChangeOp::Add => schema::DiffChange::add(path).file_type(file_type),
        FileChangeOp::Modify => schema::DiffChange::modify(path).file_type(file_type),
        FileChangeOp::Delete => schema::DiffChange::delete(path).file_type(file_type),
    };

    let patch_text = if is_binary {
        None
    } else {
        let abs_str = abs_path.display().to_string();
        match op {
            FileChangeOp::Add => new_content.and_then(|text| create_added_patch(&abs_str, text)),
            FileChangeOp::Delete => {
                old_content.and_then(|text| create_deleted_patch(&abs_str, text))
            }
            FileChangeOp::Modify => match (old_content, new_content) {
                (Some(old), Some(new)) => create_modify_patch(&abs_str, old, new),
                _ => None,
            },
        }
    };

    let mut diff = schema::Diff::new(vec![change]);
    if let Some(text) = patch_text {
        diff = diff.with_patch(schema::DiffPatch::new(text));
    }
    diff
}

fn looks_binary(text: &str) -> bool {
    let probe_len = text.len().min(BINARY_PROBE_LENGTH);
    text.as_bytes()[..probe_len].contains(&0)
}

fn limited(patch: String) -> Option<String> {
    (patch.len() <= DIFF_PATCH_MAX_BYTES).then_some(patch)
}

fn quote_git_path(path: &str) -> String {
    let needs_quotes = path
        .bytes()
        .any(|b| b < 0x20 || b == 0x7f || b == b'"' || b == b'\\' || b == b' ' || b == b'\t');
    if !needs_quotes {
        return path.to_owned();
    }
    let mut out = String::with_capacity(path.len() + 2);
    out.push('"');
    for byte in path.bytes() {
        match byte {
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            b if b < 0x20 || b == 0x7f => out.push_str(&format!("\\{:03o}", b)),
            b => out.push(b as char),
        }
    }
    out.push('"');
    out
}

fn create_added_patch(abs_path: &str, text: &str) -> Option<String> {
    let quoted = quote_git_path(abs_path);
    if text.is_empty() {
        return limited(format!(
            "diff --git {quoted} {quoted}\nnew file mode {REGULAR_FILE_MODE}\n"
        ));
    }
    create_whole_file_patch(&quoted, text, true)
}

fn create_deleted_patch(abs_path: &str, text: &str) -> Option<String> {
    let quoted = quote_git_path(abs_path);
    if text.is_empty() {
        return limited(format!(
            "diff --git {quoted} {quoted}\ndeleted file mode {REGULAR_FILE_MODE}\n"
        ));
    }
    create_whole_file_patch(&quoted, text, false)
}

fn create_whole_file_patch(quoted: &str, text: &str, added: bool) -> Option<String> {
    let ends_with_newline = text.ends_with('\n');
    let body = text.strip_suffix('\n').unwrap_or(text);
    let lines: Vec<&str> = body.split('\n').collect();
    let count = lines.len();
    let range = if count == 1 {
        "1".to_owned()
    } else {
        format!("1,{count}")
    };
    let sign = if added { '+' } else { '-' };
    let mut out = String::new();
    out.push_str(&format!("diff --git {quoted} {quoted}\n"));
    out.push_str(&format!(
        "{} file mode {REGULAR_FILE_MODE}\n",
        if added { "new" } else { "deleted" }
    ));
    if added {
        out.push_str("--- /dev/null\n");
        out.push_str(&format!("+++ {quoted}\n"));
        out.push_str(&format!("@@ -0,0 +{range} @@\n"));
    } else {
        out.push_str(&format!("--- {quoted}\n"));
        out.push_str("+++ /dev/null\n");
        out.push_str(&format!("@@ -{range} +0,0 @@\n"));
    }
    for line in lines {
        out.push(sign);
        out.push_str(line);
        out.push('\n');
    }
    if !ends_with_newline {
        out.push_str(NO_NEWLINE_MARKER);
        out.push('\n');
    }
    limited(out)
}

fn create_modify_patch(abs_path: &str, old: &str, new: &str) -> Option<String> {
    if old == new {
        return None;
    }
    let quoted = quote_git_path(abs_path);
    let diff = TextDiff::from_lines(old, new);
    let unified = diff
        .unified_diff()
        .context_radius(CONTEXT_RADIUS)
        .header(&quoted, &quoted)
        .to_string();
    if unified.is_empty() {
        return None;
    }
    limited(format!("diff --git {quoted} {quoted}\n{unified}"))
}
