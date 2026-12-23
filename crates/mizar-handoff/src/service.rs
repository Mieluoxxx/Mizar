use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use cordis::{BoxFuture, Cleanup, Context, CordisError, Inject, Next, Service};
use mizar_agent_loop::{
    AgentContextOverflowEvent, AgentPreStepEvent, AgentPrepareTurnEvent, AgentStepEndEvent,
    AgentUsageEvent, EVENT_AGENT_CONTEXT_OVERFLOW, EVENT_AGENT_PRE_STEP, EVENT_AGENT_PREPARE_TURN,
    EVENT_AGENT_STEP_END, EVENT_AGENT_USAGE, StepOutcome,
};
use mizar_llm::{
    BlockAssembler, CacheRetention, GenerateOptions, LlmContextExt, LlmError, LlmErrorCode,
    Message, StreamChunk, ToolChoice, now_millis, resolve_cache_retention,
};
use mizar_llm_retry::collect_attempt;
use mizar_session::{
    EVENT_SESSION_EVENT, HandoffDigest, HandoffKind, SegmentMeta, Session, SessionContextExt,
    SessionEntry, SessionEvent, SessionEventPayload, SessionTraceEvent,
};
use mizar_system_prompt::SystemPromptContextExt;
use mizar_tools::{
    EVENT_TOOLS_POST_EXECUTE, EVENT_TOOLS_PRE_EXECUTE, PostExecuteInput, PreExecuteDecision,
    ToolExecution, ToolResult, ToolsContextExt,
};
use tokio_util::sync::CancellationToken;

use crate::budget::{
    ContextBudget, compute_budget, estimate_entry_tokens_with_pruned, estimate_text_tokens,
    estimate_with_overhead,
};
use crate::digest::{
    build_emergency_handoff_payload, build_handoff_digest, build_idle_seal_payload,
    collect_active_turn_pinned_inputs,
};
use crate::guards::FileGuardTracker;
use crate::pruning::{
    TailPruneOptions, TailPruneReport, last_activity_point, prune_session_tail_cancellable,
};
use crate::tool::{HANDOFF_TOOL_NAME, handoff_tool_schema, parse_handoff_args};
use crate::{
    ContextPressureReport, DEFAULT_PROVIDER_SWITCH_CONFIRM_TOKENS, EVENT_HANDOFF_END,
    EVENT_HANDOFF_PROGRESS, EVENT_HANDOFF_START, HandoffConfig, HandoffEndEvent, HandoffError,
    HandoffOutcome, HandoffProgressEvent, HandoffReport, HandoffStartEvent, HandoffTrigger,
    ManualHandoffOptions, ProviderSwitchColdStart,
};

#[derive(Debug, Clone)]
pub(crate) struct HandoffInput {
    pub title: String,
    pub tags: Vec<String>,
    pub summary: String,
    pub next_step: Option<String>,
}

#[derive(Default)]
struct SessionHandoffMeta {
    last_answered_route: Option<(Option<String>, Option<String>)>,
}

struct InFlightGuard {
    in_flight: Arc<Mutex<HashSet<String>>>,
    session_id: String,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.session_id);
    }
}

struct HandoffTraceGuard<'a> {
    runtime: &'a HandoffRuntime,
    session: Arc<Session>,
    report: HandoffReport,
}

impl Drop for HandoffTraceGuard<'_> {
    fn drop(&mut self) {
        self.session.append_trace(SessionTraceEvent::HandoffEnd {
            status: self.report.outcome.as_str().to_string(),
            segment_id: self.report.segment_id.clone(),
            first_kept_seq: self.report.first_kept_seq,
            tokens_before: Some(self.report.tokens_before),
            tokens_after: Some(self.report.tokens_after),
        });
        self.runtime.emit_end_event(&self.session.id, &self.report);
    }
}

pub struct HandoffRuntime {
    ctx: Context,
    config: Arc<Mutex<HandoffConfig>>,
    in_flight: Arc<Mutex<HashSet<String>>>,
    sessions_meta: Arc<Mutex<HashMap<String, SessionHandoffMeta>>>,
    file_guards: Arc<FileGuardTracker>,
}

impl HandoffRuntime {
    pub fn config(&self) -> HandoffConfig {
        self.config.lock().unwrap().clone()
    }

    pub fn update_config(&self, f: impl FnOnce(&mut HandoffConfig)) {
        let mut guard = self.config.lock().unwrap();
        f(&mut guard);
    }

    fn try_lock_session(&self, session_id: &str) -> Result<InFlightGuard, HandoffError> {
        let mut set = self.in_flight.lock().unwrap();
        if !set.insert(session_id.to_string()) {
            return Err(HandoffError::AlreadyRunning(session_id.to_string()));
        }
        Ok(InFlightGuard {
            in_flight: Arc::clone(&self.in_flight),
            session_id: session_id.to_string(),
        })
    }

    fn should_preserve_warm_prefix(
        &self,
        session: &Session,
        provider: Option<&str>,
        model: Option<&str>,
    ) -> bool {
        if let Some(route) = self
            .ctx
            .llm()
            .ok()
            .and_then(|llm| llm.model_route(provider, model))
            && match route.protocol.as_str() {
                "anthropic-messages" => {
                    route.model.is_some_and(|m| !m.reasoning_efforts.is_empty())
                }
                "openai-responses" => {
                    resolve_cache_retention(route.default_cache_retention) != CacheRetention::None
                }
                _ => false,
            }
        {
            return true;
        }
        session.with_visible_and_pruned(|log, visible, _| {
            visible.iter().map(|&i| &log[i]).any(|entry| {
                matches!(
                    &entry.event,
                    SessionEvent::Assistant { replay: Some(r), .. }
                        if r.protocol == "openai-responses" || (r.protocol == "anthropic-messages"
                            && r.blocks.iter().any(|b| b.get("signature").and_then(|v| v.as_str()).is_some()
                                || b.get("redacted").and_then(|v| v.as_bool()) == Some(true)))
                )
            })
        })
    }

    /// Total window for a model route, before reserving output or applying the input cap.
    pub fn context_window(&self, provider: Option<&str>, model: Option<&str>) -> u64 {
        self.compute_session_budget(provider, model, &self.config())
            .context_window
    }

    fn compute_session_budget(
        &self,
        provider: Option<&str>,
        model: Option<&str>,
        cfg: &HandoffConfig,
    ) -> ContextBudget {
        let info = self
            .ctx
            .llm()
            .ok()
            .and_then(|llm| llm.model_route(provider, model))
            .and_then(|route| route.model);
        let window = cfg
            .context_window_override
            .or_else(|| info.as_ref().and_then(|m| m.context_window))
            .unwrap_or(cfg.default_context_window);
        compute_budget(window, info.and_then(|m| m.max_tokens), cfg)
    }

    fn current_prompt_and_tools(
        &self,
        session_id: &str,
        provider: Option<&str>,
        model: Option<&str>,
    ) -> (String, Vec<mizar_llm::ToolSchema>, usize) {
        let system_prompt = self
            .ctx
            .system_prompt()
            .map(|sp| sp.build_for_model(session_id, provider, model))
            .unwrap_or_default();
        let tools = self
            .ctx
            .tools()
            .map(|rt| rt.list_declared(Some(session_id)))
            .unwrap_or_default();
        let tools_chars: usize = tools
            .iter()
            .map(|t| t.name.len() + t.description.len() + t.parameters.to_string().len())
            .sum();
        (system_prompt, tools, tools_chars)
    }

    fn overhead_tokens(&self, session_id: &str) -> u64 {
        let (prompt, _, chars) = self.current_prompt_and_tools(session_id, None, None);
        estimate_text_tokens(&prompt) + (chars as u64).div_ceil(4)
    }

    fn estimated_tokens(&self, session: &Session) -> u64 {
        estimate_with_overhead(session, || self.overhead_tokens(&session.id))
    }

    pub fn inspect_context(
        &self,
        session: &Session,
        provider: Option<&str>,
        model: Option<&str>,
    ) -> ContextPressureReport {
        let cfg = self.config();
        let budget = self.compute_session_budget(provider, model, &cfg);
        let estimated_tokens = self.estimated_tokens(session);
        let ratio = (estimated_tokens as f64) / (budget.context_window.max(1) as f64);
        ContextPressureReport {
            estimated_tokens,
            context_window: budget.context_window,
            trigger_tokens: budget.trigger_tokens,
            hard_trigger_tokens: budget.hard_trigger_tokens,
            effective_window: budget.effective_window,
            ratio,
            sealed_up_to_seq: session.header().sealed_up_to_seq,
        }
    }

    pub fn detect_provider_switch_cold_start(
        &self,
        session: &Session,
        target_provider: Option<&str>,
    ) -> Option<ProviderSwitchColdStart> {
        let cfg = self.config();
        if !cfg.enabled {
            return None;
        }
        let to_provider = target_provider
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| self.ctx.llm().ok().and_then(|llm| llm.default_provider()))?;
        let from_provider = session.with_visible_and_pruned(|log, visible, _| {
            visible.iter().rev().find_map(|&idx| match &log[idx].event {
                SessionEvent::Assistant {
                    replay: Some(r), ..
                } if !r.provider.is_empty() => Some(r.provider.clone()),
                _ => None,
            })
        })?;
        if from_provider == to_provider {
            return None;
        }
        let estimated_tokens = self.estimated_tokens(session);
        if estimated_tokens < DEFAULT_PROVIDER_SWITCH_CONFIRM_TOKENS {
            return None;
        }
        Some(ProviderSwitchColdStart {
            from_provider,
            to_provider,
            estimated_tokens,
        })
    }

    pub fn seal_local_now(
        &self,
        session: Arc<Session>,
        trigger: HandoffTrigger,
        provider: Option<&str>,
        model: Option<&str>,
        reason: &str,
    ) -> Result<HandoffReport, HandoffError> {
        let cfg = self.config();
        if !cfg.enabled {
            return Ok(HandoffReport::skipped("handoff is disabled"));
        }
        let _lock = self.try_lock_session(&session.id)?;
        let budget = self.compute_session_budget(provider, model, &cfg);
        let tokens_before = self.estimated_tokens(&session);
        let report = self.seal_emergency_with_events(
            &session,
            trigger,
            budget.context_window,
            tokens_before,
            reason,
        );
        Ok(report)
    }

    pub async fn handoff_now(
        &self,
        session: Arc<Session>,
        opts: ManualHandoffOptions,
        cancel: CancellationToken,
    ) -> Result<HandoffReport, HandoffError> {
        let cfg = self.config();
        if !cfg.enabled {
            return Ok(HandoffReport::skipped("handoff is disabled"));
        }
        let _lock = self.try_lock_session(&session.id)?;

        if cancel.is_cancelled() {
            return Err(HandoffError::Llm(LlmError::cancelled()));
        }

        let (resolved_provider, resolved_model) =
            self.resolve_route(&session, opts.provider, opts.model);
        let budget = self.compute_session_budget(
            resolved_provider.as_deref(),
            resolved_model.as_deref(),
            &cfg,
        );

        let pruning = cfg.supersede_reads || cfg.drop_useless;
        if pruning {
            let prune_opts = TailPruneOptions {
                supersede_reads: cfg.supersede_reads,
                drop_useless: cfg.drop_useless,
                warm_suffix_tokens: cfg.prune_warm_suffix_tokens,
                idle_flush_ms: cfg.prune_idle_flush_ms,
                preserve_warm_prefix: false,
                now_ms: None,
            };
            let _ = self.prune_tail(&session, &prune_opts, &cancel);
        }

        self.run_llm_handoff(
            &session,
            HandoffTrigger::Manual,
            HandoffKind::Manual,
            resolved_provider,
            resolved_model,
            opts.focus,
            budget,
            &cancel,
        )
        .await
    }

    #[expect(clippy::too_many_arguments)]
    async fn run_llm_handoff(
        &self,
        session: &Arc<Session>,
        trigger: HandoffTrigger,
        kind: HandoffKind,
        resolved_provider: Option<String>,
        resolved_model: Option<String>,
        focus: Option<String>,
        budget: ContextBudget,
        cancel: &CancellationToken,
    ) -> Result<HandoffReport, HandoffError> {
        let visible = session.visible_log();
        let has_sealable = visible
            .iter()
            .any(|e| !matches!(e.event, SessionEvent::Handoff { .. }));
        if !has_sealable {
            return Ok(HandoffReport::skipped(
                "no unsealed conversation turns to handoff",
            ));
        }

        let tokens_before = self.estimated_tokens(session);
        session.append_trace(SessionTraceEvent::HandoffStart {
            trigger: trigger.as_str().to_owned(),
        });
        self.ctx.emit(
            EVENT_HANDOFF_START,
            HandoffStartEvent {
                session_id: session.id.clone(),
                trigger,
                tokens_before,
                context_window: budget.context_window,
            },
        );

        let mut trace = HandoffTraceGuard {
            runtime: self,
            session: Arc::clone(session),
            report: HandoffReport {
                outcome: HandoffOutcome::Failed,
                trigger,
                segment_id: None,
                title: None,
                tags: Vec::new(),
                tokens_before,
                tokens_after: tokens_before,
                first_kept_seq: None,
                summary_preview: None,
                skipped_reason: Some("handoff aborted before completion".into()),
            },
        };

        let (mut system_prompt, mut tools, _) = self.current_prompt_and_tools(
            &session.id,
            resolved_provider.as_deref(),
            resolved_model.as_deref(),
        );
        if !tools.iter().any(|t| t.name == HANDOFF_TOOL_NAME) {
            tools.push(handoff_tool_schema());
        }

        let mut messages: Vec<mizar_llm::RequestMessage> = Vec::new();
        if !system_prompt.is_empty() {
            messages.push(
                Message::System {
                    content: std::mem::take(&mut system_prompt),
                }
                .into(),
            );
        }
        for msg in session.derive_messages() {
            messages.push(msg.into());
        }
        let reason_label = match trigger {
            HandoffTrigger::Manual => "manual /compact",
            HandoffTrigger::AutoBudget => "automatic context-budget handoff",
            _ => "handoff",
        };
        let mut directive = match trigger {
            HandoffTrigger::Manual => String::from(
                "<system-reminder>Manual /compact requested. Call the `handoff` tool now to seal the current work segment with a concise title, retrieval tags, concrete summary, and next_step.</system-reminder>",
            ),
            _ => format!(
                "<system-reminder>Context budget reached ({tokens_before}/{} tokens). Call the `handoff` tool now to seal the current work segment with a concise title, retrieval tags, concrete summary, and next_step so work can continue in a fresh context window.</system-reminder>",
                budget.effective_window
            ),
        };
        if let Some(focus) = focus.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            directive.push_str("\nAdditional focus requested by the user: ");
            directive.push_str(focus);
        }
        messages.push(Message::user(directive).into());

        let llm = match self.ctx.llm() {
            Ok(llm) => llm,
            Err(err) => {
                let report = self.commit_emergency_entry(
                    session,
                    trigger,
                    tokens_before,
                    &format!(
                        "{reason_label} fell back to deterministic seal because the LLM service was unavailable: {err}"
                    ),
                );
                trace.report = report.clone();
                return Ok(report);
            }
        };
        let request = GenerateOptions {
            messages,
            tool_choice: Some(ToolChoice::Named(HANDOFF_TOOL_NAME.to_owned())),
            tools,
            model: resolved_model,
            provider: resolved_provider,
            system: None,
            supports_images: None,
            max_tokens: Some(4_096),
            temperature: Some(0.2),
            reasoning_effort: None,
            headers: Vec::new(),
            session_id: Some(session.id.clone()),
            cache_retention: None,
            cancel: cancel.clone(),
        };

        let mut assembler = BlockAssembler::new();
        let mut reported_chars_by_index: HashMap<usize, usize> = HashMap::new();
        let attempt = collect_attempt(&llm, request, &mut assembler, |chunk| {
            let delta_chars = match chunk {
                StreamChunk::TextDelta { index, text } => {
                    let count = text.chars().count();
                    if count > 0 {
                        *reported_chars_by_index.entry(*index).or_insert(0) += count;
                    }
                    count
                }
                StreamChunk::ToolCallDelta {
                    index,
                    arguments_delta,
                    ..
                } => {
                    let count = arguments_delta.chars().count();
                    if count > 0 {
                        *reported_chars_by_index.entry(*index).or_insert(0) += count;
                    }
                    count
                }
                StreamChunk::BlockEnd {
                    index,
                    block: mizar_llm::ContentBlock::ToolCall { arguments, .. },
                } => {
                    let total = arguments.chars().count();
                    let reported = reported_chars_by_index.entry(*index).or_insert(0);
                    let missing = total.saturating_sub(*reported);
                    *reported = (*reported).max(total);
                    missing
                }
                _ => 0,
            };
            if delta_chars > 0 {
                self.ctx.emit(
                    EVENT_HANDOFF_PROGRESS,
                    HandoffProgressEvent {
                        session_id: session.id.clone(),
                        stage: "handoff".to_owned(),
                        delta_chars,
                    },
                );
            }
        })
        .await;

        let (parsed_input, fallback_reason) = match attempt {
            Ok(()) => {
                if let Some(mut usage) = assembler.usage() {
                    session.measure_cache(&mut usage, None);
                    self.ctx.emit(
                        EVENT_AGENT_USAGE,
                        AgentUsageEvent {
                            session: Arc::clone(session),
                            usage,
                        },
                    );
                }
                let (blocks, _) = assembler.into_parts();
                (
                    extract_handoff_from_blocks(&blocks, session.header().title.as_deref()),
                    format!("{reason_label} fell back to deterministic seal"),
                )
            }
            Err(err) if err.code == LlmErrorCode::Cancelled => {
                return Err(HandoffError::Llm(err));
            }
            Err(err) if err.code == LlmErrorCode::ContextWindowExceeded => (
                None,
                format!(
                    "{reason_label} fell back to deterministic seal after context window exceeded"
                ),
            ),
            Err(err) => (
                None,
                format!(
                    "{reason_label} fell back to deterministic seal after LLM request failed: {err}"
                ),
            ),
        };

        let report = match parsed_input {
            Some(input) => self.commit_handoff_entry(session, kind, trigger, input, tokens_before),
            None => self.commit_emergency_entry(session, trigger, tokens_before, &fallback_reason),
        };

        trace.report = report.clone();
        Ok(report)
    }

    fn resolve_route(
        &self,
        session: &Session,
        provider: Option<String>,
        model: Option<String>,
    ) -> (Option<String>, Option<String>) {
        if provider.is_some() || model.is_some() {
            return (provider, model);
        }
        if let Some(sel) = session.latest_selection()
            && (sel.provider.is_some() || sel.model.is_some())
        {
            return (sel.provider, sel.model);
        }
        let guard = self.sessions_meta.lock().unwrap();
        guard
            .get(&session.id)
            .and_then(|m| m.last_answered_route.clone())
            .unwrap_or((None, None))
    }

    fn prune_tail(
        &self,
        session: &Arc<Session>,
        opts: &TailPruneOptions,
        cancel: &CancellationToken,
    ) -> TailPruneReport {
        let workspace = session
            .header()
            .cwd
            .or_else(|| self.ctx.sessions().ok().and_then(|s| s.default_cwd()));
        prune_session_tail_cancellable(session, workspace.as_deref(), opts, Some(cancel))
    }

    fn handle_prepare_turn(&self, ev: &AgentPrepareTurnEvent) {
        let cfg = self.config();
        if !cfg.enabled
            || !cfg.auto_handoff
            || cfg.idle_seal_ms == 0
            || ev.cancel.is_cancelled()
            || ev.session.header().is_subagent()
        {
            return;
        }
        let Ok(_lock) = self.try_lock_session(&ev.session.id) else {
            return;
        };

        let Some((last_activity_seq, last_ts)) = ev.session.with_all_entries(last_activity_point)
        else {
            return;
        };
        let idle_ms = now_millis().saturating_sub(last_ts);
        if idle_ms < cfg.idle_seal_ms {
            return;
        }

        let Some((
            previous_digest,
            sealed_entries,
            seq_start,
            seq_end,
            sealable_tokens,
            first_unsent_seq,
            kept_tokens,
            snapshot_next_seq,
        )) = ev
            .session
            .with_visible_projection(|log, visible, pruned, _, next_seq| {
                let mut has_assistant = false;
                let mut sealable_tokens = 0u64;
                let mut first_unsent_seq: Option<u64> = None;
                let mut kept_tokens = 0u64;

                for &idx in visible {
                    let entry = &log[idx];
                    if matches!(entry.event, SessionEvent::Handoff { .. }) {
                        continue;
                    }
                    let tok = estimate_entry_tokens_with_pruned(entry, pruned);
                    if entry.seq <= last_activity_seq {
                        if matches!(entry.event, SessionEvent::Assistant { .. }) {
                            has_assistant = true;
                        }
                        sealable_tokens = sealable_tokens.saturating_add(tok);
                    } else {
                        if first_unsent_seq.is_none() {
                            first_unsent_seq = Some(entry.seq);
                        }
                        kept_tokens = kept_tokens.saturating_add(tok);
                    }
                }

                if !has_assistant || sealable_tokens < cfg.idle_seal_min_tokens {
                    return None;
                }

                let mut previous_digest = HandoffDigest::default();
                let mut sealed = Vec::with_capacity(visible.len());
                for &idx in visible {
                    let entry = &log[idx];
                    match &entry.event {
                        SessionEvent::Handoff { digest, .. } => {
                            previous_digest = digest.clone();
                        }
                        _ if entry.seq <= last_activity_seq => {
                            sealed.push(entry.clone());
                        }
                        _ => {}
                    }
                }

                let seq_start = sealed.first()?.seq;
                let seq_end = sealed.last()?.seq;
                Some((
                    previous_digest,
                    sealed,
                    seq_start,
                    seq_end,
                    sealable_tokens,
                    first_unsent_seq,
                    kept_tokens,
                    next_seq,
                ))
            })
        else {
            return;
        };

        let tokens_before = self.estimated_tokens(&ev.session);
        let (resolved_provider, resolved_model) = self.resolve_route(&ev.session, None, None);
        let budget = self.compute_session_budget(
            resolved_provider.as_deref(),
            resolved_model.as_deref(),
            &cfg,
        );

        ev.session.append_trace(SessionTraceEvent::HandoffStart {
            trigger: HandoffTrigger::AutoIdle.as_str().to_owned(),
        });
        self.ctx.emit(
            EVENT_HANDOFF_START,
            HandoffStartEvent {
                session_id: ev.session.id.clone(),
                trigger: HandoffTrigger::AutoIdle,
                tokens_before,
                context_window: budget.context_window,
            },
        );

        let digest = build_handoff_digest(&previous_digest, &sealed_entries, Vec::new());
        let segment_id = ev.session.next_segment_id();
        let (title, tags, summary, next_step) = build_idle_seal_payload(
            &segment_id,
            &sealed_entries,
            &digest,
            idle_ms,
            sealable_tokens,
        );
        let meta = SegmentMeta {
            id: segment_id.clone(),
            kind: HandoffKind::Idle,
            title: title.clone(),
            tags: tags.clone(),
            seq_start,
            seq_end,
        };
        let first_kept_seq = first_unsent_seq.unwrap_or(snapshot_next_seq);
        let mut segments = ev.session.list_segments();
        segments.push(meta.clone());
        let rendered = mizar_session::render_handoff_message(
            &meta,
            &summary,
            next_step.as_deref(),
            &digest,
            &segments,
        );
        let tokens_after = estimate_text_tokens(&rendered)
            .saturating_add(kept_tokens)
            .saturating_add(self.overhead_tokens(&ev.session.id));

        ev.session.handoff_at(
            meta,
            &summary,
            next_step,
            first_kept_seq,
            Some(tokens_before),
            Some(tokens_after),
            digest,
        );

        let preview: String = summary.chars().take(240).collect();
        let report = HandoffReport {
            outcome: HandoffOutcome::Sealed,
            trigger: HandoffTrigger::AutoIdle,
            segment_id: Some(segment_id),
            title: Some(title),
            tags,
            tokens_before,
            tokens_after,
            first_kept_seq: Some(first_kept_seq),
            summary_preview: Some(preview),
            skipped_reason: None,
        };

        ev.session.append_trace(SessionTraceEvent::HandoffEnd {
            status: report.outcome.as_str().to_owned(),
            segment_id: report.segment_id.clone(),
            first_kept_seq: report.first_kept_seq,
            tokens_before: Some(report.tokens_before),
            tokens_after: Some(report.tokens_after),
        });
        self.emit_end_event(&ev.session.id, &report);
    }

    async fn handle_pre_step(&self, ev: &AgentPreStepEvent) {
        let cfg = self.config();
        if !cfg.enabled {
            return;
        }
        let Ok(_lock) = self.try_lock_session(&ev.session.id) else {
            return;
        };

        let pruning = cfg.supersede_reads || cfg.drop_useless;
        if pruning {
            let opts = TailPruneOptions {
                supersede_reads: cfg.supersede_reads,
                drop_useless: cfg.drop_useless,
                warm_suffix_tokens: cfg.prune_warm_suffix_tokens,
                idle_flush_ms: cfg.prune_idle_flush_ms,
                preserve_warm_prefix: self.should_preserve_warm_prefix(
                    &ev.session,
                    ev.provider.as_deref(),
                    ev.model.as_deref(),
                ),
                now_ms: None,
            };
            let _ = self.prune_tail(&ev.session, &opts, &ev.cancel);
        }

        if !cfg.auto_handoff || ev.cancel.is_cancelled() {
            return;
        }

        let budget = self.compute_session_budget(ev.provider.as_deref(), ev.model.as_deref(), &cfg);
        let estimated = self.estimated_tokens(&ev.session);

        if ev.session.header().is_subagent() {
            if estimated >= budget.hard_trigger_tokens {
                self.seal_emergency_with_events(
                    &ev.session,
                    HandoffTrigger::Overflow,
                    budget.context_window,
                    estimated,
                    "subagent context reached hard budget",
                );
            }
            return;
        }

        if estimated < budget.trigger_tokens {
            return;
        }

        // Skip when nothing conversational has accumulated since the last handoff so
        // oversized prompts or re-injected context notices cannot re-seal in a loop.
        let has_unsealed_work = ev.session.with_visible_entries(|entries| {
            entries.iter().any(|e| {
                matches!(
                    e.event,
                    SessionEvent::User { .. }
                        | SessionEvent::Assistant { .. }
                        | SessionEvent::ToolResult { .. }
                        | SessionEvent::BashExecution { .. }
                )
            })
        });
        if !has_unsealed_work {
            return;
        }

        let (resolved_provider, resolved_model) =
            self.resolve_route(&ev.session, ev.provider.clone(), ev.model.clone());
        let _ = self
            .run_llm_handoff(
                &ev.session,
                HandoffTrigger::AutoBudget,
                HandoffKind::Model,
                resolved_provider,
                resolved_model,
                None,
                budget,
                &ev.cancel,
            )
            .await;
    }

    async fn handle_overflow(&self, ev: &AgentContextOverflowEvent) -> bool {
        let cfg = self.config();
        if !cfg.enabled || ev.cancel.is_cancelled() {
            return false;
        }
        let Ok(_lock) = self.try_lock_session(&ev.session.id) else {
            return false;
        };

        let budget = self.compute_session_budget(ev.provider.as_deref(), ev.model.as_deref(), &cfg);
        let tokens_before = self.estimated_tokens(&ev.session);
        let report = self.seal_emergency_with_events(
            &ev.session,
            HandoffTrigger::Overflow,
            budget.context_window,
            tokens_before,
            &ev.reason,
        );
        report.outcome == HandoffOutcome::Sealed
    }

    fn seal_emergency_with_events(
        &self,
        session: &Arc<Session>,
        trigger: HandoffTrigger,
        context_window: u64,
        tokens_before: u64,
        reason: &str,
    ) -> HandoffReport {
        session.append_trace(SessionTraceEvent::HandoffStart {
            trigger: trigger.as_str().to_owned(),
        });
        self.ctx.emit(
            EVENT_HANDOFF_START,
            HandoffStartEvent {
                session_id: session.id.clone(),
                trigger,
                tokens_before,
                context_window,
            },
        );
        let report = self.commit_emergency_entry(session, trigger, tokens_before, reason);
        session.append_trace(SessionTraceEvent::HandoffEnd {
            status: report.outcome.as_str().to_owned(),
            segment_id: report.segment_id.clone(),
            first_kept_seq: report.first_kept_seq,
            tokens_before: Some(report.tokens_before),
            tokens_after: Some(report.tokens_after),
        });
        self.emit_end_event(&session.id, &report);
        report
    }

    fn collect_seal_scope(session: &Session) -> (HandoffDigest, Vec<SessionEntry>, u64, u64, u64) {
        let (visible, first_kept_seq) = session.visible_log_with_next_seq();
        let mut previous_digest = HandoffDigest::default();
        let mut sealed = Vec::with_capacity(visible.len());
        for entry in visible {
            match &entry.event {
                SessionEvent::Handoff { digest, .. } => {
                    previous_digest = digest.clone();
                }
                _ => sealed.push(entry),
            }
        }
        let seq_start = sealed.first().map_or(1, |e| e.seq);
        let seq_end = sealed
            .last()
            .map_or_else(|| first_kept_seq.saturating_sub(1).max(1), |e| e.seq);
        (previous_digest, sealed, seq_start, seq_end, first_kept_seq)
    }

    fn commit_handoff_entry(
        &self,
        session: &Arc<Session>,
        kind: HandoffKind,
        trigger: HandoffTrigger,
        input: HandoffInput,
        tokens_before: u64,
    ) -> HandoffReport {
        let (previous_digest, sealed_entries, seq_start, seq_end, first_kept_seq) =
            Self::collect_seal_scope(session);
        let pinned_inputs =
            collect_active_turn_pinned_inputs(&sealed_entries, &previous_digest.pinned_inputs);
        let digest = build_handoff_digest(&previous_digest, &sealed_entries, pinned_inputs);
        let segment_id = session.next_segment_id();
        let meta = SegmentMeta {
            id: segment_id.clone(),
            kind,
            title: input.title.clone(),
            tags: input.tags.clone(),
            seq_start,
            seq_end,
        };
        let rendered = mizar_session::render_handoff_message(
            &meta,
            &input.summary,
            input.next_step.as_deref(),
            &digest,
            &session.list_segments(),
        );
        let tokens_after =
            estimate_text_tokens(&rendered).saturating_add(self.overhead_tokens(&session.id));

        session.handoff_at(
            meta,
            &input.summary,
            input.next_step,
            first_kept_seq,
            Some(tokens_before),
            Some(tokens_after),
            digest,
        );

        let preview: String = input.summary.chars().take(240).collect();
        HandoffReport {
            outcome: HandoffOutcome::Sealed,
            trigger,
            segment_id: Some(segment_id),
            title: Some(input.title),
            tags: input.tags,
            tokens_before,
            tokens_after,
            first_kept_seq: Some(first_kept_seq),
            summary_preview: Some(preview),
            skipped_reason: None,
        }
    }

    fn commit_emergency_entry(
        &self,
        session: &Arc<Session>,
        trigger: HandoffTrigger,
        tokens_before: u64,
        reason: &str,
    ) -> HandoffReport {
        let (previous_digest, sealed_entries, seq_start, seq_end, first_kept_seq) =
            Self::collect_seal_scope(session);
        if sealed_entries.is_empty() {
            return HandoffReport {
                outcome: HandoffOutcome::Skipped,
                trigger,
                segment_id: None,
                title: None,
                tags: Vec::new(),
                tokens_before,
                tokens_after: tokens_before,
                first_kept_seq: None,
                summary_preview: None,
                skipped_reason: Some("no entries available for emergency handoff".to_owned()),
            };
        }
        let pinned_inputs =
            collect_active_turn_pinned_inputs(&sealed_entries, &previous_digest.pinned_inputs);
        let digest = build_handoff_digest(&previous_digest, &sealed_entries, pinned_inputs);
        let segment_id = session.next_segment_id();
        let (title, tags, summary, next_step) =
            build_emergency_handoff_payload(&segment_id, &sealed_entries, &digest, reason);
        let meta = SegmentMeta {
            id: segment_id.clone(),
            kind: HandoffKind::Emergency,
            title: title.clone(),
            tags: tags.clone(),
            seq_start,
            seq_end,
        };
        let rendered = mizar_session::render_handoff_message(
            &meta,
            &summary,
            next_step.as_deref(),
            &digest,
            &session.list_segments(),
        );
        let tokens_after =
            estimate_text_tokens(&rendered).saturating_add(self.overhead_tokens(&session.id));

        session.handoff_at(
            meta,
            &summary,
            next_step,
            first_kept_seq,
            Some(tokens_before),
            Some(tokens_after),
            digest,
        );

        let preview: String = summary.chars().take(240).collect();
        HandoffReport {
            outcome: HandoffOutcome::Sealed,
            trigger,
            segment_id: Some(segment_id),
            title: Some(title),
            tags,
            tokens_before,
            tokens_after,
            first_kept_seq: Some(first_kept_seq),
            summary_preview: Some(preview),
            skipped_reason: None,
        }
    }

    fn emit_end_event(&self, session_id: &str, report: &HandoffReport) {
        self.ctx.emit(
            EVENT_HANDOFF_END,
            HandoffEndEvent {
                session_id: session_id.to_owned(),
                trigger: report.trigger,
                outcome: report.outcome,
                segment_id: report.segment_id.clone(),
                title: report.title.clone(),
                tags: report.tags.clone(),
                tokens_before: report.tokens_before,
                tokens_after: report.tokens_after,
                first_kept_seq: report.first_kept_seq,
                summary_preview: report.summary_preview.clone(),
                skipped_reason: report.skipped_reason.clone(),
            },
        );
    }
}

fn extract_handoff_from_blocks(
    blocks: &[mizar_llm::ContentBlock],
    session_title: Option<&str>,
) -> Option<HandoffInput> {
    for block in blocks {
        if let mizar_llm::ContentBlock::ToolCall {
            name, arguments, ..
        } = block
            && name == HANDOFF_TOOL_NAME
            && let Ok(val) = serde_json::from_str::<serde_json::Value>(arguments)
            && let Ok(parsed) = parse_handoff_args(&val)
        {
            return Some(parsed);
        }
    }
    let text: String = blocks
        .iter()
        .filter_map(|b| b.as_text())
        .collect::<Vec<_>>()
        .join("\n");
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let title = session_title
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| {
            trimmed
                .lines()
                .next()
                .unwrap_or("Manual handoff")
                .chars()
                .take(80)
                .collect()
        });
    Some(HandoffInput {
        title,
        tags: vec!["manual".to_owned()],
        summary: trimmed.to_owned(),
        next_step: None,
    })
}

fn register_effect(
    ctx: &Context,
    label: &str,
    register: impl FnOnce() -> Result<cordis::DisposableHandle, CordisError>,
) -> Result<(), CordisError> {
    ctx.effect(label, move || {
        let h = register()?;
        Ok::<_, CordisError>(Some(Cleanup::async_fn(move || async move {
            h.dispose().await;
        })))
    })?;
    Ok(())
}

impl Service for HandoffRuntime {
    type Config = HandoffConfig;

    fn service_name() -> &'static str {
        "handoff"
    }

    fn plugin_name() -> &'static str {
        "HandoffRuntime"
    }

    fn inject() -> Inject {
        Inject::from(["llm", "sessions", "tools", "systemPrompt"])
    }

    fn create(ctx: &Context, config: Self::Config) -> Result<Arc<Self>, CordisError> {
        Ok(Arc::new(Self {
            ctx: ctx.clone(),
            config: Arc::new(Mutex::new(config)),
            in_flight: Arc::new(Mutex::new(HashSet::new())),
            sessions_meta: Arc::new(Mutex::new(HashMap::new())),
            file_guards: Arc::new(FileGuardTracker::new()),
        }))
    }

    fn init(self: Arc<Self>, ctx: &Context) -> BoxFuture<'static, Result<(), CordisError>> {
        let ctx = ctx.clone();
        Box::pin(async move {
            let guards = Arc::clone(&self.file_guards);
            let meta = Arc::clone(&self.sessions_meta);
            ctx.on(
                mizar_session::EVENT_SESSION_UNLOADED,
                move |ev: &mizar_session::SessionUnloadedPayload| {
                    let sid = &ev.session_id;
                    guards.unload(sid);
                    meta.lock().unwrap().remove(sid);
                },
            )?;

            let rt = Arc::clone(&self);
            register_effect(&ctx, "handoff.prepare-turn", || {
                ctx.on_serial_with::<AgentPrepareTurnEvent, (), _, _>(
                    EVENT_AGENT_PREPARE_TURN,
                    move |ev: AgentPrepareTurnEvent| {
                        let rt = Arc::clone(&rt);
                        async move {
                            rt.handle_prepare_turn(&ev);
                            None
                        }
                    },
                    cordis::EventOptions {
                        priority: -50,
                        ..Default::default()
                    },
                )
            })?;

            let rt = Arc::clone(&self);
            register_effect(&ctx, "handoff.pre-step", || {
                ctx.on_serial_with::<AgentPreStepEvent, (), _, _>(
                    EVENT_AGENT_PRE_STEP,
                    move |ev: AgentPreStepEvent| {
                        let rt = Arc::clone(&rt);
                        async move {
                            rt.handle_pre_step(&ev).await;
                            None
                        }
                    },
                    cordis::EventOptions {
                        priority: -20,
                        ..Default::default()
                    },
                )
            })?;

            let meta = Arc::clone(&self.sessions_meta);
            register_effect(&ctx, "handoff.step-end", || {
                ctx.on(EVENT_AGENT_STEP_END, move |ev: &AgentStepEndEvent| {
                    if matches!(ev.outcome, StepOutcome::Completed | StepOutcome::ToolCalls)
                        && (ev.provider.is_some() || ev.model.is_some())
                    {
                        let mut guard = meta.lock().unwrap();
                        let entry = guard.entry(ev.session.id.clone()).or_default();
                        entry.last_answered_route = Some((ev.provider.clone(), ev.model.clone()));
                    }
                })
            })?;

            let rt = Arc::clone(&self);
            register_effect(&ctx, "handoff.overflow", || {
                ctx.on_serial::<AgentContextOverflowEvent, bool, _, _>(
                    EVENT_AGENT_CONTEXT_OVERFLOW,
                    move |ev: AgentContextOverflowEvent| {
                        let rt = Arc::clone(&rt);
                        async move { Some(rt.handle_overflow(&ev).await) }
                    },
                )
            })?;

            let guards = Arc::clone(&self.file_guards);
            let c_pre = ctx.clone();
            register_effect(&ctx, "handoff.pre-execute-guard", || {
                ctx.on_waterfall_with(
                    EVENT_TOOLS_PRE_EXECUTE,
                    move |exec: ToolExecution,
                          next: Next<ToolExecution, BoxFuture<'static, PreExecuteDecision>>| {
                        let guards = Arc::clone(&guards);
                        let ctx_ref = c_pre.clone();
                        Box::pin(async move {
                            if let Ok(sessions) = ctx_ref.sessions() {
                                let decision = guards.check_pre_execute(&exec, &sessions);
                                if !decision.allow {
                                    return decision;
                                }
                            }
                            next.call(exec).await
                        }) as BoxFuture<'static, PreExecuteDecision>
                    },
                    cordis::EventOptions {
                        priority: mizar_tools::PRIORITY_PRE_EXECUTE_HARD_GUARD,
                        ..Default::default()
                    },
                )
            })?;

            let guards = Arc::clone(&self.file_guards);
            let c_post = ctx.clone();
            register_effect(&ctx, "handoff.post-execute-guard", || {
                ctx.on_waterfall(
                    EVENT_TOOLS_POST_EXECUTE,
                    move |input: PostExecuteInput,
                          next: Next<PostExecuteInput, BoxFuture<'static, ToolResult>>| {
                        let guards = Arc::clone(&guards);
                        let ctx_ref = c_post.clone();
                        Box::pin(async move {
                            let access = crate::guards::FileAccess::from_execution(&input.exec);
                            let res = next.call(input).await;
                            if !res.is_error
                                && !res.blocked
                                && let Some(access) = access
                                && let Ok(sessions) = ctx_ref.sessions()
                            {
                                guards.record_access(access, &sessions);
                            }
                            res
                        }) as BoxFuture<'static, ToolResult>
                    },
                )
            })?;

            let guards = Arc::clone(&self.file_guards);
            register_effect(&ctx, "handoff.session-event-seq", || {
                ctx.on(EVENT_SESSION_EVENT, move |ev: &SessionEventPayload| {
                    if let SessionEvent::ToolResult {
                        tool_call_id,
                        is_error: false,
                        ..
                    } = &ev.entry.event
                    {
                        guards.reconcile_tool_result_seq(
                            &ev.session.id,
                            tool_call_id,
                            ev.entry.seq,
                        );
                    }
                })
            })?;

            Ok(())
        })
    }
}

pub trait HandoffContextExt {
    fn handoff(&self) -> Result<Arc<HandoffRuntime>, CordisError>;
}

impl HandoffContextExt for Context {
    fn handoff(&self) -> Result<Arc<HandoffRuntime>, CordisError> {
        self.service::<HandoffRuntime>("handoff")
    }
}
