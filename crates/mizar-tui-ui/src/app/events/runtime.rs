//! 工具卡片生命周期、Token 用量、日志、本地 Bash、审批与上下文压缩事件归约。

use mizar_client_core::tool_format::{MAX_ARGS_SUMMARY_COLS, truncate_display};
use mizar_client_core::{ui_format, ui_text};
use serde_json::Value;

use crate::app::{
    ActivityState, AppState, ChatItem, NoticeLevel, ToolExtraMeta, ToolState, UiTurnEndReason,
    bash_inline_meta, bash_scope_label, extract_inline_meta, summarize_live_preview,
    summarize_tool_args, summarize_tool_result,
};
use crate::terminal::{ProgramStatusState, emit_terminal_progress};

impl AppState {
    pub(super) fn tool_call_index(&self, call_id: &str) -> Option<usize> {
        self.call_indices.get(call_id).copied()
    }

    pub(in crate::app) fn reserve_tool_call_id(&mut self, call_id: &str) -> Option<usize> {
        if !self.tool_extras.contains_key(call_id) {
            return None;
        }
        let idx = self.tool_call_index(call_id)?;
        if self.draft.first_item.is_some_and(|start| idx >= start) {
            return Some(idx);
        }
        // 有些端点每步从同一个标识重新计数，历史卡片仍需保留自己的参数和回执。
        if let ChatItem::ToolCall { id, .. } = &mut self.items[idx] {
            self.call_indices.remove(call_id);
            *id = format!("history:{}:{idx}:{call_id}", self.session_id);
            self.call_indices.insert(id.clone(), idx);
            if let Some(extra) = self.tool_extras.remove(call_id) {
                self.tool_extras.insert(id.clone(), extra);
            }
        }
        None
    }

    pub(super) fn apply_tool_arguments(
        &mut self,
        id: String,
        name: String,
        arguments: String,
        status: ToolState,
    ) {
        let pos = self.reserve_tool_call_id(&id);
        if pos.is_none() || status == ToolState::Running {
            self.close_streaming_assistant();
            self.metrics.reveal.snap_all();
        }
        let extra = self.tool_extras.entry(id.clone()).or_default();
        let args_summary = if status == ToolState::Drafting {
            extra.full_args.push_str(&arguments);
            // 未闭合的参数也要有稳定的单行摘要，大段脚本只取标题可用的前缀。
            truncate_display(&extra.full_args, MAX_ARGS_SUMMARY_COLS)
        } else {
            extra.full_args = arguments;
            summarize_tool_args(&extra.full_args)
        };
        let card = ChatItem::ToolCall {
            id,
            name,
            args_summary,
            status,
            output_preview: String::new(),
        };
        let idx = if let Some(idx) = pos {
            self.items[idx] = card;
            idx
        } else {
            self.push_item(card);
            self.items.len() - 1
        };
        self.draft.first_item.get_or_insert(idx);
        self.update_tool_size(idx);
        self.item_changed(idx);
    }

    pub(super) fn fail_unfinished_tool_drafts(&mut self) {
        if let Some(start) = self.draft.first_item {
            for idx in start..self.items.len() {
                if let ChatItem::ToolCall { status, .. } = &mut self.items[idx]
                    && *status == ToolState::Drafting
                {
                    *status = ToolState::Error;
                    self.item_changed(idx);
                }
            }
        }
    }

    pub(in crate::app) fn apply_local_bash_completion(
        &mut self,
        call_id: String,
        command: &str,
        exclude_from_context: bool,
        display: String,
        status: ToolState,
        inline_meta: String,
    ) -> usize {
        let failed = !matches!(status, ToolState::Done);
        let preview = summarize_tool_result("bash", &display, None, failed);
        let idx = if let Some(pos) = self.tool_call_index(&call_id) {
            if let ChatItem::ToolCall {
                status: st,
                output_preview,
                ..
            } = &mut self.items[pos]
            {
                *st = status;
                *output_preview = preview;
            }
            pos
        } else {
            let args_json = serde_json::json!({ "command": command }).to_string();
            let args_summary = summarize_tool_args(&args_json);
            self.tool_extras
                .entry(call_id.clone())
                .or_insert_with(|| ToolExtraMeta {
                    full_args: args_json,
                    exclude_from_context,
                    ..Default::default()
                });
            self.push_item(ChatItem::ToolCall {
                id: call_id.clone(),
                name: "bash".to_string(),
                args_summary,
                status,
                output_preview: preview,
            });
            self.items.len() - 1
        };
        let ext = self.tool_extras.entry(call_id).or_default();
        ext.full_content = display;
        ext.inline_meta = Some(inline_meta);
        ext.exclude_from_context = exclude_from_context;
        self.update_tool_size(idx);
        idx
    }

    pub(super) fn update_tool_preview(&mut self, call_id: String, preview: String) {
        let pos = self.tool_call_index(&call_id);
        if let Some(pos) = pos
            && let ChatItem::ToolCall { output_preview, .. } = &mut self.items[pos]
        {
            *output_preview = summarize_live_preview(&preview);
        }
        if let Some(ext) = self.tool_extras.get_mut(&call_id) {
            ext.full_content = preview;
        }
        if let Some(pos) = pos {
            self.update_tool_size(pos);
            self.item_changed(pos);
        }
    }

    pub(super) fn apply_tool_result(
        &mut self,
        call_id: String,
        name: String,
        content: String,
        is_error: bool,
        blocked: bool,
        details: Option<Value>,
    ) {
        let status = if blocked {
            ToolState::Blocked
        } else if is_error {
            ToolState::Error
        } else {
            ToolState::Done
        };
        let failed = is_error || blocked;
        let inline_meta = extract_inline_meta(&name, &content, details.as_ref(), failed);
        let preview = summarize_tool_result(&name, &content, details.as_ref(), failed);
        let diff_raw = if !failed && name == "edit" {
            details.and_then(|mut d| match d.get_mut("diff")?.take() {
                Value::String(diff) => Some(diff),
                _ => None,
            })
        } else {
            None
        };
        {
            let extra = self.tool_extras.entry(call_id.clone()).or_default();
            extra.full_content = content;
            extra.diff_raw = diff_raw;
            extra.inline_meta = inline_meta;
        }
        let idx = if let Some(pos) = self.tool_call_index(&call_id) {
            if let ChatItem::ToolCall {
                status: st,
                output_preview,
                ..
            } = &mut self.items[pos]
            {
                *st = status;
                *output_preview = preview;
            }
            pos
        } else {
            self.push_item(ChatItem::ToolCall {
                id: call_id,
                name,
                args_summary: String::new(),
                status,
                output_preview: preview,
            });
            self.items.len() - 1
        };
        self.update_tool_size(idx);
        self.item_changed(idx);
    }

    pub(super) fn record_usage(&mut self, usage: mizar_llm_types::TokenUsage) {
        self.metrics.total_usage.input_tokens = self
            .metrics
            .total_usage
            .input_tokens
            .saturating_add(usage.input_tokens);
        self.metrics.total_usage.output_tokens = self
            .metrics
            .total_usage
            .output_tokens
            .saturating_add(usage.output_tokens);
        if let Some(cr) = usage.cache_read_tokens {
            self.metrics.total_usage.cache_read_tokens = Some(
                self.metrics
                    .total_usage
                    .cache_read_tokens
                    .unwrap_or(0)
                    .saturating_add(cr),
            );
        }
        if let Some(cw) = usage.cache_write_tokens {
            self.metrics.total_usage.cache_write_tokens = Some(
                self.metrics
                    .total_usage
                    .cache_write_tokens
                    .unwrap_or(0)
                    .saturating_add(cw),
            );
        }
        // 口径统一由 `TokenUsage::grand_total` 定义：input 只是缓存未命中的净额，
        // 漏掉 cache_read / cache_write 会把开了 prompt cache 的会话读成个位数百分比。
        self.metrics.total_usage.total_tokens = Some(self.metrics.total_usage.grand_total());
        // 上下文占用估算用「最近一次请求」的 prompt 全量，而不是累计值。
        let last = usage.prompt_tokens();
        if last > 0 {
            self.metrics.last_prompt_tokens = Some(last);
        }
        self.refresh_context_breakdown();
    }

    pub(super) fn finish_run(&mut self, res: Result<String, String>) {
        if matches!(self.activity, ActivityState::Agent { .. }) {
            self.activity = ActivityState::Idle;
        }
        self.metrics.reveal.snap_all();
        emit_terminal_progress(false);
        if let Err(err) = res
            && !err.contains("request aborted")
        {
            self.push_notice(
                NoticeLevel::Error,
                ui_format!("请求失败：{err}", "Request failed: {err}"),
            );
            self.record_program_status(ProgramStatusState::Error, None, Some("Request failed"));
            if self.last_turn_end_reason.is_none() {
                self.last_turn_end_reason = Some(UiTurnEndReason::Error { message: err });
            }
        }
        self.refresh_context_breakdown();
    }

    pub(super) fn finish_local_bash(
        &mut self,
        call_id: String,
        command: String,
        exclude_from_context: bool,
        output: Result<crate::app::LocalBashOutput, String>,
    ) {
        if matches!(self.activity, ActivityState::LocalBash) {
            self.activity = ActivityState::Idle;
        }
        let (display, status, inline_meta) = match output {
            Ok(out) => {
                let status = if out.cancelled {
                    ToolState::Blocked
                } else if out.exit_code.unwrap_or(0) != 0 {
                    ToolState::Error
                } else {
                    ToolState::Done
                };
                let meta = bash_inline_meta(exclude_from_context, out.exit_code, out.cancelled);
                (out.display, status, meta)
            }
            Err(err) => (
                err,
                ToolState::Error,
                ui_format!(
                    "{} · 失败",
                    "{} · failed",
                    bash_scope_label(exclude_from_context)
                ),
            ),
        };
        let idx = self.apply_local_bash_completion(
            call_id,
            &command,
            exclude_from_context,
            display,
            status,
            inline_meta,
        );
        self.item_changed(idx);
        self.refresh_context_breakdown();
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn apply_compaction_finished(
        &mut self,
        outcome: String,
        tokens_before: Option<u64>,
        tokens_after: Option<u64>,
        first_kept_seq: Option<u64>,
        summary_preview: Option<String>,
        message: Option<String>,
        is_manual: bool,
    ) {
        match &mut self.activity {
            ActivityState::Agent {
                compaction_status, ..
            } => *compaction_status = None,
            ActivityState::Compacting { .. } => self.activity = ActivityState::Idle,
            _ => {}
        }
        // 遵循 dsh-TUI 原则：total_usage 计费读数永不随压缩回退，仅刷新上下文占用视图
        if outcome == "compacted"
            && let Some(after) = tokens_after.filter(|&v| v > 0)
        {
            self.metrics.last_prompt_tokens = Some(after);
        }
        self.refresh_context_breakdown();

        match outcome.as_str() {
            "compacted" => {
                let kept_tag = first_kept_seq
                    .map(|s| ui_format!("保留自 #{s}", "kept from #{s}"))
                    .unwrap_or_else(|| ui_text("已折叠", "collapsed").to_string());
                let tok_tag = match (tokens_before, tokens_after) {
                    (Some(b), Some(a)) => {
                        let saved = b.saturating_sub(a);
                        format!(" · {b} → {a} tok (↓{saved})")
                    }
                    _ => String::new(),
                };
                let body = summary_preview
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| format!("\n{s}"))
                    .unwrap_or_default();
                self.push_notice(
                    NoticeLevel::Info,
                    ui_format!(
                        "✓ 上下文压缩完成（{kept_tag}{tok_tag}）{body}",
                        "Context compacted ({kept_tag}{tok_tag}){body}"
                    ),
                );
            }
            "skipped" => {
                if is_manual {
                    let reason = message.unwrap_or_else(|| {
                        ui_text(
                            "当前历史较短，暂无可压缩段落",
                            "Not enough history to compact",
                        )
                        .into()
                    });
                    self.push_notice(
                        NoticeLevel::Info,
                        ui_format!("跳过压缩：{reason}", "Skipped compaction: {reason}"),
                    );
                }
            }
            "failed" => {
                let err_msg =
                    message.unwrap_or_else(|| ui_text("未知错误", "Unknown error").into());
                if !err_msg.contains("request aborted") {
                    self.push_notice(
                        NoticeLevel::Warn,
                        ui_format!("上下文压缩失败：{err_msg}", "Compaction failed: {err_msg}"),
                    );
                }
            }
            _ => {}
        }
    }
}
