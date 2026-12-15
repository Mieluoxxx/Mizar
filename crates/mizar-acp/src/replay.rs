//! ACP v2 `session/resume` 历史重放闸门与历史投影（借鉴 `codex-acp/src/AcpV2Replay.ts`）。
//!
//! - 重放期间通过 `tokio::task_local!` 区分历史回放与后台实时通知，实时通知自动缓冲不穿插。
//! - 历史推完后发送 `replay_complete`，再同步当前状态快照并顺序 drain 缓冲的实时通知。
//! - 每条历史实体使用基于 `SessionEntry.seq` 或 `acpMessageId` 的确定性 ID，整包替换并显式清 `_meta: null`。

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::sync::{Arc, Mutex};

use agent_client_protocol::v2::schema;
use mizar_llm_types::ContentBlock as MizarContentBlock;
use mizar_session::{SessionEntry, SessionEvent};

use crate::prompt::ACP_MESSAGE_ID_META_KEY;

tokio::task_local! {
    static IN_HISTORY_REPLAY: String;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReplayPhase {
    History,
    Flushing,
    Open,
}

struct GateState {
    phase: ReplayPhase,
    pending: VecDeque<schema::SessionUpdate>,
}

type UpdateSender = Arc<dyn Fn(&schema::SessionId, schema::SessionUpdate) + Send + Sync>;

#[derive(Clone)]
pub struct ReplayGate {
    sessions: Arc<Mutex<HashMap<String, GateState>>>,
    send: UpdateSender,
}

impl ReplayGate {
    pub fn new(send: UpdateSender) -> Self {
        Self {
            sessions: Arc::new(Mutex::new(HashMap::new())),
            send,
        }
    }

    /// 经由重放闸门发出 `session/update`：若该会话正在重放历史且非当前历史读上下文，则入队缓冲。
    pub fn emit(&self, session_id: &schema::SessionId, update: schema::SessionUpdate) {
        let sid = session_id.0.as_ref();
        let is_in_history = IN_HISTORY_REPLAY
            .try_with(|active| active == sid)
            .unwrap_or(false);

        let should_send_now = {
            let mut map = self.sessions.lock().unwrap();
            match map.get_mut(sid) {
                None => true,
                Some(gate) => match gate.phase {
                    ReplayPhase::Open => true,
                    ReplayPhase::History if is_in_history && is_history_update(&update) => true,
                    ReplayPhase::History | ReplayPhase::Flushing => {
                        gate.pending.push_back(update.clone());
                        false
                    }
                },
            }
        };

        if should_send_now {
            (self.send)(session_id, update);
        }
    }

    /// 执行受闸门保护的历史重放：先推历史，再推 `replay_complete`，同步状态后 drain 实时队列。
    pub async fn run_replay<T, F, Fut>(
        &self,
        session_id: &schema::SessionId,
        replay_fn: F,
        sync_after_complete: impl FnOnce(),
    ) -> Result<T, agent_client_protocol::Error>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T, agent_client_protocol::Error>>,
    {
        let sid = session_id.0.to_string();
        {
            let mut map = self.sessions.lock().unwrap();
            if map.contains_key(&sid) {
                return Err(agent_client_protocol::Error::invalid_request()
                    .data("Session replay is already in progress"));
            }
            map.insert(
                sid.clone(),
                GateState {
                    phase: ReplayPhase::History,
                    pending: VecDeque::new(),
                },
            );
        }

        struct Cleanup<'a> {
            gate: &'a ReplayGate,
            sid: String,
        }
        impl Drop for Cleanup<'_> {
            fn drop(&mut self) {
                self.gate.sessions.lock().unwrap().remove(&self.sid);
            }
        }
        let _cleanup = Cleanup {
            gate: self,
            sid: sid.clone(),
        };

        let result = IN_HISTORY_REPLAY.scope(sid.clone(), replay_fn()).await?;

        {
            let mut map = self.sessions.lock().unwrap();
            if let Some(gate) = map.get_mut(&sid) {
                gate.phase = ReplayPhase::Flushing;
            }
        }

        (self.send)(
            session_id,
            schema::SessionUpdate::ReplayComplete(schema::ReplayComplete::new()),
        );
        sync_after_complete();

        loop {
            let next = {
                let mut map = self.sessions.lock().unwrap();
                match map.get_mut(&sid) {
                    Some(gate) => match gate.pending.pop_front() {
                        Some(item) => Some(item),
                        None => {
                            gate.phase = ReplayPhase::Open;
                            None
                        }
                    },
                    None => None,
                }
            };
            let Some(update) = next else {
                break;
            };
            (self.send)(session_id, update);
        }

        Ok(result)
    }
}

fn is_history_update(update: &schema::SessionUpdate) -> bool {
    !matches!(
        update,
        schema::SessionUpdate::StateUpdate(_)
            | schema::SessionUpdate::AvailableCommandsUpdate(_)
            | schema::SessionUpdate::ConfigOptionUpdate(_)
            | schema::SessionUpdate::SessionInfoUpdate(_)
            | schema::SessionUpdate::UsageUpdate(_)
            | schema::SessionUpdate::Notice(_)
    )
}

/// 将 `SessionEntry` 日志确定性投影为 ACP v2 整包重放更新序列。
pub fn project_entries_for_replay(entries: &[SessionEntry]) -> Vec<schema::SessionUpdate> {
    let mut updates = Vec::new();
    for entry in entries {
        match &entry.event {
            SessionEvent::User {
                text,
                images,
                metadata,
            } => {
                let msg_id = metadata
                    .as_ref()
                    .and_then(|m| m.get(ACP_MESSAGE_ID_META_KEY))
                    .and_then(|v| v.as_str())
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("mizar-user:{}", entry.seq));
                let mut content = Vec::new();
                if !text.is_empty() {
                    content.push(schema::ContentBlock::from(text.clone()));
                }
                for img in images {
                    content.push(schema::ContentBlock::Image(schema::ImageContent::new(
                        &*img.data,
                        img.media_type.as_str(),
                    )));
                }
                updates.push(schema::SessionUpdate::UserMessage(
                    schema::UserMessage::new(msg_id)
                        .content(content)
                        .meta(Option::<schema::Meta>::None),
                ));
            }
            SessionEvent::Assistant { blocks, .. } => {
                for (idx, block) in blocks.iter().enumerate() {
                    match block {
                        MizarContentBlock::Reasoning { text } if !text.is_empty() => {
                            let id = format!("mizar-thought:{}:{idx}", entry.seq);
                            updates.push(schema::SessionUpdate::AgentThought(
                                schema::AgentThought::new(id)
                                    .content(vec![schema::ContentBlock::from(text.clone())])
                                    .meta(Option::<schema::Meta>::None),
                            ));
                        }
                        MizarContentBlock::Text { text } if !text.is_empty() => {
                            let id = format!("mizar-asst:{}:{idx}", entry.seq);
                            updates.push(schema::SessionUpdate::AgentMessage(
                                schema::AgentMessage::new(id)
                                    .content(vec![schema::ContentBlock::from(text.clone())])
                                    .meta(Option::<schema::Meta>::None),
                            ));
                        }
                        MizarContentBlock::ToolCall {
                            id,
                            name,
                            arguments,
                        } => {
                            let raw_input = serde_json::from_str::<serde_json::Value>(arguments)
                                .unwrap_or_else(|_| serde_json::Value::String(arguments.clone()));
                            updates.push(schema::SessionUpdate::ToolCallUpdate(
                                schema::ToolCallUpdate::new(id.clone())
                                    .name(name.clone())
                                    .title(format_tool_title(name, Some(&raw_input)))
                                    .kind(classify_tool_kind(name))
                                    .status(schema::ToolCallStatus::InProgress)
                                    .raw_input(raw_input)
                                    .meta(Option::<schema::Meta>::None),
                            ));
                        }
                        _ => {}
                    }
                }
            }
            SessionEvent::ToolResult {
                tool_call_id,
                name,
                content,
                is_error,
                images,
                ..
            } => {
                let status = if *is_error {
                    schema::ToolCallStatus::Failed
                } else {
                    schema::ToolCallStatus::Completed
                };
                let mut items = Vec::new();
                if !content.is_empty() {
                    items.push(schema::ToolCallContent::Content(Box::new(
                        schema::Content::new(schema::ContentBlock::from(content.clone())),
                    )));
                }
                for img in images {
                    items.push(schema::ToolCallContent::Content(Box::new(
                        schema::Content::new(schema::ContentBlock::Image(
                            schema::ImageContent::new(&*img.data, img.media_type.as_str()),
                        )),
                    )));
                }
                updates.push(schema::SessionUpdate::ToolCallUpdate(
                    schema::ToolCallUpdate::new(tool_call_id.clone())
                        .name(name.clone())
                        .status(status)
                        .content(items)
                        .capabilities(Option::<schema::ToolCallCapabilities>::None)
                        .meta(Option::<schema::Meta>::None),
                ));
            }
            SessionEvent::Handoff { meta, summary, .. } => {
                let compaction_id = format!("mizar-handoff:{}:{}", meta.id, entry.seq);
                updates.push(schema::SessionUpdate::CompactionUpdate(
                    schema::CompactionUpdate::new(compaction_id)
                        .status(schema::CompactionStatus::Completed)
                        .summary(vec![schema::ContentBlock::from(summary.clone())])
                        .meta(Option::<schema::Meta>::None),
                ));
            }
            SessionEvent::BashExecution { .. }
            | SessionEvent::ContextNotice { .. }
            | SessionEvent::ToolResultPrune { .. }
            | SessionEvent::Trace { .. }
            | SessionEvent::ActiveTools { .. }
            | SessionEvent::Selection { .. } => {}
        }
    }
    updates
}

pub fn classify_tool_kind(name: &str) -> schema::ToolKind {
    match name {
        "read" => schema::ToolKind::Read,
        "edit" | "write" => schema::ToolKind::Edit,
        "bash" => schema::ToolKind::Execute,
        "grep" | "find" | "tool_search" => schema::ToolKind::Search,
        _ => schema::ToolKind::Other,
    }
}

pub fn format_tool_title(name: &str, args: Option<&serde_json::Value>) -> String {
    match name {
        "bash" => args
            .and_then(|v| v.get("command"))
            .and_then(|v| v.as_str())
            .map(|cmd| {
                let single = cmd.lines().next().unwrap_or(cmd).trim();
                truncate_chars(single, 80)
            })
            .unwrap_or_else(|| "Run bash command".to_owned()),
        "read" => args
            .and_then(|v| v.get("path"))
            .and_then(|v| v.as_str())
            .map(|p| format!("Read {p}"))
            .unwrap_or_else(|| "Read file".to_owned()),
        "edit" => args
            .and_then(|v| v.get("path"))
            .and_then(|v| v.as_str())
            .map(|p| format!("Edit {p}"))
            .unwrap_or_else(|| "Edit file".to_owned()),
        "write" => args
            .and_then(|v| v.get("path"))
            .and_then(|v| v.as_str())
            .map(|p| format!("Write {p}"))
            .unwrap_or_else(|| "Write file".to_owned()),
        "grep" => args
            .and_then(|v| v.get("pattern"))
            .and_then(|v| v.as_str())
            .map(|p| format!("Search {}", truncate_chars(p, 60)))
            .unwrap_or_else(|| "Search files".to_owned()),
        "find" => args
            .and_then(|v| v.get("pattern"))
            .and_then(|v| v.as_str())
            .map(|p| format!("Find {}", truncate_chars(p, 60)))
            .unwrap_or_else(|| "Find files".to_owned()),
        other => other.to_owned(),
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}
