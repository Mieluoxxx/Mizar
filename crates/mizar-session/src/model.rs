use mizar_llm::{
    ContentBlock, ContextFormat, ImageAttachment, Message, NestedToolCall, ReasoningEffort,
    ReplayEnvelope, TokenUsage,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const SESSION_FORMAT_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum EntryVisibility {
    Surface,
    LogOnly,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum TraceSeverity {
    Info,
    Warn,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum SessionTraceEvent {
    TurnStart {
        turn: u64,
        #[serde(default)]
        plugin: bool,
    },
    TurnEnd {
        turn: u64,
        reason: String,
    },
    StepStart {
        turn: u64,
        step: usize,
        #[serde(default)]
        system_prompt_chars: usize,
        #[serde(default)]
        tools_count: usize,
    },
    StepRetry {
        turn: u64,
        step: usize,
        attempt: usize,
        max_attempts: usize,
        delay_ms: u64,
        reason: String,
        reset_draft: bool,
    },
    FirstToken {
        turn: u64,
        step: usize,
    },
    StepEnd {
        turn: u64,
        step: usize,
        outcome: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<TokenUsage>,
    },
    ToolCall {
        turn: u64,
        step: usize,
        call_id: String,
        name: String,
        arguments: String,
    },
    ToolOutcome {
        tool_call_id: String,
        blocked: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
    },
    Anomaly {
        rule_id: String,
        severity: TraceSeverity,
        title: String,
        summary: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        step: Option<usize>,
        #[serde(default)]
        evidence: Value,
    },
    #[serde(alias = "compaction-start")]
    HandoffStart {
        trigger: String,
    },
    #[serde(alias = "compaction-end")]
    HandoffEnd {
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        segment_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        first_kept_seq: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens_before: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens_after: Option<u64>,
    },
    TurnNotice {
        turn: u64,
        severity: TraceSeverity,
        text: String,
    },
}

impl SessionTraceEvent {
    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::TurnStart { .. } => "turn-start",
            Self::TurnEnd { .. } => "turn-end",
            Self::StepStart { .. } => "step-start",
            Self::StepRetry { .. } => "step-retry",
            Self::FirstToken { .. } => "first-token",
            Self::StepEnd { .. } => "step-end",
            Self::ToolCall { .. } => "tool-call",
            Self::ToolOutcome { .. } => "tool-outcome",
            Self::Anomaly { .. } => "anomaly",
            Self::HandoffStart { .. } => "handoff-start",
            Self::HandoffEnd { .. } => "handoff-end",
            Self::TurnNotice { .. } => "turn-notice",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PinnedInput {
    pub seq: u64,
    pub text: String,
    #[serde(default)]
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum HandoffKind {
    #[default]
    Model,
    Manual,
    Emergency,
    Idle,
}

impl HandoffKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Model => "model",
            Self::Manual => "manual",
            Self::Emergency => "emergency",
            Self::Idle => "idle",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SegmentMeta {
    pub id: String,
    #[serde(default)]
    pub kind: HandoffKind,
    pub title: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    pub seq_start: u64,
    pub seq_end: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HandoffDigest {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub modified_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commands_run: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pinned_inputs: Vec<PinnedInput>,
}

impl HandoffDigest {
    pub fn is_empty(&self) -> bool {
        self.modified_files.is_empty()
            && self.commands_run.is_empty()
            && self.pinned_inputs.is_empty()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PrunedToolResult {
    pub target_seq: u64,
    pub replacement: String,
    pub original_chars: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum SessionEvent {
    User {
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageAttachment>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        metadata: Option<Value>,
    },
    ContextNotice {
        #[serde(default, skip_serializing_if = "ContextFormat::is_notice")]
        format: ContextFormat,
        source: String,
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageAttachment>,
    },
    Assistant {
        blocks: Vec<ContentBlock>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replay: Option<ReplayEnvelope>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<TokenUsage>,
    },
    ToolResult {
        tool_call_id: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        nested_calls: Vec<NestedToolCall>,
        name: String,
        content: String,
        is_error: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageAttachment>,
    },
    Handoff {
        meta: SegmentMeta,
        summary: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_step: Option<String>,
        first_kept_seq: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens_before: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens_after: Option<u64>,
        #[serde(default, skip_serializing_if = "HandoffDigest::is_empty")]
        digest: HandoffDigest,
    },
    ToolResultPrune {
        pruned: Vec<PrunedToolResult>,
    },
    BashExecution {
        command: String,
        output: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        #[serde(default)]
        cancelled: bool,
        #[serde(default)]
        exclude_from_context: bool,
    },
    Trace {
        detail: SessionTraceEvent,
    },
    ActiveTools {
        names: Vec<String>,
    },
    Selection {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(
            default,
            alias = "reasoningEffort",
            skip_serializing_if = "Option::is_none"
        )]
        reasoning_effort: Option<ReasoningEffort>,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSelection {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<ReasoningEffort>,
}

impl SessionEvent {
    pub fn user(text: impl Into<String>) -> Self {
        Self::User {
            text: text.into(),
            images: Vec::new(),
            metadata: None,
        }
    }

    pub fn user_with_images(text: impl Into<String>, images: Vec<ImageAttachment>) -> Self {
        Self::User {
            text: text.into(),
            images,
            metadata: None,
        }
    }

    pub fn user_with_metadata(
        text: impl Into<String>,
        images: Vec<ImageAttachment>,
        metadata: Option<Value>,
    ) -> Self {
        Self::User {
            text: text.into(),
            images,
            metadata,
        }
    }

    pub fn context_notice(source: impl Into<String>, text: impl Into<String>) -> Self {
        Self::ContextNotice {
            format: ContextFormat::Notice,
            source: source.into(),
            text: text.into(),
            images: Vec::new(),
        }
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
            usage: None,
        }
    }

    pub fn visibility(&self) -> EntryVisibility {
        match self {
            Self::ActiveTools { .. }
            | Self::Trace { .. }
            | Self::ToolResultPrune { .. }
            | Self::Selection { .. } => EntryVisibility::LogOnly,
            Self::BashExecution {
                exclude_from_context,
                ..
            } => {
                if *exclude_from_context {
                    EntryVisibility::LogOnly
                } else {
                    EntryVisibility::Surface
                }
            }
            Self::User { .. }
            | Self::ContextNotice { .. }
            | Self::Assistant { .. }
            | Self::ToolResult { .. }
            | Self::Handoff { .. } => EntryVisibility::Surface,
        }
    }

    pub fn is_surface(&self) -> bool {
        self.visibility() == EntryVisibility::Surface
    }

    pub fn as_selection(&self) -> Option<SessionSelection> {
        match self {
            Self::Selection {
                provider,
                model,
                reasoning_effort,
            } => Some(SessionSelection {
                provider: provider.clone(),
                model: model.clone(),
                reasoning_effort: *reasoning_effort,
            }),
            _ => None,
        }
    }

    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::User { .. } => "user",
            Self::ContextNotice { .. } => "context-notice",
            Self::Assistant { .. } => "assistant",
            Self::ToolResult { .. } => "tool-result",
            Self::Handoff { .. } => "handoff",
            Self::ToolResultPrune { .. } => "tool-result-prune",
            Self::BashExecution { .. } => "bash-execution",
            Self::Trace { detail } => detail.kind_name(),
            Self::ActiveTools { .. } => "active-tools",
            Self::Selection { .. } => "selection",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SessionEntry {
    pub seq: u64,
    pub event: SessionEvent,
    pub ts: u128,
}

impl SessionEntry {
    pub fn visibility(&self) -> EntryVisibility {
        self.event.visibility()
    }

    pub fn is_surface(&self) -> bool {
        self.event.is_surface()
    }
}

fn default_format_version() -> u32 {
    SESSION_FORMAT_VERSION
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum TitleSource {
    Auto,
    Manual,
}

impl TitleSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Manual => "manual",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "manual" => Some(Self::Manual),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum CwdPatch {
    #[default]
    Keep,
    Set(String),
    Clear,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum TitlePatch {
    #[default]
    Keep,
    Set(String),
    Clear,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TitleSourcePatch {
    #[default]
    Keep,
    Set(TitleSource),
    Clear,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SessionHeader {
    pub id: String,
    #[serde(default = "default_format_version")]
    pub format_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_source: Option<TitleSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegation: Option<crate::delegation::Delegation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_turn_reason: Option<String>,
    pub created_at_ms: u128,
    pub updated_at_ms: u128,
    #[serde(default)]
    pub event_count: u64,
    #[serde(default)]
    pub surface_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed_up_to_seq: Option<u64>,
}

impl SessionHeader {
    pub fn new(id: impl Into<String>, now_ms: u128) -> Self {
        Self {
            id: id.into(),
            format_version: SESSION_FORMAT_VERSION,
            cwd: None,
            title: None,
            title_source: None,
            parent_id: None,
            fork_seq: None,
            owner_session_id: None,
            root_session_id: None,
            delegation: None,
            last_turn_reason: None,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            event_count: 0,
            surface_count: 0,
            sealed_up_to_seq: None,
        }
    }

    /// A new turn invalidates the previous outcome even if the process exits before TurnEnd.
    pub fn observe_turn(&mut self, event: &SessionEvent) -> bool {
        let SessionEvent::Trace { detail } = event else {
            return false;
        };
        match detail {
            SessionTraceEvent::TurnStart { .. } => self.last_turn_reason = None,
            SessionTraceEvent::TurnEnd { reason, .. } => {
                self.last_turn_reason = Some(reason.clone())
            }
            _ => return false,
        }
        true
    }

    pub fn is_subagent(&self) -> bool {
        self.owner_session_id.is_some()
    }
}

#[derive(Debug, Clone, Default)]
pub struct SessionCreateOptions {
    pub id: Option<String>,
    pub cwd: Option<String>,
    pub title: Option<String>,
    pub parent_id: Option<String>,
    pub fork_seq: Option<u64>,
    pub owner_session_id: Option<String>,
    pub root_session_id: Option<String>,
    pub delegation: Option<crate::delegation::Delegation>,
}

#[derive(Debug, Clone, Default)]
pub struct SessionHeaderPatch {
    pub cwd: CwdPatch,
    pub title: TitlePatch,
    pub title_source: TitleSourcePatch,
    pub updated_at_ms: Option<u128>,
    pub sealed_up_to_seq: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryMessage {
    pub seq: u64,
    pub ts: u128,
    #[serde(flatten)]
    pub message: Message,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
}

#[derive(Debug, Clone)]
pub struct HistoryPage {
    pub messages: Vec<HistoryMessage>,
    pub oldest_seq: Option<u64>,
    pub has_more: bool,
}

#[derive(Debug, Clone, Default)]
pub struct SessionListQuery {
    pub cwd: Option<String>,
    pub limit: Option<usize>,
    pub include_subagents: bool,
    pub owner_session_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct LoadedSession {
    pub header: SessionHeader,
    pub entries: Vec<SessionEntry>,
    pub max_persisted_seq: Option<u64>,
    pub skipped_events: usize,
}

fn is_mizar_bin_token(tok: &str) -> bool {
    let trimmed = tok.trim_matches(|c| c == '"' || c == '\'');
    let base = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
    base == "mizar" || base == "mizar.exe"
}

fn strip_mizar_resume_prefix(line: &str) -> &str {
    let bytes = line.as_bytes();
    let next_token = |start: usize| -> Option<(usize, usize, &str)> {
        let mut i = start;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            return None;
        }
        let quote = if bytes[i] == b'"' || bytes[i] == b'\'' {
            let q = bytes[i];
            i += 1;
            Some(q)
        } else {
            None
        };
        let tok_start = if quote.is_some() { i - 1 } else { i };
        while i < bytes.len() {
            if let Some(q) = quote {
                if bytes[i] == q {
                    i += 1;
                    break;
                }
            } else if bytes[i].is_ascii_whitespace() {
                break;
            }
            i += 1;
        }
        Some((tok_start, i, &line[tok_start..i]))
    };

    let Some((_, mut cursor, first_tok)) = next_token(0) else {
        return line;
    };
    if !is_mizar_bin_token(first_tok) {
        return line;
    }

    let mut saw_resume = false;
    while let Some((_, tok_end, tok)) = next_token(cursor) {
        match tok {
            "--resume" | "-r" => {
                saw_resume = true;
                cursor = tok_end;
                if let Some((_, id_end, id_tok)) = next_token(cursor)
                    && !id_tok.starts_with('-')
                {
                    cursor = id_end;
                }
                break;
            }
            t if t.starts_with("--resume=") => {
                saw_resume = true;
                cursor = tok_end;
                break;
            }
            "-C" | "--workspace" | "-t" | "--tools" | "-xt" | "--exclude-tools" | "--theme" => {
                cursor = tok_end;
                if let Some((_, val_end, _)) = next_token(cursor) {
                    cursor = val_end;
                } else {
                    break;
                }
            }
            t if t.starts_with('-') => {
                cursor = tok_end;
            }
            _ => break,
        }
    }

    if saw_resume {
        line[cursor..].trim_start()
    } else {
        line
    }
}

fn is_abs_path_prefix_boundary(prev: char) -> bool {
    prev.is_whitespace()
        || matches!(
            prev,
            '(' | '[' | '{' | '<' | '"' | '\'' | '`' | ',' | '=' | ';'
        )
        || !prev.is_ascii()
}

fn is_path_stop_char(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '"' | '\''
                | '`'
                | ')'
                | ']'
                | '}'
                | '>'
                | ','
                | ';'
                | '，'
                | '。'
                | '；'
                | '：'
                | '、'
                | '（'
                | '）'
                | '【'
                | '】'
                | '《'
                | '》'
                | '“'
                | '”'
                | '‘'
                | '’'
        )
}

fn shorten_path_prefix(
    input: &str,
    body_start: usize,
    sep: char,
    out: &mut String,
) -> Option<usize> {
    let rest = &input[body_start..];
    let rel_end = rest.find(is_path_stop_char).unwrap_or(rest.len());
    let segs: Vec<&str> = rest[..rel_end]
        .trim_end_matches(sep)
        .split(sep)
        .filter(|s| !s.is_empty())
        .collect();
    if segs.len() < 3 {
        return None;
    }
    out.push_str(segs[segs.len() - 2]);
    out.push(sep);
    out.push_str(segs[segs.len() - 1]);
    Some(body_start + rel_end)
}

fn shorten_absolute_paths(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    let bytes = input.as_bytes();

    while i < input.len() {
        let ch = input[i..].chars().next().unwrap();
        let prev_char = input[..i].chars().next_back();
        let at_boundary = prev_char.is_none_or(is_abs_path_prefix_boundary);

        if ch == '/'
            && at_boundary
            && !input[i + 1..].starts_with('/')
            && let Some(end) = shorten_path_prefix(input, i + 1, '/', &mut out)
        {
            i = end;
            continue;
        }

        if ch.is_ascii_alphabetic()
            && at_boundary
            && bytes.get(i + 1) == Some(&b':')
            && bytes.get(i + 2) == Some(&b'\\')
            && let Some(end) = shorten_path_prefix(input, i + 3, '\\', &mut out)
        {
            i = end;
            continue;
        }

        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_uuid_boundary_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
}

fn looks_like_uuid_at(bytes: &[u8], idx: usize) -> bool {
    if idx + 36 > bytes.len() {
        return false;
    }
    if idx > 0 && is_uuid_boundary_char(bytes[idx - 1]) {
        return false;
    }
    if idx + 36 < bytes.len() && is_uuid_boundary_char(bytes[idx + 36]) {
        return false;
    }
    for (offset, &b) in bytes[idx..idx + 36].iter().enumerate() {
        if matches!(offset, 8 | 13 | 18 | 23) {
            if b != b'-' {
                return false;
            }
        } else if !b.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

fn shorten_uuids(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < input.len() {
        if looks_like_uuid_at(bytes, i) {
            out.push_str(&input[i..i + 8]);
            i += 36;
        } else {
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

pub(crate) fn session_title_line(input: &str) -> Option<&str> {
    input
        .lines()
        .map(str::trim)
        .map(strip_mizar_resume_prefix)
        .find(|line| !line.is_empty())
}

pub fn derive_session_title(input: &str) -> Option<String> {
    let first_line = session_title_line(input)?;
    let paths_cleaned = shorten_absolute_paths(first_line);
    let uuid_cleaned = shorten_uuids(&paths_cleaned);
    let collapsed = uuid_cleaned
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if collapsed.is_empty() {
        return None;
    }
    const MAX_CHARS: usize = 72;
    let char_count = collapsed.chars().count();
    if char_count <= MAX_CHARS {
        Some(collapsed)
    } else {
        let mut prefix: String = collapsed.chars().take(MAX_CHARS - 1).collect();
        prefix.push('…');
        Some(prefix)
    }
}
