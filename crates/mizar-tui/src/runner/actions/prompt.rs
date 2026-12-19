use mizar_client_core::{ui_format, ui_text};
use std::sync::Arc;

use mizar_agent_loop::{AgentLoop, AgentLoopContextExt, InboxMessage, RunOptions};
use mizar_agent_spine::{HandoffContextExt, HandoffTrigger};
use mizar_client::events::{ActiveTaskKind, LoopClientMsg};
use mizar_client::local_bash::{execute_local_bash_for_session, next_local_bash_call_id};
use mizar_client::mentions;
use mizar_llm::ImageAttachment;
use mizar_tui_ui::app::{NoticeLevel, UiEvent};
use mizar_tui_ui::overlay::{
    ApprovalDecision, PendingColdStartSubmit, PendingProviderSwitch, ProviderSwitchDecision,
};

use super::ActionCtx;
use crate::runner::terminal_io::create_terminal;

fn image_placeholder_tokens(text: &str) -> Vec<String> {
    const PREFIX: &str = "[Image #";
    let mut tokens = Vec::new();
    let mut offset = 0;
    while let Some(rel) = text[offset..].find(PREFIX) {
        let start = offset + rel;
        let after_prefix = &text[start + PREFIX.len()..];
        let digits = after_prefix.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0 {
            let tail = &after_prefix[digits..];
            let tail_len = if tail.starts_with(']') {
                Some(1)
            } else if let Some(summary) = tail.strip_prefix(" · ") {
                summary
                    .find(']')
                    .filter(|&end| !summary[..end].contains('\n'))
                    .map(|end| " · ".len() + end + 1)
            } else {
                None
            };
            if let Some(tail_len) = tail_len {
                let end = start + PREFIX.len() + digits + tail_len;
                tokens.push(text[start..end].to_owned());
                offset = end;
                continue;
            }
        }
        offset = start + PREFIX.len();
    }
    tokens
}

impl ActionCtx<'_> {
    pub(super) fn recall_prompt(&mut self, id: &str) {
        if !self.app.input.is_empty() || self.app.input.has_images() {
            self.app.set_flash(ui_text(
                "请先清空输入框再撤回",
                "Clear the input before recalling",
            ));
            return;
        }
        let Some(msg) = self
            .ctx
            .agent_loop()
            .ok()
            .and_then(|agent| agent.take_inbox_message(&self.active_session.id, id))
        else {
            self.app
                .set_flash(ui_text("消息已领取，无法撤回", "Already claimed"));
            return;
        };
        self.app.close_prompt_selector();
        let tokens = image_placeholder_tokens(&msg.text);
        let mut used_tokens = tokens.clone();
        let mut text = msg.text;
        let images = msg
            .images
            .into_iter()
            .enumerate()
            .map(|(i, img)| {
                let token = tokens.get(i).cloned().unwrap_or_else(|| {
                    let mut n = i + 1;
                    let t = loop {
                        let candidate = format!("[Image #{n}]");
                        if !used_tokens.contains(&candidate) && !text.contains(&candidate) {
                            break candidate;
                        }
                        n += 1;
                    };
                    if !text.is_empty() && !text.ends_with(char::is_whitespace) {
                        text.push(' ');
                    }
                    text.push_str(&t);
                    used_tokens.push(t.clone());
                    t
                });
                (token, img)
            })
            .collect();
        self.app.input.restore_queued_draft(text, images);
        self.app.sync_input_completion_overlay();
        self.app
            .set_flash(ui_text("已撤回，可编辑后重新发送", "Recalled for editing"));
    }
    pub(super) fn discard_prompt(&mut self, id: &str) {
        let ok = self
            .ctx
            .agent_loop()
            .is_ok_and(|a| a.remove_inbox_message(&self.active_session.id, id));
        self.app.set_flash(if ok {
            ui_text("已丢弃待发消息", "Message discarded")
        } else {
            ui_text("消息已领取", "Already claimed")
        });
    }
    pub(super) fn promote_prompt(&mut self, id: &str) {
        let ok = self
            .ctx
            .agent_loop()
            .is_ok_and(|a| a.promote_steer(&self.active_session.id, id));
        self.app.set_flash(if ok {
            ui_text("已改为插话", "Moved to current turn")
        } else {
            ui_text(
                "现在无法插话，消息未修改",
                "Cannot steer now. Message unchanged",
            )
        });
    }
    pub(super) fn spawn_local_bash_run(&mut self, command: String, exclude_from_context: bool) {
        if !self.app.features.local_bash {
            self.app.set_flash(ui_text(
                "本地 Bash 扩展已禁用（disabledPlugins 包含 local-bash）",
                "Bash disabled (local-bash in disabledPlugins)",
            ));
            return;
        }
        if self.app.is_bash_running() {
            self.app.set_flash(ui_text(
                "已有 Bash 命令正在运行，请先按 Esc 取消",
                "Bash already running. Press Esc to cancel.",
            ));
            return;
        }
        if self.app.is_busy() {
            self.app.set_flash(ui_text(
                "模型正在生成中，请等待回合结束或按 Esc 取消后再运行 Bash 命令",
                "Wait for the response or press Esc before running Bash",
            ));
            return;
        }
        if self.app.is_handing_off() {
            self.app.set_flash(ui_text(
                "正在执行上下文交接，请等待完成后再运行 Bash 命令",
                "Wait for handoff before running Bash",
            ));
            return;
        }

        let call_id = next_local_bash_call_id();
        let Ok(agent_loop) = self.ctx.agent_loop() else {
            self.app.push_notice(
                NoticeLevel::Error,
                ui_text("agentLoop 服务未就绪", "Agent loop not ready"),
            );
            return;
        };
        let (run_id, _) = self
            .task_state
            .start(self.active_session.id.clone(), ActiveTaskKind::LocalBash);
        self.app
            .start_local_bash(&call_id, &command, exclude_from_context);

        let session = Arc::clone(self.active_session);
        let task_session_id = session.id.clone();
        let update_session_id = task_session_id.clone();
        let cwd = self.app.workspace.clone();
        let managed_bins = !self.config.isolated;
        let tx = self.loop_tx.clone();
        let update_cid = call_id.clone();
        let update_tx = tx.clone();
        let run_session = Arc::clone(&session);
        let run_call_id = call_id.clone();
        let run_command = command.clone();
        let maintenance = agent_loop.run_maintenance(&task_session_id, move |cancel| async move {
            execute_local_bash_for_session(
                &run_session,
                run_call_id,
                run_command,
                (&cwd, managed_bins),
                exclude_from_context,
                cancel,
                move |preview| {
                    let _ = update_tx.send(LoopClientMsg::Task {
                        run_id,
                        session_id: update_session_id.clone(),
                        event: UiEvent::ToolUpdate {
                            call_id: update_cid.clone(),
                            name: "bash".to_string(),
                            preview: preview.to_string(),
                        },
                    });
                },
            )
            .await
        });
        self.jobs.spawn(async move {
            let ev = match maintenance.await {
                Ok(ev) => ev,
                Err(err) => UiEvent::LocalBashFinished {
                    call_id,
                    command,
                    exclude_from_context,
                    output: Err(err.to_string()),
                },
            };
            let _ = session.flush_async().await;

            let _ = tx.send(LoopClientMsg::Task {
                run_id,
                session_id: task_session_id,
                event: ev,
            });
        });
    }

    fn dispatch_prompt(&mut self, text: String, images: Vec<ImageAttachment>, steer: bool) {
        let Ok(agent_loop) = self.ctx.agent_loop() else {
            self.app.push_notice(
                NoticeLevel::Error,
                ui_text("agentLoop 服务未就绪", "Agent loop not ready"),
            );
            return;
        };
        self.active_session.record_selection(
            self.app.provider.clone(),
            self.app.model.clone(),
            self.app.reasoning_effort,
        );
        let run_opts = RunOptions {
            provider: self.app.provider.clone(),
            model: self.app.model.clone(),
            max_steps: self.app.max_steps,
            reasoning_effort: self.app.reasoning_effort,
            ..RunOptions::default()
        };
        let message = InboxMessage::user(text, images).with_run_options(Some(run_opts));
        let result = if steer {
            agent_loop.steer(&self.active_session.id, message)
        } else {
            agent_loop.followup(&self.active_session.id, message)
        };
        if let Err(err) = result {
            self.app.push_notice(
                NoticeLevel::Error,
                ui_format!("发送消息失败：{err}", "Could not send message: {err}"),
            );
        }
    }

    async fn reject_unhandled_image_mentions(&mut self, prompt: &str) -> bool {
        let enabled = self.app.features.file_mentions;
        if enabled
            && prompt.contains('@')
            && !self.app.active_model_supports_images()
            && mentions::mentions_resolve_any_image(
                &self.config.workspace,
                self.app.restrict_to_workspace,
                prompt,
            )
            .await
        {
            self.app.input.set_text_end(prompt);
            self.app.reject_unsupported_images_notice();
            return true;
        }
        false
    }

    fn maybe_prompt_provider_switch(&mut self, pending: PendingColdStartSubmit) -> bool {
        if self.app.overlay.is_open() || self.app.is_running_activity() || self.app.is_handing_off()
        {
            return false;
        }
        let Ok(handoff) = self.ctx.handoff() else {
            return false;
        };
        let Some(cold_start) = handoff
            .detect_provider_switch_cold_start(self.active_session, self.app.provider.as_deref())
        else {
            return false;
        };
        self.app
            .overlay
            .open_provider_switch(PendingProviderSwitch {
                from_provider: cold_start.from_provider,
                to_provider: cold_start.to_provider,
                target_model: self.app.model.clone().unwrap_or_default(),
                estimated_tokens: cold_start.estimated_tokens,
                pending,
            });
        true
    }

    fn restore_cancelled_prompt(&mut self, pending: PendingColdStartSubmit) {
        if let PendingColdStartSubmit::Prompt { text, images, .. } = pending
            && self.app.input.is_empty()
        {
            self.app.input.set_text_end(&text);
            for image in images {
                let _ = self.app.input.insert_image(None, image);
            }
        }
    }

    fn execute_cold_start_submit(&mut self, pending: PendingColdStartSubmit) {
        match pending {
            PendingColdStartSubmit::Prompt {
                text,
                images,
                steer,
            } => self.dispatch_prompt(text, images, steer),
            PendingColdStartSubmit::ResumeInterruptedTurn => self.execute_resume_interrupted_turn(),
        }
    }

    pub(super) async fn resolve_provider_switch(
        &mut self,
        decision: ProviderSwitchDecision,
        pending: PendingColdStartSubmit,
    ) {
        match decision {
            ProviderSwitchDecision::Cancel => {
                self.restore_cancelled_prompt(pending);
                self.app.set_flash(ui_text("已取消发送", "Cancelled"));
            }
            ProviderSwitchDecision::KeepFullContext => {
                self.execute_cold_start_submit(pending);
            }
            ProviderSwitchDecision::LocalHandoffFirst => {
                let Ok(handoff) = self.ctx.handoff() else {
                    self.execute_cold_start_submit(pending);
                    return;
                };
                let Ok(agent_loop) = self.ctx.agent_loop() else {
                    self.restore_cancelled_prompt(pending);
                    self.app.push_notice(
                        NoticeLevel::Error,
                        ui_text("agentLoop 服务未就绪", "Agent loop not ready"),
                    );
                    return;
                };
                let session = Arc::clone(self.active_session);
                let session_id = session.id.clone();
                let provider = self.app.provider.clone();
                let model = self.app.model.clone();
                let res = agent_loop
                    .run_maintenance(&session_id, move |_cancel| {
                        let session = Arc::clone(&session);
                        async move {
                            handoff.seal_local_now(
                                session,
                                HandoffTrigger::ProviderSwitch,
                                provider.as_deref(),
                                model.as_deref(),
                                "mechanical local handoff before provider switch cold start",
                            )
                        }
                    })
                    .await;
                let _ = self.active_session.flush_async().await;
                match res
                    .map_err(|err| err.to_string())
                    .and_then(|report| report.map_err(|err| err.to_string()))
                {
                    Ok(_) => self.execute_cold_start_submit(pending),
                    Err(err) => {
                        self.restore_cancelled_prompt(pending);
                        self.app.push_notice(
                            NoticeLevel::Warn,
                            ui_format!(
                                "本地压缩失败，已取消发送：{err}",
                                "Local compact failed, cancelled: {err}"
                            ),
                        );
                    }
                }
            }
        }
    }

    pub(super) async fn submit_text(&mut self, text: String, steer: bool) {
        if self.reject_unhandled_image_mentions(&text).await {
            return;
        }
        if self.maybe_prompt_provider_switch(PendingColdStartSubmit::Prompt {
            text: text.clone(),
            images: Vec::new(),
            steer,
        }) {
            return;
        }
        self.dispatch_prompt(text, Vec::new(), steer);
    }

    pub(super) fn submit_images(
        &mut self,
        text: String,
        images: Vec<ImageAttachment>,
        steer: bool,
    ) {
        if !self.app.active_model_supports_images() {
            self.app.reject_unsupported_images_notice();
            return;
        }
        if self.maybe_prompt_provider_switch(PendingColdStartSubmit::Prompt {
            text: text.clone(),
            images: images.clone(),
            steer,
        }) {
            return;
        }
        self.dispatch_prompt(text, images, steer);
    }

    pub(super) fn resume_interrupted_turn(&mut self) {
        if self.task_state.cancel_token().is_some()
            || self.app.is_running_activity()
            || self.app.is_bash_running()
            || self.app.is_handing_off()
        {
            return;
        }
        if AgentLoop::inspect_recoverable_turn(self.active_session).is_none() {
            self.app.can_resume_interrupted_turn = false;
            return;
        }
        if self.maybe_prompt_provider_switch(PendingColdStartSubmit::ResumeInterruptedTurn) {
            return;
        }
        self.execute_resume_interrupted_turn();
    }

    fn execute_resume_interrupted_turn(&mut self) {
        if self.task_state.cancel_token().is_some()
            || self.app.is_running_activity()
            || self.app.is_bash_running()
            || self.app.is_handing_off()
        {
            return;
        }
        if AgentLoop::inspect_recoverable_turn(self.active_session).is_none() {
            self.app.can_resume_interrupted_turn = false;
            return;
        }
        let Ok(agent_loop) = self.ctx.agent_loop() else {
            self.app.push_notice(
                NoticeLevel::Error,
                ui_text("agentLoop 服务未就绪", "Agent loop not ready"),
            );
            return;
        };
        let (run_id, cancel) = self
            .task_state
            .start(self.active_session.id.clone(), ActiveTaskKind::AgentRun);
        self.app.begin_resume_turn();

        self.active_session.record_selection(
            self.app.provider.clone(),
            self.app.model.clone(),
            self.app.reasoning_effort,
        );

        let session = Arc::clone(self.active_session);
        let task_session_id = session.id.clone();
        let run_opts = RunOptions {
            prepare_input: None,
            provider: self.app.provider.clone(),
            model: self.app.model.clone(),
            max_steps: self.app.max_steps,
            max_tokens: None,
            temperature: None,
            reasoning_effort: self.app.reasoning_effort,
            images: Vec::new(),
            metadata: None,
        };
        let tx = self.loop_tx.clone();
        self.jobs.spawn(async move {
            let res = agent_loop
                .resume_turn_with_options(Arc::clone(&session), cancel, run_opts)
                .await
                .map_err(|e| e.to_string());
            let _ = session.flush_async().await;
            let _ = tx.send(LoopClientMsg::Task {
                run_id,
                session_id: task_session_id,
                event: UiEvent::RunFinished(res),
            });
        });
    }

    pub(super) fn cancel_run(&mut self) {
        self.app
            .overlay
            .resolve_all_approvals(ApprovalDecision::Deny);
        if let Ok(agent_loop) = self.ctx.agent_loop() {
            agent_loop.cancel(&self.active_session.id, true);
        }
        self.task_state.cancel_active();
    }

    pub(super) async fn open_external_editor(&mut self) {
        let draft = self.app.input.expand_text();
        let tmp_path = std::env::temp_dir().join(format!("mizar-draft-{}.md", std::process::id()));
        if let Err(err) = std::fs::write(&tmp_path, &draft) {
            self.app.push_notice(
                NoticeLevel::Error,
                ui_format!("写入临时草稿文件失败：{err}", "Could not save draft: {err}"),
            );
            return;
        }
        let editor_cmd = std::env::var("VISUAL")
            .or_else(|_| std::env::var("EDITOR"))
            .unwrap_or_else(|_| "vi".to_string());
        let mut parts = editor_cmd.split_whitespace();
        let bin = parts.next().unwrap_or("vi").to_string();
        let extra_args: Vec<String> = parts.map(ToString::to_string).collect();

        self.terminal.session.pause();
        let _ = self
            .terminal
            .session
            .guard
            .borrow_mut()
            .suspend_for_external_editor();
        *self.terminal_suspended = true;
        let status = match tokio::process::Command::new(&bin)
            .args(&extra_args)
            .arg(&tmp_path)
            .spawn()
        {
            Ok(mut child) => loop {
                tokio::select! {
                    res = child.wait() => break res,
                    _ = self.job_control.recv_stop() => {
                        self.job_control.stop_self();
                    }
                }
            },
            Err(err) => Err(err),
        };
        self.job_control.drain_pending();
        if mizar_tui_ui::terminal::is_foreground_tty() {
            let session = &self.terminal.session;
            let _ = session
                .guard
                .borrow_mut()
                .resume_after_external_editor(self.app.viewport.mouse_capture_enabled);
            if let Ok(rebuilt) = create_terminal(session) {
                *self.terminal = rebuilt;
            }
            self.app.prepare_full_redraw();
            *self.terminal_suspended = false;
        }

        match status {
            Ok(s) if s.success() => match std::fs::read_to_string(&tmp_path) {
                Ok(edited) => {
                    let clean = edited.strip_suffix('\n').unwrap_or(&edited);
                    self.app.input.apply_external_edit(clean);
                    self.app.sync_input_completion_overlay();
                    self.app.set_flash(ui_text(
                        "✓ 已从外部编辑器同步草稿",
                        "Draft synced from editor",
                    ));
                }
                Err(err) => {
                    self.app.push_notice(
                        NoticeLevel::Error,
                        ui_format!(
                            "读取编辑结果失败：{err}",
                            "Could not read edited draft: {err}"
                        ),
                    );
                }
            },
            Ok(s) => {
                self.app.push_notice(
                    NoticeLevel::Warn,
                    ui_format!(
                        "外部编辑器 `{bin}` 退出码：{:?}",
                        "Editor `{bin}` exited with code {:?}",
                        s.code()
                    ),
                );
            }
            Err(err) => {
                self.app.push_notice(
                    NoticeLevel::Error,
                    ui_format!(
                        "启动外部编辑器 `{bin}` 失败：{err}",
                        "Could not start editor `{bin}`: {err}"
                    ),
                );
            }
        }
        let _ = std::fs::remove_file(&tmp_path);
    }
}
