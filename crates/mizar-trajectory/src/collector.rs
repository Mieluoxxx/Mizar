use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};

use cordis::{BoxFuture, Context, CordisError, Service};
use mizar_agent_loop::{
    AgentRetryEvent, AgentStepEndEvent, AgentStepFirstTokenEvent, AgentStepStartEvent,
    AgentToolCallEvent, AgentTurnEndEvent, AgentTurnStartEvent, EVENT_AGENT_RETRY,
    EVENT_AGENT_STEP_END, EVENT_AGENT_STEP_FIRST_TOKEN, EVENT_AGENT_STEP_START,
    EVENT_AGENT_TOOL_CALL, EVENT_AGENT_TURN_END, EVENT_AGENT_TURN_START,
};
use mizar_llm::now_millis;
use mizar_session::{
    EVENT_SESSION_CREATED, EVENT_SESSION_EVENT, Session, SessionCreatedPayload, SessionEntry,
    SessionEvent, SessionEventPayload, SessionListQuery, SessionPersistenceContextExt,
    SessionStore, SessionTraceEvent, TraceSeverity,
};
use mizar_tools::{EVENT_TOOLS_RESULT, ToolResultEvent};
use serde_json::json;

use mizar_trajectory_core::{
    DetectorConfig, IncrementalDetector, IncrementalFolder, SessionStats, Severity, TimelineMode,
    TraceEvent, TraceEventKind, TrajectoryFinding, TrajectoryReport, TrajectorySummary,
    derive_timeline, fold_trajectory, preview_chars,
};

use crate::export::{TraceExportMeta, TrajectoryExport, build_trajectory_export};
use crate::guard::{EVENT_GUARD_REPEAT, GuardRepeatEvent, GuardSignalKind};

pub const EVENT_TRAJECTORY_EVENT: &str = "trajectory/event";
pub const EVENT_TRAJECTORY_ANOMALY: &str = "trajectory/anomaly";

#[derive(Clone)]
pub struct TrajectoryEventEmitted {
    pub session_id: String,
    pub event: TraceEvent,
}

#[derive(Clone)]
pub struct TrajectoryAnomalyEvent {
    pub session_id: String,
    pub finding: TrajectoryFinding,
}

#[derive(Debug, Clone, Default)]
pub struct TrajectoryConfig {
    pub detector: DetectorConfig,
    pub export_dir: Option<PathBuf>,
}

fn map_from_session_severity(s: TraceSeverity) -> Severity {
    match s {
        TraceSeverity::Info => Severity::Info,
        TraceSeverity::Warn => Severity::Warn,
        TraceSeverity::Error => Severity::Error,
    }
}

fn map_to_session_severity(s: Severity) -> TraceSeverity {
    match s {
        Severity::Info => TraceSeverity::Info,
        Severity::Warn => TraceSeverity::Warn,
        Severity::Error => TraceSeverity::Error,
    }
}

enum ProjectedEntry {
    Event(Box<TraceEvent>),
    BlockedCall(String),
}

impl ProjectedEntry {
    fn apply(self, blocked_ids: &mut HashSet<String>) -> Option<TraceEvent> {
        match self {
            Self::BlockedCall(id) => {
                blocked_ids.insert(id);
                None
            }
            Self::Event(mut ev) => {
                if let TraceEventKind::ToolResult {
                    tool_call_id,
                    blocked,
                    ..
                } = &mut ev.kind
                {
                    *blocked = blocked_ids.remove(tool_call_id);
                }
                Some(*ev)
            }
        }
    }
}

fn entry_to_trace_event(
    session_id: &str,
    entry: &SessionEntry,
    blocked_ids: &mut HashSet<String>,
) -> Option<TraceEvent> {
    project_entry(session_id, entry)?.apply(blocked_ids)
}

fn project_entry(session_id: &str, entry: &SessionEntry) -> Option<ProjectedEntry> {
    let kind = match &entry.event {
        SessionEvent::User { text, .. } => TraceEventKind::UserMessage { text: text.clone() },
        SessionEvent::ContextNotice { source, text, .. } => TraceEventKind::ContextNotice {
            source: source.clone(),
            text: text.clone(),
        },
        SessionEvent::Handoff {
            meta,
            summary,
            first_kept_seq,
            ..
        } => TraceEventKind::ContextNotice {
            source: "handoff".to_string(),
            text: format!(
                "[上下文交接 {}（{}，保留自 #{first_kept_seq}）] {summary}",
                meta.id, meta.title
            ),
        },
        SessionEvent::Assistant { blocks, usage, .. } => {
            let text: String = blocks.iter().filter_map(|b| b.as_text()).collect();
            let reasoning: String = blocks.iter().filter_map(|b| b.as_reasoning()).collect();
            let tool_calls = blocks.iter().filter_map(|b| b.to_tool_call()).collect();
            TraceEventKind::AssistantMessage {
                text,
                reasoning,
                tool_calls,
                usage: *usage,
            }
        }
        SessionEvent::ToolResult {
            tool_call_id,
            nested_calls,
            name,
            content,
            is_error,
            ..
        } => TraceEventKind::ToolResult {
            tool_call_id: tool_call_id.clone(),
            nested_calls: nested_calls.clone(),
            name: name.clone(),
            content: content.clone(),
            is_error: *is_error,
            blocked: false,
        },
        SessionEvent::BashExecution {
            command,
            output,
            exit_code,
            cancelled,
            exclude_from_context,
        } => {
            let source = if *exclude_from_context {
                "bash-local"
            } else {
                "bash-context"
            };
            let mut text = format!("! {command}\n");
            if *cancelled {
                text.push_str("[cancelled]\n");
            } else if let Some(code) = exit_code
                && *code != 0
            {
                text.push_str(&format!("[exit code: {code}]\n"));
            }
            if !output.is_empty() {
                text.push_str(output);
            }
            TraceEventKind::ContextNotice {
                source: source.to_string(),
                text,
            }
        }
        SessionEvent::ToolResultPrune { .. }
        | SessionEvent::ActiveTools { .. }
        | SessionEvent::Selection { .. } => return None,
        SessionEvent::Trace { detail } => match detail {
            SessionTraceEvent::TurnStart { turn, .. } => TraceEventKind::TurnStart { turn: *turn },
            SessionTraceEvent::TurnEnd { turn, reason } => TraceEventKind::TurnEnd {
                turn: *turn,
                reason: reason.clone(),
            },
            SessionTraceEvent::StepStart {
                turn,
                step,
                system_prompt_chars,
                tools_count,
            } => TraceEventKind::StepStart {
                turn: *turn,
                step: *step,
                system_prompt_chars: *system_prompt_chars,
                tools_count: *tools_count,
            },
            SessionTraceEvent::StepRetry {
                turn,
                step,
                attempt,
                max_attempts,
                delay_ms,
                reason,
                reset_draft,
            } => TraceEventKind::StepRetry {
                turn: *turn,
                step: *step,
                attempt: *attempt,
                max_attempts: *max_attempts,
                delay_ms: *delay_ms,
                reason: reason.clone(),
                reset_draft: *reset_draft,
            },
            SessionTraceEvent::FirstToken { turn, step } => TraceEventKind::FirstToken {
                turn: *turn,
                step: *step,
            },
            SessionTraceEvent::StepEnd {
                turn,
                step,
                outcome,
                usage,
            } => TraceEventKind::StepEnd {
                turn: *turn,
                step: *step,
                outcome: outcome.clone(),
                usage: *usage,
            },
            SessionTraceEvent::ToolCall {
                turn,
                step,
                call_id,
                name,
                arguments,
            } => TraceEventKind::ToolCall {
                turn: *turn,
                step: *step,
                call_id: call_id.clone(),
                name: name.clone(),
                arguments: arguments.clone(),
            },
            SessionTraceEvent::ToolOutcome {
                tool_call_id,
                blocked,
                duration_ms: _,
            } => {
                return blocked.then(|| ProjectedEntry::BlockedCall(tool_call_id.clone()));
            }
            SessionTraceEvent::Anomaly {
                rule_id,
                severity,
                summary,
                turn,
                step,
                evidence,
                ..
            } => TraceEventKind::Anomaly {
                rule_id: rule_id.clone(),
                severity: map_from_session_severity(*severity),
                turn: *turn,
                step: *step,
                summary: summary.clone(),
                evidence: evidence.clone(),
            },
            SessionTraceEvent::HandoffStart { .. }
            | SessionTraceEvent::HandoffEnd { .. }
            | SessionTraceEvent::TurnNotice { .. } => {
                return None;
            }
        },
    };

    Some(ProjectedEntry::Event(Box::new(TraceEvent {
        seq: entry.seq,
        ts_ms: entry.ts,
        session_id: session_id.to_string(),
        kind,
    })))
}

pub fn trace_events_from_entries(session_id: &str, entries: &[SessionEntry]) -> Vec<TraceEvent> {
    let mut blocked_ids = HashSet::new();
    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        if let Some(ev) = entry_to_trace_event(session_id, entry, &mut blocked_ids) {
            out.push(ev);
        }
    }
    out
}

pub fn trace_events_from_session(session: &Session) -> Vec<TraceEvent> {
    session.with_all_entries(|entries| trace_events_from_entries(&session.id, entries))
}

#[derive(Default)]
struct SessionTraceBuffer {
    standalone_events: Vec<TraceEvent>,
    current_turn: u64,
    current_step: usize,
    pending_tool_calls: VecDeque<(String, String)>,
    blocked_tool_calls: HashSet<String>,
    emitted_finding_keys: HashSet<(String, Option<u64>)>,
    inc_mode_managed: bool,
    inc_last_entry_count: usize,
    managed_session: Weak<Session>,
    revision: u64,
    inc_event_count: usize,
    inc_blocked_tool_calls: HashSet<String>,
    inc_folder: Option<IncrementalFolder>,
    inc_detector: Option<IncrementalDetector>,
    standalone_synced: usize,
    settled_event_cursor: usize,
    settled_r06_cursor: usize,
}

impl SessionTraceBuffer {
    fn reset_incremental(&mut self, session_id: &str, cfg: &DetectorConfig, managed: bool) {
        self.inc_mode_managed = managed;
        self.inc_last_entry_count = 0;
        self.managed_session = Weak::new();
        self.revision += 1;
        self.inc_event_count = 0;
        self.inc_blocked_tool_calls.clear();
        self.inc_folder = Some(IncrementalFolder::new(session_id));
        self.inc_detector = Some(IncrementalDetector::new(cfg.clone()));
        self.standalone_synced = 0;
        self.settled_event_cursor = 0;
        self.settled_r06_cursor = 0;
    }

    fn ensure_incremental(&mut self, session_id: &str, cfg: &DetectorConfig, managed: bool) {
        if self.inc_folder.is_none()
            || self.inc_detector.is_none()
            || self.inc_mode_managed != managed
        {
            self.reset_incremental(session_id, cfg, managed);
        }
    }

    fn sync_standalone(&mut self, session_id: &str, cfg: &DetectorConfig) {
        if self.standalone_events.len() < self.standalone_synced {
            self.reset_incremental(session_id, cfg, false);
        } else {
            self.ensure_incremental(session_id, cfg, false);
        }
        let folder = self.inc_folder.as_mut().expect("folder initialized");
        let detector = self.inc_detector.as_mut().expect("detector initialized");
        for ev in &self.standalone_events[self.standalone_synced..] {
            folder.push_event(ev);
            detector.push_event(ev, folder.records());
            self.inc_event_count += 1;
        }
        if self.standalone_synced != self.standalone_events.len() {
            self.revision += 1;
        }
        self.standalone_synced = self.standalone_events.len();
    }

    fn drain_new_findings(&mut self) -> Vec<TrajectoryFinding> {
        let Some(detector) = self.inc_detector.as_ref() else {
            return Vec::new();
        };
        let candidates =
            detector.collect_new_findings(self.settled_event_cursor, self.settled_r06_cursor);
        self.settled_event_cursor = detector.settled_event_len();
        self.settled_r06_cursor = detector.settled_r06_len();

        let mut fresh = Vec::new();
        for finding in candidates {
            let key = (finding.rule_id.clone(), finding.seq);
            if self.emitted_finding_keys.insert(key) {
                fresh.push(finding);
            }
        }
        fresh
    }
}

#[derive(Debug, Clone)]
pub struct TrajectoryStatsSummary {
    pub stats: SessionStats,
    pub event_count: usize,
    pub findings_count: usize,
    pub has_errors: bool,
}

impl TrajectoryStatsSummary {
    fn for_list(self, session_id: String) -> TrajectorySummary {
        TrajectorySummary {
            session_id,
            event_count: self.event_count,
            turns: self.stats.turns,
            steps: self.stats.steps,
            tool_calls: self.stats.tool_calls,
            findings_count: self.findings_count,
            has_errors: self.has_errors,
        }
    }
}

pub type AnomalyFinding = TrajectoryFinding;

struct CachedReport {
    revision: u64,
    mode: TimelineMode,
    report: Arc<TrajectoryReport>,
}

pub struct TrajectoryRuntime {
    ctx: Context,
    config: TrajectoryConfig,
    buffers: Mutex<HashMap<String, SessionTraceBuffer>>,
    reports: Mutex<VecDeque<CachedReport>>,
    export_files: Mutex<VecDeque<(String, File)>>,
}

impl TrajectoryRuntime {
    fn session_in_memory(&self, session_id: &str) -> bool {
        self.ctx
            .get::<SessionStore>("sessions")
            .is_some_and(|s| s.contains_in_memory(session_id))
    }

    fn resolve_session(&self, session_id: &str) -> Option<Arc<Session>> {
        self.ctx
            .get::<SessionStore>("sessions")
            .and_then(|s| s.get(session_id))
    }

    fn sync_managed_session(&self, session: &Arc<Session>) {
        let source = Arc::downgrade(session);
        let start = {
            let mut buffers = self.buffers.lock().unwrap();
            let buf = buffers.entry(session.id.clone()).or_default();
            if !buf.managed_session.ptr_eq(&source) {
                if buf.inc_mode_managed {
                    buf.emitted_finding_keys.clear();
                }
                buf.reset_incremental(&session.id, &self.config.detector, true);
                buf.managed_session = source.clone();
            }
            buf.inc_last_entry_count
        };
        let (end, updates) = session.with_all_entries(|entries| {
            let updates: Vec<_> = entries[start..]
                .iter()
                .enumerate()
                .filter_map(|(offset, entry)| {
                    Some((start + offset, project_entry(&session.id, entry)?))
                })
                .collect();
            (entries.len(), updates)
        });
        if end == start {
            return;
        }
        let mut buffers = self.buffers.lock().unwrap();
        let Some(buf) = buffers.get_mut(&session.id) else {
            return;
        };
        if !buf.managed_session.ptr_eq(&source) || end <= buf.inc_last_entry_count {
            return;
        }
        let folder = buf.inc_folder.as_mut().expect("folder initialized");
        let detector = buf.inc_detector.as_mut().expect("detector initialized");
        for (idx, update) in updates {
            if idx >= buf.inc_last_entry_count
                && let Some(event) = update.apply(&mut buf.inc_blocked_tool_calls)
            {
                folder.push_event(&event);
                detector.push_event(&event, folder.records());
                buf.inc_event_count += 1;
            }
        }
        buf.inc_last_entry_count = end;
        buf.revision += 1;
    }

    fn with_synced_buffer<R>(
        &self,
        session_id: &str,
        f: impl FnOnce(&mut SessionTraceBuffer) -> R,
    ) -> Option<R> {
        if let Some(session) = self.resolve_session(session_id) {
            self.sync_managed_session(&session);
            let mut buffers = self.buffers.lock().unwrap();
            let buf = buffers.get_mut(session_id)?;
            return buf
                .managed_session
                .ptr_eq(&Arc::downgrade(&session))
                .then(|| f(buf));
        }
        let mut buffers = self.buffers.lock().unwrap();
        let buf = buffers.get_mut(session_id)?;
        buf.sync_standalone(session_id, &self.config.detector);
        Some(f(buf))
    }

    fn write_export_line(&self, session_id: &str, event: &TraceEvent) {
        let Some(dir) = &self.config.export_dir else {
            return;
        };
        let Ok(mut line) = serde_json::to_vec(event) else {
            return;
        };
        line.push(b'\n');
        let mut files = self.export_files.lock().unwrap();
        let mut file = if let Some(pos) = files.iter().position(|(id, _)| id == session_id) {
            files.remove(pos).unwrap()
        } else {
            if std::fs::create_dir_all(dir).is_err() {
                return;
            }
            let Ok(file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join(format!("{session_id}.jsonl")))
            else {
                return;
            };
            (session_id.to_owned(), file)
        };
        if file.1.write_all(&line).is_ok() {
            const MAX_OPEN_FILES: usize = 32;
            if files.len() == MAX_OPEN_FILES {
                files.pop_front();
            }
            files.push_back(file);
        }
    }

    fn emit_trace_event(&self, session_id: &str, event: TraceEvent) {
        self.write_export_line(session_id, &event);
        self.ctx.emit(
            EVENT_TRAJECTORY_EVENT,
            TrajectoryEventEmitted {
                session_id: session_id.to_string(),
                event,
            },
        );
    }

    fn record_standalone_event(
        &self,
        session_id: &str,
        ts_ms: u128,
        kind: TraceEventKind,
    ) -> TraceEvent {
        let event = {
            let mut buffers = self.buffers.lock().unwrap();
            let buf = buffers.entry(session_id.to_string()).or_default();
            let seq = (buf.standalone_events.len() as u64) + 1;
            let event = TraceEvent {
                seq,
                ts_ms,
                session_id: session_id.to_string(),
                kind,
            };
            buf.standalone_events.push(event.clone());
            event
        };

        self.emit_trace_event(session_id, event.clone());
        event
    }

    fn record_if_standalone(&self, session_id: &str, ts_ms: u128, kind: TraceEventKind) {
        if !self.session_in_memory(session_id) {
            self.record_standalone_event(session_id, ts_ms, kind);
        }
    }

    fn set_cursor(&self, session_id: &str, turn: u64, step: usize) {
        let mut buffers = self.buffers.lock().unwrap();
        let buf = buffers.entry(session_id.to_string()).or_default();
        buf.current_turn = turn;
        buf.current_step = step;
    }

    fn evaluate_and_emit_new_findings(&self, session_id: &str) {
        let Some(new_findings) =
            self.with_synced_buffer(session_id, SessionTraceBuffer::drain_new_findings)
        else {
            return;
        };
        for finding in new_findings {
            self.ctx.emit(
                EVENT_TRAJECTORY_ANOMALY,
                TrajectoryAnomalyEvent {
                    session_id: session_id.to_string(),
                    finding,
                },
            );
        }
    }

    pub fn events(&self, session_id: &str) -> Vec<TraceEvent> {
        if let Some(session) = self.resolve_session(session_id) {
            return trace_events_from_session(&session);
        }
        self.buffers
            .lock()
            .unwrap()
            .get(session_id)
            .map(|b| b.standalone_events.clone())
            .unwrap_or_default()
    }

    pub fn inspect(&self, session_id: &str, mode: TimelineMode) -> Option<TrajectoryReport> {
        self.inspect_shared(session_id, mode)
            .map(|report| (*report).clone())
    }

    pub fn inspect_shared(
        &self,
        session_id: &str,
        mode: TimelineMode,
    ) -> Option<Arc<TrajectoryReport>> {
        let snapshot = self.with_synced_buffer(session_id, |buf| {
            if let Some(cached) = self.reports.lock().unwrap().iter().find(|r| {
                r.revision == buf.revision
                    && r.mode == mode
                    && r.report.snapshot.session_id == session_id
            }) {
                return Err(Arc::clone(&cached.report));
            }
            let folder = buf.inc_folder.as_ref().expect("folder initialized");
            let findings = buf
                .inc_detector
                .as_ref()
                .expect("detector initialized")
                .findings_with_guards(folder.records());
            Ok((
                buf.managed_session.clone(),
                buf.revision,
                folder.snapshot(),
                findings,
            ))
        })?;
        let (source, revision, snapshot, findings) = match snapshot {
            Ok(parts) => parts,
            Err(hit) => return Some(hit),
        };
        let timeline = derive_timeline(&snapshot.records, mode);
        let report = Arc::new(TrajectoryReport {
            snapshot,
            timeline,
            findings,
        });
        let buffers = self.buffers.lock().unwrap();
        if !buffers
            .get(session_id)
            .is_some_and(|b| b.revision == revision && b.managed_session.ptr_eq(&source))
        {
            return Some(report);
        }
        let mut reports = self.reports.lock().unwrap();
        drop(buffers);
        for cached in reports
            .iter()
            .filter(|r| r.report.snapshot.session_id == session_id)
        {
            if cached.revision > revision {
                return Some(report);
            }
            if cached.revision == revision && cached.mode == mode {
                return Some(cached.report.clone());
            }
        }
        reports.retain(|r| r.report.snapshot.session_id != session_id || r.revision == revision);
        const MAX_REPORTS: usize = 8;
        if reports.len() == MAX_REPORTS {
            reports.pop_front();
        }
        reports.push_back(CachedReport {
            revision,
            mode,
            report: Arc::clone(&report),
        });
        Some(report)
    }

    pub fn findings_only(&self, session_id: &str) -> Vec<AnomalyFinding> {
        self.with_synced_buffer(session_id, |buf| {
            let folder = buf.inc_folder.as_ref().expect("folder initialized");
            buf.inc_detector
                .as_ref()
                .expect("detector initialized")
                .findings_with_guards(folder.records())
        })
        .unwrap_or_default()
    }

    pub fn summary(&self, session_id: &str) -> Option<TrajectoryStatsSummary> {
        self.with_synced_buffer(session_id, |buf| {
            let folder = buf.inc_folder.as_ref().expect("folder initialized");
            let (findings_count, has_errors) = buf
                .inc_detector
                .as_ref()
                .expect("detector initialized")
                .finding_counts_with_guards(folder.records());
            TrajectoryStatsSummary {
                stats: folder.stats().clone(),
                event_count: buf.inc_event_count,
                findings_count,
                has_errors,
            }
        })
    }

    pub fn inspect_events(
        &self,
        session_id: &str,
        events: &[TraceEvent],
        mode: TimelineMode,
    ) -> TrajectoryReport {
        let snapshot = fold_trajectory(session_id, events);
        let timeline = derive_timeline(&snapshot.records, mode);
        let mut detector = IncrementalDetector::new(self.config.detector.clone());
        for ev in events {
            detector.push_event(ev, &snapshot.records);
        }
        let findings = detector.findings_with_guards(&snapshot.records);

        TrajectoryReport {
            snapshot,
            timeline,
            findings,
        }
    }

    pub fn list_sessions(&self) -> Vec<TrajectorySummary> {
        let mut summaries = Vec::new();
        let mut seen = HashSet::new();

        if let Some(store) = self.ctx.get::<SessionStore>("sessions") {
            for s in store.list() {
                if !seen.insert(s.id.clone()) {
                    continue;
                }
                if let Some(summary) = self.summary(&s.id) {
                    summaries.push(summary.for_list(s.id.clone()));
                }
            }
        }

        if let Some(backend) = self.ctx.session_persistence()
            && let Ok(headers) = backend.list_sessions(&SessionListQuery {
                cwd: None,
                limit: Some(50),
                ..Default::default()
            })
        {
            for h in headers {
                if !seen.insert(h.id.clone()) {
                    continue;
                }
                if let Ok(Some(loaded)) = backend.load_session(&h.id) {
                    let events = trace_events_from_entries(&h.id, &loaded.entries);
                    let mut folder = IncrementalFolder::new(&h.id);
                    let mut detector = IncrementalDetector::new(self.config.detector.clone());
                    for ev in &events {
                        folder.push_event(ev);
                        detector.push_event(ev, folder.records());
                    }
                    let (findings_count, has_errors) =
                        detector.finding_counts_with_guards(folder.records());
                    let stats = folder.stats();
                    summaries.push(TrajectorySummary {
                        session_id: h.id,
                        event_count: events.len(),
                        turns: stats.turns,
                        steps: stats.steps,
                        tool_calls: stats.tool_calls,
                        findings_count,
                        has_errors,
                    });
                }
            }
        }

        let standalone_ids: Vec<String> = {
            let buffers = self.buffers.lock().unwrap();
            buffers
                .iter()
                .filter(|(id, b)| !seen.contains(*id) && !b.standalone_events.is_empty())
                .map(|(id, _)| id.clone())
                .collect()
        };
        for id in standalone_ids {
            if let Some(summary) = self.summary(&id) {
                summaries.push(summary.for_list(id));
            }
        }

        summaries.sort_by(|a, b| a.session_id.cmp(&b.session_id));
        summaries
    }

    pub fn export_jsonl(&self, session_id: &str) -> Option<String> {
        let events = if let Some(session) = self.resolve_session(session_id) {
            trace_events_from_session(&session)
        } else {
            let buffers = self.buffers.lock().unwrap();
            buffers.get(session_id)?.standalone_events.clone()
        };
        let mut out = String::new();
        for ev in events {
            if let Ok(line) = serde_json::to_string(&ev) {
                out.push_str(&line);
                out.push('\n');
            }
        }
        Some(out)
    }

    pub fn export_jsonl_readonly(&self, session_id: &str) -> Result<Option<String>, String> {
        let session = self
            .ctx
            .get::<SessionStore>("sessions")
            .map(|s| s.load_readonly(session_id))
            .transpose()
            .map_err(|e| e.to_string())?
            .flatten();
        let events = if let Some(session) = session {
            trace_events_from_session(&session)
        } else {
            let buffers = self.buffers.lock().unwrap();
            let Some(buf) = buffers.get(session_id) else {
                return Ok(None);
            };
            buf.standalone_events.clone()
        };
        let mut out = String::new();
        for ev in events {
            if let Ok(line) = serde_json::to_string(&ev) {
                out.push_str(&line);
                out.push('\n');
            }
        }
        Ok(Some(out))
    }

    pub fn build_trace_export(
        &self,
        session_id: &str,
        mode: TimelineMode,
        meta: TraceExportMeta,
        max_result_chars: usize,
    ) -> TrajectoryExport {
        let session = self.resolve_session(session_id);
        let Some(report) = self.inspect(session_id, mode) else {
            return TrajectoryExport::empty(session_id, meta);
        };
        if let Some(session) = session {
            return session.with_all_entries(|entries| {
                build_trajectory_export(report, Some(entries), meta, max_result_chars)
            });
        }
        build_trajectory_export(report, None, meta, max_result_chars)
    }

    pub fn build_trace_export_readonly(
        &self,
        session_id: &str,
        mode: TimelineMode,
        mut meta: TraceExportMeta,
        max_result_chars: usize,
    ) -> Result<Option<TrajectoryExport>, String> {
        let session = self
            .ctx
            .get::<SessionStore>("sessions")
            .map(|s| s.load_readonly(session_id))
            .transpose()
            .map_err(|e| e.to_string())?
            .flatten();
        if let Some(session) = session {
            if let Some(sel) = session.latest_selection() {
                meta.provider = sel.provider;
                meta.model = sel.model;
            }
            let report = session.with_all_entries(|entries| {
                let mut folder = IncrementalFolder::new(&session.id);
                let mut detector = IncrementalDetector::new(self.config.detector.clone());
                let mut blocked = HashSet::new();
                for entry in entries {
                    if let Some(update) = project_entry(&session.id, entry)
                        && let Some(event) = update.apply(&mut blocked)
                    {
                        folder.push_event(&event);
                        detector.push_event(&event, folder.records());
                    }
                }
                let findings = detector.findings_with_guards(folder.records());
                let snapshot = folder.snapshot();
                let timeline = derive_timeline(&snapshot.records, mode);
                let report = TrajectoryReport {
                    snapshot,
                    timeline,
                    findings,
                };
                build_trajectory_export(report, Some(entries), meta, max_result_chars)
            });
            return Ok(Some(report));
        }
        let report = {
            let mut buffers = self.buffers.lock().unwrap();
            let Some(buf) = buffers.get_mut(session_id) else {
                return Ok(None);
            };
            buf.sync_standalone(session_id, &self.config.detector);
            let folder = buf.inc_folder.as_ref().expect("folder initialized");
            let findings = buf
                .inc_detector
                .as_ref()
                .expect("detector initialized")
                .findings_with_guards(folder.records());
            let snapshot = folder.snapshot();
            let timeline = derive_timeline(&snapshot.records, mode);
            TrajectoryReport {
                snapshot,
                timeline,
                findings,
            }
        };
        Ok(Some(build_trajectory_export(
            report,
            None,
            meta,
            max_result_chars,
        )))
    }

    pub fn parse_jsonl(input: &str) -> Result<Vec<TraceEvent>, String> {
        let mut events = Vec::new();
        for (idx, raw_line) in input.lines().enumerate() {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }
            let ev: TraceEvent = serde_json::from_str(line)
                .map_err(|e| format!("invalid JSONL at line {}: {e}", idx + 1))?;
            events.push(ev);
        }
        Ok(events)
    }
}

impl Service for TrajectoryRuntime {
    type Config = TrajectoryConfig;

    fn service_name() -> &'static str {
        "trajectory"
    }

    fn plugin_name() -> &'static str {
        "TrajectoryRuntime"
    }

    fn create(ctx: &Context, config: Self::Config) -> Result<Arc<Self>, CordisError> {
        Ok(Arc::new(Self {
            ctx: ctx.clone(),
            config,
            buffers: Mutex::new(HashMap::new()),
            reports: Mutex::new(VecDeque::new()),
            export_files: Mutex::new(VecDeque::new()),
        }))
    }

    fn init(self: Arc<Self>, ctx: &Context) -> BoxFuture<'static, Result<(), CordisError>> {
        let rt = Arc::clone(&self);
        let ctx = ctx.clone();
        Box::pin(async move {
            let cleanup = Arc::clone(&rt);
            ctx.on(
                mizar_session::EVENT_SESSION_UNLOADED,
                move |ev: &mizar_session::SessionUnloadedPayload| {
                    let sid = &ev.session_id;
                    cleanup.buffers.lock().unwrap().remove(sid);
                    cleanup
                        .reports
                        .lock()
                        .unwrap()
                        .retain(|item| item.report.snapshot.session_id != *sid);
                    cleanup
                        .export_files
                        .lock()
                        .unwrap()
                        .retain(|(id, _)| id != sid);
                },
            )?;
            let rt_created = Arc::clone(&rt);
            ctx.on(EVENT_SESSION_CREATED, move |ev: &SessionCreatedPayload| {
                let mut buffers = rt_created.buffers.lock().unwrap();
                buffers.entry(ev.session.id.clone()).or_default();
            })?;

            let rt_turn_start = Arc::clone(&rt);
            ctx.on(EVENT_AGENT_TURN_START, move |ev: &AgentTurnStartEvent| {
                rt_turn_start.set_cursor(&ev.session.id, ev.turn, 0);
                rt_turn_start.record_if_standalone(
                    &ev.session.id,
                    ev.ts_ms,
                    TraceEventKind::TurnStart { turn: ev.turn },
                );
            })?;

            let rt_turn_end = Arc::clone(&rt);
            ctx.on(EVENT_AGENT_TURN_END, move |ev: &AgentTurnEndEvent| {
                rt_turn_end.record_if_standalone(
                    &ev.session.id,
                    ev.ts_ms,
                    TraceEventKind::TurnEnd {
                        turn: ev.turn,
                        reason: ev.reason.as_str().to_string(),
                    },
                );
                rt_turn_end.evaluate_and_emit_new_findings(&ev.session.id);
            })?;

            let rt_step_start = Arc::clone(&rt);
            ctx.on(EVENT_AGENT_STEP_START, move |ev: &AgentStepStartEvent| {
                rt_step_start.set_cursor(&ev.session.id, ev.turn, ev.step);
                rt_step_start.record_if_standalone(
                    &ev.session.id,
                    ev.ts_ms,
                    TraceEventKind::StepStart {
                        turn: ev.turn,
                        step: ev.step,
                        system_prompt_chars: ev.system_prompt_chars,
                        tools_count: ev.tools_count,
                    },
                );
            })?;

            let rt_ft = Arc::clone(&rt);
            ctx.on(
                EVENT_AGENT_STEP_FIRST_TOKEN,
                move |ev: &AgentStepFirstTokenEvent| {
                    rt_ft.record_if_standalone(
                        &ev.session.id,
                        ev.ts_ms,
                        TraceEventKind::FirstToken {
                            turn: ev.turn,
                            step: ev.step,
                        },
                    );
                },
            )?;

            let rt_retry = Arc::clone(&rt);
            ctx.on(EVENT_AGENT_RETRY, move |ev: &AgentRetryEvent| {
                rt_retry.record_if_standalone(
                    &ev.session.id,
                    ev.ts_ms,
                    TraceEventKind::StepRetry {
                        turn: ev.turn,
                        step: ev.step,
                        attempt: ev.attempt,
                        max_attempts: ev.max_attempts,
                        delay_ms: ev.delay_ms,
                        reason: ev.reason.clone(),
                        reset_draft: ev.reset_draft,
                    },
                );
            })?;

            let rt_step_end = Arc::clone(&rt);
            ctx.on(EVENT_AGENT_STEP_END, move |ev: &AgentStepEndEvent| {
                rt_step_end.record_if_standalone(
                    &ev.session.id,
                    ev.ts_ms,
                    TraceEventKind::StepEnd {
                        turn: ev.turn,
                        step: ev.step,
                        outcome: ev.outcome.as_str().to_string(),
                        usage: ev.usage,
                    },
                );
                rt_step_end.evaluate_and_emit_new_findings(&ev.session.id);
            })?;

            let rt_tool_call = Arc::clone(&rt);
            ctx.on(EVENT_AGENT_TOOL_CALL, move |ev: &AgentToolCallEvent| {
                let managed = rt_tool_call.session_in_memory(&ev.session.id);
                let (turn, step) = {
                    let mut buffers = rt_tool_call.buffers.lock().unwrap();
                    let buf = buffers.entry(ev.session.id.clone()).or_default();
                    if !managed {
                        buf.pending_tool_calls
                            .push_back((ev.call.id.clone(), ev.call.name.clone()));
                    }
                    (buf.current_turn, buf.current_step)
                };
                if !managed {
                    rt_tool_call.record_standalone_event(
                        &ev.session.id,
                        now_millis(),
                        TraceEventKind::ToolCall {
                            turn,
                            step,
                            call_id: ev.call.id.clone(),
                            name: ev.call.name.clone(),
                            arguments: ev.call.arguments.clone(),
                        },
                    );
                }
            })?;

            let rt_tool_result = Arc::clone(&rt);
            ctx.on(EVENT_TOOLS_RESULT, move |ev: &ToolResultEvent| {
                let Some(session_id) = ev.exec.session_id.as_deref() else {
                    return;
                };
                if rt_tool_result.session_in_memory(session_id) {
                    return;
                }
                let (call_id, missing_call_meta) = {
                    let mut buffers = rt_tool_result.buffers.lock().unwrap();
                    let buf = buffers.entry(session_id.to_string()).or_default();
                    let matched_pos = buf
                        .pending_tool_calls
                        .iter()
                        .position(|(_, name)| name == &ev.exec.name);
                    let (id, missing) = match matched_pos {
                        Some(pos) => (
                            buf.pending_tool_calls
                                .remove(pos)
                                .map(|(id, _)| id)
                                .unwrap(),
                            None,
                        ),
                        None => (
                            format!("direct_{}", buf.standalone_events.len() + 1),
                            Some((buf.current_turn, buf.current_step)),
                        ),
                    };
                    (id, missing)
                };
                if let Some((turn, step)) = missing_call_meta {
                    rt_tool_result.record_standalone_event(
                        session_id,
                        now_millis(),
                        TraceEventKind::ToolCall {
                            turn,
                            step,
                            call_id: call_id.clone(),
                            name: ev.exec.name.clone(),
                            arguments: ev.exec.args.to_string(),
                        },
                    );
                }
                rt_tool_result.record_standalone_event(
                    session_id,
                    now_millis(),
                    TraceEventKind::ToolResult {
                        tool_call_id: call_id,
                        name: ev.exec.name.clone(),
                        content: ev.result.content.clone(),
                        nested_calls: ev.result.nested_calls.clone(),
                        is_error: ev.result.is_error,
                        blocked: ev.result.blocked,
                    },
                );
                rt_tool_result.evaluate_and_emit_new_findings(session_id);
            })?;

            let rt_session = Arc::clone(&rt);
            ctx.on(EVENT_SESSION_EVENT, move |ev: &SessionEventPayload| {
                let sid = &ev.session.id;
                let trace_event = {
                    let mut buffers = rt_session.buffers.lock().unwrap();
                    let buf = buffers.entry(sid.clone()).or_default();
                    entry_to_trace_event(sid, &ev.entry, &mut buf.blocked_tool_calls)
                };
                if let Some(trace_event) = trace_event {
                    let should_eval = matches!(
                        trace_event.kind,
                        TraceEventKind::ToolResult { .. }
                            | TraceEventKind::StepEnd { .. }
                            | TraceEventKind::TurnEnd { .. }
                    );
                    rt_session.emit_trace_event(sid, trace_event);
                    if should_eval {
                        rt_session.evaluate_and_emit_new_findings(sid);
                    }
                }
            })?;

            let rt_guard = Arc::clone(&rt);
            ctx.on(EVENT_GUARD_REPEAT, move |ev: &GuardRepeatEvent| {
                let (turn, step) = if ev.turn > 0 || ev.step > 0 {
                    (ev.turn, ev.step)
                } else {
                    let buffers = rt_guard.buffers.lock().unwrap();
                    buffers
                        .get(&ev.session_id)
                        .map(|b| (b.current_turn, b.current_step))
                        .unwrap_or((0, 0))
                };
                let (rule_id, signal_name, severity, title, summary) = match ev.kind {
                    GuardSignalKind::SameErrorFamily => (
                        "GUARD_ERROR_LOOP",
                        "same_error_family",
                        Severity::Error,
                        format!("同类报错空转守卫触发 ({})", ev.tool_name),
                        format!(
                            "守卫检测到工具 {} 连续 {} 次触发同类错误{}",
                            ev.tool_name,
                            ev.count,
                            if ev.reminded {
                                "（已向模型注入提醒）"
                            } else {
                                "（仅观测记录）"
                            }
                        ),
                    ),
                    GuardSignalKind::ExactActionRepeat => (
                        "GUARD_REPEAT_TOOL",
                        "exact_action_repeat",
                        if ev.count >= 5 {
                            Severity::Error
                        } else {
                            Severity::Warn
                        },
                        format!("重复调用守卫触发 ({})", ev.tool_name),
                        format!(
                            "守卫检测到工具 {} 连续重复调用 {} 次{}",
                            ev.tool_name,
                            ev.count,
                            if ev.reminded {
                                "（已向模型注入提醒）"
                            } else {
                                "（仅观测记录）"
                            }
                        ),
                    ),
                    GuardSignalKind::AbabActionCycle => (
                        "GUARD_ABAB_CYCLE",
                        "abab_action_cycle",
                        Severity::Warn,
                        "步级交替空转守卫触发".to_string(),
                        format!(
                            "守卫检测到最近 {} 步呈 A -> B -> A -> B 交替空转{}",
                            ev.count,
                            if ev.reminded {
                                "（已向模型注入提醒）"
                            } else {
                                "（仅观测记录）"
                            }
                        ),
                    ),
                };
                let evidence = json!({
                    "signal": signal_name,
                    "tool": ev.tool_name,
                    "count": ev.count,
                    "reminded": ev.reminded,
                    "detail": preview_chars(&ev.detail, 240),
                });

                let seq = if let Some(session) = rt_guard.resolve_session(&ev.session_id) {
                    session.append_trace(SessionTraceEvent::Anomaly {
                        rule_id: rule_id.to_string(),
                        severity: map_to_session_severity(severity),
                        title: title.clone(),
                        summary: summary.clone(),
                        turn: (turn > 0).then_some(turn),
                        step: (step > 0).then_some(step),
                        evidence: evidence.clone(),
                    });
                    session.with_all_entries(|entries| entries.last().map(|e| e.seq))
                } else {
                    let recorded = rt_guard.record_standalone_event(
                        &ev.session_id,
                        now_millis(),
                        TraceEventKind::Anomaly {
                            rule_id: rule_id.to_string(),
                            severity,
                            turn: (turn > 0).then_some(turn),
                            step: (step > 0).then_some(step),
                            summary: summary.clone(),
                            evidence: evidence.clone(),
                        },
                    );
                    Some(recorded.seq)
                };

                if let Some(seq_val) = seq {
                    rt_guard
                        .buffers
                        .lock()
                        .unwrap()
                        .entry(ev.session_id.clone())
                        .or_default()
                        .emitted_finding_keys
                        .insert((rule_id.to_string(), Some(seq_val)));
                }

                rt_guard.ctx.emit(
                    EVENT_TRAJECTORY_ANOMALY,
                    TrajectoryAnomalyEvent {
                        session_id: ev.session_id.clone(),
                        finding: TrajectoryFinding {
                            rule_id: rule_id.to_string(),
                            severity,
                            title,
                            summary,
                            turn: (turn > 0).then_some(turn),
                            step: (step > 0).then_some(step),
                            seq,
                            evidence,
                        },
                    },
                );
            })?;

            Ok(())
        })
    }
}

pub trait TrajectoryContextExt {
    fn trajectory(&self) -> Result<Arc<TrajectoryRuntime>, CordisError>;
}

impl TrajectoryContextExt for Context {
    fn trajectory(&self) -> Result<Arc<TrajectoryRuntime>, CordisError> {
        self.service::<TrajectoryRuntime>("trajectory")
    }
}
