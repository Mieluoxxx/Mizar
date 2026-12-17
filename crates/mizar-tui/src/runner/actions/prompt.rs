//! 代理回合派发、本地 `!`/`!!` Bash 执行、中断取消与外部编辑器唤起。

use mizar_client_core::{ui_format, ui_text};
use std::sync::Arc;

use mizar_agent_loop::{AgentLoop, AgentLoopContextExt, RunOptions, SteerInput};
use mizar_client::events::{ActiveTaskKind, LoopClientMsg, PendingPrompt};
use mizar_client::local_bash::{execute_local_bash_for_session, next_local_bash_call_id};
use mizar_client::mentions;
use mizar_client_core::HostExtensionFlags;
use mizar_llm::ImageAttachment;
use mizar_tui_ui::app::{NoticeLevel, UiEvent};
use mizar_tui_ui::overlay::ApprovalDecision;

use super::ActionCtx;
use crate::runner::terminal_io::create_terminal;

impl ActionCtx<'_> {
    fn spawn_agent_run(&mut self, prompt: String, images: Vec<ImageAttachment>) {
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
        self.app.can_resume_interrupted_turn = false;
        self.app.set_busy_state(true);

        // 每次真正发请求前快照当前选择：`/model`、Ctrl+L 选择器、`/effort`、Shift+Tab、`/settings`
        // 五条路最终都汇到这里，无需在 UI 层（纯前端、无 Session 句柄）重复埋点。
        // `record_selection` 内部去重，与最新一条相同时不写。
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
            max_steps: self.config.max_steps,
            max_tokens: None,
            temperature: None,
            reasoning_effort: self.app.reasoning_effort,
            images,
            metadata: None,
        };
        let tx = self.loop_tx.clone();
        self.jobs.spawn(async move {
            let res = agent_loop
                .run_with_options(Arc::clone(&session), prompt, cancel, run_opts)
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
        let (run_id, cancel) = self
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

        self.jobs.spawn(async move {
            let ev = execute_local_bash_for_session(
                &session,
                call_id,
                command,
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
            .await;
            let _ = session.flush_async().await;

            let _ = tx.send(LoopClientMsg::Task {
                run_id,
                session_id: task_session_id,
                event: ev,
            });
        });
    }

    fn dispatch_prompt(&mut self, text: String, images: Vec<ImageAttachment>, steer: bool) {
        if steer
            && self
                .task_state
                .active_task()
                .is_some_and(|t| t.kind == ActiveTaskKind::AgentRun)
        {
            if let Ok(agent_loop) = self.ctx.agent_loop()
                && agent_loop.steer(
                    &self.active_session.id,
                    SteerInput {
                        input: text.clone(),
                        images: images.clone(),
                        metadata: None,
                    },
                )
            {
                self.app.pending_steers += 1;
                return;
            }
            // 回合刚好收尾关闭 steer 窗口时，不中断当前收尾，顺延到 RunFinished 后立即发出。
            let pending = if images.is_empty() {
                PendingPrompt::text(text)
            } else {
                PendingPrompt::with_images(text, images)
            };
            if let Some(prev) = self.task_state.defer_prompt_after_finish(pending) {
                let labeled = prev
                    .images
                    .into_iter()
                    .enumerate()
                    .map(|(idx, img)| (format!("[image #{}]", idx + 1), img))
                    .collect();
                self.app.queue.enqueue_front(prev.text, labeled);
            }
            return;
        }
        if self.app.is_bash_running() || self.app.is_handing_off() {
            let labeled = images
                .into_iter()
                .enumerate()
                .map(|(idx, img)| (format!("[image #{}]", idx + 1), img))
                .collect();
            self.app.queue.enqueue(text, labeled);
            self.app.set_flash(ui_text(
                "当前操作进行中，消息已加入待发队列",
                "Operation in progress; message queued",
            ));
            return;
        }
        if steer {
            self.app.push_user_message(&text);
        }
        self.spawn_agent_run(text, images);
    }

    async fn reject_unhandled_image_mentions(&mut self, prompt: &str) -> bool {
        let enabled =
            HostExtensionFlags::from_disabled_plugins(&self.config.disabled_plugins).file_mentions;
        if enabled
            && prompt.contains('@')
            && !self.app.active_model_supports_images()
            && mentions::mentions_resolve_any_image(
                &self.config.workspace,
                self.config.restrict_to_workspace,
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

    pub(super) async fn submit_text(&mut self, text: String, steer: bool) {
        if !self.reject_unhandled_image_mentions(&text).await {
            self.dispatch_prompt(text, Vec::new(), steer);
        }
    }

    pub(super) fn submit_images(
        &mut self,
        text: String,
        images: Vec<ImageAttachment>,
        steer: bool,
    ) {
        if self.app.active_model_supports_images() {
            self.dispatch_prompt(text, images, steer);
        } else {
            self.app.reject_unsupported_images_notice();
        }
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
            max_steps: self.config.max_steps,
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
                        // 外部编辑器运行期间若收到作业控制暂停（如编辑器内 Ctrl+Z），同步停止宿主，
                        // 待 Shell fg 恢复后继续等待编辑器退出。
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
