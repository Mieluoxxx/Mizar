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
    CwdPatch, EntryVisibility, HandoffDigest, HandoffKind, HistoryMessage, HistoryPage,
    LoadedSession, PinnedInput, PrunedToolResult, SESSION_FORMAT_VERSION, SegmentMeta,
    SessionCreateOptions, SessionEntry, SessionEvent, SessionHeader, SessionHeaderPatch,
    SessionListQuery, SessionSelection, SessionTraceEvent, TitlePatch, TitleSource,
    TitleSourcePatch, TraceSeverity, derive_session_title,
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
    pub session: Arc<Session>,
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
    handoff_indices: Vec<usize>,
    latest_handoff: Option<(usize, u64)>,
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
    fn next_seq(&self) -> u64 {
        self.log
            .last()
            .map_or(0, |e| e.seq)
            .max(self.min_last_seq)
            .saturating_add(1)
    }

    fn visible_indices(&self) -> &[usize] {
        if self.latest_handoff.is_some() {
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
        self.header.observe_turn(&entry.event);
        let idx = self.log.len();
        if let SessionEvent::Handoff { first_kept_seq, .. } = entry.event {
            self.handoff_indices.push(idx);
            let start = self
                .surface_indices
                .partition_point(|&i| self.log[i].seq < first_kept_seq);
            self.set_window(start, idx);
            self.latest_handoff = Some((idx, first_kept_seq));
            self.visible_version = entry.seq;
        } else if entry.is_surface() {
            self.surface_indices.push(idx);
            self.window_indices.push(idx);
            if let Some((checkpoint, boundary)) = self.latest_handoff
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

#[derive(Default)]
pub struct TurnHistory {
    owner: std::sync::Weak<Session>,
    mutation: u64,
    projected: usize,
    messages: Vec<mizar_llm::RequestMessage>,
}

impl TurnHistory {
    pub fn refresh(&mut self, session: &Arc<Session>) {
        session.with_visible_projection(|log, indices, pruned, version, _| {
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
                if let Some(message) = project_entry_message(log, &log[idx], pruned, None) {
                    push_model_message(&mut self.messages, message, AsRef::as_ref);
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
    ephemeral: bool,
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
                    SessionTraceEvent::TurnStart { turn, .. } | SessionTraceEvent::TurnEnd { turn, .. },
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
    let mut last_handoff: Option<(usize, u64, u64)> = None;
    for (idx, entry) in log.iter().enumerate() {
        if let SessionEvent::Handoff { first_kept_seq, .. } = &entry.event {
            last_handoff = Some((idx, entry.seq, *first_kept_seq));
        }
    }

    let Some((handoff_idx, handoff_seq, first_kept_seq)) = last_handoff else {
        return log
            .iter()
            .enumerate()
            .filter_map(|(i, e)| e.is_surface().then_some(i))
            .collect();
    };

    let mut indices = Vec::with_capacity(log.len().saturating_sub(handoff_idx) + 16);
    indices.push(handoff_idx);
    for (idx, entry) in log.iter().enumerate() {
        if entry.is_surface() && entry.seq >= first_kept_seq && entry.seq != handoff_seq {
            if matches!(entry.event, SessionEvent::Handoff { .. }) {
                continue;
            }
            indices.push(idx);
        }
    }
    indices
}

fn collect_segments_up_to(log: &[SessionEntry], up_to_seq: u64) -> Vec<SegmentMeta> {
    log.iter()
        .filter(|entry| entry.seq <= up_to_seq)
        .filter_map(|entry| match &entry.event {
            SessionEvent::Handoff { meta, .. } => Some(meta.clone()),
            _ => None,
        })
        .collect()
}

pub fn render_handoff_message(
    meta: &SegmentMeta,
    summary: &str,
    next_step: Option<&str>,
    digest: &HandoffDigest,
    all_segments: &[SegmentMeta],
) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "<mizar-handoff id=\"{}\" kind=\"{}\">",
        meta.id,
        meta.kind.as_str()
    );
    let segments = if all_segments.is_empty() {
        std::slice::from_ref(meta)
    } else {
        all_segments
    };
    out.push_str("<mizar-segments>\n");
    for seg in segments {
        let tags = if seg.tags.is_empty() {
            String::new()
        } else {
            format!(" tags=[{}]", seg.tags.join(", "))
        };
        let _ = writeln!(
            out,
            "- {} [{}] \"{}\"{} (seq {}..{}) -> read(\"session://current#{}\")",
            seg.id,
            seg.kind.as_str(),
            seg.title,
            tags,
            seg.seq_start,
            seg.seq_end,
            seg.id
        );
    }
    out.push_str("</mizar-segments>\n");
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
    out.push_str("<mizar-handoff-note>\n");
    if !meta.title.trim().is_empty() {
        let _ = writeln!(out, "Title: {}", meta.title.trim());
    }
    if !meta.tags.is_empty() {
        let _ = writeln!(out, "Tags: {}", meta.tags.join(", "));
    }
    out.push_str(summary.trim());
    out.push('\n');
    if let Some(next) = next_step.map(str::trim).filter(|s| !s.is_empty()) {
        let _ = writeln!(out, "\nNext step:\n{next}");
    }
    out.push_str("</mizar-handoff-note>\n");
    out.push_str("Note: Earlier turns were sealed into handoff segments. Use `read` on `session://current#index` or `session://current#<id>` (optional `?detail=tools` or `?detail=full`) when you need exact historical details. If anything here conflicts with later messages or current workspace files, trust the later messages and current files.\n");
    out.push_str("</mizar-handoff>");
    out
}

pub fn repair_dangling_tool_calls(loaded: &mut LoadedSession) -> Vec<SessionEntry> {
    let visible = collect_visible_indices(&loaded.entries);
    let mut pending = Vec::new();
    let mut last_result: HashMap<&str, usize> = HashMap::new();
    for (pos, idx) in visible.into_iter().enumerate() {
        match &loaded.entries[idx].event {
            SessionEvent::User { .. } | SessionEvent::Handoff { .. } => {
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
                nested_calls: Vec::new(),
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
                    SessionEvent::Handoff { .. } | SessionEvent::ToolResultPrune { .. } => break,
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
        let max_sealed = log
            .iter()
            .filter_map(|e| match &e.event {
                SessionEvent::Handoff { first_kept_seq, .. } => Some(*first_kept_seq),
                _ => None,
            })
            .max();
        header.sealed_up_to_seq = header.sealed_up_to_seq.max(max_sealed);
        let min_last_seq = min_last_seq.max(log.last().map_or(0, |e| e.seq));
        let turn_init = infer_turn_counter(&log);
        let mut inner = SessionInner {
            retired: false,
            header,
            min_last_seq,
            log: Vec::with_capacity(log.len()),
            surface_indices: Vec::new(),
            handoff_indices: Vec::new(),
            latest_handoff: None,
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
            ephemeral: false,
            turn_counter: AtomicU64::new(turn_init),
            ctx,
        }
    }

    pub fn is_ephemeral(&self) -> bool {
        self.ephemeral
    }

    fn persistence(&self) -> Option<Arc<SessionPersistenceHandle>> {
        if self.ephemeral {
            None
        } else {
            self.ctx.session_persistence()
        }
    }

    pub fn header(&self) -> SessionHeader {
        self.inner.lock().unwrap().header.clone()
    }

    pub fn next_turn(&self) -> u64 {
        self.turn_counter.fetch_add(1, Ordering::Relaxed) + 1
    }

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

    pub fn append_returning_seq(self: &Arc<Self>, event: SessionEvent) -> u64 {
        let persistence = self.persistence();
        let (entry, emitted_title) = {
            let mut inner = self.inner.lock().unwrap();
            let seq = inner.next_seq();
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
            } else if let SessionEvent::Handoff { first_kept_seq, .. } = &entry.event {
                inner.header.sealed_up_to_seq =
                    inner.header.sealed_up_to_seq.max(Some(*first_kept_seq));
                title_patch = Some(SessionHeaderPatch {
                    updated_at_ms: Some(ts),
                    sealed_up_to_seq: inner.header.sealed_up_to_seq,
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

    pub fn set_cwd(self: &Arc<Self>, cwd: Option<String>) -> bool {
        let persistence = self.persistence();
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

    pub fn set_title(self: &Arc<Self>, title: impl Into<String>) -> bool {
        self.set_title_with_source(title, TitleSource::Manual)
    }

    pub fn set_title_with_source(
        self: &Arc<Self>,
        title: impl Into<String>,
        source: TitleSource,
    ) -> bool {
        let cleaned = title.into().replace(['\r', '\n'], " ").trim().to_string();
        if cleaned.is_empty() {
            return false;
        }
        let persistence = self.persistence();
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
        let persistence = self.persistence();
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

    pub fn clear_title(self: &Arc<Self>) -> bool {
        let persistence = self.persistence();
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

    pub fn append_trace(self: &Arc<Self>, detail: SessionTraceEvent) {
        self.append(SessionEvent::Trace { detail });
    }

    pub fn latest_selection(&self) -> Option<SessionSelection> {
        let inner = self.inner.lock().unwrap();
        inner.latest_selection.clone()
    }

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

    #[allow(clippy::too_many_arguments)]
    pub fn handoff_at(
        self: &Arc<Self>,
        meta: SegmentMeta,
        summary: impl Into<String>,
        next_step: Option<String>,
        first_kept_seq: u64,
        tokens_before: Option<u64>,
        tokens_after: Option<u64>,
        digest: HandoffDigest,
    ) -> u64 {
        self.append_returning_seq(SessionEvent::Handoff {
            meta,
            summary: summary.into(),
            next_step,
            first_kept_seq,
            tokens_before,
            tokens_after,
            digest,
        })
    }

    pub fn list_segments(&self) -> Vec<SegmentMeta> {
        let inner = self.inner.lock().unwrap();
        inner
            .handoff_indices
            .iter()
            .filter_map(|&idx| match &inner.log[idx].event {
                SessionEvent::Handoff { meta, .. } => Some(meta.clone()),
                _ => None,
            })
            .collect()
    }

    pub fn next_segment_id(&self) -> String {
        let inner = self.inner.lock().unwrap();
        format!("seg-{:03}", inner.handoff_indices.len() + 1)
    }

    pub fn render_segment_index(&self) -> String {
        render_segment_index_for(&self.id, &self.list_segments())
    }

    pub fn read_segment_record(
        &self,
        segment_id: &str,
        detail: SegmentDetail,
    ) -> Result<SegmentReadRecord, String> {
        let inner = self.inner.lock().unwrap();
        read_segment_record_with_indices(&inner.log, &inner.handoff_indices, segment_id, detail)
    }

    pub fn read_segment(&self, segment_id: &str, detail: SegmentDetail) -> Result<String, String> {
        self.read_segment_record(segment_id, detail)
            .map(|rec| rec.content)
    }

    pub fn append_prune(self: &Arc<Self>, pruned: Vec<PrunedToolResult>) -> Option<u64> {
        if pruned.is_empty() {
            return None;
        }
        Some(self.append_returning_seq(SessionEvent::ToolResultPrune { pruned }))
    }

    pub fn pruned_map(&self) -> HashMap<u64, String> {
        let inner = self.inner.lock().unwrap();
        inner.pruned_map.clone()
    }

    pub fn last_seq(&self) -> u64 {
        self.inner.lock().unwrap().log.last().map_or(0, |e| e.seq)
    }

    pub fn latest_handoff_boundary(&self) -> Option<(u64, u64)> {
        let inner = self.inner.lock().unwrap();
        inner
            .latest_handoff
            .map(|(idx, seq)| (inner.log[idx].seq, seq))
    }

    pub fn latest_handoff_or_prune_seq(&self) -> u64 {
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
                .latest_handoff
                .is_none_or(|(_, boundary)| seq >= boundary)
        })
    }

    pub fn with_visible_and_pruned<R>(
        &self,
        f: impl FnOnce(&[SessionEntry], &[usize], &HashMap<u64, String>) -> R,
    ) -> R {
        self.with_visible_projection(|log, visible, pruned, _, _| f(log, visible, pruned))
    }

    pub fn with_visible_projection<R>(
        &self,
        f: impl FnOnce(&[SessionEntry], &[usize], &HashMap<u64, String>, u64, u64) -> R,
    ) -> R {
        let inner = self.inner.lock().unwrap();
        f(
            &inner.log,
            inner.visible_indices(),
            &inner.pruned_map,
            inner.visible_version,
            inner.next_seq(),
        )
    }

    pub fn flush(&self) -> PersistenceResult<()> {
        if let Some(backend) = self.persistence() {
            backend.flush(Some(&self.id))
        } else {
            Ok(())
        }
    }

    pub async fn flush_async(&self) -> PersistenceResult<()> {
        if let Some(backend) = self.persistence() {
            backend.flush_async(Some(self.id.clone())).await
        } else {
            Ok(())
        }
    }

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

    pub fn visible_log(&self) -> Vec<SessionEntry> {
        self.visible_log_with_next_seq().0
    }

    pub fn visible_log_with_next_seq(&self) -> (Vec<SessionEntry>, u64) {
        self.with_visible_projection(|log, indices, _, _, next_seq| {
            let visible = indices.iter().copied().map(|i| log[i].clone()).collect();
            (visible, next_seq)
        })
    }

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

    pub fn all_entries(&self) -> Vec<SessionEntry> {
        self.inner.lock().unwrap().log.clone()
    }

    pub fn with_all_entries<R>(&self, f: impl FnOnce(&[SessionEntry]) -> R) -> R {
        let inner = self.inner.lock().unwrap();
        f(&inner.log)
    }

    pub fn title_input_counts(&self) -> (usize, usize) {
        let inner = self.inner.lock().unwrap();
        (inner.log.len(), inner.title_input_count)
    }

    pub fn derive_messages(&self) -> Vec<Message> {
        self.derive_messages_snapshot().1
    }

    /// Project only the part about to be sealed, retaining the previous checkpoint
    /// even when it was written after the first retained input.
    pub fn derive_messages_for_handoff(&self, first_kept_seq: u64) -> Vec<Message> {
        self.with_visible_and_pruned(|log, indices, pruned| {
            let len = indices
                .iter()
                .take_while(|&&i| {
                    matches!(log[i].event, SessionEvent::Handoff { .. })
                        || log[i].seq < first_kept_seq
                })
                .count();
            project_messages(log, &indices[..len], pruned)
        })
    }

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
            project_history_page_from_indices(log, indices, pruned, before_seq, limit, None)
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

pub fn project_history_page(
    log: &[SessionEntry],
    before_seq: Option<u64>,
    limit: Option<usize>,
) -> HistoryPage {
    let indices = collect_visible_indices(log);
    let pruned_map = collect_pruned_map(log);
    project_history_page_from_indices(log, &indices, &pruned_map, before_seq, limit, None)
}

pub fn project_history_page_with_segments(
    log: &[SessionEntry],
    before_seq: Option<u64>,
    limit: Option<usize>,
    all_segments: &[SegmentMeta],
) -> HistoryPage {
    let indices = collect_visible_indices(log);
    let pruned_map = collect_pruned_map(log);
    let override_segments = (!all_segments.is_empty()).then_some(all_segments);
    project_history_page_from_indices(
        log,
        &indices,
        &pruned_map,
        before_seq,
        limit,
        override_segments,
    )
}

pub fn history_page_slice<T>(
    rows: &[T],
    before: Option<u64>,
    limit: Option<usize>,
    seq: impl Fn(&T) -> u64,
) -> (&[T], bool) {
    let end = match (before, rows) {
        (Some(b), [head, tail @ ..]) => {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SegmentDetail {
    #[default]
    Default,
    Tools,
    Full,
}

impl SegmentDetail {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Tools => "tools",
            Self::Full => "full",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "default" | "summary" => Some(Self::Default),
            "tools" => Some(Self::Tools),
            "full" => Some(Self::Full),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SegmentReadRecord {
    pub meta: SegmentMeta,
    pub digest: HandoffDigest,
    pub content: String,
}

pub fn list_segments_from_entries(log: &[SessionEntry]) -> Vec<SegmentMeta> {
    log.iter()
        .filter_map(|entry| match &entry.event {
            SessionEvent::Handoff { meta, .. } => Some(meta.clone()),
            _ => None,
        })
        .collect()
}

pub fn render_segment_index_for(session_id: &str, segments: &[SegmentMeta]) -> String {
    if segments.is_empty() {
        return "No sealed handoff segments in this session yet.".to_owned();
    }
    let mut out = format!(
        "Session {session_id} — Sealed Handoff Segments ({}):\n",
        segments.len()
    );
    for seg in segments {
        let tags = if seg.tags.is_empty() {
            "-".to_owned()
        } else {
            seg.tags.join(", ")
        };
        let _ = writeln!(
            out,
            "- {} [{}] {} | tags: [{}] | seq: {}..{} | uri: session://current#{}",
            seg.id,
            seg.kind.as_str(),
            seg.title,
            tags,
            seg.seq_start,
            seg.seq_end,
            seg.id
        );
    }
    out.push_str("\nUse read(\"session://current#<id>\") for conversation text, or append ?detail=tools / ?detail=full.");
    out
}

pub fn read_segment_record_from_entries(
    log: &[SessionEntry],
    segment_id: &str,
    detail: SegmentDetail,
) -> Result<SegmentReadRecord, String> {
    let handoff_indices: Vec<usize> = log
        .iter()
        .enumerate()
        .filter_map(|(idx, entry)| {
            matches!(entry.event, SessionEvent::Handoff { .. }).then_some(idx)
        })
        .collect();
    read_segment_record_with_indices(log, &handoff_indices, segment_id, detail)
}

fn read_segment_record_with_indices(
    log: &[SessionEntry],
    handoff_indices: &[usize],
    segment_id: &str,
    detail: SegmentDetail,
) -> Result<SegmentReadRecord, String> {
    let handoff_entry = handoff_indices
        .iter()
        .map(|&idx| &log[idx])
        .find(|entry| {
            matches!(
                &entry.event,
                SessionEvent::Handoff { meta, .. } if meta.id == segment_id
            )
        })
        .ok_or_else(|| {
            let known: Vec<&str> = handoff_indices
                .iter()
                .filter_map(|&idx| match &log[idx].event {
                    SessionEvent::Handoff { meta, .. } => Some(meta.id.as_str()),
                    _ => None,
                })
                .collect();
            if known.is_empty() {
                format!(
                    "Unknown segment '{segment_id}': this session has no sealed handoff segments yet."
                )
            } else {
                format!(
                    "Unknown segment '{segment_id}'. Available segments: {}",
                    known.join(", ")
                )
            }
        })?;

    let SessionEvent::Handoff {
        meta,
        summary,
        next_step,
        digest,
        ..
    } = &handoff_entry.event
    else {
        unreachable!();
    };

    let mut out = String::new();
    let _ = writeln!(out, "# {} — {}", meta.id, meta.title);
    let tags = if meta.tags.is_empty() {
        "-".to_owned()
    } else {
        meta.tags.join(", ")
    };
    let _ = writeln!(
        out,
        "Kind: {} | Tags: [{}] | Seq: {}..{} | Detail: {}",
        meta.kind.as_str(),
        tags,
        meta.seq_start,
        meta.seq_end,
        detail.as_str()
    );
    let _ = writeln!(out, "\n## Handoff Summary\n{}", summary.trim());
    if let Some(next) = next_step
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let _ = writeln!(out, "\n## Next Step\n{next}");
    }
    if !digest.modified_files.is_empty() {
        out.push_str("\n## Modified Files\n");
        for path in &digest.modified_files {
            let _ = writeln!(out, "- {path}");
        }
    }
    if !digest.commands_run.is_empty() {
        out.push_str("\n## Commands Run\n");
        for cmd in &digest.commands_run {
            let _ = writeln!(out, "- {cmd}");
        }
    }

    out.push_str("\n## Transcript\n");
    let mut rendered_any = false;
    for entry in log {
        if entry.seq < meta.seq_start || entry.seq > meta.seq_end {
            continue;
        }
        if entry.seq == handoff_entry.seq {
            continue;
        }
        match &entry.event {
            SessionEvent::User { text, images, .. } => {
                rendered_any = true;
                let _ = writeln!(out, "\n[seq {} | user]", entry.seq);
                out.push_str(text.trim_end());
                out.push('\n');
                if !images.is_empty() {
                    let _ = writeln!(out, "({} image attachment(s))", images.len());
                }
            }
            SessionEvent::ContextNotice { source, text, .. }
                if matches!(detail, SegmentDetail::Full) =>
            {
                rendered_any = true;
                let _ = writeln!(out, "\n[seq {} | notice:{source}]", entry.seq);
                out.push_str(text.trim_end());
                out.push('\n');
            }
            SessionEvent::Assistant { blocks, .. } => {
                let mut buf = String::new();
                for block in blocks {
                    match block {
                        ContentBlock::Text { text } if !text.trim().is_empty() => {
                            buf.push_str(text.trim_end());
                            buf.push('\n');
                        }
                        ContentBlock::Reasoning { text }
                            if matches!(detail, SegmentDetail::Full) && !text.trim().is_empty() =>
                        {
                            let _ = writeln!(buf, "<reasoning>\n{}\n</reasoning>", text.trim_end());
                        }
                        ContentBlock::ToolCall {
                            name, arguments, ..
                        } if matches!(detail, SegmentDetail::Tools | SegmentDetail::Full) => {
                            let preview = if matches!(detail, SegmentDetail::Full) {
                                arguments.as_str()
                            } else {
                                truncate_chars(arguments, 240)
                            };
                            let _ = writeln!(buf, "[tool_call {name}] {preview}");
                        }
                        _ => {}
                    }
                }
                if !buf.is_empty() {
                    rendered_any = true;
                    let _ = writeln!(out, "\n[seq {} | assistant]", entry.seq);
                    out.push_str(&buf);
                }
            }
            SessionEvent::ToolResult {
                name,
                content,
                is_error,
                ..
            } if matches!(detail, SegmentDetail::Tools | SegmentDetail::Full) => {
                rendered_any = true;
                let status = if *is_error { "error" } else { "ok" };
                let _ = writeln!(out, "\n[seq {} | tool_result:{name} ({status})]", entry.seq);
                if matches!(detail, SegmentDetail::Full) {
                    out.push_str(content.trim_end());
                } else {
                    out.push_str(truncate_chars(content.trim_end(), 400));
                }
                out.push('\n');
            }
            SessionEvent::BashExecution {
                command,
                output,
                exit_code,
                exclude_from_context,
                ..
            } if !*exclude_from_context => {
                rendered_any = true;
                let _ = writeln!(
                    out,
                    "\n[seq {} | bash] `{command}` (exit={exit_code:?})",
                    entry.seq
                );
                if matches!(detail, SegmentDetail::Tools | SegmentDetail::Full)
                    && !output.trim().is_empty()
                {
                    if matches!(detail, SegmentDetail::Full) {
                        out.push_str(output.trim_end());
                    } else {
                        out.push_str(truncate_chars(output.trim_end(), 400));
                    }
                    out.push('\n');
                }
            }
            _ => {}
        }
    }
    if !rendered_any {
        out.push_str("(no transcript entries recorded in this seq range)\n");
    }
    Ok(SegmentReadRecord {
        meta: meta.clone(),
        digest: digest.clone(),
        content: out,
    })
}

fn truncate_chars(text: &str, max_chars: usize) -> &str {
    match text.char_indices().nth(max_chars) {
        Some((idx, _)) => &text[..idx],
        None => text,
    }
}

fn project_history_page_from_indices(
    log: &[SessionEntry],
    indices: &[usize],
    pruned_map: &HashMap<u64, String>,
    before_seq: Option<u64>,
    limit: Option<usize>,
    segments_override: Option<&[SegmentMeta]>,
) -> HistoryPage {
    let (page, has_more) = history_page_slice(indices, before_seq, limit, |&i| log[i].seq);
    let mut all = Vec::with_capacity(page.len());
    for &idx in page {
        let entry = &log[idx];
        if let Some((message, source, metadata)) =
            project_entry_for_history(log, entry, pruned_map, segments_override)
        {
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
    log: &[SessionEntry],
    entry: &SessionEntry,
    pruned_map: &HashMap<u64, String>,
    segments_override: Option<&[SegmentMeta]>,
) -> Option<Message> {
    match &entry.event {
        SessionEvent::ContextNotice {
            format,
            source,
            text,
            images,
        } => Some(Message::Context {
            format: *format,
            source: source.clone(),
            content: text.clone(),
            images: images.clone(),
        }),
        SessionEvent::User { text, images, .. } => Some(Message::User {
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
        SessionEvent::Handoff {
            meta,
            summary,
            next_step,
            digest,
            ..
        } => {
            let owned_segments;
            let segments: &[SegmentMeta] = match segments_override {
                Some(all) => match all.iter().position(|seg| seg.id == meta.id) {
                    Some(pos) => &all[..=pos],
                    None => all,
                },
                None => {
                    owned_segments = collect_segments_up_to(log, entry.seq);
                    &owned_segments
                }
            };
            Some(Message::context(
                "handoff",
                render_handoff_message(meta, summary, next_step.as_deref(), digest, segments),
            ))
        }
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
            Some(Message::context("bash-execution", content))
        }
        SessionEvent::ToolResultPrune { .. }
        | SessionEvent::ActiveTools { .. }
        | SessionEvent::Selection { .. }
        | SessionEvent::Trace { .. } => None,
    }
}

fn project_entry_for_history(
    log: &[SessionEntry],
    entry: &SessionEntry,
    pruned_map: &HashMap<u64, String>,
    segments_override: Option<&[SegmentMeta]>,
) -> Option<(Message, Option<String>, Option<serde_json::Value>)> {
    // Bridge v2 history carries the notice source separately from the user-shaped body.
    let message = match project_entry_message(log, entry, pruned_map, segments_override)? {
        Message::Context {
            content, images, ..
        } => Message::user_with_images(content, images),
        message => message,
    };
    let (source, metadata) = match &entry.event {
        SessionEvent::User { metadata, .. } => (None, metadata.clone()),
        SessionEvent::ContextNotice { source, .. } => (Some(source.clone()), None),
        SessionEvent::Handoff {
            meta,
            next_step,
            tokens_before,
            tokens_after,
            digest,
            ..
        } => (
            Some("handoff".to_owned()),
            Some(serde_json::json!({
                "handoff": meta,
                "digest": digest,
                "nextStep": next_step,
                "tokensBefore": tokens_before,
                "tokensAfter": tokens_after,
            })),
        ),
        _ => (None, None),
    };
    Some((message, source, metadata))
}

// Older logs and concurrent notice injection can interleave context with a tool batch.
// Move only the result in the model view. History and stored sequence numbers stay intact.
fn push_model_message<T: From<Message>>(
    messages: &mut Vec<T>,
    message: Message,
    view: impl Fn(&T) -> &Message,
) {
    if matches!(message, Message::Tool { .. }) {
        let mut index = messages.len();
        while index > 0 && matches!(view(&messages[index - 1]), Message::Context { .. }) {
            index -= 1;
        }
        messages.insert(index, message.into());
    } else {
        messages.push(message.into());
    }
}

fn project_messages(
    log: &[SessionEntry],
    indices: &[usize],
    pruned_map: &HashMap<u64, String>,
) -> Vec<Message> {
    let mut messages = Vec::with_capacity(indices.len());
    for &idx in indices {
        if let Some(message) = project_entry_message(log, &log[idx], pruned_map, None) {
            push_model_message(&mut messages, message, |m| m);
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
        self.create_session(opts, false)
    }

    /// Transient workers need a loaded session for tools and events, but no archive or writer lease.
    pub fn create_ephemeral(&self, opts: SessionCreateOptions) -> Arc<Session> {
        self.create_session(opts, true)
    }

    fn create_session(&self, opts: SessionCreateOptions, ephemeral: bool) -> Arc<Session> {
        let id = opts.id.unwrap_or_else(|| Uuid::new_v4().to_string());
        let now = now_millis();
        let mut header = SessionHeader::new(id.clone(), now);
        header.cwd = opts.cwd.or_else(|| self.default_cwd());
        header.title = opts.title;
        header.title_source = header.title.as_ref().map(|_| TitleSource::Manual);
        header.parent_id = opts.parent_id;
        header.fork_seq = opts.fork_seq;
        header.owner_session_id = opts.owner_session_id;
        header.root_session_id = opts.root_session_id;

        let mut session = Session::from_parts(self.ctx.clone(), header.clone(), Vec::new());
        session.ephemeral = ephemeral;
        let session = Arc::new(session);
        self.sessions
            .lock()
            .unwrap()
            .insert(id, Arc::clone(&session));

        if let Some(backend) = session.persistence()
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

    pub fn get_loaded(&self, id: &str) -> Option<Arc<Session>> {
        self.sessions.lock().unwrap().get(id).cloned()
    }

    /// Reads an in-memory or archived session without residing it in memory,
    /// emitting load events, or appending crash-recovery entries.
    pub fn load_readonly(&self, id: &str) -> PersistenceResult<Option<Arc<Session>>> {
        if let Some(existing) = self.get_loaded(id) {
            return Ok(Some(existing));
        }
        let Some(backend) = self.ctx.session_persistence() else {
            return Ok(None);
        };
        let Some(loaded) = backend.load_session(id)? else {
            return Ok(None);
        };
        Ok(Some(Arc::new(Session::from_loaded(
            self.ctx.clone(),
            loaded,
        ))))
    }

    pub fn unload(&self, id: &str) -> PersistenceResult<bool> {
        let Some(session) = self.sessions.lock().unwrap().get(id).cloned() else {
            return Ok(false);
        };
        self.unload_instance(&session)
    }

    pub fn unload_instance(&self, session: &Arc<Session>) -> PersistenceResult<bool> {
        let id = session.id.as_str();
        if !self
            .sessions
            .lock()
            .unwrap()
            .get(id)
            .is_some_and(|s| Arc::ptr_eq(s, session))
        {
            return Ok(false);
        }
        {
            let mut inner = session.inner.lock().unwrap();
            if inner.retired {
                return Ok(false);
            }
            inner.retired = true;
        }
        let release = session.flush().and_then(|()| {
            if let Some(backend) = session.persistence() {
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
            if !sessions.get(id).is_some_and(|s| Arc::ptr_eq(s, session)) {
                return Ok(false);
            }
            sessions.remove(id);
        }

        self.ctx.emit(
            EVENT_SESSION_UNLOADED,
            SessionUnloadedPayload {
                session_id: id.to_owned(),
                session: Arc::clone(session),
            },
        );
        Ok(true)
    }

    pub fn delete(&self, id: &str) -> PersistenceResult<bool> {
        let was_loaded = self.unload(id)?;
        let deleted_persisted = if let Some(backend) = self.ctx.session_persistence() {
            backend.delete_session(id)?
        } else {
            false
        };
        Ok(was_loaded || deleted_persisted)
    }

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

    pub fn archived_segments(&self, id: &str) -> PersistenceResult<Option<Vec<SegmentMeta>>> {
        let Some(storage) = self.ctx.session_persistence() else {
            return Ok(None);
        };
        storage.load_segments(id)
    }

    pub fn archived_segment(
        &self,
        id: &str,
        segment_id: &str,
        detail: SegmentDetail,
    ) -> PersistenceResult<Option<Result<SegmentReadRecord, String>>> {
        let Some(storage) = self.ctx.session_persistence() else {
            return Ok(None);
        };
        storage.load_segment(id, segment_id, detail)
    }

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

    pub fn get(&self, id: &str) -> Option<Arc<Session>> {
        self.get_inner(id, false)
    }

    /// Children are driven by their owner. Reject them before replay or crash repair.
    pub fn get_for_resume(&self, id: &str) -> Option<Arc<Session>> {
        self.get_inner(id, true)
    }

    fn get_inner(&self, id: &str, user_resume: bool) -> Option<Arc<Session>> {
        if let Some(existing) = self.get_loaded(id) {
            return (!user_resume
                || (!existing.is_ephemeral() && !existing.header().is_subagent()))
            .then_some(existing);
        }

        let backend = self.ctx.session_persistence()?;
        match backend.load_session(id) {
            Ok(Some(loaded)) if user_resume && loaded.header.is_subagent() => None,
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
            let max_seq = entries.iter().map(|e| e.seq).max();
            new_header.fork_seq = max_seq;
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

    pub fn list_headers(&self, query: &SessionListQuery) -> PersistenceResult<Vec<SessionHeader>> {
        if let Some(backend) = self.ctx.session_persistence() {
            return backend.list_sessions(query);
        }

        let mut headers: Vec<SessionHeader> = self
            .sessions
            .lock()
            .unwrap()
            .values()
            .filter(|s| !s.is_ephemeral())
            .map(|s| s.header())
            .filter(|h| {
                if let Some(owner_id) = query.owner_session_id.as_deref() {
                    if h.owner_session_id.as_deref() != Some(owner_id) {
                        return false;
                    }
                } else if !query.include_subagents && h.is_subagent() {
                    return false;
                }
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
