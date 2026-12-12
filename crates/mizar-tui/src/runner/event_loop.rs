//! TUI 交互式事件主循环：终端接管、帧绘制、后台任务与事件通道汇流。

use mizar_client_core::ui_format;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use cordis::Context;
use mizar_client::approval::ApprovalSnapshot;
use mizar_client::events::{LoopClientMsg, RunController};
use mizar_client::workspace::collect_user_skill_names;
use mizar_session::{Session, SessionContextExt, SessionPersistenceContextExt};
use mizar_tui_ui::app::{AppAction, AppState, NoticeLevel, UiEvent};
use mizar_tui_ui::terminal::TerminalGuard;
use tokio::sync::{mpsc, watch};
use tokio::time::MissedTickBehavior;

use super::actions::{ActionCtx, PasteJobs, WorkspaceUpdate, apply_prepared_paste};
use super::terminal_io::{TerminalSession, create_terminal};
use super::{TuiConfig, drain_term_events, drain_ui_channel, interactive_bin_resolver};

pub(super) struct EventLoopArgs<'a> {
    pub ctx: &'a Context,
    pub config: &'a TuiConfig,
    pub app: &'a mut AppState,
    pub active_session: &'a mut Arc<Session>,
    pub active_sid: &'a Arc<RwLock<String>>,
    pub loop_tx: &'a mpsc::UnboundedSender<LoopClientMsg>,
    pub loop_rx: &'a mut mpsc::UnboundedReceiver<LoopClientMsg>,
    pub ui_tx: &'a mpsc::UnboundedSender<UiEvent>,
    pub ui_rx: &'a mut mpsc::UnboundedReceiver<UiEvent>,
    pub skill_changes: &'a mut watch::Receiver<u64>,
    pub approval_snap: &'a Arc<RwLock<ApprovalSnapshot>>,
    pub task_state: &'a mut RunController,
}

pub(super) async fn run_event_loop(
    args: EventLoopArgs<'_>,
) -> Result<(), Box<dyn std::error::Error>> {
    let EventLoopArgs {
        ctx,
        config,
        app,
        active_session,
        active_sid,
        loop_tx,
        loop_rx,
        ui_tx,
        ui_rx,
        skill_changes,
        approval_snap,
        task_state,
    } = args;

    let terminal_guard = TerminalGuard::enter(app.viewport.mouse_capture_enabled)?;
    app.image_previews = mizar_tui_ui::ImagePreviewStore::from_caps(terminal_guard.probed_graphics);
    app.apply_terminal_colors(terminal_guard.probed_colors.clone());

    let session = TerminalSession::new(terminal_guard);
    let mut terminal = create_terminal(&session)?;
    let mut panel_jobs = tokio::task::JoinSet::new();
    let mut jobs = tokio::task::JoinSet::new();
    let mut paste_jobs = PasteJobs::new();
    let mut preview_jobs = tokio::task::JoinSet::new();
    let mut skill_jobs = tokio::task::JoinSet::new();
    let mut last_skills = None;
    let mut panel_revision = None;
    let mut spinner_tick = tokio::time::interval(Duration::from_millis(90));
    spinner_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut reveal_tick = tokio::time::interval(Duration::from_millis(33));
    reveal_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let mut needs_redraw = true;
    let mut last_reported_persistence_error: Option<String> = None;

    let ensure_bin = interactive_bin_resolver(ctx);
    let mut bin_tasks = tokio::task::JoinSet::new();
    if !config.isolated {
        for tool in ["fd", "rg"] {
            bin_tasks.spawn(ensure_bin(tool));
        }
    }

    let update_check_task = if config.check_for_updates {
        let tx_update = ui_tx.clone();
        Some(tokio::spawn(async move {
            if let Some(latest_tag) = crate::update::check_for_new_version().await {
                let _ = tx_update.send(UiEvent::Notice {
                    level: NoticeLevel::Info,
                    text: crate::update::format_update_notice(&latest_tag),
                });
            }
        }))
    } else {
        None
    };

    let run_loop_res: Result<(), Box<dyn std::error::Error>> = async {
        let mut approval_version = (app.approval_mode, app.revisions.approval);
        while !app.should_quit {
            needs_redraw |= app.advance_animations(std::time::Instant::now());
            if needs_redraw {
                terminal.draw_synced(app)?;
                needs_redraw = false;
            }

            // 仅为实际绘制的缩略图解码，限制同时展开的像素缓冲数。预览不阻塞终端输入。
            while preview_jobs.len() < 2 && let Some(job) = app.image_previews.next_job() {
                preview_jobs.spawn_blocking(job);
            }

            // 合并同一批刷新请求；慢 Git 只占一个后台任务，不锁住输入、重绘或新回合。
            let open = app.features.side_panel && app.side_panel.open;
            let revision = (app.revisions.workspace, open);
            if panel_jobs.is_empty() && panel_revision != Some(revision) {
                panel_revision = Some(revision);
                let (workspace, session) = (app.workspace.clone(), app.session_id.clone());
                let ctx = ctx.clone();
                panel_jobs.spawn(async move {
                    let data = WorkspaceUpdate::collect(&ctx, &workspace, &session, open).await;
                    (revision, workspace, session, data)
                });
            }
            let skills_key = (app.revisions.skills, *skill_changes.borrow_and_update());
            if last_skills != Some(skills_key) {
                last_skills = Some(skills_key);
                skill_jobs.abort_all();
                let ctx = ctx.clone();
                let workspace = app.workspace.clone();
                let session = app.session_id.clone();
                skill_jobs.spawn(async move {
                    let skills = collect_user_skill_names(&ctx, &workspace).await;
                    (skills_key, workspace, session, skills)
                });
            }
            let (action, step_dirty) = tokio::select! {
                Some(_) = jobs.join_next(), if !jobs.is_empty() => continue,
                Some(Ok((rev, ws, sid, data))) = panel_jobs.join_next(), if !panel_jobs.is_empty() => {
                    let current = rev == revision && ws == app.workspace && sid == app.session_id;
                    if current { data.apply(app); }
                    (AppAction::None, current)
                }
                _ = skill_changes.changed() => (AppAction::None, false),
                Some(Ok((key, ws, sid, skills))) = skill_jobs.join_next(), if !skill_jobs.is_empty() => {
                    let current = key == (app.revisions.skills, *skill_changes.borrow()) && ws == app.workspace && sid == app.session_id;
                    if current { app.user_skill_names = skills; }
                    (AppAction::None, current)
                }
                Some(result) = preview_jobs.join_next(), if !preview_jobs.is_empty() => {
                    let dirty = match result {
                        Ok(preview) => app.image_previews.complete(preview),
                        Err(err) => {
                            app.set_flash(ui_format!("缩略图生成失败：{err}", "Thumbnail failed: {err}"));
                            true
                        }
                    };
                    (AppAction::None, dirty)
                }
                Some(result) = paste_jobs.join_next(), if !paste_jobs.is_empty() => {
                    match result {
                        Ok((session, paste)) if session == app.revisions.session => apply_prepared_paste(app, paste),
                        Err(err) => apply_prepared_paste(app, Err(crate::clipboard::ClipboardError::CommandFailed(err.to_string()))),
                        _ => {}
                    }
                    (AppAction::None, true)
                }
                // Queue subsequent keystrokes behind the paste to preserve its insertion point.
                maybe_term = session.next_event(), if paste_jobs.is_empty() => {
                    drain_term_events(app, maybe_term, &session)
                }
                maybe_loop = loop_rx.recv() => {
                    drain_ui_channel(app, task_state, maybe_loop, loop_rx, |m| m)
                }
                maybe_ui = ui_rx.recv() => {
                    drain_ui_channel(app, task_state, maybe_ui, ui_rx, LoopClientMsg::Bus)
                }
                _ = reveal_tick.tick(), if app.terminal_focused && (app.metrics.reveal.has_pending() || app.metrics.effort_ignition_at.is_some()) => {
                    let ticked = app.metrics.reveal.tick();
                    (AppAction::None, ticked || app.metrics.effort_ignition_at.is_some())
                }
                _ = spinner_tick.tick(), if app.is_running_activity() || (!app.terminal_focused && (app.metrics.reveal.has_pending() || app.metrics.effort_ignition_at.is_some())) => {
                    let mut dirty = false;
                    if app.is_running_activity() {
                        app.metrics.spinner_tick = app.metrics.spinner_tick.wrapping_add(1);
                        dirty = true;
                    }
                    if !app.terminal_focused {
                        dirty |= app.metrics.reveal.tick() || app.metrics.effort_ignition_at.is_some();
                    }
                    (AppAction::None, dirty)
                }
            };

            needs_redraw |= step_dirty || action != AppAction::None;

            let switching = matches!(
                &action,
                AppAction::NewSession | AppAction::ResumeSession(_) | AppAction::ForkSessionAtSeq(_)
            );
            let old_id = if switching {
                panel_jobs.shutdown().await;
                panel_revision = None;
                ctx.session_persistence().map(|_| active_session.id.clone())
            } else {
                None
            };
            ActionCtx {
                jobs: &mut jobs,
                ctx,
                config,
                app,
                active_session,
                terminal: &mut terminal,
                paste_jobs: &mut paste_jobs,
                active_sid,
                loop_tx,
                task_state,
            }
            .handle(action)
            .await;
            // 切换成功后才卸载；分叉仍可读取父会话，恢复失败时保留当前会话。
            if let Some(id) = old_id && id != active_session.id && let Ok(sessions) = ctx.sessions() {
                let result = tokio::task::spawn_blocking(move || sessions.unload(&id)).await;
                let error = match result {
                    Ok(Ok(_)) => None,
                    Ok(Err(err)) => Some(err.to_string()),
                    Err(err) => Some(err.to_string()),
                };
                if let Some(err) = error {
                    app.push_notice(NoticeLevel::Error, ui_format!(
                        "卸载旧会话失败：{err}", "Could not unload previous session: {err}"
                    ));
                }
            }

            if let Some(backend) = ctx.session_persistence()
                && let Some(err) = backend.last_error()
                && last_reported_persistence_error.as_deref() != Some(err.as_str())
            {
                app.push_notice(NoticeLevel::Error, ui_format!("会话持久化写入失败：{err}", "Could not save session: {err}"));
                app.set_flash(ui_format!("会话持久化写入失败：{err}", "Could not save session: {err}"));
                last_reported_persistence_error = Some(err);
                needs_redraw = true;
            }

            let version = (app.approval_mode, app.revisions.approval);
            if version != approval_version
                && let Ok(mut guard) = approval_snap.write()
            {
                guard.mode = app.approval_mode;
                if version.1 != approval_version.1 {
                    guard.always_allowed.clone_from(&app.always_allowed_tools);
                }
                approval_version = version;
            }
        }
        Ok(())
    }
    .await;

    task_state.abort_for_session_switch();
    app.overlay
        .resolve_all_approvals(mizar_tui_ui::overlay::ApprovalDecision::Deny);
    super::actions::drain_session_jobs(&mut jobs).await;
    if let Some(task) = update_check_task {
        task.abort();
    }
    bin_tasks.shutdown().await;
    run_loop_res
}
