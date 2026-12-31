use mizar_client_core::{
    ActivityState, NoticeLevel, SessionReplayItem, SessionViewData, ToolExtraMeta, ToolState,
};
use mizar_client_core::{ui_format, ui_text};
use mizar_llm_types::ContentBlock;

use super::{
    AppState, ChatItem, ContextBytes, StepDraft, bash_inline_meta, extract_inline_meta,
    format_bash_display, short_id, summarize_tool_args, summarize_tool_result, truncate_display,
};
use crate::mentions::FILE_MENTIONS_SOURCE;
use crate::overlay::{ApprovalDecision, SessionTreeEntry};
use crate::side_panel::{ContextBreakdownSnapshot, SidePanelTab};

impl AppState {
    pub fn refresh_context_breakdown(&mut self) {
        let ContextBytes {
            user: user_chars,
            assistant: asst_chars,
            reasoning: reason_chars,
            tools: tool_chars,
        } = self.context_bytes;
        self.side_panel.tab_changed(SidePanelTab::Context);
        self.side_panel.tab_changed(SidePanelTab::Stats);
        let est = |chars: usize| -> u64 { (chars as u64).div_ceil(4) };
        let user_est = est(user_chars);
        let asst_est = est(asst_chars);
        let reason_est = est(reason_chars);
        let tool_est = est(tool_chars);
        let body_est = user_est + asst_est + reason_est + tool_est;
        let measured = self.metrics.last_prompt_tokens.filter(|v| *v > 0);
        let (system_tokens, user_tokens, assistant_tokens, reasoning_tokens, tool_tokens) =
            match measured {
                Some(total) => {
                    if body_est == 0 {
                        (total, 0, 0, 0, 0)
                    } else {
                        let sys = (total / 10).max(512).min(total);
                        let body_budget = total.saturating_sub(sys);
                        let alloc = |part: u64| -> u64 {
                            ((part as u128 * body_budget as u128) / body_est as u128) as u64
                        };
                        let u = alloc(user_est);
                        let a = alloc(asst_est);
                        let r = alloc(reason_est);
                        let t = alloc(tool_est);
                        let rem = body_budget.saturating_sub(u + a + r + t);
                        (sys + rem, u, a, r, t)
                    }
                }
                None => (512, user_est, asst_est, reason_est, tool_est),
            };
        self.side_panel_data.context = ContextBreakdownSnapshot {
            system_tokens,
            user_tokens,
            assistant_tokens,
            reasoning_tokens,
            tool_tokens,
            context_window: self.active_context_window(),
            tps: self.metrics.tps.rate(),
            tps_estimated: self.metrics.tps.is_estimated(),
            ttft_ms: self.metrics.last_ttft_ms,
            tps_history: self.metrics.tps_history.clone(),
            ttft_history: self.metrics.ttft_history.clone(),
            cache_read_tokens: self.metrics.total_usage.cache_read_tokens.unwrap_or(0),
            history_reuse_rate: self.metrics.total_usage.history_reuse_rate,
            cache_missed_tokens: self.metrics.total_usage.cache_missed_tokens,
            cache_write_tokens: self.metrics.total_usage.cache_write_tokens.unwrap_or(0),
            input_tokens: self.metrics.total_usage.input_tokens,
            output_tokens: self.metrics.total_usage.output_tokens,
            total_tokens: self.metrics.total_usage.grand_total(),
            last_prompt_tokens: measured,
        };
        self.side_panel_data.findings.truncate(self.anomalies.len());
    }

    pub fn reset_for_new_session(
        &mut self,
        session_id: impl Into<String>,
        session_title: Option<String>,
    ) {
        self.reset_session(session_id.into(), session_title);
        self.push_startup_notice(
            NoticeLevel::Info,
            ui_format!(
                "已开启新会话 ({})",
                "New session ({})",
                short_id(&self.session_id)
            ),
        );
    }

    fn reset_session(&mut self, session_id: String, session_title: Option<String>) {
        self.session_id = session_id;
        self.session_title = session_title;
        self.pending_settings_model_pick = None;
        self.overlay.resolve_all_approvals(ApprovalDecision::Deny);
        self.items.clear();
        self.welcome_notice_count = 0;
        self.draft = StepDraft::default();
        self.tool_extras.clear();
        self.item_cache.clear();
        self.revisions.bump_all_for_session();
        self.item_meta.clear();
        self.user_items.clear();
        self.call_indices.clear();
        self.context_bytes = ContextBytes::default();
        self.side_panel_data.files.clear();
        self.side_panel_data.findings.clear();
        self.side_panel.changed();
        self.touched_files.clear();
        self.anomalies.clear();
        self.overlay.jobs = Default::default();
        self.wake_source = None;
        self.close_prompt_selector();
        self.overlay.tasks = Default::default();
        self.activity = ActivityState::Idle;
        self.always_allowed_tools.clear();
        self.selection.clear();
        self.metrics.reset_for_session();
        self.viewport.reset_for_session();
        self.dismissed_mention = None;
        self.last_turn_end_reason = None;
        self.can_resume_interrupted_turn = false;
        self.interrupted_draft_start = None;
        self.failed_draft_tool_ids.clear();
        self.last_step_outcome = None;
        self.last_program_status = None;
        self.refresh_context_breakdown();
    }

    pub fn restore_session_view(&mut self, view: SessionViewData) {
        self.reset_session(view.session_id, view.session_title);
        self.metrics.total_usage = view.total_usage;
        self.metrics.last_prompt_tokens = view.last_prompt_tokens;

        for item in view.items {
            match item {
                SessionReplayItem::User { text } => {
                    self.push_item(ChatItem::User { text });
                }
                SessionReplayItem::ContextNotice { source, text } => {
                    self.push_item(ChatItem::Notice {
                        level: NoticeLevel::Info,
                        text: summarize_context_notice_for_replay(&source, &text),
                    });
                }
                SessionReplayItem::Notice { level, text } => {
                    self.push_item(ChatItem::Notice { level, text });
                }
                SessionReplayItem::Handoff {
                    segment_id,
                    title,
                    tags,
                    summary,
                    first_kept_seq,
                } => {
                    let tag_badge = if tags.is_empty() {
                        String::new()
                    } else {
                        format!(" [{}]", tags.join(", "))
                    };
                    self.push_item(ChatItem::Notice {
                        level: NoticeLevel::Info,
                        text: ui_format!(
                            "[上下文交接 {segment_id} · {title}{tag_badge}（保留自 #{first_kept_seq}）]\n{summary}",
                            "[Context handoff {segment_id} · {title}{tag_badge} (kept from #{first_kept_seq})]\n{summary}"
                        ),
                    });
                }
                SessionReplayItem::Assistant { blocks } => {
                    let mut reasoning = String::new();
                    let mut text = String::new();
                    let mut calls = Vec::new();
                    for b in blocks {
                        match b {
                            ContentBlock::Reasoning { text: thinking } => {
                                if !thinking.trim().is_empty() {
                                    if !reasoning.is_empty() {
                                        reasoning.push('\n');
                                    }
                                    reasoning.push_str(&thinking);
                                }
                            }
                            ContentBlock::Text { text: t } => text.push_str(&t),
                            ContentBlock::ToolCall {
                                id,
                                name,
                                arguments,
                            } => calls.push((id, name, arguments)),
                        }
                    }
                    if !reasoning.is_empty() || !text.is_empty() {
                        self.push_item(ChatItem::Assistant { reasoning, text });
                    }
                    for (id, name, arguments) in calls {
                        self.reserve_tool_call_id(&id);
                        let args_summary = summarize_tool_args(&arguments);
                        self.record_touched_file(&name, &arguments);
                        self.tool_extras.insert(
                            id.clone(),
                            ToolExtraMeta {
                                full_content: String::new(),
                                diff_raw: None,
                                full_args: arguments,
                                inline_meta: None,
                                exclude_from_context: false,
                            },
                        );
                        self.push_item(ChatItem::ToolCall {
                            id,
                            name,
                            args_summary,
                            status: ToolState::Running,
                            output_preview: String::new(),
                        });
                    }
                }
                SessionReplayItem::ToolResult {
                    tool_call_id,
                    details,
                    content,
                    is_error,
                } => {
                    let mut matched_name = String::new();
                    let pos = self.call_indices.get(&tool_call_id).copied();
                    if let Some(idx) = pos
                        && let ChatItem::ToolCall {
                            name,
                            status,
                            output_preview,
                            ..
                        } = &mut self.items[idx]
                    {
                        matched_name = name.clone();
                        *status = if is_error {
                            ToolState::Error
                        } else {
                            ToolState::Done
                        };
                        *output_preview = summarize_tool_result(
                            &matched_name,
                            &content,
                            details.as_ref(),
                            is_error,
                        );
                    }
                    let inline_meta = (!matched_name.is_empty())
                        .then(|| {
                            extract_inline_meta(&matched_name, &content, details.as_ref(), is_error)
                        })
                        .flatten();
                    let ext = self.tool_extras.entry(tool_call_id).or_default();
                    ext.full_content = content;
                    ext.inline_meta = inline_meta;
                    if let Some(idx) = pos {
                        self.update_tool_size(idx);
                    }
                }
                SessionReplayItem::BashExecution {
                    command,
                    output,
                    exit_code,
                    cancelled,
                    exclude_from_context,
                } => {
                    let call_id = format!("bash-replay-{}", self.items.len());
                    let status = if cancelled {
                        ToolState::Blocked
                    } else if exit_code.unwrap_or(0) != 0 {
                        ToolState::Error
                    } else {
                        ToolState::Done
                    };
                    let display = format_bash_display(&output, exit_code, cancelled);
                    let inline_meta = bash_inline_meta(exclude_from_context, exit_code, cancelled);
                    self.apply_local_bash_completion(
                        call_id,
                        &command,
                        exclude_from_context,
                        display,
                        status,
                        inline_meta,
                    );
                }
            }
        }
        self.can_resume_interrupted_turn = view.can_resume_interrupted_turn;
        if view.can_resume_interrupted_turn {
            for idx in 0..self.items.len() {
                if let ChatItem::ToolCall { status, .. } = &mut self.items[idx]
                    && *status == ToolState::Running
                {
                    *status = ToolState::Error;
                    self.item_changed(idx);
                }
            }
        }
        self.push_notice(NoticeLevel::Info, view.finish_notice);
        self.refresh_context_breakdown();
        self.scroll_to_bottom();
    }

    pub fn open_session_tree_with(&mut self, entries: Vec<SessionTreeEntry>) {
        if entries.is_empty() {
            self.push_notice(
                NoticeLevel::Info,
                ui_text("当前会话尚无事件记录", "No events in this session"),
            );
            return;
        }
        self.overlay.open_session_tree(entries);
    }
}

pub(crate) fn summarize_context_notice_for_replay(source: &str, text: &str) -> String {
    if source == "background-jobs" {
        let header = text.split("\noutput:").next().unwrap_or(text);
        if let Some((prefix, rest)) = header.rsplit_once(" status=") {
            let label = prefix.split_once(" label=").map_or("bash", |(_, cmd)| cmd);
            let label =
                truncate_display(&label.split_whitespace().collect::<Vec<_>>().join(" "), 64);
            let mut fields = rest.split_whitespace();
            let status = fields.next().unwrap_or("");
            let exit = fields.next().unwrap_or("");
            let ms = fields
                .next()
                .and_then(|v| v.strip_prefix("duration_ms="))
                .and_then(|n| n.parse::<f64>().ok())
                .unwrap_or_default();
            let state = match status {
                "completed" => ui_text("✓ 后台任务完成", "✓ Job finished"),
                "killed" => ui_text("■ 后台任务已停止", "■ Job stopped"),
                "timed_out" => ui_text("后台任务超时", "Job timed out"),
                _ => ui_text("✗ 后台任务失败", "✗ Job failed"),
            };
            return format!("{state} · {label} · {:.1}s · {exit}", ms / 1000.0);
        }
    }
    if source == "schedule" || source == "subagent" {
        let label = match source {
            "schedule" => ui_text("◷ 定时提醒", "◷ Reminder"),
            _ if text.starts_with("[subagent failed]") => ui_text("✗ 子代理失败", "✗ Agent failed"),
            _ => ui_text("✓ 子代理报告", "✓ Agent report"),
        };
        let header = text.lines().next().unwrap_or("");
        let title = header.split_once("] ").map_or(header, |(_, s)| s);
        if source == "subagent"
            && let Some(report) = text.lines().skip(2).find(|line| !line.trim().is_empty())
        {
            return format!(
                "{label} · {}\n{}",
                truncate_display(title, 74),
                truncate_display(report.trim(), 96)
            );
        }
        return format!("{label} · {}", truncate_display(title, 90));
    }
    if source == "skill-catalog" {
        return ui_text(
            "[skill-catalog] 已加载可用技能目录",
            "[skill-catalog] Available skills loaded",
        )
        .to_string();
    }
    if source == "skill-invocation" {
        let name = text
            .lines()
            .next()
            .and_then(|line| line.strip_prefix(r#"<skill_content name=""#))
            .and_then(|rest| rest.strip_suffix(r#"">"#))
            .filter(|name| !name.is_empty());
        return match name {
            Some(name) => ui_format!("已加载技能 /{name}", "Loaded skill /{name}"),
            None => ui_text("已加载技能", "Skill loaded").to_string(),
        };
    }
    if source == FILE_MENTIONS_SOURCE {
        let mut refs = Vec::new();
        for line in text.lines() {
            let trimmed = line.trim();
            if (trimmed.starts_with("<attached-file ")
                || trimmed.starts_with("<attached-directory ")
                || trimmed.starts_with("<attached-image "))
                && let Some(p_start) = trimmed.find("path=\"")
            {
                let after = &trimmed[p_start + 6..];
                if let Some(p_end) = after.find('"') {
                    let path = &after[..p_end];
                    if !path.is_empty() && !refs.iter().any(|r| r == path) {
                        refs.push(path.to_string());
                    }
                }
            }
        }
        return if refs.is_empty() {
            ui_text(
                "[file-mentions] 已附加引用内容",
                "[file-mentions] Attached referenced content",
            )
            .to_string()
        } else {
            ui_format!(
                "[file-mentions] 已附加引用：{}",
                "[file-mentions] Attached: {}",
                refs.join(", ")
            )
        };
    }
    if source == "agent-instructions" {
        let mut paths = Vec::new();
        for line in text.lines() {
            let extracted = line
                .strip_prefix("Instructions from: ")
                .or_else(|| line.strip_prefix("Additional instructions from: "))
                .or_else(|| line.strip_prefix("Updated instructions from: "))
                .or_else(|| line.strip_prefix("Instructions removed: "));
            if let Some(rest) = extracted {
                let path_part = rest.split(" (").next().unwrap_or(rest).trim();
                if !path_part.is_empty() && !paths.iter().any(|p| p == path_part) {
                    paths.push(path_part.to_string());
                }
            }
        }
        return if paths.is_empty() {
            format!(
                "[{source}] {}",
                truncate_display(&text.replace('\n', " "), 96)
            )
        } else {
            ui_format!(
                "[{source}] 已加载指令：{}",
                "[{source}] Instructions loaded: {}",
                paths.join(", ")
            )
        };
    }
    if source == "environment-context" {
        let extract_tag = |tag: &str| -> Option<&str> {
            let open = format!("<{tag}>");
            let close = format!("</{tag}>");
            let rest = text.split_once(&open)?.1;
            let val = rest.split_once(&close)?.0.trim();
            (!val.is_empty()).then_some(val)
        };
        return match (extract_tag("cwd"), extract_tag("current_date")) {
            (Some(cwd), Some(date)) => format!("[{source}] {cwd} ({date})"),
            (Some(cwd), None) => format!("[{source}] {cwd}"),
            (None, Some(date)) => format!("[{source}] ({date})"),
            (None, None) => ui_format!(
                "[{source}] 已注入运行环境上下文",
                "[{source}] Runtime context added"
            ),
        };
    }
    format!("[{source}] {text}")
}
