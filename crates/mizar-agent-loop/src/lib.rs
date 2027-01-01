use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use cordis::{Cleanup, Context, CordisError, Inject, Service};
use futures::future::join_all;
use mizar_llm::{
    BlockAssembler, ContentBlock, ContentBlockKind, ErrorDiagnostic, FinishReason, GenerateOptions,
    ImageAttachment, LlmContextExt, LlmError, LlmErrorCode, Message, ReasoningEffort, StreamChunk,
    ToDiagnostic, TokenUsage, ToolCall, cordis_error_diagnostic, next_error_trace_id, now_millis,
};
use mizar_llm_retry::{
    GiveUpReason, RetryConfig, RetryDecision, collect_attempt, sleep_cancellable,
};
use mizar_session::{
    ENVIRONMENT_CONTEXT_SOURCE, PersistenceError, Session, SessionEvent, SessionStore,
    SessionTraceEvent, TraceSeverity,
};
use mizar_system_prompt::SystemPromptContextExt;
use mizar_tools::{
    ToolExecution, ToolExecutionMode, ToolResult, ToolRuntime, ToolUpdate, ToolUpdateCallback,
    ToolsContextExt,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

pub const EVENT_AGENT_STATUS: &str = "agent/status";
pub const EVENT_AGENT_SESSION_START: &str = "agent/session-start";
pub const EVENT_AGENT_USER_PROMPT_SUBMIT: &str = "agent/user-prompt-submit";
pub const EVENT_AGENT_STOP: &str = "agent/stop";
pub const EVENT_AGENT_PREPARE_TURN: &str = "agent/prepare-turn";
pub const EVENT_AGENT_PRE_STEP: &str = "agent/pre-step";
pub const EVENT_AGENT_POST_TOOLS: &str = "agent/post-tools";
pub const HOOK_SESSION_START_SOURCE: &str = "hook-session-start";
pub const HOOK_USER_PROMPT_SOURCE: &str = "hook-user-prompt";
pub const HOOK_STOP_SOURCE: &str = "hook-stop";
const MAX_STOP_CONTINUATIONS: usize = 5;
pub const EVENT_AGENT_CONTEXT_OVERFLOW: &str = "agent/context-overflow";
pub const EVENT_AGENT_REQUEST: &str = "agent/request";
pub const EVENT_AGENT_TEXT_DELTA: &str = "agent/text-delta";
pub const EVENT_AGENT_REASONING_DELTA: &str = "agent/reasoning-delta";
pub const EVENT_AGENT_TOOL_CALL_DRAFT: &str = "agent/tool-call-draft";
pub const EVENT_AGENT_TOOL_CALL_DRAFT_ID: &str = "agent/tool-call-draft-id";
pub const EVENT_AGENT_TOOL_CALL: &str = "agent/tool-call";
pub const EVENT_AGENT_TOOL_UPDATE: &str = "agent/tool-update";
pub const EVENT_AGENT_TOOL_RESULT: &str = "agent/tool-result";
pub const EVENT_AGENT_RETRY: &str = "agent/retry";
pub const EVENT_AGENT_USAGE: &str = "agent/usage";
pub const EVENT_AGENT_TURN_START: &str = "agent/turn-start";
pub const EVENT_AGENT_TURN_INPUT: &str = "agent/turn-input";
/// Async listeners finish per-turn side effects before the slot can advance.
pub const EVENT_AGENT_TURN_SETTLING: &str = "agent/turn-settling";
pub const EVENT_AGENT_TURN_END: &str = "agent/turn-end";
pub const EVENT_AGENT_STEP_START: &str = "agent/step-start";
pub const EVENT_AGENT_STEP_FIRST_TOKEN: &str = "agent/step-first-token";
pub const EVENT_AGENT_STEP_END: &str = "agent/step-end";
pub const EVENT_AGENT_INBOX_INSERTED: &str = "agent/inbox-inserted";
pub const EVENT_AGENT_INBOX_DEFERRED: &str = "agent/inbox-deferred";
pub const EVENT_AGENT_INBOX_CLAIMED: &str = "agent/inbox-claimed";
pub const EVENT_AGENT_INBOX_DISCARDED: &str = "agent/inbox-discarded";

fn ensure_environment_context(session: &Arc<Session>) {
    if session.has_visible_context_notice(ENVIRONMENT_CONTEXT_SOURCE) {
        return;
    }

    let date = chrono::Local::now().format("%Y-%m-%d");
    let cwd = session
        .header()
        .cwd
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|raw| raw.replace('\\', "/"));

    let mut text = match cwd {
        Some(cwd) => format!(
            "<environment_context>\n<cwd>{cwd}</cwd>\n<current_date>{date}</current_date>\n</environment_context>"
        ),
        None => format!(
            "<environment_context>\n<current_date>{date}</current_date>\n</environment_context>"
        ),
    };
    if let Some(d) = session.header().delegation {
        let paths = serde_json::json!(d.write_scope).to_string();
        let scope = mizar_llm::escape_xml_attr(&paths);
        text.push_str(&format!(
            "\n<delegation mode=\"{}\" workspace=\"{}\" writeScope=\"{scope}\">",
            d.mode.as_str(),
            d.workspace.as_str()
        ));
        if d.mode == mizar_session::delegation::SubagentMode::Edit {
            text.push_str("Read existing files before editing or overwriting them. Only write under the listed relative paths, or within the working directory if none are specified.");
        }
        text.push_str("</delegation>");
    }
    session.append(SessionEvent::context_notice(
        ENVIRONMENT_CONTEXT_SOURCE,
        text,
    ));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentStatus {
    Busy,
    Idle,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TurnEndReason {
    Completed,
    Yielded,
    Truncated,
    MaxSteps,
    Cancelled,
    Error { message: String },
}

impl TurnEndReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Yielded => "yielded",
            Self::Truncated => "truncated",
            Self::MaxSteps => "max_steps",
            Self::Cancelled => "cancelled",
            Self::Error { .. } => "error",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StepOutcome {
    Completed,
    ToolCalls,
    MaxTokens,
    Cancelled,
    Error { message: String },
}

impl StepOutcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::ToolCalls => "tool_calls",
            Self::MaxTokens => "max_tokens",
            Self::Cancelled => "cancelled",
            Self::Error { .. } => "error",
        }
    }
}

#[derive(Clone)]
pub struct AgentStatusEvent {
    pub session: Arc<Session>,
    pub status: AgentStatus,
}

#[derive(Clone)]
pub struct AgentPrepareTurnEvent {
    pub session: Arc<Session>,
    pub turn: u64,
    pub input: String,
    pub cancel: CancellationToken,
}

#[derive(Debug, Clone, Default)]
pub struct StepDirectives {
    pub tool_choice: Option<mizar_llm::ToolChoice>,
    pub disable_reasoning: bool,
}

#[derive(Clone)]
pub struct AgentPreStepEvent {
    pub session: Arc<Session>,
    pub turn: u64,
    pub step: usize,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub directives: Arc<Mutex<StepDirectives>>,
    pub cancel: CancellationToken,
}

#[derive(Debug, Clone)]
pub struct StepToolOutcome {
    pub call_id: String,
    pub name: String,
    pub arguments: String,
    pub is_error: bool,
    pub blocked: bool,
    pub skip_repeat_count: bool,
    pub error_summary: Option<String>,
}

#[derive(Clone)]
pub struct AgentPostToolsEvent {
    pub session: Arc<Session>,
    pub turn: u64,
    pub step: usize,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub outcomes: Vec<StepToolOutcome>,
}

#[derive(Clone)]
pub struct AgentContextOverflowEvent {
    pub session: Arc<Session>,
    pub turn: u64,
    pub step: usize,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub reason: String,
    pub cancel: CancellationToken,
}

#[derive(Clone)]
pub struct AgentRequestEvent {
    pub session: Arc<Session>,
    pub step: usize,
}

#[derive(Clone)]
pub struct AgentTextDeltaEvent {
    pub session: Arc<Session>,
    pub text: String,
    pub ts_ms: u128,
}

#[derive(Clone)]
pub struct AgentReasoningDeltaEvent {
    pub summary: bool,
    pub session: Arc<Session>,
    pub text: String,
    pub ts_ms: u128,
}

#[derive(Clone)]
pub struct AgentToolCallDraftEvent {
    pub session: Arc<Session>,
    pub turn: usize,
    pub step: usize,
    pub call_id: String,
    pub name: String,
    pub arguments_delta: String,
    pub ts_ms: u128,
}

#[derive(Clone)]
pub struct AgentToolCallDraftIdEvent {
    pub session: Arc<Session>,
    pub previous_id: String,
    pub call_id: String,
}

#[derive(Clone)]
pub struct AgentToolCallEvent {
    pub session: Arc<Session>,
    pub call: ToolCall,
}

#[derive(Clone)]
pub struct AgentToolUpdateEvent {
    pub session: Arc<Session>,
    pub tool_call_id: String,
    pub name: String,
    pub preview: String,
    pub details: Option<Value>,
}

pub type InboxMessageId = String;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InboxLane {
    NextStep,
    NextTurn,
}

impl InboxLane {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NextStep => "next_step",
            Self::NextTurn => "next_turn",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageSource {
    User,
    Plugin {
        kind: String,
        summary: Option<String>,
    },
}

impl MessageSource {
    pub fn is_user(&self) -> bool {
        matches!(self, Self::User)
    }

    pub fn kind(&self) -> &str {
        match self {
            Self::User => "user",
            Self::Plugin { kind, .. } => kind,
        }
    }
}

pub type WakePolicy = Arc<dyn Fn(&str) -> bool + Send + Sync>;

#[derive(Debug, Clone)]
pub struct InboxMessage {
    pub id: InboxMessageId,
    pub source: MessageSource,
    pub text: String,
    pub images: Vec<ImageAttachment>,
    pub metadata: Option<Value>,
    pub run_options: Option<RunOptions>,
    /// True for internal parent-to-child delegations that wake like user messages but are not direct human prompts.
    pub is_internal_delegation: bool,
}

impl InboxMessage {
    pub fn user(text: impl Into<String>, images: Vec<ImageAttachment>) -> Self {
        Self {
            id: next_inbox_message_id(),
            source: MessageSource::User,
            text: text.into(),
            images,
            metadata: None,
            run_options: None,
            is_internal_delegation: false,
        }
    }

    pub fn plugin(
        kind: impl Into<String>,
        summary: Option<String>,
        text: impl Into<String>,
    ) -> Self {
        Self {
            id: next_inbox_message_id(),
            source: MessageSource::Plugin {
                kind: kind.into(),
                summary,
            },
            text: text.into(),
            images: Vec::new(),
            metadata: None,
            run_options: None,
            is_internal_delegation: false,
        }
    }

    pub fn with_metadata(mut self, metadata: Option<Value>) -> Self {
        self.metadata = metadata;
        self
    }

    pub fn with_run_options(mut self, run_options: Option<RunOptions>) -> Self {
        self.run_options = run_options;
        self
    }

    pub fn with_internal_delegation(mut self, flag: bool) -> Self {
        self.is_internal_delegation = flag;
        self
    }
}

#[derive(Debug, Clone)]
pub struct HookContextNote {
    pub source: String,
    pub text: String,
}

#[derive(Clone)]
pub struct AgentSessionStartEvent {
    pub session: Arc<Session>,
    pub cancel: CancellationToken,
    pub contexts: Arc<Mutex<Vec<HookContextNote>>>,
}

#[derive(Debug, Default)]
pub struct PromptHookDecision {
    pub denied_reason: Option<String>,
    pub contexts: Vec<HookContextNote>,
}

#[derive(Clone)]
pub struct AgentUserPromptSubmitEvent {
    pub session: Arc<Session>,
    pub input: String,
    pub is_subagent: bool,
    pub cancel: CancellationToken,
    pub decision: Arc<Mutex<PromptHookDecision>>,
}

#[derive(Debug, Default)]
pub struct StopHookDecision {
    pub continue_reasons: Vec<String>,
}

#[derive(Clone)]
pub struct AgentStopEvent {
    pub session: Arc<Session>,
    pub turn: u64,
    pub continuation_active: bool,
    pub cancel: CancellationToken,
    pub decision: Arc<Mutex<StopHookDecision>>,
}

fn next_inbox_message_id() -> InboxMessageId {
    static NEXT_INBOX_MESSAGE_ID: AtomicU64 = AtomicU64::new(1);
    let id = NEXT_INBOX_MESSAGE_ID.fetch_add(1, Ordering::Relaxed);
    format!("inbox-{id}")
}

#[derive(Clone)]
pub struct AgentInboxInsertedEvent {
    pub session_id: String,
    pub message_id: InboxMessageId,
    pub preview: String,
    pub lane: InboxLane,
    pub source: MessageSource,
}

/// Unconsumed user steers moved to the front of next_turn, in execution order.
#[derive(Clone)]
pub struct AgentInboxDeferredEvent {
    pub session_id: String,
    pub message_ids: Vec<InboxMessageId>,
}

#[derive(Clone)]
pub struct AgentInboxClaimedEvent {
    pub session_id: String,
    pub message_id: InboxMessageId,
    pub source: MessageSource,
    pub turn: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InboxDiscardReason {
    Removed,
    Cancelled,
    SessionClosed,
    HookDenied,
}

impl InboxDiscardReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Removed => "removed",
            Self::Cancelled => "cancelled",
            Self::SessionClosed => "session_closed",
            Self::HookDenied => "hook_denied",
        }
    }
}

#[derive(Clone)]
pub struct AgentInboxDiscardedEvent {
    pub session_id: String,
    pub message_ids: Vec<InboxMessageId>,
    pub reason: InboxDiscardReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryOutcome {
    Injected,
    Woke,
    QueuedQuiet,
}

#[derive(Clone)]
pub struct AgentToolResultEvent {
    pub duration_ms: Option<u64>,
    pub session: Arc<Session>,
    pub tool_call_id: String,
    pub name: String,
    pub content: String,
    pub is_error: bool,
    pub blocked: bool,
    pub details: Option<Value>,
    pub error: Option<ErrorDiagnostic>,
}

#[derive(Clone)]
pub struct AgentRetryEvent {
    pub session: Arc<Session>,
    pub turn: u64,
    pub step: usize,
    pub attempt: usize,
    pub max_attempts: usize,
    pub delay_ms: u64,
    pub reason: String,
    pub reset_draft: bool,
    pub ts_ms: u128,
}

#[derive(Clone)]
pub struct AgentUsageEvent {
    pub session: Arc<Session>,
    pub usage: TokenUsage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnTrigger {
    User,
    Resume,
    Wakeup,
}

impl TurnTrigger {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Resume => "resume",
            Self::Wakeup => "wakeup",
        }
    }
}

#[derive(Clone)]
pub struct AgentTurnStartEvent {
    pub session: Arc<Session>,
    pub turn: u64,
    pub wake_source: Option<String>,
    pub trigger: TurnTrigger,
    pub ts_ms: u128,
}

#[derive(Clone)]
pub struct AgentTurnInputEvent {
    pub session: Arc<Session>,
    pub turn: u64,
    pub seq: u64,
    pub text: String,
    pub is_steer: bool,
    pub metadata: Option<Value>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub ts_ms: u128,
}

#[derive(Clone)]
pub struct AgentTurnSettlingEvent {
    pub session: Arc<Session>,
    pub turn: u64,
}

#[derive(Clone)]
pub struct AgentTurnEndEvent {
    pub session: Arc<Session>,
    pub turn: u64,
    pub reason: TurnEndReason,
    pub text: String,
    pub steps: usize,
    pub usage: TokenUsage,
    pub last_step_outcome: Option<StepOutcome>,
    pub can_resume: bool,
    pub error_detail: Option<ErrorDiagnostic>,
    pub ts_ms: u128,
}

#[derive(Clone)]
pub struct AgentStepStartEvent {
    pub session: Arc<Session>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub turn: u64,
    pub step: usize,
    pub system_prompt_chars: usize,
    pub tools_count: usize,
    pub ts_ms: u128,
}

#[derive(Clone)]
pub struct AgentStepFirstTokenEvent {
    pub session: Arc<Session>,
    pub turn: u64,
    pub step: usize,
    pub ts_ms: u128,
}

#[derive(Clone)]
pub struct AgentStepEndEvent {
    pub session: Arc<Session>,
    pub turn: u64,
    pub step: usize,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub outcome: StepOutcome,
    pub usage: Option<TokenUsage>,
    pub request_ms: Option<std::ops::Range<u128>>,
    pub ts_ms: u128,
}

#[derive(Clone)]
pub struct AgentLoopConfig {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub max_steps: Option<usize>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub retry: RetryConfig,
    pub wake_policy: Option<WakePolicy>,
}

impl fmt::Debug for AgentLoopConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AgentLoopConfig")
            .field("provider", &self.provider)
            .field("model", &self.model)
            .field("max_steps", &self.max_steps)
            .field("max_tokens", &self.max_tokens)
            .field("temperature", &self.temperature)
            .field("reasoning_effort", &self.reasoning_effort)
            .field("retry", &self.retry)
            .field("wake_policy", &self.wake_policy.is_some())
            .finish()
    }
}

impl Default for AgentLoopConfig {
    fn default() -> Self {
        Self {
            provider: None,
            model: None,
            max_steps: None,
            max_tokens: None,
            temperature: None,
            reasoning_effort: None,
            retry: RetryConfig::from_env(),
            wake_policy: None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    pub prepare_input: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub max_steps: Option<usize>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub images: Vec<ImageAttachment>,
    pub metadata: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnRunReport {
    pub usage: TokenUsage,
    pub text: String,
    pub reason: TurnEndReason,
    pub last_step_outcome: Option<StepOutcome>,
    pub steps: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoverableTurn {
    pub turn: u64,
    pub last_step: usize,
    pub unconfirmed_tool_calls: Vec<ToolCall>,
}

#[derive(Debug, Error)]
pub enum AgentError {
    #[error("{source}")]
    Cordis {
        #[source]
        source: CordisError,
        trace_id: String,
    },
    #[error(transparent)]
    Llm(#[from] LlmError),
    #[error("session \"{session_id}\" is already running")]
    SessionBusy {
        session_id: String,
        trace_id: String,
    },
    #[error("session \"{session_id}\" is closed")]
    SessionClosed {
        session_id: String,
        trace_id: String,
    },
    #[error("session \"{session_id}\" has no recoverable interrupted turn")]
    NotRecoverable {
        session_id: String,
        trace_id: String,
    },
    #[error("prompt denied by hook: {reason}")]
    PromptDenied { reason: String, trace_id: String },
    #[error("{source}")]
    Persistence {
        #[source]
        source: PersistenceError,
        trace_id: String,
    },
}

impl From<CordisError> for AgentError {
    fn from(source: CordisError) -> Self {
        Self::Cordis {
            source,
            trace_id: next_error_trace_id(),
        }
    }
}

impl From<PersistenceError> for AgentError {
    fn from(source: PersistenceError) -> Self {
        Self::Persistence {
            source,
            trace_id: next_error_trace_id(),
        }
    }
}

impl AgentError {
    pub fn session_busy(session_id: impl Into<String>) -> Self {
        Self::SessionBusy {
            session_id: session_id.into(),
            trace_id: next_error_trace_id(),
        }
    }

    pub fn not_recoverable(session_id: impl Into<String>) -> Self {
        Self::NotRecoverable {
            session_id: session_id.into(),
            trace_id: next_error_trace_id(),
        }
    }

    pub fn session_closed(session_id: impl Into<String>) -> Self {
        Self::SessionClosed {
            session_id: session_id.into(),
            trace_id: next_error_trace_id(),
        }
    }

    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Llm(err) if err.code == LlmErrorCode::Cancelled)
    }
}

impl ToDiagnostic for AgentError {
    fn to_diagnostic(&self) -> ErrorDiagnostic {
        match self {
            Self::Cordis { source, trace_id } => {
                cordis_error_diagnostic(source).with_trace_id(trace_id.clone())
            }
            Self::Llm(err) => err.to_diagnostic(),
            Self::SessionBusy {
                session_id,
                trace_id,
            } => ErrorDiagnostic::new("agent.session_busy", self.to_string())
                .with_trace_id(trace_id.clone())
                .with_retryable(true)
                .with_ctx("sessionId", session_id.clone())
                .with_hint(
                    "Wait for the active turn on this session to complete or cancel it first.",
                ),
            Self::SessionClosed {
                session_id,
                trace_id,
            } => ErrorDiagnostic::new("agent.session_closed", self.to_string())
                .with_trace_id(trace_id.clone())
                .with_retryable(false)
                .with_ctx("sessionId", session_id.clone())
                .with_hint("The session has been closed; new messages are not accepted."),
            Self::NotRecoverable {
                session_id,
                trace_id,
            } => ErrorDiagnostic::new("agent.not_recoverable", self.to_string())
                .with_trace_id(trace_id.clone())
                .with_retryable(false)
                .with_ctx("sessionId", session_id.clone())
                .with_hint(
                    "Only an unexpectedly interrupted turn with pending context can be resumed.",
                ),
            Self::PromptDenied { reason, trace_id } => {
                ErrorDiagnostic::new("agent.prompt_denied", self.to_string())
                    .with_trace_id(trace_id.clone())
                    .with_retryable(false)
                    .with_ctx("reason", reason.clone())
                    .with_hint("A UserPromptSubmit hook blocked this request.")
            }
            Self::Persistence { source, trace_id } => {
                source.to_diagnostic().with_trace_id(trace_id.clone())
            }
        }
    }
}

enum InboxEvent {
    Inserted(AgentInboxInsertedEvent),
    Deferred(AgentInboxDeferredEvent),
    Claimed(AgentInboxClaimedEvent),
    Discarded(AgentInboxDiscardedEvent),
}

struct TurnControl {
    cancel: CancellationToken,
    accepting_step: bool,
    aborting: bool,
    discard_inbox: bool,
}

enum SlotPhase {
    Idle,
    Running(TurnControl),
    Maintenance { cancel: CancellationToken },
    Closed,
}

impl SlotPhase {
    fn cancel_token(&self) -> Option<CancellationToken> {
        match self {
            Self::Running(control) => Some(control.cancel.clone()),
            Self::Maintenance { cancel } => Some(cancel.clone()),
            Self::Idle | Self::Closed => None,
        }
    }
}

struct SessionSlot {
    connection_scope: Arc<CancellationToken>,
    generation: u64,
    session: Option<Weak<Session>>,
    phase: SlotPhase,
    next_step: VecDeque<InboxMessage>,
    next_turn: VecDeque<InboxMessage>,
    events: VecDeque<InboxEvent>,
    emitting: bool,
    wake_user: bool,
    paused: bool,
}

impl SessionSlot {
    fn new(generation: u64, shutdown: &CancellationToken) -> Self {
        Self {
            generation,
            connection_scope: Arc::new(shutdown.child_token()),
            session: None,
            phase: SlotPhase::Idle,
            next_step: VecDeque::new(),
            next_turn: VecDeque::new(),
            events: VecDeque::new(),
            emitting: false,
            wake_user: false,
            paused: false,
        }
    }

    fn accepts_step(&self) -> bool {
        matches!(&self.phase, SlotPhase::Running(c) if c.accepting_step && !c.aborting && !c.cancel.is_cancelled())
    }

    fn push(&mut self, session_id: &str, msg: InboxMessage, lane: InboxLane) {
        self.events
            .push_back(InboxEvent::Inserted(AgentInboxInsertedEvent {
                session_id: session_id.to_owned(),
                message_id: msg.id.clone(),
                preview: if msg.source.is_user() {
                    msg.text.chars().take(180).collect()
                } else {
                    String::new()
                },
                lane,
                source: msg.source.clone(),
            }));
        match lane {
            InboxLane::NextStep => self.next_step.push_back(msg),
            InboxLane::NextTurn => {
                if msg.source.is_user() {
                    self.paused = false;
                    self.wake_user = true;
                }
                self.next_turn.push_back(msg);
            }
        }
    }

    fn discard(
        &mut self,
        session_id: &str,
        message_ids: Vec<InboxMessageId>,
        reason: InboxDiscardReason,
    ) {
        if !message_ids.is_empty() {
            self.events
                .push_back(InboxEvent::Discarded(AgentInboxDiscardedEvent {
                    session_id: session_id.to_owned(),
                    message_ids,
                    reason,
                }));
        }
    }

    fn discard_all(&mut self, session_id: &str, reason: InboxDiscardReason) {
        self.wake_user = false;
        let ids = self
            .next_step
            .drain(..)
            .chain(self.next_turn.drain(..))
            .map(|msg| msg.id)
            .collect();
        self.discard(session_id, ids, reason);
    }

    fn has_pending_messages(&self) -> bool {
        !self.next_step.is_empty() || !self.next_turn.is_empty()
    }
}

struct SlotLease {
    slot: Arc<Mutex<SessionSlot>>,
    generation: u64,
}

impl SlotLease {
    // The last empty drain must close the window atomically with the check.
    fn take_step(&self, close_if_empty: bool) -> Vec<InboxMessage> {
        let mut guard = self
            .slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.generation != self.generation || !guard.accepts_step() {
            return Vec::new();
        }
        if close_if_empty
            && guard.next_step.is_empty()
            && let SlotPhase::Running(control) = &mut guard.phase
        {
            control.accepting_step = false;
        }
        guard.next_step.drain(..).collect()
    }

    fn close_step_window(&self) {
        let mut guard = self
            .slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.generation == self.generation
            && let SlotPhase::Running(control) = &mut guard.phase
        {
            control.accepting_step = false;
        }
    }
}

impl Drop for SlotLease {
    fn drop(&mut self) {
        let token = {
            let mut guard = self
                .slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.generation != self.generation {
                return;
            }
            let Some(token) = guard.phase.cancel_token() else {
                return;
            };
            guard.phase = SlotPhase::Idle;
            guard.paused = true;
            token
        };
        token.cancel();
    }
}

struct DriverStart {
    slot: Arc<Mutex<SessionSlot>>,
    generation: u64,
    session_id: String,
}

enum TurnMode {
    New { text: String },
    Inbox { entry: Box<InboxMessage> },
    Resume,
}

fn flush_interrupted_assistant(
    session: &Arc<Session>,
    blocks: Vec<ContentBlock>,
    usage: Option<TokenUsage>,
) {
    let partial: Vec<ContentBlock> = blocks
        .into_iter()
        .filter(|block| block.as_text().is_some_and(|text| !text.trim().is_empty()))
        .collect();
    if !partial.is_empty() {
        session.append(SessionEvent::Assistant {
            blocks: partial,
            replay: None,
            usage,
        });
    }
}

fn partition_tool_batches(tools: &ToolRuntime, calls: Vec<ToolCall>) -> Vec<Vec<ToolCall>> {
    let mut batches: Vec<Vec<ToolCall>> = Vec::new();
    let mut current_parallel: Vec<ToolCall> = Vec::new();
    for call in calls {
        if tools.execution_mode(&call.name) == ToolExecutionMode::Parallel {
            current_parallel.push(call);
        } else {
            if !current_parallel.is_empty() {
                batches.push(std::mem::take(&mut current_parallel));
            }
            batches.push(vec![call]);
        }
    }
    if !current_parallel.is_empty() {
        batches.push(current_parallel);
    }
    batches
}

struct TurnGuard {
    ctx: Context,
    recorded: bool,
    session: Arc<Session>,
    turn: u64,
    reason: TurnEndReason,
    text: String,
    steps: usize,
    usage: TokenUsage,
    last_step_outcome: Option<StepOutcome>,
    error_detail: Option<ErrorDiagnostic>,
}

impl TurnGuard {
    fn new(ctx: &Context, session: &Arc<Session>, turn: u64) -> Self {
        Self {
            ctx: ctx.clone(),
            session: Arc::clone(session),
            turn,
            reason: TurnEndReason::Cancelled,
            text: String::new(),
            recorded: false,
            steps: 0,
            usage: TokenUsage::default(),
            last_step_outcome: None,
            error_detail: None,
        }
    }

    fn set_reason(&mut self, reason: TurnEndReason) {
        self.reason = reason;
    }

    fn set_progress(
        &mut self,
        text: &str,
        steps: usize,
        usage: TokenUsage,
        last_step_outcome: Option<StepOutcome>,
    ) {
        self.text = text.to_owned();
        self.steps = steps;
        self.usage = usage;
        self.last_step_outcome = last_step_outcome;
    }

    fn set_report(&mut self, report: &TurnRunReport) {
        self.set_reason(report.reason.clone());
        self.text.clone_from(&report.text);
        self.steps = report.steps;
        self.usage = report.usage;
        self.last_step_outcome.clone_from(&report.last_step_outcome);
        self.error_detail = None;
    }

    fn set_error(&mut self, err: &AgentError) {
        if err.is_cancelled() {
            self.reason = TurnEndReason::Cancelled;
        } else {
            self.reason = TurnEndReason::Error {
                message: err.to_string(),
            };
        }
        let mut diag = err
            .to_diagnostic()
            .with_ctx("sessionId", self.session.id.clone())
            .sanitized(&mizar_llm::env_secret_values());
        if let Ok(tools) = self.ctx.tools()
            && let Some(cfg) = tools.session_config(&self.session.id)
        {
            mizar_tools::redact_secrets_in_diagnostic(&mut diag, &cfg.redaction_pairs());
        }
        self.error_detail = Some(diag);
    }

    fn record_end(&mut self) {
        if self.recorded {
            return;
        }
        self.recorded = true;

        self.session.append_trace(SessionTraceEvent::TurnEnd {
            turn: self.turn,
            reason: self.reason.as_str().to_string(),
        });
    }
}

impl Drop for TurnGuard {
    fn drop(&mut self) {
        if std::thread::panicking() {
            return;
        }
        self.record_end();
        self.ctx.emit(
            EVENT_AGENT_TURN_END,
            AgentTurnEndEvent {
                session: Arc::clone(&self.session),
                turn: self.turn,
                reason: self.reason.clone(),
                text: self.text.clone(),
                steps: self.steps,
                usage: self.usage,
                last_step_outcome: self.last_step_outcome.clone(),
                can_resume: AgentLoop::inspect_recoverable_turn(&self.session).is_some(),
                error_detail: self.error_detail.clone(),
                ts_ms: now_millis(),
            },
        );
        self.ctx.emit(
            EVENT_AGENT_STATUS,
            AgentStatusEvent {
                session: Arc::clone(&self.session),
                status: AgentStatus::Idle,
            },
        );
    }
}

struct AbortTask(tokio::task::JoinHandle<()>);

impl Drop for AbortTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct StepGuard {
    ctx: Context,
    session: Arc<Session>,
    turn: u64,
    step: usize,
    provider: Option<String>,
    model: Option<String>,
    outcome: StepOutcome,
    usage: Option<TokenUsage>,
    request_ms: Option<std::ops::Range<u128>>,
}

#[derive(Default)]
struct AttemptProgress {
    saw_reasoning_delta: bool,
    last_summary_index: Option<usize>,
    summary_prefixes: BTreeMap<usize, String>,
    saw_text_delta: bool,
    has_visible_output: bool,
    has_tool_calls: bool,
    first_token_emitted: bool,
    tool_drafts: BTreeMap<usize, ToolDraft>,
}

impl AttemptProgress {
    // Replay skips whitespace-only reasoning blocks. Hold a new summary's leading
    // whitespace until it has visible content, then preserve it with the first delta.
    fn reasoning_delta(&mut self, index: usize, text: &str, summary: bool) -> Option<String> {
        if summary && self.last_summary_index != Some(index) && text.trim().is_empty() {
            self.summary_prefixes
                .entry(index)
                .or_default()
                .push_str(text);
            return None;
        }
        let mut delta = self.summary_prefixes.remove(&index).unwrap_or_default();
        if self.last_summary_index.is_some_and(|prev| prev != index) {
            delta.insert(0, '\n');
        }
        self.last_summary_index = summary.then_some(index);
        delta.push_str(text);
        Some(delta)
    }

    fn has_draft_output(&self) -> bool {
        self.saw_reasoning_delta || self.saw_text_delta || self.has_tool_calls
    }
}

#[derive(Default)]
struct ToolDraft {
    call_id: String,
    name: String,
    pending_arguments: String,
    sent_arguments: bool,
}

impl StepGuard {
    fn emit_tool_draft(&self, call_id: &str, name: &str, arguments_delta: String, ts_ms: u128) {
        self.ctx.emit(
            EVENT_AGENT_TOOL_CALL_DRAFT,
            AgentToolCallDraftEvent {
                session: Arc::clone(&self.session),
                turn: self.turn as usize,
                step: self.step,
                call_id: call_id.to_owned(),
                name: name.to_owned(),
                arguments_delta,
                ts_ms,
            },
        );
    }

    fn align_tool_draft_id(&self, draft: &ToolDraft, call_id: &str) {
        if !draft.name.is_empty() && draft.call_id != call_id {
            self.ctx.emit(
                EVENT_AGENT_TOOL_CALL_DRAFT_ID,
                AgentToolCallDraftIdEvent {
                    session: Arc::clone(&self.session),
                    previous_id: draft.call_id.clone(),
                    call_id: call_id.to_owned(),
                },
            );
        }
    }

    fn observe_chunk(&self, chunk: &StreamChunk, progress: &mut AttemptProgress) {
        match chunk {
            StreamChunk::TextDelta { text, .. } if !text.is_empty() => {
                progress.saw_text_delta = true;
                if !text.trim().is_empty() {
                    progress.has_visible_output = true;
                }
            }
            StreamChunk::ReasoningDelta { text, .. }
            | StreamChunk::ReasoningSummaryDelta { text, .. }
                if !text.is_empty() =>
            {
                progress.saw_reasoning_delta = true
            }
            StreamChunk::BlockEnd {
                block: ContentBlock::Text { text },
                ..
            } if !text.is_empty() => {
                progress.saw_text_delta = true;
                if !text.trim().is_empty() {
                    progress.has_visible_output = true;
                }
            }
            StreamChunk::BlockEnd {
                index,
                block: ContentBlock::Reasoning { text },
            } => {
                progress.summary_prefixes.remove(index);
                if text.is_empty() {
                    return;
                }
                progress.saw_reasoning_delta = true;
            }
            StreamChunk::BlockStart {
                index,
                kind: ContentBlockKind::ToolCall,
            } => {
                progress.has_tool_calls = true;
                progress.last_summary_index = None;
                progress.tool_drafts.entry(*index).or_default();
            }
            StreamChunk::ToolCallDelta { .. }
            | StreamChunk::BlockEnd {
                block: ContentBlock::ToolCall { .. },
                ..
            } => progress.has_tool_calls = true,
            _ => return,
        }
        let ts_ms = now_millis();
        if !progress.first_token_emitted {
            progress.first_token_emitted = true;
            self.session.append_trace(SessionTraceEvent::FirstToken {
                turn: self.turn,
                step: self.step,
            });
            self.ctx.emit(
                EVENT_AGENT_STEP_FIRST_TOKEN,
                AgentStepFirstTokenEvent {
                    session: Arc::clone(&self.session),
                    turn: self.turn,
                    step: self.step,
                    ts_ms,
                },
            );
        }
        match chunk {
            StreamChunk::TextDelta { text, .. } => self.ctx.emit(
                EVENT_AGENT_TEXT_DELTA,
                AgentTextDeltaEvent {
                    session: Arc::clone(&self.session),
                    text: text.clone(),
                    ts_ms,
                },
            ),
            StreamChunk::ReasoningDelta { index, text }
            | StreamChunk::ReasoningSummaryDelta { index, text } => {
                let summary = matches!(chunk, StreamChunk::ReasoningSummaryDelta { .. });
                let Some(text) = progress.reasoning_delta(*index, text, summary) else {
                    return;
                };
                self.ctx.emit(
                    EVENT_AGENT_REASONING_DELTA,
                    AgentReasoningDeltaEvent {
                        summary,
                        session: Arc::clone(&self.session),
                        text,
                        ts_ms,
                    },
                );
            }
            StreamChunk::ToolCallDelta {
                index,
                id,
                name,
                arguments_delta,
            } => {
                let draft = progress.tool_drafts.entry(*index).or_default();
                if let Some(id) = id.as_deref().filter(|id| !id.is_empty()) {
                    self.align_tool_draft_id(draft, id);
                    draft.call_id = id.to_owned();
                } else if draft.call_id.is_empty() {
                    draft.call_id = format!(
                        "draft:{}:{}:{}:{index}",
                        self.session.id, self.turn, self.step
                    );
                }
                if let Some(name) = name {
                    draft.name.push_str(name);
                }
                draft.pending_arguments.push_str(arguments_delta);
                if !draft.name.is_empty() {
                    draft.sent_arguments |= !draft.pending_arguments.is_empty();
                    self.emit_tool_draft(
                        &draft.call_id,
                        &draft.name,
                        std::mem::take(&mut draft.pending_arguments),
                        ts_ms,
                    );
                }
            }
            StreamChunk::BlockEnd {
                index,
                block:
                    ContentBlock::ToolCall {
                        id,
                        name,
                        arguments,
                    },
            } => {
                let draft = progress.tool_drafts.entry(*index).or_default();
                self.align_tool_draft_id(draft, id);
                if !draft.sent_arguments && !name.is_empty() {
                    self.emit_tool_draft(id, name, arguments.clone(), ts_ms);
                    draft.sent_arguments = true;
                }
                draft.call_id.clone_from(id);
                draft.name.clone_from(name);
            }
            _ => {}
        }
    }

    fn retry(
        &self,
        attempt: usize,
        max_attempts: usize,
        delay: Duration,
        reason: &str,
        reset_draft: bool,
    ) {
        let delay_ms = delay.as_millis() as u64;
        self.ctx.logger_named("agent-loop").info(format_args!(
            "step={} retry={attempt}/{max_attempts} wait={delay_ms}ms reason={reason}",
            self.step
        ));
        self.session.append_trace(SessionTraceEvent::StepRetry {
            turn: self.turn,
            step: self.step,
            attempt,
            max_attempts,
            delay_ms,
            reason: reason.to_owned(),
            reset_draft,
        });
        self.ctx.emit(
            EVENT_AGENT_RETRY,
            AgentRetryEvent {
                session: Arc::clone(&self.session),
                turn: self.turn,
                step: self.step,
                attempt,
                max_attempts,
                delay_ms,
                reason: reason.to_owned(),
                reset_draft,
                ts_ms: now_millis(),
            },
        );
    }

    fn finish(&mut self, outcome: StepOutcome, usage: Option<TokenUsage>) {
        self.outcome = outcome;
        self.usage = usage;
    }
}

impl Drop for StepGuard {
    fn drop(&mut self) {
        if std::thread::panicking() {
            return;
        }
        if let Some(usage) = self.usage {
            self.ctx.emit(
                EVENT_AGENT_USAGE,
                AgentUsageEvent {
                    session: Arc::clone(&self.session),
                    usage,
                },
            );
        }
        self.session.append_trace(SessionTraceEvent::StepEnd {
            turn: self.turn,
            step: self.step,
            outcome: self.outcome.as_str().to_string(),
            usage: self.usage,
        });
        self.ctx.emit(
            EVENT_AGENT_STEP_END,
            AgentStepEndEvent {
                session: Arc::clone(&self.session),
                turn: self.turn,
                step: self.step,
                provider: self.provider.clone(),
                model: self.model.clone(),
                outcome: self.outcome.clone(),
                usage: self.usage,
                request_ms: self.request_ms.take(),
                ts_ms: now_millis(),
            },
        );
    }
}

fn annotate_retry_stop_reason(
    err: &mut LlmError,
    progress: &AttemptProgress,
    give_up: Option<GiveUpReason>,
    step_retries: usize,
    mid_thinking_retries: usize,
    max_mid_thinking_retries: usize,
) {
    if !err.is_retryable() {
        return;
    }
    let is_transport = err.code == LlmErrorCode::Transport;
    let suffix = if !is_transport && progress.has_tool_calls {
        Some("interrupted after partial tool call; not retried".to_string())
    } else if !is_transport && progress.has_visible_output {
        Some("interrupted after partial output; not retried".to_string())
    } else if is_transport
        && (progress.has_tool_calls || progress.has_visible_output)
        && mid_thinking_retries >= max_mid_thinking_retries
    {
        Some(format!(
            "interrupted stream retry limit reached ({mid_thinking_retries}/{max_mid_thinking_retries})"
        ))
    } else if progress.saw_reasoning_delta && mid_thinking_retries >= max_mid_thinking_retries {
        Some(format!(
            "mid-thinking retry limit reached ({mid_thinking_retries}/{max_mid_thinking_retries})"
        ))
    } else {
        match give_up {
            Some(GiveUpReason::Exhausted) if step_retries > 0 => {
                Some(format!("exhausted {step_retries} retries"))
            }
            Some(GiveUpReason::BudgetExhausted {
                elapsed_ms,
                max_total_ms,
                ..
            }) => Some(format!(
                "retry time budget exhausted ({elapsed_ms}ms/{max_total_ms}ms after {step_retries} retries)"
            )),
            Some(GiveUpReason::RetryAfterExceedsMax {
                retry_after_ms,
                max_ms,
            }) => Some(format!(
                "Retry-After {retry_after_ms}ms exceeds limit {max_ms}ms"
            )),
            _ => None,
        }
    };
    if let Some(suffix) = suffix {
        err.message.push_str(&format!(" ({suffix})"));
    }
}

fn parse_tool_arguments(tool_name: &str, raw_arguments: &str) -> Result<Value, String> {
    match serde_json::from_str::<Value>(raw_arguments) {
        Ok(val) if val.is_object() => Ok(val),
        Ok(val) => {
            let kind = match val {
                Value::Null => "null",
                Value::Bool(_) => "boolean",
                Value::Number(_) => "number",
                Value::String(_) => "string",
                Value::Array(_) => "array",
                Value::Object(_) => "object",
            };
            Err(format!(
                "Invalid arguments for tool '{tool_name}': expected a JSON object, got {kind}. Please retry with a valid JSON object matching the tool schema."
            ))
        }
        Err(err) => Err(format!(
            "Invalid JSON arguments for tool '{tool_name}': {err}. Please fix the JSON syntax and retry with a valid JSON object."
        )),
    }
}

fn tool_call_diagnostic(
    code: &'static str,
    message: impl Into<String>,
    session_id: &str,
    call: &ToolCall,
) -> ErrorDiagnostic {
    ErrorDiagnostic::new(code, message)
        .with_ctx("tool", call.name.clone())
        .with_ctx("sessionId", session_id.to_owned())
        .with_ctx("callId", call.id.clone())
}

const RESUME_INTERRUPTED_REMINDER: &str = "当前回合因意外中断已由运行时恢复，沿用原 turn 与已提交的工具结果；中断时尚未完成的内容未写入上下文。请直接从现有进度继续完成原任务，避免重复执行有副作用的操作（如写入/修改文件、变更命令、外部请求等）；若无法确认某项操作在中断前是否已生效，请先通过只读方式核实当前状态，再决定是否重试。";

pub struct AgentLoop {
    ctx: Context,
    config: AgentLoopConfig,
    default_route: Mutex<(Option<String>, Option<String>)>,
    record_selection_enabled: AtomicBool,
    sessions: Arc<mizar_session::SessionStore>,
    slots: Arc<Mutex<HashMap<String, Arc<Mutex<SessionSlot>>>>>,
    next_slot_generation: AtomicU64,
    wake_policy: Arc<Mutex<Option<WakePolicy>>>,
    shutdown: CancellationToken,
    shutting_down: AtomicBool,
    drivers: Arc<Mutex<JoinSet<()>>>,
    shutdown_lock: tokio::sync::Mutex<()>,
    active_tool_cancels: Arc<Mutex<HashMap<(String, String), CancellationToken>>>,
    short_cutoffs_by_session: Arc<Mutex<HashMap<String, usize>>>,
    self_weak: OnceLock<Weak<AgentLoop>>,
}

impl AgentLoop {
    fn slot_for(&self, session_id: &str) -> Arc<Mutex<SessionSlot>> {
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(slot) = slots.get(session_id) {
            return Arc::clone(slot);
        }
        let generation = self.next_slot_generation.fetch_add(1, Ordering::Relaxed) + 1;
        let mut new_slot = SessionSlot::new(generation, &self.shutdown);
        if self.shutting_down.load(Ordering::Acquire) {
            new_slot.phase = SlotPhase::Closed;
        }
        if let Some(session) = self.sessions.get_loaded(session_id) {
            new_slot.session = Some(Arc::downgrade(&session));
        }
        let slot = Arc::new(Mutex::new(new_slot));
        slots.insert(session_id.to_owned(), Arc::clone(&slot));
        slot
    }

    fn slot_existing(&self, session_id: &str) -> Option<Arc<Mutex<SessionSlot>>> {
        self.slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(session_id)
            .cloned()
    }

    // Record each event in the same critical section as the queue change.
    // Cordis handlers can reenter the inbox, so one caller drains it unlocked.
    fn emit_inbox_events(&self, slot: &Mutex<SessionSlot>) {
        let mut guard = slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.emitting {
            return;
        }
        guard.emitting = true;
        while let Some(event) = guard.events.pop_front() {
            drop(guard);
            match event {
                InboxEvent::Inserted(ev) => self.ctx.emit(EVENT_AGENT_INBOX_INSERTED, ev),
                InboxEvent::Deferred(ev) => self.ctx.emit(EVENT_AGENT_INBOX_DEFERRED, ev),
                InboxEvent::Claimed(ev) => self.ctx.emit(EVENT_AGENT_INBOX_CLAIMED, ev),
                InboxEvent::Discarded(ev) => self.ctx.emit(EVENT_AGENT_INBOX_DISCARDED, ev),
            }
            guard = slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        guard.emitting = false;
    }

    fn ensure_session_tool_cwd(&self, session: &Session) {
        let Some(header_cwd) = session.header().cwd else {
            return;
        };
        let Ok(tools) = self.ctx.tools() else {
            return;
        };
        let needs_cwd = tools
            .session_config(&session.id)
            .is_none_or(|cfg| cfg.cwd.is_none());
        if needs_cwd {
            tools.update_session_config(&session.id, |cfg| {
                if cfg.cwd.is_none() {
                    cfg.cwd = Some(PathBuf::from(&header_cwd));
                }
            });
        }
    }

    fn can_wake(&self, session_id: &str) -> bool {
        if self.shutting_down.load(Ordering::Acquire) {
            return false;
        }
        let policy = self
            .wake_policy
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        policy.is_some_and(|policy| policy(session_id))
    }

    pub fn set_wake_policy(&self, policy: Option<WakePolicy>) {
        *self
            .wake_policy
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = policy;
    }

    pub fn set_default_route(&self, provider: Option<String>, model: Option<String>) {
        *self
            .default_route
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = (provider, model);
    }

    pub fn set_record_selection(&self, enabled: bool) {
        self.record_selection_enabled
            .store(enabled, Ordering::Relaxed);
    }

    fn prepare_driver_start(
        &self,
        session_id: &str,
        slot: &Arc<Mutex<SessionSlot>>,
    ) -> Option<(Arc<AgentLoop>, DriverStart)> {
        if self.shutting_down.load(Ordering::Acquire) || !self.can_wake(session_id) {
            return None;
        }
        if tokio::runtime::Handle::try_current().is_err() {
            return None;
        }
        let service = self.self_weak.get().and_then(Weak::upgrade)?;
        let session = self.sessions.get_loaded(session_id)?;
        let cancel = self.shutdown.child_token();
        let generation = {
            let mut guard = slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !matches!(guard.phase, SlotPhase::Idle) || guard.next_turn.is_empty() || guard.paused
            {
                return None;
            }
            if !guard.wake_user && Self::inspect_recoverable_turn(&session).is_some() {
                guard.paused = true;
                return None;
            }
            guard.generation = self.next_slot_generation.fetch_add(1, Ordering::Relaxed) + 1;
            guard.session = Some(Arc::downgrade(&session));
            guard.phase = SlotPhase::Running(TurnControl {
                cancel: cancel.clone(),
                accepting_step: true,
                aborting: false,
                discard_inbox: false,
            });
            guard.generation
        };
        Some((
            service,
            DriverStart {
                slot: Arc::clone(slot),
                generation,
                session_id: session_id.to_owned(),
            },
        ))
    }

    fn spawn_driver_start(&self, service: Arc<AgentLoop>, start: DriverStart) {
        let mut drivers = self
            .drivers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        while drivers.try_join_next().is_some() {}
        drivers.spawn(async move {
            service.drive_session(start).await;
        });
    }

    fn maybe_spawn_driver(&self, session_id: &str, slot: &Arc<Mutex<SessionSlot>>) -> bool {
        let Some((service, start)) = self.prepare_driver_start(session_id, slot) else {
            return false;
        };
        self.spawn_driver_start(service, start);
        true
    }

    fn deliver(
        &self,
        session_id: &str,
        msg: InboxMessage,
        route: impl FnOnce(&SessionSlot) -> Option<DeliveryOutcome>,
    ) -> Result<(InboxMessageId, DeliveryOutcome), AgentError> {
        let slot = self.slot_for(session_id);
        let id = msg.id.clone();
        let (outcome, schedule) = {
            let mut guard = slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if matches!(guard.phase, SlotPhase::Closed) {
                return Err(AgentError::session_closed(session_id));
            }
            let outcome = route(&guard).ok_or_else(|| AgentError::session_closed(session_id))?;
            let lane = match outcome {
                DeliveryOutcome::Woke => InboxLane::NextTurn,
                DeliveryOutcome::Injected | DeliveryOutcome::QueuedQuiet => InboxLane::NextStep,
            };
            guard.push(session_id, msg, lane);
            (
                outcome,
                lane == InboxLane::NextTurn && matches!(guard.phase, SlotPhase::Idle),
            )
        };
        self.emit_inbox_events(&slot);
        if schedule {
            self.maybe_spawn_driver(session_id, &slot);
        }
        Ok((id, outcome))
    }

    pub fn inject(
        &self,
        session_id: &str,
        msg: InboxMessage,
    ) -> Result<InboxMessageId, AgentError> {
        self.deliver(session_id, msg, |_| Some(DeliveryOutcome::Injected))
            .map(|(id, _)| id)
    }

    /// Request-driven hosts handle a missed step window themselves.
    pub fn try_inject_step(&self, session_id: &str, msg: InboxMessage) -> bool {
        let Some(slot) = self.slot_existing(session_id) else {
            return false;
        };
        {
            let mut guard = slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !guard.accepts_step() {
                return false;
            }
            guard.push(session_id, msg, InboxLane::NextStep);
        }
        self.emit_inbox_events(&slot);
        true
    }

    pub fn steer(&self, session_id: &str, msg: InboxMessage) -> Result<InboxMessageId, AgentError> {
        self.deliver(session_id, msg, |slot| {
            Some(if slot.accepts_step() {
                DeliveryOutcome::Injected
            } else {
                DeliveryOutcome::Woke
            })
        })
        .map(|(id, _)| id)
    }

    pub fn followup(
        &self,
        session_id: &str,
        msg: InboxMessage,
    ) -> Result<InboxMessageId, AgentError> {
        self.deliver(session_id, msg, |_| Some(DeliveryOutcome::Woke))
            .map(|(id, _)| id)
    }

    /// Check invalidation under the same slot lock as enqueueing. A concurrent
    /// cancellation either prevents delivery or discards the already queued input.
    pub fn followup_unless_cancelled(
        &self,
        session_id: &str,
        msg: InboxMessage,
        stop: &CancellationToken,
    ) -> Result<InboxMessageId, AgentError> {
        self.deliver(session_id, msg, |_| {
            (!stop.is_cancelled()).then_some(DeliveryOutcome::Woke)
        })
        .map(|(id, _)| id)
    }

    pub fn inject_or_followup(
        &self,
        session_id: &str,
        msg: InboxMessage,
        try_claim_wake: impl FnOnce() -> bool,
    ) -> Result<(InboxMessageId, DeliveryOutcome), AgentError> {
        let user = msg.source.is_user();
        self.deliver(session_id, msg, |slot| {
            Some(if slot.accepts_step() {
                DeliveryOutcome::Injected
            } else if (user || !slot.paused) && try_claim_wake() {
                DeliveryOutcome::Woke
            } else {
                DeliveryOutcome::QueuedQuiet
            })
        })
    }

    /// Check both instance identity and cancellation under the same lock as delivery.
    pub fn deliver_notification(
        &self,
        owner: &Arc<Session>,
        msg: InboxMessage,
        stop: &CancellationToken,
    ) -> Result<InboxMessageId, AgentError> {
        self.deliver(&owner.id, msg, |slot| {
            if stop.is_cancelled()
                || !self
                    .sessions
                    .get_loaded(&owner.id)
                    .is_some_and(|s| Arc::ptr_eq(&s, owner))
            {
                return None;
            }
            Some(if slot.accepts_step() {
                DeliveryOutcome::Injected
            } else if slot.paused {
                DeliveryOutcome::QueuedQuiet
            } else {
                DeliveryOutcome::Woke
            })
        })
        .map(|(id, _)| id)
    }

    pub fn try_wake(&self, session_id: &str) -> bool {
        let Some(slot) = self.slot_existing(session_id) else {
            return false;
        };
        self.maybe_spawn_driver(session_id, &slot)
    }

    pub fn remove_inbox_message(&self, session_id: &str, message_id: &str) -> bool {
        self.take_inbox_message(session_id, message_id).is_some()
    }

    /// Only return a draft when withdrawal won the race with the consumer.
    pub fn take_inbox_message(&self, session_id: &str, message_id: &str) -> Option<InboxMessage> {
        let slot = self.slot_existing(session_id)?;
        let removed = {
            let mut guard = slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let SessionSlot {
                next_step,
                next_turn,
                ..
            } = &mut *guard;
            let removed = [next_step, next_turn].into_iter().find_map(|queue| {
                let idx = queue.iter().position(|msg| msg.id == message_id)?;
                queue.remove(idx)
            })?;
            if removed.source.is_user() && !guard.next_turn.iter().any(|msg| msg.source.is_user()) {
                guard.wake_user = false;
            }
            guard.discard(
                session_id,
                vec![removed.id.clone()],
                InboxDiscardReason::Removed,
            );
            removed
        };
        self.emit_inbox_events(&slot);
        Some(removed)
    }

    pub fn promote_steer(&self, session_id: &str, message_id: &str) -> bool {
        let Some(slot) = self.slot_existing(session_id) else {
            return false;
        };
        {
            let mut guard = slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !guard.accepts_step() {
                return false;
            }
            let Some(index) = guard
                .next_turn
                .iter()
                .position(|m| m.id == message_id && m.source.is_user())
            else {
                return false;
            };
            let Some(mut msg) = guard.next_turn.remove(index) else {
                return false;
            };
            guard.discard(session_id, vec![msg.id], InboxDiscardReason::Removed);
            msg.id = next_inbox_message_id();
            guard.push(session_id, msg, InboxLane::NextStep);
        }
        self.emit_inbox_events(&slot);
        true
    }

    pub fn cancel(&self, session_id: &str, keep_inbox: bool) -> bool {
        let Some(slot) = self.slot_existing(session_id) else {
            return false;
        };
        let token = {
            let mut guard = slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let token = guard.phase.cancel_token();
            let active = match &mut guard.phase {
                SlotPhase::Closed => return false,
                SlotPhase::Running(control) => {
                    control.accepting_step = false;
                    control.aborting = true;
                    true
                }
                SlotPhase::Maintenance { .. } => true,
                SlotPhase::Idle => false,
            };
            let had_pending = guard.has_pending_messages();
            if !active && !had_pending {
                return false;
            }
            guard.paused = true;
            guard.wake_user = false;
            if !keep_inbox {
                if let SlotPhase::Running(control) = &mut guard.phase {
                    control.discard_inbox = true;
                }
                guard.discard_all(session_id, InboxDiscardReason::Cancelled);
            }
            token
        };
        if let Some(token) = token {
            token.cancel();
        }
        self.emit_inbox_events(&slot);
        true
    }

    pub fn close_session(&self, session_id: &str) -> bool {
        self.close_slot(session_id, &self.slot_for(session_id), None)
    }

    fn close_slot(
        &self,
        session_id: &str,
        slot: &Mutex<SessionSlot>,
        instance: Option<&Arc<Session>>,
    ) -> bool {
        let token = {
            let mut guard = slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(session) = instance
                && let Some(bound) = guard.session.as_ref().and_then(Weak::upgrade)
                && !Arc::ptr_eq(&bound, session)
            {
                return false;
            }
            if matches!(guard.phase, SlotPhase::Closed) {
                return instance.is_some();
            }
            let token = guard.phase.cancel_token();
            guard.connection_scope.cancel();
            guard.discard_all(session_id, InboxDiscardReason::SessionClosed);
            guard.phase = SlotPhase::Closed;
            guard.generation = self.next_slot_generation.fetch_add(1, Ordering::Relaxed) + 1;
            token
        };
        if let Some(token) = token {
            token.cancel();
        }
        self.emit_inbox_events(slot);
        true
    }

    pub fn reopen_session(&self, session_id: &str) -> bool {
        if self.shutting_down.load(Ordering::Acquire) {
            return false;
        }
        let Some(slot) = self.slot_existing(session_id) else {
            return false;
        };
        let mut guard = slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !matches!(guard.phase, SlotPhase::Closed) {
            return false;
        }
        guard.phase = SlotPhase::Idle;
        guard.paused = false;
        guard.wake_user = false;
        true
    }

    pub fn is_busy(&self, session_id: &str) -> bool {
        self.slot_existing(session_id).is_some_and(|slot| {
            matches!(
                slot.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .phase,
                SlotPhase::Running(_) | SlotPhase::Maintenance { .. }
            )
        })
    }

    /// In-memory messages and active work must survive a host view switch.
    pub fn needs_residency(&self, session_id: &str) -> bool {
        self.slot_existing(session_id).is_some_and(|slot| {
            let guard = slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.has_pending_messages()
                || matches!(
                    guard.phase,
                    SlotPhase::Running(_) | SlotPhase::Maintenance { .. }
                )
        })
    }

    pub fn has_pending_steer(&self, session_id: &str) -> bool {
        self.slot_existing(session_id).is_some_and(|slot| {
            slot.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .next_step
                .iter()
                .any(|queued| queued.source.is_user())
        })
    }

    fn reserve_maintenance(
        &self,
        session_id: &str,
    ) -> Result<(SlotLease, CancellationToken), AgentError> {
        let slot = self.slot_for(session_id);
        let (generation, cancel) = {
            let mut guard = slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match &guard.phase {
                SlotPhase::Closed => return Err(AgentError::session_closed(session_id)),
                SlotPhase::Idle => {}
                SlotPhase::Running(_) | SlotPhase::Maintenance { .. } => {
                    return Err(AgentError::session_busy(session_id));
                }
            }
            if let Some(session) = self.sessions.get_loaded(session_id) {
                guard.session = Some(Arc::downgrade(&session));
            }
            let cancel = self.shutdown.child_token();
            guard.generation = self.next_slot_generation.fetch_add(1, Ordering::Relaxed) + 1;
            guard.phase = SlotPhase::Maintenance {
                cancel: cancel.clone(),
            };
            (guard.generation, cancel)
        };
        Ok((SlotLease { slot, generation }, cancel))
    }

    // Reserve synchronously so input submitted before the host polls the task
    // queues behind this operation. Dropping the future releases the lease.
    pub fn run_maintenance<F, Fut, T>(
        self: &Arc<Self>,
        session_id: &str,
        run: F,
    ) -> impl Future<Output = Result<T, AgentError>> + Send + use<F, Fut, T>
    where
        F: FnOnce(CancellationToken) -> Fut + Send,
        Fut: Future<Output = T> + Send,
        T: Send,
    {
        let reservation = self.reserve_maintenance(session_id);
        let service = Arc::clone(self);
        let session_id = session_id.to_owned();
        async move {
            let (lease, cancel) = reservation?;
            let output = run(cancel).await;
            {
                let mut guard = lease
                    .slot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if guard.generation != lease.generation
                    || !matches!(guard.phase, SlotPhase::Maintenance { .. })
                {
                    return Ok(output);
                }
                guard.phase = SlotPhase::Idle;
            }
            service.maybe_spawn_driver(&session_id, &lease.slot);
            Ok(output)
        }
    }

    pub async fn shutdown(&self) {
        let _shutdown_guard = self.shutdown_lock.lock().await;
        self.shutting_down.store(true, Ordering::Release);
        self.shutdown.cancel();
        let slots = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for (session_id, slot) in slots {
            self.close_slot(&session_id, &slot, None);
        }
        let mut drivers = {
            let mut set = self
                .drivers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *set)
        };
        let drained = tokio::time::timeout(Duration::from_secs(5), async {
            while drivers.join_next().await.is_some() {}
        })
        .await;
        if drained.is_err() {
            drivers.abort_all();
            while drivers.join_next().await.is_some() {}
        }
    }

    fn handle_session_unloaded(&self, ev: &mizar_session::SessionUnloadedPayload) -> bool {
        let Some(slot) = self.slot_existing(&ev.session_id) else {
            return false;
        };
        if !self.close_slot(&ev.session_id, &slot, Some(&ev.session)) {
            return false;
        }
        {
            let mut slots = self
                .slots
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if slots
                .get(&ev.session_id)
                .is_some_and(|current| Arc::ptr_eq(current, &slot))
            {
                slots.remove(&ev.session_id);
            }
        }
        self.short_cutoffs_by_session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&ev.session_id);
        true
    }

    pub fn cancel_tool_call(&self, session_id: &str, tool_call_id: &str) -> bool {
        let map = self.active_tool_cancels.lock().unwrap();
        let Some(token) = map.get(&(session_id.to_owned(), tool_call_id.to_owned())) else {
            return false;
        };
        token.cancel();
        true
    }

    pub fn inspect_recoverable_turn(session: &Session) -> Option<RecoverableTurn> {
        session.with_visible_projection(|log, visible_indices, _, _, _| {
            let mut last_turn_start = None;
            for (idx, entry) in log.iter().enumerate() {
                if let SessionEvent::Trace {
                    detail: SessionTraceEvent::TurnStart { turn, plugin },
                } = &entry.event
                {
                    last_turn_start = Some((idx, *turn, *plugin));
                }
            }
            let (start_idx, turn, plugin) = last_turn_start?;

            let mut last_turn_end_reason: Option<&str> = None;
            let mut last_step = 0usize;
            let mut has_turn_input = false;
            for entry in &log[start_idx + 1..] {
                match &entry.event {
                    SessionEvent::User { .. } => {
                        has_turn_input = true;
                    }
                    SessionEvent::ContextNotice { source, .. }
                        if plugin && source != ENVIRONMENT_CONTEXT_SOURCE =>
                    {
                        has_turn_input = true;
                    }
                    SessionEvent::Trace {
                        detail: SessionTraceEvent::TurnEnd { turn: t, reason },
                    } if *t == turn => {
                        last_turn_end_reason = Some(reason.as_str());
                    }
                    SessionEvent::Trace {
                        detail: SessionTraceEvent::StepStart { turn: t, step, .. },
                    } if *t == turn => {
                        last_step = last_step.max(*step);
                    }
                    _ => {}
                }
            }

            if !has_turn_input {
                return None;
            }
            if let Some(reason) = last_turn_end_reason
                && !matches!(reason, "error" | "cancelled")
            {
                return None;
            }

            let mut unconfirmed_tool_calls: Vec<ToolCall> = Vec::new();
            let mut last_dialog_is_plain_assistant = false;
            let mut saw_dialog_entry = false;
            for &idx in visible_indices {
                if idx <= start_idx {
                    continue;
                }
                match &log[idx].event {
                    SessionEvent::User { .. }
                    | SessionEvent::ContextNotice { .. }
                    | SessionEvent::Handoff { .. } => {
                        saw_dialog_entry = true;
                        last_dialog_is_plain_assistant = false;
                    }
                    SessionEvent::BashExecution {
                        exclude_from_context,
                        ..
                    } if !exclude_from_context => {
                        saw_dialog_entry = true;
                        last_dialog_is_plain_assistant = false;
                    }
                    SessionEvent::Assistant { blocks, .. } => {
                        saw_dialog_entry = true;
                        let mut has_tools = false;
                        for block in blocks {
                            if let Some(call) = block.to_tool_call() {
                                has_tools = true;
                                unconfirmed_tool_calls.push(call);
                            }
                        }
                        last_dialog_is_plain_assistant = !has_tools;
                    }
                    SessionEvent::ToolResult { tool_call_id, .. } => {
                        saw_dialog_entry = true;
                        unconfirmed_tool_calls.retain(|c| c.id != *tool_call_id);
                        last_dialog_is_plain_assistant = false;
                    }
                    _ => {}
                }
            }

            if !saw_dialog_entry
                || (unconfirmed_tool_calls.is_empty() && last_dialog_is_plain_assistant)
            {
                return None;
            }

            Some(RecoverableTurn {
                turn,
                last_step,
                unconfirmed_tool_calls,
            })
        })
    }

    pub async fn run(
        &self,
        session: Arc<Session>,
        input: impl Into<String>,
        cancel: CancellationToken,
    ) -> Result<String, AgentError> {
        self.run_with_options(session, input, cancel, RunOptions::default())
            .await
    }

    pub async fn run_with_options(
        &self,
        session: Arc<Session>,
        input: impl Into<String>,
        cancel: CancellationToken,
        options: RunOptions,
    ) -> Result<String, AgentError> {
        self.run_with_report(session, input, cancel, options)
            .await
            .map(|report| report.text)
    }

    pub async fn run_with_report(
        &self,
        session: Arc<Session>,
        input: impl Into<String>,
        cancel: CancellationToken,
        options: RunOptions,
    ) -> Result<TurnRunReport, AgentError> {
        self.prepare_explicit_turn(session, Some(input.into()), cancel, options)?
            .await
    }

    pub async fn resume_turn_with_options(
        &self,
        session: Arc<Session>,
        cancel: CancellationToken,
        options: RunOptions,
    ) -> Result<String, AgentError> {
        self.resume_turn_with_report(session, cancel, options)
            .await
            .map(|report| report.text)
    }

    pub async fn resume_turn_with_report(
        &self,
        session: Arc<Session>,
        cancel: CancellationToken,
        options: RunOptions,
    ) -> Result<TurnRunReport, AgentError> {
        self.prepare_explicit_turn(session, None, cancel, options)?
            .await
    }

    pub fn prepare_explicit_turn(
        &self,
        session: Arc<Session>,
        input: Option<String>,
        cancel: CancellationToken,
        options: RunOptions,
    ) -> Result<
        impl Future<Output = Result<TurnRunReport, AgentError>> + Send + 'static + use<>,
        AgentError,
    > {
        let service = self
            .self_weak
            .get()
            .and_then(Weak::upgrade)
            .ok_or_else(|| AgentError::session_closed(&session.id))?;
        let slot = self.slot_for(&session.id);
        let (generation, slot_cancel) = {
            let mut guard = slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if self.shutting_down.load(Ordering::Acquire) {
                return Err(AgentError::session_closed(&session.id));
            }
            if !matches!(guard.phase, SlotPhase::Idle) {
                return Err(AgentError::session_busy(&session.id));
            }
            if input.is_none() && Self::inspect_recoverable_turn(&session).is_none() {
                return Err(AgentError::not_recoverable(&session.id));
            }
            guard.generation = self.next_slot_generation.fetch_add(1, Ordering::Relaxed) + 1;
            let slot_cancel = self.shutdown.child_token();
            guard.session = Some(Arc::downgrade(&session));
            guard.paused = false;
            guard.wake_user = false;
            guard.phase = SlotPhase::Running(TurnControl {
                cancel: slot_cancel.clone(),
                accepting_step: true,
                aborting: false,
                discard_inbox: false,
            });
            (guard.generation, slot_cancel)
        };
        let lease = SlotLease { slot, generation };
        Ok(async move {
            let mode = input.map_or(TurnMode::Resume, |text| TurnMode::New { text });
            service
                .execute_reserved_turn(session, mode, cancel, options, lease, slot_cancel)
                .await
        })
    }

    async fn execute_reserved_turn(
        &self,
        session: Arc<Session>,
        mode: TurnMode,
        cancel: CancellationToken,
        options: RunOptions,
        lease: SlotLease,
        slot_cancel: CancellationToken,
    ) -> Result<TurnRunReport, AgentError> {
        let slot = Arc::clone(&lease.slot);
        let generation = lease.generation;
        let forward_cancel = slot_cancel.clone();
        let forward_slot = Arc::clone(&slot);
        let _cancel_forwarder = AbortTask(tokio::spawn(async move {
            cancel.cancelled().await;
            {
                let mut guard = forward_slot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if guard.generation == generation
                    && let SlotPhase::Running(control) = &mut guard.phase
                    && !control.aborting
                {
                    control.accepting_step = false;
                    control.aborting = true;
                    guard.paused = true;
                    guard.wake_user = false;
                }
            }
            forward_cancel.cancel();
        }));
        self.execute_turn(session, mode, slot_cancel, options, &lease)
            .await
    }

    async fn execute_turn(
        &self,
        session: Arc<Session>,
        mode: TurnMode,
        cancel: CancellationToken,
        options: RunOptions,
        lease: &SlotLease,
    ) -> Result<TurnRunReport, AgentError> {
        let mut guard = None;
        let result = self
            .run_turn_locked(
                Arc::clone(&session),
                mode,
                cancel,
                options,
                lease,
                &mut guard,
            )
            .await;
        lease.close_step_window();
        let Some(mut guard) = guard else {
            let terminal = match &result {
                Err(err @ AgentError::PromptDenied { reason, .. }) => Some((
                    err,
                    TurnEndReason::Completed,
                    TurnEndReason::Error {
                        message: reason.clone(),
                    },
                )),
                Err(err) if err.is_cancelled() => {
                    Some((err, TurnEndReason::Cancelled, TurnEndReason::Cancelled))
                }
                _ => None,
            };
            if let Some((err, finish_reason, event_reason)) = terminal {
                // Release the slot and emit an explicit terminal turn-end event without writing an empty turn trace.
                let next = self.finish_turn(lease, &session.id, &finish_reason);
                let mut diag = err
                    .to_diagnostic()
                    .sanitized(&mizar_llm::env_secret_values());
                if let Ok(tools) = self.ctx.tools()
                    && let Some(cfg) = tools.session_config(&session.id)
                {
                    mizar_tools::redact_secrets_in_diagnostic(&mut diag, &cfg.redaction_pairs());
                }
                self.ctx.emit(
                    EVENT_AGENT_TURN_END,
                    AgentTurnEndEvent {
                        session: Arc::clone(&session),
                        turn: 0,
                        reason: event_reason,
                        text: String::new(),
                        steps: 0,
                        usage: TokenUsage::default(),
                        last_step_outcome: None,
                        can_resume: Self::inspect_recoverable_turn(&session).is_some(),
                        error_detail: Some(diag),
                        ts_ms: now_millis(),
                    },
                );
                self.ctx.emit(
                    EVENT_AGENT_STATUS,
                    AgentStatusEvent {
                        session: Arc::clone(&session),
                        status: AgentStatus::Idle,
                    },
                );
                if let Some((service, start)) = next {
                    self.spawn_driver_start(service, start);
                }
            }
            return result;
        };
        // Persist the end trace with the last step. Observers can act on the
        // outcome once persistence and the slot transition have both finished.
        match &result {
            Ok(report) => guard.set_report(report),
            Err(err) => guard.set_error(err),
        }
        guard.record_end();
        let result = match (result, session.flush_async().await) {
            (Ok(_), Err(err)) => {
                let err = AgentError::from(err);
                guard.set_error(&err);
                Err(err)
            }
            (result, _) => result,
        };
        if let Some(diag) = &guard.error_detail {
            let logger = self.ctx.logger_named("agent-loop");
            if matches!(guard.reason, TurnEndReason::Cancelled) {
                logger.debug(diag.format_for_log());
            } else {
                logger.error(diag.format_for_log());
            }
        }
        // Keep the slot busy until all asynchronous turn boundaries have completed.
        if let Err(err) = self
            .ctx
            .parallel(
                EVENT_AGENT_TURN_SETTLING,
                AgentTurnSettlingEvent {
                    session: session.clone(),
                    turn: guard.turn,
                },
            )
            .await
        {
            self.ctx.logger_named("agent-loop").warn(err.to_string());
        }
        let next = self.finish_turn(lease, &session.id, &guard.reason);
        drop(guard);
        if let Some((service, start)) = next {
            self.spawn_driver_start(service, start);
        }
        result
    }

    fn finish_turn(
        &self,
        lease: &SlotLease,
        session_id: &str,
        reason: &TurnEndReason,
    ) -> Option<(Arc<AgentLoop>, DriverStart)> {
        let should_start = {
            let mut guard = lease
                .slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.generation != lease.generation || !matches!(guard.phase, SlotPhase::Running(_))
            {
                return None;
            }
            guard.phase = SlotPhase::Idle;
            // Any user steer that entered next_step before the window closed must not be stranded.
            let mut promoted = Vec::new();
            let mut retained = VecDeque::new();
            while let Some(msg) = guard.next_step.pop_front() {
                if msg.source.is_user() {
                    promoted.push(msg);
                } else {
                    retained.push_back(msg);
                }
            }
            guard.next_step = retained;
            if !promoted.is_empty() {
                if matches!(reason, TurnEndReason::Completed) && !guard.paused {
                    guard.wake_user = true;
                }
                guard
                    .events
                    .push_back(InboxEvent::Deferred(AgentInboxDeferredEvent {
                        session_id: session_id.to_owned(),
                        message_ids: promoted.iter().map(|msg| msg.id.clone()).collect(),
                    }));
                for msg in promoted.into_iter().rev() {
                    guard.next_turn.push_front(msg);
                }
            }
            let user_restart = matches!(reason, TurnEndReason::Cancelled) && guard.wake_user;
            if !matches!(reason, TurnEndReason::Completed) && !user_restart {
                guard.paused = true;
                guard.wake_user = false;
            }
            !guard.paused && !guard.next_turn.is_empty()
        };
        let next = if should_start {
            self.prepare_driver_start(session_id, &lease.slot)
        } else {
            None
        };
        self.emit_inbox_events(&lease.slot);
        next
    }

    fn release_unclaimed_inbox_entry(
        &self,
        lease: &SlotLease,
        session_id: &str,
        entry: InboxMessage,
    ) {
        {
            let mut guard = lease
                .slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match &guard.phase {
                SlotPhase::Closed => {
                    guard.discard(
                        session_id,
                        vec![entry.id],
                        InboxDiscardReason::SessionClosed,
                    );
                }
                SlotPhase::Running(control) if control.discard_inbox => {
                    guard.discard(session_id, vec![entry.id], InboxDiscardReason::Cancelled);
                }
                _ => {
                    guard
                        .events
                        .push_back(InboxEvent::Deferred(AgentInboxDeferredEvent {
                            session_id: session_id.to_owned(),
                            message_ids: vec![entry.id.clone()],
                        }));
                    guard.next_turn.push_front(entry);
                }
            }
        }
        self.emit_inbox_events(&lease.slot);
    }

    async fn drive_session(self: Arc<Self>, start: DriverStart) {
        let DriverStart {
            slot,
            generation,
            session_id,
        } = start;
        let lease = SlotLease { slot, generation };
        let session = self.sessions.get_loaded(&session_id);
        let can_wake = self.can_wake(&session_id);
        let (session, entry, cancel) = {
            let mut guard = lease
                .slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.generation != generation {
                return;
            }
            let SlotPhase::Running(control) = &guard.phase else {
                return;
            };
            let cancel = control.cancel.clone();
            if guard.paused || control.aborting || cancel.is_cancelled() {
                guard.phase = SlotPhase::Idle;
                drop(guard);
                // Cancellation can race a new user command before the driver starts.
                self.maybe_spawn_driver(&session_id, &lease.slot);
                return;
            }
            let Some(session) = session.filter(|_| can_wake) else {
                guard.phase = SlotPhase::Idle;
                return;
            };
            // If the wakeup was withdrawn, only a user steer may replace it.
            let Some(entry) = guard.next_turn.pop_front().or_else(|| {
                let index = guard
                    .next_step
                    .iter()
                    .position(|msg| msg.source.is_user())?;
                guard.next_step.remove(index)
            }) else {
                guard.phase = SlotPhase::Idle;
                return;
            };
            guard.wake_user = false;
            (session, entry, cancel)
        };
        let options = entry.run_options.clone().unwrap_or_default();
        let _ = self
            .execute_turn(
                session,
                TurnMode::Inbox {
                    entry: Box::new(entry),
                },
                cancel,
                options,
                &lease,
            )
            .await;
    }

    async fn run_turn_locked(
        &self,
        session: Arc<Session>,
        mode: TurnMode,
        cancel: CancellationToken,
        options: RunOptions,
        lease: &SlotLease,
        active: &mut Option<TurnGuard>,
    ) -> Result<TurnRunReport, AgentError> {
        self.ensure_session_tool_cwd(&session);
        let RunOptions {
            prepare_input,
            provider: option_provider,
            model: option_model,
            max_steps: option_max_steps,
            max_tokens: option_max_tokens,
            temperature: option_temperature,
            reasoning_effort: option_reasoning_effort,
            images: option_images,
            metadata: option_metadata,
        } = options;
        let selection = session.latest_selection().unwrap_or_default();
        let (default_provider, default_model) = self
            .default_route
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let selection_live = self.ctx.llm().ok().is_some_and(|llm| {
            selection
                .provider
                .as_deref()
                .is_some_and(|p| llm.is_model_live(p, selection.model.as_deref()))
        });
        let (provider, model, reasoning_effort) = match option_provider {
            Some(opt_prov) => {
                let same_provider =
                    selection_live && selection.provider.as_deref() == Some(opt_prov.as_str());
                let model = option_model.or_else(|| {
                    same_provider
                        .then_some(selection.model.as_ref())
                        .flatten()
                        .cloned()
                });
                let same_model = same_provider && model == selection.model;
                let effort = option_reasoning_effort
                    .or_else(|| same_model.then_some(selection.reasoning_effort).flatten())
                    .or(self.config.reasoning_effort);
                (Some(opt_prov), model, effort)
            }
            None if selection_live => {
                let same_model = option_model.is_none() || option_model == selection.model;
                let model = option_model.or(selection.model);
                let effort = option_reasoning_effort
                    .or_else(|| same_model.then_some(selection.reasoning_effort).flatten())
                    .or(self.config.reasoning_effort);
                (selection.provider, model, effort)
            }
            None => {
                let model = option_model.or(default_model);
                let effort = option_reasoning_effort.or(self.config.reasoning_effort);
                (default_provider, model, effort)
            }
        };
        let max_steps = option_max_steps.or(self.config.max_steps).map(|n| n.max(1));
        let max_tokens = option_max_tokens.or(self.config.max_tokens);
        let temperature = option_temperature.or(self.config.temperature);

        let mut prompt_contexts = Vec::new();
        let (turn, base_step, is_resume, turn_guard) = match mode {
            TurnMode::New { text: input_text } => {
                let decision = self
                    .run_user_prompt_submit(&session, &input_text, &cancel)
                    .await;
                if cancel.is_cancelled() {
                    return Err(AgentError::Llm(LlmError::cancelled()));
                }
                if let Some(reason) = decision.denied_reason {
                    return Err(AgentError::PromptDenied {
                        reason,
                        trace_id: next_error_trace_id(),
                    });
                }
                prompt_contexts = decision.contexts;
                let recovery = Self::inspect_recoverable_turn(&session);
                let turn = session.next_turn();
                session.append_trace(SessionTraceEvent::TurnStart {
                    turn,
                    plugin: false,
                });
                self.ctx.emit(
                    EVENT_AGENT_TURN_START,
                    AgentTurnStartEvent {
                        session: Arc::clone(&session),
                        turn,
                        wake_source: None,
                        trigger: TurnTrigger::User,
                        ts_ms: now_millis(),
                    },
                );
                let turn_guard = active.insert(TurnGuard::new(&self.ctx, &session, turn));
                if let Some(recovery) = recovery {
                    self.record_interrupted_tool_calls(&session, &recovery.unconfirmed_tool_calls);
                }
                ensure_environment_context(&session);
                if cancel.is_cancelled() {
                    let err = AgentError::Llm(LlmError::cancelled());
                    return Err(err);
                }
                let _ = self
                    .ctx
                    .serial::<AgentPrepareTurnEvent, ()>(
                        EVENT_AGENT_PREPARE_TURN,
                        AgentPrepareTurnEvent {
                            session: Arc::clone(&session),
                            turn,
                            input: prepare_input.unwrap_or_else(|| input_text.clone()),
                            cancel: cancel.clone(),
                        },
                    )
                    .await;
                if cancel.is_cancelled() {
                    let err = AgentError::Llm(LlmError::cancelled());
                    return Err(err);
                }
                self.record_user_input(
                    &session,
                    turn,
                    &provider,
                    &model,
                    input_text,
                    option_images,
                    option_metadata,
                    false,
                );
                let backlog = lease.take_step(false);
                self.append_inbox_messages(lease, &session, turn, &provider, &model, backlog, true);
                (turn, 0usize, false, turn_guard)
            }
            TurnMode::Inbox { entry } => {
                if entry.source.is_user() && !entry.is_internal_delegation {
                    let decision = self
                        .run_user_prompt_submit(&session, &entry.text, &cancel)
                        .await;
                    if cancel.is_cancelled() {
                        self.release_unclaimed_inbox_entry(lease, &session.id, *entry);
                        return Err(AgentError::Llm(LlmError::cancelled()));
                    }
                    if let Some(reason) = decision.denied_reason {
                        {
                            let mut slot = lease
                                .slot
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            slot.discard(
                                &session.id,
                                vec![entry.id],
                                InboxDiscardReason::HookDenied,
                            );
                        }
                        self.emit_inbox_events(&lease.slot);
                        return Err(AgentError::PromptDenied {
                            reason,
                            trace_id: next_error_trace_id(),
                        });
                    }
                    prompt_contexts = decision.contexts;
                }
                let plugin = !entry.source.is_user();
                let trigger = if plugin {
                    TurnTrigger::Wakeup
                } else {
                    TurnTrigger::User
                };
                let recovery = Self::inspect_recoverable_turn(&session);
                let turn = session.next_turn();
                session.append_trace(SessionTraceEvent::TurnStart { turn, plugin });
                self.ctx.emit(
                    EVENT_AGENT_TURN_START,
                    AgentTurnStartEvent {
                        session: Arc::clone(&session),
                        turn,
                        wake_source: match &entry.source {
                            MessageSource::Plugin { kind, .. } => Some(kind.clone()),
                            MessageSource::User => None,
                        },
                        trigger,
                        ts_ms: now_millis(),
                    },
                );
                let turn_guard = active.insert(TurnGuard::new(&self.ctx, &session, turn));
                if let Some(recovery) = recovery {
                    self.record_interrupted_tool_calls(&session, &recovery.unconfirmed_tool_calls);
                }
                ensure_environment_context(&session);
                if cancel.is_cancelled() {
                    lease.close_step_window();
                    self.release_unclaimed_inbox_entry(lease, &session.id, *entry);
                    return Err(AgentError::Llm(LlmError::cancelled()));
                }
                if entry.source.is_user() {
                    let input = entry
                        .run_options
                        .as_ref()
                        .and_then(|options| options.prepare_input.clone())
                        .unwrap_or_else(|| entry.text.clone());
                    let _ = self
                        .ctx
                        .serial::<AgentPrepareTurnEvent, ()>(
                            EVENT_AGENT_PREPARE_TURN,
                            AgentPrepareTurnEvent {
                                session: Arc::clone(&session),
                                turn,
                                input,
                                cancel: cancel.clone(),
                            },
                        )
                        .await;
                    if cancel.is_cancelled() {
                        lease.close_step_window();
                        self.release_unclaimed_inbox_entry(lease, &session.id, *entry);
                        return Err(AgentError::Llm(LlmError::cancelled()));
                    }
                    // Drain only after cancellation checks so finish_turn preserves unpersisted steers.
                    // Persist the initiating entry before any steer that arrived during pre-turn hooks.
                    self.append_inbox_message(
                        lease, &session, turn, &provider, &model, *entry, false,
                    );
                    let backlog = lease.take_step(false);
                    self.append_inbox_messages(
                        lease, &session, turn, &provider, &model, backlog, true,
                    );
                } else {
                    let backlog = lease.take_step(false);
                    self.append_inbox_message(
                        lease, &session, turn, &provider, &model, *entry, false,
                    );
                    self.append_inbox_messages(
                        lease, &session, turn, &provider, &model, backlog, true,
                    );
                }
                (turn, 0usize, false, turn_guard)
            }
            TurnMode::Resume => {
                let recovery = Self::inspect_recoverable_turn(&session)
                    .ok_or_else(|| AgentError::not_recoverable(&session.id))?;
                let turn = recovery.turn;
                self.ctx.emit(
                    EVENT_AGENT_TURN_START,
                    AgentTurnStartEvent {
                        session: Arc::clone(&session),
                        turn,
                        wake_source: None,
                        trigger: TurnTrigger::Resume,
                        ts_ms: now_millis(),
                    },
                );
                let turn_guard = active.insert(TurnGuard::new(&self.ctx, &session, turn));
                if cancel.is_cancelled() {
                    let err = AgentError::Llm(LlmError::cancelled());
                    return Err(err);
                }
                self.record_interrupted_tool_calls(&session, &recovery.unconfirmed_tool_calls);
                ensure_environment_context(&session);
                (turn, recovery.last_step, true, turn_guard)
            }
        };
        if !session.header().is_subagent()
            && !is_resume
            && turn == 1
            && !session.has_visible_context_notice(HOOK_SESSION_START_SOURCE)
            && !cancel.is_cancelled()
        {
            for note in self.run_session_start(&session, &cancel).await {
                let _ = session
                    .append_returning_seq(SessionEvent::context_notice(note.source, note.text));
            }
        }
        for note in prompt_contexts {
            let _ =
                session.append_returning_seq(SessionEvent::context_notice(note.source, note.text));
        }

        let llm = self.ctx.llm()?;
        let tools = self.ctx.tools()?;
        let system_prompt = self.ctx.system_prompt()?;
        self.ctx.emit(
            EVENT_AGENT_STATUS,
            AgentStatusEvent {
                session: Arc::clone(&session),
                status: AgentStatus::Busy,
            },
        );

        let prompt_provider = provider.clone().or_else(|| llm.default_provider());
        let prompt_model = model
            .clone()
            .or_else(|| llm.default_model(prompt_provider.as_deref()))
            .or_else(|| {
                llm.model_route(provider.as_deref(), model.as_deref())
                    .and_then(|route| route.model.map(|m| m.id))
            });
        let current_sel = session.latest_selection();
        let selection_changed = match current_sel {
            Some(prev) => {
                prev.provider != prompt_provider
                    || prev.model != prompt_model
                    || prev.reasoning_effort != reasoning_effort
            }
            None => prompt_provider.is_some() || prompt_model.is_some(),
        };
        if self.record_selection_enabled.load(Ordering::Relaxed) && selection_changed {
            session.record_selection(
                prompt_provider.clone(),
                prompt_model.clone(),
                reasoning_effort,
            );
        }
        let connection_scope = {
            let mut slot = lease
                .slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if slot.generation != lease.generation {
                return Err(AgentError::Llm(LlmError::cancelled()));
            }
            if is_resume
                || slot.connection_scope.is_cancelled()
                || (selection_changed && self.record_selection_enabled.load(Ordering::Relaxed))
            {
                slot.connection_scope.cancel();
                slot.connection_scope = Arc::new(self.shutdown.child_token());
            }
            Arc::clone(&slot.connection_scope)
        };
        let mut history = mizar_session::TurnHistory::default();
        let build_prompt = || {
            let mut prompt = system_prompt.build_for_model(
                &session.id,
                prompt_provider.as_deref(),
                prompt_model.as_deref(),
            );
            if let Some(limit) = max_steps {
                prompt.push_str(&format!("\n\n本轮最多 {limit} 次模型请求（含收尾），请尽量并行、批量读取文件，优先完成关键任务。"));
            }
            prompt
        };
        let mut requests = 0usize;
        let mut steps_executed = 0usize;
        let mut turn_usage = TokenUsage::default();
        let mut last_step_outcome: Option<StepOutcome>;
        let mut overflow_recoveries_this_turn = 0usize;
        let mut continuation_active = false;
        let mut stop_continuations = 0usize;
        let mut consecutive_short_cutoffs = self
            .short_cutoffs_by_session
            .lock()
            .unwrap()
            .get(&session.id)
            .copied()
            .unwrap_or(0);
        let final_text = loop {
            let step = base_step + steps_executed + 1;
            if cancel.is_cancelled() {
                lease.close_step_window();
                let err = AgentError::Llm(LlmError::cancelled());
                turn_guard.set_progress("", steps_executed, turn_usage, None);
                return Err(err);
            }
            let step_messages = lease.take_step(false);
            self.append_inbox_messages(
                lease,
                &session,
                turn,
                &provider,
                &model,
                step_messages,
                true,
            );
            let step_directives = Arc::new(Mutex::new(StepDirectives::default()));
            let _ = self
                .ctx
                .serial::<AgentPreStepEvent, ()>(
                    EVENT_AGENT_PRE_STEP,
                    AgentPreStepEvent {
                        session: Arc::clone(&session),
                        turn,
                        step,
                        provider: prompt_provider.clone(),
                        model: prompt_model.clone(),
                        directives: Arc::clone(&step_directives),
                        cancel: cancel.clone(),
                    },
                )
                .await;
            let step_directives = step_directives.lock().unwrap().clone();
            if cancel.is_cancelled() {
                lease.close_step_window();
                let err = AgentError::Llm(LlmError::cancelled());
                turn_guard.set_progress("", steps_executed, turn_usage, None);
                return Err(err);
            }
            ensure_environment_context(&session);
            steps_executed += 1;
            self.ctx.emit(
                EVENT_AGENT_REQUEST,
                AgentRequestEvent {
                    session: Arc::clone(&session),
                    step,
                },
            );

            let mut prompt_text = build_prompt();
            session.record_active_tools(tools.active_tool_snapshot(&session.id));
            let mut tool_list = tools.list_declared(Some(&session.id));
            let system_prompt_chars = prompt_text.chars().count();
            let tools_count = tool_list.len();
            session.append_trace(SessionTraceEvent::StepStart {
                turn,
                step,
                system_prompt_chars,
                tools_count,
            });
            self.ctx.emit(
                EVENT_AGENT_STEP_START,
                AgentStepStartEvent {
                    session: Arc::clone(&session),
                    provider: prompt_provider.clone(),
                    model: prompt_model.clone(),
                    turn,
                    step,
                    system_prompt_chars,
                    tools_count,
                    ts_ms: now_millis(),
                },
            );
            let mut step_guard = StepGuard {
                ctx: self.ctx.clone(),
                session: Arc::clone(&session),
                turn,
                step,
                provider: prompt_provider.clone(),
                model: prompt_model.clone(),
                outcome: StepOutcome::Cancelled,
                usage: None,
                request_ms: None,
            };

            history.refresh(&session);
            let mut declared_names: HashSet<String> =
                tool_list.iter().map(|t| t.name.clone()).collect();
            let retry = &self.config.retry;
            let mut step_retries = 0;
            let mut mid_thinking_retries = 0;
            let mut recovered_overflow = false;
            let step_started = Instant::now();
            // Count logical steps rather than retry attempts so transient retries
            // never consume max_steps budget or trigger premature landing prompts.
            requests += 1;
            let landing = requests >= 2 && max_steps == Some(requests);
            if max_steps == Some(requests) {
                lease.close_step_window();
            }
            let (usage, finish_reason, blocks, replay, text, calls) = 'attempt: loop {
                let mut messages = Vec::with_capacity(history.messages().len() + 1);
                messages.push(
                    Message::System {
                        content: prompt_text.clone(),
                    }
                    .into(),
                );
                messages.extend_from_slice(history.messages());
                if is_resume && steps_executed == 1 {
                    messages.push(Message::developer(RESUME_INTERRUPTED_REMINDER).into());
                }
                if landing {
                    messages.push(Message::developer("预算已到，停止工具调用。请输出可续跑的阶段性交接总结：已完成、当前停点、未尽事项及下一步。").into());
                } else if max_steps.is_some_and(|limit| limit >= 3 && requests == limit - 1) {
                    messages.push(
                        Message::developer(
                            "这是本轮最后一次可调用工具的机会。请合并必要调用，下一步只能总结。",
                        )
                        .into(),
                    );
                }
                let effective_tool_choice = if landing {
                    Some(mizar_llm::ToolChoice::None)
                } else {
                    step_directives.tool_choice.clone()
                };
                let effective_reasoning = if step_directives.disable_reasoning {
                    None
                } else {
                    reasoning_effort
                };
                let request = GenerateOptions {
                    tool_choice: effective_tool_choice,
                    messages,
                    tools: tool_list.clone(),
                    model: prompt_model.clone(),
                    provider: prompt_provider.clone(),
                    system: None,
                    supports_images: None,
                    max_tokens,
                    temperature,
                    reasoning_effort: effective_reasoning,
                    headers: Vec::new(),
                    session_id: Some(session.id.clone()),
                    connection_scope: Some(Arc::clone(&connection_scope)),
                    cache_retention: None,
                    cancel: cancel.clone(),
                };
                let mut assembler = BlockAssembler::new();
                let mut progress = AttemptProgress::default();
                let request_start = now_millis();
                let mut error = collect_attempt(&llm, request, &mut assembler, |chunk| {
                    step_guard.observe_chunk(chunk, &mut progress);
                })
                .await
                .err();
                step_guard.request_ms = Some(request_start..now_millis());
                let mut usage = assembler.usage();
                let finish_reason = assembler.finish();
                let response_hints = assembler.response_hints();
                let (blocks, replay) = assembler.into_parts();
                let text: String = blocks.iter().filter_map(|b| b.as_text()).collect();
                let calls: Vec<ToolCall> = blocks.iter().filter_map(|b| b.to_tool_call()).collect();
                let is_cutoff = error.is_none() && finish_reason == FinishReason::MaxTokens;
                let short_cutoff =
                    is_cutoff && calls.is_empty() && text.chars().take(200).count() < 200;
                let implicit_overflow =
                    short_cutoff && (blocks.is_empty() || consecutive_short_cutoffs > 0);
                if error.is_none() && !is_cutoff && calls.is_empty() && text.trim().is_empty() {
                    error = Some(
                        LlmError::empty_response("model returned empty response")
                            .with_http_hints(response_hints),
                    );
                }
                let has_partial_output = progress.has_visible_output || progress.has_tool_calls;
                let interrupted_stream_retry = error
                    .as_ref()
                    .is_some_and(|err| err.code == LlmErrorCode::Transport);
                let can_replay_overflow = !cancel.is_cancelled()
                    && !has_partial_output
                    && (!progress.saw_reasoning_delta
                        || mid_thinking_retries < retry.max_mid_thinking_retries);
                // Replaying an uncommitted interrupted stream is safe because partial
                // tool drafts never execute and partial text never persists.
                let can_replay = !cancel.is_cancelled()
                    && (!has_partial_output || interrupted_stream_retry)
                    && (!(progress.saw_reasoning_delta || has_partial_output)
                        || mid_thinking_retries < retry.max_mid_thinking_retries);
                let overflow_hints = match &error {
                    Some(err) if err.code == LlmErrorCode::ContextWindowExceeded => {
                        Some((err.should_retry, err.retry_after_ms))
                    }
                    None if implicit_overflow => {
                        Some((response_hints.should_retry, response_hints.retry_after_ms))
                    }
                    _ => None,
                };
                let overflow_delay = overflow_hints
                    .filter(|(allowed, _)| *allowed != Some(false))
                    .map(|(_, ms)| Duration::from_millis(ms.unwrap_or(0)))
                    .filter(|delay| *delay <= retry.max_retry_after);
                let mut give_up: Option<GiveUpReason> = None;
                let next = if can_replay_overflow
                    && !recovered_overflow
                    && overflow_recoveries_this_turn < 3
                    && let Some(delay) = overflow_delay
                    && (delay.is_zero() || sleep_cancellable(delay, &cancel).await.is_ok())
                    && self
                        .ctx
                        .serial::<AgentContextOverflowEvent, bool>(
                            EVENT_AGENT_CONTEXT_OVERFLOW,
                            AgentContextOverflowEvent {
                                session: Arc::clone(&session),
                                turn,
                                step,
                                provider: prompt_provider.clone(),
                                model: prompt_model.clone(),
                                reason: error.as_ref().map_or_else(
                                    || {
                                        "suspected context overflow after max_tokens cutoff"
                                            .to_string()
                                    },
                                    ToString::to_string,
                                ),
                                cancel: cancel.clone(),
                            },
                        )
                        .await
                        .unwrap_or(false)
                {
                    recovered_overflow = true;
                    overflow_recoveries_this_turn += 1;
                    consecutive_short_cutoffs = 0;
                    self.set_short_cutoffs(&session.id, 0);
                    prompt_text = build_prompt();
                    history.refresh(&session);
                    tool_list = tools.list_declared(Some(&session.id));
                    declared_names = tool_list.iter().map(|t| t.name.clone()).collect();
                    Some((Duration::ZERO, "context_window_exceeded"))
                } else if can_replay && let Some(err) = &error {
                    match retry.decide(err, step_retries, step_started.elapsed()) {
                        RetryDecision::Wait(delay) => Some((delay, err.code.as_str())),
                        RetryDecision::GiveUp(reason) => {
                            give_up = Some(reason);
                            None
                        }
                    }
                } else {
                    None
                };
                if let Some((delay, reason)) = next {
                    step_retries += 1;
                    if progress.saw_reasoning_delta || has_partial_output {
                        mid_thinking_retries += 1;
                    }
                    step_guard.retry(
                        step_retries,
                        retry.max_retries,
                        delay,
                        reason,
                        progress.has_draft_output(),
                    );
                    if let Err(err) = sleep_cancellable(delay, &cancel).await {
                        let err = AgentError::from(err);
                        lease.close_step_window();
                        turn_guard.set_progress("", steps_executed, turn_usage, None);
                        return Err(err);
                    }
                    continue 'attempt;
                }
                if cancel.is_cancelled() {
                    error = Some(LlmError::cancelled());
                }
                if let Some(mut err) = error {
                    if err.code == LlmErrorCode::Cancelled {
                        step_guard.finish(StepOutcome::Cancelled, usage);
                        turn_guard.set_reason(TurnEndReason::Cancelled);
                    } else {
                        annotate_retry_stop_reason(
                            &mut err,
                            &progress,
                            give_up,
                            step_retries,
                            mid_thinking_retries,
                            retry.max_mid_thinking_retries,
                        );
                        let message = err.to_string();
                        step_guard.finish(
                            StepOutcome::Error {
                                message: message.clone(),
                            },
                            usage,
                        );
                        turn_guard.set_reason(TurnEndReason::Error { message });
                    }
                    let err = AgentError::from(err);
                    lease.close_step_window();
                    turn_guard.set_progress("", steps_executed, turn_usage, None);
                    return Err(err);
                }
                consecutive_short_cutoffs = if short_cutoff {
                    consecutive_short_cutoffs + 1
                } else {
                    0
                };
                self.set_short_cutoffs(&session.id, consecutive_short_cutoffs);
                for (draft, call) in progress.tool_drafts.values().zip(&calls) {
                    step_guard.align_tool_draft_id(draft, &call.id);
                }
                if let Some(u) = &mut usage {
                    session.measure_cache(u, replay.as_ref());
                    turn_usage.accumulate(u);
                }
                break 'attempt (usage, finish_reason, blocks, replay, text, calls);
            };
            let exhausted = max_steps == Some(requests);
            let landing = exhausted && requests >= 2;
            if landing && !calls.is_empty() {
                flush_interrupted_assistant(&session, blocks, usage);
            } else {
                session.append(SessionEvent::Assistant {
                    blocks,
                    replay,
                    usage,
                });
            }

            let is_truncated = matches!(finish_reason, FinishReason::MaxTokens);
            let step_outcome = if !landing && !calls.is_empty() {
                StepOutcome::ToolCalls
            } else if is_truncated {
                StepOutcome::MaxTokens
            } else {
                StepOutcome::Completed
            };
            last_step_outcome = Some(step_outcome.clone());
            step_guard.finish(step_outcome, usage);
            drop(step_guard);
            if landing {
                break text;
            }

            if calls.is_empty() {
                if exhausted {
                    lease.close_step_window();
                } else {
                    let pending = lease.take_step(false);
                    if !pending.is_empty() {
                        self.append_inbox_messages(
                            lease, &session, turn, &provider, &model, pending, true,
                        );
                        let _ = self
                            .ctx
                            .serial::<AgentPostToolsEvent, ()>(
                                EVENT_AGENT_POST_TOOLS,
                                AgentPostToolsEvent {
                                    session: Arc::clone(&session),
                                    turn,
                                    step,
                                    provider: provider.clone(),
                                    model: model.clone(),
                                    outcomes: Vec::new(),
                                },
                            )
                            .await;
                        continue;
                    }
                    if !is_truncated
                        && !session.header().is_subagent()
                        && !cancel.is_cancelled()
                        && stop_continuations < MAX_STOP_CONTINUATIONS
                    {
                        let reasons = self
                            .run_stop_hook(&session, turn, continuation_active, &cancel)
                            .await;
                        if cancel.is_cancelled() {
                            lease.close_step_window();
                            turn_guard.set_progress(
                                &text,
                                steps_executed,
                                turn_usage,
                                last_step_outcome.clone(),
                            );
                            return Err(AgentError::Llm(LlmError::cancelled()));
                        }
                        if !reasons.is_empty() {
                            let late = lease.take_step(false);
                            if !late.is_empty() {
                                self.append_inbox_messages(
                                    lease, &session, turn, &provider, &model, late, true,
                                );
                            }
                            let _ = session.append_returning_seq(SessionEvent::context_notice(
                                HOOK_STOP_SOURCE,
                                reasons.join("\n"),
                            ));
                            continuation_active = true;
                            stop_continuations += 1;
                            continue;
                        }
                    }
                    // Close the step window atomically after Stop returns so late steers wake this turn.
                    let late = lease.take_step(true);
                    if !late.is_empty() {
                        self.append_inbox_messages(
                            lease, &session, turn, &provider, &model, late, true,
                        );
                        let _ = self
                            .ctx
                            .serial::<AgentPostToolsEvent, ()>(
                                EVENT_AGENT_POST_TOOLS,
                                AgentPostToolsEvent {
                                    session: Arc::clone(&session),
                                    turn,
                                    step,
                                    provider: provider.clone(),
                                    model: model.clone(),
                                    outcomes: Vec::new(),
                                },
                            )
                            .await;
                        continue;
                    }
                }
                let reason = if is_truncated {
                    TurnEndReason::Truncated
                } else {
                    TurnEndReason::Completed
                };
                let report = TurnRunReport {
                    text,
                    reason,
                    last_step_outcome,
                    steps: steps_executed,
                    usage: turn_usage,
                };
                return Ok(report);
            }

            let mut yielded = false;
            let mut step_outcomes = Vec::with_capacity(calls.len());
            let batches = partition_tool_batches(&tools, calls);
            for (batch_idx, batch) in batches.iter().enumerate() {
                if cancel.is_cancelled() {
                    self.cancel_pending_tool_calls(&session, &batches[batch_idx..]);
                    lease.close_step_window();
                    let err = AgentError::Llm(LlmError::cancelled());
                    turn_guard.set_progress(
                        &text,
                        steps_executed,
                        turn_usage,
                        last_step_outcome.clone(),
                    );
                    return Err(err);
                }
                let (batch_yielded, batch_outcomes) = self
                    .execute_tool_batch(
                        &session,
                        &tools,
                        &declared_names,
                        batch,
                        turn,
                        step,
                        &cancel,
                    )
                    .await;
                yielded |= batch_yielded;
                step_outcomes.extend(batch_outcomes);
            }

            let _ = self
                .ctx
                .serial::<AgentPostToolsEvent, ()>(
                    EVENT_AGENT_POST_TOOLS,
                    AgentPostToolsEvent {
                        session: Arc::clone(&session),
                        turn,
                        step,
                        provider: provider.clone(),
                        model: model.clone(),
                        outcomes: step_outcomes,
                    },
                )
                .await;

            if exhausted {
                lease.close_step_window();
                break text;
            }
            if yielded {
                lease.close_step_window();
                let report = TurnRunReport {
                    text,
                    reason: TurnEndReason::Yielded,
                    last_step_outcome,
                    steps: steps_executed,
                    usage: turn_usage,
                };
                return Ok(report);
            }

            let messages = lease.take_step(false);
            self.append_inbox_messages(lease, &session, turn, &provider, &model, messages, true);
        };

        lease.close_step_window();
        let msg = format!(
            "（已达到 max_steps={} 上限并停止，当前进度已保留，发送「继续」可获得新一轮预算继续推进）",
            max_steps.unwrap_or(steps_executed)
        );
        session.append_trace(SessionTraceEvent::TurnNotice {
            turn,
            severity: TraceSeverity::Warn,
            text: msg,
        });
        let report = TurnRunReport {
            text: final_text,
            reason: TurnEndReason::MaxSteps,
            last_step_outcome,
            steps: steps_executed,
            usage: turn_usage,
        };
        Ok(report)
    }

    fn record_interrupted_tool_calls(&self, session: &Arc<Session>, pending_calls: &[ToolCall]) {
        for pending in pending_calls {
            let diag = tool_call_diagnostic(
                "tool.interrupted_unconfirmed",
                format!(
                    "Tool '{}' was interrupted before a result was committed; its side effects are unconfirmed",
                    pending.name
                ),
                &session.id,
                pending,
            )
            .with_hint(
                "Do not blindly repeat side-effecting operations. Verify current state with read-only inspection first before deciding whether to retry.",
            );
            self.record_tool_result(session, pending, ToolResult::from_diagnostic(diag), None);
        }
    }

    async fn run_session_start(
        &self,
        session: &Arc<Session>,
        cancel: &CancellationToken,
    ) -> Vec<HookContextNote> {
        let contexts = Arc::new(Mutex::new(Vec::new()));
        let ev = AgentSessionStartEvent {
            session: Arc::clone(session),
            cancel: cancel.clone(),
            contexts: Arc::clone(&contexts),
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Vec::new(),
            _ = self.ctx.serial::<AgentSessionStartEvent, ()>(EVENT_AGENT_SESSION_START, ev) => {
                contexts.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
            }
        }
    }

    async fn run_user_prompt_submit(
        &self,
        session: &Arc<Session>,
        input: &str,
        cancel: &CancellationToken,
    ) -> PromptHookDecision {
        let decision = Arc::new(Mutex::new(PromptHookDecision::default()));
        let ev = AgentUserPromptSubmitEvent {
            session: Arc::clone(session),
            input: input.to_string(),
            is_subagent: session.header().is_subagent(),
            cancel: cancel.clone(),
            decision: Arc::clone(&decision),
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => PromptHookDecision::default(),
            _ = self.ctx.serial::<AgentUserPromptSubmitEvent, ()>(EVENT_AGENT_USER_PROMPT_SUBMIT, ev) => {
                let mut d = decision.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if d.denied_reason.is_some() {
                    // Any deny discards all additional_context returned during the same invocation.
                    d.contexts.clear();
                }
                std::mem::take(&mut *d)
            }
        }
    }

    async fn run_stop_hook(
        &self,
        session: &Arc<Session>,
        turn: u64,
        continuation_active: bool,
        cancel: &CancellationToken,
    ) -> Vec<String> {
        let decision = Arc::new(Mutex::new(StopHookDecision::default()));
        let ev = AgentStopEvent {
            session: Arc::clone(session),
            turn,
            continuation_active,
            cancel: cancel.clone(),
            decision: Arc::clone(&decision),
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Vec::new(),
            _ = self.ctx.serial::<AgentStopEvent, ()>(EVENT_AGENT_STOP, ev) => {
                std::mem::take(
                    &mut decision
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .continue_reasons,
                )
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn append_inbox_message(
        &self,
        lease: &SlotLease,
        session: &Arc<Session>,
        turn: u64,
        provider: &Option<String>,
        model: &Option<String>,
        msg: InboxMessage,
        is_steer: bool,
    ) {
        let id = msg.id.clone();
        let source = msg.source.clone();
        match &source {
            MessageSource::User => self.record_user_input(
                session,
                turn,
                provider,
                model,
                msg.text,
                msg.images,
                msg.metadata,
                is_steer,
            ),
            MessageSource::Plugin { kind, .. } => {
                session.append(SessionEvent::ContextNotice {
                    format: mizar_llm::ContextFormat::Notice,
                    source: kind.clone(),
                    text: msg.text,
                    images: msg.images,
                });
            }
        }
        lease
            .slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .events
            .push_back(InboxEvent::Claimed(AgentInboxClaimedEvent {
                session_id: session.id.clone(),
                message_id: id,
                source,
                turn,
            }));
        self.emit_inbox_events(&lease.slot);
    }

    #[allow(clippy::too_many_arguments)]
    fn append_inbox_messages(
        &self,
        lease: &SlotLease,
        session: &Arc<Session>,
        turn: u64,
        provider: &Option<String>,
        model: &Option<String>,
        messages: Vec<InboxMessage>,
        is_steer: bool,
    ) {
        for msg in messages {
            self.append_inbox_message(lease, session, turn, provider, model, msg, is_steer);
        }
    }

    fn set_short_cutoffs(&self, session_id: &str, count: usize) {
        let mut map = self.short_cutoffs_by_session.lock().unwrap();
        if count == 0 {
            map.remove(session_id);
        } else {
            map.insert(session_id.to_owned(), count);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn record_user_input(
        &self,
        session: &Arc<Session>,
        turn: u64,
        provider: &Option<String>,
        model: &Option<String>,
        input: String,
        images: Vec<ImageAttachment>,
        metadata: Option<Value>,
        is_steer: bool,
    ) {
        let event_metadata = metadata.clone();
        let text = input.clone();
        let seq =
            session.append_returning_seq(SessionEvent::user_with_metadata(input, images, metadata));
        self.ctx.emit(
            EVENT_AGENT_TURN_INPUT,
            AgentTurnInputEvent {
                session: Arc::clone(session),
                turn,
                seq,
                text,
                is_steer,
                metadata: event_metadata,
                provider: provider.clone(),
                model: model.clone(),
                ts_ms: now_millis(),
            },
        );
    }

    fn record_tool_result(
        &self,
        session: &Arc<Session>,
        call: &ToolCall,
        result: ToolResult,
        duration_ms: Option<u64>,
    ) {
        self.ctx.emit(
            EVENT_AGENT_TOOL_RESULT,
            AgentToolResultEvent {
                duration_ms,
                session: Arc::clone(session),
                tool_call_id: call.id.clone(),
                name: call.name.clone(),
                content: result.content.clone(),
                is_error: result.is_error,
                blocked: result.blocked,
                details: result.details,
                error: result.error,
            },
        );
        if let Some(duration_ms) = duration_ms {
            session.append_trace(SessionTraceEvent::ToolOutcome {
                tool_call_id: call.id.clone(),
                blocked: result.blocked,
                duration_ms: Some(duration_ms),
            });
        }
        session.append(SessionEvent::ToolResult {
            tool_call_id: call.id.clone(),
            nested_calls: result.nested_calls,
            name: call.name.clone(),
            content: result.content,
            images: result.images,
            is_error: result.is_error,
        });
        if !result.is_error
            && !result.blocked
            && let Some(delivery) = result.delivery
        {
            delivery.confirm();
        }
        // Persist before starting another batch. Session projection groups the tool replies.
        for note in result.additional_contexts {
            session.append(SessionEvent::context_notice(note.source, note.text));
        }
    }

    fn cancel_pending_tool_calls(&self, session: &Arc<Session>, batches: &[Vec<ToolCall>]) {
        for pending in batches.iter().flatten() {
            let diag = tool_call_diagnostic(
                "tool.cancelled",
                format!("Tool '{}' execution cancelled", pending.name),
                &session.id,
                pending,
            );
            self.record_tool_result(session, pending, ToolResult::from_diagnostic(diag), None);
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_tool_batch(
        &self,
        session: &Arc<Session>,
        tools: &Arc<ToolRuntime>,
        declared_names: &HashSet<String>,
        batch: &[ToolCall],
        turn: u64,
        step: usize,
        cancel: &CancellationToken,
    ) -> (bool, Vec<StepToolOutcome>) {
        let mut results: Vec<Option<(ToolResult, u64)>> = vec![None; batch.len()];
        let mut futs = Vec::new();
        let mut fut_indices = Vec::new();

        for (idx, call) in batch.iter().enumerate() {
            session.append_trace(SessionTraceEvent::ToolCall {
                turn,
                step,
                call_id: call.id.clone(),
                name: call.name.clone(),
                arguments: call.arguments.clone(),
            });
            self.ctx.emit(
                EVENT_AGENT_TOOL_CALL,
                AgentToolCallEvent {
                    session: Arc::clone(session),
                    call: call.clone(),
                },
            );
            let args = if !declared_names.contains(call.name.as_str()) {
                Err(tool_call_diagnostic(
                    "tool.not_allowed",
                    format!("Tool '{}' is not active in the current session", call.name),
                    &session.id,
                    call,
                )
                .with_hint(if declared_names.contains("tool_search") {
                    "Call `tool_search` to activate deferred tools, or choose a tool from the active tool list."
                } else if declared_names.contains("codemode") {
                    "Use await api() inside codemode to discover callable tools."
                } else {
                    "Choose a tool from the active tool list."
                }))
            } else {
                parse_tool_arguments(&call.name, &call.arguments).map_err(|msg| {
                    tool_call_diagnostic("tool.invalid_args", msg, &session.id, call)
                        .with_retryable(true)
                        .with_hint(
                            "Fix the JSON arguments to be a valid JSON object matching the tool schema and retry.",
                        )
                })
            };
            let args = match args {
                Ok(args) => args,
                Err(diag) => {
                    self.ctx.logger_named("tools").warn(diag.format_for_log());
                    results[idx] = Some((ToolResult::from_diagnostic(diag), 0));
                    continue;
                }
            };
            let update_ctx = self.ctx.clone();
            let update_session = Arc::clone(session);
            let call_id_for_upd = call.id.clone();
            let call_name_for_upd = call.name.clone();
            let on_update: ToolUpdateCallback = Arc::new(move |upd: ToolUpdate| {
                update_ctx.emit(
                    EVENT_AGENT_TOOL_UPDATE,
                    AgentToolUpdateEvent {
                        session: Arc::clone(&update_session),
                        tool_call_id: call_id_for_upd.clone(),
                        name: call_name_for_upd.clone(),
                        preview: upd.preview,
                        details: upd.details,
                    },
                );
            });
            let runtime = Arc::clone(tools);
            let exec = ToolExecution::new(call.name.clone(), args, Some(session.id.clone()))
                .with_call_id(call.id.clone());
            let call_cancel = cancel.child_token();
            let cancel_key = (session.id.clone(), call.id.clone());
            self.active_tool_cancels
                .lock()
                .unwrap()
                .insert(cancel_key.clone(), call_cancel.clone());
            let cancels_map = Arc::clone(&self.active_tool_cancels);
            fut_indices.push(idx);
            futs.push(async move {
                struct ToolCancelGuard {
                    map: Arc<Mutex<HashMap<(String, String), CancellationToken>>>,
                    key: (String, String),
                }
                impl Drop for ToolCancelGuard {
                    fn drop(&mut self) {
                        self.map.lock().unwrap().remove(&self.key);
                    }
                }
                let _guard = ToolCancelGuard {
                    map: cancels_map,
                    key: cancel_key,
                };
                let started = Instant::now();
                let res = runtime
                    .execute_with(exec, call_cancel, Some(on_update))
                    .await;
                (res, started.elapsed().as_millis() as u64)
            });
        }

        if futs.len() == 1 {
            results[fut_indices[0]] = Some(futs.into_iter().next().unwrap().await);
        } else if !futs.is_empty() {
            for (idx, res) in fut_indices.into_iter().zip(join_all(futs).await) {
                results[idx] = Some(res);
            }
        }

        let mut yielded = false;
        let mut outcomes = Vec::with_capacity(batch.len());
        for (call, slot) in batch.iter().zip(results) {
            let (result, duration_ms) = slot.expect("tool result populated");
            yielded |= result.yield_turn;
            outcomes.push(StepToolOutcome {
                call_id: call.id.clone(),
                name: call.name.clone(),
                arguments: call.arguments.clone(),
                is_error: result.is_error,
                blocked: result.blocked,
                skip_repeat_count: result.skip_repeat_count,
                error_summary: result
                    .is_error
                    .then(|| result.content.chars().take(256).collect()),
            });
            self.record_tool_result(session, call, result, Some(duration_ms));
        }
        (yielded, outcomes)
    }
}

impl Service for AgentLoop {
    type Config = AgentLoopConfig;

    fn service_name() -> &'static str {
        "agentLoop"
    }

    fn plugin_name() -> &'static str {
        "AgentLoop"
    }

    fn inject() -> Inject {
        Inject::from(["llm", "tools", "sessions", "systemPrompt"])
    }

    fn create(ctx: &Context, config: Self::Config) -> Result<Arc<Self>, CordisError> {
        let sessions = ctx.service::<SessionStore>("sessions")?;
        let wake_policy = Arc::new(Mutex::new(config.wake_policy.clone()));
        let default_route = Mutex::new((config.provider.clone(), config.model.clone()));
        let service = Arc::new(Self {
            ctx: ctx.clone(),
            config,
            default_route,
            record_selection_enabled: AtomicBool::new(false),
            sessions,
            slots: Arc::new(Mutex::new(HashMap::new())),
            next_slot_generation: AtomicU64::new(0),
            wake_policy,
            shutdown: CancellationToken::new(),
            shutting_down: AtomicBool::new(false),
            drivers: Arc::new(Mutex::new(JoinSet::new())),
            shutdown_lock: tokio::sync::Mutex::new(()),
            active_tool_cancels: Arc::new(Mutex::new(HashMap::new())),
            short_cutoffs_by_session: Arc::new(Mutex::new(HashMap::new())),
            self_weak: OnceLock::new(),
        });
        let _ = service.self_weak.set(Arc::downgrade(&service));
        let unload_service = Arc::downgrade(&service);
        ctx.on(
            mizar_session::EVENT_SESSION_UNLOADED,
            move |ev: &mizar_session::SessionUnloadedPayload| {
                if let Some(service) = unload_service.upgrade() {
                    service.handle_session_unloaded(ev);
                }
            },
        )?;
        let disposed = Arc::clone(&service);
        ctx.effect("agent-loop.drivers", move || {
            let disposed = Arc::clone(&disposed);
            Ok::<_, CordisError>(Some(Cleanup::async_fn(move || {
                let disposed = Arc::clone(&disposed);
                async move {
                    disposed.shutdown().await;
                }
            })))
        })?;
        Ok(service)
    }
}

pub trait AgentLoopContextExt {
    fn agent_loop(&self) -> Result<Arc<AgentLoop>, CordisError>;
}

impl AgentLoopContextExt for Context {
    fn agent_loop(&self) -> Result<Arc<AgentLoop>, CordisError> {
        self.service::<AgentLoop>("agentLoop")
    }
}
