//! 会话日志（对应 `NamiDSH/packages/session`）。
//!
//! 会话 = 一条只追加的事件日志。发给模型的消息列表是从日志「推导」出来的。
//! 支持可选的持久化后端（`SessionPersistence`）、上下文压缩（`Compaction`）
//! 以及同源承载 `LogOnly` 审计/轨迹事件。

pub mod model;
pub mod persistence;

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use cordis::{BoxFuture, Cleanup, Context, CordisError, Service};
use mizar_llm::{ContentBlock, Message, ReasoningEffort, now_millis};
use uuid::Uuid;

pub use model::{
    CompactionDigest, CwdPatch, EntryVisibility, HistoryMessage, HistoryPage, LoadedSession,
    PinnedInput, PrunedToolResult, SESSION_FORMAT_VERSION, SessionCreateOptions, SessionEntry,
    SessionEvent, SessionHeader, SessionHeaderPatch, SessionListQuery, SessionSelection,
    SessionTraceEvent, TitlePatch, TitleSource, TitleSourcePatch, TraceSeverity,
    derive_session_title,
};
pub use persistence::{
    PersistenceError, PersistenceResult, SERVICE_SESSION_PERSISTENCE, SessionPersistence,
    SessionPersistenceContextExt, SessionPersistenceHandle,
};

pub const ENVIRONMENT_CONTEXT_SOURCE: &str = "environment-context";

pub const EVENT_SESSION_EVENT: &str = "session/event";
pub const EVENT_SESSION_CREATED: &str = "session/created";
pub const EVENT_SESSION_LOADED: &str = "session/loaded";
pub const EVENT_SESSION_UNLOADED: &str = "session/unloaded";
pub const EVENT_SESSION_TITLE_UPDATED: &str = "session/title-updated";

#[derive(Clone)]
pub struct SessionEventPayload {
    pub session: Arc<Session>,
    pub entry: SessionEntry,
}

#[derive(Clone)]
pub struct SessionCreatedPayload {
    pub session: Arc<Session>,
}

#[derive(Clone)]
pub struct SessionLoadedPayload {
    pub session: Arc<Session>,
}

#[derive(Clone)]
pub struct SessionUnloadedPayload {
    pub session_id: String,
}

#[derive(Clone)]
pub struct SessionTitleUpdatedPayload {
    pub session: Arc<Session>,
    pub title: Option<String>,
    pub title_source: Option<TitleSource>,
}

struct SessionInner {
    retired: bool,
    header: SessionHeader,
    log: Vec<SessionEntry>,
    min_last_seq: u64,
    surface_indices: Vec<usize>,
    latest_compaction: Option<(usize, u64)>,
    // 与 surface_indices 错开一格，保留尾部前的一格可放检查点，回选边界无需搬动尾部。
    window_indices: Vec<usize>,
    window_start: usize,
    pruned_map: HashMap<u64, String>,
    latest_selection: Option<SessionSelection>,
    active_tools: Option<Vec<String>>,
    latest_env_seq: Option<u64>,
    other_notice_seqs: HashMap<String, u64>,
    visible_version: u64,
    title_input_count: usize,
}

impl SessionInner {
    fn visible_indices(&self) -> &[usize] {
        if self.latest_compaction.is_some() {
            &self.window_indices[self.window_start..]
        } else {
            &self.surface_indices
        }
    }

    fn set_window(&mut self, start: usize, checkpoint: usize) {
        if self.window_start > 0 {
            self.window_indices[self.window_start] = self.surface_indices[self.window_start - 1];
        }
        self.window_indices[start] = checkpoint;
        self.window_start = start;
    }

    fn push(&mut self, entry: SessionEntry) {
        let idx = self.log.len();
        if let SessionEvent::Compaction { first_kept_seq, .. } = entry.event {
            let start = self
                .surface_indices
                .partition_point(|&i| self.log[i].seq < first_kept_seq);
            self.set_window(start, idx);
            self.latest_compaction = Some((idx, first_kept_seq));
            self.visible_version = entry.seq;
        } else if entry.is_surface() {
            self.surface_indices.push(idx);
            self.window_indices.push(idx);
            if let Some((checkpoint, boundary)) = self.latest_compaction
                && entry.seq < boundary
            {
                self.set_window(self.surface_indices.len(), checkpoint);
            }
        }
        match &entry.event {
            SessionEvent::ToolResultPrune { pruned } => {
                self.visible_version = entry.seq;
                for item in pruned {
                    self.pruned_map
                        .insert(item.target_seq, item.replacement.clone());
                }
            }
            SessionEvent::ActiveTools { names } => self.active_tools = Some(names.clone()),
            SessionEvent::Selection { .. } => self.latest_selection = entry.event.as_selection(),
            SessionEvent::ContextNotice { source, .. } if source == ENVIRONMENT_CONTEXT_SOURCE => {
                self.latest_env_seq = Some(entry.seq)
            }
            SessionEvent::ContextNotice { source, .. } => {
                self.other_notice_seqs.insert(source.clone(), entry.seq);
            }
            SessionEvent::User { text, .. } if model::session_title_line(text).is_some() => {
                self.title_input_count += 1
            }
            _ => {}
        }
        self.log.push(entry);
    }
}

/// 由一次 turn 持有。可见窗口改变时整体撤销；普通追加只投影新条目。
#[derive(Default)]
pub struct TurnHistory {
    owner: std::sync::Weak<Session>,
    mutation: u64,
    projected: usize,
    messages: Vec<mizar_llm::RequestMessage>,
}

impl TurnHistory {
    pub fn refresh(&mut self, session: &Arc<Session>) {
        session.with_visible_projection(|log, indices, pruned, version| {
            let owner = Arc::downgrade(session);
            if !self.owner.ptr_eq(&owner)
                || self.mutation != version
                || self.projected > indices.len()
            {
                self.owner = owner;
                self.mutation = version;
                self.messages.clear();
                self.projected = 0;
            }
            for &idx in &indices[self.projected..] {
                if let Some(message) = project_entry_message(&log[idx], pruned) {
                    self.messages.push(message.into());
                }
            }
            self.projected = indices.len();
        });
    }

    pub fn messages(&self) -> &[mizar_llm::RequestMessage] {
        &self.messages
    }
}

pub struct Session {
    pub id: String,
    inner: Mutex<SessionInner>,
    turn_counter: AtomicU64,
    ctx: Context,
}

fn loaded_last_seq_floor(loaded: &LoadedSession) -> u64 {
    let entries_last = loaded.entries.last().map_or(0, |e| e.seq);
    if let Some(max_persisted) = loaded.max_persisted_seq {
        max_persisted.max(entries_last)
    } else if loaded.skipped_events > 0 {
        entries_last.saturating_add(loaded.skipped_events as u64)
    } else {
        entries_last
    }
}

fn infer_turn_counter(entries: &[SessionEntry]) -> u64 {
    let mut max_turn = 0u64;
    let mut user_count = 0u64;
    for entry in entries {
        match &entry.event {
            SessionEvent::Trace {
                detail:
                    SessionTraceEvent::TurnStart { turn } | SessionTraceEvent::TurnEnd { turn, .. },
            } => {
                max_turn = max_turn.max(*turn);
            }
            SessionEvent::User { .. } => {
                user_count += 1;
            }
            _ => {}
        }
    }
    if max_turn > 0 { max_turn } else { user_count }
}

fn collect_visible_indices(log: &[SessionEntry]) -> Vec<usize> {
    let mut last_compaction: Option<(usize, u64, u64)> = None;
    for (idx, entry) in log.iter().enumerate() {
        if let SessionEvent::Compaction { first_kept_seq, .. } = &entry.event {
            last_compaction = Some((idx, entry.seq, *first_kept_seq));
        }
    }

    let Some((comp_idx, comp_seq, first_kept_seq)) = last_compaction else {
        return log
            .iter()
            .enumerate()
            .filter_map(|(i, e)| e.is_surface().then_some(i))
            .collect();
    };

    let mut indices = Vec::with_capacity(log.len().saturating_sub(comp_idx) + 16);
    indices.push(comp_idx);
    for (idx, entry) in log.iter().enumerate() {
        if entry.is_surface() && entry.seq >= first_kept_seq && entry.seq != comp_seq {
            if matches!(entry.event, SessionEvent::Compaction { .. }) {
                continue;
            }
            indices.push(idx);
        }
    }
    indices
}

/// 将压缩检查点统一格式化为发给模型的软硬分离上下文块。
pub fn render_compaction_message(summary: &str, digest: &CompactionDigest) -> String {
    let mut out = String::new();
    out.push_str("<mizar-compaction>\n");
    if !digest.is_empty() {
        out.push_str("<mizar-digest>\n");
        if !digest.modified_files.is_empty() {
            out.push_str("Modified files (authoritative tool record):\n");
            for path in &digest.modified_files {
                out.push_str("- ");
                out.push_str(path);
                out.push('\n');
            }
        }
        if !digest.commands_run.is_empty() {
            out.push_str("Commands run (authoritative tool record):\n");
            for cmd in &digest.commands_run {
                out.push_str("- ");
                out.push_str(cmd);
                out.push('\n');
            }
        }
        if !digest.pinned_inputs.is_empty() {
            out.push_str("Pinned active-turn user input:\n");
            for pin in &digest.pinned_inputs {
                let _ = write!(out, "[input seq #{}]", pin.seq);
                if pin.truncated {
                    out.push_str(" (truncated)");
                }
                out.push('\n');
                out.push_str(&pin.text);
                out.push('\n');
            }
        }
        out.push_str("</mizar-digest>\n");
    }
    out.push_str("<mizar-summary>\n");
    out.push_str(summary.trim());
    out.push_str("\n</mizar-summary>\n");
    out.push_str("Note: Earlier messages were compacted. If anything in the summary conflicts with later messages or current workspace files, trust the later messages and current files.\n");
    out.push_str("</mizar-compaction>");
    out
}

/// 检查从持久化或分叉截断加载的日志尾部是否残留未返回 `ToolResult` 的工具调用。
/// 若存在悬挂工具调用，则自动追加合成的 `TOOL_OUTCOME_UNKNOWN` 错误结果以保持对话协议合法。
pub fn repair_dangling_tool_calls(loaded: &mut LoadedSession) -> Vec<SessionEntry> {
    let visible = collect_visible_indices(&loaded.entries);
    let mut pending = Vec::new();
    let mut last_result: HashMap<&str, usize> = HashMap::new();
    for (pos, idx) in visible.into_iter().enumerate() {
        match &loaded.entries[idx].event {
            SessionEvent::User { .. } | SessionEvent::Compaction { .. } => {
                pending.clear();
                last_result.clear();
            }
            SessionEvent::Assistant { blocks, .. } => {
                for block in blocks {
                    if let ContentBlock::ToolCall { id, name, .. } = block {
                        pending.push((pos, id, name));
                    }
                }
            }
            SessionEvent::ToolResult { tool_call_id, .. } => {
                last_result.insert(tool_call_id, pos);
            }
            _ => {}
        }
    }
    let pending: Vec<_> = pending
        .into_iter()
        .filter(|(pos, id, _)| last_result.get(id.as_str()).is_none_or(|last| pos > last))
        .map(|(_, id, name)| (id.clone(), name.clone()))
        .collect();
    if pending.is_empty() {
        return Vec::new();
    }

    let base_seq = loaded_last_seq_floor(loaded) + 1;
    let ts = now_millis();
    let mut repaired = Vec::with_capacity(pending.len());
    for (offset, (tool_call_id, name)) in pending.into_iter().enumerate() {
        let entry = SessionEntry {
            seq: base_seq + offset as u64,
            event: SessionEvent::ToolResult {
                tool_call_id,
                name,
                content: "[会话恢复：上次运行意外中断，工具结果未知 (TOOL_OUTCOME_UNKNOWN)]"
                    .to_string(),
                images: Vec::new(),
                is_error: true,
            },
            ts,
        };
        loaded.header.event_count += 1;
        loaded.header.surface_count += 1;
        loaded.header.updated_at_ms = loaded.header.updated_at_ms.max(ts);
        loaded.entries.push(entry.clone());
        repaired.push(entry);
    }
    loaded.max_persisted_seq = loaded.max_persisted_seq.max(repaired.last().map(|e| e.seq));
    repaired
}

impl Session {
    /// 仅比较同一段未压缩历史的相邻请求。没有缓存活动证据时不推断浪费。
    pub fn measure_cache(
        &self,
        usage: &mut mizar_llm::TokenUsage,
        replay: Option<&mizar_llm::ReplayEnvelope>,
    ) {
        let prompt = usage.prompt_tokens();
        if prompt == 0 {
            return;
        }
        let read = usage.cache_read_tokens.unwrap_or_default();
        self.with_all_entries(|entries| {
            let mut previous = None;
            let mut observed = read > 0 || usage.cache_write_tokens.unwrap_or_default() > 0;
            for entry in entries.iter().rev() {
                match &entry.event {
                    SessionEvent::Compaction { .. } | SessionEvent::ToolResultPrune { .. } => break,
                    SessionEvent::Assistant {
                        usage: Some(u),
                        replay,
                        ..
                    } if u.prompt_tokens() > 0 => {
                        previous = Some((u, replay.as_ref()));
                        observed |= u.cache_read_tokens.unwrap_or_default() > 0
                            || u.cache_write_tokens.unwrap_or_default() > 0
                            || u.history_tokens > 0;
                        break;
                    }
                    SessionEvent::Assistant { .. } => break,
                    _ => (),
                }
            }
            let Some((prev, prior)) = previous else {
                usage.cache_cold_starts = u64::from(read == 0);
                return;
            };
            if !observed {
                return;
            }
            usage.history_tokens = prev.prompt_tokens().min(prompt);
            usage.history_reused_tokens = read.min(usage.history_tokens);
            let missed = usage.history_tokens - usage.history_reused_tokens;
            if missed > 1024 {
                usage.cache_missed_tokens = missed;
                usage.cache_miss_count = 1;
                if let Some((a, b)) = prior.zip(replay) {
                    let changed = a.response["responseModel"].as_str().unwrap_or(&a.model)
                        != b.response["responseModel"].as_str().unwrap_or(&b.model);
                    usage.cache_model_switch_misses =
                        u64::from(a.provider != b.provider || changed);
                }
            }
        });
        usage.update_rates();
    }

    pub fn active_tools(&self) -> Option<Vec<String>> {
        self.inner.lock().unwrap().active_tools.clone()
    }

    pub fn record_active_tools(self: &Arc<Self>, names: Vec<String>) {
        if self.inner.lock().unwrap().active_tools.as_ref() != Some(&names) {
            self.append(SessionEvent::ActiveTools { names });
        }
    }
    pub fn new(ctx: Context, id: impl Into<String>) -> Self {
        let id = id.into();
        let header = SessionHeader::new(id, now_millis());
        Self::from_parts(ctx, header, Vec::new())
    }

    pub fn from_loaded(ctx: Context, loaded: LoadedSession) -> Self {
        let floor = loaded_last_seq_floor(&loaded);
        Self::from_parts_with_floor(ctx, loaded.header, loaded.entries, floor)
    }

    fn from_parts(ctx: Context, header: SessionHeader, log: Vec<SessionEntry>) -> Self {
        let floor = log.last().map_or(0, |e| e.seq);
        Self::from_parts_with_floor(ctx, header, log, floor)
    }

    fn from_parts_with_floor(
        ctx: Context,
        mut header: SessionHeader,
        log: Vec<SessionEntry>,
        min_last_seq: u64,
    ) -> Self {
        let id = header.id.clone();
        header.event_count = log.len() as u64;
        header.surface_count = log.iter().filter(|e| e.is_surface()).count() as u64;
        let max_compacted = log
            .iter()
            .filter_map(|e| match &e.event {
                SessionEvent::Compaction { first_kept_seq, .. } => Some(*first_kept_seq),
                _ => None,
            })
            .max();
        header.compacted_up_to_seq = header.compacted_up_to_seq.max(max_compacted);
        let min_last_seq = min_last_seq.max(log.last().map_or(0, |e| e.seq));
        let turn_init = infer_turn_counter(&log);
        let mut inner = SessionInner {
            retired: false,
            header,
            min_last_seq,
            log: Vec::with_capacity(log.len()),
            surface_indices: Vec::new(),
            latest_compaction: None,
            window_indices: vec![0],
            window_start: 0,
            pruned_map: HashMap::new(),
            latest_selection: None,
            active_tools: None,
            latest_env_seq: None,
            other_notice_seqs: HashMap::new(),
            visible_version: 0,
            title_input_count: 0,
        };
        for entry in log {
            inner.push(entry);
        }
        Self {
            id,
            inner: Mutex::new(inner),
            turn_counter: AtomicU64::new(turn_init),
            ctx,
        }
    }

    pub fn header(&self) -> SessionHeader {
        self.inner.lock().unwrap().header.clone()
    }

    /// 分配会话内单调递增的轮次号（从 1 开始）。
    pub fn next_turn(&self) -> u64 {
        self.turn_counter.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// 追加一条事件（`Surface` 或 `LogOnly`），同步写入可选持久化队列，并广播 `session/event`。
    pub fn append(self: &Arc<Self>, event: SessionEvent) {
        let _ = self.append_returning_seq(event);
    }

    fn persist_header_patch(
        &self,
        persistence: Option<&Arc<SessionPersistenceHandle>>,
        patch: SessionHeaderPatch,
        action: &str,
    ) {
        if let Some(backend) = persistence
            && let Err(err) = backend.update_header(&self.id, patch)
        {
            self.ctx
                .logger_named("session")
                .error(format!("持久化{action}失败 (session={}): {err}", self.id));
        }
    }

    fn emit_title_updated(
        self: &Arc<Self>,
        title: Option<String>,
        title_source: Option<TitleSource>,
    ) {
        self.ctx.emit(
            EVENT_SESSION_TITLE_UPDATED,
            SessionTitleUpdatedPayload {
                session: Arc::clone(self),
                title,
                title_source,
            },
        );
    }

    /// 追加一条事件并返回新分配的单调递增 `seq`。
    pub fn append_returning_seq(self: &Arc<Self>, event: SessionEvent) -> u64 {
        let persistence = self.ctx.session_persistence();
        let (entry, emitted_title) = {
            let mut inner = self.inner.lock().unwrap();
            let seq = inner
                .log
                .last()
                .map_or(0, |e| e.seq)
                .max(inner.min_last_seq)
                + 1;
            inner.min_last_seq = seq;
            let ts = now_millis();
            let entry = SessionEntry { seq, event, ts };

            inner.header.updated_at_ms = inner.header.updated_at_ms.max(ts);
            inner.header.event_count += 1;
            if entry.is_surface() {
                inner.header.surface_count += 1;
            }

            let mut title_patch: Option<SessionHeaderPatch> = None;
            let mut emitted_title: Option<(Option<String>, Option<TitleSource>)> = None;
            let auto_title = if inner.header.title.is_none() {
                match &entry.event {
                    SessionEvent::User { text, .. } => derive_session_title(text),
                    SessionEvent::BashExecution { command, .. } => {
                        derive_session_title(&format!("! {command}"))
                    }
                    _ => None,
                }
            } else {
                None
            };
            if let Some(title) = auto_title {
                inner.header.title = Some(title.clone());
                inner.header.title_source = Some(TitleSource::Auto);
                title_patch = Some(SessionHeaderPatch {
                    title: TitlePatch::Set(title.clone()),
                    title_source: TitleSourcePatch::Set(TitleSource::Auto),
                    updated_at_ms: Some(ts),
                    ..SessionHeaderPatch::default()
                });
                emitted_title = Some((Some(title), Some(TitleSource::Auto)));
            } else if let SessionEvent::Compaction { first_kept_seq, .. } = &entry.event {
                inner.header.compacted_up_to_seq =
                    inner.header.compacted_up_to_seq.max(Some(*first_kept_seq));
                title_patch = Some(SessionHeaderPatch {
                    updated_at_ms: Some(ts),
                    compacted_up_to_seq: inner.header.compacted_up_to_seq,
                    ..SessionHeaderPatch::default()
                });
            }

            inner.push(entry.clone());

            if let Some(ref backend) = persistence {
                if let Err(err) = backend.append_events(&self.id, std::slice::from_ref(&entry)) {
                    self.ctx
                        .logger_named("session")
                        .error(format!("持久化追加事件失败 (session={}): {err}", self.id));
                }
                if let Some(patch) = title_patch {
                    self.persist_header_patch(Some(backend), patch, "更新标题");
                }
            }

            (entry, emitted_title)
        };

        let seq = entry.seq;
        self.ctx.emit(
            EVENT_SESSION_EVENT,
            SessionEventPayload {
                session: Arc::clone(self),
                entry,
            },
        );
        if let Some((title, title_source)) = emitted_title {
            self.emit_title_updated(title, title_source);
        }
        seq
    }

    /// 更新并持久化会话工作目录（供按会话隔离工作区的宿主热更新）。
    pub fn set_cwd(self: &Arc<Self>, cwd: Option<String>) -> bool {
        let persistence = self.ctx.session_persistence();
        let ts = now_millis();
        let mut inner = self.inner.lock().unwrap();
        if inner.header.cwd == cwd {
            return false;
        }
        inner.header.cwd = cwd.clone();
        inner.header.updated_at_ms = inner.header.updated_at_ms.max(ts);
        let cwd_patch = match cwd {
            Some(path) => CwdPatch::Set(path),
            None => CwdPatch::Clear,
        };
        self.persist_header_patch(
            persistence.as_ref(),
            SessionHeaderPatch {
                cwd: cwd_patch,
                updated_at_ms: Some(ts),
                ..SessionHeaderPatch::default()
            },
            "更新 cwd ",
        );
        true
    }

    /// 设置会话标题（标记为人工设置 `TitleSource::Manual`）。
    /// 空标题返回 `false` 且不做修改。
    pub fn set_title(self: &Arc<Self>, title: impl Into<String>) -> bool {
        self.set_title_with_source(title, TitleSource::Manual)
    }

    /// 设置会话标题及来源（`Auto` / `Manual`）。
    /// 空标题或与当前完全一致时返回 `false`。
    pub fn set_title_with_source(
        self: &Arc<Self>,
        title: impl Into<String>,
        source: TitleSource,
    ) -> bool {
        let cleaned = title.into().replace(['\r', '\n'], " ").trim().to_string();
        if cleaned.is_empty() {
            return false;
        }
        let persistence = self.ctx.session_persistence();
        let ts = now_millis();
        let changed = {
            let mut inner = self.inner.lock().unwrap();
            if inner.header.title.as_deref() == Some(cleaned.as_str())
                && inner.header.title_source == Some(source)
            {
                false
            } else {
                inner.header.title = Some(cleaned.clone());
                inner.header.title_source = Some(source);
                inner.header.updated_at_ms = inner.header.updated_at_ms.max(ts);
                self.persist_header_patch(
                    persistence.as_ref(),
                    SessionHeaderPatch {
                        title: TitlePatch::Set(cleaned.clone()),
                        title_source: TitleSourcePatch::Set(source),
                        updated_at_ms: Some(ts),
                        ..SessionHeaderPatch::default()
                    },
                    "更新标题",
                );
                true
            }
        };
        if !changed {
            return false;
        }
        self.emit_title_updated(Some(cleaned), Some(source));
        true
    }

    /// 原子 CAS 更新自动生成的标题，避免异步生成期间用户手动或并发改名被覆盖。
    ///
    /// - 返回 `Ok(applied)` 表示完成写入并广播更新事件（或已等于目标值）；
    /// - 返回 `Err(current_title)` 表示因所有权或预期旧值不匹配而跳过写入。
    pub fn compare_and_set_title_auto(
        self: &Arc<Self>,
        expected_title: Option<&str>,
        title: impl Into<String>,
        respect_ownership: bool,
    ) -> Result<String, Option<String>> {
        let cleaned = title.into().replace(['\r', '\n'], " ").trim().to_string();
        if cleaned.is_empty() {
            return Err(self.header().title);
        }
        let persistence = self.ctx.session_persistence();
        let ts = now_millis();
        enum CasOutcome {
            Skipped(Option<String>),
            Unchanged,
            Updated,
        }
        let outcome = {
            let mut inner = self.inner.lock().unwrap();
            if inner.retired
                || (respect_ownership && inner.header.title_source == Some(TitleSource::Manual))
                || inner.header.title.as_deref() != expected_title
            {
                CasOutcome::Skipped(inner.header.title.clone())
            } else if inner.header.title.as_deref() == Some(cleaned.as_str())
                && inner.header.title_source == Some(TitleSource::Auto)
            {
                CasOutcome::Unchanged
            } else {
                inner.header.title = Some(cleaned.clone());
                inner.header.title_source = Some(TitleSource::Auto);
                inner.header.updated_at_ms = inner.header.updated_at_ms.max(ts);
                self.persist_header_patch(
                    persistence.as_ref(),
                    SessionHeaderPatch {
                        title: TitlePatch::Set(cleaned.clone()),
                        title_source: TitleSourcePatch::Set(TitleSource::Auto),
                        updated_at_ms: Some(ts),
                        ..SessionHeaderPatch::default()
                    },
                    "更新标题",
                );
                CasOutcome::Updated
            }
        };
        match outcome {
            CasOutcome::Skipped(cur) => Err(cur),
            CasOutcome::Unchanged => Ok(cleaned),
            CasOutcome::Updated => {
                self.emit_title_updated(Some(cleaned.clone()), Some(TitleSource::Auto));
                Ok(cleaned)
            }
        }
    }

    /// 清空会话标题与来源标记。
    pub fn clear_title(self: &Arc<Self>) -> bool {
        let persistence = self.ctx.session_persistence();
        let ts = now_millis();
        let changed = {
            let mut inner = self.inner.lock().unwrap();
            if inner.header.title.is_none() && inner.header.title_source.is_none() {
                false
            } else {
                inner.header.title = None;
                inner.header.title_source = None;
                inner.header.updated_at_ms = inner.header.updated_at_ms.max(ts);
                self.persist_header_patch(
                    persistence.as_ref(),
                    SessionHeaderPatch {
                        title: TitlePatch::Clear,
                        title_source: TitleSourcePatch::Clear,
                        updated_at_ms: Some(ts),
                        ..SessionHeaderPatch::default()
                    },
                    "清空标题",
                );
                true
            }
        };
        if !changed {
            return false;
        }
        self.emit_title_updated(None, None);
        true
    }

    /// 便捷追加一条仅用于审计/轨迹回放的 `LogOnly` 边界事件。
    pub fn append_trace(self: &Arc<Self>, detail: SessionTraceEvent) {
        self.append(SessionEvent::Trace { detail });
    }

    /// 最新一条 `Selection` 快照（含 `LogOnly`）。
    pub fn latest_selection(&self) -> Option<SessionSelection> {
        let inner = self.inner.lock().unwrap();
        inner.latest_selection.clone()
    }

    /// 记录当前模型与推理强度快照。与最新一条完全相同时不写，避免每轮都追加。
    /// 返回是否真的追加了一条。
    pub fn record_selection(
        self: &Arc<Self>,
        provider: Option<String>,
        model: Option<String>,
        reasoning_effort: Option<ReasoningEffort>,
    ) -> bool {
        let next = SessionSelection {
            provider,
            model,
            reasoning_effort,
        };
        if self.latest_selection().as_ref() == Some(&next) {
            return false;
        }
        self.append(SessionEvent::Selection {
            provider: next.provider,
            model: next.model,
            reasoning_effort: next.reasoning_effort,
        });
        true
    }

    /// 折叠较早的表面历史为一条 `Compaction` 摘要，保留最近 `keep_recent_surface` 条表面事件。
    /// 原始历史仍完整保存在日志与持久化存储中，返回新建 `Compaction` 条目的 `seq`。
    pub fn compact(
        self: &Arc<Self>,
        summary: impl Into<String>,
        keep_recent_surface: usize,
        tokens_before: Option<u64>,
    ) -> u64 {
        let first_kept_seq = {
            let inner = self.inner.lock().unwrap();
            let surface_entries = &inner.surface_indices;
            let next_seq = inner.log.last().map_or(1, |e| e.seq + 1);
            if keep_recent_surface == 0 || surface_entries.is_empty() {
                next_seq
            } else if keep_recent_surface >= surface_entries.len() {
                inner.log[surface_entries[0]].seq
            } else {
                let mut idx = surface_entries.len() - keep_recent_surface;
                // 避免把 Assistant(ToolCall) 和其后的 ToolResult 从中间切开
                while idx > 0
                    && matches!(
                        inner.log[surface_entries[idx]].event,
                        SessionEvent::ToolResult { .. }
                    )
                {
                    idx -= 1;
                }
                inner.log[surface_entries[idx]].seq
            }
        };

        self.append_returning_seq(SessionEvent::Compaction {
            summary: summary.into(),
            first_kept_seq,
            tokens_before,
            tokens_after: None,
            digest: CompactionDigest::default(),
        })
    }

    /// 以显式计算好的 `first_kept_seq` 与确定性硬事实 `digest` 追加一条 `Compaction` 检查点。
    pub fn compact_at(
        self: &Arc<Self>,
        summary: impl Into<String>,
        first_kept_seq: u64,
        tokens_before: Option<u64>,
        tokens_after: Option<u64>,
        digest: CompactionDigest,
    ) -> u64 {
        self.append_returning_seq(SessionEvent::Compaction {
            summary: summary.into(),
            first_kept_seq,
            tokens_before,
            tokens_after,
            digest,
        })
    }

    /// 追加一批锁存的投影层工具输出剪枝记录（不修改原始 `ToolResult` 事件）。
    pub fn append_prune(self: &Arc<Self>, pruned: Vec<PrunedToolResult>) -> Option<u64> {
        if pruned.is_empty() {
            return None;
        }
        Some(self.append_returning_seq(SessionEvent::ToolResultPrune { pruned }))
    }

    /// 返回当前已锁存的所有工具结果剪枝映射（`target_seq -> replacement`）。
    pub fn pruned_map(&self) -> HashMap<u64, String> {
        let inner = self.inner.lock().unwrap();
        inner.pruned_map.clone()
    }

    /// 返回最新一条事件序号（空会话返回 `0`）。
    pub fn last_seq(&self) -> u64 {
        self.inner.lock().unwrap().log.last().map_or(0, |e| e.seq)
    }

    /// 若会话发生过压缩，返回最新一条 `Compaction` 条目本身的 `seq` 与 `first_kept_seq`。
    pub fn latest_compaction_boundary(&self) -> Option<(u64, u64)> {
        let inner = self.inner.lock().unwrap();
        inner
            .latest_compaction
            .map(|(idx, seq)| (inner.log[idx].seq, seq))
    }

    pub fn latest_compaction_or_prune_seq(&self) -> u64 {
        self.inner.lock().unwrap().visible_version
    }

    pub fn has_visible_context_notice(&self, source: &str) -> bool {
        let inner = self.inner.lock().unwrap();
        let latest = if source == ENVIRONMENT_CONTEXT_SOURCE {
            inner.latest_env_seq
        } else {
            inner.other_notice_seqs.get(source).copied()
        };
        latest.is_some_and(|seq| {
            inner
                .latest_compaction
                .is_none_or(|(_, boundary)| seq >= boundary)
        })
    }

    pub fn with_visible_and_pruned<R>(
        &self,
        f: impl FnOnce(&[SessionEntry], &[usize], &HashMap<u64, String>) -> R,
    ) -> R {
        self.with_visible_projection(|log, visible, pruned, _| f(log, visible, pruned))
    }

    /// 同一把锁下读取日志、可见窗口、剪枝替换与最近前缀变更序号。
    pub fn with_visible_projection<R>(
        &self,
        f: impl FnOnce(&[SessionEntry], &[usize], &HashMap<u64, String>, u64) -> R,
    ) -> R {
        let inner = self.inner.lock().unwrap();
        f(
            &inner.log,
            inner.visible_indices(),
            &inner.pruned_map,
            inner.visible_version,
        )
    }

    pub fn flush(&self) -> PersistenceResult<()> {
        if let Some(backend) = self.ctx.session_persistence() {
            backend.flush(Some(&self.id))
        } else {
            Ok(())
        }
    }

    pub async fn flush_async(&self) -> PersistenceResult<()> {
        if let Some(backend) = self.ctx.session_persistence() {
            backend.flush_async(Some(self.id.clone())).await
        } else {
            Ok(())
        }
    }

    /// 返回对模型可见、参与对话展示的表面事件列表（不含 `LogOnly` 轨迹边界事件）。
    pub fn log(&self) -> Vec<SessionEntry> {
        self.inner
            .lock()
            .unwrap()
            .log
            .iter()
            .filter(|e| e.is_surface())
            .cloned()
            .collect()
    }

    /// 返回经过最新 `Compaction` 折叠后仍留在模型窗口内的表面事件。
    pub fn visible_log(&self) -> Vec<SessionEntry> {
        let inner = self.inner.lock().unwrap();
        inner
            .visible_indices()
            .iter()
            .copied()
            .map(|i| inner.log[i].clone())
            .collect()
    }

    /// 零克隆地借用当前可见表面事件切片进行读取检查。
    pub fn with_visible_entries<R>(&self, f: impl FnOnce(&[&SessionEntry]) -> R) -> R {
        let inner = self.inner.lock().unwrap();
        let refs: Vec<&SessionEntry> = inner
            .visible_indices()
            .iter()
            .copied()
            .map(|i| &inner.log[i])
            .collect();
        f(&refs)
    }

    /// 返回完整只追加事件流（含 `Surface` 与 `LogOnly` 轨迹边界事件）。
    pub fn all_entries(&self) -> Vec<SessionEntry> {
        self.inner.lock().unwrap().log.clone()
    }

    /// 零克隆地借用完整事件切片进行统计或轨迹投影。
    pub fn with_all_entries<R>(&self, f: impl FnOnce(&[SessionEntry]) -> R) -> R {
        let inner = self.inner.lock().unwrap();
        f(&inner.log)
    }

    /// 返回同一追加日志前缀的长度与有效标题输入数，供首尾摘录保留原始编号。
    pub fn title_input_counts(&self) -> (usize, usize) {
        let inner = self.inner.lock().unwrap();
        (inner.log.len(), inner.title_input_count)
    }

    /// 从日志推导出发给模型的消息列表（自动应用最新 `Compaction` 窗口与 `ToolResultPrune` 剪枝投影并跳过 `LogOnly` 事件）。
    pub fn derive_messages(&self) -> Vec<Message> {
        self.derive_messages_snapshot().1
    }

    /// Return a replay cursor with this projection. Later appends cannot alter its log prefix.
    pub fn derive_messages_snapshot(&self) -> (usize, Vec<Message>) {
        self.with_visible_and_pruned(|log, indices, pruned| {
            (log.len(), project_messages(log, indices, pruned))
        })
    }

    pub fn derive_messages_at(&self, entry_count: usize) -> Vec<Message> {
        self.with_visible_and_pruned(|log, indices, pruned| {
            if entry_count >= log.len() {
                return project_messages(log, indices, pruned);
            }
            let prefix = &log[..entry_count];
            let replacements = collect_pruned_map(prefix);
            project_messages(prefix, &collect_visible_indices(prefix), &replacements)
        })
    }
    pub fn derive_history_page(
        &self,
        before_seq: Option<u64>,
        limit: Option<usize>,
    ) -> HistoryPage {
        self.with_visible_and_pruned(|log, indices, pruned| {
            project_history_page_from_indices(log, indices, pruned, before_seq, limit)
        })
    }
}

fn collect_pruned_map(entries: &[SessionEntry]) -> HashMap<u64, String> {
    let mut pruned_map = HashMap::new();
    for entry in entries {
        if let SessionEvent::ToolResultPrune { pruned } = &entry.event {
            pruned_map.extend(
                pruned
                    .iter()
                    .map(|item| (item.target_seq, item.replacement.clone())),
            );
        }
    }
    pruned_map
}

/// 从完整事件切片投影带 `seq`/`ts`/`source`/`metadata` 的历史消息页（可冷读直接调用）。
pub fn project_history_page(
    log: &[SessionEntry],
    before_seq: Option<u64>,
    limit: Option<usize>,
) -> HistoryPage {
    let indices = collect_visible_indices(log);
    let pruned_map = collect_pruned_map(log);
    project_history_page_from_indices(log, &indices, &pruned_map, before_seq, limit)
}

/// 按可见顺序截取历史页。首项可能是晚于保留消息写入的检查点，只有尾部保证按 seq 升序。
pub fn history_page_slice<T>(
    rows: &[T],
    before: Option<u64>,
    limit: Option<usize>,
    seq: impl Fn(&T) -> u64,
) -> (&[T], bool) {
    let end = match (before, rows) {
        (Some(b), [head, tail @ ..]) => {
            // 检查点自身是终止游标；在首条保留消息之前仍须返回检查点。
            let first = seq(head);
            if b == first || (b < first && tail.first().is_none_or(|row| b < seq(row))) {
                return (&[], false);
            }
            1 + tail.partition_point(|row| seq(row) < b)
        }
        _ => rows.len(),
    };
    let start = end.saturating_sub(limit.unwrap_or(end));
    (&rows[start..end], start > 0)
}

fn project_history_page_from_indices(
    log: &[SessionEntry],
    indices: &[usize],
    pruned_map: &HashMap<u64, String>,
    before_seq: Option<u64>,
    limit: Option<usize>,
) -> HistoryPage {
    let (page, has_more) = history_page_slice(indices, before_seq, limit, |&i| log[i].seq);
    let mut all = Vec::with_capacity(page.len());
    for &idx in page {
        let entry = &log[idx];
        if let Some((message, source, metadata)) = project_entry_for_history(entry, pruned_map) {
            all.push(HistoryMessage {
                seq: entry.seq,
                ts: entry.ts,
                message,
                source,
                metadata,
            });
        }
    }
    let oldest_seq = all.first().map(|m| m.seq);
    HistoryPage {
        messages: all,
        oldest_seq,
        has_more,
    }
}

fn project_entry_message(
    entry: &SessionEntry,
    pruned_map: &HashMap<u64, String>,
) -> Option<Message> {
    match &entry.event {
        SessionEvent::User { text, images, .. }
        | SessionEvent::ContextNotice { text, images, .. } => Some(Message::User {
            content: text.clone(),
            images: images.clone(),
        }),
        SessionEvent::Assistant { blocks, replay, .. } => Some(Message::Assistant {
            blocks: blocks.clone(),
            replay: replay.clone(),
        }),
        SessionEvent::ToolResult {
            tool_call_id,
            content,
            is_error,
            images,
            ..
        } => Some(match pruned_map.get(&entry.seq) {
            Some(notice) => Message::tool(tool_call_id, notice, *is_error),
            None => Message::tool_with_images(tool_call_id, content, *is_error, images.clone()),
        }),
        SessionEvent::Compaction {
            summary, digest, ..
        } => Some(Message::user(render_compaction_message(summary, digest))),
        SessionEvent::BashExecution {
            command,
            output,
            exit_code,
            cancelled,
            exclude_from_context,
        } => {
            if *exclude_from_context {
                return None;
            }
            let mut content = format!("Ran `{command}`\n");
            if !output.is_empty() {
                content.push_str("```\n");
                content.push_str(output);
                if !output.ends_with('\n') {
                    content.push('\n');
                }
                content.push_str("```");
            } else {
                content.push_str("(no output)");
            }
            if *cancelled {
                content.push_str("\n\n(command cancelled)");
            } else if let Some(code) = exit_code
                && *code != 0
            {
                let _ = write!(content, "\n\nCommand exited with code {code}");
            }
            Some(Message::user(content))
        }
        SessionEvent::ToolResultPrune { .. }
        | SessionEvent::ActiveTools { .. }
        | SessionEvent::Selection { .. }
        | SessionEvent::Trace { .. } => None,
    }
}

fn project_entry_for_history(
    entry: &SessionEntry,
    pruned_map: &HashMap<u64, String>,
) -> Option<(Message, Option<String>, Option<serde_json::Value>)> {
    let message = project_entry_message(entry, pruned_map)?;
    let (source, metadata) = match &entry.event {
        SessionEvent::User { metadata, .. } => (None, metadata.clone()),
        SessionEvent::ContextNotice { source, .. } => (Some(source.clone()), None),
        _ => (None, None),
    };
    Some((message, source, metadata))
}

fn project_messages(
    log: &[SessionEntry],
    indices: &[usize],
    pruned_map: &HashMap<u64, String>,
) -> Vec<Message> {
    let mut messages = Vec::with_capacity(indices.len());
    for &idx in indices {
        if let Some(message) = project_entry_message(&log[idx], pruned_map) {
            messages.push(message);
        }
    }
    messages
}

pub struct SessionStore {
    ctx: Context,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    default_cwd: Mutex<Option<String>>,
}

impl SessionStore {
    pub fn set_default_cwd(&self, cwd: Option<String>) {
        *self.default_cwd.lock().unwrap() = cwd;
    }

    pub fn default_cwd(&self) -> Option<String> {
        self.default_cwd.lock().unwrap().clone()
    }

    pub fn create(&self, id: Option<String>) -> Arc<Session> {
        self.create_with(SessionCreateOptions {
            id,
            ..Default::default()
        })
    }

    pub fn create_with(&self, opts: SessionCreateOptions) -> Arc<Session> {
        let id = opts.id.unwrap_or_else(|| Uuid::new_v4().to_string());
        let now = now_millis();
        let mut header = SessionHeader::new(id.clone(), now);
        header.cwd = opts.cwd.or_else(|| self.default_cwd());
        header.title = opts.title;
        header.title_source = header.title.as_ref().map(|_| TitleSource::Manual);
        header.parent_id = opts.parent_id;
        header.fork_seq = opts.fork_seq;

        let session = Arc::new(Session::from_parts(
            self.ctx.clone(),
            header.clone(),
            Vec::new(),
        ));
        self.sessions
            .lock()
            .unwrap()
            .insert(id, Arc::clone(&session));

        if let Some(backend) = self.ctx.session_persistence()
            && let Err(err) = backend.create_session(&header)
        {
            self.ctx.logger_named("session").error(format!(
                "持久化创建会话失败 (session={}): {err}",
                session.id
            ));
        }

        self.ctx.emit(
            EVENT_SESSION_CREATED,
            SessionCreatedPayload {
                session: Arc::clone(&session),
            },
        );
        session
    }

    pub fn contains_in_memory(&self, id: &str) -> bool {
        self.sessions.lock().unwrap().contains_key(id)
    }

    /// 仅查找已驻留内存的会话，不触发磁盘加载或写锁获取。
    pub fn get_loaded(&self, id: &str) -> Option<Arc<Session>> {
        self.sessions.lock().unwrap().get(id).cloned()
    }

    /// 刷盘并卸载内存中的会话实例，同时释放持久化后端持有的跨进程写锁。
    /// 调用方须先确认该会话无活跃回合。
    pub fn unload(&self, id: &str) -> PersistenceResult<bool> {
        let Some(session) = self.sessions.lock().unwrap().get(id).cloned() else {
            return Ok(false);
        };
        // 与标题 CAS 使用同一把锁：已入队的更新由 flush 排空，之后拒绝旧实例回写。
        {
            let mut inner = session.inner.lock().unwrap();
            if inner.retired {
                return Ok(false);
            }
            inner.retired = true;
        }
        let release = session.flush().and_then(|()| {
            if let Some(backend) = self.ctx.session_persistence() {
                backend.release_session_lock(id)?;
            }
            Ok(())
        });
        if let Err(err) = release {
            session.inner.lock().unwrap().retired = false;
            return Err(err);
        }
        {
            let mut sessions = self.sessions.lock().unwrap();
            if !sessions.get(id).is_some_and(|s| Arc::ptr_eq(s, &session)) {
                return Ok(false);
            }
            sessions.remove(id);
        }

        self.ctx.emit(
            EVENT_SESSION_UNLOADED,
            SessionUnloadedPayload {
                session_id: id.to_owned(),
            },
        );
        Ok(true)
    }

    /// 卸载并永久删除指定会话（先停用内存实例与写租约，再由持久化后端移除磁盘记录）。
    /// 调用方须先确认该会话无活跃回合。
    pub fn delete(&self, id: &str) -> PersistenceResult<bool> {
        let was_loaded = self.unload(id)?;
        let deleted_persisted = if let Some(backend) = self.ctx.session_persistence() {
            backend.delete_session(id)?
        } else {
            false
        };
        Ok(was_loaded || deleted_persisted)
    }

    /// 仅用于未加载的归档；调用方应优先使用已驻留会话的实时版本。
    pub fn archived_history(
        &self,
        id: &str,
        before: Option<u64>,
        limit: Option<usize>,
        version: Option<&str>,
    ) -> PersistenceResult<Option<persistence::ArchivedHistory>> {
        let Some(storage) = self.ctx.session_persistence() else {
            return Ok(None);
        };
        storage.load_history(id, before, limit, version)
    }

    /// 只读加载或快照指定会话（不写入内存缓存，也不执行悬挂工具调用修复/落盘）。
    pub fn inspect_readonly(&self, id: &str) -> Option<LoadedSession> {
        if let Some(existing) = self.sessions.lock().unwrap().get(id).cloned() {
            let inner = existing.inner.lock().unwrap();
            let max_seq = inner
                .log
                .last()
                .map_or(0, |e| e.seq)
                .max(inner.min_last_seq);
            return Some(LoadedSession {
                header: inner.header.clone(),
                entries: inner.log.clone(),
                max_persisted_seq: (max_seq > 0).then_some(max_seq),
                skipped_events: 0,
            });
        }
        let backend = self.ctx.session_persistence()?;
        backend.load_session(id).ok().flatten()
    }

    /// 只读窥视某个会话最后记录的选择：不水合进内存、不触发悬挂工具调用修复（后者会写库）。
    pub fn peek_selection(&self, session_id: &str) -> Option<SessionSelection> {
        if let Some(session) = self.sessions.lock().unwrap().get(session_id).cloned() {
            return session.latest_selection();
        }
        self.ctx
            .session_persistence()?
            .peek_selection(session_id)
            .ok()
            .flatten()
    }

    /// 优先从内存返回；若内存中不存在且挂载了持久化后端，则自动从后端水合重建（包含悬挂工具调用自愈）。
    pub fn get(&self, id: &str) -> Option<Arc<Session>> {
        if let Some(existing) = self.sessions.lock().unwrap().get(id).cloned() {
            return Some(existing);
        }

        let backend = self.ctx.session_persistence()?;
        match backend.load_session(id) {
            Ok(Some(mut loaded)) => {
                if loaded.skipped_events > 0 {
                    self.ctx.logger_named("session").warn(format!(
                        "会话 {id} 有 {} 条事件无法解析已跳过（常见于旧版二进制读新版写入的会话），其余历史已正常载入",
                        loaded.skipped_events
                    ));
                }
                let repaired = repair_dangling_tool_calls(&mut loaded);
                if !repaired.is_empty()
                    && let Err(err) = backend.append_events(id, &repaired)
                {
                    self.ctx
                        .logger_named("session")
                        .error(format!("持久化写入崩溃恢复条目失败 (session={id}): {err}"));
                }
                let session = Arc::new(Session::from_loaded(self.ctx.clone(), loaded));
                let (stored, inserted) = {
                    let mut guard = self.sessions.lock().unwrap();
                    if let Some(existing) = guard.get(id) {
                        (Arc::clone(existing), false)
                    } else {
                        guard.insert(id.to_string(), Arc::clone(&session));
                        (Arc::clone(&session), true)
                    }
                };
                if inserted {
                    self.ctx.emit(
                        EVENT_SESSION_LOADED,
                        SessionLoadedPayload {
                            session: Arc::clone(&stored),
                        },
                    );
                }
                Some(stored)
            }
            Ok(None) => None,
            Err(err) => {
                self.ctx
                    .logger_named("session")
                    .error(format!("从持久化后端加载会话失败 (session={id}): {err}"));
                None
            }
        }
    }

    pub fn get_or_create(&self, id: Option<String>) -> Arc<Session> {
        if let Some(ref existing_id) = id
            && !existing_id.is_empty()
            && let Some(session) = self.get(existing_id)
        {
            return session;
        }
        self.create(id)
    }

    /// 基于现有会话的 `up_to_seq` 前缀分叉出新会话（优先在持久化层同一事务内完成前缀复制）。
    pub fn fork(
        &self,
        from_session_id: &str,
        up_to_seq: u64,
        opts: SessionCreateOptions,
    ) -> PersistenceResult<Arc<Session>> {
        let parent = self.sessions.lock().unwrap().get(from_session_id).cloned();
        let backend = self.ctx.session_persistence();
        let parent_header = match (&parent, &backend) {
            (Some(session), _) => Some(session.header()),
            (None, Some(backend)) => backend.load_header(from_session_id)?,
            _ => None,
        }
        .ok_or_else(|| PersistenceError::NotFound(from_session_id.to_string()))?;

        let new_id = opts.id.unwrap_or_else(|| Uuid::new_v4().to_string());
        if new_id == from_session_id || self.contains_in_memory(&new_id) {
            return Err(PersistenceError::InvalidArgument(format!(
                "session \"{new_id}\" already exists"
            )));
        }
        let now = now_millis();
        let mut new_header = SessionHeader::new(new_id.clone(), now);
        new_header.cwd = opts
            .cwd
            .or(parent_header.cwd)
            .or_else(|| self.default_cwd());
        new_header.title = opts.title;
        new_header.title_source = new_header.title.as_ref().map(|_| TitleSource::Manual);
        new_header.parent_id = Some(from_session_id.to_string());
        new_header.fork_seq = Some(up_to_seq);

        let mut loaded = if let Some(backend) = &backend {
            backend.fork_session(from_session_id, up_to_seq, &new_header)?
        } else {
            let entries: Vec<SessionEntry> =
                parent.expect("in-memory parent").with_all_entries(|log| {
                    log.iter().filter(|e| e.seq <= up_to_seq).cloned().collect()
                });
            let max_seq = entries.last().map(|e| e.seq);
            LoadedSession {
                header: new_header,
                entries,
                max_persisted_seq: max_seq,
                skipped_events: 0,
            }
        };

        let repaired = repair_dangling_tool_calls(&mut loaded);
        if !repaired.is_empty()
            && let Some(backend) = self.ctx.session_persistence()
        {
            backend.append_events(&new_id, &repaired)?;
        }

        let child = Arc::new(Session::from_loaded(self.ctx.clone(), loaded));
        self.sessions
            .lock()
            .unwrap()
            .insert(new_id, Arc::clone(&child));
        self.ctx.emit(
            EVENT_SESSION_CREATED,
            SessionCreatedPayload {
                session: Arc::clone(&child),
            },
        );
        Ok(child)
    }

    pub fn list(&self) -> Vec<Arc<Session>> {
        self.sessions.lock().unwrap().values().cloned().collect()
    }

    /// 沿 `parent_id` 向上回溯会话谱系链（首元素为当前 `session_id`，最多 64 代，防环）。
    pub fn lineage_session_ids(&self, session_id: &str) -> Vec<String> {
        let mut chain = Vec::new();
        let mut cur = Some(session_id.to_string());
        let mut depth = 0usize;
        while let Some(id) = cur {
            if depth >= 64 || chain.contains(&id) {
                break;
            }
            chain.push(id.clone());
            depth += 1;
            let session = self.sessions.lock().unwrap().get(&id).cloned();
            cur = match session {
                Some(session) => session.header().parent_id,
                None => self
                    .ctx
                    .session_persistence()
                    .and_then(|p| p.load_header(&id).ok().flatten())
                    .and_then(|h| h.parent_id),
            };
        }
        chain
    }

    /// 列出全部会话头信息（若挂载持久化后端则直接按索引查询，否则汇总内存会话），按最近活跃时间倒序。
    pub fn list_headers(&self, query: &SessionListQuery) -> PersistenceResult<Vec<SessionHeader>> {
        if let Some(backend) = self.ctx.session_persistence() {
            return backend.list_sessions(query);
        }

        let mut headers: Vec<SessionHeader> = self
            .sessions
            .lock()
            .unwrap()
            .values()
            .map(|s| s.header())
            .filter(|h| {
                query
                    .cwd
                    .as_ref()
                    .is_none_or(|c| h.cwd.as_deref() == Some(c.as_str()))
            })
            .collect();
        headers.sort_by(|a, b| {
            b.updated_at_ms
                .cmp(&a.updated_at_ms)
                .then_with(|| a.id.cmp(&b.id))
        });
        if let Some(limit) = query.limit {
            headers.truncate(limit);
        }
        Ok(headers)
    }

    pub fn flush(&self, session_id: Option<&str>) -> PersistenceResult<()> {
        if let Some(backend) = self.ctx.session_persistence() {
            backend.flush(session_id)
        } else {
            Ok(())
        }
    }

    pub async fn flush_async(&self, session_id: Option<String>) -> PersistenceResult<()> {
        if let Some(backend) = self.ctx.session_persistence() {
            backend.flush_async(session_id).await
        } else {
            Ok(())
        }
    }

    pub fn clear(&self) {
        self.sessions.lock().unwrap().clear();
    }
}

impl Service for SessionStore {
    type Config = ();

    fn service_name() -> &'static str {
        "sessions"
    }

    fn plugin_name() -> &'static str {
        "SessionStore"
    }

    fn create(ctx: &Context, _config: Self::Config) -> Result<Arc<Self>, CordisError> {
        Ok(Arc::new(Self {
            ctx: ctx.clone(),
            sessions: Mutex::new(HashMap::new()),
            default_cwd: Mutex::new(None),
        }))
    }

    fn init(self: Arc<Self>, ctx: &Context) -> BoxFuture<'static, Result<(), CordisError>> {
        let store = Arc::downgrade(&self);
        let ctx = ctx.clone();
        Box::pin(async move {
            // 服务卸载前刷新持久化屏障，再清掉内存会话缓存
            ctx.effect("sessions.clear", || {
                Ok::<_, CordisError>(Some(Cleanup::async_fn(move || async move {
                    if let Some(s) = store.upgrade() {
                        let _ = s.flush_async(None).await;
                        s.clear();
                    }
                })))
            })?;
            Ok(())
        })
    }
}

pub trait SessionContextExt {
    fn sessions(&self) -> Result<Arc<SessionStore>, CordisError>;
}

impl SessionContextExt for Context {
    fn sessions(&self) -> Result<Arc<SessionStore>, CordisError> {
        self.service::<SessionStore>("sessions")
    }
}
