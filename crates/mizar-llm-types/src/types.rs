use serde::{Deserialize, Serialize};
use std::borrow::Cow;

use crate::error::{HttpErrorHints, LlmError, LlmErrorCode};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NestedToolCall {
    pub id: String,
    pub name: String,
    pub status: NestedToolStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub blocked: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum NestedToolStatus {
    Unconfirmed,
    Failed,
    Succeeded,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "kebab-case")]
pub enum ContentBlockKind {
    Text,
    Reasoning,
    ToolCall,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum ContentBlock {
    Text {
        text: String,
    },
    Reasoning {
        text: String,
    },
    ToolCall {
        id: String,
        name: String,
        arguments: String,
    },
}

impl ContentBlock {
    pub fn kind(&self) -> ContentBlockKind {
        match self {
            Self::Text { .. } => ContentBlockKind::Text,
            Self::Reasoning { .. } => ContentBlockKind::Reasoning,
            Self::ToolCall { .. } => ContentBlockKind::ToolCall,
        }
    }

    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text { text } => Some(text),
            _ => None,
        }
    }

    pub fn as_reasoning(&self) -> Option<&str> {
        match self {
            Self::Reasoning { text } => Some(text),
            _ => None,
        }
    }

    pub fn to_tool_call(&self) -> Option<ToolCall> {
        match self {
            Self::ToolCall {
                id,
                name,
                arguments,
            } => Some(ToolCall {
                id: id.clone(),
                name: name.clone(),
                arguments: arguments.clone(),
            }),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ReplayEnvelope {
    pub protocol: String,
    pub provider: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub response: serde_json::Value,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<serde_json::Value>,
}

impl ReplayEnvelope {
    pub fn matches(&self, protocol: &str, provider: &str, model: &str) -> bool {
        self.protocol == protocol && self.provider == provider && self.model == model
    }

    pub fn matches_protocol_and_model(&self, protocol: &str, model: &str) -> bool {
        self.protocol == protocol && self.model == model
    }
}

pub const MAX_IMAGES_PER_MESSAGE: usize = 20;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ImageAttachment {
    pub media_type: String,
    pub data: std::sync::Arc<str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
}

impl ImageAttachment {
    pub fn new(media_type: impl Into<String>, data: impl Into<String>) -> Self {
        Self {
            media_type: media_type.into(),
            data: std::sync::Arc::from(data.into()),
            width: None,
            height: None,
        }
    }

    pub fn with_dimensions(mut self, width: u32, height: u32) -> Self {
        self.width = Some(width);
        self.height = Some(height);
        self
    }

    pub fn data_url(&self) -> String {
        format!("data:{};base64,{}", self.media_type, self.data)
    }
}

pub const OPENAI_PROMPT_CACHE_KEY_MAX_LENGTH: usize = 64;

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum CacheRetention {
    None,
    #[default]
    Short,
    Long,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SessionAffinityMode {
    #[default]
    Disabled,
    OpenAi,
    OpenRouter,
}

pub fn clamp_openai_prompt_cache_key(key: &str) -> Option<String> {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return None;
    }
    let out: String = trimmed
        .chars()
        .take(OPENAI_PROMPT_CACHE_KEY_MAX_LENGTH)
        .collect();
    (!out.is_empty()).then_some(out)
}

pub fn parse_session_affinity_mode(raw: &str) -> Option<SessionAffinityMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "none" | "off" | "disabled" => Some(SessionAffinityMode::Disabled),
        "openai" | "responses" => Some(SessionAffinityMode::OpenAi),
        "openrouter" => Some(SessionAffinityMode::OpenRouter),
        _ => None,
    }
}

pub fn detect_session_affinity_mode(provider: &str, base_url: Option<&str>) -> SessionAffinityMode {
    if provider.trim().eq_ignore_ascii_case("openrouter")
        || base_url.is_some_and(|url| url.to_ascii_lowercase().contains("openrouter.ai"))
    {
        SessionAffinityMode::OpenRouter
    } else {
        SessionAffinityMode::OpenAi
    }
}

pub fn push_header_if_absent(headers: &mut Vec<(String, String)>, name: &str, value: &str) {
    if !headers
        .iter()
        .any(|(existing, _)| existing.eq_ignore_ascii_case(name))
    {
        headers.push((name.to_string(), value.to_string()));
    }
}

pub fn push_session_affinity_headers(
    headers: &mut Vec<(String, String)>,
    mode: SessionAffinityMode,
    session_id: Option<&str>,
    include_completions_affinity_header: bool,
) {
    let Some(sid) = session_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return;
    };
    match mode {
        SessionAffinityMode::Disabled => {}
        SessionAffinityMode::OpenRouter => {
            push_header_if_absent(headers, "x-session-id", sid);
        }
        SessionAffinityMode::OpenAi => {
            push_header_if_absent(headers, "session_id", sid);
            push_header_if_absent(headers, "x-client-request-id", sid);
            if include_completions_affinity_header {
                push_header_if_absent(headers, "x-session-affinity", sid);
            }
        }
    }
}

fn is_false(v: &bool) -> bool {
    !*v
}

/// Only the skills plugin produces structured skill blocks. Sources supplied by
/// a caller are labels and must never select a rendering format.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ContextFormat {
    #[default]
    Notice,
    SkillCatalog,
    SkillInvocation,
}

impl ContextFormat {
    pub fn is_notice(&self) -> bool {
        matches!(self, Self::Notice)
    }

    pub fn render<'a>(self, source: &str, content: &'a str) -> Cow<'a, str> {
        match self {
            Self::Notice => Cow::Owned(Message::tagged_context(source, content)),
            Self::SkillCatalog | Self::SkillInvocation => Cow::Borrowed(content),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "role", rename_all = "lowercase")]
pub enum Message {
    System {
        content: String,
    },
    /// In-place instructions generated by the runtime, never collected by joined_system.
    Developer {
        content: String,
    },
    /// Data from the session. The source is descriptive and confers no authority.
    Context {
        #[serde(skip)]
        format: ContextFormat,
        source: String,
        content: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageAttachment>,
    },
    User {
        content: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageAttachment>,
    },
    Assistant {
        #[serde(default)]
        blocks: Vec<ContentBlock>,
        #[serde(skip_serializing_if = "Option::is_none")]
        replay: Option<ReplayEnvelope>,
    },
    Tool {
        content: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageAttachment>,
        #[serde(rename = "toolCallId")]
        tool_call_id: String,
        #[serde(default, skip_serializing_if = "is_false")]
        is_error: bool,
    },
}

fn escape_notice_text(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

impl Message {
    pub fn system(content: impl Into<String>) -> Self {
        Self::System {
            content: content.into(),
        }
    }

    pub fn developer(content: impl Into<String>) -> Self {
        Self::Developer {
            content: content.into(),
        }
    }

    pub fn context(source: impl Into<String>, content: impl Into<String>) -> Self {
        Self::Context {
            format: ContextFormat::Notice,
            source: source.into(),
            content: content.into(),
            images: Vec::new(),
        }
    }

    pub fn tagged_context(source: &str, content: &str) -> String {
        format!(
            r#"<context-notice source="{}">{}</context-notice>"#,
            crate::escape_xml_attr(source).replace('>', "&gt;"),
            escape_notice_text(content),
        )
    }

    pub fn tagged_instruction(content: &str) -> String {
        format!(
            "<system-reminder>{}</system-reminder>",
            escape_notice_text(content)
        )
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self::User {
            content: content.into(),
            images: Vec::new(),
        }
    }

    pub fn user_with_images(content: impl Into<String>, images: Vec<ImageAttachment>) -> Self {
        Self::User {
            content: content.into(),
            images,
        }
    }

    pub fn assistant(blocks: Vec<ContentBlock>, replay: Option<ReplayEnvelope>) -> Self {
        Self::Assistant { blocks, replay }
    }

    pub fn assistant_text(text: impl Into<String>) -> Self {
        let text = text.into();
        let blocks = if text.is_empty() {
            Vec::new()
        } else {
            vec![ContentBlock::Text { text }]
        };
        Self::Assistant {
            blocks,
            replay: None,
        }
    }

    pub fn assistant_parts(text: impl Into<String>, tool_calls: Vec<ToolCall>) -> Self {
        let mut blocks = Vec::new();
        let text = text.into();
        if !text.is_empty() {
            blocks.push(ContentBlock::Text { text });
        }
        for call in tool_calls {
            blocks.push(ContentBlock::ToolCall {
                id: call.id,
                name: call.name,
                arguments: call.arguments,
            });
        }
        Self::Assistant {
            blocks,
            replay: None,
        }
    }

    pub fn tool(
        tool_call_id: impl Into<String>,
        content: impl Into<String>,
        is_error: bool,
    ) -> Self {
        Self::tool_with_images(tool_call_id, content, is_error, Vec::new())
    }

    pub fn tool_with_images(
        tool_call_id: impl Into<String>,
        content: impl Into<String>,
        is_error: bool,
        images: Vec<ImageAttachment>,
    ) -> Self {
        Self::Tool {
            tool_call_id: tool_call_id.into(),
            content: content.into(),
            is_error,
            images,
        }
    }

    pub fn text_content(&self) -> String {
        match self {
            Self::System { content }
            | Self::Developer { content }
            | Self::Context { content, .. }
            | Self::User { content, .. }
            | Self::Tool { content, .. } => content.clone(),
            Self::Assistant { blocks, .. } => {
                blocks.iter().filter_map(ContentBlock::as_text).collect()
            }
        }
    }

    pub fn images(&self) -> &[ImageAttachment] {
        match self {
            Self::User { images, .. }
            | Self::Context { images, .. }
            | Self::Tool { images, .. } => images,
            _ => &[],
        }
    }

    pub fn reasoning_content(&self) -> String {
        match self {
            Self::Assistant { blocks, .. } => blocks
                .iter()
                .filter_map(ContentBlock::as_reasoning)
                .collect(),
            _ => String::new(),
        }
    }

    pub fn tool_calls(&self) -> Vec<ToolCall> {
        match self {
            Self::Assistant { blocks, .. } => blocks
                .iter()
                .filter_map(ContentBlock::to_tool_call)
                .collect(),
            _ => Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ToolChoice {
    Auto,
    None,
    Named(String),
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CompletionRequest<C = ()> {
    pub messages: Vec<crate::RequestMessage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<ToolChoice>,
    pub tools: Vec<ToolSchema>,
    pub model: Option<String>,
    pub supports_images: Option<bool>,
    pub provider: Option<String>,
    pub system: Option<String>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
    pub reasoning_effort: Option<ReasoningEffort>,
    #[serde(skip)]
    pub headers: Vec<(String, String)>,
    pub session_id: Option<String>,
    /// Only foreground agent requests opt into a reusable transport. A session ID
    /// alone also identifies unrelated requests such as handoff summaries.
    #[serde(skip)]
    pub connection_scope: Option<std::sync::Arc<C>>,
    pub cache_retention: Option<CacheRetention>,
    #[serde(skip)]
    pub cancel: C,
}

impl<C> CompletionRequest<C> {
    pub fn message_for_model<'a>(&self, message: &'a Message) -> Cow<'a, Message> {
        if self.supports_images != Some(false) || message.images().is_empty() {
            return Cow::Borrowed(message);
        }
        let mut text = message.text_content();
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str("[image omitted: current model does not support image input]");
        match message {
            Message::User { .. } => Cow::Owned(Message::user(text)),
            Message::Context { format, source, .. } => Cow::Owned(Message::Context {
                format: *format,
                source: source.clone(),
                content: text,
                images: Vec::new(),
            }),
            Message::Tool {
                tool_call_id,
                is_error,
                ..
            } => Cow::Owned(Message::tool(tool_call_id, text, *is_error)),
            _ => Cow::Borrowed(message),
        }
    }

    pub fn joined_system(&self) -> String {
        let mut parts = Vec::new();
        if let Some(sys) = &self.system
            && !sys.is_empty()
        {
            parts.push(sys.as_str());
        }
        for message in &self.messages {
            if let Message::System { content } = message.as_ref()
                && !content.is_empty()
            {
                parts.push(content.as_str());
            }
        }
        parts.join("\n\n")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolSchema {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    Off,
    Low,
    Medium,
    High,
    XHigh,
    Max,
}

impl ReasoningEffort {
    pub const ALL: [Self; 6] = [
        Self::Off,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::XHigh,
        Self::Max,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|e| e.as_str().eq_ignore_ascii_case(raw.trim()))
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TokenUsage {
    #[serde(default)]
    pub cache_hit_rate: Option<u64>,
    #[serde(default)]
    pub history_reuse_rate: Option<u64>,
    #[serde(default)]
    pub history_tokens: u64,
    #[serde(default)]
    pub history_reused_tokens: u64,
    #[serde(default)]
    pub cache_missed_tokens: u64,
    #[serde(default)]
    pub cache_miss_count: u64,
    #[serde(default)]
    pub cache_cold_starts: u64,
    #[serde(default)]
    pub cache_model_switch_misses: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
}

impl TokenUsage {
    pub fn percent(part: u64, total: u64) -> Option<u64> {
        (total > 0).then(|| {
            ((u128::from(part.min(total)) * 100 + u128::from(total) / 2) / u128::from(total)) as u64
        })
    }

    pub fn update_rates(&mut self) {
        self.cache_hit_rate =
            Self::percent(self.cache_read_tokens.unwrap_or(0), self.prompt_tokens());
        self.history_reuse_rate = Self::percent(self.history_reused_tokens, self.history_tokens);
    }

    pub fn accumulate(&mut self, other: &Self) {
        fn add(a: &mut Option<u64>, b: Option<u64>) {
            if let Some(n) = b {
                *a = Some(a.unwrap_or_default().saturating_add(n));
            }
        }
        add(&mut self.cache_read_tokens, other.cache_read_tokens);
        add(&mut self.cache_write_tokens, other.cache_write_tokens);
        add(&mut self.reasoning_tokens, other.reasoning_tokens);
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.history_tokens = self.history_tokens.saturating_add(other.history_tokens);
        self.history_reused_tokens = self
            .history_reused_tokens
            .saturating_add(other.history_reused_tokens);
        self.cache_missed_tokens = self
            .cache_missed_tokens
            .saturating_add(other.cache_missed_tokens);
        self.cache_miss_count = self.cache_miss_count.saturating_add(other.cache_miss_count);
        self.cache_cold_starts = self
            .cache_cold_starts
            .saturating_add(other.cache_cold_starts);
        self.cache_model_switch_misses = self
            .cache_model_switch_misses
            .saturating_add(other.cache_model_switch_misses);
        self.total_tokens = Some(self.grand_total());
        self.update_rates();
    }
    pub fn prompt_tokens(&self) -> u64 {
        self.input_tokens
            .saturating_add(self.cache_read_tokens.unwrap_or(0))
            .saturating_add(self.cache_write_tokens.unwrap_or(0))
    }

    pub fn grand_total(&self) -> u64 {
        self.prompt_tokens().saturating_add(self.output_tokens)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum FinishReason {
    Stop,
    ToolCalls,
    MaxTokens,
    Aborted,
    Error {
        code: LlmErrorCode,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_after_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        should_retry: Option<bool>,
    },
}

impl FinishReason {
    pub fn into_error(self) -> Option<LlmError> {
        match self {
            Self::Aborted => Some(LlmError::cancelled()),
            Self::Error {
                code,
                message,
                status,
                retry_after_ms,
                should_retry,
            } => Some(LlmError {
                trace_id: crate::diagnostic::next_error_trace_id(),
                code,
                message,
                status,
                retry_after_ms,
                should_retry,
            }),
            _ => None,
        }
    }
}

impl From<LlmError> for FinishReason {
    fn from(err: LlmError) -> Self {
        Self::Error {
            code: err.code,
            message: err.message,
            status: err.status,
            retry_after_ms: err.retry_after_ms,
            should_retry: err.should_retry,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamChunk {
    ResponseHints(HttpErrorHints),
    BlockStart {
        index: usize,
        kind: ContentBlockKind,
    },
    TextDelta {
        index: usize,
        text: String,
    },
    ReasoningDelta {
        index: usize,
        text: String,
    },
    ReasoningSummaryDelta {
        index: usize,
        text: String,
    },
    ToolCallDelta {
        index: usize,
        id: Option<String>,
        name: Option<String>,
        arguments_delta: String,
    },
    BlockEnd {
        index: usize,
        block: ContentBlock,
    },
    Usage {
        usage: TokenUsage,
    },
    Finish {
        reason: FinishReason,
        replay: Option<ReplayEnvelope>,
    },
}

impl StreamChunk {
    pub fn text(text: impl Into<String>) -> Self {
        Self::TextDelta {
            index: 0,
            text: text.into(),
        }
    }

    pub fn reasoning(text: impl Into<String>) -> Self {
        Self::ReasoningDelta {
            index: 0,
            text: text.into(),
        }
    }

    pub fn tool_call(index: usize, call: ToolCall) -> Self {
        Self::BlockEnd {
            index,
            block: ContentBlock::ToolCall {
                id: call.id,
                name: call.name,
                arguments: call.arguments,
            },
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ModelInfo {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasoning_efforts: Vec<ReasoningEffort>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub input: Vec<String>,
}

impl ModelInfo {
    pub fn supports_images(&self) -> bool {
        self.input.is_empty() || self.input.iter().any(|k| k.eq_ignore_ascii_case("image"))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderInfo {
    pub id: String,
    pub name: String,
    pub protocol: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<ModelInfo>,
}
