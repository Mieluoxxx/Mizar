//! Agent 循环（对应 `NamiDSH/packages/agent-loop`）。
//!
//! Agent 循环本身也只是一个插件。它不知道模型是哪家、有哪些工具，只认四个服务名：
//! `llm`、`tools`、`sessions`、`systemPrompt`。

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cordis::{Context, CordisError, Inject, Service};
use futures::future::join_all;
use mizar_llm::{
    BlockAssembler, ContentBlock, ContentBlockKind, ErrorDiagnostic, FinishReason, GenerateOptions,
    ImageAttachment, LlmContextExt, LlmError, LlmErrorCode, Message, ReasoningEffort, StreamChunk,
    ToDiagnostic, TokenUsage, ToolCall, cordis_error_diagnostic, next_error_trace_id, now_millis,
};
use mizar_llm_retry::{RetryConfig, RetryDecision, collect_attempt, sleep_cancellable};
use mizar_session::{
    ENVIRONMENT_CONTEXT_SOURCE, PersistenceError, Session, SessionEvent, SessionTraceEvent,
    TraceSeverity,
};
use mizar_system_prompt::SystemPromptContextExt;
use mizar_tools::{
    ToolExecution, ToolExecutionMode, ToolResult, ToolRuntime, ToolUpdate, ToolUpdateCallback,
    ToolsContextExt,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use tokio_util::sync::CancellationToken;

pub const EVENT_AGENT_STATUS: &str = "agent/status";
pub const EVENT_AGENT_PREPARE_TURN: &str = "agent/prepare-turn";
pub const EVENT_AGENT_PRE_STEP: &str = "agent/pre-step";
pub const EVENT_AGENT_POST_TOOLS: &str = "agent/post-tools";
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
pub const EVENT_AGENT_TURN_END: &str = "agent/turn-end";
pub const EVENT_AGENT_STEP_START: &str = "agent/step-start";
pub const EVENT_AGENT_STEP_FIRST_TOKEN: &str = "agent/step-first-token";
pub const EVENT_AGENT_STEP_END: &str = "agent/step-end";
pub const EVENT_AGENT_STEER: &str = "agent/steer";
pub const EVENT_AGENT_STEER_RETURNED: &str = "agent/steer-returned";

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

    let text = match cwd {
        Some(cwd) => format!(
            "<environment_context>\n<cwd>{cwd}</cwd>\n<current_date>{date}</current_date>\n</environment_context>"
        ),
        None => format!(
            "<environment_context>\n<current_date>{date}</current_date>\n</environment_context>"
        ),
    };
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

/// 在首轮用户消息落盘前派发（紧随 `<environment_context>` 之后），允许技能等模块按 Turn-0 严格顺序前置注入上下文。
#[derive(Clone)]
pub struct AgentPrepareTurnEvent {
    pub session: Arc<Session>,
    pub turn: u64,
    pub input: String,
    pub cancel: CancellationToken,
}

/// 步前插件可写入的单步请求指令（如强制交接时指定 `tool_choice` 并临时关闭 reasoning）。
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

/// 单步内一次工具调用的执行观测摘要，随 `EVENT_AGENT_POST_TOOLS` 广播给步级后处理插件。
#[derive(Debug, Clone)]
pub struct StepToolOutcome {
    pub call_id: String,
    pub name: String,
    pub arguments: String,
    pub is_error: bool,
    pub blocked: bool,
    pub skip_repeat_count: bool,
    /// 仅在 `is_error == true` 时保留截断后的错误正文摘要，供空转守卫做错误族归一化。
    pub error_summary: Option<String>,
}

/// 当单步所有工具批次执行完毕、结果全部落盘后派发（供 `handoff` 原子封存与步级空转守卫观测）。
#[derive(Clone)]
pub struct AgentPostToolsEvent {
    pub session: Arc<Session>,
    pub turn: u64,
    pub step: usize,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub outcomes: Vec<StepToolOutcome>,
}

/// 当模型调用遭遇上下文窗口溢出或隐性连续截断时发出（`serial` 派发，返回 `Some(true)` 表示已释放空间并允许当前步重试）。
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

/// 用户插话成功入队后广播（在释放队列锁之后），供 `job.wait` 唤醒等待者。
#[derive(Clone)]
pub struct AgentSteerEvent {
    pub session_id: String,
}

/// 回合提前结束（报错、取消、让出或达到步数上限）时退回尚未注入的步间插话，防止用户输入静默丢失。
#[derive(Clone)]
pub struct AgentSteerReturnedEvent {
    pub session: Arc<Session>,
    pub steers: Vec<SteerInput>,
}

#[derive(Clone)]
pub struct AgentToolResultEvent {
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

#[derive(Clone)]
pub struct AgentTurnStartEvent {
    pub session: Arc<Session>,
    pub turn: u64,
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
pub struct AgentTurnEndEvent {
    pub session: Arc<Session>,
    pub turn: u64,
    pub reason: TurnEndReason,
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
    /// 最后一次模型调用的实际起止时间，排除重试退避、会话写入与事件回调。
    pub request_ms: Option<std::ops::Range<u128>>,
    pub ts_ms: u128,
}

#[derive(Debug, Clone)]
pub struct AgentLoopConfig {
    /// 用哪个适配器，默认第一个注册的。
    pub provider: Option<String>,
    pub model: Option<String>,
    /// 单轮最大工具步数上限；默认 `None` 表示不限步数（与 pi / deepseek-harness 一致），
    /// 靠模型自然收敛、重复工具守卫与 `CancellationToken` 控制终止。
    pub max_steps: Option<usize>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub retry: RetryConfig,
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
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    /// 仅供手势解析的可信输入；外部管道数据仍原样进入消息。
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

/// 活跃回合进行中提交的步间插话输入（由 `AgentLoop::steer` 投递）。
#[derive(Debug, Clone)]
pub struct SteerInput {
    pub input: String,
    pub images: Vec<ImageAttachment>,
    pub metadata: Option<Value>,
}

/// 单轮执行收尾报告（供 CLI / 评测精确判定收敛原因与最后一步结果）。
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
    /// 可恢复的原回合号（运行时控制恢复时沿用，不创建新 Turn）。
    pub turn: u64,
    /// 该回合已执行到的最大步数（恢复后步骤号从此续接）。
    pub last_step: usize,
    /// 中断前已写入会话但尚未落盘 `ToolResult` 的悬空工具调用。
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
    #[error("session \"{session_id}\" has no recoverable interrupted turn")]
    NotRecoverable {
        session_id: String,
        trace_id: String,
    },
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
            Self::Persistence { source, trace_id } => {
                source.to_diagnostic().with_trace_id(trace_id.clone())
            }
        }
    }
}

struct ActiveSessionState {
    accepting_steer: bool,
    steers: VecDeque<SteerInput>,
}

struct SessionLockGuard {
    active_sessions: Arc<Mutex<HashMap<String, ActiveSessionState>>>,
    session_id: String,
}

impl SessionLockGuard {
    fn drain_steers(&self) -> Vec<SteerInput> {
        let mut active = self.active_sessions.lock().unwrap();
        active
            .get_mut(&self.session_id)
            .map(|st| st.steers.drain(..).collect())
            .unwrap_or_default()
    }

    /// 原子检查：若存在已接受的 steer 则取出并继续循环；否则立刻关闭 steer 接收窗口（仍保留会话运行锁直至 flush 完成）。
    fn try_finish_or_drain(&self) -> Option<Vec<SteerInput>> {
        let mut active = self.active_sessions.lock().unwrap();
        if let Some(st) = active.get_mut(&self.session_id) {
            if !st.steers.is_empty() {
                return Some(st.steers.drain(..).collect());
            }
            st.accepting_steer = false;
        }
        None
    }

    fn stop_accepting_steer(&self) {
        if let Some(st) = self
            .active_sessions
            .lock()
            .unwrap()
            .get_mut(&self.session_id)
        {
            st.accepting_steer = false;
        }
    }

    fn stop_accepting_and_drain_steers(&self) -> Vec<SteerInput> {
        let mut active = self.active_sessions.lock().unwrap();
        let Some(st) = active.get_mut(&self.session_id) else {
            return Vec::new();
        };
        st.accepting_steer = false;
        st.steers.drain(..).collect()
    }
}

impl Drop for SessionLockGuard {
    fn drop(&mut self) {
        self.active_sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.session_id);
    }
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
    session: Arc<Session>,
    turn: u64,
    reason: TurnEndReason,
}

impl TurnGuard {
    fn set_reason(&mut self, reason: TurnEndReason) {
        self.reason = reason;
    }
}

impl Drop for TurnGuard {
    fn drop(&mut self) {
        // 展开栈时不再调用可能重入或 panic 的事件监听器；独立资源守卫仍会释放。
        if std::thread::panicking() {
            return;
        }
        self.session.append_trace(SessionTraceEvent::TurnEnd {
            turn: self.turn,
            reason: self.reason.as_str().to_string(),
        });
        self.ctx.emit(
            EVENT_AGENT_TURN_END,
            AgentTurnEndEvent {
                session: Arc::clone(&self.session),
                turn: self.turn,
                reason: self.reason.clone(),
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
    has_visible_output: bool,
    has_tool_calls: bool,
    first_token_emitted: bool,
    tool_drafts: BTreeMap<usize, ToolDraft>,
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
                progress.has_visible_output = true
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
            } if !text.is_empty() => progress.has_visible_output = true,
            StreamChunk::BlockEnd {
                block: ContentBlock::Reasoning { text },
                ..
            } if !text.is_empty() => progress.saw_reasoning_delta = true,
            StreamChunk::BlockStart {
                index,
                kind: ContentBlockKind::ToolCall,
            } => {
                progress.has_tool_calls = true;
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
            StreamChunk::ReasoningDelta { text, .. }
            | StreamChunk::ReasoningSummaryDelta { text, .. } => self.ctx.emit(
                EVENT_AGENT_REASONING_DELTA,
                AgentReasoningDeltaEvent {
                    summary: matches!(chunk, StreamChunk::ReasoningSummaryDelta { .. }),
                    session: Arc::clone(&self.session),
                    text: text.clone(),
                    ts_ms,
                },
            ),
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
                    // 块索引会跨步复用，临时标识必须限定在本会话的当前步骤。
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
        // 展开栈时不再调用可能重入或 panic 的事件监听器；独立资源守卫仍会释放。
        if std::thread::panicking() {
            return;
        }
        // 用量是本次请求的累计快照，只有最终尝试才能计入本步。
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

enum TurnMode {
    New(String),
    Resume,
}

const RESUME_INTERRUPTED_REMINDER: &str = "<system-reminder>当前回合因意外中断已由运行时恢复，沿用原 turn 与已提交的工具结果；中断时尚未完成的内容未写入上下文。请直接从现有进度继续完成原任务，避免重复执行有副作用的操作（如写入/修改文件、变更命令、外部请求等）；若无法确认某项操作在中断前是否已生效，请先通过只读方式核实当前状态，再决定是否重试。</system-reminder>";

pub struct AgentLoop {
    ctx: Context,
    config: AgentLoopConfig,
    active_sessions: Arc<Mutex<HashMap<String, ActiveSessionState>>>,
    active_tool_cancels: Arc<Mutex<HashMap<(String, String), CancellationToken>>>,
    short_cutoffs_by_session: Arc<Mutex<HashMap<String, usize>>>,
}

impl AgentLoop {
    fn lock_session(&self, session_id: &str) -> Result<SessionLockGuard, AgentError> {
        let mut active = self.active_sessions.lock().unwrap();
        if active.contains_key(session_id) {
            return Err(AgentError::session_busy(session_id));
        }
        active.insert(
            session_id.to_string(),
            ActiveSessionState {
                accepting_steer: true,
                steers: VecDeque::new(),
            },
        );
        Ok(SessionLockGuard {
            active_sessions: Arc::clone(&self.active_sessions),
            session_id: session_id.to_string(),
        })
    }

    /// 等待类工具先订阅插话事件，再复查队列以覆盖订阅前已入队的消息。
    pub fn has_pending_steer(&self, session_id: &str) -> bool {
        self.active_sessions
            .lock()
            .unwrap()
            .get(session_id)
            .is_some_and(|s| !s.steers.is_empty())
    }

    /// 向正在执行的会话投递步间插话消息；仅当会话活跃且尚未进入收尾阶段时返回 `true`。
    pub fn steer(&self, session_id: &str, msg: SteerInput) -> bool {
        let mut active = self.active_sessions.lock().unwrap();
        let Some(state) = active.get_mut(session_id) else {
            return false;
        };
        if !state.accepting_steer {
            return false;
        }
        state.steers.push_back(msg);
        drop(active);
        self.ctx.emit(
            EVENT_AGENT_STEER,
            AgentSteerEvent {
                session_id: session_id.to_string(),
            },
        );
        true
    }

    /// 精准取消单个正在执行的工具调用（不影响同批次其他并行工具或整轮会话）。
    pub fn cancel_tool_call(&self, session_id: &str, tool_call_id: &str) -> bool {
        let map = self.active_tool_cancels.lock().unwrap();
        let Some(token) = map.get(&(session_id.to_owned(), tool_call_id.to_owned())) else {
            return false;
        };
        token.cancel();
        true
    }

    /// 检查会话末尾是否处于「意外中断且可恢复」状态。
    ///
    /// 仅当最后一轮以 `error` 结束或进程异常退出留下未闭合 `TurnStart`，且可见历史仍保留
    /// 待推进上下文（用户输入、已提交工具结果或待核实的悬空工具调用）时返回 `Some`。
    pub fn inspect_recoverable_turn(session: &Session) -> Option<RecoverableTurn> {
        session.with_visible_projection(|log, visible_indices, _, _, _| {
            let mut last_turn_start: Option<(usize, u64)> = None;
            for (idx, entry) in log.iter().enumerate() {
                if let SessionEvent::Trace {
                    detail: SessionTraceEvent::TurnStart { turn },
                } = &entry.event
                {
                    last_turn_start = Some((idx, *turn));
                }
            }
            let (start_idx, turn) = last_turn_start?;

            let mut last_turn_end_reason: Option<&str> = None;
            let mut last_step = 0usize;
            let mut has_turn_user_input = false;
            for entry in &log[start_idx + 1..] {
                match &entry.event {
                    SessionEvent::User { .. } => {
                        has_turn_user_input = true;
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

            if !has_turn_user_input {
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

    /// 跑一次：用户输入 → [调模型 → 有工具调用就执行 → 结果写回会话 → 再调模型] → 最终回答。
    /// 过程中发出 `agent/*` 事件，网页端、TUI 和轨迹检测插件靠它们拿到实时流和生命周期边界。
    pub async fn run(
        &self,
        session: Arc<Session>,
        input: impl Into<String>,
        cancel: CancellationToken,
    ) -> Result<String, AgentError> {
        self.run_with_options(session, input, cancel, RunOptions::default())
            .await
    }

    /// 与 [`Self::run`] 相同，但允许在单次调用时覆盖 `provider`、`model`、`reasoning_effort` 等参数。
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

    /// 执行一轮对话并返回完整收尾报告（含终止原因与最后一步结果），供无头模式判定退出码。
    pub async fn run_with_report(
        &self,
        session: Arc<Session>,
        input: impl Into<String>,
        cancel: CancellationToken,
        options: RunOptions,
    ) -> Result<TurnRunReport, AgentError> {
        self.execute_turn(session, TurnMode::New(input.into()), cancel, options)
            .await
    }

    /// 运行时恢复控制：沿用意外中断的原 `turn` 与既有上下文继续推进，不插入用户消息也不创建新 Turn。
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

    /// 运行时恢复控制并返回完整收尾报告。
    pub async fn resume_turn_with_report(
        &self,
        session: Arc<Session>,
        cancel: CancellationToken,
        options: RunOptions,
    ) -> Result<TurnRunReport, AgentError> {
        self.execute_turn(session, TurnMode::Resume, cancel, options)
            .await
    }

    async fn execute_turn(
        &self,
        session: Arc<Session>,
        mode: TurnMode,
        cancel: CancellationToken,
        options: RunOptions,
    ) -> Result<TurnRunReport, AgentError> {
        let session_lock = self.lock_session(&session.id)?;
        let res = self
            .run_turn_locked(Arc::clone(&session), mode, cancel, options, &session_lock)
            .await;
        let returned_steers = session_lock.stop_accepting_and_drain_steers();
        if !returned_steers.is_empty() {
            self.ctx.emit(
                EVENT_AGENT_STEER_RETURNED,
                AgentSteerReturnedEvent {
                    session: Arc::clone(&session),
                    steers: returned_steers,
                },
            );
        }
        let flush_res = session.flush_async().await;
        let final_res = match (res, flush_res) {
            (Ok(report), Ok(())) => Ok(report),
            (Ok(_), Err(err)) => Err(AgentError::from(err)),
            (Err(err), _) => Err(err),
        };
        if let Err(ref err) = final_res {
            let diag = err
                .to_diagnostic()
                .with_ctx("sessionId", session.id.clone());
            let logger = self.ctx.logger_named("agent-loop");
            if err.is_cancelled() {
                logger.debug(diag.format_for_log());
            } else {
                logger.error(diag.format_for_log());
            }
        }
        final_res
    }

    async fn run_turn_locked(
        &self,
        session: Arc<Session>,
        mode: TurnMode,
        cancel: CancellationToken,
        options: RunOptions,
        session_lock: &SessionLockGuard,
    ) -> Result<TurnRunReport, AgentError> {
        let llm = self.ctx.llm()?;
        let tools = self.ctx.tools()?;
        let system_prompt = self.ctx.system_prompt()?;

        let provider = options.provider.or_else(|| self.config.provider.clone());
        let model = options.model.or_else(|| self.config.model.clone());
        let max_steps = options
            .max_steps
            .or(self.config.max_steps)
            .map(|n| n.max(1));
        let max_tokens = options.max_tokens.or(self.config.max_tokens);
        let temperature = options.temperature.or(self.config.temperature);
        let reasoning_effort = options.reasoning_effort.or(self.config.reasoning_effort);

        let (turn, base_step, is_resume, mut turn_guard) = match mode {
            TurnMode::New(input_text) => {
                let turn = session.next_turn();
                session.append_trace(SessionTraceEvent::TurnStart { turn });
                self.ctx.emit(
                    EVENT_AGENT_TURN_START,
                    AgentTurnStartEvent {
                        session: Arc::clone(&session),
                        turn,
                        ts_ms: now_millis(),
                    },
                );
                let turn_guard = TurnGuard {
                    ctx: self.ctx.clone(),
                    session: Arc::clone(&session),
                    turn,
                    reason: TurnEndReason::Cancelled,
                };
                ensure_environment_context(&session);
                let _ = self
                    .ctx
                    .serial::<AgentPrepareTurnEvent, ()>(
                        EVENT_AGENT_PREPARE_TURN,
                        AgentPrepareTurnEvent {
                            session: Arc::clone(&session),
                            turn,
                            input: options.prepare_input.unwrap_or_else(|| input_text.clone()),
                            cancel: cancel.clone(),
                        },
                    )
                    .await;
                if cancel.is_cancelled() {
                    return Err(AgentError::Llm(LlmError::cancelled()));
                }
                self.record_turn_input(
                    &session,
                    turn,
                    &provider,
                    &model,
                    SteerInput {
                        input: input_text,
                        images: options.images,
                        metadata: options.metadata,
                    },
                    false,
                );
                (turn, 0usize, false, turn_guard)
            }
            TurnMode::Resume => {
                let recovery = Self::inspect_recoverable_turn(&session)
                    .ok_or_else(|| AgentError::not_recoverable(&session.id))?;
                let turn = recovery.turn;
                let turn_guard = TurnGuard {
                    ctx: self.ctx.clone(),
                    session: Arc::clone(&session),
                    turn,
                    reason: TurnEndReason::Cancelled,
                };
                if cancel.is_cancelled() {
                    return Err(AgentError::Llm(LlmError::cancelled()));
                }
                ensure_environment_context(&session);
                // 若上次进程/循环在工具执行中途崩溃，绝不自动重放未确认的工具调用；
                // 为悬空调用写入明确诊断结果，交由模型先核实当前状态再决定是否重试。
                for pending in &recovery.unconfirmed_tool_calls {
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
                    self.record_tool_result(
                        &session,
                        pending,
                        ToolResult::from_diagnostic(diag),
                        None,
                    );
                }
                (turn, recovery.last_step, true, turn_guard)
            }
        };
        self.ctx.emit(
            EVENT_AGENT_STATUS,
            AgentStatusEvent {
                session: Arc::clone(&session),
                status: AgentStatus::Busy,
            },
        );

        let prompt_provider = provider.clone().or_else(|| llm.default_provider());
        let prompt_model = llm
            .model_route(provider.as_deref(), model.as_deref())
            .and_then(|route| route.model.map(|m| m.id))
            .or_else(|| model.clone());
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
                turn_guard.set_reason(TurnEndReason::Cancelled);
                return Err(AgentError::Llm(LlmError::cancelled()));
            }
            let step_directives = Arc::new(Mutex::new(StepDirectives::default()));
            let _ = self
                .ctx
                .serial::<AgentPreStepEvent, ()>(
                    EVENT_AGENT_PRE_STEP,
                    AgentPreStepEvent {
                        session: Arc::clone(&session),
                        turn,
                        step,
                        provider: provider.clone(),
                        model: model.clone(),
                        directives: Arc::clone(&step_directives),
                        cancel: cancel.clone(),
                    },
                )
                .await;
            let step_directives = step_directives.lock().unwrap().clone();
            if cancel.is_cancelled() {
                turn_guard.set_reason(TurnEndReason::Cancelled);
                return Err(AgentError::Llm(LlmError::cancelled()));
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
                    provider: provider.clone(),
                    model: model.clone(),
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
                provider: provider.clone(),
                model: model.clone(),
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
            let (usage, finish_reason, blocks, replay, text, calls) = 'attempt: loop {
                // 重试也消耗请求预算，但沿用原步骤的事件编号。
                requests += 1;
                let landing = requests >= 2 && max_steps == Some(requests);
                let final_attempt =
                    step_retries == retry.max_retries || max_steps == Some(requests);
                let mut messages = Vec::with_capacity(history.messages().len() + 1);
                messages.push(
                    Message::System {
                        content: if final_attempt {
                            std::mem::take(&mut prompt_text)
                        } else {
                            prompt_text.clone()
                        },
                    }
                    .into(),
                );
                messages.extend_from_slice(history.messages());
                // 仅追加到请求副本，既不污染历史，也不改动工具声明和前缀。
                if is_resume && steps_executed == 1 {
                    messages.push(Message::user(RESUME_INTERRUPTED_REMINDER).into());
                }
                if landing {
                    messages.push(Message::user("<system-reminder>预算已到，停止工具调用。请输出可续跑的阶段性交接总结：已完成、当前停点、未尽事项及下一步。</system-reminder>").into());
                } else if max_steps.is_some_and(|limit| limit >= 3 && requests == limit - 1) {
                    messages.push(Message::user("<system-reminder>这是本轮最后一次可调用工具的机会。请合并必要调用，下一步只能总结。</system-reminder>").into());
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
                    tools: if final_attempt {
                        std::mem::take(&mut tool_list)
                    } else {
                        tool_list.clone()
                    },
                    model: model.clone(),
                    provider: provider.clone(),
                    system: None,
                    supports_images: None,
                    max_tokens,
                    temperature,
                    reasoning_effort: effective_reasoning,
                    headers: Vec::new(),
                    session_id: Some(session.id.clone()),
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
                        LlmError::transport("model returned empty response")
                            .with_http_hints(response_hints),
                    );
                }
                if let Some(err) = &mut error
                    && err.code == LlmErrorCode::EmptyResponse
                {
                    err.code = LlmErrorCode::Transport;
                }
                let can_replay = !cancel.is_cancelled()
                    && !progress.has_visible_output
                    && !progress.has_tool_calls
                    && !final_attempt
                    && (!progress.saw_reasoning_delta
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
                let next = if can_replay
                    && !recovered_overflow
                    && overflow_recoveries_this_turn < 3
                    && let Some(delay) = overflow_delay
                    // 压缩可能立即调用同一网关，等待应从收到溢出响应开始。
                    && (delay.is_zero() || sleep_cancellable(delay, &cancel).await.is_ok())
                    && self
                        .ctx
                        .serial::<AgentContextOverflowEvent, bool>(
                            EVENT_AGENT_CONTEXT_OVERFLOW,
                            AgentContextOverflowEvent {
                                session: Arc::clone(&session),
                                turn,
                                step,
                                provider: provider.clone(),
                                model: model.clone(),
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
                    // 压缩会改变可见历史并重置工具激活态，系统提示与声明工具必须同步自同一轮压缩之后刷新。
                    prompt_text = build_prompt();
                    history.refresh(&session);
                    tool_list = tools.list_declared(Some(&session.id));
                    declared_names = tool_list.iter().map(|t| t.name.clone()).collect();
                    Some((Duration::ZERO, "context_window_exceeded"))
                } else if can_replay
                    && let Some(err) = &error
                    && let RetryDecision::Wait(delay) = retry.decide(err, step_retries)
                {
                    // 普通重试复用同一步的冻结快照，步间插话只在下一步生效。
                    Some((delay, err.code.as_str()))
                } else {
                    None
                };
                if let Some((delay, reason)) = next {
                    step_retries += 1;
                    if progress.saw_reasoning_delta {
                        mid_thinking_retries += 1;
                    }
                    step_guard.retry(
                        step_retries,
                        retry.max_retries,
                        delay,
                        reason,
                        progress.saw_reasoning_delta,
                    );
                    sleep_cancellable(delay, &cancel).await?;
                    continue 'attempt;
                }
                if cancel.is_cancelled() {
                    error = Some(LlmError::cancelled());
                }
                if let Some(err) = error {
                    if err.code == LlmErrorCode::Cancelled {
                        // 中断时尚未生成完整的内容不写入会话上下文，保证空 Enter 恢复时上下文干净一致。
                        step_guard.finish(StepOutcome::Cancelled, usage);
                        turn_guard.set_reason(TurnEndReason::Cancelled);
                    } else {
                        let message = err.to_string();
                        step_guard.finish(
                            StepOutcome::Error {
                                message: message.clone(),
                            },
                            usage,
                        );
                        turn_guard.set_reason(TurnEndReason::Error { message });
                    }
                    return Err(err.into());
                }
                consecutive_short_cutoffs = if short_cutoff {
                    consecutive_short_cutoffs + 1
                } else {
                    0
                };
                self.set_short_cutoffs(&session.id, consecutive_short_cutoffs);
                // 只有增量而没有闭块的协议会由组装器补全标识，调用顺序与块索引一致。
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
                // 不持久化被拒绝的工具块及其协议回放，避免下一轮缺少配对结果。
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
                if let Some(steers) = session_lock.try_finish_or_drain() {
                    for steer in steers {
                        self.record_turn_input(&session, turn, &provider, &model, steer, true);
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
                                outcomes: Vec::new(),
                            },
                        )
                        .await;

                    if exhausted {
                        break text;
                    }
                    continue;
                }
                let reason = if is_truncated {
                    TurnEndReason::Truncated
                } else {
                    TurnEndReason::Completed
                };
                turn_guard.set_reason(reason.clone());
                return Ok(TurnRunReport {
                    text,
                    reason,
                    last_step_outcome,
                    steps: steps_executed,
                    usage: turn_usage,
                });
            }

            let mut yielded = false;
            let mut step_outcomes = Vec::with_capacity(calls.len());
            let batches = partition_tool_batches(&tools, calls);
            for (batch_idx, batch) in batches.iter().enumerate() {
                if cancel.is_cancelled() {
                    self.cancel_pending_tool_calls(&session, &batches[batch_idx..]);
                    turn_guard.set_reason(TurnEndReason::Cancelled);
                    return Err(AgentError::Llm(LlmError::cancelled()));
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
                break text;
            }
            if yielded {
                session_lock.stop_accepting_steer();
                turn_guard.set_reason(TurnEndReason::Yielded);
                return Ok(TurnRunReport {
                    text,
                    reason: TurnEndReason::Yielded,
                    last_step_outcome,
                    steps: steps_executed,
                    usage: turn_usage,
                });
            }

            for steer in session_lock.drain_steers() {
                self.record_turn_input(&session, turn, &provider, &model, steer, true);
            }
        };

        session_lock.stop_accepting_steer();
        turn_guard.set_reason(TurnEndReason::MaxSteps);
        let msg = format!(
            "（已达到 max_steps={} 上限并停止，当前进度已保留，发送「继续」可获得新一轮预算继续推进）",
            max_steps.unwrap_or(steps_executed)
        );
        session.append_trace(SessionTraceEvent::TurnNotice {
            turn,
            severity: TraceSeverity::Warn,
            text: msg,
        });
        Ok(TurnRunReport {
            text: final_text,
            reason: TurnEndReason::MaxSteps,
            last_step_outcome,
            steps: steps_executed,
            usage: turn_usage,
        })
    }

    fn set_short_cutoffs(&self, session_id: &str, count: usize) {
        let mut map = self.short_cutoffs_by_session.lock().unwrap();
        if count == 0 {
            map.remove(session_id);
        } else {
            map.insert(session_id.to_owned(), count);
        }
    }

    fn record_turn_input(
        &self,
        session: &Arc<Session>,
        turn: u64,
        provider: &Option<String>,
        model: &Option<String>,
        input: SteerInput,
        is_steer: bool,
    ) {
        let metadata = input.metadata.clone();
        let text = input.input.clone();
        let seq = session.append_returning_seq(SessionEvent::user_with_metadata(
            input.input,
            input.images,
            input.metadata,
        ));
        self.ctx.emit(
            EVENT_AGENT_TURN_INPUT,
            AgentTurnInputEvent {
                session: Arc::clone(session),
                turn,
                seq,
                text,
                is_steer,
                metadata,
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
                // 直调工具必须在当前请求实际公布的 allowlist 内，防止绕过按需暴露直接调用隐藏/未激活工具。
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
                    // 畸形工具参数不再吞成 `{}`，直接返回校验错误供模型自我修正重试。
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
        let cutoffs = Arc::new(Mutex::new(HashMap::new()));
        let cleanup = Arc::clone(&cutoffs);
        ctx.on(
            mizar_session::EVENT_SESSION_UNLOADED,
            move |ev: &mizar_session::SessionUnloadedPayload| {
                let sid = &ev.session_id;
                cleanup.lock().unwrap().remove(sid);
            },
        )?;
        Ok(Arc::new(Self {
            ctx: ctx.clone(),
            config,
            active_sessions: Arc::new(Mutex::new(HashMap::new())),
            active_tool_cancels: Arc::new(Mutex::new(HashMap::new())),
            short_cutoffs_by_session: cutoffs,
        }))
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
