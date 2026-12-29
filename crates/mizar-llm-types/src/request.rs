use crate::Message;
use std::sync::{Arc, OnceLock};

#[derive(Clone)]
pub struct RequestMessage(Arc<Inner>);

struct Inner {
    message: Message,
    wire: OnceLock<Encoded>,
}

struct Encoded {
    protocol: &'static str,
    provider: String,
    model: String,
    images: bool,
    array: Arc<[u8]>,
}

impl serde::Serialize for RequestMessage {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.as_ref().serialize(serializer)
    }
}
impl<'de> serde::Deserialize<'de> for RequestMessage {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Message::deserialize(deserializer).map(Into::into)
    }
}

impl From<Message> for RequestMessage {
    fn from(message: Message) -> Self {
        Self(Arc::new(Inner {
            message,
            wire: OnceLock::new(),
        }))
    }
}

impl AsRef<Message> for RequestMessage {
    fn as_ref(&self) -> &Message {
        &self.0.message
    }
}

impl std::ops::Deref for RequestMessage {
    type Target = Message;
    fn deref(&self) -> &Self::Target {
        self.as_ref()
    }
}

impl RequestMessage {
    pub fn wire_array(
        &self,
        protocol: &'static str,
        provider: &str,
        model: &str,
        images: bool,
        build: impl FnOnce() -> Vec<serde_json::Value>,
    ) -> Arc<[u8]> {
        if let Some(hit) = self.0.wire.get()
            && hit.protocol == protocol
            && hit.provider == provider
            && hit.model == model
            && hit.images == images
        {
            return Arc::clone(&hit.array);
        }
        let array: Arc<[u8]> =
            Arc::from(serde_json::to_vec(&build()).expect("JSON values are serializable"));
        // A route reload can change the role of an instruction without changing the model.
        if !matches!(self.as_ref(), Message::Developer { .. })
            && Arc::strong_count(&self.0) > 1
            && self.0.wire.get().is_none()
        {
            let _ = self.0.wire.set(Encoded {
                protocol,
                provider: provider.into(),
                model: model.into(),
                images,
                array: Arc::clone(&array),
            });
        }
        array
    }
}
