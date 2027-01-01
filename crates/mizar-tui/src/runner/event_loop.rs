use mizar_client_core::ui_format;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use cordis::Context;
use mizar_agent_loop::AgentLoopContextExt;
use mizar_client::approval::ApprovalSnapshot;
use mizar_client::events::{LoopClientMsg, RunController};
use mizar_client::workspace::collect_user_skill_names;
use mizar_session::{Session, SessionContextExt, SessionPersistenceContextExt};
use mizar_tui_ui::app::{AppAction, AppState, NoticeLevel, UiEvent};
use mizar_tui_ui::terminal::{TerminalGuard, is_foreground_tty, log_job_control_event};
use serde_json::json;
use tokio::sync::{mpsc, watch};
use tokio::time::MissedTickBehavior;

use super::actions::{ActionCtx, PasteJobs, WorkspaceUpdate, apply_prepared_paste};
use super::job_control::{JobControl, JobControlEvent, signal_name};
use super::terminal_io::{ManagedTerminal, TerminalSession, create_terminal};
use super::{TuiConfig, drain_term_events, drain_ui_channel, interactive_bin_resolver};

fn suspend_terminal(terminal: &ManagedTerminal, terminal_suspended: &mut bool) {
    terminal.session.pause();
    let _ = terminal
        .session
        .guard
        .borrow_mut()
        .suspend_for_job_control();
    *terminal_suspended = true;
}

fn resume_terminal_if_foreground(
    terminal: &mut ManagedTerminal,
    app: &mut AppState,
    terminal_suspended: &mut bool,
    trigger: &'static str,
) -> std::io::Result<bool> {
    if !is_foreground_tty() {
        terminal.session.pause();
        *terminal_suspended = true;
        log_job_control_event("job_resume_deferred_bg", json!({ "trigger": trigger }));
        return Ok(false);
    }
    terminal.session.pause();
    terminal
        .session
        .guard
        .borrow_mut()
        .resume_from_job_control(app.viewport.mouse_capture_enabled)?;
    *terminal = create_terminal(&terminal.session)?;
    app.prepare_full_redraw();
    *terminal_suspended = false;
    log_job_control_event(
        "job_resume_applied",
        json!({
            "trigger": trigger,
            "mouse_capture": app.viewport.mouse_capture_enabled,
        }),
    );
    Ok(true)
}

pub(super) struct EventLoopArgs<'a> {
    pub ctx: &'a Context,
    pub config: &'a TuiConfig,
    pub app: &'a mut AppState,
    pub active_session: &'a mut Arc<Session>,
    pub active_sid: &'a Arc<RwLock<String>>,
    pub loop_tx: &'a mpsc::UnboundedSender<LoopClientMsg>,
    pub loop_rx: &'a mut mpsc::UnboundedReceiver<LoopClientMsg>,
    pub ui_rx: &'a mut mpsc::UnboundedReceiver<UiEvent>,
    pub job_changes: &'a mut mpsc::Receiver<()>,
    pub skill_changes: &'a mut watch::Receiver<u64>,
    pub approval_snap: &'a Arc<RwLock<ApprovalSnapshot>>,
    pub host_ext: &'a mut super::HostExtensionsRuntime,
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
        ui_rx,
        job_changes,
        skill_changes,
        approval_snap,
        host_ext,
        task_state,
    } = args;

    let terminal_guard = TerminalGuard::enter(app.viewport.mouse_capture_enabled)?;
    app.image_previews = mizar_tui_ui::ImagePreviewStore::from_caps(terminal_guard.probed_graphics);
    app.apply_terminal_colors(terminal_guard.probed_colors.clone());
    log_job_control_event(
        "tui_enter",
        json!({ "mouse_capture": app.viewport.mouse_capture_enabled }),
    );

    let mut job_control = JobControl::install();
    let session = TerminalSession::new(terminal_guard);
    let mut terminal = create_terminal(&session)?;
    let mut terminal_suspended = false;
    let mut panel_jobs = tokio::task::JoinSet::new();
    let mut jobs = tokio::task::JoinSet::new();
    let mut submissions = super::tasks::Submissions::default();
    let mut system_jobs = tokio::task::JoinSet::new();
    let mut paste_jobs = PasteJobs::new();
    let mut pending_model_action = None;
    let mut preview_jobs = tokio::task::JoinSet::new();
    let mut skill_jobs = tokio::task::JoinSet::new();
    let mut last_skills = None;
    let mut panel_revision = None;
    let mut spinner_tick = tokio::time::interval(Duration::from_millis(90));
    spinner_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut reveal_tick = tokio::time::interval(Duration::from_millis(33));
    reveal_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut starfield_tick = tokio::time::interval(Duration::from_millis(66));
    starfield_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut fg_poll_tick = tokio::time::interval(Duration::from_millis(250));
    fg_poll_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut drag_scroll_tick = tokio::time::interval(Duration::from_millis(45));
    drag_scroll_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let mut deferred = std::collections::HashMap::<String, std::sync::Weak<Session>>::new();
    let mut unload_tick = tokio::time::interval(Duration::from_secs(10));
    unload_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut job_tick = tokio::time::interval(Duration::from_millis(350));
    job_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    super::background_jobs::refresh(ctx, active_session, app);
    let mut needs_redraw = true;
    let mut last_reported_persistence_error: Option<String> = None;

    let ensure_bin = interactive_bin_resolver(ctx);
    let mut bin_tasks = tokio::task::JoinSet::new();
    if !config.isolated {
        for tool in ["fd", "rg"] {
            bin_tasks.spawn(ensure_bin(tool));
        }
    }

    let mut update_check = tokio::task::JoinSet::new();
    if config.check_for_updates {
        update_check.spawn(crate::update::check_for_new_version());
    }

    let run_loop_res: Result<(), Box<dyn std::error::Error>> = async {
        let mut approval_version = (app.approval_mode, app.revisions.approval);
        while !app.should_quit {
            if !terminal_suspended {
                needs_redraw |= app.advance_animations(std::time::Instant::now());
                if needs_redraw {
                    if is_foreground_tty() {
                        terminal.draw_synced(app)?;
                        app.report_diagram_warnings(|reason| ctx.logger_named("mermaid").warn(reason));
                        needs_redraw = false;
                    } else {
                        log_job_control_event("fg_lost_before_draw", json!({}));
                        app.selection.stop_dragging();
                        suspend_terminal(&terminal, &mut terminal_suspended);
                    }
                }
            }

            while preview_jobs.len() < 2 && let Some(job) = app.image_previews.next_job() {
                preview_jobs.spawn_blocking(job);
            }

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
            let jobs_were_open = app.overlay.jobs_open();
            let (action, step_dirty) = tokio::select! {
                _ = unload_tick.tick(), if !deferred.is_empty() => {
                    if let Ok(sessions) = ctx.sessions() {
                        let runtime = ctx.get::<mizar_jobs::JobsRuntime>(mizar_jobs::SERVICE_JOBS);
                        for (id, weak) in std::mem::take(&mut deferred) {
                            if id == active_session.id || !sessions.get_loaded(&id).is_some_and(|s| weak.ptr_eq(&Arc::downgrade(&s))) {
                                continue;
                            }
                            if submissions.pending(&id) || super::tasks::has_pending(ctx,&id) || runtime.as_ref().is_some_and(|rt| rt.has_jobs(&id))
                                || ctx.agent_loop().is_ok_and(|agent| agent.needs_residency(&id))
                            {
                                deferred.insert(id, weak);
                            } else if let Err(err) = mizar_jobs::unload_session_with_jobs(ctx, &sessions, &id).await {
                                app.push_notice(NoticeLevel::Error, ui_format!(
                                    "卸载旧会话失败：{err}", "Could not unload previous session: {err}"
                                ));
                                needs_redraw = true;
                            }
                        }
                    }
                    continue;
                }
                event = job_control.next_event() => {
                    match event {
                        JobControlEvent::Stop(sig) => {
                            log_job_control_event(
                                "job_stop_received",
                                json!({
                                    "signal": sig,
                                    "signal_name": signal_name(sig),
                                    "was_suspended": terminal_suspended,
                                }),
                            );
                            app.selection.stop_dragging();
                            suspend_terminal(&terminal, &mut terminal_suspended);
                            job_control.stop_self();
                            log_job_control_event(
                                "job_stop_resumed",
                                json!({
                                    "signal": sig,
                                    "signal_name": signal_name(sig),
                                }),
                            );
                            if resume_terminal_if_foreground(
                                &mut terminal,
                                app,
                                &mut terminal_suspended,
                                "after_stop",
                            )? {
                                needs_redraw = true;
                            }
                        }
                        JobControlEvent::Continue => {
                            log_job_control_event(
                                "job_cont_received",
                                json!({ "was_suspended": terminal_suspended }),
                            );
                            if resume_terminal_if_foreground(
                                &mut terminal,
                                app,
                                &mut terminal_suspended,
                                "sigcont",
                            )? {
                                needs_redraw = true;
                            }
                        }
                    }
                    continue;
                }
                _ = fg_poll_tick.tick(), if terminal_suspended => {
                    if resume_terminal_if_foreground(
                        &mut terminal,
                        app,
                        &mut terminal_suspended,
                        "fg_poll",
                    )? {
                        needs_redraw = true;
                    }
                    continue;
                }
                Some(_) = jobs.join_next(), if !jobs.is_empty() => continue,
                Some(result) = update_check.join_next(), if !update_check.is_empty() => {
                    let Ok(Some(tag)) = result else { continue };
                    app.push_startup_notice(NoticeLevel::Info, crate::update::format_update_notice(&tag));
                    (AppAction::None, true)
                }
                Some((owner, result)) = submissions.next() => {
                    submissions.finish(owner, result, app);
                    (AppAction::None, true)
                }
                Some(_) = system_jobs.join_next(), if !system_jobs.is_empty() => continue,
                Some(Ok((rev, ws, sid, data))) = panel_jobs.join_next(), if !panel_jobs.is_empty() => {
                    let current = rev == revision && ws == app.workspace && sid == app.session_id;
                    if current { data.apply(app); }
                    (AppAction::None, current)
                }
                Some(()) = job_changes.recv() => {
                    super::background_jobs::refresh(ctx, active_session, app);
                    (AppAction::None, true)
                }
                _ = job_tick.tick(), if !terminal_suspended && (app.overlay.jobs_open() || app.overlay.tasks_open()) => {
                    super::background_jobs::refresh(ctx, active_session, app);
                    (AppAction::None, true)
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
                maybe_term = session.next_event(), if !terminal_suspended && paste_jobs.is_empty() => {
                    drain_term_events(app, maybe_term, &session)
                }
                maybe_loop = loop_rx.recv() => {
                    drain_ui_channel(app, active_session, task_state, maybe_loop, loop_rx, |m| m)
                }
                maybe_ui = ui_rx.recv() => {
                    drain_ui_channel(app, active_session, task_state, maybe_ui, ui_rx, LoopClientMsg::Bus)
                }
                _ = drag_scroll_tick.tick(), if !terminal_suspended && app.selection_needs_autoscroll() => {
                    (AppAction::None, app.tick_selection_autoscroll())
                }
                _ = reveal_tick.tick(), if !terminal_suspended && app.terminal_focused && (app.metrics.reveal.has_pending() || app.needs_visual_animation()) => {
                    let ticked = app.metrics.reveal.tick();
                    (AppAction::None, ticked || app.needs_visual_animation())
                }
                _ = starfield_tick.tick(), if !terminal_suspended && app.terminal_focused && app.needs_starfield_animation() => {
                    (AppAction::None, true)
                }
                _ = spinner_tick.tick(), if !terminal_suspended && (pending_model_action.is_some() || app.is_running_activity() || app.overlay.jobs.running() > 0 || app.overlay.tasks.running()>0 || (!app.terminal_focused && (app.metrics.reveal.has_pending() || app.metrics.effort_ignition_at.is_some()))) => {
                    let mut dirty = false;
                    if app.is_running_activity() || app.overlay.jobs.running() > 0 {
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
            let mut actions = ActionCtx {
                pending_model_action: &mut pending_model_action,
                jobs: &mut jobs,
                submissions: &mut submissions,
                system_jobs: &mut system_jobs,
                ctx,
                config,
                app,
                active_session,
                terminal: &mut terminal,
                job_control: &mut job_control,
                terminal_suspended: &mut terminal_suspended,
                paste_jobs: &mut paste_jobs,
                active_sid,
                loop_tx,
                approval_snap,
                host_ext: &mut *host_ext,
                task_state,
            };
            if switching || matches!(action, AppAction::ShowOrSwitchModel(_)) {
                *actions.pending_model_action = None;
            } else if actions.pending_model_action.is_some()
                && !actions.app.overlay.is_open()
                && !actions.model_refresh_blocked()
                && let Some(pending) = actions.pending_model_action.take()
            {
                actions.handle(pending).await;
                needs_redraw = true;
            }
            actions.handle(action).await;
            if switching { submissions.restore(app); }
            if switching || (!jobs_were_open && app.overlay.jobs_open()) {
                super::background_jobs::refresh(ctx, active_session, app);
            }
            if let Some(id) = old_id && id != active_session.id && let Ok(sessions) = ctx.sessions() {
                let has_jobs = ctx
                    .get::<mizar_jobs::JobsRuntime>(mizar_jobs::SERVICE_JOBS)
                    .is_some_and(|rt| rt.has_jobs(&id));
                let keep_loaded = has_jobs || submissions.pending(&id) || super::tasks::has_pending(ctx,&id) || ctx.agent_loop().is_ok_and(|agent| agent.needs_residency(&id));
                deferred.remove(&active_session.id);
                if keep_loaded {
                    if let Some(old)=sessions.get_loaded(&id) {
                        deferred.insert(id, Arc::downgrade(&old));
                    }
                } else {
                    let error = mizar_jobs::unload_session_with_jobs(ctx, &sessions, &id)
                        .await
                        .err()
                        .map(|err| err.to_string());
                    if let Some(err) = error {
                        app.push_notice(NoticeLevel::Error, ui_format!(
                            "卸载旧会话失败：{err}", "Could not unload previous session: {err}"
                        ));
                    }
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
    // Workspace setup owns external resources. Cancel cooperatively and let rollback finish
    // before applying the generic two-second abort policy to unrelated background jobs.
    if let Some(agents) =
        ctx.get::<mizar_subagent::SubagentRuntime>(mizar_subagent::SERVICE_SUBAGENT)
    {
        agents.shutdown().await;
    }
    while submissions.next().await.is_some() {}
    super::actions::drain_session_jobs(&mut jobs).await;
    super::actions::drain_session_jobs(&mut system_jobs).await;
    bin_tasks.shutdown().await;
    log_job_control_event(
        "tui_exit",
        json!({ "ok": run_loop_res.is_ok(), "was_suspended": terminal_suspended }),
    );
    run_loop_res
}
