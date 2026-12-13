//! 会话新建、恢复、重命名、手动压缩、分叉回溯与分支树查看。

use mizar_client_core::{ui_format, ui_text};
use std::sync::{Arc, RwLock};

use cordis::Context;
use mizar_agent_spine::{HandoffContextExt, HandoffError, ManualHandoffOptions};
use mizar_client::events::{ActiveTaskKind, LoopClientMsg};
use mizar_client::session_view::{
    SelectionSources, collect_session_picker_items, project_fork_view, project_resume_view,
    project_session_tree, resolve_selection, to_ui_selection,
};
use mizar_client_core::short_id;
use mizar_session::{Session, SessionContextExt, SessionCreateOptions};
use mizar_session_title::SessionTitleContextExt;
use mizar_tui_ui::app::{AppState, NoticeLevel, SessionSelection, UiEvent};
use mizar_tui_ui::overlay::ApprovalDecision;

use super::{ActionCtx, request_panel_refresh};
use crate::runner::TuiConfig;

pub async fn resume_session_into_app(
    ctx: &Context,
    config: &TuiConfig,
    app: &mut AppState,
    active_session: &mut Arc<Session>,
    active_sid: &Arc<RwLock<String>>,
    target_id: &str,
) -> bool {
    let Ok(sessions) = ctx.sessions() else {
        app.push_notice(
            NoticeLevel::Warn,
            ui_text("sessions 服务未就绪", "Sessions not ready"),
        );
        return false;
    };
    let Some(next) = sessions.get(target_id) else {
        app.push_notice(
            NoticeLevel::Warn,
            ui_format!(
                "未找到历史会话 `{target_id}`",
                "Session not found: `{target_id}`"
            ),
        );
        return false;
    };
    app.pending_settings_model_pick = None;
    *active_sid.write().unwrap() = next.id.clone();

    let sources = SelectionSources {
        model_from_env: config.model_from_env,
        model_from_settings: config.model_from_settings,
        reasoning_effort_from_settings: config.reasoning_effort_from_settings,
        startup: SessionSelection {
            provider: config.provider.clone(),
            model: config.model.clone(),
            reasoning_effort: config.reasoning_effort,
        },
        session: next.latest_selection().map(to_ui_selection),
        latest_workspace: None,
    };
    if let Some(resolved) = resolve_selection(&sources, true) {
        app.provider = resolved.provider;
        app.model = resolved.model;
        app.revisions.bump_welcome();
        app.reasoning_effort = resolved.reasoning_effort;
    }

    app.restore_session_view(project_resume_view(&next));
    *active_session = next;
    request_panel_refresh(app);
    app.set_flash(ui_format!(
        "✓ 已恢复会话 ({})",
        "Resumed session ({})",
        short_id(target_id)
    ));
    true
}

impl ActionCtx<'_> {
    async fn prepare_session_switch(&mut self, flush_err_prefix: &str) -> bool {
        self.app
            .overlay
            .resolve_all_approvals(ApprovalDecision::Deny);
        self.task_state.abort_for_session_switch();
        super::drain_session_jobs(self.jobs).await;
        if self.app.is_running_activity() {
            self.app.set_idle_state();
        }
        if let Err(err) = self.active_session.flush_async().await {
            self.app.push_notice(
                NoticeLevel::Error,
                ui_format!(
                    "{flush_err_prefix}持久化落盘失败：{err}",
                    "{flush_err_prefix}could not save session: {err}"
                ),
            );
            return false;
        }
        true
    }

    pub(super) fn compact_session(&mut self, focus: Option<String>) {
        if self.app.is_running_activity() {
            self.app.push_notice(
                NoticeLevel::Warn,
                ui_text(
                    "当前已有运行中的任务，请等待完成后再压缩",
                    "Wait for the task to finish before compacting",
                ),
            );
            return;
        }
        let Ok(handoff) = self.ctx.handoff() else {
            self.app.push_notice(
                NoticeLevel::Warn,
                ui_text("handoff 服务未启用", "Handoff disabled"),
            );
            return;
        };
        if !handoff.config().enabled {
            self.app.push_notice(
                NoticeLevel::Info,
                ui_text("上下文交接已在配置中禁用", "Handoff disabled in settings"),
            );
            return;
        }
        let (run_id, cancel) = self.task_state.start(
            self.active_session.id.clone(),
            ActiveTaskKind::ManualHandoff,
        );
        self.app
            .set_handoff_state(ui_text("手动交接中…", "Handing off manually..."));

        let session = Arc::clone(self.active_session);
        let task_session_id = session.id.clone();
        let opts = ManualHandoffOptions {
            provider: self.app.provider.clone(),
            model: self.app.model.clone(),
            focus,
        };
        let tx = self.loop_tx.clone();
        self.jobs.spawn(async move {
            match handoff
                .handoff_now(Arc::clone(&session), opts, cancel)
                .await
            {
                Ok(_) | Err(HandoffError::Llm(_)) => {
                    // Pipeline 内部已广播 `EVENT_HANDOFF_END`，避免重复投递
                }
                Err(err @ (HandoffError::AlreadyRunning(_) | HandoffError::Cordis(_))) => {
                    let _ = tx.send(LoopClientMsg::Task {
                        run_id,
                        session_id: task_session_id,
                        event: UiEvent::HandoffFinished {
                            outcome: "failed".to_string(),
                            segment_id: None,
                            title: None,
                            tags: Vec::new(),
                            tokens_before: None,
                            tokens_after: None,
                            first_kept_seq: None,
                            summary_preview: None,
                            message: Some(err.to_string()),
                            is_manual: true,
                        },
                    });
                }
            }
            let _ = session.flush_async().await;
        });
    }

    pub(super) async fn new_session(&mut self) {
        if !self
            .prepare_session_switch(ui_text("切换会话前", "Before switching sessions: "))
            .await
        {
            return;
        }
        if let Ok(sessions) = self.ctx.sessions() {
            let next = sessions.create(None);
            let title = next.header().title;
            *self.active_sid.write().unwrap() = next.id.clone();
            self.app.reset_for_new_session(next.id.clone(), title);
            *self.active_session = next;
            request_panel_refresh(self.app);
        }
    }

    pub(super) fn open_session_picker(&mut self) {
        let Ok(sessions) = self.ctx.sessions() else {
            self.app.push_notice(
                NoticeLevel::Warn,
                ui_text("sessions 服务未就绪", "Sessions not ready"),
            );
            return;
        };
        let items = collect_session_picker_items(&sessions);
        if items.is_empty() {
            self.app.push_notice(
                NoticeLevel::Info,
                ui_text("暂无可恢复的历史会话", "No sessions to resume"),
            );
        } else {
            self.app.overlay.open_session_picker(items);
        }
    }

    pub(super) async fn resume_session(&mut self, target_id: String) {
        if !self
            .prepare_session_switch(ui_text("切换会话前", "Before switching sessions: "))
            .await
        {
            return;
        }
        let _ = resume_session_into_app(
            self.ctx,
            self.config,
            self.app,
            self.active_session,
            self.active_sid,
            &target_id,
        )
        .await;
    }

    pub(super) fn rename_session(&mut self, new_title: String) {
        if self.active_session.set_title(new_title.clone()) {
            self.app.session_title = self.active_session.header().title;
            self.app.revisions.bump_welcome();
            self.app.set_flash(ui_format!(
                "✓ 会话标题已重命名为：{new_title}",
                "Renamed session: {new_title}"
            ));
            self.app.push_notice(
                NoticeLevel::Info,
                ui_format!(
                    "会话标题已更新为：{new_title}",
                    "Updated session title: {new_title}"
                ),
            );
        } else {
            self.app.push_notice(
                NoticeLevel::Warn,
                ui_text("标题未变化或为空，未做修改", "Title unchanged or empty"),
            );
        }
    }

    pub(super) fn regenerate_title(&mut self) {
        let Ok(st) = self.ctx.session_title() else {
            self.app.push_notice(
                NoticeLevel::Warn,
                ui_text(
                    "session-title 服务未启用（可在 /settings 中开启）",
                    "Session titles disabled (enable in /settings)",
                ),
            );
            return;
        };
        let session = Arc::clone(self.active_session);
        let provider = self.app.provider.clone();
        let model = self.app.model.clone();
        let tx = self.loop_tx.clone();
        self.app.set_flash(ui_text(
            "正在重新生成会话标题…",
            "Generating session title...",
        ));
        self.jobs.spawn(async move {
            match st.regenerate_now(session, provider, model).await {
                Ok(new_title) => {
                    let _ = tx.send(LoopClientMsg::Bus(UiEvent::Flash(ui_format!(
                        "✓ 标题已生成：{new_title}",
                        "Title: {new_title}"
                    ))));
                    let _ = tx.send(LoopClientMsg::Bus(UiEvent::Notice {
                        level: NoticeLevel::Info,
                        text: ui_format!(
                            "会话标题已重新生成为：{new_title}",
                            "New session title: {new_title}"
                        ),
                    }));
                }
                Err(err) => {
                    let _ = tx.send(LoopClientMsg::Bus(UiEvent::Notice {
                        level: NoticeLevel::Warn,
                        text: ui_format!(
                            "无法重新生成会话标题：{err}",
                            "Could not generate title: {err}"
                        ),
                    }));
                }
            }
        });
    }

    pub(super) fn open_session_tree(&mut self) {
        self.app
            .open_session_tree_with(project_session_tree(self.active_session));
    }

    pub(super) async fn fork_session(&mut self, target_seq: u64) {
        if !self
            .prepare_session_switch(ui_text("分叉前", "Before forking: "))
            .await
        {
            return;
        }
        if let Ok(sessions) = self.ctx.sessions() {
            match sessions.fork(
                &self.app.session_id,
                target_seq,
                SessionCreateOptions::default(),
            ) {
                Ok(next) => {
                    *self.active_sid.write().unwrap() = next.id.clone();
                    self.app
                        .restore_session_view(project_fork_view(&next, target_seq));
                    *self.active_session = next;
                    request_panel_refresh(self.app);
                }
                Err(err) => {
                    self.app.push_notice(
                        NoticeLevel::Error,
                        ui_format!("分叉会话失败：{err}", "Could not fork session: {err}"),
                    );
                }
            }
        }
    }
}
