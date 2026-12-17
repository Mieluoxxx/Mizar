//! 会话后台任务注册表：任务归属、状态机、容量预算、日志环、等待与回收。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use mizar_session::Session;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::log::{LogPage, LogRing};

pub const MAX_ACTIVE_PER_SESSION: usize = 8;
pub const MAX_ACTIVE_HOST: usize = 32;
pub const MAX_TERMINAL_PER_SESSION: usize = 16;
pub const MAX_TERMINAL_HOST: usize = 128;
pub const TERMINAL_RETENTION: Duration = Duration::from_secs(30 * 60);
pub const HOST_LOG_BUDGET: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Starting,
    Running,
    Stopping,
    Completed,
    Failed,
    Signaled,
    Killed,
    TimedOut,
    Orphaned,
}

impl JobStatus {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed
                | Self::Failed
                | Self::Signaled
                | Self::Killed
                | Self::TimedOut
                | Self::Orphaned
        )
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Stopping => "stopping",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Signaled => "signaled",
            Self::Killed => "killed",
            Self::TimedOut => "timed_out",
            Self::Orphaned => "orphaned",
        }
    }
}

/// 停止请求原因：首个原因决定最终终态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    Killed,
    TimedOut,
}

/// 任务结算结果：由生产者提供，注册表负责状态转换与广播。
#[derive(Debug, Clone, Default)]
pub struct JobSettlement {
    pub exit_code: Option<i32>,
    pub signal: Option<String>,
    pub output_incomplete: bool,
    pub orphaned: bool,
    pub stop_reason: Option<StopReason>,
}

/// 等待动作的唤醒原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitReason {
    Exit,
    Match,
    Timeout,
    Interrupted,
}

impl WaitReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Exit => "exit",
            Self::Match => "match",
            Self::Timeout => "timeout",
            Self::Interrupted => "interrupted",
        }
    }
}

/// 任务最新快照（无日志正文）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobSnapshot {
    pub id: String,
    pub kind: String,
    pub label: String,
    pub status: JobStatus,
    pub started_at: u64,
    pub finished_at: Option<u64>,
    pub duration_ms: u64,
    pub quiet_ms: u64,
    pub exit_code: Option<i32>,
    pub signal: Option<String>,
    pub output_bytes: usize,
    pub earliest_offset: usize,
    pub output_incomplete: bool,
}

impl JobSnapshot {
    pub fn to_json(&self) -> Value {
        self.to_json_with_keys(false)
    }

    /// 事件载荷使用 camelCase 键，与 Bridge 协议的参数命名一致。
    pub fn to_event_json(&self) -> Value {
        self.to_json_with_keys(true)
    }

    fn to_json_with_keys(&self, camel: bool) -> Value {
        if camel {
            return json!({
                "id": self.id,
                "kind": self.kind,
                "label": self.label,
                "status": self.status.as_str(),
                "startedAt": self.started_at,
                "finishedAt": self.finished_at,
                "durationMs": self.duration_ms,
                "quietMs": self.quiet_ms,
                "exitCode": self.exit_code,
                "signal": self.signal,
                "outputBytes": self.output_bytes,
                "earliestOffset": self.earliest_offset,
                "outputIncomplete": self.output_incomplete,
            });
        }
        json!({
            "id": self.id,
            "kind": self.kind,
            "label": self.label,
            "status": self.status.as_str(),
            "started_at": self.started_at,
            "finished_at": self.finished_at,
            "duration_ms": self.duration_ms,
            "quiet_ms": self.quiet_ms,
            "exit_code": self.exit_code,
            "signal": self.signal,
            "output_bytes": self.output_bytes,
            "earliest_offset": self.earliest_offset,
            "output_incomplete": self.output_incomplete,
        })
    }
}

/// 会话实例持有的一份任务所有权记录。
#[derive(Clone)]
pub struct OwnerToken {
    pub session: Weak<Session>,
    pub session_id: String,
    pub generation: u64,
    pub producer: u64,
}

struct JobEntry {
    id: String,
    owner: OwnerToken,
    kind: String,
    label: String,
    status: JobStatus,
    started_at: u64,
    finished_at: Option<u64>,
    start_instant: Instant,
    finished_instant: Option<Instant>,
    last_output_instant: Instant,
    sort_seq: u64,
    exit_code: Option<i32>,
    signal: Option<String>,
    output_incomplete: bool,
    stop_reason: Option<StopReason>,
    stop_cancel: CancellationToken,
    log: LogRing,
    published: bool,
    exited: bool,
    notice_pending: bool,
    silenced: bool,
}

impl JobEntry {
    fn occupies_capacity(&self) -> bool {
        !self.status.is_terminal() || self.status == JobStatus::Orphaned
    }

    fn snapshot(&self) -> JobSnapshot {
        let now = Instant::now();
        let duration_ms = self
            .finished_instant
            .unwrap_or(now)
            .saturating_duration_since(self.start_instant)
            .as_millis() as u64;
        let quiet_ms = if self.status.is_terminal() {
            self.finished_instant
                .unwrap_or(now)
                .saturating_duration_since(self.last_output_instant)
                .as_millis() as u64
        } else {
            now.saturating_duration_since(self.last_output_instant)
                .as_millis() as u64
        };
        JobSnapshot {
            id: self.id.clone(),
            kind: self.kind.clone(),
            label: self.label.clone(),
            status: self.status,
            started_at: self.started_at,
            finished_at: self.finished_at,
            duration_ms,
            quiet_ms,
            exit_code: self.exit_code,
            signal: self.signal.clone(),
            output_bytes: self.log.total_bytes(),
            earliest_offset: self.log.earliest_offset(),
            output_incomplete: self.output_incomplete,
        }
    }
}

#[derive(Default)]
struct RegistryState {
    jobs: HashMap<String, JobEntry>,
    sessions: HashMap<String, SessionState>,
    producers: HashSet<u64>,
    closing: bool,
    next_generation: u64,
    sort_seq: u64,
    retained_bytes: usize,
}

struct SessionState {
    session: Weak<Session>,
    generation: u64,
    closing: bool,
    steer_seq: u64,
}

impl RegistryState {
    fn validate(&self, owner: &OwnerToken) -> Result<&SessionState, String> {
        self.sessions
            .get(&owner.session_id)
            .filter(|s| {
                !s.closing
                    && !self.closing
                    && s.generation == owner.generation
                    && s.session.ptr_eq(&owner.session)
                    && s.session.strong_count() > 0
            })
            .ok_or_else(|| "job.not_found".into())
    }
    fn visible(&self, owner: &OwnerToken, id: &str) -> Result<&JobEntry, String> {
        self.validate(owner)?;
        self.jobs
            .get(id)
            .filter(|j| j.visible_to(owner))
            .ok_or_else(|| "job.not_found".into())
    }
}

impl JobEntry {
    fn visible_to(&self, owner: &OwnerToken) -> bool {
        self.published
            && !self.silenced
            && self.owner.generation == owner.generation
            && self.owner.session_id == owner.session_id
            && self.owner.session.ptr_eq(&owner.session)
    }
    fn stop(&mut self, reason: StopReason) -> bool {
        if self.exited || self.status.is_terminal() || self.status == JobStatus::Stopping {
            return false;
        }
        self.status = JobStatus::Stopping;
        self.stop_reason = Some(reason);
        self.stop_cancel.cancel();
        true
    }
}

pub struct WaitOutcome {
    pub snapshot: JobSnapshot,
    pub page: LogPage,
    pub reason: WaitReason,
    pub hit: Option<(usize, usize)>,
    pub blocked: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobEventPayload {
    pub session_id: String,
    pub job: JobSnapshot,
}

/// 状态变更与准入在同一把锁下裁决。只有监督任务能发布和结算，锁外按顺序广播。
pub struct JobRegistry {
    state: Mutex<RegistryState>,
    change: Notify,
    ctx: cordis::Context,
    capacity: usize,
    notify: AtomicBool,
}

impl JobRegistry {
    pub(crate) fn new(ctx: cordis::Context, config: &crate::JobsConfig) -> Self {
        Self {
            state: Mutex::new(RegistryState::default()),
            change: Notify::new(),
            ctx,
            capacity: config.max_active_per_session.min(MAX_ACTIVE_PER_SESSION),
            notify: AtomicBool::new(config.notify == crate::JobNotificationMode::Quiet),
        }
    }

    pub fn set_notify_mode(&self, mode: crate::JobNotificationMode) {
        self.notify
            .store(mode == crate::JobNotificationMode::Quiet, Ordering::SeqCst);
    }

    pub fn is_notify_enabled(&self) -> bool {
        self.notify.load(Ordering::SeqCst)
    }

    pub(crate) fn register_session(&self, session: &Arc<Session>) {
        let mut st = self.state.lock().unwrap();
        let weak = Arc::downgrade(session);
        if st.closing
            || st
                .sessions
                .get(&session.id)
                .is_some_and(|s| s.session.ptr_eq(&weak))
        {
            return;
        }
        // 插件热挂载时初始列表和事件可能交错，跳过已经退休的快照。
        if !self
            .ctx
            .get::<mizar_session::SessionStore>("sessions")
            .and_then(|s| s.get_loaded(&session.id))
            .is_some_and(|s| Arc::ptr_eq(&s, session))
        {
            return;
        }
        if let Some(old) = st.sessions.remove(&session.id) {
            Self::retire_locked(&mut st, old.generation);
        }
        st.next_generation += 1;
        let generation = st.next_generation;
        st.sessions.insert(
            session.id.clone(),
            SessionState {
                session: weak,
                generation,
                closing: false,
                steer_seq: 0,
            },
        );
    }

    pub fn owner_for(&self, session: &Arc<Session>, producer: u64) -> Result<OwnerToken, String> {
        let st = self.state.lock().unwrap();
        let generation = st
            .sessions
            .get(&session.id)
            .ok_or("job.not_found")?
            .generation;
        let owner = OwnerToken {
            session: Arc::downgrade(session),
            session_id: session.id.clone(),
            generation,
            producer,
        };
        st.validate(&owner)?;
        Ok(owner)
    }

    pub(crate) fn open_producer(&self, id: u64) {
        self.state.lock().unwrap().producers.insert(id);
    }

    /// 预留名额。停止令牌与 starting 记录同时创建，卸载不会错过正在启动的进程。
    pub fn register(
        &self,
        owner: &OwnerToken,
        kind: &str,
        label: &str,
    ) -> Result<(String, CancellationToken), String> {
        let mut st = self.state.lock().unwrap();
        st.validate(owner)?;
        if !st.producers.contains(&owner.producer) {
            return Err("job.unavailable".into());
        }
        let active = st.jobs.values().filter(|j| j.occupies_capacity());
        if active.clone().count() >= MAX_ACTIVE_HOST
            || active
                .filter(|j| j.owner.generation == owner.generation)
                .count()
                >= self.capacity
        {
            return Err("job.capacity".into());
        }
        let id = format!("job_{}", uuid::Uuid::new_v4().simple());
        let stop_cancel = CancellationToken::new();
        st.sort_seq += 1;
        let entry = JobEntry {
            id: id.clone(),
            owner: owner.clone(),
            kind: kind.to_owned(),
            label: label.to_owned(),
            status: JobStatus::Starting,
            started_at: now_unix_ms(),
            finished_at: None,
            start_instant: Instant::now(),
            finished_instant: None,
            last_output_instant: Instant::now(),
            sort_seq: st.sort_seq,
            exit_code: None,
            signal: None,
            output_incomplete: false,
            stop_reason: None,
            stop_cancel: stop_cancel.clone(),
            log: LogRing::new(crate::DEFAULT_LOG_CAPACITY),
            published: false,
            exited: false,
            notice_pending: false,
            silenced: false,
        };
        st.jobs.insert(id.clone(), entry);
        Ok((id, stop_cancel))
    }

    pub fn mark_running(&self, id: &str, started: Instant) {
        let mut st = self.state.lock().unwrap();
        if let Some(entry) = st.jobs.get_mut(id) {
            entry.started_at = now_unix_ms();
            entry.start_instant = started;
            entry.last_output_instant = started;
            if entry.status == JobStatus::Starting {
                entry.status = JobStatus::Running;
            }
        }
    }

    pub fn publish(
        &self,
        id: &str,
        cancel: &CancellationToken,
    ) -> Result<(JobSnapshot, LogPage), String> {
        let (session_id, snapshot, page) = {
            let mut st = self.state.lock().unwrap();
            let j = st.jobs.get_mut(id).ok_or("job.not_found")?;
            if j.status != JobStatus::Running || j.silenced || j.published || cancel.is_cancelled()
            {
                return Err("Command aborted".into());
            }
            let page = j.log.read(None, None, false)?;
            j.published = true;
            (j.owner.session_id.clone(), j.snapshot(), page)
        };
        self.ctx.emit(
            crate::EVENT_JOB_STARTED,
            JobEventPayload {
                session_id,
                job: snapshot.clone(),
            },
        );
        Ok((snapshot, page))
    }

    pub fn release_reservation(&self, id: &str) {
        let mut st = self.state.lock().unwrap();
        st.jobs.remove(id);
        Self::purge_locked(&mut st);
        drop(st);
        self.change.notify_waiters();
    }

    pub fn has_jobs(&self, session_id: &str) -> bool {
        self.state
            .lock()
            .unwrap()
            .jobs
            .values()
            .any(|j| j.owner.session_id == session_id && !j.silenced)
    }

    pub fn has_active_jobs(&self, session_id: &str) -> bool {
        self.state
            .lock()
            .unwrap()
            .jobs
            .values()
            .any(|j| j.owner.session_id == session_id && j.occupies_capacity())
    }

    pub fn append_output(&self, id: &str, text: &str) {
        let mut st = self.state.lock().unwrap();
        if let Some(entry) = st.jobs.get_mut(id) {
            entry.last_output_instant = Instant::now();
            let old = entry.log.retained_bytes();
            entry.log.push(text);
            let new_len = entry.log.retained_bytes();
            st.retained_bytes = st.retained_bytes - old + new_len;
            if st.retained_bytes > HOST_LOG_BUDGET {
                Self::purge_locked(&mut st);
            }
        }
        drop(st);
        self.change.notify_waiters();
    }

    pub fn request_stop(
        &self,
        owner: &OwnerToken,
        id: &str,
        reason: StopReason,
    ) -> Result<(JobSnapshot, bool), String> {
        let mut st = self.state.lock().unwrap();
        st.validate(owner)?;
        let j = st
            .jobs
            .get_mut(id)
            .filter(|j| j.visible_to(owner))
            .ok_or("job.not_found")?;
        let requested = j.stop(reason);
        Ok((j.snapshot(), requested))
    }

    pub fn begin_stop(&self, id: &str, reason: StopReason) -> StopReason {
        let mut st = self.state.lock().unwrap();
        if let Some(j) = st.jobs.get_mut(id) {
            j.stop(reason);
            j.stop_reason.unwrap_or(reason)
        } else {
            reason
        }
    }

    pub fn mark_exited(&self, id: &str) {
        if let Some(j) = self.state.lock().unwrap().jobs.get_mut(id) {
            j.exited = true;
        }
    }

    pub fn settle(&self, id: &str, result: JobSettlement) {
        let event = {
            let mut st = self.state.lock().unwrap();
            let Some(j) = st.jobs.get_mut(id) else { return };
            if j.status.is_terminal() {
                return;
            }
            j.output_incomplete = result.output_incomplete;
            j.exit_code = result.exit_code;
            j.signal = result.signal;
            j.finished_at = Some(now_unix_ms());
            j.finished_instant = Some(Instant::now());
            j.status = match result.stop_reason {
                _ if result.orphaned => JobStatus::Orphaned,
                Some(StopReason::TimedOut) => JobStatus::TimedOut,
                Some(StopReason::Killed) => JobStatus::Killed,
                None if j.signal.is_some() => JobStatus::Signaled,
                None if j.exit_code == Some(0) => JobStatus::Completed,
                None => JobStatus::Failed,
            };
            j.notice_pending = self.is_notify_enabled() && j.published && !j.silenced;
            let event = j.published.then(|| JobEventPayload {
                session_id: j.owner.session_id.clone(),
                job: j.snapshot(),
            });
            if (!j.published || j.silenced) && !result.orphaned {
                st.jobs.remove(id);
            }
            Self::purge_locked(&mut st);
            event
        };
        if result.orphaned {
            self.ctx
                .logger()
                .warn(format!("job {id}: process cleanup unconfirmed"));
        }
        if let Some(ev) = event {
            self.ctx.emit(crate::EVENT_JOB_FINISHED, ev);
        }
        self.change.notify_waiters();
    }

    pub fn snapshot(&self, owner: &OwnerToken, id: &str) -> Result<JobSnapshot, String> {
        Ok(self.state.lock().unwrap().visible(owner, id)?.snapshot())
    }
    pub fn list(&self, owner: &OwnerToken) -> Result<Vec<JobSnapshot>, String> {
        let st = self.state.lock().unwrap();
        st.validate(owner)?;
        let mut jobs: Vec<_> = st.jobs.values().filter(|j| j.visible_to(owner)).collect();
        jobs.sort_by_key(|j| std::cmp::Reverse(j.sort_seq));
        Ok(jobs.into_iter().map(JobEntry::snapshot).collect())
    }
    pub fn read(
        &self,
        owner: &OwnerToken,
        id: &str,
        offset: Option<usize>,
        limit: Option<usize>,
    ) -> Result<(JobSnapshot, LogPage), String> {
        let st = self.state.lock().unwrap();
        let j = st.visible(owner, id)?;
        let page = j
            .log
            .read(offset, limit, j.status.is_terminal())
            .map_err(|e| format!("job.{e}"))?;
        Ok((j.snapshot(), page))
    }

    pub async fn wait(
        &self,
        owner: &OwnerToken,
        id: &str,
        timeout: Duration,
        offset: Option<usize>,
        limit: Option<usize>,
        matcher: Option<&[u8]>,
    ) -> Result<WaitOutcome, String> {
        let deadline = tokio::time::Instant::now() + timeout;
        let initial = self.state.lock().unwrap().validate(owner)?.steer_seq;
        let agent = self.ctx.get::<mizar_agent_loop::AgentLoop>("agentLoop");
        let mut blocked = false;
        let mut search = matcher
            .filter(|needle| !needle.is_empty())
            .map(|needle| crate::log::LiteralMatcher::new(needle, offset.unwrap_or(0)));
        loop {
            let notified = self.change.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let pending = agent
                .as_ref()
                .is_some_and(|a| a.has_pending_steer(&owner.session_id));
            {
                let st = self.state.lock().unwrap();
                let j = st.visible(owner, id)?;
                let term = j.status.is_terminal();
                if !blocked {
                    j.log
                        .read(offset, limit, term)
                        .map_err(|e| format!("job.{e}"))?;
                }
                let hit = match &mut search {
                    Some(search) if !term => j.log.scan(search)?,
                    _ => None,
                };
                let reason = if term {
                    Some(WaitReason::Exit)
                } else if hit.is_some() {
                    Some(WaitReason::Match)
                } else if pending || st.validate(owner)?.steer_seq != initial {
                    Some(WaitReason::Interrupted)
                } else if tokio::time::Instant::now() >= deadline {
                    Some(WaitReason::Timeout)
                } else {
                    None
                };
                if let Some(reason) = reason {
                    let page = j
                        .log
                        .read(offset, limit, term)
                        .map_err(|e| format!("job.{e}"))?;
                    return Ok(WaitOutcome {
                        snapshot: j.snapshot(),
                        page,
                        reason,
                        hit,
                        blocked,
                    });
                }
            }
            blocked = true;
            let _ = tokio::time::timeout_at(deadline, notified).await;
        }
    }

    pub fn notify_steer(&self, sid: &str) {
        if let Some(s) = self.state.lock().unwrap().sessions.get_mut(sid) {
            s.steer_seq = s.steer_seq.wrapping_add(1);
        }
        self.change.notify_waiters();
    }

    pub fn take_pending_notices(&self, session: &Arc<Session>) -> String {
        let mut st = self.state.lock().unwrap();
        let Some(s) = st
            .sessions
            .get(&session.id)
            .filter(|s| !s.closing && s.session.ptr_eq(&Arc::downgrade(session)))
        else {
            return String::new();
        };
        let generation = s.generation;
        let mut notes = Vec::new();
        for j in st
            .jobs
            .values_mut()
            .filter(|j| j.owner.generation == generation && j.notice_pending)
        {
            notes.push((j.sort_seq, format_notice(&j.snapshot())));
            j.notice_pending = false;
        }
        notes.sort_by_key(|(seq, _)| *seq);
        let mut text = String::new();
        for (_, line) in notes {
            if text.len() + line.len() + 1 > 2048 {
                break;
            }
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&line);
        }
        text
    }
    pub fn mark_delivered(&self, id: &str) {
        if let Some(j) = self.state.lock().unwrap().jobs.get_mut(id) {
            j.notice_pending = false;
        }
    }
    /// 清理过期终态任务与超限记录。
    pub fn purge_expired(&self) {
        Self::purge_locked(&mut self.state.lock().unwrap());
    }
    fn purge_locked(st: &mut RegistryState) {
        let now = Instant::now();
        st.jobs.retain(|_, j| {
            j.status == JobStatus::Orphaned
                || !j.status.is_terminal()
                || j.finished_instant
                    .is_none_or(|t| now.saturating_duration_since(t) < TERMINAL_RETENTION)
        });
        let mut terminal: Vec<(String, Instant, (String, u64))> = st
            .jobs
            .iter()
            .filter(|(_, j)| j.status.is_terminal() && j.status != JobStatus::Orphaned)
            .filter_map(|(k, j)| {
                j.finished_instant.map(|t| {
                    (
                        k.clone(),
                        t,
                        (j.owner.session_id.clone(), j.owner.generation),
                    )
                })
            })
            .collect();
        terminal.sort_by_key(|(_, t, _)| *t);
        let mut per_session: HashMap<(String, u64), usize> = HashMap::new();
        let mut remove = HashSet::new();
        for (id, _, key) in terminal.iter().rev() {
            let count = per_session.entry(key.clone()).or_default();
            *count += 1;
            if *count > MAX_TERMINAL_PER_SESSION {
                remove.insert(id.clone());
            }
        }
        if terminal.len() > MAX_TERMINAL_HOST {
            for (id, _, _) in &terminal[..terminal.len() - MAX_TERMINAL_HOST] {
                remove.insert(id.clone());
            }
        }
        // 宿主日志总预算：淘汰最旧终态任务直到满足。
        let total: usize = st.jobs.values().map(|j| j.log.retained_bytes()).sum();
        if total > HOST_LOG_BUDGET {
            let mut remaining = total;
            for (id, _, _) in &terminal {
                if remaining <= HOST_LOG_BUDGET {
                    break;
                }
                if let Some(j) = st.jobs.get(id) {
                    remaining = remaining.saturating_sub(j.log.retained_bytes());
                    remove.insert(id.clone());
                }
            }
        }
        for id in remove {
            st.jobs.remove(&id);
        }
        st.retained_bytes = st.jobs.values().map(|j| j.log.retained_bytes()).sum();
    }

    fn retire_locked(st: &mut RegistryState, generation: u64) {
        st.jobs.retain(|_, j| {
            if j.owner.generation != generation {
                return true;
            }
            j.silenced = true;
            j.stop(StopReason::Killed);
            j.occupies_capacity()
        });
        Self::purge_locked(st);
    }

    pub fn retire_session(&self, sid: &str, store: &mizar_session::SessionStore) {
        let mut st = self.state.lock().unwrap();
        if let Some(current) = st.sessions.get(sid)
            && store
                .get_loaded(sid)
                .is_some_and(|s| current.session.ptr_eq(&Arc::downgrade(&s)))
        {
            return;
        }
        if let Some(old) = st.sessions.remove(sid) {
            Self::retire_locked(&mut st, old.generation);
        }
        drop(st);
        self.change.notify_waiters();
    }

    pub(crate) async fn shutdown_session(&self, session: &Arc<Session>) -> Result<(), String> {
        let generation = {
            let mut st = self.state.lock().unwrap();
            let state = st
                .sessions
                .get_mut(&session.id)
                .filter(|s| s.session.ptr_eq(&Arc::downgrade(session)) && !s.closing)
                .ok_or("session closing or retired")?;
            state.closing = true;
            let generation = state.generation;
            for j in st
                .jobs
                .values_mut()
                .filter(|j| j.owner.generation == generation)
            {
                j.stop(StopReason::Killed);
            }
            generation
        };
        self.change.notify_waiters();
        let result = self.drain(|j| j.owner.generation == generation).await;
        if result.is_err() {
            self.reopen(session);
        }
        result
    }

    pub(crate) fn reopen(&self, session: &Arc<Session>) {
        let mut st = self.state.lock().unwrap();
        if let Some(s) = st
            .sessions
            .get_mut(&session.id)
            .filter(|s| s.session.ptr_eq(&Arc::downgrade(session)))
        {
            s.closing = false;
        }
    }

    pub(crate) async fn close_producer(&self, id: u64) {
        {
            let mut st = self.state.lock().unwrap();
            st.producers.remove(&id);
            for j in st.jobs.values_mut().filter(|j| j.owner.producer == id) {
                j.stop(StopReason::Killed);
            }
        }
        let _ = self.drain(|j| j.owner.producer == id).await;
    }

    pub(crate) async fn shutdown(&self) {
        {
            let mut st = self.state.lock().unwrap();
            st.closing = true;
            for j in st.jobs.values_mut() {
                j.stop(StopReason::Killed);
            }
        }
        let _ = self.drain(|_| true).await;
    }

    async fn drain(&self, belongs: impl Fn(&JobEntry) -> bool) -> Result<(), String> {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(2450);
        loop {
            let notified = self.change.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let remaining: Vec<_> = self
                .state
                .lock()
                .unwrap()
                .jobs
                .values()
                .filter(|j| belongs(j) && j.occupies_capacity())
                .map(|j| (j.id.clone(), j.status))
                .collect();
            if remaining.is_empty() {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline
                || remaining.iter().all(|(_, s)| *s == JobStatus::Orphaned)
            {
                let msg = format!("job cleanup unconfirmed: {remaining:?}");
                self.ctx.logger().warn(&msg);
                return Err(msg);
            }
            let _ = tokio::time::timeout_at(deadline, notified).await;
        }
    }
}
fn format_notice(snapshot: &JobSnapshot) -> String {
    let result = match (&snapshot.signal, snapshot.exit_code) {
        (Some(sig), _) => format!("signal={sig}"),
        (None, Some(code)) => format!("exit={code}"),
        (None, None) => "exit=unknown".to_string(),
    };
    format!(
        "[job] {} {} {} dur={}ms",
        snapshot.id,
        snapshot.status.as_str(),
        result,
        snapshot.duration_ms
    )
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 解析并校验 `job` 工具参数。
pub fn parse_job_args(args: &Value) -> Result<JobAction, String> {
    let obj = args
        .as_object()
        .ok_or_else(|| "job arguments must be an object".to_string())?;
    let action = obj
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| "Missing required parameter: action".to_string())?;
    let actions = &*crate::tool::JOB_ACTIONS;
    let variant = actions
        .variants
        .iter()
        .find(|v| v.value == action)
        .ok_or_else(|| format!("Unknown job action: {action}"))?;
    if action == "wait" && obj.contains_key("timeout") {
        return Err("Unknown job.wait parameter 'timeout'. Use timeoutMs (milliseconds).".into());
    }
    for key in obj.keys() {
        if key != actions.discriminator
            && !variant.required.contains(&key.as_str())
            && !variant.optional.contains(&key.as_str())
        {
            return Err(format!("Unexpected parameter for job.{action}: {key}"));
        }
    }
    let id = obj.get("id").and_then(Value::as_str).map(str::to_string);
    match action {
        "list" => Ok(JobAction::List),
        "status" => Ok(JobAction::Status {
            id: id.ok_or_else(|| "Missing required parameter: id".to_string())?,
        }),
        "read" => Ok(JobAction::Read {
            id: id.ok_or_else(|| "Missing required parameter: id".to_string())?,
            offset: parse_offset(obj.get("offset"))?,
            limit: parse_limit(obj.get("limit"))?,
        }),
        "wait" => {
            let timeout_ms = match obj.get("timeoutMs") {
                None => 30_000.0,
                Some(v) => v.as_f64().ok_or("timeoutMs must be a number")?,
            };
            if !(0.0..=60_000.0).contains(&timeout_ms) {
                return Err("timeoutMs must be between 0 and 60000 milliseconds".into());
            }
            let matcher = match obj.get("match") {
                None => None,
                Some(v) => {
                    let s = v
                        .as_str()
                        .ok_or_else(|| "match must be a string".to_string())?;
                    if s.is_empty() || s.len() > 1024 {
                        return Err("match must be non-empty UTF-8 text up to 1024 bytes".into());
                    }
                    Some(s.as_bytes().to_vec())
                }
            };
            Ok(JobAction::Wait {
                id: id.ok_or_else(|| "Missing required parameter: id".to_string())?,
                timeout: timeout_ms / 1000.0,
                offset: parse_offset(obj.get("offset"))?,
                limit: parse_limit(obj.get("limit"))?,
                matcher,
            })
        }
        "kill" => Ok(JobAction::Kill {
            id: id.ok_or_else(|| "Missing required parameter: id".to_string())?,
        }),
        _ => unreachable!(),
    }
}

fn parse_offset(v: Option<&Value>) -> Result<Option<usize>, String> {
    match v {
        None => Ok(None),
        Some(v) => v
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| "offset must be a non-negative integer".into()),
    }
}

fn parse_limit(v: Option<&Value>) -> Result<Option<usize>, String> {
    match v {
        None => Ok(None),
        Some(v) => v
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| (crate::MIN_PAGE_BYTES..=crate::MAX_PAGE_BYTES).contains(n))
            .map(Some)
            .ok_or_else(|| "job.invalid_limit".into()),
    }
}

#[derive(Debug, Clone)]
pub enum JobAction {
    List,
    Status {
        id: String,
    },
    Read {
        id: String,
        offset: Option<usize>,
        limit: Option<usize>,
    },
    Wait {
        id: String,
        timeout: f64,
        offset: Option<usize>,
        limit: Option<usize>,
        matcher: Option<Vec<u8>>,
    },
    Kill {
        id: String,
    },
}

/// 判断参数是否属于只读 `job` 动作（仅成功解析的 list/status/read/wait）。
pub fn is_read_only_job_action(args: &Value) -> bool {
    matches!(
        parse_job_args(args),
        Ok(JobAction::List
            | JobAction::Status { .. }
            | JobAction::Read { .. }
            | JobAction::Wait { .. })
    )
}
