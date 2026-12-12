//! `UiEvent` 异步后端事件总路由及回合、步进与流式增量归约。

use super::{
    ActivityState, AppState, ChatItem, DraftTtft, NoticeLevel, ToolState, UiAgentStatus, UiEvent,
    UiLogLevel, UiStepOutcome, UiTurnEndReason, turn_end_program_status,
};
use crate::reveal::RevealSlot;
use crate::terminal::{ProgramStatusState, emit_terminal_progress};
use mizar_client_core::{ui_format, ui_text};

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
            UiEvent::TurnStart { .. } => self.begin_turn(),
            UiEvent::TurnEnd { reason } => self.finish_turn(reason),
            UiEvent::StepStart { ts_ms } => {
                self.fail_unfinished_tool_drafts();
                self.draft = Default::default();
                self.metrics.last_step_start_ms = Some(ts_ms);
                self.metrics.tps.on_step_start();
            }
            UiEvent::StepRetrying {
                attempt,
                max_attempts,
                delay_ms,
                reset_draft,
                ts_ms,
                ..
            } => self.retry_step(attempt, max_attempts, delay_ms, reset_draft, ts_ms),
            UiEvent::StepEnd {
                step,
                ts_ms,
                outcome,
                usage,
            } => {
                // 正常的工具步骤先结束生成，再分批派发；排队中的调用此时仍有效。
                if outcome != UiStepOutcome::ToolCalls {
                    self.fail_unfinished_tool_drafts();
                    self.draft = Default::default();
                }
                self.metrics.last_step_start_ms = None;
                self.close_streaming_assistant();
                self.last_step_outcome = Some((step, outcome));
                self.metrics.tps.on_step_end(ts_ms, usage);
            }
            UiEvent::FirstToken { ts_ms } => self.record_first_token(ts_ms),
            UiEvent::ReasoningDelta { text, ts_ms } => {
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
                self.metrics.tps.on_token_delta(&text, ts_ms);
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
            }
            UiEvent::ToolCallDraft {
                call_id,
                name,
                arguments_delta,
                ..
            } => {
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
            UiEvent::Anomaly(summary) => {
                self.side_panel_data.findings.truncate(self.anomalies.len());
                self.side_panel_data.findings.push(summary.clone());
                self.side_panel
                    .tab_changed(crate::side_panel::SidePanelTab::Stats);
                self.anomalies.push(summary.clone());
                self.push_notice(
                    NoticeLevel::Warn,
                    ui_format!("轨迹告警：{summary}", "Trace warning: {summary}"),
                );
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
                let is_internal_diag = (record.level == UiLogLevel::Warn && record.name == "tools")
                    || (record.level == UiLogLevel::Error && record.name == "agent-loop");
                if is_internal_diag && !self.show_diagnostics {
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
            UiEvent::CompactionStarted { trigger } => {
                let label = match trigger.as_str() {
                    "manual" => ui_text("手动压缩中…", "Compacting manually..."),
                    "overflow" => ui_text("溢出恢复压缩中…", "Compacting after overflow..."),
                    "cold-cache" => ui_text("冷缓存整理中…", "Cleaning cold cache..."),
                    _ => ui_text("上下文压缩中…", "Compacting context..."),
                };
                self.set_compacting_state(label);
            }
            UiEvent::CompactionProgress { stage, delta_chars } => {
                let status = match stage.as_str() {
                    "pruned" => {
                        ui_text("压缩中 · 已剪枝大输出", "Compacting · pruned large outputs")
                            .to_string()
                    }
                    "prefill" => {
                        ui_text("压缩中 · prefill…", "Compacting · prefill...").to_string()
                    }
                    "transcript" => {
                        ui_text("压缩中 · 整理记录…", "Compacting · organizing history...")
                            .to_string()
                    }
                    "summary" => ui_format!(
                        "压缩中 · 摘要 {delta_chars} 字",
                        "Compacting · {delta_chars} summary chars"
                    ),
                    other => ui_format!("压缩中 · {other}", "Compacting · {other}"),
                };
                self.set_compacting_state(status);
            }
            UiEvent::CompactionFinished {
                outcome,
                tokens_before,
                tokens_after,
                first_kept_seq,
                summary_preview,
                message,
                is_manual,
            } => {
                self.apply_compaction_finished(
                    outcome,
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

    fn begin_turn(&mut self) {
        let preserved_compaction = match &mut self.activity {
            ActivityState::Agent {
                compaction_status, ..
            } => compaction_status.take(),
            _ => None,
        };
        self.activity = ActivityState::Agent {
            streaming_assistant_open: false,
            compaction_status: preserved_compaction,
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
        if let Some(tps) = self.metrics.tps.on_turn_end() {
            self.metrics.tps_history.push(tps);
            if self.metrics.tps_history.len() > 32 {
                self.metrics.tps_history.remove(0);
            }
        }
        self.refresh_context_breakdown();
    }

    fn retry_step(
        &mut self,
        attempt: usize,
        max_attempts: usize,
        delay_ms: u64,
        reset_draft: bool,
        ts_ms: u128,
    ) {
        if reset_draft {
            self.fail_unfinished_tool_drafts();
        }
        let ActivityState::Agent {
            streaming_assistant_open,
            retry_status,
            ..
        } = &mut self.activity
        else {
            return;
        };
        let seconds = delay_ms.div_ceil(1_000);
        *retry_status = Some(ui_format!(
            "重试 {attempt}/{max_attempts} ({seconds}s)…",
            "Retry {attempt}/{max_attempts} ({seconds}s)..."
        ));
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
