use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use agent_client_protocol::v2::schema;
use agent_client_protocol::{Error, Result};
use mizar_agent_loop::TurnEndReason;
use mizar_image::{ImageProcessError, process_image_base64};
use mizar_llm_types::{ImageAttachment, sha256_hex};
use mizar_session::{SessionEntry, SessionEvent};
use tokio::sync::watch;

pub const ACP_MESSAGE_ID_META_KEY: &str = "acpMessageId";
const KEYED_PROMPT_ID_PREFIX: &str = "acp-prompt-v1:";

pub fn keyed_prompt_id(session_id: &str, key: &schema::IdempotencyKey) -> schema::MessageId {
    let payload = serde_json::json!([session_id, key.as_str()]).to_string();
    schema::MessageId::new(format!(
        "{KEYED_PROMPT_ID_PREFIX}{}",
        sha256_hex(payload.as_bytes())
    ))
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
                let processed =
                    process_image_base64(Cow::Borrowed(&image.data)).map_err(|e| match e {
                        ImageProcessError::InvalidBase64(err) => {
                            Error::invalid_params().data(format!("invalid image base64: {err}"))
                        }
                        other => {
                            Error::invalid_params().data(format!("invalid image payload: {other}"))
                        }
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

struct PendingInsertion {
    session_id: String,
    inbox_id: Option<String>,
    inserted: tokio::sync::oneshot::Sender<u64>,
}

#[derive(Default, Clone)]
pub struct InsertionWaiters {
    inner: Arc<Mutex<HashMap<String, PendingInsertion>>>,
}

impl InsertionWaiters {
    pub fn register(
        &self,
        session_id: &str,
        message_id: String,
        inbox_id: Option<String>,
    ) -> tokio::sync::oneshot::Receiver<u64> {
        let (inserted, rx) = tokio::sync::oneshot::channel();
        self.inner.lock().unwrap().insert(
            message_id,
            PendingInsertion {
                session_id: session_id.to_owned(),
                inbox_id,
                inserted,
            },
        );
        rx
    }

    pub fn notify_inserted(&self, message_id: &str, seq: u64) {
        if let Some(waiter) = self.inner.lock().unwrap().remove(message_id) {
            let _ = waiter.inserted.send(seq);
        }
    }

    pub fn cancel_waiter(&self, message_id: &str) {
        self.inner.lock().unwrap().remove(message_id);
    }

    // ACP prompts awaiting insertion belong to this request. A failed turn must
    // release their responders and cannot replay them in a later explicit prompt.
    pub fn finish_turn(&self, session_id: &str, agent_loop: &mizar_agent_loop::AgentLoop) {
        let pending: Vec<_> = self
            .inner
            .lock()
            .unwrap()
            .extract_if(|_, waiter| waiter.session_id == session_id)
            .map(|(_, waiter)| waiter)
            .collect();
        for waiter in pending {
            if let Some(id) = waiter.inbox_id {
                agent_loop.remove_inbox_message(session_id, &id);
            }
        }
    }
}
