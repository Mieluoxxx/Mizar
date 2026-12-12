//! ACP v2 Prompt 幂等键、内容块解析、与 `TurnEndReason` 停止原因映射
//! （借鉴 `codex-acp/src/AcpV2Prompt.ts` 与官方 `simple_agent_v2.rs`）。

use std::collections::{HashMap, HashSet};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use agent_client_protocol::v2::schema;
use agent_client_protocol::{Error, Result};
use base64::Engine as _;
use mizar_agent_loop::TurnEndReason;
use mizar_image::process_image_bytes;
use mizar_llm_types::ImageAttachment;
use mizar_session::{SessionEntry, SessionEvent};
use sha2::{Digest, Sha256};
use tokio::sync::watch;

pub const ACP_MESSAGE_ID_META_KEY: &str = "acpMessageId";
const KEYED_PROMPT_ID_PREFIX: &str = "acp-prompt-v1:";

/// 根据 `(session_id, idempotency_key)` 派生确定性 `messageId`，重启后可从会话日志还原。
pub fn keyed_prompt_id(session_id: &str, key: &schema::IdempotencyKey) -> schema::MessageId {
    let payload = serde_json::json!([session_id, key.as_str()]).to_string();
    let digest = Sha256::digest(payload.as_bytes());
    let mut hex = String::with_capacity(KEYED_PROMPT_ID_PREFIX.len() + digest.len() * 2);
    hex.push_str(KEYED_PROMPT_ID_PREFIX);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    schema::MessageId::new(hex)
}

#[derive(Clone)]
pub enum KeyedPromptState {
    Pending {
        inserted: watch::Sender<Option<schema::MessageId>>,
        withdrawn: Arc<AtomicBool>,
    },
    Inserted(schema::MessageId),
}

pub enum KeyAdmission {
    New(schema::MessageId),
    AlreadyInserted(schema::MessageId),
    JoinPending {
        inserted: watch::Receiver<Option<schema::MessageId>>,
        withdrawn: Arc<AtomicBool>,
    },
}

/// 单会话生命周期内的幂等键账本（跨 `session/resume` 保留，首次访问可从 JSONL 历史水合）。
#[derive(Default)]
pub struct PromptKeys {
    hydrated: bool,
    entries: HashMap<String, KeyedPromptState>,
}

impl PromptKeys {
    pub fn hydrate_from_entries(&mut self, entries: &[SessionEntry]) {
        if self.hydrated {
            return;
        }
        self.hydrated = true;
        for entry in entries {
            if let SessionEvent::User {
                metadata: Some(meta),
                ..
            } = &entry.event
                && let Some(id) = meta.get(ACP_MESSAGE_ID_META_KEY).and_then(|v| v.as_str())
                && id.starts_with(KEYED_PROMPT_ID_PREFIX)
            {
                self.entries.insert(
                    id.to_owned(),
                    KeyedPromptState::Inserted(schema::MessageId::new(id.to_owned())),
                );
            }
        }
    }

    pub fn admit(&mut self, session_id: &str, key: &schema::IdempotencyKey) -> KeyAdmission {
        let message_id = keyed_prompt_id(session_id, key);
        let lookup = message_id.0.to_string();
        if let Some(existing) = self.entries.get(&lookup) {
            return match existing {
                KeyedPromptState::Inserted(id) => KeyAdmission::AlreadyInserted(id.clone()),
                KeyedPromptState::Pending {
                    inserted,
                    withdrawn,
                } => KeyAdmission::JoinPending {
                    inserted: inserted.subscribe(),
                    withdrawn: Arc::clone(withdrawn),
                },
            };
        }
        let (tx, _rx) = watch::channel(None);
        let withdrawn = Arc::new(AtomicBool::new(false));
        self.entries.insert(
            lookup,
            KeyedPromptState::Pending {
                inserted: tx,
                withdrawn,
            },
        );
        KeyAdmission::New(message_id)
    }

    pub fn mark_inserted(&mut self, message_id: &schema::MessageId) {
        let lookup = message_id.0.to_string();
        if let Some(KeyedPromptState::Pending { inserted, .. }) = self.entries.get(&lookup) {
            let _ = inserted.send(Some(message_id.clone()));
        }
        self.entries
            .insert(lookup, KeyedPromptState::Inserted(message_id.clone()));
    }

    pub fn mark_withdrawn(&mut self, message_id: &schema::MessageId) {
        let lookup = message_id.0.to_string();
        if let Some(KeyedPromptState::Pending { withdrawn, .. }) = self.entries.remove(&lookup) {
            withdrawn.store(true, Ordering::Release);
        }
    }
}

pub struct ParsedPrompt {
    pub text: String,
    pub images: Vec<ImageAttachment>,
    pub echo_blocks: Vec<schema::ContentBlock>,
}

/// 校验并解析 ACP v2 `session/prompt` 内容块；遇到未广告或不支持的类型直接返回 `-32602`。
pub fn parse_prompt_blocks(blocks: &[schema::ContentBlock]) -> Result<ParsedPrompt> {
    if blocks.is_empty() {
        return Err(Error::invalid_params().data("prompt must contain at least one content block"));
    }

    let mut text_parts = Vec::new();
    let mut images = Vec::new();
    let mut seen_non_empty = false;

    for block in blocks {
        match block {
            schema::ContentBlock::Text(text) => {
                text_parts.push(text.text.clone());
                seen_non_empty = true;
            }
            schema::ContentBlock::Image(image) => {
                let raw = base64::engine::general_purpose::STANDARD
                    .decode(image.data.as_bytes())
                    .map_err(|e| {
                        Error::invalid_params().data(format!("invalid image base64: {e}"))
                    })?;
                let processed = process_image_bytes(&raw).map_err(|e| {
                    Error::invalid_params().data(format!("invalid image payload: {e}"))
                })?;
                images.push(processed.attachment);
                seen_non_empty = true;
            }
            schema::ContentBlock::ResourceLink(link) => {
                let title = link.title.as_deref().unwrap_or(link.name.as_str());
                text_parts.push(format!("[Resource: {title} ({})]", link.uri));
                seen_non_empty = true;
            }
            schema::ContentBlock::Resource(embedded) => match &embedded.resource {
                schema::EmbeddedResourceResource::TextResourceContents(text_res) => {
                    text_parts.push(format!(
                        "<resource uri=\"{}\">\n{}\n</resource>",
                        text_res.uri, text_res.text
                    ));
                    seen_non_empty = true;
                }
                schema::EmbeddedResourceResource::BlobResourceContents(_) | _ => {
                    return Err(Error::invalid_params()
                        .data("binary or unknown embedded resource blobs are not supported"));
                }
            },
            schema::ContentBlock::Audio(_) => {
                return Err(Error::invalid_params()
                    .data("Unsupported content block type: audio (not advertised)"));
            }
            schema::ContentBlock::Other(_) => {
                return Err(Error::invalid_params().data("Unsupported content block type"));
            }
            _ => {
                return Err(Error::invalid_params().data("Unsupported content block type"));
            }
        }
    }

    let text = text_parts.join("");
    if !seen_non_empty {
        return Err(Error::invalid_params().data("prompt must contain at least one content block"));
    }

    Ok(ParsedPrompt {
        text,
        images,
        echo_blocks: blocks.to_vec(),
    })
}

/// 将 `TurnEndReason` 映射为 ACP v2 `StopReason`。
pub fn map_turn_end_reason(reason: &TurnEndReason) -> schema::StopReason {
    match reason {
        TurnEndReason::Completed | TurnEndReason::Yielded => schema::StopReason::EndTurn,
        TurnEndReason::Truncated => schema::StopReason::MaxTokens,
        TurnEndReason::MaxSteps => schema::StopReason::MaxTurnRequests,
        TurnEndReason::Cancelled => schema::StopReason::Cancelled,
        TurnEndReason::Error { message } => schema::StopReason::Error(
            schema::ErrorStopReason::new()
                .error(schema::Error::internal_error().data(message.clone())),
        ),
    }
}

/// 跟踪正在等待插入确认的 prompt（通过 `AgentTurnInputEvent` 精确解除阻塞）。
#[derive(Default, Clone)]
pub struct InsertionWaiters {
    inner: Arc<Mutex<HashMap<String, tokio::sync::oneshot::Sender<u64>>>>,
    inserted_ids: Arc<Mutex<HashSet<String>>>,
}

impl InsertionWaiters {
    pub fn register(&self, message_id: String) -> tokio::sync::oneshot::Receiver<u64> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.inner.lock().unwrap().insert(message_id, tx);
        rx
    }

    pub fn notify_inserted(&self, message_id: &str, seq: u64) {
        self.inserted_ids
            .lock()
            .unwrap()
            .insert(message_id.to_owned());
        if let Some(tx) = self.inner.lock().unwrap().remove(message_id) {
            let _ = tx.send(seq);
        }
    }

    pub fn cancel_waiter(&self, message_id: &str) {
        self.inner.lock().unwrap().remove(message_id);
    }
}
