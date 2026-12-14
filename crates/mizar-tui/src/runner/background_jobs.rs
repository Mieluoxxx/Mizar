//! 只从当前会话实例的注册表读取已发布任务。界面游标不改变模型的读取位置和通知状态。
use cordis::Context;
use mizar_client_core::ui_text;
use mizar_jobs::{
    JOB_TOOL_NAME, JobRegistry, JobStatus, JobsRuntime, OwnerToken, SERVICE_JOBS, StopReason,
};
use mizar_session::Session;
use mizar_tools::ToolRuntime;
use mizar_tui_ui::{AppState, overlay::JobRow};
use std::sync::Arc;

fn access(ctx: &Context, session: &Arc<Session>) -> Option<(Arc<JobRegistry>, OwnerToken)> {
    let runtime = ctx.get::<JobsRuntime>(SERVICE_JOBS)?;
    let tools = ctx.get::<ToolRuntime>("tools")?;
    let (catalog, _, ids) = tools.callable_catalog(Some(&session.id));
    if !ids
        .iter()
        .any(|&i| catalog.tools()[i].name == JOB_TOOL_NAME)
    {
        return None;
    }
    let registry = Arc::clone(runtime.registry());
    let owner = registry.owner_for(session, 0).ok()?;
    Some((registry, owner))
}

pub(super) fn stop(ctx: &Context, session: &Arc<Session>, app: &mut AppState, id: &str) {
    let requested = access(ctx, session)
        .and_then(|(registry, owner)| registry.request_stop(&owner, id, StopReason::Killed).ok());
    if !matches!(requested, Some((_, true))) {
        app.set_flash(ui_text(
            "任务已结束或不可用",
            "Job already stopped or unavailable",
        ));
    }
    refresh(ctx, session, app);
}

pub(super) fn refresh(ctx: &Context, session: &Arc<Session>, app: &mut AppState) {
    let Some((registry, owner)) = access(ctx, session) else {
        app.overlay.jobs = Default::default();
        return;
    };
    let snapshots = registry.list(&owner).unwrap_or_default();
    let panel = &mut app.overlay.jobs;
    let rows = snapshots
        .iter()
        .map(|j| {
            let status = match j.status {
                JobStatus::Running | JobStatus::Starting => ui_text("运行中", "Running"),
                JobStatus::Stopping => ui_text("停止中", "Stopping"),
                JobStatus::Completed => ui_text("已完成", "Done"),
                JobStatus::Failed => ui_text("失败", "Failed"),
                JobStatus::Signaled => ui_text("信号终止", "Signaled"),
                JobStatus::TimedOut => ui_text("超时", "Timed out"),
                JobStatus::Killed => ui_text("已停止", "Stopped"),
                JobStatus::Orphaned => ui_text("回收未确认", "Unconfirmed"),
            };
            JobRow {
                id: j.id.clone(),
                label: j.label.chars().filter(|c| !c.is_control()).collect(),
                status,
                active: !j.status.is_terminal(),
                can_stop: j.status == JobStatus::Running,
                failed: j.status.is_terminal()
                    && !matches!(j.status, JobStatus::Completed | JobStatus::Killed),
                seconds: j.duration_ms / 1000,
                quiet: j.quiet_ms / 1000,
                exit: j.exit_code,
                incomplete: j.output_incomplete,
            }
        })
        .collect();
    let failed = panel.update(rows);
    if let Some((id, cursor)) = panel.log_request()
        && let Some(j) = snapshots.iter().find(|j| j.id == id)
        && j.output_bytes > cursor
    {
        // 大量突发输出只取末尾一屏以上的预览。任意起点最多跳过三个 UTF-8 续字节。
        let start = cursor
            .max(j.earliest_offset)
            .max(j.output_bytes.saturating_sub(JobRow::LOG_LIMIT));
        for offset in start..=start.saturating_add(3).min(j.output_bytes) {
            match registry.read(&owner, id, Some(offset), Some(JobRow::LOG_LIMIT)) {
                Ok((_, page)) => {
                    panel.append_log(page.offset, page.next_offset, &page.output);
                    break;
                }
                Err(e) if e == "job.invalid_offset" => continue,
                Err(_) => break,
            }
        }
    }
    if failed {
        app.set_flash(ui_text(
            "后台任务失败，输入 /jobs 查看",
            "Background job failed · /jobs",
        ));
    }
}
