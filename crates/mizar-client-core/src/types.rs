use crate::ui_text;
use std::sync::{Arc, Mutex};

use futures::channel::oneshot;
use mizar_llm_types::{ContentBlock, ReasoningEffort, TokenUsage, ToolCall};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolState {
    Drafting,
    Running,
    Done,
    Error,
    Blocked,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ActivityState {
    #[default]
    Idle,
    Agent {
        streaming_assistant_open: bool,
        handoff_status: Option<String>,
        retry_status: Option<String>,
    },
    LocalBash,
    HandingOff {
        status: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NoticeLevel {
    Info,
    Warn,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ApprovalMode {
    #[default]
    Auto,
    Ask,
}

impl ApprovalMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Ask => "ask",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ApprovalDecision {
    AllowOnce,
    AllowAlwaysForTool,
    Deny,
    DenyWithReason(String),
}

#[derive(Debug)]
pub struct PendingApproval {
    pub tool_name: String,
    pub args_preview: String,
    pub editing_reason: bool,
    pub deny_reason: String,
    pub responder: Option<oneshot::Sender<ApprovalDecision>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolExtraMeta {
    pub full_content: String,
    pub diff_raw: Option<String>,
    pub full_args: String,
    pub inline_meta: Option<String>,
    pub exclude_from_context: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BashInputMode {
    Context,
    NoContext,
}

impl BashInputMode {
    pub fn from_input(input: &str) -> Option<Self> {
        let trimmed = input.trim_start();
        if trimmed.starts_with("!!") {
            Some(Self::NoContext)
        } else if trimmed.starts_with('!') {
            Some(Self::Context)
        } else {
            None
        }
    }

    pub fn is_context(self) -> bool {
        matches!(self, Self::Context)
    }

    pub fn exclude_from_context(self) -> bool {
        matches!(self, Self::NoContext)
    }

    pub fn extract_command(self, input: &str) -> &str {
        let trimmed = input.trim();
        match self {
            Self::NoContext => trimmed.strip_prefix("!!").unwrap_or("").trim(),
            Self::Context => trimmed.strip_prefix('!').unwrap_or("").trim(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalBashOutput {
    pub display: String,
    pub session_output: String,
    pub exit_code: Option<i32>,
    pub cancelled: bool,
    pub timed_out: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UiAgentStatus {
    Busy,
    Idle,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum UiTurnEndReason {
    Completed,
    Yielded,
    Truncated,
    MaxSteps,
    Cancelled,
    Error { message: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum UiStepOutcome {
    Completed,
    ToolCalls,
    MaxTokens,
    Cancelled,
    Error { message: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UiLogLevel {
    Silent,
    Error,
    Warn,
    Info,
    Debug,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiLogRecord {
    pub level: UiLogLevel,
    pub name: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionReplayItem {
    User {
        text: String,
    },
    ContextNotice {
        source: String,
        text: String,
    },
    Notice {
        level: NoticeLevel,
        text: String,
    },
    Handoff {
        segment_id: String,
        title: String,
        tags: Vec<String>,
        summary: String,
        first_kept_seq: u64,
    },
    Assistant {
        blocks: Vec<ContentBlock>,
    },
    ToolResult {
        tool_call_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        details: Option<Value>,
        content: String,
        is_error: bool,
    },
    BashExecution {
        command: String,
        output: String,
        exit_code: Option<i32>,
        cancelled: bool,
        exclude_from_context: bool,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionViewData {
    pub session_id: String,
    pub session_title: Option<String>,
    pub items: Vec<SessionReplayItem>,
    pub finish_notice: String,
    pub selection: Option<SessionSelection>,
    pub total_usage: TokenUsage,
    pub last_prompt_tokens: Option<u64>,
    #[serde(default)]
    pub can_resume_interrupted_turn: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSelection {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<ReasoningEffort>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedPrompt {
    pub id: String,
    pub text: String,
    pub next_step: bool,
}

#[derive(Debug, Clone)]
pub enum InboxSource {
    User(String),
    Plugin {
        kind: String,
        summary: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillPickerItem {
    pub name: String,
    pub description: String,
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTreeEntry {
    pub seq: u64,
    pub kind_tag: String,
    pub summary: String,
    pub depth: usize,
    pub can_fork: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelPickerItem {
    pub provider_id: String,
    pub model_id: String,
    pub label: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionPickerItem {
    pub session_id: String,
    pub title: String,
    pub cwd_tail: String,
    pub event_count: u64,
    pub updated_at: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum UiLogFilter {
    Off,
    #[default]
    Error,
    Warn,
}

impl UiLogFilter {
    pub const ALL: [Self; 3] = [Self::Off, Self::Error, Self::Warn];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "hidden",
            Self::Error => "error",
            Self::Warn => "warn",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        let normalized = value.trim().to_ascii_lowercase();
        Self::ALL
            .into_iter()
            .find(|mode| mode.as_str() == normalized)
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "hidden",
            Self::Error => "error",
            Self::Warn => "warn",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum InteractionMode {
    #[default]
    CopyFriendly,
    Normal,
}

impl InteractionMode {
    pub const ALL: [Self; 2] = [Self::CopyFriendly, Self::Normal];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CopyFriendly => "copy-friendly",
            Self::Normal => "normal",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|mode| mode.as_str() == value)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::CopyFriendly => ui_text("复制友好模式", "Copy-friendly"),
            Self::Normal => ui_text("常规模式", "Normal"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SettingItemKind {
    Toggle {
        value: bool,
    },
    Choice {
        options: Vec<String>,
        selected: usize,
    },
    Model {
        provider: Option<String>,
        model: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingEntry {
    pub key: String,
    pub category: String,
    pub label: String,
    pub description: String,
    pub kind: SettingItemKind,
}

impl SettingEntry {
    pub fn display_value(&self) -> String {
        match &self.kind {
            SettingItemKind::Toggle { value } => {
                if *value {
                    "● ON".to_string()
                } else {
                    "○ OFF".to_string()
                }
            }
            SettingItemKind::Choice { options, selected } => options
                .get(*selected)
                .map(|v| {
                    let label = if self.key == "ui.interactionMode" {
                        InteractionMode::parse(v)
                            .map(InteractionMode::label)
                            .unwrap_or(v)
                    } else if self.key == "ui.logLevel" {
                        UiLogFilter::parse(v).map(UiLogFilter::label).unwrap_or(v)
                    } else {
                        v
                    };
                    format!("◂ {label} ▸")
                })
                .unwrap_or_default(),
            SettingItemKind::Model { provider, model } => {
                let p = provider.as_deref().map(str::trim).unwrap_or("");
                let m = model.as_deref().map(str::trim).unwrap_or("");
                match (p.is_empty(), m.is_empty()) {
                    (true, true) => {
                        if self.key == "defaultModel" {
                            ui_text("路由默认", "Router default").to_string()
                        } else {
                            ui_text("跟随会话模型", "Use session model").to_string()
                        }
                    }
                    (false, false) => format!("{p}/{m}"),
                    (true, false) => m.to_string(),
                    (false, true) => p.to_string(),
                }
            }
        }
    }

    pub fn step_value(&mut self, delta: isize) -> String {
        match &mut self.kind {
            SettingItemKind::Toggle { value } => {
                *value = !*value;
                if *value { "true" } else { "false" }.to_string()
            }
            SettingItemKind::Choice { options, selected } => {
                if options.is_empty() {
                    return String::new();
                }
                let len = options.len() as isize;
                let next = ((*selected as isize + delta).rem_euclid(len)) as usize;
                *selected = next;
                options[next].clone()
            }
            SettingItemKind::Model { provider, model } => {
                let p = provider.as_deref().map(str::trim).unwrap_or("");
                let m = model.as_deref().map(str::trim).unwrap_or("");
                match (p.is_empty(), m.is_empty()) {
                    (false, false) => format!("{p}/{m}"),
                    (true, false) => m.to_string(),
                    _ => String::new(),
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolSummaryRow {
    pub name: String,
    pub exposure: String,
    pub declared: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpSummaryRow {
    pub name: String,
    pub status: String,
    pub ok: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileTouchRow {
    pub path: String,
    pub op: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstructionSummaryRow {
    pub path: String,
    pub scope: String,
    pub bytes: usize,
    pub truncated: bool,
    pub omitted: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ContextBreakdownSnapshot {
    pub system_tokens: u64,
    pub user_tokens: u64,
    pub assistant_tokens: u64,
    pub reasoning_tokens: u64,
    pub tool_tokens: u64,
    pub context_window: u64,
    pub tps: Option<f64>,
    #[serde(default)]
    pub tps_estimated: bool,
    pub ttft_ms: Option<u64>,
    pub tps_history: Vec<f64>,
    pub ttft_history: Vec<u64>,
    pub cache_read_tokens: u64,
    pub history_reuse_rate: Option<u64>,
    pub cache_missed_tokens: u64,
    pub cache_write_tokens: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub last_prompt_tokens: Option<u64>,
}

impl ContextBreakdownSnapshot {
    pub fn tps_median(&self) -> Option<f64> {
        let n = self.tps_history.len();
        if n == 0 {
            return None;
        }
        let mut sorted = self.tps_history.clone();
        sorted.sort_unstable_by(f64::total_cmp);
        Some((sorted[(n - 1) / 2] + sorted[n / 2]) / 2.0)
    }

    pub fn cumulative_prompt_tokens(&self) -> u64 {
        self.input_tokens
            .saturating_add(self.cache_read_tokens)
            .saturating_add(self.cache_write_tokens)
    }

    pub fn cache_hit_rate(&self) -> f64 {
        let prompt = self.cumulative_prompt_tokens();
        if prompt == 0 {
            return 0.0;
        }
        (self.cache_read_tokens as f64 / prompt as f64) * 100.0
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SidePanelData {
    pub context: ContextBreakdownSnapshot,
    pub instructions: Vec<InstructionSummaryRow>,
    pub files: Vec<FileTouchRow>,
    pub git_changes: Vec<FileTouchRow>,
    pub git_diff_stat: String,
    #[serde(default)]
    pub git_branch: Option<String>,
    pub tools: Vec<ToolSummaryRow>,
    pub mcps: Vec<McpSummaryRow>,
    pub findings: Vec<String>,
}

#[derive(Debug, Clone)]
pub enum ClientEvent {
    Status(UiAgentStatus),
    InboxInserted {
        session_id: String,
        message_id: String,
        source: InboxSource,
        next_step: bool,
    },
    InboxDeferred {
        session_id: String,
        message_ids: Vec<String>,
    },
    InboxClaimed {
        session_id: String,
        message_id: String,
    },
    InboxDiscarded {
        session_id: String,
        message_ids: Vec<String>,
    },
    SessionUnloaded {
        session_id: String,
    },
    TurnStart {
        turn: u64,
        wake_source: Option<String>,
    },
    UserInput {
        text: String,
        is_steer: bool,
    },
    ContextNotice {
        source: String,
        text: String,
    },
    TurnEnd {
        reason: UiTurnEndReason,
        can_resume: bool,
    },
    StepStart {
        provider: Option<String>,
        model: Option<String>,
        ts_ms: u128,
    },
    StepRetrying {
        step: usize,
        attempt: usize,
        max_attempts: usize,
        delay_ms: u64,
        reason: String,
        reset_draft: bool,
        ts_ms: u128,
    },
    StepEnd {
        step: usize,
        ts_ms: u128,
        outcome: UiStepOutcome,
        usage: Option<TokenUsage>,
        request_ms: Option<std::ops::Range<u128>>,
    },
    FirstToken {
        ts_ms: u128,
    },
    ReasoningDelta {
        summary: bool,
        text: String,
        ts_ms: u128,
    },
    TextDelta {
        text: String,
        ts_ms: u128,
    },
    ToolCallDraft {
        call_id: String,
        name: String,
        arguments_delta: String,
        ts_ms: u128,
    },
    ToolCallDraftId {
        previous_id: String,
        call_id: String,
    },
    ToolCall(ToolCall),
    ToolUpdate {
        call_id: String,
        name: String,
        preview: String,
    },
    ToolResult {
        call_id: String,
        name: String,
        content: String,
        is_error: bool,
        blocked: bool,
        details: Option<Value>,
    },
    Usage(TokenUsage),
    Anomaly {
        rule_id: String,
        summary: String,
    },
    Flash(String),
    Notice {
        level: NoticeLevel,
        text: String,
    },
    UserSkillsUpdated(Vec<String>),
    SessionTitleUpdated(Option<String>),
    ToolsUpdated,
    Log(UiLogRecord),
    RunFinished(Result<String, String>),
    LocalBashFinished {
        call_id: String,
        command: String,
        exclude_from_context: bool,
        output: Result<LocalBashOutput, String>,
    },
    ApprovalRequested {
        tool_name: String,
        args_preview: String,
        responder: Arc<Mutex<Option<oneshot::Sender<ApprovalDecision>>>>,
    },
    HandoffStarted {
        trigger: String,
    },
    HandoffProgress {
        stage: String,
        delta_chars: usize,
    },
    HandoffFinished {
        outcome: String,
        segment_id: Option<String>,
        title: Option<String>,
        tags: Vec<String>,
        tokens_before: Option<u64>,
        tokens_after: Option<u64>,
        first_kept_seq: Option<u64>,
        summary_preview: Option<String>,
        message: Option<String>,
        is_manual: bool,
    },
}
