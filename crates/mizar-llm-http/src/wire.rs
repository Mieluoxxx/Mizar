use serde_json::Value;

#[derive(Default)]
pub struct WireArray(Vec<u8>, Option<usize>);

impl WireArray {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn push(&mut self, value: Value) {
        if !self.0.is_empty() {
            self.0.push(b',');
        }
        serde_json::to_writer(&mut self.0, &value).expect("JSON value");
    }

    fn extend_encoded(&mut self, items: &[u8]) {
        if items.is_empty() {
            return;
        }
        if !self.0.is_empty() {
            self.0.push(b',');
        }
        self.0.extend_from_slice(items);
    }

    pub fn append(
        &mut self,
        msg: &mizar_llm::RequestMessage,
        protocol: &'static str,
        provider: &str,
        model: &str,
        options: &mizar_llm::GenerateOptions,
        build: impl FnOnce(&mizar_llm::Message) -> Vec<Value>,
    ) {
        let bytes = msg.wire_array(
            protocol,
            provider,
            model,
            options.supports_images != Some(false),
            || build(&options.message_for_model(msg)),
        );
        self.extend_encoded(&bytes[1..bytes.len() - 1]);
    }

    pub fn into_values(self) -> Vec<Value> {
        let mut bytes = vec![b'['];
        bytes.extend_from_slice(&self.0);
        bytes.push(b']');
        serde_json::from_slice(&bytes).expect("encoded JSON array")
    }

    pub fn push_blocks(&mut self, role: &str, blocks: &Self) {
        if !self.0.is_empty() {
            self.0.push(b',');
        }
        self.0.extend_from_slice(br#"{"content":["#);
        self.0.extend_from_slice(&blocks.0);
        if role == "user" && blocks.0.last() == Some(&b'}') {
            self.1 = Some(self.0.len() - 1);
        }
        self.0.extend_from_slice(br#"],"role":"#);
        serde_json::to_writer(&mut self.0, role).expect("role");
        self.0.push(b'}');
    }

    pub fn set_user_cache_control(&mut self, ctrl: &Value) {
        if let Some(end) = self.1.take() {
            let mut field = br#","cache_control":"#.to_vec();
            serde_json::to_writer(&mut field, ctrl).expect("cache control");
            self.0.splice(end..end, field);
        }
    }

    pub fn contents(&self) -> &[u8] {
        &self.0
    }

    pub fn finish(&self, body: Value, field: &str) -> Vec<u8> {
        Self::finish_items(body, field, &self.0)
    }

    /// The caller must first verify the prefix against a complete sequence of items.
    pub fn finish_after_prefix(
        &self,
        body: Value,
        field: &str,
        prefix_len: usize,
    ) -> Option<Vec<u8>> {
        let suffix = self.0.get(prefix_len..)?.strip_prefix(b",")?;
        Some(Self::finish_items(body, field, suffix))
    }

    fn finish_items(body: Value, field: &str, items: &[u8]) -> Vec<u8> {
        let mut bytes = serde_json::to_vec(&body).expect("request object");
        assert_eq!(bytes.pop(), Some(b'}'));
        if bytes.len() > 1 {
            bytes.push(b',');
        }
        serde_json::to_writer(&mut bytes, field).expect("JSON key");
        bytes.reserve_exact(items.len() + 4);
        bytes.extend_from_slice(b":[");
        bytes.extend_from_slice(items);
        bytes.extend_from_slice(b"]}");
        bytes
    }
}
