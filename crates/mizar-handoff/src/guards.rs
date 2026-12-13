//! 统一 `write` 写前读守卫（收口 >50 行首读要求 + 压后陈旧整文件覆写拦截）。
//!
//! 挂载在 Cordis 的 `tools/pre-execute` 与 `tools/post-execute` waterfall 上，零侵入 `mizar-tools-coding`：
//! 1. **新建与小文件放行**：目标文件尚不存在，或已存在文件行数 `<= 50` 时允许直接 `write`；
//! 2. **已存在且超过 50 行的文件**：本会话尚未成功 `read` 过、或最近一次有效 `read`/`write`
//!    已被压缩出当前上下文（`seq < compacted_up_to_seq`）时，拦截整文件 `write` 并提示先 `read` 或改用 `edit`；
//! 3. **`edit` 与嵌套调用放行**：`edit` 自带精确上下文锚点匹配，始终放行（且不刷新整文件 `read` 状态）。

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use mizar_llm::ContentBlock;
use mizar_session::{Session, SessionEvent, SessionStore};
use mizar_tools::{PreExecuteDecision, ToolExecution};
use serde_json::Value;

const WRITE_GUARD_LINE_THRESHOLD: usize = 50;

#[derive(Debug, Default)]
struct SessionFileGuardState {
    /// 每个规范路径最近一次成功 `read` / `write` 的事件序号。
    last_read_seq: HashMap<PathBuf, u64>,
    /// 待与 `EVENT_SESSION_EVENT` 实际落盘序号对齐的近期工具调用。
    pending_calls: HashMap<String, PathBuf>,
}

impl SessionFileGuardState {
    fn record_seq(&mut self, canon: PathBuf, seq: u64) {
        self.last_read_seq
            .entry(canon)
            .and_modify(|prev| *prev = (*prev).max(seq))
            .or_insert(seq);
    }
}

#[derive(Debug, Default)]
pub struct FileGuardTracker {
    sessions: Mutex<HashMap<String, SessionFileGuardState>>,
}

fn normalize_tool_path(workspace: Option<&str>, raw_path: &str) -> PathBuf {
    let p = Path::new(raw_path);
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else if let Some(ws) = workspace {
        Path::new(ws).join(p)
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(p)
    };
    std::fs::canonicalize(&abs).unwrap_or(abs)
}

pub(crate) fn extract_raw_path(args: &Value) -> Option<&str> {
    args.get("path")
        .or_else(|| args.get("file_path"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with("session://"))
}

/// 流式统计文件行数是否严格超过 `threshold`，达到 `threshold + 1` 行时提前返回以保持 O(1) 内存。
fn file_exceeds_line_threshold(path: &Path, threshold: usize) -> bool {
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut buf = [0u8; 8192];
    let mut newlines = 0usize;
    let mut ends_with_newline = true;
    let mut has_any_bytes = false;

    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                has_any_bytes = true;
                for &b in &buf[..n] {
                    if b == b'\n' {
                        newlines += 1;
                        if newlines > threshold {
                            return true;
                        }
                    }
                }
                ends_with_newline = buf[n - 1] == b'\n';
            }
            Err(_) => return false,
        }
    }

    if !has_any_bytes {
        return false;
    }
    let total_lines = if ends_with_newline {
        newlines
    } else {
        newlines + 1
    };
    total_lines > threshold
}

fn rebuild(session: &Session, workspace: Option<&str>) -> SessionFileGuardState {
    // 锁内只提取必要的数据；解析参数和路径规范化均在两把锁外完成。
    let calls = session.with_all_entries(|log| {
        let mut pending = HashMap::new();
        let mut calls = Vec::new();
        for entry in log {
            match &entry.event {
                SessionEvent::Assistant { blocks, .. } => {
                    for block in blocks {
                        if let ContentBlock::ToolCall {
                            id,
                            name,
                            arguments,
                        } = block
                            && matches!(name.as_str(), "read" | "write")
                        {
                            pending.insert(id.as_str(), arguments.as_str());
                        }
                    }
                }
                SessionEvent::ToolResult {
                    tool_call_id,
                    is_error,
                    ..
                } => {
                    if let Some(args) = pending.remove(tool_call_id.as_str())
                        && !is_error
                    {
                        calls.push((args.to_owned(), entry.seq));
                    }
                }
                _ => {}
            }
        }
        calls
    });
    let mut state = SessionFileGuardState::default();
    for (args, seq) in calls {
        if let Ok(args) = serde_json::from_str::<Value>(&args)
            && let Some(path) = extract_raw_path(&args)
        {
            state.record_seq(normalize_tool_path(workspace, path), seq);
        }
    }
    state
}

pub(crate) struct FileAccess {
    session_id: String,
    raw_path: String,
    call_id: String,
}

impl FileAccess {
    pub(crate) fn from_execution(exec: &ToolExecution) -> Option<Self> {
        if exec.nested || !matches!(exec.name.as_str(), "read" | "write") {
            return None;
        }
        Some(Self {
            session_id: exec.session_id.as_ref()?.clone(),
            raw_path: extract_raw_path(&exec.args)?.to_owned(),
            call_id: exec.call_id.clone(),
        })
    }
}

impl FileGuardTracker {
    pub(crate) fn unload(&self, sid: &str) {
        self.sessions.lock().unwrap().remove(sid);
    }

    fn ensure_initialized(&self, session: &Session, workspace: Option<&str>) {
        if self.sessions.lock().unwrap().contains_key(&session.id) {
            return;
        }
        let state = rebuild(session, workspace);
        self.sessions
            .lock()
            .unwrap()
            .entry(session.id.clone())
            .or_insert(state);
    }
    pub fn new() -> Self {
        Self::default()
    }

    /// 由 `EVENT_SESSION_EVENT` 将工具写入会话后的真实 `Entry.seq` 回填至 `last_read_seq`。
    pub fn reconcile_tool_result_seq(&self, session_id: &str, tool_call_id: &str, actual_seq: u64) {
        if tool_call_id.is_empty() {
            return;
        }
        let mut guard = self.sessions.lock().unwrap();
        let Some(st) = guard.get_mut(session_id) else {
            return;
        };
        let Some(canon) = st.pending_calls.remove(tool_call_id) else {
            return;
        };
        st.record_seq(canon, actual_seq);
    }

    /// `tools/pre-execute`：拦截对未读或已被压出上下文的大文件（>50 行）执行整文件 `write`（`edit` 与嵌套调用放行）。
    pub fn check_pre_execute(
        &self,
        exec: &ToolExecution,
        sessions: &SessionStore,
    ) -> PreExecuteDecision {
        if exec.nested || exec.name != "write" {
            return PreExecuteDecision::allow();
        }
        let Some(sid) = exec.session_id.as_deref() else {
            return PreExecuteDecision::allow();
        };
        let Some(raw_path) = extract_raw_path(&exec.args) else {
            return PreExecuteDecision::allow();
        };
        let Some(session) = sessions.get(sid) else {
            return PreExecuteDecision::allow();
        };

        let header = session.header();
        let ws = header.cwd.or_else(|| sessions.default_cwd());
        let canon = normalize_tool_path(ws.as_deref(), raw_path);
        // 新建不存在的文件及 `<= 50` 行的小文件始终放行，只保护已存在大文件的整文件覆写
        if !canon.is_file() || !file_exceeds_line_threshold(&canon, WRITE_GUARD_LINE_THRESHOLD) {
            return PreExecuteDecision::allow();
        }

        let sealed_up_to = header.sealed_up_to_seq;
        self.ensure_initialized(&session, ws.as_deref());
        let last = self
            .sessions
            .lock()
            .unwrap()
            .get(sid)
            .and_then(|st| st.last_read_seq.get(&canon).copied());
        match last {
            None => PreExecuteDecision::deny(format!(
                "Refused whole-file overwrite on '{raw_path}' (existing file exceeds {WRITE_GUARD_LINE_THRESHOLD} lines): this file has not been read in the current session. Please call `read` on '{raw_path}' first before using `write`, or use `edit` for targeted replacements."
            )),
            Some(last_seq) if sealed_up_to.is_some_and(|c| last_seq < c) => {
                PreExecuteDecision::deny(format!(
                    "Refused whole-file overwrite on '{raw_path}': your earlier read (seq #{last_seq}) was sealed into an earlier handoff segment (sealed_up_to_seq #{}). Please call `read` on '{raw_path}' first before using `write`, or use `edit` for targeted replacements.",
                    sealed_up_to.unwrap_or(0)
                ))
            }
            Some(_) => PreExecuteDecision::allow(),
        }
    }

    pub(crate) fn record_access(&self, access: FileAccess, sessions: &SessionStore) {
        let Some(session) = sessions.get(&access.session_id) else {
            return;
        };
        let header = session.header();
        let ws = header.cwd.or_else(|| sessions.default_cwd());
        let canon = normalize_tool_path(ws.as_deref(), &access.raw_path);
        let approx_seq = session.last_seq().saturating_add(1);

        self.ensure_initialized(&session, ws.as_deref());
        let mut guard = self.sessions.lock().unwrap();
        let Some(st) = guard.get_mut(&access.session_id) else {
            return;
        };
        st.record_seq(canon.clone(), approx_seq);

        if !access.call_id.is_empty() {
            if st.pending_calls.len() >= 128 {
                st.pending_calls.clear();
            }
            st.pending_calls.insert(access.call_id, canon);
        }
    }
}
