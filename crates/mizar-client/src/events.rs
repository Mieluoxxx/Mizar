use std::sync::{Arc, RwLock};
use std::time::Duration;

use cordis::{Context, CordisError, DisposableHandle, LogLevel, LogRecord};
use mizar_agent_loop::{
    AgentInboxClaimedEvent, AgentInboxDeferredEvent, AgentInboxDiscardedEvent,
    AgentInboxInsertedEvent, AgentReasoningDeltaEvent, AgentRetryEvent, AgentStatus,
    AgentStatusEvent, AgentStepEndEvent, AgentStepFirstTokenEvent, AgentStepStartEvent,
    AgentTextDeltaEvent, AgentToolCallDraftEvent, AgentToolCallDraftIdEvent, AgentToolCallEvent,
    AgentToolResultEvent, AgentToolUpdateEvent, AgentTurnEndEvent, AgentTurnInputEvent,
    AgentTurnStartEvent, AgentUsageEvent, EVENT_AGENT_INBOX_CLAIMED, EVENT_AGENT_INBOX_DEFERRED,
    EVENT_AGENT_INBOX_DISCARDED, EVENT_AGENT_INBOX_INSERTED, EVENT_AGENT_REASONING_DELTA,
    EVENT_AGENT_RETRY, EVENT_AGENT_STATUS, EVENT_AGENT_STEP_END, EVENT_AGENT_STEP_FIRST_TOKEN,
    EVENT_AGENT_STEP_START, EVENT_AGENT_TEXT_DELTA, EVENT_AGENT_TOOL_CALL,
    EVENT_AGENT_TOOL_CALL_DRAFT, EVENT_AGENT_TOOL_CALL_DRAFT_ID, EVENT_AGENT_TOOL_RESULT,
    EVENT_AGENT_TOOL_UPDATE, EVENT_AGENT_TURN_END, EVENT_AGENT_TURN_INPUT, EVENT_AGENT_TURN_START,
    EVENT_AGENT_USAGE, StepOutcome, TurnEndReason,
};
use mizar_agent_spine::{
    EVENT_HANDOFF_END, EVENT_HANDOFF_PROGRESS, EVENT_HANDOFF_START, HandoffEndEvent,
    HandoffProgressEvent, HandoffStartEvent, HandoffTrigger,
};
use mizar_client_core::{
    ClientEvent, UiAgentStatus, UiLogLevel, UiLogRecord, UiStepOutcome, UiTurnEndReason,
};
use mizar_llm::ImageAttachment;
use mizar_session::{
    ENVIRONMENT_CONTEXT_SOURCE, EVENT_SESSION_EVENT, EVENT_SESSION_TITLE_UPDATED,
    EVENT_SESSION_UNLOADED, SessionEvent, SessionEventPayload, SessionTitleUpdatedPayload,
    SessionUnloadedPayload,
};
use mizar_trajectory::{EVENT_TRAJECTORY_ANOMALY, TrajectoryAnomalyEvent};
use thiserror::Error;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Error)]
pub enum WaitServicesError {
    #[error("等待核心服务（agentLoop / sessions / llm）超时")]
    Timeout,
    #[error("等待核心服务探针通道提前关闭")]
    ProbeDropped,
    #[error(transparent)]
    Cordis(#[from] CordisError),
}

pub fn to_ui_status(status: AgentStatus) -> UiAgentStatus {
    match status {
        AgentStatus::Busy => UiAgentStatus::Busy,
        AgentStatus::Idle => UiAgentStatus::Idle,
    }
}

pub fn to_ui_turn_end_reason(reason: TurnEndReason) -> UiTurnEndReason {
    match reason {
        TurnEndReason::Completed => UiTurnEndReason::Completed,
        TurnEndReason::Yielded => UiTurnEndReason::Yielded,
        TurnEndReason::Truncated => UiTurnEndReason::Truncated,
        TurnEndReason::MaxSteps => UiTurnEndReason::MaxSteps,
        TurnEndReason::Cancelled => UiTurnEndReason::Cancelled,
        TurnEndReason::Error { message } => UiTurnEndReason::Error { message },
    }
}

pub fn to_ui_step_outcome(outcome: &StepOutcome) -> UiStepOutcome {
    match outcome {
        StepOutcome::Completed => UiStepOutcome::Completed,
        StepOutcome::ToolCalls => UiStepOutcome::ToolCalls,
        StepOutcome::MaxTokens => UiStepOutcome::MaxTokens,
        StepOutcome::Cancelled => UiStepOutcome::Cancelled,
        StepOutcome::Error { message } => UiStepOutcome::Error {
            message: message.clone(),
        },
    }
}

pub fn to_ui_log_record(record: &LogRecord) -> UiLogRecord {
    let level = match record.level {
        LogLevel::Silent => UiLogLevel::Silent,
        LogLevel::Error => UiLogLevel::Error,
        LogLevel::Warn => UiLogLevel::Warn,
        LogLevel::Info => UiLogLevel::Info,
        LogLevel::Debug => UiLogLevel::Debug,
    };
    UiLogRecord {
        level,
        name: record.name.clone(),
        message: record.message.clone(),
    }
}

#[derive(Debug, Clone)]
pub enum LoopClientMsg {
    Bus(ClientEvent),
    Task {
        run_id: u64,
        session_id: String,
        event: ClientEvent,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveTaskKind {
    AgentRun,
    LocalBash,
    ManualHandoff,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingPrompt {
    pub text: String,
    pub images: Vec<ImageAttachment>,
}

impl PendingPrompt {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            images: Vec::new(),
        }
    }

    pub fn with_images(text: impl Into<String>, images: Vec<ImageAttachment>) -> Self {
        Self {
            text: text.into(),
            images,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ActiveTask {
    pub run_id: u64,
    pub session_id: String,
    pub kind: ActiveTaskKind,
    pub cancel: CancellationToken,
    pub user_cancelled: bool,
}

#[derive(Debug, Default)]
pub struct RunController {
    pub next_run_id: u64,
    pub active: Option<ActiveTask>,
}

impl RunController {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn start(&mut self, session_id: String, kind: ActiveTaskKind) -> (u64, CancellationToken) {
        self.abort_for_session_switch();
        self.next_run_id = self.next_run_id.wrapping_add(1).max(1);
        let run_id = self.next_run_id;
        let cancel = CancellationToken::new();
        self.active = Some(ActiveTask {
            run_id,
            session_id,
            kind,
            cancel: cancel.clone(),
            user_cancelled: false,
        });
        (run_id, cancel)
    }

    pub fn cancel_active(&mut self) {
        if let Some(task) = self.active.as_mut() {
            task.user_cancelled = true;
            task.cancel.cancel();
        }
    }

    pub fn abort_for_session_switch(&mut self) {
        if let Some(prev) = self.active.take() {
            prev.cancel.cancel();
        }
    }

    pub fn is_current(&self, run_id: u64, msg_session_id: &str, current_session_id: &str) -> bool {
        self.active.as_ref().is_some_and(|cur| {
            cur.run_id == run_id
                && cur.session_id == msg_session_id
                && msg_session_id == current_session_id
        })
    }

    pub fn cancel_token(&self) -> Option<&CancellationToken> {
        self.active.as_ref().map(|t| &t.cancel)
    }

    pub fn active_task(&self) -> Option<&ActiveTask> {
        self.active.as_ref()
    }

    pub fn finish_if_current(
        &mut self,
        run_id: Option<u64>,
        msg_session_id: Option<&str>,
        current_session_id: &str,
        expected_kind: ActiveTaskKind,
    ) -> Option<ActiveTask> {
        let Some(cur) = self.active.as_ref() else {
            return (run_id.is_none()).then(|| ActiveTask {
                run_id: 0,
                session_id: current_session_id.to_string(),
                kind: expected_kind,
                cancel: CancellationToken::new(),
                user_cancelled: false,
            });
        };
        if run_id.is_some_and(|rid| cur.run_id != rid)
            || msg_session_id.is_some_and(|sid| sid != cur.session_id || sid != current_session_id)
            || cur.kind != expected_kind
        {
            return None;
        }
        self.active.take()
    }
}

pub fn subscribe_session_events(
    ctx: &Context,
    session_id_rx: Arc<RwLock<String>>,
    tx: mpsc::UnboundedSender<ClientEvent>,
) -> Result<Vec<DisposableHandle>, CordisError> {
    subscribe_session_events_into(ctx, session_id_rx, move |ev| {
        let _ = tx.send(ev);
    })
}

pub fn subscribe_inbox_events_into<F>(
    ctx: &Context,
    send: F,
) -> Result<Vec<DisposableHandle>, CordisError>
where
    F: Fn(ClientEvent) + Clone + Send + Sync + 'static,
{
    let mut handles = Vec::with_capacity(5);

    let s = send.clone();
    handles.push(ctx.on(
        EVENT_AGENT_INBOX_INSERTED,
        move |ev: &AgentInboxInsertedEvent| {
            s(ClientEvent::InboxInserted {
                session_id: ev.session_id.clone(),
                message_id: ev.message_id.clone(),
                source: match &ev.source {
                    mizar_agent_loop::MessageSource::User => {
                        mizar_client_core::types::InboxSource::User(ev.preview.clone())
                    }
                    mizar_agent_loop::MessageSource::Plugin { kind, summary } => {
                        mizar_client_core::types::InboxSource::Plugin {
                            kind: kind.clone(),
                            summary: summary.clone(),
                        }
                    }
                },
                next_step: ev.lane == mizar_agent_loop::InboxLane::NextStep,
            });
        },
    )?);

    let s = send.clone();
    handles.push(ctx.on(
        EVENT_AGENT_INBOX_DEFERRED,
        move |ev: &AgentInboxDeferredEvent| {
            s(ClientEvent::InboxDeferred {
                session_id: ev.session_id.clone(),
                message_ids: ev.message_ids.clone(),
            });
        },
    )?);

    let s = send.clone();
    handles.push(ctx.on(
        EVENT_AGENT_INBOX_CLAIMED,
        move |ev: &AgentInboxClaimedEvent| {
            s(ClientEvent::InboxClaimed {
                session_id: ev.session_id.clone(),
                message_id: ev.message_id.clone(),
            });
        },
    )?);

    let s = send.clone();
    handles.push(ctx.on(
        EVENT_AGENT_INBOX_DISCARDED,
        move |ev: &AgentInboxDiscardedEvent| {
            s(ClientEvent::InboxDiscarded {
                session_id: ev.session_id.clone(),
                message_ids: ev.message_ids.clone(),
            });
        },
    )?);

    handles.push(ctx.on(
        EVENT_SESSION_UNLOADED,
        move |ev: &SessionUnloadedPayload| {
            send(ClientEvent::SessionUnloaded {
                session_id: ev.session_id.clone(),
            });
        },
    )?);

    Ok(handles)
}

struct SessionForwarder<'a, F> {
    ctx: &'a Context,
    active_session: Arc<RwLock<String>>,
    send: F,
    handles: Vec<DisposableHandle>,
}

impl<F: Fn(ClientEvent) + Clone + Send + Sync + 'static> SessionForwarder<'_, F> {
    fn on<E: 'static>(
        &mut self,
        event: &str,
        session_id: fn(&E) -> &str,
        map: impl Fn(&E) -> ClientEvent + Send + Sync + 'static,
    ) -> Result<(), CordisError> {
        let active = Arc::clone(&self.active_session);
        let send = self.send.clone();
        self.handles.push(self.ctx.on(event, move |ev: &E| {
            if *active.read().unwrap() == session_id(ev) {
                send(map(ev));
            }
        })?);
        Ok(())
    }

    fn on_some<E: 'static>(
        &mut self,
        event: &str,
        session_id: fn(&E) -> &str,
        map: impl Fn(&E) -> Option<ClientEvent> + Send + Sync + 'static,
    ) -> Result<(), CordisError> {
        let active = Arc::clone(&self.active_session);
        let send = self.send.clone();
        self.handles.push(self.ctx.on(event, move |ev: &E| {
            if *active.read().unwrap() == session_id(ev)
                && let Some(mapped) = map(ev)
            {
                send(mapped);
            }
        })?);
        Ok(())
    }
}

pub fn subscribe_session_events_into<F>(
    ctx: &Context,
    session_id_rx: Arc<RwLock<String>>,
    send: F,
) -> Result<Vec<DisposableHandle>, CordisError>
where
    F: Fn(ClientEvent) + Clone + Send + Sync + 'static,
{
    let mut sub = SessionForwarder {
        ctx,
        active_session: session_id_rx,
        send,
        handles: Vec::with_capacity(20),
    };

    sub.on(
        EVENT_AGENT_STATUS,
        |ev: &AgentStatusEvent| &ev.session.id,
        |ev| ClientEvent::Status(to_ui_status(ev.status)),
    )?;
    sub.on(
        EVENT_AGENT_TURN_START,
        |ev: &AgentTurnStartEvent| &ev.session.id,
        |ev| ClientEvent::TurnStart {
            turn: ev.turn,
            wake_source: ev.wake_source.clone(),
        },
    )?;
    sub.on(
        EVENT_AGENT_TURN_INPUT,
        |ev: &AgentTurnInputEvent| &ev.session.id,
        |ev| ClientEvent::UserInput {
            text: ev.text.clone(),
            is_steer: ev.is_steer,
        },
    )?;
    sub.on_some(
        EVENT_SESSION_EVENT,
        |ev: &SessionEventPayload| &ev.session.id,
        |ev| match &ev.entry.event {
            SessionEvent::ContextNotice { source, text, .. }
                if source != ENVIRONMENT_CONTEXT_SOURCE =>
            {
                Some(ClientEvent::ContextNotice {
                    source: source.clone(),
                    text: text.clone(),
                })
            }
            _ => None,
        },
    )?;
    sub.on(
        EVENT_AGENT_TURN_END,
        |ev: &AgentTurnEndEvent| &ev.session.id,
        |ev| ClientEvent::TurnEnd {
            can_resume: ev.can_resume,
            reason: to_ui_turn_end_reason(ev.reason.clone()),
        },
    )?;
    sub.on(
        EVENT_AGENT_STEP_START,
        |ev: &AgentStepStartEvent| &ev.session.id,
        |ev| ClientEvent::StepStart {
            provider: ev.provider.clone(),
            model: ev.model.clone(),
            ts_ms: ev.ts_ms,
        },
    )?;
    sub.on(
        EVENT_AGENT_RETRY,
        |ev: &AgentRetryEvent| &ev.session.id,
        |ev| ClientEvent::StepRetrying {
            step: ev.step,
            attempt: ev.attempt,
            max_attempts: ev.max_attempts,
            delay_ms: ev.delay_ms,
            reason: ev.reason.clone(),
            reset_draft: ev.reset_draft,
            ts_ms: ev.ts_ms,
        },
    )?;
    sub.on(
        EVENT_AGENT_STEP_FIRST_TOKEN,
        |ev: &AgentStepFirstTokenEvent| &ev.session.id,
        |ev| ClientEvent::FirstToken { ts_ms: ev.ts_ms },
    )?;
    sub.on(
        EVENT_AGENT_STEP_END,
        |ev: &AgentStepEndEvent| &ev.session.id,
        |ev| ClientEvent::StepEnd {
            step: ev.step,
            ts_ms: ev.ts_ms,
            outcome: to_ui_step_outcome(&ev.outcome),
            request_ms: ev.request_ms.clone(),
            usage: ev.usage,
        },
    )?;
    sub.on(
        EVENT_AGENT_TEXT_DELTA,
        |ev: &AgentTextDeltaEvent| &ev.session.id,
        |ev| ClientEvent::TextDelta {
            text: ev.text.clone(),
            ts_ms: ev.ts_ms,
        },
    )?;
    sub.on(
        EVENT_AGENT_REASONING_DELTA,
        |ev: &AgentReasoningDeltaEvent| &ev.session.id,
        |ev| ClientEvent::ReasoningDelta {
            summary: ev.summary,
            text: ev.text.clone(),
            ts_ms: ev.ts_ms,
        },
    )?;
    sub.on(
        EVENT_AGENT_TOOL_CALL_DRAFT,
        |ev: &AgentToolCallDraftEvent| &ev.session.id,
        |ev| ClientEvent::ToolCallDraft {
            call_id: ev.call_id.clone(),
            name: ev.name.clone(),
            arguments_delta: ev.arguments_delta.clone(),
            ts_ms: ev.ts_ms,
        },
    )?;
    sub.on(
        EVENT_AGENT_TOOL_CALL_DRAFT_ID,
        |ev: &AgentToolCallDraftIdEvent| &ev.session.id,
        |ev| ClientEvent::ToolCallDraftId {
            previous_id: ev.previous_id.clone(),
            call_id: ev.call_id.clone(),
        },
    )?;
    sub.on(
        EVENT_AGENT_TOOL_CALL,
        |ev: &AgentToolCallEvent| &ev.session.id,
        |ev| ClientEvent::ToolCall(ev.call.clone()),
    )?;
    sub.on(
        EVENT_AGENT_TOOL_UPDATE,
        |ev: &AgentToolUpdateEvent| &ev.session.id,
        |ev| ClientEvent::ToolUpdate {
            call_id: ev.tool_call_id.clone(),
            name: ev.name.clone(),
            preview: ev.preview.clone(),
        },
    )?;
    sub.on(
        EVENT_AGENT_TOOL_RESULT,
        |ev: &AgentToolResultEvent| &ev.session.id,
        |ev| ClientEvent::ToolResult {
            call_id: ev.tool_call_id.clone(),
            name: ev.name.clone(),
            content: ev.content.clone(),
            is_error: ev.is_error,
            blocked: ev.blocked,
            details: ev.details.clone(),
        },
    )?;
    sub.on(
        EVENT_AGENT_USAGE,
        |ev: &AgentUsageEvent| &ev.session.id,
        |ev| ClientEvent::Usage(ev.usage),
    )?;
    sub.on(
        EVENT_TRAJECTORY_ANOMALY,
        |ev: &TrajectoryAnomalyEvent| &ev.session_id,
        |ev| ClientEvent::Anomaly {
            rule_id: ev.finding.rule_id.clone(),
            summary: ev.finding.summary.clone(),
        },
    )?;
    sub.on(
        EVENT_HANDOFF_START,
        |ev: &HandoffStartEvent| &ev.session_id,
        |ev| ClientEvent::HandoffStarted {
            trigger: ev.trigger.as_str().to_string(),
        },
    )?;
    sub.on(
        EVENT_HANDOFF_PROGRESS,
        |ev: &HandoffProgressEvent| &ev.session_id,
        |ev| ClientEvent::HandoffProgress {
            stage: ev.stage.clone(),
            delta_chars: ev.delta_chars,
        },
    )?;
    sub.on(
        EVENT_HANDOFF_END,
        |ev: &HandoffEndEvent| &ev.session_id,
        |ev| ClientEvent::HandoffFinished {
            outcome: ev.outcome.as_str().to_string(),
            segment_id: ev.segment_id.clone(),
            title: ev.title.clone(),
            tags: ev.tags.clone(),
            tokens_before: Some(ev.tokens_before),
            tokens_after: Some(ev.tokens_after),
            first_kept_seq: ev.first_kept_seq,
            summary_preview: ev.summary_preview.clone(),
            message: ev.skipped_reason.clone(),
            is_manual: ev.trigger == HandoffTrigger::Manual,
        },
    )?;
    sub.on(
        EVENT_SESSION_TITLE_UPDATED,
        |ev: &SessionTitleUpdatedPayload| &ev.session.id,
        |ev| ClientEvent::SessionTitleUpdated(ev.title.clone()),
    )?;

    Ok(sub.handles)
}

pub async fn wait_for_services(ctx: &Context) -> Result<(), WaitServicesError> {
    match tokio::time::timeout(
        Duration::from_secs(5),
        ctx.wait_services_ready(&["agentLoop", "sessions", "llm"]),
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(CordisError::InactiveEffect)) => return Err(WaitServicesError::ProbeDropped),
        Ok(Err(err)) => return Err(WaitServicesError::Cordis(err)),
        Err(_) => return Err(WaitServicesError::Timeout),
    }

    ctx.wait_all_settled().await;
    Ok(())
}
