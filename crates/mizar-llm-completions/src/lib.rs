use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use cordis::{BoxError, BoxFuture, Cleanup, Context, Inject, Plugin};
use mizar_llm::{
    BoxChunkStream, CacheRetention, ContentBlock, ContentBlockKind, FinishReason, GenerateOptions,
    ImageAttachment, LlmAdapter, LlmContextExt, LlmError, LlmErrorCode, Message, ModelCatalog,
    ModelInfo, ModelRouteInfo, ProviderInfo, ReasoningEffort, ReplayEnvelope, SessionAffinityMode,
    SseEvent, StreamChunk, TokenUsage, clamp_openai_prompt_cache_key, classify_inband_error_value,
    classify_non_json_sse_frame, detect_session_affinity_mode, push_session_affinity_headers,
    resolve_cache_retention,
};
use mizar_llm_http::{
    DEFAULT_IDLE_TIMEOUT, SseRequest, SseStreamDecoder, WireArray, discover_models_or_cached,
    error_chunk_stream, provider_info, resolve_credential, shared_http_client,
    spawn_encoded_sse_stream, trim_base_url,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const PROTOCOL_COMPLETIONS: &str = "openai-completions";

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ThinkingFormat {
    #[default]
    None,
    DeepSeek,
    OpenAI,
    OpenRouter,
    Qwen,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum MaxTokensField {
    #[default]
    #[serde(alias = "max_tokens")]
    MaxTokens,
    #[serde(alias = "max_completion_tokens")]
    MaxCompletionTokens,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum RuntimeInstructionMode {
    #[default]
    Tagged,
    Developer,
    System,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
pub struct CompletionsCompat {
    pub runtime_instruction_mode: RuntimeInstructionMode,
    pub thinking_format: ThinkingFormat,
    pub max_tokens_field: MaxTokensField,
    pub include_usage: bool,
    pub send_session_affinity_headers: Option<bool>,
    pub session_affinity_mode: Option<SessionAffinityMode>,
    pub supports_long_cache_retention: Option<bool>,
    pub supports_prompt_cache_key: Option<bool>,
}

impl CompletionsCompat {
    pub fn deepseek() -> Self {
        Self {
            thinking_format: ThinkingFormat::DeepSeek,
            max_tokens_field: MaxTokensField::MaxTokens,
            include_usage: true,
            ..Default::default()
        }
    }

    pub fn openai() -> Self {
        Self {
            thinking_format: ThinkingFormat::OpenAI,
            max_tokens_field: MaxTokensField::MaxCompletionTokens,
            include_usage: true,
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone)]
pub struct CompletionsConfig {
    pub provider: String,
    pub display_name: Option<String>,
    pub api_key: Option<String>,
    pub api_key_env: Option<String>,
    pub base_url: String,
    pub model: String,
    pub compat: CompletionsCompat,
    pub headers: Vec<(String, String)>,
    pub default_cache_retention: Option<CacheRetention>,
    pub models: Vec<ModelInfo>,
    pub idle_timeout: Duration,
}

impl Default for CompletionsConfig {
    fn default() -> Self {
        Self {
            provider: "completions".to_string(),
            display_name: Some("OpenAI Completions".to_string()),
            api_key: None,
            api_key_env: None,
            base_url: "https://api.openai.com/v1".to_string(),
            model: "gpt-4o".to_string(),
            compat: CompletionsCompat::openai(),
            headers: Vec::new(),
            default_cache_retention: None,
            models: Vec::new(),
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
        }
    }
}

impl CompletionsConfig {
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            api_key: Some(api_key.into()),
            ..Self::default()
        }
    }
}

pub fn to_wire(message: &Message, provider: &str, model: &str) -> Value {
    to_wire_with_mode(message, provider, model, RuntimeInstructionMode::default())
}

fn user_message(content: &str, images: &[ImageAttachment]) -> Value {
    if images.is_empty() {
        return json!({ "role": "user", "content": content });
    }
    let mut parts = Vec::with_capacity(images.len() + 1);
    if !content.is_empty() {
        parts.push(json!({ "type": "text", "text": content }));
    }
    parts.extend(images.iter().map(image_block));
    user_parts(parts)
}

fn to_wire_with_mode(
    message: &Message,
    provider: &str,
    model: &str,
    mode: RuntimeInstructionMode,
) -> Value {
    match message {
        Message::System { content } => json!({ "role": "system", "content": content }),
        Message::Developer { content } => match mode {
            RuntimeInstructionMode::Tagged => {
                user_message(&Message::tagged_instruction(content), &[])
            }
            RuntimeInstructionMode::Developer => json!({ "role": "developer", "content": content }),
            RuntimeInstructionMode::System => json!({ "role": "system", "content": content }),
        },
        Message::Context {
            format,
            source,
            content,
            images,
        } => user_message(&format.render(source, content), images),
        Message::User { content, images } => user_message(content, images),
        Message::Tool {
            content,
            tool_call_id,
            images,
            ..
        } => {
            let mut tool = json!({ "role": "tool", "tool_call_id": tool_call_id });
            tool["content"] = Value::String(if images.is_empty() {
                content.clone()
            } else {
                format!("{content}\n(see attached image)")
            });
            tool
        }
        Message::Assistant { blocks, replay } => {
            let text = message.text_content();
            let calls: Vec<Value> = blocks
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::ToolCall {
                        id,
                        name,
                        arguments,
                    } => Some(json!({
                        "id": id,
                        "type": "function",
                        "function": {
                            "name": name,
                            "arguments": arguments,
                        }
                    })),
                    _ => None,
                })
                .collect();

            let mut obj = serde_json::Map::new();
            obj.insert("role".to_string(), json!("assistant"));
            if !calls.is_empty() {
                obj.insert(
                    "content".to_string(),
                    if text.is_empty() {
                        Value::Null
                    } else {
                        Value::String(text)
                    },
                );
                obj.insert("tool_calls".to_string(), Value::Array(calls));
            } else {
                obj.insert("content".to_string(), Value::String(text));
            }

            if replay
                .as_ref()
                .is_some_and(|r| r.matches(PROTOCOL_COMPLETIONS, provider, model))
            {
                let reasoning = message.reasoning_content();
                if !reasoning.is_empty() {
                    obj.insert("reasoning_content".to_string(), Value::String(reasoning));
                }
            }

            Value::Object(obj)
        }
    }
}

fn image_block(img: &ImageAttachment) -> Value {
    let mut block = json!({"type": "image_url"});
    block["image_url"]["url"] = Value::String(img.data_url());
    block
}

fn user_parts(parts: Vec<Value>) -> Value {
    Value::from_iter([("role", "user".into()), ("content", Value::Array(parts))])
}

fn effort_str(effort: ReasoningEffort) -> &'static str {
    match effort {
        ReasoningEffort::Off => "none",
        ReasoningEffort::Low => "low",
        ReasoningEffort::Medium => "medium",
        ReasoningEffort::High => "high",
        ReasoningEffort::XHigh => "xhigh",
        ReasoningEffort::Max => "max",
    }
}

pub fn build_request_body(
    config: &CompletionsConfig,
    options: &GenerateOptions,
    model: &str,
) -> Value {
    let (mut body, messages) = request_parts(config, options, model);
    body["messages"] = Value::Array(messages.into_values());
    body
}

fn request_parts(
    config: &CompletionsConfig,
    options: &GenerateOptions,
    model: &str,
) -> (Value, WireArray) {
    let mut messages = WireArray::default();
    if let Some(sys) = &options.system
        && !sys.is_empty()
    {
        messages.push(json!({ "role": "system", "content": sys }));
    }
    for batch in options.messages.chunk_by(|a, b| {
        matches!(
            (a.as_ref(), b.as_ref()),
            (Message::Tool { .. }, Message::Tool { .. })
        )
    }) {
        let mut attachments = Vec::new();
        for msg in batch {
            if let Message::Assistant { blocks, replay } = msg.as_ref()
                && (blocks.is_empty()
                    || (blocks
                        .iter()
                        .all(|b| matches!(b, ContentBlock::Reasoning { .. }))
                        && !replay.as_ref().is_some_and(|r| {
                            r.matches(PROTOCOL_COMPLETIONS, &config.provider, model)
                        })))
            {
                continue;
            }
            messages.append(
                msg,
                PROTOCOL_COMPLETIONS,
                &config.provider,
                model,
                options,
                |message| {
                    vec![to_wire_with_mode(
                        message,
                        &config.provider,
                        model,
                        config.compat.runtime_instruction_mode,
                    )]
                },
            );
            if options.supports_images != Some(false)
                && let Message::Tool { images, .. } = msg.as_ref()
                && !images.is_empty()
            {
                if attachments.is_empty() {
                    attachments.push(
                        json!({"type": "text", "text": "Attached image(s) from tool result(s):"}),
                    );
                }
                attachments.extend(images.iter().map(image_block));
            }
        }
        if !attachments.is_empty() {
            messages.push(user_parts(attachments));
        }
    }

    let mut body = json!({
        "model": model,
        "stream": true,
    });

    let retention =
        resolve_cache_retention(options.cache_retention.or(config.default_cache_retention));
    let supports_long = config.compat.supports_long_cache_retention.unwrap_or(true);
    let allow_cache_key = match config.compat.supports_prompt_cache_key {
        Some(flag) => flag,
        None => {
            config
                .base_url
                .to_ascii_lowercase()
                .contains("api.openai.com")
                || (retention == CacheRetention::Long && supports_long)
        }
    };
    if retention != CacheRetention::None
        && allow_cache_key
        && let Some(key) = options
            .session_id
            .as_deref()
            .and_then(clamp_openai_prompt_cache_key)
    {
        body["prompt_cache_key"] = Value::String(key);
    }
    if retention == CacheRetention::Long && supports_long {
        body["prompt_cache_retention"] = json!("24h");
    }

    if config.compat.include_usage {
        body["stream_options"] = json!({ "include_usage": true });
    }
    if let Some(temp) = options.temperature {
        body["temperature"] = json!(temp);
    }
    if let Some(max_tokens) = options.max_tokens {
        let key = match config.compat.max_tokens_field {
            MaxTokensField::MaxTokens => "max_tokens",
            MaxTokensField::MaxCompletionTokens => "max_completion_tokens",
        };
        body[key] = json!(max_tokens);
    }
    if let Some(effort) = options.reasoning_effort {
        match config.compat.thinking_format {
            ThinkingFormat::None => {}
            ThinkingFormat::DeepSeek => {
                let mode = if effort == ReasoningEffort::Off {
                    "disabled"
                } else {
                    "enabled"
                };
                body["thinking"] = json!({ "type": mode });
            }
            ThinkingFormat::OpenAI => {
                if effort != ReasoningEffort::Off {
                    body["reasoning_effort"] = json!(effort_str(effort));
                }
            }
            ThinkingFormat::OpenRouter => {
                if effort != ReasoningEffort::Off {
                    body["reasoning"] = json!({ "effort": effort_str(effort) });
                }
            }
            ThinkingFormat::Qwen => {
                body["enable_thinking"] = json!(effort != ReasoningEffort::Off);
            }
        }
    }
    if !options.tools.is_empty()
        && let Some(choice) = &options.tool_choice
    {
        body["tool_choice"] = match choice {
            mizar_llm::ToolChoice::Auto => json!("auto"),
            mizar_llm::ToolChoice::None => json!("none"),
            mizar_llm::ToolChoice::Named(name) => {
                json!({ "type": "function", "function": { "name": name } })
            }
        };
    }
    if !options.tools.is_empty() {
        let tools: Vec<Value> = options
            .tools
            .iter()
            .map(|t| json!({ "type": "function", "function": t }))
            .collect();
        body["tools"] = Value::Array(tools);
    }
    (body, messages)
}

#[derive(Debug, Deserialize)]
struct ChatCompletionChunk {
    id: Option<String>,
    model: Option<String>,
    #[serde(default)]
    choices: Vec<ChunkChoice>,
    usage: Option<WireUsage>,
}

#[derive(Debug, Deserialize)]
struct WireUsage {
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
    total_tokens: Option<u64>,
    prompt_tokens_details: Option<WirePromptDetails>,
    completion_tokens_details: Option<WireCompletionDetails>,
    prompt_cache_hit_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct WirePromptDetails {
    cached_tokens: Option<u64>,
    cache_write_tokens: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct WireCompletionDetails {
    reasoning_tokens: Option<u64>,
}

impl WireUsage {
    fn token_usage(&self) -> Option<TokenUsage> {
        let std_cache_read = self
            .prompt_tokens_details
            .as_ref()
            .and_then(|d| d.cached_tokens)
            .or(self.prompt_cache_hit_tokens);
        let std_cache_write = self
            .prompt_tokens_details
            .as_ref()
            .and_then(|d| d.cache_write_tokens);
        let proxy_cache_read = std_cache_read
            .is_none()
            .then_some(self.cache_read_input_tokens)
            .flatten();
        let proxy_cache_write = std_cache_write
            .is_none()
            .then_some(self.cache_creation_input_tokens)
            .flatten();
        let cache_read = std_cache_read.or(proxy_cache_read);
        let cache_write = std_cache_write.or(proxy_cache_write);
        let reasoning = self
            .completion_tokens_details
            .as_ref()
            .and_then(|d| d.reasoning_tokens);
        self.prompt_tokens
            .or(self.completion_tokens)
            .or(self.total_tokens)
            .or(cache_read)
            .or(cache_write)
            .or(reasoning)?;

        let mut included_cache = std_cache_read
            .unwrap_or(0)
            .saturating_add(std_cache_write.unwrap_or(0));
        let proxy_cache = proxy_cache_read
            .unwrap_or(0)
            .saturating_add(proxy_cache_write.unwrap_or(0));
        if proxy_cache > 0
            && let (Some(prompt), Some(completion), Some(total)) = (
                self.prompt_tokens,
                self.completion_tokens,
                self.total_tokens,
            )
            && total == prompt.saturating_add(completion)
        {
            included_cache = included_cache.saturating_add(proxy_cache);
        }

        Some(TokenUsage {
            input_tokens: self
                .prompt_tokens
                .unwrap_or(0)
                .saturating_sub(included_cache),
            output_tokens: self.completion_tokens.unwrap_or(0),
            total_tokens: self.total_tokens,
            cache_read_tokens: cache_read.filter(|&n| n > 0),
            cache_write_tokens: cache_write.filter(|&n| n > 0),
            reasoning_tokens: reasoning,
            ..Default::default()
        })
    }
}

#[derive(Debug, Deserialize)]
struct ChunkChoice {
    delta: Option<ChunkDelta>,
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ChunkDelta {
    content: Option<String>,
    reasoning_content: Option<String>,
    reasoning: Option<String>,
    #[serde(default)]
    tool_calls: Vec<ChunkToolCallPart>,
}

#[derive(Debug, Deserialize)]
struct ChunkToolCallPart {
    index: usize,
    id: Option<String>,
    function: Option<ChunkFunctionDelta>,
}

#[derive(Debug, Default, Deserialize)]
struct ChunkFunctionDelta {
    name: Option<String>,
    arguments: Option<String>,
}

pub struct CompletionsSseDecoder {
    provider: String,
    model: String,
    response_id: Option<String>,
    response_model: Option<String>,
    reasoning_idx: Option<usize>,
    text_idx: Option<usize>,
    tool_map: HashMap<usize, usize>,
    blocks: Vec<ContentBlock>,
    usage: Option<TokenUsage>,
    finish_reason: Option<String>,
    done: bool,
    finished: bool,
}

impl CompletionsSseDecoder {
    pub fn new(provider: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            model: model.into(),
            response_id: None,
            response_model: None,
            reasoning_idx: None,
            text_idx: None,
            tool_map: HashMap::new(),
            blocks: Vec::new(),
            usage: None,
            finish_reason: None,
            done: false,
            finished: false,
        }
    }

    fn alloc_block(
        &mut self,
        kind: ContentBlockKind,
        emit: &mut dyn FnMut(StreamChunk) -> bool,
    ) -> Option<usize> {
        let idx = self.blocks.len();
        let block = match kind {
            ContentBlockKind::Text => ContentBlock::Text {
                text: String::new(),
            },
            ContentBlockKind::Reasoning => ContentBlock::Reasoning {
                text: String::new(),
            },
            ContentBlockKind::ToolCall => ContentBlock::ToolCall {
                id: String::new(),
                name: String::new(),
                arguments: String::new(),
            },
        };
        self.blocks.push(block);
        emit(StreamChunk::BlockStart { index: idx, kind }).then_some(idx)
    }

    fn push_stream_text(
        &mut self,
        is_reasoning: bool,
        text: String,
        emit: &mut dyn FnMut(StreamChunk) -> bool,
    ) -> bool {
        let existing = if is_reasoning {
            self.reasoning_idx
        } else {
            self.text_idx
        };
        let idx = match existing {
            Some(i) => i,
            None => {
                let kind = if is_reasoning {
                    ContentBlockKind::Reasoning
                } else {
                    ContentBlockKind::Text
                };
                let Some(i) = self.alloc_block(kind, emit) else {
                    return false;
                };
                if is_reasoning {
                    self.reasoning_idx = Some(i);
                } else {
                    self.text_idx = Some(i);
                }
                i
            }
        };
        if let ContentBlock::Reasoning { text: buf } | ContentBlock::Text { text: buf } =
            &mut self.blocks[idx]
        {
            buf.push_str(&text);
        }
        let chunk = if is_reasoning {
            StreamChunk::ReasoningDelta { index: idx, text }
        } else {
            StreamChunk::TextDelta { index: idx, text }
        };
        emit(chunk)
    }

    fn map_finish_reason(&self) -> FinishReason {
        match self.finish_reason.as_deref() {
            Some("tool_calls") => FinishReason::ToolCalls,
            Some("length") => FinishReason::MaxTokens,
            Some("content_filter") => LlmError::new(
                LlmErrorCode::ContentRefused,
                "model response blocked by content_filter",
            )
            .into(),
            _ => {
                if self
                    .blocks
                    .iter()
                    .any(|b| b.kind() == ContentBlockKind::ToolCall)
                {
                    FinishReason::ToolCalls
                } else {
                    FinishReason::Stop
                }
            }
        }
    }
}

impl SseStreamDecoder for CompletionsSseDecoder {
    fn on_event(
        &mut self,
        event: SseEvent,
        emit: &mut dyn FnMut(StreamChunk) -> bool,
    ) -> Result<bool, LlmError> {
        if self.done {
            return Ok(true);
        }
        let data = event.data.trim();
        if data.is_empty() {
            return Ok(false);
        }
        if data == "[DONE]" {
            self.on_eof_without_done()?;
            self.done = true;
            return Ok(true);
        }

        let payload: Value = mizar_llm_http::parse_stream_frame(data).map_err(|e| {
            classify_non_json_sse_frame(data).unwrap_or_else(|| {
                LlmError::malformed(format!("invalid completions SSE json: {e}"))
            })
        })?;
        if payload.get("error").is_some_and(|err| !err.is_null())
            || payload.get("type").and_then(Value::as_str) == Some("error")
            || event.event.as_deref() == Some("error")
        {
            return Err(classify_inband_error_value(&payload));
        }
        let chunk: ChatCompletionChunk = serde_json::from_value(payload)
            .map_err(|e| LlmError::malformed(format!("invalid completions SSE chunk: {e}")))?;

        if let Some(id) = chunk.id {
            self.response_id = Some(id);
        }
        if let Some(model) = chunk.model {
            self.response_model = Some(model);
        }

        if let Some(usage) = chunk.usage.and_then(|u| u.token_usage())
            && self.usage != Some(usage)
        {
            self.usage = Some(usage);
            if !emit(StreamChunk::Usage { usage }) {
                return Ok(true);
            }
        }

        let Some(choice) = chunk.choices.into_iter().next() else {
            return Ok(false);
        };
        if self.finish_reason.as_deref() != Some("length")
            && let Some(reason) = choice.finish_reason.filter(|s| !s.trim().is_empty())
        {
            self.finish_reason = Some(reason);
        }
        let Some(delta) = choice.delta else {
            return Ok(false);
        };

        if let Some(reasoning) = delta.reasoning_content.or(delta.reasoning)
            && !reasoning.is_empty()
            && !self.push_stream_text(true, reasoning, emit)
        {
            return Ok(true);
        }

        if let Some(text) = delta.content
            && !text.is_empty()
            && !self.push_stream_text(false, text, emit)
        {
            return Ok(true);
        }

        for part in delta.tool_calls {
            let function = part.function.unwrap_or_default();
            let id = part.id.filter(|s| !s.is_empty());
            let name = function.name.filter(|s| !s.is_empty());
            let args = function.arguments.unwrap_or_default();
            if id.is_none() && name.is_none() && args.is_empty() {
                continue;
            }
            let idx = match self.tool_map.get(&part.index).copied() {
                Some(i) => i,
                None => {
                    let Some(i) = self.alloc_block(ContentBlockKind::ToolCall, emit) else {
                        return Ok(true);
                    };
                    self.tool_map.insert(part.index, i);
                    i
                }
            };
            if let ContentBlock::ToolCall {
                id: tool_id,
                name: tool_name,
                arguments: tool_args,
            } = &mut self.blocks[idx]
            {
                if let Some(id) = &id {
                    tool_id.clone_from(id);
                }
                if let Some(name) = &name {
                    tool_name.push_str(name);
                }
                tool_args.push_str(&args);
            }
            if !emit(StreamChunk::ToolCallDelta {
                index: idx,
                id,
                name,
                arguments_delta: args,
            }) {
                return Ok(true);
            }
        }

        Ok(false)
    }

    fn has_terminal_finish(&self) -> bool {
        self.finish_reason.is_some()
    }

    fn on_eof_without_done(&self) -> Result<(), LlmError> {
        if self.has_terminal_finish() {
            Ok(())
        } else {
            Err(LlmError::transport(
                "completions SSE stream ended before finish_reason",
            ))
        }
    }

    fn on_finish(&mut self, emit: &mut dyn FnMut(StreamChunk) -> bool) -> Result<(), LlmError> {
        if self.finished {
            return Ok(());
        }
        self.on_eof_without_done()?;
        let reason = self.map_finish_reason();
        let drop_tools = matches!(reason, FinishReason::MaxTokens | FinishReason::Error { .. });
        if !drop_tools {
            for block in &self.blocks {
                if let ContentBlock::ToolCall { name, id, .. } = block
                    && (id.is_empty() || name.is_empty())
                {
                    return Err(LlmError::transport(
                        "completions stream ended before tool id or name",
                    ));
                }
            }
        }
        self.finished = true;

        for (index, block) in self.blocks.iter().enumerate() {
            if drop_tools && block.kind() == ContentBlockKind::ToolCall {
                continue;
            }
            if !emit(StreamChunk::BlockEnd {
                index,
                block: block.clone(),
            }) {
                return Ok(());
            }
        }

        let replay = ReplayEnvelope {
            protocol: PROTOCOL_COMPLETIONS.to_string(),
            provider: self.provider.clone(),
            model: self.model.clone(),
            response: json!({
                "id": self.response_id,
                "responseModel": self.response_model,
            }),
            blocks: Vec::new(),
        };
        let _ = emit(StreamChunk::Finish {
            reason,
            replay: Some(replay),
        });
        Ok(())
    }
}

pub struct CompletionsAdapter {
    config: CompletionsConfig,
    models: Arc<ModelCatalog>,
    client: reqwest::Client,
}

impl CompletionsAdapter {
    pub fn new(config: CompletionsConfig) -> Self {
        Self::with_client(config, shared_http_client())
    }

    pub fn with_client(mut config: CompletionsConfig, client: reqwest::Client) -> Self {
        let models = Arc::new(ModelCatalog::new(std::mem::take(&mut config.models)));
        Self::with_model_catalog(config, models, client)
    }

    pub fn with_model_catalog(
        mut config: CompletionsConfig,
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
        session_id: Option<&str>,
    ) -> Vec<(String, String)> {
        let mut headers = Vec::new();
        if let Some(key) = api_key {
            headers.push(("Authorization".to_string(), format!("Bearer {key}")));
        }
        headers.extend(self.config.headers.iter().cloned());
        headers.extend(extra.iter().cloned());
        let mode = self.config.compat.session_affinity_mode.unwrap_or_else(|| {
            detect_session_affinity_mode(&self.config.provider, Some(&self.config.base_url))
        });
        let send_affinity = self
            .config
            .compat
            .send_session_affinity_headers
            .unwrap_or(mode == SessionAffinityMode::OpenRouter);
        if send_affinity {
            push_session_affinity_headers(&mut headers, mode, session_id, true);
        }
        headers
    }
}

impl LlmAdapter for CompletionsAdapter {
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
            PROTOCOL_COMPLETIONS,
            model.or_else(|| self.default_model()),
            self.default_cache_retention(),
        ))
    }

    fn info(&self) -> Option<ProviderInfo> {
        Some(provider_info(
            &self.config.provider,
            self.config.display_name.as_deref(),
            PROTOCOL_COMPLETIONS,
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
                format!("{}/models", trim_base_url(&self.config.base_url)),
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

        let model = options
            .model
            .clone()
            .unwrap_or_else(|| self.config.model.clone());
        let (body, messages) = request_parts(&self.config, &options, &model);
        let body = messages.finish(body, "messages");
        let url = format!("{}/chat/completions", trim_base_url(&self.config.base_url));
        let headers = self.build_headers(
            api_key.as_deref(),
            &options.headers,
            options.session_id.as_deref(),
        );
        let decoder = CompletionsSseDecoder::new(self.config.provider.clone(), model);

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
pub struct CompletionsPlugin;

impl Plugin for CompletionsPlugin {
    type Config = CompletionsConfig;

    fn name(&self) -> Option<&str> {
        Some("llm-completions")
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
            ctx.effect("llm-completions.registerAdapter", || {
                Ok::<_, LlmError>(Some(
                    llm.register_adapter(provider, Arc::new(CompletionsAdapter::new(config)))?,
                ))
            })?;
            Ok(None)
        })
    }
}
