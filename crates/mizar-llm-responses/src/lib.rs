use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cordis::{BoxError, BoxFuture, Cleanup, Context, Inject, Plugin};
use mizar_llm::{
    BoxChunkStream, CacheRetention, ContentBlock, ContentBlockKind, FinishReason, GenerateOptions,
    ImageAttachment, LlmAdapter, LlmContextExt, LlmError, LlmErrorCode, Message, ModelCatalog,
    ModelInfo, ModelRouteInfo, ProviderInfo, ReasoningEffort, ReplayEnvelope, SessionAffinityMode,
    SseEvent, StreamChunk, TokenUsage, ToolSchema, clamp_openai_prompt_cache_key,
    classify_inband_error_value, classify_non_json_sse_frame, detect_session_affinity_mode,
    push_session_affinity_headers, resolve_cache_retention,
};
use mizar_llm_http::{
    DEFAULT_IDLE_TIMEOUT, SseRequest, SseStreamDecoder, WireArray, discover_models_or_cached,
    error_chunk_stream, provider_info, resolve_credential, shared_http_client,
    spawn_encoded_sse_stream, trim_base_url,
};
use serde_json::{Value, json};

mod websocket;

pub const PROTOCOL_RESPONSES: &str = "openai-responses";
const OPENAI_RESPONSES_MIN_OUTPUT_TOKENS: u32 = 16;

#[derive(Debug, Clone)]
pub struct ResponsesConfig {
    pub provider: String,
    pub display_name: Option<String>,
    pub api_key: Option<String>,
    pub api_key_env: Option<String>,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub headers: HashMap<String, String>,
    pub supports_max_output_tokens: bool,
    pub supports_developer_role: bool,
    pub use_top_level_instructions: bool,
    pub supports_strict_mode: bool,
    pub supports_store: bool,
    pub supports_temperature: bool,
    pub supports_reasoning_effort: bool,
    pub supports_websockets: bool,
    pub supports_configuration_update: bool,
    pub supports_additional_tools: bool,
    pub supports_prompt_cache_key: bool,
    pub send_session_affinity_headers: Option<bool>,
    pub session_affinity_mode: Option<SessionAffinityMode>,
    pub supports_long_cache_retention: bool,
    pub default_cache_retention: Option<CacheRetention>,
    pub models: Vec<ModelInfo>,
    pub idle_timeout: Duration,
}

impl Default for ResponsesConfig {
    fn default() -> Self {
        Self {
            provider: "responses".to_string(),
            display_name: None,
            api_key: None,
            api_key_env: None,
            base_url: None,
            model: None,
            headers: HashMap::new(),
            supports_max_output_tokens: true,
            supports_developer_role: true,
            use_top_level_instructions: false,
            supports_strict_mode: false,
            supports_store: true,
            supports_temperature: true,
            supports_reasoning_effort: true,
            supports_websockets: false,
            supports_configuration_update: false,
            supports_additional_tools: false,
            supports_prompt_cache_key: true,
            send_session_affinity_headers: None,
            session_affinity_mode: None,
            supports_long_cache_retention: true,
            default_cache_retention: None,
            models: Vec::new(),
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
        }
    }
}

impl ResponsesConfig {
    fn use_additional_tools(&self) -> bool {
        // Incremental tool declarations require a developer item in input.
        self.supports_additional_tools && self.supports_developer_role
    }
}

pub fn to_wire(message: &Message) -> Vec<Value> {
    to_wire_inner(message, None, true)
}

pub fn to_wire_with_replay(message: &Message, provider: &str, model: &str) -> Vec<Value> {
    to_wire_inner(message, Some((provider, model)), true)
}

fn to_wire_inner(
    message: &Message,
    replay_target: Option<(&str, &str)>,
    supports_developer_role: bool,
) -> Vec<Value> {
    match message {
        Message::Tool {
            content,
            tool_call_id,
            images,
            ..
        } => {
            let mut item = json!({ "type": "function_call_output", "call_id": tool_call_id });
            item["output"] = input_content(content, images, true);
            vec![item]
        }
        Message::Assistant { blocks, replay } => {
            let block_call_ids: HashSet<&str> = blocks
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::ToolCall { id, .. } => Some(id.as_str()),
                    _ => None,
                })
                .collect();

            let matched_replay = replay_target.and_then(|(provider, model)| {
                replay
                    .as_ref()
                    .filter(|r| r.matches(PROTOCOL_RESPONSES, provider, model))
            });

            if let Some(output_items) = matched_replay
                .and_then(|r| r.response.get("outputItems"))
                .and_then(Value::as_array)
                && !output_items.is_empty()
            {
                let mut items = Vec::with_capacity(output_items.len());
                for item in output_items {
                    match item.get("type").and_then(Value::as_str) {
                        Some("reasoning") if has_replayable_reasoning(item) => {
                            items.push(item.clone());
                        }
                        Some("message")
                            if !blocks.is_empty()
                                || message_text_parts(item).any(|s| !s.is_empty()) =>
                        {
                            items.push(item.clone());
                        }
                        Some("function_call")
                            if item
                                .get("call_id")
                                .and_then(Value::as_str)
                                .is_some_and(|cid| block_call_ids.contains(cid)) =>
                        {
                            let mut call = item.clone();
                            call["status"] = json!("completed");
                            items.push(call);
                        }
                        _ => {}
                    }
                }
                if !items.is_empty() {
                    return items;
                }
            }

            let mut items = Vec::with_capacity(blocks.len());
            for block in blocks {
                match block {
                    ContentBlock::Reasoning { .. } => {}
                    ContentBlock::Text { text } => {
                        if !text.is_empty() {
                            items.push(assistant_text_item(text));
                        }
                    }
                    ContentBlock::ToolCall {
                        id,
                        name,
                        arguments,
                    } => {
                        items.push(json!({
                            "type": "function_call",
                            "status": "completed",
                            "call_id": id,
                            "name": name,
                            "arguments": arguments,
                        }));
                    }
                }
            }

            items
        }
        Message::User { content, images } => {
            let mut item = json!({ "type": "message", "role": "user" });
            item["content"] = input_content(content, images, false);
            vec![item]
        }
        Message::Context {
            format,
            source,
            content,
            images,
        } => {
            let mut item = json!({ "type": "message", "role": "user" });
            item["content"] = input_content(&format.render(source, content), images, false);
            vec![item]
        }
        Message::Developer { content } if !supports_developer_role => vec![json!({
            "type": "message",
            "role": "user",
            "content": Message::tagged_instruction(content),
        })],
        Message::System { content } | Message::Developer { content } => vec![json!({
            "type": "message",
            "role": "developer",
            "content": content,
        })],
    }
}

fn non_empty_str<'a>(val: &'a Value, key: &str) -> Option<&'a str> {
    val.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

fn assistant_text_item(text: &str) -> Value {
    json!({
        "type": "message",
        "role": "assistant",
        "status": "completed",
        "content": [{
            "type": "output_text",
            "text": text,
            "annotations": [],
        }],
    })
}

fn input_content(text: &str, images: &[ImageAttachment], tool_result: bool) -> Value {
    if images.is_empty() {
        return json!(text);
    }
    let mut parts = Vec::with_capacity(images.len() + 1);
    if tool_result || !text.is_empty() {
        parts.push(json!({"type": "input_text", "text": text}));
    }
    parts.extend(images.iter().map(|img| {
        Value::from_iter([
            ("type", "input_image".into()),
            ("image_url", Value::String(img.data_url())),
        ])
    }));
    Value::Array(parts)
}

fn has_encrypted_reasoning(item: &Value) -> bool {
    item.get("type").and_then(Value::as_str) == Some("reasoning")
        && non_empty_str(item, "encrypted_content").is_some()
}

fn has_plaintext_reasoning(item: &Value) -> bool {
    item.get("type").and_then(Value::as_str) == Some("reasoning")
        && (!join_item_texts(item, "summary").trim().is_empty()
            || !join_item_texts(item, "content").trim().is_empty())
}

fn has_replayable_reasoning(item: &Value) -> bool {
    has_encrypted_reasoning(item) || has_plaintext_reasoning(item)
}

fn clamp_message_id(id: &str) -> String {
    if id.len() <= 64 {
        return id.to_string();
    }
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in id.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("msg_{hash:016x}")
}

fn normalize_reasoning_item(
    item: &Value,
    fallback_text: &str,
    prefer_content: bool,
) -> Option<Value> {
    if item.get("type").and_then(Value::as_str) != Some("reasoning") {
        return None;
    }
    let mut obj = serde_json::Map::new();
    obj.insert("type".to_string(), json!("reasoning"));
    if let Some(id) = non_empty_str(item, "id") {
        obj.insert("id".to_string(), json!(id));
    }
    let summary = item
        .get("summary")
        .filter(|v| v.is_array())
        .cloned()
        .unwrap_or_else(|| json!([]));
    obj.insert("summary".to_string(), summary);
    if let Some(content) = item.get("content").filter(|v| v.is_array()) {
        obj.insert("content".to_string(), content.clone());
    }
    if let Some(enc) = non_empty_str(item, "encrypted_content") {
        obj.insert("encrypted_content".to_string(), json!(enc));
    }
    let mut normalized = Value::Object(obj);
    if !has_replayable_reasoning(&normalized)
        && !fallback_text.trim().is_empty()
        && let Some(map) = normalized.as_object_mut()
    {
        if prefer_content {
            map.insert(
                "content".to_string(),
                json!([{ "type": "reasoning_text", "text": fallback_text }]),
            );
        } else {
            map.insert(
                "summary".to_string(),
                json!([{ "type": "summary_text", "text": fallback_text }]),
            );
        }
    }
    Some(normalized)
}

fn message_text_parts(item: &Value) -> impl Iterator<Item = &str> {
    item.get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|part| match part.get("type")?.as_str()? {
            "output_text" => part.get("text")?.as_str(),
            "refusal" => part.get("refusal")?.as_str(),
            _ => None,
        })
}

fn normalize_message_item(item: &Value, fallback_text: &str) -> Option<Value> {
    let role = non_empty_str(item, "role").unwrap_or("assistant");
    let status = non_empty_str(item, "status").unwrap_or("completed");

    let mut parts = Vec::new();
    if let Some(content_arr) = item.get("content").and_then(Value::as_array) {
        for part in content_arr {
            match part.get("type").and_then(Value::as_str) {
                Some("output_text") => {
                    let text = part.get("text").and_then(Value::as_str).unwrap_or("");
                    let annotations = part
                        .get("annotations")
                        .filter(|v| v.is_array())
                        .cloned()
                        .unwrap_or_else(|| json!([]));
                    parts.push(json!({
                        "type": "output_text",
                        "text": text,
                        "annotations": annotations,
                    }));
                }
                Some("refusal") => {
                    let refusal = part.get("refusal").and_then(Value::as_str).unwrap_or("");
                    parts.push(json!({
                        "type": "refusal",
                        "refusal": refusal,
                    }));
                }
                _ => {}
            }
        }
    }
    if parts.is_empty() && !fallback_text.is_empty() {
        parts.push(json!({
            "type": "output_text",
            "text": fallback_text,
            "annotations": [],
        }));
    }
    if parts.is_empty() {
        return None;
    }

    let mut obj = serde_json::Map::new();
    obj.insert("type".to_string(), json!("message"));
    obj.insert("role".to_string(), json!(role));
    obj.insert("status".to_string(), json!(status));
    if let Some(id) = non_empty_str(item, "id") {
        obj.insert("id".to_string(), json!(clamp_message_id(id)));
    }
    if let Some(phase) = non_empty_str(item, "phase") {
        obj.insert("phase".to_string(), json!(phase));
    }
    obj.insert("content".to_string(), Value::Array(parts));
    Some(Value::Object(obj))
}

fn normalize_function_call_item(
    item_id: &str,
    call_id: &str,
    name: &str,
    arguments: &str,
) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("type".to_string(), json!("function_call"));
    obj.insert("status".to_string(), json!("completed"));
    if item_id.starts_with("fc_") {
        obj.insert("id".to_string(), json!(item_id));
    }
    obj.insert("call_id".to_string(), json!(call_id));
    obj.insert("name".to_string(), json!(name));
    obj.insert("arguments".to_string(), json!(arguments));
    Value::Object(obj)
}

const UNSUPPORTED_STRICT_SCHEMA_KEYS: &[&str] = &[
    "$ref",
    "$defs",
    "definitions",
    "allOf",
    "oneOf",
    "patternProperties",
    "dependentSchemas",
    "dependencies",
    "unevaluatedProperties",
    "propertyNames",
    "contains",
    "prefixItems",
    "not",
    "if",
    "then",
    "else",
];

fn is_structured_schema(schema: &Value) -> bool {
    let Some(obj) = schema.as_object() else {
        return false;
    };
    let has_structured_type = match obj.get("type") {
        Some(Value::String(t)) => t == "object" || t == "array",
        Some(Value::Array(arr)) => arr
            .iter()
            .any(|v| v.as_str().is_some_and(|t| t == "object" || t == "array")),
        _ => false,
    };
    has_structured_type || obj.contains_key("properties") || obj.contains_key("items")
}

fn schema_allows_null(schema: &Value) -> bool {
    let Some(obj) = schema.as_object() else {
        return false;
    };
    match obj.get("type") {
        Some(Value::String(t)) if t == "null" => return true,
        Some(Value::Array(arr)) if arr.iter().any(|v| v.as_str() == Some("null")) => return true,
        _ => {}
    }
    if obj.get("const").is_some_and(Value::is_null) {
        return true;
    }
    if obj
        .get("enum")
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(Value::is_null))
    {
        return true;
    }
    obj.get("anyOf")
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(schema_allows_null))
}

fn make_json_schema_node_strict(schema: &mut Value) -> bool {
    let Some(obj) = schema.as_object_mut() else {
        return false;
    };
    if UNSUPPORTED_STRICT_SCHEMA_KEYS
        .iter()
        .any(|key| obj.contains_key(*key))
    {
        return false;
    }
    if !obj.contains_key("type") && !obj.contains_key("anyOf") && !obj.contains_key("enum") {
        return false;
    }
    if let Some(any_of) = obj.get_mut("anyOf") {
        let Some(variants) = any_of.as_array_mut() else {
            return false;
        };
        if variants.is_empty() {
            return false;
        }
        for variant in variants.iter_mut() {
            if is_structured_schema(variant) || !make_json_schema_node_strict(variant) {
                return false;
            }
        }
    }
    if let Some(items) = obj.get_mut("items")
        && (items.is_array() || !make_json_schema_node_strict(items))
    {
        return false;
    }

    let is_object_schema = obj.get("type").and_then(Value::as_str) == Some("object");
    if obj.contains_key("properties") && !is_object_schema {
        return false;
    }
    if !is_object_schema {
        return true;
    }
    if let Some(add_props) = obj.get("additionalProperties")
        && *add_props != Value::Bool(false)
    {
        return false;
    }

    let Some(required_set): Option<HashSet<String>> = (match obj.get("required") {
        None => Some(HashSet::new()),
        Some(Value::Array(arr)) => arr
            .iter()
            .map(|v| v.as_str().map(ToString::to_string))
            .collect(),
        Some(_) => None,
    }) else {
        return false;
    };

    if !obj.contains_key("properties") {
        obj.insert("properties".to_string(), json!({}));
    }
    let Some(props_obj) = obj.get_mut("properties").and_then(Value::as_object_mut) else {
        return false;
    };
    for req_key in &required_set {
        if !props_obj.contains_key(req_key) {
            return false;
        }
    }

    let mut all_prop_names = Vec::with_capacity(props_obj.len());
    for (key, prop) in props_obj.iter_mut() {
        all_prop_names.push(Value::String(key.clone()));
        if !make_json_schema_node_strict(prop) {
            return false;
        }
        if !required_set.contains(key) && !schema_allows_null(prop) {
            let variants = Value::Array(vec![prop.take(), json!({ "type": "null" })]);
            *prop = Value::from_iter([("anyOf", variants)]);
        }
    }

    obj.insert("required".to_string(), Value::Array(all_prop_names));
    obj.insert("additionalProperties".to_string(), Value::Bool(false));
    true
}

fn make_strict_json_schema(schema: &Value) -> Option<Value> {
    let mut cloned = schema.clone();
    if !make_json_schema_node_strict(&mut cloned) {
        return None;
    }
    if cloned.get("type").and_then(Value::as_str) != Some("object") {
        return None;
    }
    Some(cloned)
}

#[derive(Default)]
struct StrictSchemaCache {
    entries: HashMap<Arc<[u8]>, Option<Value>>,
    insertion_order: VecDeque<Arc<[u8]>>,
}

impl StrictSchemaCache {
    fn convert(&mut self, schema: &Value) -> Option<Value> {
        const CAPACITY: usize = 256;
        let bytes = serde_json::to_vec(schema).expect("JSON schema is serializable");
        if let Some(cached) = self.entries.get(bytes.as_slice()) {
            return cached.clone();
        }
        let strict = make_strict_json_schema(schema);
        if self.entries.len() == CAPACITY
            && let Some(oldest) = self.insertion_order.pop_front()
        {
            self.entries.remove(&oldest);
        }
        let key: Arc<[u8]> = bytes.into();
        self.insertion_order.push_back(Arc::clone(&key));
        self.entries.insert(key, strict.clone());
        strict
    }
}

fn convert_responses_tool(tool: &ToolSchema, strict: Option<Value>) -> Value {
    let mut wire = json!({
        "type": "function",
        "name": tool.name,
        "description": tool.description,
        "strict": strict.is_some(),
    });
    wire["parameters"] = strict.unwrap_or_else(|| tool.parameters.clone());
    wire
}

fn effort_str(effort: ReasoningEffort) -> &'static str {
    match effort {
        ReasoningEffort::Off => "none",
        ReasoningEffort::Low => "low",
        ReasoningEffort::Medium => "medium",
        ReasoningEffort::High => "high",
        ReasoningEffort::XHigh | ReasoningEffort::Max => "xhigh",
    }
}

pub fn build_request_body(
    config: &ResponsesConfig,
    options: &GenerateOptions,
    model: &str,
) -> Value {
    let (mut body, input) =
        build_request_body_with(config, options, model, make_strict_json_schema);
    body["input"] = Value::Array(input.into_values());
    body
}

fn build_request_body_with(
    config: &ResponsesConfig,
    options: &GenerateOptions,
    model: &str,
    mut strict_schema: impl FnMut(&Value) -> Option<Value>,
) -> (Value, WireArray) {
    let instructions = options.joined_system();
    let instruction_role = if config.supports_developer_role {
        "developer"
    } else {
        "system"
    };

    let mut body = json!({ "model": model, "stream": true });
    let mut input = WireArray::default();
    if !instructions.is_empty() {
        if config.use_top_level_instructions {
            body["instructions"] = Value::String(instructions);
        } else {
            let mut item = json!({ "type": "message", "role": instruction_role });
            item["content"] = Value::String(instructions);
            input.push(item);
        }
    }
    let history = options
        .messages
        .iter()
        .enumerate()
        .filter_map(|(index, msg)| {
            let Message::Assistant {
                replay: Some(r), ..
            } = msg.as_ref()
            else {
                return None;
            };
            r.matches(PROTOCOL_RESPONSES, &config.provider, model)
                .then_some((index, &r.response))
        })
        .collect::<Vec<_>>();
    let mut additions = HashMap::<usize, Vec<Value>>::new();
    let mut declared = HashSet::new();
    let mut baseline = None;
    let mut previous = None;
    let end = options.messages.len();
    let mut changes = HashMap::new();
    if config.supports_configuration_update
        && config.supports_reasoning_effort
        && let Some(current) = options.reasoning_effort
    {
        for (pos, effort) in history
            .iter()
            .filter_map(|(i, r)| Some((*i, r["requestEffort"].as_str()?)))
            .filter(|(_, effort)| *effort == "none" || ReasoningEffort::parse(effort).is_some())
            .chain(std::iter::once((end, effort_str(current))))
        {
            if previous.is_some_and(|prev| prev != effort) {
                changes.insert(
                    pos,
                    json!({"type":"configuration_update","reasoning":{"effort":effort}}),
                );
            }
            baseline.get_or_insert(effort);
            previous = Some(effort);
        }
    }
    let tools: Vec<Value> = options
        .tools
        .iter()
        .map(|tool| {
            let strict = if config.supports_strict_mode {
                strict_schema(&tool.parameters)
            } else {
                None
            };
            convert_responses_tool(tool, strict)
        })
        .collect();
    if !tools.is_empty() && config.use_additional_tools() {
        for (pos, names) in history
            .iter()
            .filter_map(|(i, r)| Some((*i, r["requestTools"].as_array()?)))
        {
            let at = if declared.is_empty() { 0 } else { pos };
            for name in names.iter().filter_map(Value::as_str) {
                if !declared.contains(name)
                    && let Some(tool) = tools.iter().find(|tool| tool["name"] == name)
                {
                    declared.insert(name.to_owned());
                    additions.entry(at).or_default().push(tool.clone());
                }
            }
        }
        let at = if declared.is_empty() { 0 } else { end };
        for tool in tools {
            if !declared.contains(tool["name"].as_str().unwrap_or_default()) {
                additions.entry(at).or_default().push(tool);
            }
        }
    } else if !tools.is_empty() {
        body["tools"] = Value::Array(tools);
    }
    for index in 0..=end {
        if let Some(tools) = additions.remove(&index) {
            input.push(json!({"type":"additional_tools", "role":"developer", "tools":tools}));
        }
        if let Some(update) = changes.remove(&index) {
            input.push(update);
        }
        let Some(msg) = options.messages.get(index) else {
            break;
        };
        if !matches!(msg.as_ref(), Message::System { .. }) {
            input.append(
                msg,
                PROTOCOL_RESPONSES,
                &config.provider,
                model,
                options,
                |message| {
                    to_wire_inner(
                        message,
                        Some((&config.provider, model)),
                        config.supports_developer_role,
                    )
                },
            );
        }
    }
    if config.supports_store {
        body["store"] = json!(false);
    }
    let retention =
        resolve_cache_retention(options.cache_retention.or(config.default_cache_retention));
    if config.supports_prompt_cache_key
        && retention != CacheRetention::None
        && let Some(key) = options
            .session_id
            .as_deref()
            .and_then(clamp_openai_prompt_cache_key)
    {
        body["prompt_cache_key"] = Value::String(key);
    }
    if retention == CacheRetention::Long && config.supports_long_cache_retention {
        body["prompt_cache_retention"] = json!("24h");
    }
    if config.supports_max_output_tokens
        && let Some(max_tokens) = options.max_tokens
    {
        body["max_output_tokens"] = json!(max_tokens.max(OPENAI_RESPONSES_MIN_OUTPUT_TOKENS));
    }
    if config.supports_temperature
        && let Some(temp) = options.temperature
    {
        body["temperature"] = json!(temp);
    }
    if config.supports_reasoning_effort
        && let Some(requested_effort) = options.reasoning_effort
    {
        let effort = baseline.unwrap_or_else(|| effort_str(requested_effort));
        if effort == "none" {
            body["reasoning"] = json!({ "effort": effort });
        } else {
            body["reasoning"] = json!({ "effort": effort, "summary": "auto" });
            body["include"] = json!(["reasoning.encrypted_content"]);
        }
    }
    if !options.tools.is_empty()
        && let Some(choice) = &options.tool_choice
    {
        body["tool_choice"] = match choice {
            mizar_llm::ToolChoice::Auto => json!("auto"),
            mizar_llm::ToolChoice::None => json!("none"),
            mizar_llm::ToolChoice::Named(name) => {
                json!({ "type": "function", "name": name })
            }
        };
    }
    (body, input)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum SlotKey {
    OutputIndex(usize),
    ItemId(String),
    FallbackReasoning,
    FallbackText,
}

enum ActiveSlot {
    Reasoning {
        stream_idx: usize,
        output_index: Option<usize>,
        item_id: Option<String>,
        started: bool,
        saw_raw_text: bool,
        pending_summary_break: bool,
        text: String,
    },
    Message {
        stream_idx: usize,
        output_index: Option<usize>,
        item_id: Option<String>,
        phase: Option<String>,
        started: bool,
        text: String,
    },
    FunctionCall {
        stream_idx: usize,
        output_index: Option<usize>,
        item_id: String,
        call_id: String,
        name: String,
        arguments: String,
    },
}

impl ActiveSlot {
    fn item_id(&self) -> Option<&str> {
        match self {
            Self::Reasoning { item_id, .. } | Self::Message { item_id, .. } => item_id.as_deref(),
            Self::FunctionCall { item_id, .. } => (!item_id.is_empty()).then_some(item_id.as_str()),
        }
    }
}

struct RecordedOutputItem {
    output_index: Option<usize>,
    stream_idx: usize,
    item: Value,
}

#[derive(Default)]
struct RecordedOutputItems {
    items: Vec<RecordedOutputItem>,
    by_id: HashMap<String, usize>,
}

impl RecordedOutputItems {
    fn upsert(
        &mut self,
        item_id: Option<&str>,
        output_index: Option<usize>,
        stream_idx: usize,
        item: Value,
    ) {
        let should_keep_existing = |existing: &Value, incoming: &Value| {
            has_encrypted_reasoning(existing) && !has_encrypted_reasoning(incoming)
        };
        if let Some(id) = item_id.filter(|s| !s.is_empty()) {
            match self.by_id.entry(id.to_owned()) {
                Entry::Occupied(pos) => {
                    let existing = &mut self.items[*pos.get()];
                    if !should_keep_existing(&existing.item, &item) {
                        existing.item = item;
                    }
                    existing.output_index = existing.output_index.or(output_index);
                    return;
                }
                Entry::Vacant(pos) => {
                    pos.insert(self.items.len());
                }
            }
        } else if let Some(oi) = output_index {
            let incoming_type = item.get("type").and_then(Value::as_str);
            if let Some(existing) = self.items.iter_mut().find(|entry| {
                entry.output_index == Some(oi)
                    && entry.item.get("type").and_then(Value::as_str) == incoming_type
            }) {
                if !should_keep_existing(&existing.item, &item) {
                    existing.item = item;
                }
                return;
            }
        }
        self.items.push(RecordedOutputItem {
            output_index,
            stream_idx,
            item,
        });
    }
}

fn classify_incomplete_finish(reason: Option<&str>) -> FinishReason {
    match reason.map(str::trim).filter(|s| !s.is_empty()) {
        Some("max_output_tokens") => FinishReason::MaxTokens,
        Some("content_filter") => LlmError::new(
            LlmErrorCode::ContentRefused,
            "response incomplete: content_filter",
        )
        .into(),
        other => LlmError::new(
            LlmErrorCode::Unknown,
            format!(
                "response incomplete: {}",
                other.unwrap_or("unspecified reason")
            ),
        )
        .into(),
    }
}

fn reconcile_arguments(acc: &mut String, final_args: &str) {
    if acc.is_empty() || final_args.starts_with(acc.as_str()) {
        final_args.clone_into(acc);
    } else if serde_json::from_str::<Value>(acc)
        .ok()
        .is_none_or(|v| serde_json::from_str::<Value>(final_args).ok() != Some(v))
    {
        acc.push_str(" [conflicting argument snapshots]");
    }
}

fn validate_function_call(item: &Value, call_id: &str, name: &str) -> Result<(), LlmError> {
    if item
        .get("status")
        .and_then(Value::as_str)
        .is_some_and(|s| s != "completed")
        || call_id.is_empty()
        || name.is_empty()
    {
        return Err(LlmError::transport(
            "responses stream ended with unfinished function_call",
        ));
    }
    Ok(())
}

fn summary_separator(previous: &str, next: &str) -> &'static str {
    if previous.is_empty() || previous.ends_with("\n\n") || next.starts_with("\n\n") {
        return "";
    }
    match (previous.ends_with('\n'), next.starts_with('\n')) {
        (true, true) => "",
        (true, false) | (false, true) => "\n",
        (false, false) => "\n\n",
    }
}

fn join_item_texts(item: &Value, key: &str) -> String {
    let Some(parts) = item.get(key).and_then(Value::as_array) else {
        return String::new();
    };
    let texts = parts.iter().filter_map(|part| part.get("text")?.as_str());
    if key != "summary" {
        return texts.collect::<Vec<_>>().join("\n\n");
    }
    let mut text = String::new();
    for part in texts.filter(|s| !s.is_empty()) {
        text.push_str(summary_separator(&text, part));
        text.push_str(part);
    }
    text
}

fn emit_completed_block(
    index: usize,
    started: bool,
    block: ContentBlock,
    emit: &mut dyn FnMut(StreamChunk) -> bool,
) -> bool {
    if !started
        && !emit(StreamChunk::BlockStart {
            index,
            kind: block.kind(),
        })
    {
        return false;
    }
    emit(StreamChunk::BlockEnd { index, block })
}

/// Original public name retained for SSE callers.
pub type ResponsesSseDecoder = ResponsesDecoder;

pub struct ResponsesDecoder {
    provider: String,
    model: String,
    response_id: Option<String>,
    replay_metadata: Value,
    next_index: usize,
    active_slots: HashMap<SlotKey, ActiveSlot>,
    item_id_to_slot: HashMap<String, SlotKey>,
    completed_items: HashSet<String>,
    completed_output_items: RecordedOutputItems,
    has_tool_calls: bool,
    tool_error: Option<LlmError>,
    saw_terminal_response: bool,
    finish_reason: Option<FinishReason>,
    finished: bool,
}

impl ResponsesDecoder {
    pub fn new(provider: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            model: model.into(),
            response_id: None,
            replay_metadata: json!({}),
            next_index: 0,
            active_slots: HashMap::new(),
            item_id_to_slot: HashMap::new(),
            completed_items: HashSet::new(),
            completed_output_items: RecordedOutputItems::default(),
            has_tool_calls: false,
            tool_error: None,
            saw_terminal_response: false,
            finish_reason: None,
            finished: false,
        }
    }

    fn alloc_index(&mut self) -> usize {
        let idx = self.next_index;
        self.next_index += 1;
        idx
    }

    fn insert_slot(&mut self, key: SlotKey, item_id: Option<&str>, slot: ActiveSlot) {
        if let Some(id) = item_id.filter(|s| !s.is_empty()) {
            self.item_id_to_slot.insert(id.to_string(), key.clone());
        }
        self.active_slots.insert(key, slot);
    }

    fn resolve_or_create_key(
        &self,
        output_index: Option<usize>,
        item_id: Option<&str>,
        fallback: SlotKey,
    ) -> SlotKey {
        self.resolve_slot_key(output_index, item_id, Some(&fallback))
            .or_else(|| output_index.map(SlotKey::OutputIndex))
            .or_else(|| {
                item_id
                    .filter(|s| !s.is_empty())
                    .map(|s| SlotKey::ItemId(s.to_string()))
            })
            .unwrap_or(fallback)
    }

    fn handle_text_delta(
        &mut self,
        event_type: &str,
        output_index: Option<usize>,
        item_id: Option<&str>,
        delta: &str,
        emit: &mut dyn FnMut(StreamChunk) -> bool,
    ) -> bool {
        let is_reasoning = matches!(
            event_type,
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta"
        );
        let fallback = if is_reasoning {
            SlotKey::FallbackReasoning
        } else {
            SlotKey::FallbackText
        };
        let key = self.resolve_or_create_key(output_index, item_id, fallback);
        if !self.active_slots.contains_key(&key) {
            let stream_idx = self.alloc_index();
            let clean_id = item_id.filter(|s| !s.is_empty()).map(ToString::to_string);
            let slot = if is_reasoning {
                ActiveSlot::Reasoning {
                    stream_idx,
                    output_index,
                    item_id: clean_id,
                    started: false,
                    pending_summary_break: false,
                    saw_raw_text: event_type == "response.reasoning_text.delta",
                    text: String::new(),
                }
            } else {
                ActiveSlot::Message {
                    stream_idx,
                    output_index,
                    item_id: clean_id,
                    phase: None,
                    started: false,
                    text: String::new(),
                }
            };
            self.insert_slot(key.clone(), item_id, slot);
        }
        let mut separator = "";
        let (idx, started, text) = match self.active_slots.get_mut(&key) {
            Some(ActiveSlot::Reasoning {
                stream_idx,
                started,
                saw_raw_text,
                pending_summary_break,
                text,
                ..
            }) if is_reasoning => {
                if event_type == "response.reasoning_text.delta" {
                    *saw_raw_text = true;
                    *pending_summary_break = false;
                } else if *pending_summary_break && !delta.trim_matches('\n').is_empty() {
                    separator = summary_separator(text, delta);
                    *pending_summary_break = false;
                }
                (*stream_idx, started, text)
            }
            Some(ActiveSlot::Message {
                stream_idx,
                started,
                text,
                ..
            }) if !is_reasoning => (*stream_idx, started, text),
            _ => return true,
        };
        if !*started {
            *started = true;
            let kind = if is_reasoning {
                ContentBlockKind::Reasoning
            } else {
                ContentBlockKind::Text
            };
            if !emit(StreamChunk::BlockStart { index: idx, kind }) {
                return false;
            }
        }
        let start = text.len();
        text.push_str(separator);
        text.push_str(delta);
        let chunk = if event_type == "response.reasoning_summary_text.delta" {
            StreamChunk::ReasoningSummaryDelta {
                index: idx,
                text: text[start..].to_string(),
            }
        } else if is_reasoning {
            StreamChunk::ReasoningDelta {
                index: idx,
                text: delta.to_string(),
            }
        } else {
            StreamChunk::TextDelta {
                index: idx,
                text: delta.to_string(),
            }
        };
        emit(chunk)
    }

    fn resolve_slot_key(
        &self,
        output_index: Option<usize>,
        item_id: Option<&str>,
        fallback: Option<&SlotKey>,
    ) -> Option<SlotKey> {
        if let Some(oi) = output_index {
            let key = SlotKey::OutputIndex(oi);
            if let Some(slot) = self.active_slots.get(&key) {
                if let Some(id) = item_id.filter(|id| !id.is_empty())
                    && slot.item_id().is_some_and(|active| active != id)
                {
                    return Some(
                        self.item_id_to_slot
                            .get(id)
                            .cloned()
                            .unwrap_or_else(|| SlotKey::ItemId(id.to_string())),
                    );
                }
                return Some(key);
            }
        }
        if let Some(id) = item_id.filter(|s| !s.is_empty()) {
            if let Some(mapped) = self.item_id_to_slot.get(id)
                && self.active_slots.contains_key(mapped)
            {
                return Some(mapped.clone());
            }
            let id_key = SlotKey::ItemId(id.to_string());
            if self.active_slots.contains_key(&id_key) {
                return Some(id_key);
            }
        }
        if let Some(fk) = fallback
            && self.active_slots.contains_key(fk)
        {
            return Some(fk.clone());
        }
        None
    }

    fn remove_slot(
        &mut self,
        output_index: Option<usize>,
        item_id: Option<&str>,
        fallback: Option<&SlotKey>,
        matches_kind: impl FnOnce(&ActiveSlot) -> bool,
    ) -> Option<ActiveSlot> {
        let key = self.resolve_slot_key(output_index, item_id, fallback)?;
        if !matches_kind(self.active_slots.get(&key)?) {
            return None;
        }
        let slot = self.active_slots.remove(&key)?;
        if let Some(id) = item_id.filter(|s| !s.is_empty()) {
            self.item_id_to_slot.remove(id);
        }
        if let Some(slot_id) = slot.item_id() {
            self.item_id_to_slot.remove(slot_id);
        }
        Some(slot)
    }

    fn parse_usage(resp_obj: &Value) -> Option<TokenUsage> {
        let u = resp_obj.get("usage")?;
        let raw_input = u.get("input_tokens").and_then(Value::as_u64);
        let cached = u
            .pointer("/input_tokens_details/cached_tokens")
            .and_then(Value::as_u64);
        let cache_write = u
            .pointer("/input_tokens_details/cache_write_tokens")
            .and_then(Value::as_u64);
        let output = u.get("output_tokens").and_then(Value::as_u64);
        let reasoning = u
            .pointer("/output_tokens_details/reasoning_tokens")
            .and_then(Value::as_u64);
        let total = u.get("total_tokens").and_then(Value::as_u64);
        raw_input
            .or(output)
            .or(cached)
            .or(cache_write)
            .or(reasoning)
            .or(total)?;
        Some(TokenUsage {
            input_tokens: raw_input
                .unwrap_or(0)
                .saturating_sub(cached.unwrap_or(0))
                .saturating_sub(cache_write.unwrap_or(0)),
            output_tokens: output.unwrap_or(0),
            total_tokens: total,
            cache_read_tokens: cached.filter(|&n| n > 0),
            cache_write_tokens: cache_write.filter(|&n| n > 0),
            reasoning_tokens: reasoning,
            ..Default::default()
        })
    }
}

impl SseStreamDecoder for ResponsesDecoder {
    fn on_event(
        &mut self,
        event: SseEvent,
        emit: &mut dyn FnMut(StreamChunk) -> bool,
    ) -> Result<bool, LlmError> {
        if self.saw_terminal_response {
            return Ok(true);
        }
        let data = event.data.trim();
        if data.is_empty() {
            return Ok(false);
        }
        if data == "[DONE]" {
            self.on_eof_without_done()?;
            return Ok(true);
        }

        let payload: Value = mizar_llm_http::parse_stream_frame(data).map_err(|e| {
            classify_non_json_sse_frame(data)
                .unwrap_or_else(|| LlmError::malformed(format!("invalid responses SSE json: {e}")))
        })?;
        self.on_payload(&payload, event.event.as_deref(), emit)
    }

    fn on_eof_without_done(&self) -> Result<(), LlmError> {
        self.require_terminal()
    }

    fn on_finish(&mut self, emit: &mut dyn FnMut(StreamChunk) -> bool) -> Result<(), LlmError> {
        self.finish(emit)
    }
}

impl ResponsesDecoder {
    fn on_payload(
        &mut self,
        payload: &Value,
        event_name: Option<&str>,
        emit: &mut dyn FnMut(StreamChunk) -> bool,
    ) -> Result<bool, LlmError> {
        if payload.get("error").is_some_and(|err| !err.is_null()) {
            return Err(classify_inband_error_value(payload));
        }
        if let Some(model) = payload.pointer("/response/model").and_then(Value::as_str) {
            self.replay_metadata["responseModel"] = json!(model);
        }
        let event_type = payload
            .get("type")
            .and_then(Value::as_str)
            .or(event_name)
            .unwrap_or("");
        let output_index = payload
            .get("output_index")
            .and_then(Value::as_u64)
            .map(|v| v as usize);

        match event_type {
            "response.created" | "response.in_progress" => {
                if let Some(id) = payload.pointer("/response/id").and_then(Value::as_str) {
                    self.response_id = Some(id.to_string());
                }
            }
            "response.output_item.added" => {
                if let Some(item) = payload.get("item") {
                    let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
                    let item_id = non_empty_str(item, "id");
                    let slot_key = self
                        .resolve_slot_key(output_index, item_id, None)
                        .or_else(|| output_index.map(SlotKey::OutputIndex))
                        .or_else(|| item_id.map(|id| SlotKey::ItemId(id.to_string())));

                    match item_type {
                        "reasoning" => {
                            let key = slot_key.unwrap_or(SlotKey::FallbackReasoning);
                            if !self.active_slots.contains_key(&key) {
                                let stream_idx = self.alloc_index();
                                self.insert_slot(
                                    key,
                                    item_id,
                                    ActiveSlot::Reasoning {
                                        stream_idx,
                                        output_index,
                                        item_id: item_id.map(ToString::to_string),
                                        started: false,
                                        pending_summary_break: false,
                                        saw_raw_text: false,
                                        text: String::new(),
                                    },
                                );
                            }
                        }
                        "message" => {
                            let key = slot_key.unwrap_or(SlotKey::FallbackText);
                            if !self.active_slots.contains_key(&key) {
                                let stream_idx = self.alloc_index();
                                let phase = non_empty_str(item, "phase").map(ToString::to_string);
                                self.insert_slot(
                                    key,
                                    item_id,
                                    ActiveSlot::Message {
                                        stream_idx,
                                        output_index,
                                        item_id: item_id.map(ToString::to_string),
                                        phase,
                                        started: false,
                                        text: String::new(),
                                    },
                                );
                            }
                        }
                        "function_call" => {
                            if item_id.is_some_and(|id| self.completed_items.contains(id)) {
                                return Ok(false);
                            }
                            let Some(key) = slot_key else {
                                return Ok(false);
                            };
                            if self.active_slots.contains_key(&key) {
                                return Ok(false);
                            }
                            let stream_idx = self.alloc_index();
                            let str_field = |k: &str| {
                                item.get(k)
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string()
                            };
                            let call_id = str_field("call_id");
                            let name = str_field("name");
                            let args = str_field("arguments");

                            if !emit(StreamChunk::BlockStart {
                                index: stream_idx,
                                kind: ContentBlockKind::ToolCall,
                            }) {
                                return Ok(true);
                            }
                            if (!call_id.is_empty() || !name.is_empty() || !args.is_empty())
                                && !emit(StreamChunk::ToolCallDelta {
                                    index: stream_idx,
                                    id: (!call_id.is_empty()).then_some(call_id.clone()),
                                    name: (!name.is_empty()).then_some(name.clone()),
                                    arguments_delta: args.clone(),
                                })
                            {
                                return Ok(true);
                            }

                            self.insert_slot(
                                key,
                                item_id,
                                ActiveSlot::FunctionCall {
                                    stream_idx,
                                    output_index,
                                    item_id: item_id.unwrap_or("").to_string(),
                                    call_id,
                                    name,
                                    arguments: args,
                                },
                            );
                        }
                        _ => {}
                    }
                }
            }
            "response.reasoning_summary_text.delta"
            | "response.reasoning_text.delta"
            | "response.output_text.delta"
            | "response.refusal.delta" => {
                if let Some(delta) = non_empty_str(payload, "delta")
                    && !self.handle_text_delta(
                        event_type,
                        output_index,
                        payload.get("item_id").and_then(Value::as_str),
                        delta,
                        emit,
                    )
                {
                    return Ok(true);
                }
            }
            "response.reasoning_summary_part.done" => {
                let item_id = payload.get("item_id").and_then(Value::as_str);
                if let Some(key) =
                    self.resolve_slot_key(output_index, item_id, Some(&SlotKey::FallbackReasoning))
                    && let Some(ActiveSlot::Reasoning {
                        pending_summary_break,
                        ..
                    }) = self.active_slots.get_mut(&key)
                {
                    // The last part also emits done. Only a subsequent part needs a separator.
                    *pending_summary_break = true;
                }
            }
            "response.function_call_arguments.delta" => {
                let item_id = payload.get("item_id").and_then(Value::as_str).unwrap_or("");
                if !item_id.is_empty() && self.completed_items.contains(item_id) {
                    return Ok(false);
                }
                if let Some(delta) = non_empty_str(payload, "delta") {
                    let non_empty_id = (!item_id.is_empty()).then_some(item_id);
                    let fallback = non_empty_id.map(|id| SlotKey::ItemId(id.to_string()));
                    let Some(key) = self
                        .resolve_slot_key(output_index, non_empty_id, fallback.as_ref())
                        .or_else(|| output_index.map(SlotKey::OutputIndex))
                        .or(fallback)
                    else {
                        return Ok(false);
                    };
                    if !self.active_slots.contains_key(&key) {
                        let stream_idx = self.alloc_index();
                        if !emit(StreamChunk::BlockStart {
                            index: stream_idx,
                            kind: ContentBlockKind::ToolCall,
                        }) {
                            return Ok(true);
                        }
                        self.insert_slot(
                            key.clone(),
                            non_empty_id,
                            ActiveSlot::FunctionCall {
                                stream_idx,
                                output_index,
                                item_id: item_id.to_string(),
                                call_id: String::new(),
                                name: String::new(),
                                arguments: String::new(),
                            },
                        );
                    }
                    if let Some(ActiveSlot::FunctionCall {
                        stream_idx,
                        arguments,
                        ..
                    }) = self.active_slots.get_mut(&key)
                    {
                        let idx = *stream_idx;
                        arguments.push_str(delta);
                        if !emit(StreamChunk::ToolCallDelta {
                            index: idx,
                            id: None,
                            name: None,
                            arguments_delta: delta.to_string(),
                        }) {
                            return Ok(true);
                        }
                    }
                }
            }
            "response.function_call_arguments.done" => {
                let item_id = payload.get("item_id").and_then(Value::as_str);
                if item_id.is_some_and(|id| self.completed_items.contains(id)) {
                    return Ok(false);
                }
                if let Some(final_args) = payload.get("arguments").and_then(Value::as_str)
                    && let Some(key) = self.resolve_slot_key(output_index, item_id, None)
                    && let Some(ActiveSlot::FunctionCall { arguments, .. }) =
                        self.active_slots.get_mut(&key)
                {
                    reconcile_arguments(arguments, final_args);
                }
            }
            "response.output_item.done" => {
                if let Some(item) = payload.get("item") {
                    let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
                    let item_id = item.get("id").and_then(Value::as_str);

                    match item_type {
                        "reasoning" => {
                            let slot = self.remove_slot(
                                output_index,
                                item_id,
                                Some(&SlotKey::FallbackReasoning),
                                |slot| matches!(slot, ActiveSlot::Reasoning { .. }),
                            );
                            let (stream_idx, slot_output_index, started, saw_raw_text, slot_text) =
                                match slot {
                                    Some(ActiveSlot::Reasoning {
                                        stream_idx,
                                        output_index: slot_oi,
                                        started,
                                        saw_raw_text,
                                        text,
                                        ..
                                    }) => (
                                        stream_idx,
                                        output_index.or(slot_oi),
                                        started,
                                        saw_raw_text,
                                        text,
                                    ),
                                    _ => (
                                        self.alloc_index(),
                                        output_index,
                                        false,
                                        false,
                                        String::new(),
                                    ),
                                };
                            let summary_text = join_item_texts(item, "summary");
                            let content_text = join_item_texts(item, "content");
                            let final_text = if !summary_text.is_empty() {
                                summary_text
                            } else if !content_text.is_empty() {
                                content_text
                            } else {
                                slot_text
                            };
                            if (started || !final_text.is_empty())
                                && !emit_completed_block(
                                    stream_idx,
                                    started,
                                    ContentBlock::Reasoning {
                                        text: final_text.clone(),
                                    },
                                    emit,
                                )
                            {
                                return Ok(true);
                            }
                            if let Some(norm) =
                                normalize_reasoning_item(item, &final_text, saw_raw_text)
                            {
                                self.completed_output_items.upsert(
                                    item_id,
                                    slot_output_index,
                                    stream_idx,
                                    norm,
                                );
                            }
                        }
                        "message" => {
                            let slot = self.remove_slot(
                                output_index,
                                item_id,
                                Some(&SlotKey::FallbackText),
                                |slot| matches!(slot, ActiveSlot::Message { .. }),
                            );
                            let (stream_idx, slot_output_index, started, slot_text, slot_phase) =
                                match slot {
                                    Some(ActiveSlot::Message {
                                        stream_idx,
                                        output_index: slot_oi,
                                        started,
                                        text,
                                        phase,
                                        ..
                                    }) => {
                                        (stream_idx, output_index.or(slot_oi), started, text, phase)
                                    }
                                    _ => (
                                        self.alloc_index(),
                                        output_index,
                                        false,
                                        String::new(),
                                        None,
                                    ),
                                };
                            let item_text: String = message_text_parts(item).collect();
                            let final_text = if !item_text.is_empty() {
                                item_text
                            } else {
                                slot_text
                            };
                            if (started || !final_text.is_empty())
                                && !emit_completed_block(
                                    stream_idx,
                                    started,
                                    ContentBlock::Text {
                                        text: final_text.clone(),
                                    },
                                    emit,
                                )
                            {
                                return Ok(true);
                            }
                            if let Some(mut norm) = normalize_message_item(item, &final_text) {
                                if norm.get("phase").is_none()
                                    && let Some(p) = slot_phase
                                    && let Some(obj) = norm.as_object_mut()
                                {
                                    obj.insert("phase".to_string(), json!(p));
                                }
                                self.completed_output_items.upsert(
                                    item_id,
                                    slot_output_index,
                                    stream_idx,
                                    norm,
                                );
                            }
                        }
                        "function_call" => {
                            let id_str = item_id.unwrap_or("");
                            if !id_str.is_empty()
                                && !self.completed_items.insert(id_str.to_string())
                            {
                                return Ok(false);
                            }
                            let non_empty_id = (!id_str.is_empty()).then_some(id_str);
                            let slot = self.remove_slot(output_index, non_empty_id, None, |slot| {
                                matches!(slot, ActiveSlot::FunctionCall { .. })
                            });
                            let (
                                stream_idx,
                                slot_output_index,
                                had_slot,
                                mut call_id,
                                mut name,
                                mut arguments,
                            ) = match slot {
                                Some(ActiveSlot::FunctionCall {
                                    stream_idx,
                                    output_index: slot_oi,
                                    call_id,
                                    name,
                                    arguments,
                                    ..
                                }) => (
                                    stream_idx,
                                    output_index.or(slot_oi),
                                    true,
                                    call_id,
                                    name,
                                    arguments,
                                ),
                                _ => (
                                    self.alloc_index(),
                                    output_index,
                                    false,
                                    String::new(),
                                    String::new(),
                                    String::new(),
                                ),
                            };
                            if let Some(cid) = non_empty_str(item, "call_id") {
                                call_id = cid.to_string();
                            }
                            if let Some(n) = non_empty_str(item, "name") {
                                name = n.to_string();
                            }
                            if let Some(args) = non_empty_str(item, "arguments") {
                                reconcile_arguments(&mut arguments, args);
                            }
                            if !had_slot
                                && !emit(StreamChunk::BlockStart {
                                    index: stream_idx,
                                    kind: ContentBlockKind::ToolCall,
                                })
                            {
                                return Ok(true);
                            }
                            if let Err(err) = validate_function_call(item, &call_id, &name) {
                                self.tool_error.get_or_insert(err);
                                return Ok(false);
                            }
                            self.has_tool_calls = true;
                            if !emit(StreamChunk::BlockEnd {
                                index: stream_idx,
                                block: ContentBlock::ToolCall {
                                    id: call_id.clone(),
                                    name: name.clone(),
                                    arguments: arguments.clone(),
                                },
                            }) {
                                return Ok(true);
                            }
                            let norm =
                                normalize_function_call_item(id_str, &call_id, &name, &arguments);
                            self.completed_output_items.upsert(
                                non_empty_id,
                                slot_output_index,
                                stream_idx,
                                norm,
                            );
                        }
                        _ => {}
                    }
                }
            }
            "response.completed" | "response.incomplete" => {
                self.saw_terminal_response = true;
                if let Some(resp_obj) = payload.get("response") {
                    if let Some(id) = resp_obj.get("id").and_then(Value::as_str) {
                        self.response_id = Some(id.to_string());
                    }
                    if let Some(output) = resp_obj.get("output").and_then(Value::as_array) {
                        for (idx, item) in output.iter().enumerate() {
                            if has_replayable_reasoning(item)
                                && let Some(norm) = normalize_reasoning_item(item, "", false)
                            {
                                let stream_idx = self.alloc_index();
                                self.completed_output_items.upsert(
                                    item.get("id").and_then(Value::as_str),
                                    Some(idx),
                                    stream_idx,
                                    norm,
                                );
                            }
                        }
                    }
                    if let Some(usage) = Self::parse_usage(resp_obj)
                        && !emit(StreamChunk::Usage { usage })
                    {
                        return Ok(true);
                    }
                    let status = resp_obj.get("status").and_then(Value::as_str);
                    let incomplete_reason = resp_obj
                        .pointer("/incomplete_details/reason")
                        .and_then(Value::as_str);
                    if event_type == "response.incomplete" || status == Some("incomplete") {
                        self.finish_reason = Some(classify_incomplete_finish(incomplete_reason));
                    } else if status == Some("cancelled") {
                        self.finish_reason = Some(FinishReason::Aborted);
                    } else if status == Some("failed") {
                        self.finish_reason = Some(classify_inband_error_value(resp_obj).into());
                    } else if incomplete_reason == Some("max_output_tokens") {
                        self.finish_reason = Some(FinishReason::MaxTokens);
                    }
                } else if event_type == "response.incomplete" {
                    self.finish_reason = Some(classify_incomplete_finish(None));
                }
                return Ok(true);
            }
            "response.failed" | "error" => {
                let response = payload.get("response").unwrap_or(payload);
                if let Some(usage) = Self::parse_usage(response)
                    && !emit(StreamChunk::Usage { usage })
                {
                    return Ok(true);
                }
                return Err(classify_inband_error_value(response));
            }
            _ => {}
        }

        Ok(false)
    }

    fn require_terminal(&self) -> Result<(), LlmError> {
        if self.saw_terminal_response {
            Ok(())
        } else {
            Err(LlmError::transport(
                "responses SSE stream ended before terminal response",
            ))
        }
    }

    fn finish(&mut self, emit: &mut dyn FnMut(StreamChunk) -> bool) -> Result<(), LlmError> {
        self.require_terminal()?;
        if self.finished {
            return Ok(());
        }
        if self.finish_reason != Some(FinishReason::MaxTokens) {
            if let Some(err) = &self.tool_error {
                return Err(err.clone());
            }
            if self
                .active_slots
                .values()
                .any(|slot| matches!(slot, ActiveSlot::FunctionCall { .. }))
            {
                return Err(LlmError::transport(
                    "responses stream ended with unfinished function_call",
                ));
            }
        }
        self.finished = true;

        self.item_id_to_slot.clear();
        for (_, slot) in self.active_slots.drain() {
            match slot {
                ActiveSlot::Message {
                    stream_idx,
                    output_index,
                    item_id,
                    phase,
                    text,
                    ..
                } if !text.is_empty() => {
                    let mut norm = assistant_text_item(&text);
                    if let Some(obj) = norm.as_object_mut() {
                        if let Some(id) = item_id.as_deref().filter(|s| !s.is_empty()) {
                            obj.insert("id".to_string(), json!(clamp_message_id(id)));
                        }
                        if let Some(p) = phase.as_deref().filter(|s| !s.is_empty()) {
                            obj.insert("phase".to_string(), json!(p));
                        }
                    }
                    self.completed_output_items.upsert(
                        item_id.as_deref(),
                        output_index,
                        stream_idx,
                        norm,
                    );
                }
                ActiveSlot::Reasoning {
                    stream_idx,
                    output_index,
                    item_id,
                    saw_raw_text,
                    text,
                    ..
                } if !text.trim().is_empty() => {
                    let mut seed = serde_json::Map::new();
                    seed.insert("type".to_string(), json!("reasoning"));
                    if let Some(id) = item_id.as_deref().filter(|s| !s.is_empty()) {
                        seed.insert("id".to_string(), json!(id));
                    }
                    if let Some(norm) =
                        normalize_reasoning_item(&Value::Object(seed), &text, saw_raw_text)
                    {
                        self.completed_output_items.upsert(
                            item_id.as_deref(),
                            output_index,
                            stream_idx,
                            norm,
                        );
                    }
                }
                _ => {}
            }
        }

        let reason = self
            .finish_reason
            .clone()
            .unwrap_or(if self.has_tool_calls {
                FinishReason::ToolCalls
            } else {
                FinishReason::Stop
            });

        let mut recorded = std::mem::take(&mut self.completed_output_items).items;
        recorded.sort_by_key(|entry| {
            (
                entry.output_index.unwrap_or(entry.stream_idx),
                entry.stream_idx,
            )
        });
        let drop_tool_calls = matches!(reason, FinishReason::MaxTokens);
        let output_items: Vec<Value> = recorded
            .into_iter()
            .filter(
                |entry| match entry.item.get("type").and_then(Value::as_str) {
                    Some("reasoning") => has_replayable_reasoning(&entry.item),
                    Some("function_call") => !drop_tool_calls,
                    Some("message") => true,
                    _ => false,
                },
            )
            .map(|entry| entry.item)
            .collect();

        let mut replay_response = self.replay_metadata.take();
        replay_response["id"] = json!(self.response_id);
        if let Some(obj) = replay_response.as_object_mut()
            && !output_items.is_empty()
        {
            obj.insert("outputItems".to_string(), Value::Array(output_items));
        }
        let replay = ReplayEnvelope {
            protocol: PROTOCOL_RESPONSES.to_string(),
            provider: self.provider.clone(),
            model: self.model.clone(),
            response: replay_response,
            blocks: Vec::new(),
        };
        let _ = emit(StreamChunk::Finish {
            reason,
            replay: Some(replay),
        });
        Ok(())
    }
}

struct ResponsesRequest {
    last_response_id: Option<String>,
    client: reqwest::Client,
    url: String,
    headers: Vec<(String, String)>,
    body: Value,
    input: WireArray,
    cancel: tokio_util::sync::CancellationToken,
    idle_timeout: Duration,
    decoder: ResponsesDecoder,
}

impl ResponsesRequest {
    fn sse(self) -> BoxChunkStream {
        spawn_encoded_sse_stream(
            SseRequest {
                client: self.client,
                url: self.url,
                headers: self.headers,
                body: self.input.finish(self.body, "input"),
                cancel: self.cancel,
                idle_timeout: self.idle_timeout,
            },
            self.decoder,
        )
    }
}

pub struct ResponsesAdapter {
    sockets: Option<Arc<websocket::Pool>>,
    config: ResponsesConfig,
    strict_schemas: Mutex<StrictSchemaCache>,
    models: Arc<ModelCatalog>,
    base_url: String,
    model: String,
    client: reqwest::Client,
}

impl ResponsesAdapter {
    pub fn new(config: ResponsesConfig) -> Self {
        Self::with_client(config, shared_http_client())
    }

    pub fn with_client(mut config: ResponsesConfig, client: reqwest::Client) -> Self {
        let models = Arc::new(ModelCatalog::new(std::mem::take(&mut config.models)));
        Self::with_model_catalog(config, models, client)
    }

    pub fn with_model_catalog(
        mut config: ResponsesConfig,
        models: Arc<ModelCatalog>,
        client: reqwest::Client,
    ) -> Self {
        config.models = Vec::new();
        let base_url = config
            .base_url
            .clone()
            .unwrap_or_else(|| "https://api.openai.com/v1".to_string());
        let model = config.model.clone().unwrap_or_else(|| "gpt-5".to_string());
        Self {
            sockets: config.supports_websockets.then(Arc::default),
            config,
            strict_schemas: Mutex::default(),
            models,
            base_url,
            model,
            client,
        }
    }

    fn resolve_api_key(&self) -> Result<Option<String>, LlmError> {
        resolve_credential(
            &self.config.provider,
            self.config.api_key.as_deref(),
            self.config.api_key_env.as_deref(),
        )
    }

    fn build_headers(
        &self,
        api_key: Option<&str>,
        extra: &[(String, String)],
        session_id: Option<&str>,
    ) -> Vec<(String, String)> {
        let mut headers = Vec::new();
        if let Some(key) = api_key {
            headers.push(("Authorization".to_string(), format!("Bearer {key}")));
        }
        for (k, v) in &self.config.headers {
            headers.push((k.clone(), v.clone()));
        }
        headers.extend(extra.iter().cloned());
        if self.config.send_session_affinity_headers.unwrap_or(true) {
            let mode = self.config.session_affinity_mode.unwrap_or_else(|| {
                detect_session_affinity_mode(&self.config.provider, self.config.base_url.as_deref())
            });
            push_session_affinity_headers(&mut headers, mode, session_id, false);
        }
        headers
    }
}

impl LlmAdapter for ResponsesAdapter {
    fn default_cache_retention(&self) -> Option<CacheRetention> {
        self.config.default_cache_retention
    }

    fn default_model(&self) -> Option<&str> {
        Some(&self.model)
    }

    fn find_model_info(&self, model: &str) -> Option<ModelInfo> {
        self.models.get(model).cloned()
    }

    fn model_supports_images(&self, model: &str) -> Option<bool> {
        self.models.get(model).map(ModelInfo::supports_images)
    }

    fn model_route(&self, model: Option<&str>) -> Option<ModelRouteInfo> {
        Some(self.models.route(
            PROTOCOL_RESPONSES,
            model.or_else(|| self.default_model()),
            self.default_cache_retention(),
        ))
    }

    fn info(&self) -> Option<ProviderInfo> {
        Some(provider_info(
            &self.config.provider,
            self.config.display_name.as_deref(),
            PROTOCOL_RESPONSES,
            &self.models,
        ))
    }

    fn discover_models(&self) -> BoxFuture<'static, Result<Vec<ModelInfo>, LlmError>> {
        self.discover_models_with_headers(&[])
    }

    fn discover_models_with_headers(
        &self,
        extra_headers: &[(String, String)],
    ) -> BoxFuture<'static, Result<Vec<ModelInfo>, LlmError>> {
        let (url, headers) = if self.models.as_slice().is_empty() {
            (
                format!("{}/models", trim_base_url(&self.base_url)),
                self.resolve_api_key()
                    .map(|k| self.build_headers(k.as_deref(), extra_headers, None)),
            )
        } else {
            (String::new(), Ok(Vec::new()))
        };
        discover_models_or_cached(&self.models, &self.client, url, headers)
    }

    fn stream(&self, options: GenerateOptions) -> BoxChunkStream {
        let api_key = match self.resolve_api_key() {
            Ok(k) => k,
            Err(err) => return error_chunk_stream(err),
        };

        let model = options.model.clone().unwrap_or_else(|| self.model.clone());
        let (body, input) = build_request_body_with(&self.config, &options, &model, |schema| {
            self.strict_schemas.lock().unwrap().convert(schema)
        });
        let url = format!("{}/responses", trim_base_url(&self.base_url));
        let headers = self.build_headers(
            api_key.as_deref(),
            &options.headers,
            options.session_id.as_deref(),
        );
        let mut decoder = ResponsesDecoder::new(self.config.provider.clone(), model);
        if self.config.supports_configuration_update && self.config.supports_reasoning_effort {
            decoder.replay_metadata["requestEffort"] =
                json!(options.reasoning_effort.map(effort_str));
        }
        if self.config.use_additional_tools() {
            decoder.replay_metadata["requestTools"] =
                json!(options.tools.iter().map(|t| &t.name).collect::<Vec<_>>());
        }

        let mut request = ResponsesRequest {
            last_response_id: None,
            client: self.client.clone(),
            url,
            headers,
            body,
            input,
            cancel: options.cancel,
            idle_timeout: self.config.idle_timeout,
            decoder,
        };
        if let (Some(pool), Some(id), Some(scope)) =
            (&self.sockets, options.session_id, options.connection_scope)
        {
            request.last_response_id = options
                .messages
                .iter()
                .rev()
                .find_map(|msg| {
                    if let Message::Assistant { replay, .. } = msg.as_ref() {
                        Some(replay.as_ref())
                    } else {
                        None
                    }
                })
                .flatten()
                .filter(|r| {
                    r.matches(
                        PROTOCOL_RESPONSES,
                        &self.config.provider,
                        &request.decoder.model,
                    )
                })
                .and_then(|r| r.response["id"].as_str())
                .map(str::to_owned);
            return pool.stream(id, scope, request);
        }
        request.sse()
    }
}

#[derive(Default, Clone, Copy)]
pub struct ResponsesPlugin;

impl Plugin for ResponsesPlugin {
    type Config = ResponsesConfig;

    fn name(&self) -> Option<&str> {
        Some("llm-responses")
    }

    fn inject(&self) -> Inject {
        Inject::from(["llm"])
    }

    fn apply(
        &self,
        ctx: Context,
        config: Self::Config,
    ) -> BoxFuture<'static, Result<Option<Cleanup>, BoxError>> {
        Box::pin(async move {
            let llm = ctx.llm()?;
            let provider = config.provider.clone();
            ctx.effect("llm-responses.registerAdapter", || {
                Ok::<_, LlmError>(Some(
                    llm.register_adapter(provider, Arc::new(ResponsesAdapter::new(config)))?,
                ))
            })?;
            Ok(None)
        })
    }
}
