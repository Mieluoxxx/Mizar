//! In-memory reminders owned by a loaded session. A repeat has at most one unread delivery.
use cordis::{BoxError, BoxFuture, Cleanup, Context, Inject, Plugin};
use mizar_agent_loop::{
    AgentInboxClaimedEvent, AgentInboxDiscardedEvent, AgentLoop, EVENT_AGENT_INBOX_CLAIMED,
    EVENT_AGENT_INBOX_DISCARDED, InboxMessage,
};
use mizar_session::{EVENT_SESSION_UNLOADED, Session, SessionStore, SessionUnloadedPayload};
use mizar_tools::{ToolDefinition, ToolOutput, ToolsContextExt};
use serde::Serialize;
use serde_json::json;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

pub const SERVICE_SCHEDULE: &str = "schedule";
pub const EVENT_SCHEDULE_CHANGED: &str = "schedule/changed";
const MAX_TEXT_BYTES: usize = 8192;
const MAX_DELAY_SECS: u64 = 366 * 86400;
const MAX_SCHEDULES_PER_SESSION: usize = 32;

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleInfo {
    pub id: String,
    pub text: String,
    pub next_at_ms: u64,
    pub interval_ms: Option<u64>,
    pub pending: bool,
}
struct Entry {
    owner: Weak<Session>,
    id: String,
    text: String,
    next_at_ms: u64,
    interval_ms: Option<u64>,
    due: Instant,
    pending: Option<String>,
    stop: CancellationToken,
}

pub struct ScheduleRuntime {
    ctx: Context,
    sessions: Arc<SessionStore>,
    agent: Arc<AgentLoop>,
    entries: Mutex<Vec<Entry>>,
    change: Notify,
    shutdown: CancellationToken,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

impl ScheduleRuntime {
    fn changed(&self, sid: &str) {
        self.change.notify_one();
        self.ctx.emit(EVENT_SCHEDULE_CHANGED, sid.to_owned());
    }

    pub fn create(
        &self,
        sid: &str,
        text: String,
        delay: Duration,
        interval: Option<Duration>,
    ) -> Result<String, String> {
        let owner = self
            .sessions
            .get_loaded(sid)
            .filter(|s| !s.is_ephemeral() && !s.header().is_subagent())
            .ok_or("No active parent session")?;
        let max = Duration::from_secs(MAX_DELAY_SECS);
        if text.trim().is_empty() || text.len() > MAX_TEXT_BYTES {
            return Err("A prompt of 1–8192 bytes is required".into());
        }
        if delay < Duration::from_secs(1)
            || delay > max
            || interval.is_some_and(|d| d < Duration::from_secs(10) || d > max)
        {
            return Err("Delay must be 1s–366d, repeat interval 10s–366d".into());
        }
        let mut entries = self.entries.lock().unwrap();
        if self.shutdown.is_cancelled()
            || !self
                .sessions
                .get_loaded(sid)
                .is_some_and(|s| Arc::ptr_eq(&s, &owner))
        {
            return Err("Session closed".into());
        }
        if entries
            .iter()
            .filter(|e| e.owner.ptr_eq(&Arc::downgrade(&owner)))
            .count()
            >= MAX_SCHEDULES_PER_SESSION
        {
            return Err("Schedule limit reached (32)".into());
        }
        let id = uuid::Uuid::new_v4().simple().to_string();
        entries.push(Entry {
            owner: Arc::downgrade(&owner),
            id: id.clone(),
            text,
            interval_ms: interval.map(|d| d.as_millis() as u64),
            next_at_ms: now_ms() + delay.as_millis() as u64,
            due: Instant::now() + delay,
            pending: None,
            stop: self.shutdown.child_token(),
        });
        drop(entries);
        self.changed(sid);
        Ok(id)
    }
    pub fn list(&self, sid: &str) -> Vec<ScheduleInfo> {
        let Some(owner) = self.sessions.get_loaded(sid) else {
            return vec![];
        };
        let mut items: Vec<_> = self
            .entries
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.owner.ptr_eq(&Arc::downgrade(&owner)))
            .map(|e| ScheduleInfo {
                id: e.id.clone(),
                text: e.text.clone(),
                next_at_ms: e.next_at_ms,
                interval_ms: e.interval_ms,
                pending: e.pending.is_some(),
            })
            .collect();
        items.sort_by_key(|e| e.next_at_ms);
        items
    }
    pub fn has_pending(&self, sid: &str) -> bool {
        self.entries
            .lock()
            .unwrap()
            .iter()
            .any(|e| e.owner.upgrade().is_some_and(|s| s.id == sid))
    }
    pub fn cancel(&self, sid: &str, id: &str) -> bool {
        let Some(owner) = self.sessions.get_loaded(sid) else {
            return false;
        };
        let mut entries = self.entries.lock().unwrap();
        let Some(pos) = entries
            .iter()
            .position(|e| e.id == id && e.owner.ptr_eq(&Arc::downgrade(&owner)))
        else {
            return false;
        };
        let entry = entries.remove(pos);
        entry.stop.cancel();
        drop(entries);
        if let Some(id) = entry.pending {
            self.agent.remove_inbox_message(sid, &id);
        }
        self.changed(sid);
        true
    }
    fn consumed(&self, sid: &str, ids: &[String]) {
        let mut entries = self.entries.lock().unwrap();
        let mut changed = false;
        entries.retain_mut(|entry| {
            if !entry.pending.as_ref().is_some_and(|id| ids.contains(id)) {
                return true;
            }
            changed = true;
            let Some(ms) = entry.interval_ms else {
                return false;
            };
            entry.pending = None;
            // Skip missed ticks while the session was inactive.
            if entry.due <= Instant::now() {
                entry.due = Instant::now() + Duration::from_millis(ms);
                entry.next_at_ms = now_ms() + ms;
            }
            true
        });
        drop(entries);
        if changed {
            self.changed(sid);
        }
    }
    async fn run(&self) {
        while !self.shutdown.is_cancelled() {
            let delay = self
                .entries
                .lock()
                .unwrap()
                .iter()
                .filter(|e| e.pending.is_none())
                .map(|e| e.due.saturating_duration_since(Instant::now()))
                .min()
                .unwrap_or(Duration::from_secs(86400));
            tokio::select! {
                _=self.shutdown.cancelled()=>break,
                _=self.change.notified()=>continue,
                _=tokio::time::sleep(delay)=>self.fire_next(),
            }
        }
    }
    fn fire_next(&self) {
        let (owner, id, msg, stop) = {
            let mut entries = self.entries.lock().unwrap();
            entries.retain(|e| e.owner.strong_count() > 0);
            let Some(entry) = entries
                .iter_mut()
                .find(|e| e.pending.is_none() && e.due <= Instant::now())
            else {
                return;
            };
            let Some(owner) = entry.owner.upgrade() else {
                return;
            };
            let msg = InboxMessage::plugin(
                SERVICE_SCHEDULE,
                Some(entry.text.chars().take(80).collect()),
                format!("[scheduled reminder] {}", entry.text),
            );
            entry.pending = Some(msg.id.clone());
            if let Some(ms) = entry.interval_ms {
                entry.due = Instant::now() + Duration::from_millis(ms);
                entry.next_at_ms = now_ms() + ms;
            }
            (owner, entry.id.clone(), msg, entry.stop.clone())
        };
        let message_id = msg.id.clone();
        if self.agent.deliver_notification(&owner, msg, &stop).is_err() {
            self.entries.lock().unwrap().retain(|e| e.id != id);
        } else if stop.is_cancelled() {
            self.agent.remove_inbox_message(&owner.id, &message_id);
        }
        self.changed(&owner.id);
    }
    fn invoke(&self, sid: &str, args: serde_json::Value) -> Result<ToolOutput, BoxError> {
        let value = match args["action"].as_str() {
            Some("list") => json!({"schedules":self.list(sid)}),
            Some("cancel") => {
                let id = args["id"].as_str().ok_or("Missing id")?;
                json!({"cancelled":self.cancel(sid,id)})
            }
            Some("create") => {
                let interval = args
                    .get("intervalSeconds")
                    .map(|v| {
                        v.as_u64()
                            .map(Duration::from_secs)
                            .ok_or("Invalid intervalSeconds")
                    })
                    .transpose()?;
                let text = args["text"].as_str().ok_or("Missing text")?;
                let delay = Duration::from_secs(
                    args["delaySeconds"]
                        .as_u64()
                        .ok_or("Missing delaySeconds")?,
                );
                let id = self.create(sid, text.to_owned(), delay, interval)?;
                json!({"id":id,"lifetime":"session"})
            }
            _ => return Err("Invalid schedule action".into()),
        };
        Ok(ToolOutput::text(value.to_string()).with_structured(value))
    }
    pub fn shutdown(&self) {
        self.shutdown.cancel();
        let entries = std::mem::take(&mut *self.entries.lock().unwrap());
        for e in entries {
            if let (Some(owner), Some(id)) = (e.owner.upgrade(), e.pending) {
                self.agent.remove_inbox_message(&owner.id, &id);
            }
        }
    }
}

#[derive(Clone, Copy)]
pub struct SchedulePlugin;
impl Plugin for SchedulePlugin {
    type Config = ();
    fn name(&self) -> Option<&str> {
        Some(SERVICE_SCHEDULE)
    }
    fn inject(&self) -> Inject {
        Inject::from(["tools", "agentLoop", "sessions"])
    }
    fn apply(&self, ctx: Context, (): ()) -> BoxFuture<'static, Result<Option<Cleanup>, BoxError>> {
        Box::pin(async move {
            let runtime = Arc::new(ScheduleRuntime {
                ctx: ctx.clone(),
                sessions: ctx.service("sessions")?,
                agent: ctx.service("agentLoop")?,
                entries: Mutex::default(),
                change: Notify::new(),
                shutdown: CancellationToken::new(),
            });
            ctx.provide(SERVICE_SCHEDULE, runtime.clone())?;
            let r = runtime.clone();
            ctx.on(
                EVENT_SESSION_UNLOADED,
                move |ev: &SessionUnloadedPayload| {
                    let owner = Arc::downgrade(&ev.session);
                    r.entries.lock().unwrap().retain(|e| {
                        if e.owner.ptr_eq(&owner) {
                            e.stop.cancel();
                            false
                        } else {
                            true
                        }
                    });
                    r.change.notify_one();
                },
            )?;
            let r = runtime.clone();
            ctx.on(
                EVENT_AGENT_INBOX_CLAIMED,
                move |ev: &AgentInboxClaimedEvent| {
                    r.consumed(&ev.session_id, std::slice::from_ref(&ev.message_id))
                },
            )?;
            let r = runtime.clone();
            ctx.on(
                EVENT_AGENT_INBOX_DISCARDED,
                move |ev: &AgentInboxDiscardedEvent| r.consumed(&ev.session_id, &ev.message_ids),
            )?;
            let tools = ctx.tools()?;
            let r = runtime.clone();
            let tool = ToolDefinition::async_rich_tool(
                SERVICE_SCHEDULE,
                "Only schedule reminders explicitly requested by the user. Stored in memory for this session only (lost on session unload or exit, max 32 per session). Delay and optional repeat interval are in seconds (delay 1–31622400, interval 10–31622400). Use list or cancel by id.",
                json!({
                    "type": "object",
                    "properties": {
                        "action": {
                            "type": "string",
                            "enum": ["create", "list", "cancel"],
                            "description": "Operation to perform."
                        },
                        "text": {
                            "type": "string",
                            "minLength": 1,
                            "maxLength": MAX_TEXT_BYTES,
                            "description": "Reminder message for create (non-empty, 1–8192 UTF-8 bytes)."
                        },
                        "delaySeconds": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": MAX_DELAY_SECS,
                            "description": "Seconds until the first reminder fires (1–31622400, up to 366 days)."
                        },
                        "intervalSeconds": {
                            "type": "integer",
                            "minimum": 10,
                            "maximum": MAX_DELAY_SECS,
                            "description": "Optional repeat interval in seconds (10–31622400, up to 366 days)."
                        },
                        "id": {
                            "type": "string",
                            "description": "Schedule id returned by create or list (required for cancel)."
                        }
                    },
                    "required": ["action"],
                    "additionalProperties": false
                }),
                move |args, call| {
                    let r = r.clone();
                    async move { r.invoke(call.session_id().ok_or("Missing session")?, args) }
                },
            )
            .with_read_only_with(|args| args["action"] == "list");
            ctx.effect("schedule.tool", move || tools.register(tool).map(Some))?;
            let r = runtime.clone();
            let task = tokio::spawn(async move { r.run().await });
            Ok(Some(Cleanup::async_fn(move || async move {
                runtime.shutdown();
                let _ = task.await;
            })))
        })
    }
}
