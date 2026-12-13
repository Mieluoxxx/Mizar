//! Anthropic Messages 协议适配器。
//!
//! 支持 Anthropic 官方 API（`https://api.anthropic.com`）以及兼容 Messages 协议的网关
//! （如 DeepSeek Anthropic 兼容端点 `https://api.deepseek.com/anthropic`）。
//! 自动处理：
//! - `System` 抽取至顶层 `system` 字段
//! - 连续 `Tool` 结果折叠进 `role: "user"` 的 `tool_result` 内容块
//! - 流式 `message_start` / `content_block_*` / `message_delta` / `message_stop` 状态机
//! - 思考签名（`signature`）与前缀摘要（`prefixDigest`）绑定，跨模型切换安全降级

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use cordis::{BoxError, BoxFuture, Cleanup, Context, Inject, Plugin};
use mizar_llm::sse::Fnv128;
use mizar_llm::{
    BoxChunkStream, CacheRetention, ContentBlock, ContentBlockKind, FinishReason, GenerateOptions,
    ImageAttachment, LlmAdapter, LlmContextExt, LlmError, LlmErrorCode, Message, ModelCatalog,
    ModelInfo, ModelRouteInfo, ProviderInfo, ReasoningEffort, ReplayEnvelope, SseEvent,
    StreamChunk, TokenUsage, classify_inband_error_value, classify_non_json_sse_frame,
    resolve_cache_retention,
};
use mizar_llm_http::{
    DEFAULT_IDLE_TIMEOUT, SseRequest, SseStreamDecoder, WireArray, discover_models_or_cached,
    ensure_v1_root, error_chunk_stream, provider_info, resolve_credential, shared_http_client,
    spawn_encoded_sse_stream,
};
use serde_json::{Value, json};

pub const PROTOCOL_MESSAGES: &str = "anthropic-messages";
pub const DEFAULT_ANTHROPIC_VERSION: &str = "2023-06-01";
pub const DEFAULT_MAX_TOKENS: u32 = 8192;

#[derive(Debug, Clone)]
pub struct MessagesConfig {
    pub provider: String,
    pub display_name: Option<String>,
    pub api_key: Option<String>,
    pub api_key_env: Option<String>,
    pub base_url: String,
    pub model: String,
    pub default_max_tokens: u32,
    pub anthropic_version: String,
    /// 为 `true` 时使用 `Authorization: Bearer <key>`，否则使用原生 `x-api-key`。
    pub use_bearer_auth: bool,
    /// 为 `true` 时发送自适应思考（`thinking.type = "adaptive"` + `output_config.effort`）。
    pub force_adaptive_thinking: bool,
    pub thinking_budget_tokens: Option<u32>,
    pub supports_cache_control_on_tools: bool,
    pub supports_long_cache_retention: bool,
    pub supports_temperature: bool,
    pub supports_reasoning_effort: bool,
    pub default_cache_retention: Option<CacheRetention>,
    pub headers: Vec<(String, String)>,
    pub models: Vec<ModelInfo>,
    pub idle_timeout: Duration,
}

impl Default for MessagesConfig {
    fn default() -> Self {
        Self {
            provider: "anthropic".to_string(),
            display_name: Some("Anthropic".to_string()),
            api_key: None,
            api_key_env: None,
            base_url: "https://api.anthropic.com".to_string(),
            model: "claude-sonnet-4-5".to_string(),
            default_max_tokens: DEFAULT_MAX_TOKENS,
            anthropic_version: DEFAULT_ANTHROPIC_VERSION.to_string(),
            use_bearer_auth: false,
            force_adaptive_thinking: false,
            thinking_budget_tokens: None,
            supports_cache_control_on_tools: true,
            supports_long_cache_retention: true,
            supports_temperature: true,
            supports_reasoning_effort: true,
            default_cache_retention: None,
            headers: Vec::new(),
            models: Vec::new(),
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
        }
    }
}

fn image_block(img: &ImageAttachment) -> Value {
    json!({ "type": "image", "source": { "type": "base64", "media_type": img.media_type, "data": img.data } })
}

fn wire_message(role: &str, blocks: Vec<Value>) -> Value {
    Value::from_iter([("role", role.into()), ("content", Value::Array(blocks))])
}

fn user_blocks(message: &Message) -> Vec<Value> {
    match message {
        Message::User { content, images } => {
            let mut blocks: Vec<_> = images.iter().map(image_block).collect();
            if images.is_empty() || !content.is_empty() {
                blocks.push(json!({"type":"text", "text":content}));
            }
            blocks
        }
        Message::Tool {
            content,
            tool_call_id,
            is_error,
            images,
        } => {
            let text = if content.is_empty() {
                "(no output)"
            } else {
                content.as_str()
            };
            let output = if *is_error || images.is_empty() {
                json!(text)
            } else {
                let mut parts = vec![json!({"type": "text", "text": text})];
                parts.extend(images.iter().map(image_block));
                Value::Array(parts)
            };
            let mut block = json!({
                "type": "tool_result",
                "tool_use_id": tool_call_id,
            });
            block["content"] = output;
            if *is_error {
                block["is_error"] = json!(true);
            }
            vec![block]
        }
        _ => Vec::new(),
    }
}

fn parse_tool_input_json(raw: &str) -> Value {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return json!({});
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(Value::Object(map)) => Value::Object(map),
        _ => json!({}),
    }
}

fn thinking_budget(effort: ReasoningEffort, override_budget: Option<u32>) -> Option<u32> {
    let default = match effort {
        ReasoningEffort::Off => return None,
        ReasoningEffort::Minimal => 1024,
        ReasoningEffort::Low => 2048,
        ReasoningEffort::Medium => 4096,
        ReasoningEffort::High => 8192,
        ReasoningEffort::XHigh | ReasoningEffort::Max => 16384,
    };
    Some(override_budget.map_or(default, |b| b.max(1024)))
}

enum ThinkingReplay<'a> {
    Redacted(&'a str),
    Signed(&'a str),
}

fn thinking_replay(meta: &Value) -> Option<ThinkingReplay<'_>> {
    if meta.get("redacted").and_then(Value::as_bool) == Some(true)
        && let Some(data) = meta.get("data").and_then(Value::as_str)
    {
        return Some(ThinkingReplay::Redacted(data));
    }
    meta.get("signature")?
        .as_str()
        .filter(|sig| !sig.is_empty())
        .map(ThinkingReplay::Signed)
}

struct MessagePrefix<'a> {
    hash: Fnv128,
    written: usize,
    system: &'a str,
    tools: &'a [Value],
}

impl<'a> MessagePrefix<'a> {
    fn new(system: &'a str, tools: &'a [Value]) -> Self {
        let mut hash = Fnv128::default();
        // 旧会话摘要使用 serde_json::Map 排序后的顶层键顺序。
        hash.update(br#"{"messages":["#);
        Self {
            hash,
            written: 0,
            system,
            tools,
        }
    }

    // 仅在追加 assistant 之前或整批结束时调用，此时最后一个 user/tool 合并块也已封口。
    fn digest(&mut self, messages: &WireArray) -> String {
        self.hash.update(&messages.contents()[self.written..]);
        self.written = messages.contents().len();
        let mut full = self.hash;
        full.update(br#"],"system":"#);
        serde_json::to_writer(&mut full, self.system).expect("system string is serializable");
        full.update(br#","tools":"#);
        serde_json::to_writer(&mut full, self.tools).expect("JSON tools are serializable");
        full.update(b"}");
        full.digest()
    }
}

/// 构建 Anthropic Messages 请求体，并返回当前请求的前缀摘要（用于后续签名回放校验）。
pub fn build_request_body(
    config: &MessagesConfig,
    options: &GenerateOptions,
    model: &str,
) -> (Value, String) {
    let (mut body, messages, digest) = request_parts(config, options, model);
    body["messages"] = Value::Array(messages.into_values());
    (body, digest)
}

fn request_parts(
    config: &MessagesConfig,
    options: &GenerateOptions,
    model: &str,
) -> (Value, WireArray, String) {
    let system_text = options.joined_system();

    let mut wire_tools: Vec<Value> = options
        .tools
        .iter()
        .map(|t| {
            json!({
                "name": t.name,
                "description": t.description,
                "input_schema": t.parameters,
            })
        })
        .collect();

    let mut wire_messages = WireArray::default();
    let mut user = WireArray::default();
    let mut error_images = Vec::new();
    let mut prefix = MessagePrefix::new(&system_text, &wire_tools);

    for msg in &options.messages {
        match msg.as_ref() {
            Message::System { .. } => {}
            Message::User { .. } | Message::Tool { .. } => {
                if let Message::Tool {
                    is_error: true,
                    images,
                    ..
                } = msg.as_ref()
                {
                    if options.supports_images != Some(false) {
                        error_images.extend(images.iter().map(image_block));
                    }
                } else if matches!(msg.as_ref(), Message::User { .. }) {
                    for image in error_images.drain(..) {
                        user.push(image);
                    }
                }
                user.append(
                    msg,
                    PROTOCOL_MESSAGES,
                    &config.provider,
                    model,
                    options,
                    user_blocks,
                );
            }
            Message::Assistant { blocks, replay } => {
                if blocks.is_empty()
                    || (blocks
                        .iter()
                        .all(|b| matches!(b, ContentBlock::Reasoning { .. }))
                        && !replay
                            .as_ref()
                            .is_some_and(|r| r.matches(PROTOCOL_MESSAGES, &config.provider, model)))
                {
                    continue;
                }
                for image in error_images.drain(..) {
                    user.push(image);
                }
                if !user.is_empty() {
                    wire_messages.push_blocks("user", &user);
                    user = WireArray::default();
                }
                let replay = replay.as_ref().filter(|r| {
                    let Some(expected) = r.response.get("prefixDigest").and_then(Value::as_str)
                    else {
                        return false;
                    };
                    r.matches(PROTOCOL_MESSAGES, &config.provider, model)
                        && r.blocks.len() == blocks.len()
                        && blocks.iter().zip(&r.blocks).any(|(block, meta)| {
                            matches!(block, ContentBlock::Reasoning { .. })
                                && thinking_replay(meta).is_some()
                        })
                        && prefix.digest(&wire_messages) == expected
                });

                let mut assistant_blocks = Vec::new();
                for (i, block) in blocks.iter().enumerate() {
                    match block {
                        ContentBlock::Reasoning { text } => {
                            match replay.and_then(|r| thinking_replay(&r.blocks[i])) {
                                Some(ThinkingReplay::Redacted(data)) => {
                                    assistant_blocks.push(json!({
                                        "type": "redacted_thinking",
                                        "data": data,
                                    }));
                                }
                                Some(ThinkingReplay::Signed(sig)) => {
                                    assistant_blocks.push(json!({
                                        "type": "thinking",
                                        "thinking": text,
                                        "signature": sig,
                                    }));
                                }
                                None => {}
                            }
                        }
                        ContentBlock::Text { text } => {
                            if !text.is_empty() {
                                assistant_blocks.push(json!({
                                    "type": "text",
                                    "text": text,
                                }));
                            }
                        }
                        ContentBlock::ToolCall {
                            id,
                            name,
                            arguments,
                        } => {
                            let mut tool = json!({
                                "type": "tool_use",
                                "id": id,
                                "name": name,
                            });
                            tool["input"] = parse_tool_input_json(arguments);
                            assistant_blocks.push(tool);
                        }
                    }
                }

                if assistant_blocks.is_empty() {
                    continue;
                }

                wire_messages.push(wire_message("assistant", assistant_blocks));
            }
        }
    }

    for image in error_images {
        user.push(image);
    }
    if !user.is_empty() {
        wire_messages.push_blocks("user", &user);
    }
    let request_prefix_digest = prefix.digest(&wire_messages);

    // 必须在前后摘要算完之后再注入 cache_control，避免缓存策略差异破坏签名 thinking 回放匹配。
    let retention =
        resolve_cache_retention(options.cache_retention.or(config.default_cache_retention));
    let cache_ctrl = (retention != CacheRetention::None).then(|| {
        if retention == CacheRetention::Long && config.supports_long_cache_retention {
            json!({ "type": "ephemeral", "ttl": "1h" })
        } else {
            json!({ "type": "ephemeral" })
        }
    });
    if let Some(ctrl) = &cache_ctrl {
        if config.supports_cache_control_on_tools
            && let Some(last_tool) = wire_tools.last_mut().and_then(Value::as_object_mut)
        {
            last_tool.insert("cache_control".to_string(), ctrl.clone());
        }
        wire_messages.set_user_cache_control(ctrl);
    }

    let mut max_tokens = options.max_tokens.unwrap_or(config.default_max_tokens);
    let adaptive_effort = if config.supports_reasoning_effort && config.force_adaptive_thinking {
        options.reasoning_effort.and_then(|effort| match effort {
            ReasoningEffort::Off => None,
            ReasoningEffort::Minimal | ReasoningEffort::Low => Some("low"),
            ReasoningEffort::Medium => Some("medium"),
            ReasoningEffort::High => Some("high"),
            ReasoningEffort::XHigh | ReasoningEffort::Max => Some("max"),
        })
    } else {
        None
    };

    let thinking_budget_val = if config.supports_reasoning_effort && adaptive_effort.is_none() {
        options
            .reasoning_effort
            .and_then(|e| thinking_budget(e, config.thinking_budget_tokens))
    } else {
        None
    };

    if let Some(budget) = thinking_budget_val
        && max_tokens <= budget
    {
        max_tokens = budget.saturating_add(1024);
    }

    let mut body = json!({
        "model": model,
        "max_tokens": max_tokens,
        "stream": true,
    });

    if !system_text.is_empty() {
        body["system"] = if let Some(ctrl) = cache_ctrl {
            Value::Array(vec![Value::from_iter([
                ("type", "text".into()),
                ("text", Value::String(system_text)),
                ("cache_control", ctrl),
            ])])
        } else {
            Value::String(system_text)
        };
    }
    let forced_named_tool = matches!(options.tool_choice, Some(mizar_llm::ToolChoice::Named(_)));
    if !wire_tools.is_empty()
        && let Some(choice) = &options.tool_choice
    {
        body["tool_choice"] = match choice {
            mizar_llm::ToolChoice::Auto => json!({ "type": "auto" }),
            mizar_llm::ToolChoice::None => json!({ "type": "none" }),
            mizar_llm::ToolChoice::Named(name) => json!({ "type": "tool", "name": name }),
        };
    }
    if !wire_tools.is_empty() {
        body["tools"] = Value::Array(wire_tools);
    }
    // Anthropic API 禁止强制指定单个工具（type: "tool"）与 thinking 同开。
    if !forced_named_tool && let Some(effort_str) = adaptive_effort {
        body["thinking"] = json!({ "type": "adaptive" });
        body["output_config"] = json!({ "effort": effort_str });
    } else if !forced_named_tool && let Some(budget) = thinking_budget_val {
        body["thinking"] = json!({
            "type": "enabled",
            "budget_tokens": budget,
        });
    } else if config.supports_temperature
        && let Some(temp) = options.temperature
    {
        body["temperature"] = json!(temp);
    }

    (body, wire_messages, request_prefix_digest)
}

enum BlockKindState {
    Text {
        text: String,
    },
    Thinking {
        text: String,
        signature: String,
    },
    RedactedThinking {
        data: String,
    },
    ToolUse {
        id: String,
        name: String,
        fallback_input: Value,
        partial_json: String,
    },
}

impl BlockKindState {
    fn to_content_block(&self) -> ContentBlock {
        match self {
            Self::Text { text } => ContentBlock::Text { text: text.clone() },
            Self::Thinking { text, .. } => ContentBlock::Reasoning { text: text.clone() },
            Self::RedactedThinking { .. } => ContentBlock::Reasoning {
                text: String::new(),
            },
            Self::ToolUse {
                id,
                name,
                fallback_input,
                partial_json,
            } => {
                let arguments = if partial_json.is_empty() {
                    fallback_input.to_string()
                } else {
                    partial_json.clone()
                };
                ContentBlock::ToolCall {
                    id: id.clone(),
                    name: name.clone(),
                    arguments,
                }
            }
        }
    }

    fn replay_meta(&self) -> Value {
        match self {
            Self::RedactedThinking { data } => json!({ "redacted": true, "data": data }),
            Self::Thinking { signature, .. } if !signature.is_empty() => {
                json!({ "signature": signature })
            }
            _ => json!({}),
        }
    }
}

struct BlockEntry {
    closed: bool,
    state: BlockKindState,
}

fn parse_block_index(payload: &Value, err_msg: &str) -> Result<usize, LlmError> {
    payload
        .get("index")
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
        .ok_or_else(|| LlmError::malformed(err_msg))
}

/// Anthropic Messages SSE 状态机解码器。
pub struct MessagesSseDecoder {
    provider: String,
    model: String,
    prefix_digest: String,
    response_id: Option<String>,
    response_model: Option<String>,
    blocks: BTreeMap<usize, BlockEntry>,
    usage: Option<TokenUsage>,
    stop_reason: Option<String>,
    stopped: bool,
    finished: bool,
}

impl MessagesSseDecoder {
    pub fn new(
        provider: impl Into<String>,
        model: impl Into<String>,
        prefix_digest: impl Into<String>,
    ) -> Self {
        Self {
            provider: provider.into(),
            model: model.into(),
            prefix_digest: prefix_digest.into(),
            response_id: None,
            response_model: None,
            blocks: BTreeMap::new(),
            usage: None,
            stop_reason: None,
            stopped: false,
            finished: false,
        }
    }

    fn update_usage(&mut self, u: &Value) -> Option<TokenUsage> {
        let count = |key: &str| u.get(key).and_then(Value::as_u64);
        let input = count("input_tokens");
        let output = count("output_tokens");
        let read = count("cache_read_input_tokens");
        let write = count("cache_creation_input_tokens");
        input.or(output).or(read).or(write)?;
        let mut usage = self.usage.unwrap_or_default();
        usage.input_tokens = input.unwrap_or(usage.input_tokens);
        usage.output_tokens = output.unwrap_or(usage.output_tokens);
        usage.cache_read_tokens = read.or(usage.cache_read_tokens).filter(|&n| n > 0);
        usage.cache_write_tokens = write.or(usage.cache_write_tokens).filter(|&n| n > 0);
        usage.total_tokens = Some(usage.grand_total());
        (self.usage.replace(usage) != Some(usage)).then_some(usage)
    }

    fn map_finish_reason(&self) -> FinishReason {
        match self.stop_reason.as_deref() {
            Some("tool_use") => FinishReason::ToolCalls,
            Some("max_tokens") => FinishReason::MaxTokens,
            Some("refusal") => LlmError::new(
                LlmErrorCode::ContentRefused,
                "model refused to answer under content safety review",
            )
            .into(),
            _ => {
                if self
                    .blocks
                    .values()
                    .any(|b| matches!(b.state, BlockKindState::ToolUse { .. }))
                {
                    FinishReason::ToolCalls
                } else {
                    FinishReason::Stop
                }
            }
        }
    }

    fn validate_message_stop(&self) -> Result<(), LlmError> {
        let reason = self.stop_reason.as_deref().ok_or_else(|| {
            LlmError::transport("messages SSE stream ended before message_delta.stop_reason")
        })?;
        if reason == "max_tokens" {
            return Ok(());
        }
        for entry in self.blocks.values() {
            let BlockKindState::ToolUse { id, name, .. } = &entry.state else {
                continue;
            };
            if !entry.closed {
                return Err(LlmError::transport("message_stop with unfinished tool_use"));
            }

            if id.is_empty() || name.is_empty() {
                return Err(LlmError::transport(
                    "messages stream ended before tool id or name",
                ));
            }
        }
        Ok(())
    }
}

impl SseStreamDecoder for MessagesSseDecoder {
    fn on_event(
        &mut self,
        event: SseEvent,
        emit: &mut dyn FnMut(StreamChunk) -> bool,
    ) -> Result<bool, LlmError> {
        if self.stopped {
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
                .unwrap_or_else(|| LlmError::malformed(format!("invalid messages SSE json: {e}")))
        })?;

        let ev_type = payload
            .get("type")
            .and_then(Value::as_str)
            .or(event.event.as_deref())
            .unwrap_or("");

        if ev_type == "error" || payload.get("error").is_some_and(|err| !err.is_null()) {
            return Err(classify_inband_error_value(&payload));
        }
        match ev_type {
            "ping" => {}
            "message_start" => {
                if let Some(msg) = payload.get("message") {
                    if let Some(id) = msg.get("id").and_then(Value::as_str) {
                        self.response_id = Some(id.to_string());
                    }
                    if let Some(m) = msg.get("model").and_then(Value::as_str) {
                        self.response_model = Some(m.to_string());
                    }
                    if let Some(usage) = msg.get("usage").and_then(|u| self.update_usage(u))
                        && !emit(StreamChunk::Usage { usage })
                    {
                        return Ok(true);
                    }
                }
            }
            "content_block_start" => {
                let index = parse_block_index(&payload, "messages SSE missing block index")?;
                if self.blocks.contains_key(&index) {
                    return Ok(false);
                }
                let cb = payload
                    .get("content_block")
                    .ok_or_else(|| LlmError::malformed("messages SSE missing content_block"))?;
                let cb_type = cb.get("type").and_then(Value::as_str).unwrap_or("");
                let str_field = |key: &str| cb.get(key).and_then(Value::as_str).unwrap_or("");

                let (kind, initial_delta, state) = match cb_type {
                    "text" => {
                        let init_text = str_field("text");
                        let delta = (!init_text.is_empty()).then(|| StreamChunk::TextDelta {
                            index,
                            text: init_text.to_string(),
                        });
                        (
                            ContentBlockKind::Text,
                            delta,
                            BlockKindState::Text {
                                text: init_text.to_string(),
                            },
                        )
                    }
                    "thinking" => {
                        let init_think = str_field("thinking");
                        let delta = (!init_think.is_empty()).then(|| StreamChunk::ReasoningDelta {
                            index,
                            text: init_think.to_string(),
                        });
                        (
                            ContentBlockKind::Reasoning,
                            delta,
                            BlockKindState::Thinking {
                                text: init_think.to_string(),
                                signature: str_field("signature").to_string(),
                            },
                        )
                    }
                    "redacted_thinking" => (
                        ContentBlockKind::Reasoning,
                        None,
                        BlockKindState::RedactedThinking {
                            data: str_field("data").to_string(),
                        },
                    ),
                    "tool_use" => {
                        let id = str_field("id").to_string();
                        let name = str_field("name").to_string();
                        let delta = (!id.is_empty() || !name.is_empty()).then(|| {
                            StreamChunk::ToolCallDelta {
                                index,
                                id: (!id.is_empty()).then_some(id.clone()),
                                name: (!name.is_empty()).then_some(name.clone()),
                                arguments_delta: String::new(),
                            }
                        });
                        (
                            ContentBlockKind::ToolCall,
                            delta,
                            BlockKindState::ToolUse {
                                id,
                                name,
                                fallback_input: cb.get("input").cloned().unwrap_or_default(),
                                partial_json: String::new(),
                            },
                        )
                    }
                    _ => return Ok(false),
                };

                if !emit(StreamChunk::BlockStart { index, kind }) {
                    return Ok(true);
                }
                if let Some(chunk) = initial_delta
                    && !emit(chunk)
                {
                    return Ok(true);
                }
                self.blocks.insert(
                    index,
                    BlockEntry {
                        closed: false,
                        state,
                    },
                );
            }
            "content_block_delta" => {
                let index = parse_block_index(&payload, "messages SSE missing delta index")?;
                let delta = payload
                    .get("delta")
                    .ok_or_else(|| LlmError::malformed("messages SSE missing delta"))?;
                let delta_type = delta.get("type").and_then(Value::as_str).unwrap_or("");

                if let Some(entry) = self.blocks.get_mut(&index)
                    && !entry.closed
                {
                    match (delta_type, &mut entry.state) {
                        ("text_delta", BlockKindState::Text { text }) => {
                            if let Some(t) = delta.get("text").and_then(Value::as_str)
                                && !t.is_empty()
                            {
                                text.push_str(t);
                                if !emit(StreamChunk::TextDelta {
                                    index,
                                    text: t.to_string(),
                                }) {
                                    return Ok(true);
                                }
                            }
                        }
                        ("thinking_delta", BlockKindState::Thinking { text, .. }) => {
                            if let Some(t) = delta.get("thinking").and_then(Value::as_str)
                                && !t.is_empty()
                            {
                                text.push_str(t);
                                if !emit(StreamChunk::ReasoningDelta {
                                    index,
                                    text: t.to_string(),
                                }) {
                                    return Ok(true);
                                }
                            }
                        }
                        ("signature_delta", BlockKindState::Thinking { signature, .. }) => {
                            if let Some(s) = delta.get("signature").and_then(Value::as_str) {
                                signature.push_str(s);
                            }
                        }
                        ("input_json_delta", BlockKindState::ToolUse { partial_json, .. }) => {
                            if let Some(pj) = delta.get("partial_json").and_then(Value::as_str)
                                && !pj.is_empty()
                            {
                                partial_json.push_str(pj);
                                if !emit(StreamChunk::ToolCallDelta {
                                    index,
                                    id: None,
                                    name: None,
                                    arguments_delta: pj.to_string(),
                                }) {
                                    return Ok(true);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            "content_block_stop" => {
                let index = parse_block_index(&payload, "messages SSE missing stop index")?;

                if let Some(entry) = self.blocks.get_mut(&index)
                    && !entry.closed
                {
                    // 截断原因要到 message_delta 才能确定，提前交付工具会泄漏残缺参数。
                    if !matches!(entry.state, BlockKindState::ToolUse { .. })
                        && !emit(StreamChunk::BlockEnd {
                            index,
                            block: entry.state.to_content_block(),
                        })
                    {
                        return Ok(true);
                    }
                    entry.closed = true;
                }
            }
            "message_delta" => {
                if self.stop_reason.as_deref() != Some("max_tokens")
                    && let Some(sr) = payload
                        .pointer("/delta/stop_reason")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                {
                    self.stop_reason = Some(sr.to_string());
                }
                if let Some(usage) = payload.get("usage").and_then(|u| self.update_usage(u))
                    && !emit(StreamChunk::Usage { usage })
                {
                    return Ok(true);
                }
            }
            "message_stop" => {
                self.validate_message_stop()?;
                self.stopped = true;
                return Ok(true);
            }
            _ => {}
        }

        Ok(false)
    }

    fn on_eof_without_done(&self) -> Result<(), LlmError> {
        if self.stopped {
            Ok(())
        } else {
            Err(LlmError::transport(
                "messages SSE stream ended before message_stop",
            ))
        }
    }

    fn on_finish(&mut self, emit: &mut dyn FnMut(StreamChunk) -> bool) -> Result<(), LlmError> {
        self.on_eof_without_done()?;
        if self.finished {
            return Ok(());
        }
        self.finished = true;

        let reason = self.map_finish_reason();
        if reason != FinishReason::MaxTokens {
            for (&index, entry) in &self.blocks {
                if entry.closed
                    && matches!(entry.state, BlockKindState::ToolUse { .. })
                    && !emit(StreamChunk::BlockEnd {
                        index,
                        block: entry.state.to_content_block(),
                    })
                {
                    return Ok(());
                }
            }
        }
        let replay_blocks: Vec<Value> = self
            .blocks
            .values()
            .map(|entry| entry.state.replay_meta())
            .collect();

        let replay = ReplayEnvelope {
            protocol: PROTOCOL_MESSAGES.to_string(),
            provider: self.provider.clone(),
            model: self.model.clone(),
            response: json!({
                "id": self.response_id,
                "responseModel": self.response_model,
                "prefixDigest": self.prefix_digest,
            }),
            blocks: replay_blocks,
        };

        let _ = emit(StreamChunk::Finish {
            reason,
            replay: Some(replay),
        });
        Ok(())
    }
}

pub struct MessagesAdapter {
    config: MessagesConfig,
    models: Arc<ModelCatalog>,
    client: reqwest::Client,
}

impl MessagesAdapter {
    pub fn new(config: MessagesConfig) -> Self {
        Self::with_client(config, shared_http_client())
    }

    pub fn with_client(mut config: MessagesConfig, client: reqwest::Client) -> Self {
        let models = Arc::new(ModelCatalog::new(std::mem::take(&mut config.models)));
        Self::with_model_catalog(config, models, client)
    }

    /// 路由内的各模型目标共享同一快照，目录以 `models` 为准。
    pub fn with_model_catalog(
        mut config: MessagesConfig,
        models: Arc<ModelCatalog>,
        client: reqwest::Client,
    ) -> Self {
        config.models = Vec::new();
        Self {
            config,
            models,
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
    ) -> Vec<(String, String)> {
        let mut headers = vec![(
            "anthropic-version".to_string(),
            self.config.anthropic_version.clone(),
        )];
        if let Some(key) = api_key {
            if self.config.use_bearer_auth {
                headers.push(("Authorization".to_string(), format!("Bearer {key}")));
            } else {
                headers.push(("x-api-key".to_string(), key.to_string()));
            }
        }
        headers.extend(self.config.headers.iter().cloned());
        headers.extend(extra.iter().cloned());
        headers
    }
}

impl LlmAdapter for MessagesAdapter {
    fn default_cache_retention(&self) -> Option<CacheRetention> {
        self.config.default_cache_retention
    }

    fn default_model(&self) -> Option<&str> {
        Some(&self.config.model)
    }

    fn find_model_info(&self, model: &str) -> Option<ModelInfo> {
        self.models.get(model).cloned()
    }

    fn model_supports_images(&self, model: &str) -> Option<bool> {
        self.models.get(model).map(ModelInfo::supports_images)
    }

    fn model_route(&self, model: Option<&str>) -> Option<ModelRouteInfo> {
        Some(self.models.route(
            PROTOCOL_MESSAGES,
            model.or_else(|| self.default_model()),
            self.default_cache_retention(),
        ))
    }

    fn info(&self) -> Option<ProviderInfo> {
        Some(provider_info(
            &self.config.provider,
            self.config.display_name.as_deref(),
            PROTOCOL_MESSAGES,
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
                format!(
                    "{}/models?limit=1000",
                    ensure_v1_root(&self.config.base_url)
                ),
                self.resolve_api_key()
                    .map(|k| self.build_headers(k.as_deref(), extra_headers)),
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

        let model = options
            .model
            .clone()
            .unwrap_or_else(|| self.config.model.clone());
        let (body, messages, req_digest) = request_parts(&self.config, &options, &model);
        let body = messages.finish(body, "messages");
        let url = format!("{}/messages", ensure_v1_root(&self.config.base_url));
        let headers = self.build_headers(api_key.as_deref(), &options.headers);
        let decoder = MessagesSseDecoder::new(self.config.provider.clone(), model, req_digest);

        spawn_encoded_sse_stream(
            SseRequest {
                client: self.client.clone(),
                url,
                headers,
                body,
                cancel: options.cancel,
                idle_timeout: self.config.idle_timeout,
            },
            decoder,
        )
    }
}

#[derive(Default, Clone, Copy)]
pub struct MessagesPlugin;

impl Plugin for MessagesPlugin {
    type Config = MessagesConfig;

    fn name(&self) -> Option<&str> {
        Some("llm-messages")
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
            ctx.effect("llm-messages.registerAdapter", || {
                Ok::<_, LlmError>(Some(
                    llm.register_adapter(provider, Arc::new(MessagesAdapter::new(config)))?,
                ))
            })?;
            Ok(None)
        })
    }
}
