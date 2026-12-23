use super::{
    ActivityState, AppState, ChatItem, DraftTtft, NoticeLevel, ToolState, UiAgentStatus, UiEvent,
    UiLogLevel, UiStepOutcome, UiTurnEndReason, turn_end_program_status,
};
use crate::reveal::RevealSlot;
use crate::terminal::{ProgramStatusState, emit_terminal_progress};
use mizar_client_core::{ui_format, ui_text};

use super::session::summarize_context_notice_for_replay;

mod runtime;

impl AppState {
    fn ensure_open_assistant(&mut self) -> (usize, &mut ChatItem) {
        let already_open = match &self.activity {
            ActivityState::Agent {
                streaming_assistant_open,
                ..
            } => *streaming_assistant_open,
            _ => true,
        } && matches!(self.items.last(), Some(ChatItem::Assistant { .. }));
        if !already_open {
            self.push_item(ChatItem::Assistant {
                reasoning: String::new(),
                text: String::new(),
            });
            if let ActivityState::Agent {
                streaming_assistant_open,
                ..
            } = &mut self.activity
            {
                *streaming_assistant_open = true;
                self.draft.first_item.get_or_insert(self.items.len() - 1);
            }
        }
        let idx = self.items.len() - 1;
        (idx, &mut self.items[idx])
    }

    pub fn apply_ui_event(&mut self, event: UiEvent) {
        if matches!(
            event,
            UiEvent::FirstToken { .. }
                | UiEvent::ReasoningDelta { .. }
                | UiEvent::TextDelta { .. }
                | UiEvent::ToolCallDraft { .. }
                | UiEvent::StepEnd { .. }
        ) && let ActivityState::Agent { retry_status, .. } = &mut self.activity
        {
            *retry_status = None;
        }
        match event {
            UiEvent::Status(status) => {
                self.set_busy_state(matches!(status, UiAgentStatus::Busy));
            }
            UiEvent::InboxInserted {
                session_id,
                message_id,
                source,
                next_step,
            } => {
                use mizar_client_core::types::InboxSource;
                let pending = self.inbox.entry(session_id).or_default();
                match source {
                    InboxSource::User(text) => {
                        pending.prompts.inserted(mizar_client_core::QueuedPrompt {
                            id: message_id,
                            text,
                            next_step,
                        })
                    }
                    InboxSource::Plugin { kind, summary } => {
                        pending.background.insert(message_id, (kind, summary));
                    }
                }
            }
            UiEvent::InboxDeferred {
                session_id,
                message_ids,
            } => {
                if let Some(pending) = self.inbox.get_mut(&session_id) {
                    pending.prompts.deferred(&message_ids);
                }
            }
            UiEvent::InboxClaimed {
                session_id,
                message_id,
            } => {
                self.remove_pending(&session_id, std::slice::from_ref(&message_id));
            }
            UiEvent::InboxDiscarded {
                session_id,
                message_ids,
            } => {
                self.remove_pending(&session_id, &message_ids);
            }
            UiEvent::SessionUnloaded { session_id } => {
                self.inbox.remove(&session_id);
            }
            UiEvent::TurnStart { wake_source, .. } => {
                self.wake_source = wake_source;
                self.begin_turn();
            }
            UiEvent::UserInput { text, .. } => self.push_user_message(&text),
            UiEvent::ContextNotice { source, text } => {
                self.push_item(ChatItem::Notice {
                    level: NoticeLevel::Info,
                    text: summarize_context_notice_for_replay(&source, &text),
                });
                self.scroll_to_bottom();
            }
            UiEvent::TurnEnd { reason, can_resume } => {
                self.finish_turn(reason);
                self.wake_source = None;
                self.can_resume_interrupted_turn = can_resume;
            }
            UiEvent::StepStart {
                provider,
                model,
                ts_ms,
            } => {
                self.fail_unfinished_tool_drafts();
                self.draft = Default::default();
                self.metrics.last_step_start_ms = Some(ts_ms);
                self.metrics.tps.on_model_step_start(provider.zip(model));
                self.sync_live_tps();
            }
            UiEvent::StepRetrying {
                attempt,
                max_attempts,
                delay_ms,
                reason,
                reset_draft,
                ts_ms,
                ..
            } => self.retry_step(attempt, max_attempts, delay_ms, &reason, reset_draft, ts_ms),
            UiEvent::StepEnd {
                step,
                ts_ms,
                outcome,
                usage,
                request_ms,
            } => {
                if matches!(
                    outcome,
                    UiStepOutcome::Error { .. } | UiStepOutcome::Cancelled
                ) {
                    self.interrupted_draft_start = self.draft.first_item;
                }
                if outcome != UiStepOutcome::ToolCalls {
                    self.fail_unfinished_tool_drafts();
                    self.draft = Default::default();
                }
                self.metrics.last_step_start_ms = None;
                self.close_streaming_assistant();
                if matches!(
                    outcome,
                    UiStepOutcome::Cancelled | UiStepOutcome::Error { .. }
                ) {
                    self.metrics.tps.discard_step();
                } else {
                    let (start, end) = request_ms.map_or((None, ts_ms), |r| (Some(r.start), r.end));
                    if let Some(rate) = self.metrics.tps.finish_step(start, end, usage) {
                        let history = &mut self.metrics.tps_history;
                        history.push(rate);
                        if history.len() > 32 {
                            history.remove(0);
                        }
                    }
                }
                self.last_step_outcome = Some((step, outcome));
                self.refresh_context_breakdown();
            }
            UiEvent::FirstToken { ts_ms } => self.record_first_token(ts_ms),
            UiEvent::ReasoningDelta {
                text,
                ts_ms,
                summary,
            } => {
                let has_open_reasoning = matches!(
                    self.items.last(),
                    Some(ChatItem::Assistant { reasoning, .. }) if !reasoning.is_empty()
                ) && match &self.activity {
                    ActivityState::Agent {
                        streaming_assistant_open,
                        ..
                    } => *streaming_assistant_open,
                    _ => true,
                };
                if has_open_reasoning || !text.trim().is_empty() {
                    let busy = self.is_busy();
                    let (idx, item) = self.ensure_open_assistant();
                    let len = if let ChatItem::Assistant { reasoning, .. } = item {
                        reasoning.push_str(&text);
                        reasoning.len()
                    } else {
                        0
                    };
                    self.context_bytes.reasoning += text.len();
                    self.item_meta[idx].reasoning_newlines +=
                        text.bytes().filter(|&b| b == b'\n').count();
                    self.metrics
                        .reveal
                        .observe(RevealSlot::AssistantReasoning(idx), len, busy);
                }
                self.metrics.tps.on_reasoning_delta(&text, ts_ms, summary);
                self.sync_live_tps();
            }
            UiEvent::TextDelta { text, ts_ms } => {
                let busy = self.is_busy();
                let (idx, item) = self.ensure_open_assistant();
                let len = if let ChatItem::Assistant { text: body, .. } = item {
                    body.push_str(&text);
                    body.len()
                } else {
                    0
                };
                self.context_bytes.assistant += text.len();
                self.metrics
                    .reveal
                    .observe(RevealSlot::AssistantText(idx), len, busy);
                self.metrics.tps.on_token_delta(&text, ts_ms);
                self.sync_live_tps();
            }
            UiEvent::ToolCallDraft {
                call_id,
                name,
                arguments_delta,
                ts_ms,
            } => {
                let suffix = match self.tool_call_index(&call_id).map(|i| &self.items[i]) {
                    Some(ChatItem::ToolCall {
                        name: old,
                        status: ToolState::Drafting,
                        ..
                    }) => name.strip_prefix(old).unwrap_or(&name),
                    _ => &name,
                };
                self.metrics.tps.on_token_delta(suffix, ts_ms);
                self.metrics.tps.on_token_delta(&arguments_delta, ts_ms);
                self.sync_live_tps();
                self.apply_tool_arguments(call_id, name, arguments_delta, ToolState::Drafting);
            }
            UiEvent::ToolCallDraftId {
                previous_id,
                call_id,
            } => self.replace_draft_id(previous_id, call_id),
            UiEvent::ToolCall(call) => {
                self.record_touched_file(&call.name, &call.arguments);
                self.apply_tool_arguments(call.id, call.name, call.arguments, ToolState::Running);
            }
            UiEvent::ToolUpdate {
                call_id, preview, ..
            } => self.update_tool_preview(call_id, preview),
            UiEvent::ToolResult {
                call_id,
                name,
                content,
                is_error,
                blocked,
                details,
            } => self.apply_tool_result(call_id, name, content, is_error, blocked, details),
            UiEvent::Usage(usage) => self.record_usage(usage),
            UiEvent::Anomaly { summary, .. } => {
                self.side_panel_data.findings.truncate(self.anomalies.len());
                self.side_panel_data.findings.push(summary.clone());
                self.side_panel
                    .tab_changed(crate::side_panel::SidePanelTab::Stats);
                if self.log_level == mizar_client_core::UiLogFilter::Warn {
                    self.push_notice(
                        NoticeLevel::Warn,
                        ui_format!("轨迹告警：{summary}", "Trace warning: {summary}"),
                    );
                }
                self.anomalies.push(summary);
            }
            UiEvent::Flash(msg) => {
                self.set_flash(msg);
            }
            UiEvent::Notice { level, text } => {
                self.push_notice(level, text);
            }
            UiEvent::UserSkillsUpdated(names) => {
                self.user_skill_names = names;
            }
            UiEvent::SessionTitleUpdated(title) => {
                self.session_title = title;
                self.revisions.bump_welcome();
            }
            UiEvent::ToolsUpdated => {}
            UiEvent::Log(record) => {
                let show = match self.log_level {
                    mizar_client_core::UiLogFilter::Off => false,
                    mizar_client_core::UiLogFilter::Error => {
                        record.level == UiLogLevel::Error && record.name != "agent-loop"
                    }
                    mizar_client_core::UiLogFilter::Warn => {
                        matches!(record.level, UiLogLevel::Warn | UiLogLevel::Error)
                    }
                };
                if !show {
                    return;
                }
                let level = match record.level {
                    UiLogLevel::Error => NoticeLevel::Error,
                    UiLogLevel::Warn => NoticeLevel::Warn,
                    UiLogLevel::Debug | UiLogLevel::Info | UiLogLevel::Silent => return,
                };
                self.push_notice(level, format!("[{}] {}", record.name, record.message));
            }
            UiEvent::RunFinished(res) => self.finish_run(res),
            UiEvent::LocalBashFinished {
                call_id,
                command,
                exclude_from_context,
                output,
            } => self.finish_local_bash(call_id, command, exclude_from_context, output),
            UiEvent::ApprovalRequested {
                tool_name,
                args_preview,
                responder,
            } => {
                if let Some(tx) = responder.lock().unwrap().take() {
                    let opened_now =
                        self.overlay
                            .open_approval(tool_name.clone(), args_preview, tx);
                    if opened_now {
                        self.record_program_status(
                            ProgramStatusState::Blocked,
                            Some("permission"),
                            Some(&format!("Approve {tool_name}")),
                        );
                    }
                }
            }
            UiEvent::HandoffStarted { trigger } => {
                self.metrics.handoff_progress_chars = 0;
                let label = match trigger.as_str() {
                    "manual" => ui_text("手动交接中…", "Handing off manually..."),
                    "overflow" => ui_text("溢出紧急交接中…", "Emergency handoff after overflow..."),
                    "auto-budget" => ui_text("水位自动交接中…", "Handing off at context budget..."),
                    "auto-idle" => ui_text("闲置自动分段中…", "Sealing idle segment..."),
                    "provider-switch" => ui_text(
                        "跨提供方本地封存中…",
                        "Sealing context before provider switch...",
                    ),
                    _ => ui_text("上下文交接中…", "Handing off context..."),
                };
                self.set_handoff_state(label);
            }
            UiEvent::HandoffProgress { stage, delta_chars } => {
                let status = match stage.as_str() {
                    "handoff" => {
                        self.metrics.handoff_progress_chars = self
                            .metrics
                            .handoff_progress_chars
                            .saturating_add(delta_chars);
                        let total = self.metrics.handoff_progress_chars;
                        ui_format!(
                            "交接中 · 生成交接单 {total} 字",
                            "Handing off · {total} chars"
                        )
                    }
                    other => ui_format!("交接中 · {other}", "Handing off · {other}"),
                };
                self.set_handoff_state(status);
            }
            UiEvent::HandoffFinished {
                outcome,
                segment_id,
                title,
                tags,
                tokens_before,
                tokens_after,
                first_kept_seq,
                summary_preview,
                message,
                is_manual,
            } => {
                self.apply_handoff_finished(
                    outcome,
                    segment_id,
                    title,
                    tags,
                    tokens_before,
                    tokens_after,
                    first_kept_seq,
                    summary_preview,
                    message,
                    is_manual,
                );
            }
        }
    }

    fn sync_live_tps(&mut self) {
        let ctx = &mut self.side_panel_data.context;
        let rate = self.metrics.tps.rate();
        let estimated = self.metrics.tps.is_estimated();
        if ctx.tps != rate || ctx.tps_estimated != estimated {
            ctx.tps = rate;
            ctx.tps_estimated = estimated;
            self.side_panel
                .tab_changed(crate::side_panel::SidePanelTab::Context);
        }
    }

    fn begin_turn(&mut self) {
        self.interrupted_draft_start = None;
        self.failed_draft_tool_ids.clear();
        self.can_resume_interrupted_turn = false;
        self.enter_agent_activity();
    }

    pub fn begin_resume_turn(&mut self) {
        self.remove_uncommitted_interrupted_draft();
        self.can_resume_interrupted_turn = false;
        self.enter_agent_activity();
        self.refresh_context_breakdown();
        self.scroll_to_bottom();
    }

    fn enter_agent_activity(&mut self) {
        let preserved_handoff = match &mut self.activity {
            ActivityState::Agent { handoff_status, .. } => handoff_status.take(),
            _ => None,
        };
        self.activity = ActivityState::Agent {
            streaming_assistant_open: false,
            handoff_status: preserved_handoff,
            retry_status: None,
        };
        self.viewport.auto_scroll = true;
        self.last_turn_end_reason = None;
        self.last_step_outcome = None;
        self.metrics.tps.on_turn_start();
        emit_terminal_progress(true);
        self.record_program_status(ProgramStatusState::Working, None, Some("Generating"));
    }

    fn finish_turn(&mut self, reason: UiTurnEndReason) {
        self.fail_unfinished_tool_drafts();
        self.draft = Default::default();
        self.metrics.last_step_start_ms = None;
        self.activity = ActivityState::Idle;
        self.metrics.reveal.snap_all();
        emit_terminal_progress(false);
        let (program_state, program_msg) = turn_end_program_status(&reason);
        self.record_program_status(program_state, None, Some(program_msg));
        match &reason {
            UiTurnEndReason::Completed | UiTurnEndReason::Yielded => {}
            UiTurnEndReason::Truncated => {
                if let Some((step, UiStepOutcome::MaxTokens)) = self.last_step_outcome
                    && step > 0
                {
                    self.push_notice(
                        NoticeLevel::Warn,
                        ui_format!(
                            "第 {step} 步输出因达到 max_tokens 上限被截断，回复可能不完整",
                            "Step {step} truncated at max_tokens"
                        ),
                    );
                } else {
                    self.push_notice(
                        NoticeLevel::Warn,
                        ui_text(
                            "输出因达到 max_tokens 上限被截断，回复可能不完整",
                            "Response truncated at max_tokens",
                        ),
                    );
                }
            }
            UiTurnEndReason::MaxSteps => {
                self.push_notice(
                    NoticeLevel::Warn,
                    ui_text(
                        "已达到最大执行步数上限，发送「继续」可获得新一轮预算继续推进",
                        "Step limit reached. Send \"continue\" to resume.",
                    ),
                );
            }
            UiTurnEndReason::Cancelled => {
                self.push_notice(
                    NoticeLevel::Info,
                    ui_text("已中断本轮生成", "Generation interrupted"),
                );
            }
            UiTurnEndReason::Error { .. } => {}
        }
        self.last_turn_end_reason = Some(reason);
        self.metrics.tps.on_turn_end();
        self.refresh_context_breakdown();
    }

    fn retry_step(
        &mut self,
        attempt: usize,
        max_attempts: usize,
        delay_ms: u64,
        reason: &str,
        reset_draft: bool,
        ts_ms: u128,
    ) {
        let ActivityState::Agent {
            streaming_assistant_open,
            retry_status,
            ..
        } = &mut self.activity
        else {
            return;
        };
        let seconds = delay_ms.div_ceil(1_000);
        let label = match reason {
            "rate_limit" => Some(ui_text("限流", "rate limit")),
            "server" => Some(ui_text("上游故障", "upstream")),
            "timeout" => Some(ui_text("超时", "timeout")),
            "transport" => Some(ui_text("网络中断", "network")),
            "empty_response" => Some(ui_text("空白响应", "empty")),
            "context_window_exceeded" => Some(ui_text("压缩恢复", "compact")),
            _ => None,
        };
        let base = ui_format!(
            "重试 {attempt}/{max_attempts} ({seconds}s)…",
            "Retry {attempt}/{max_attempts} ({seconds}s)..."
        );
        *retry_status = Some(match label {
            Some(label) => format!("{base} · {label}"),
            None => base,
        });
        if reset_draft {
            *streaming_assistant_open = false;
            let draft = std::mem::take(&mut self.draft);
            if let Some(start) = draft.first_item {
                self.remove_draft_assistants(start);
            }
            if let DraftTtft::Sampled { evicted_ms } = draft.ttft {
                self.metrics.ttft_history.pop();
                if let Some(oldest) = evicted_ms {
                    self.metrics.ttft_history.insert(0, oldest);
                }
                self.metrics.last_ttft_ms = self.metrics.ttft_history.last().copied();
            }
            self.metrics.tps.reset_open_step(ts_ms);
            self.refresh_context_breakdown();
        }
    }

    fn record_first_token(&mut self, ts_ms: u128) {
        if let Some(start) = self.metrics.last_step_start_ms
            && matches!(self.draft.ttft, DraftTtft::Pending)
        {
            let ttft = ts_ms.saturating_sub(start) as u64;
            let evicted_ms = (self.metrics.ttft_history.len() == 32)
                .then(|| self.metrics.ttft_history.remove(0));
            self.metrics.last_ttft_ms = Some(ttft);
            self.metrics.ttft_history.push(ttft);
            self.draft.ttft = DraftTtft::Sampled { evicted_ms };
            self.refresh_context_breakdown();
        }
        self.metrics.tps.on_first_token(ts_ms);
    }

    fn replace_draft_id(&mut self, previous_id: String, call_id: String) {
        self.reserve_tool_call_id(&call_id);
        if let Some(pos) = self.tool_call_index(&previous_id)
            && let ChatItem::ToolCall {
                id,
                status: ToolState::Drafting,
                ..
            } = &mut self.items[pos]
        {
            self.call_indices.remove(&previous_id);
            self.call_indices.insert(call_id.clone(), pos);
            id.clone_from(&call_id);
            if let Some(extra) = self.tool_extras.remove(&previous_id) {
                self.tool_extras.insert(call_id, extra);
            }
            self.item_changed(pos);
        }
    }
}
