use cordis::Context;
use mizar_client_core::{
    format_tokens, single_line_text, summarize_tool_args, truncate_display, ui_format, ui_text,
};
use mizar_schedule::{SERVICE_SCHEDULE, ScheduleRuntime};
use mizar_subagent::{
    Activity, ActivityLog, AgentState, Operation, SERVICE_SUBAGENT, SubagentRuntime,
};
use mizar_tui_ui::{
    AppState, NoticeLevel,
    overlay::{AgentEntry, TaskCommand, TaskDetail, TaskKind, TaskRow},
};
use std::time::Duration;

fn agent_entries(log: ActivityLog, task: &str) -> Vec<AgentEntry> {
    let mut entries = Vec::new();
    for (index, entry) in log.entries.into_iter().enumerate() {
        match entry {
            Activity::Prompt(ref prompt) if index == 0 && prompt == task => {}
            Activity::Prompt(text) => entries.push(AgentEntry::Prompt(text)),
            Activity::Progress(text) => entries.push(AgentEntry::Message(text)),
            Activity::Reply(text) => entries.push(AgentEntry::Reply(text)),
            Activity::Tool(tool) => {
                if tool.nested.is_empty() || tool.operation.failed {
                    entries.push(operation(tool.operation));
                }
                for call in tool.nested {
                    entries.push(operation(call));
                }
                if tool.omitted > 0 {
                    entries.push(AgentEntry::Omitted {
                        count: tool.omitted,
                        failures: tool.omitted_failures,
                    });
                }
                if !tool.preview.is_empty() {
                    entries.push(AgentEntry::Preview(tool.preview));
                }
            }
        }
    }
    if !log.draft.is_empty() {
        entries.push(AgentEntry::Message(log.draft));
    }
    entries
}

fn operation(op: Operation) -> AgentEntry {
    let name = match op.name.as_str() {
        "read" => ui_text("读取", "Read"),
        "grep" => ui_text("搜索", "Search"),
        "find" => ui_text("查找", "Find"),
        "ls" => ui_text("列出", "List"),
        other => other,
    };
    AgentEntry::Tool {
        name: name.to_owned(),
        target: summarize_tool_args(&op.args),
        duration_ms: op.duration_ms,
        failed: op.failed,
        error: op.error,
    }
}

pub(super) fn has_pending(ctx: &Context, sid: &str) -> bool {
    ctx.get::<ScheduleRuntime>(SERVICE_SCHEDULE)
        .is_some_and(|r| r.has_pending(sid))
        || ctx
            .get::<SubagentRuntime>(SERVICE_SUBAGENT)
            .is_some_and(|r| r.has_pending(sid))
}

pub(super) fn refresh(ctx: &Context, sid: &str, app: &mut AppState) {
    let tasks = &mut app.overlay.tasks;
    tasks.agents = ctx
        .get::<SubagentRuntime>(SERVICE_SUBAGENT)
        .map(|r| r.list(sid))
        .unwrap_or_default()
        .into_iter()
        .map(|w| {
            let state = match w.status {
                AgentState::Running => ui_text("⠿ 运行中", "⠿ Running"),
                AgentState::Completed => ui_text("✓ 已完成", "✓ Done"),
                AgentState::Interrupted => ui_text("■ 已中断", "■ Interrupted"),
                AgentState::Cancelled => ui_text("■ 已取消", "■ Cancelled"),
                AgentState::Failed => ui_text("✗ 失败", "✗ Failed"),
            };
            let secs = w.elapsed_ms / 1000;
            let mode = w.delegation.mode.as_str();
            let workspace = w.delegation.workspace.as_str();
            let mut status = format!("{mode} · {state}");
            let step = w.detail.step;
            if step > 0 {
                status.push_str(&ui_format!(" · 第 {step} 步", " · Step {step}"));
            }
            status.push_str(&format!(" · {:02}:{:02}", secs / 60, secs % 60));
            if w.tokens > 0 {
                status.push_str(&format!(" · {} tok", format_tokens(w.tokens)));
            }
            TaskRow {
                title: truncate_display(
                    &mizar_client_core::tool_format::abbreviate_home_path(&single_line_text(
                        &w.task,
                    )),
                    120,
                ),
                status,
                active: w.status == AgentState::Running,
                failed: w.status == AgentState::Failed,
                can_send: w.status != AgentState::Cancelled,
                detail: TaskDetail::Agent {
                    entries: agent_entries(w.detail, &w.task),
                    task: w.task,
                    model: w.model,
                    workspace: format!(
                        "{mode} · {workspace} · {}\n{}",
                        w.cwd.as_deref().unwrap_or(""),
                        w.delegation.write_scope.join(", ")
                    ),
                },
                id: w.id,
            }
        })
        .collect();
    tasks.schedules = ctx
        .get::<ScheduleRuntime>(SERVICE_SCHEDULE)
        .map(|r| r.list(sid))
        .unwrap_or_default()
        .into_iter()
        .map(|s| {
            let when = chrono::DateTime::from_timestamp_millis(s.next_at_ms as i64)
                .map(|t| {
                    t.with_timezone(&chrono::Local)
                        .format("%m-%d %H:%M:%S")
                        .to_string()
                })
                .unwrap_or_default();
            let freq = match s.interval_ms {
                Some(ms) => ui_format!("每 {}s", "Every {}s", ms / 1000),
                None => ui_text("单次", "Once").to_owned(),
            };
            let status = if s.pending {
                ui_text("● 待领取", "● Pending").to_owned()
            } else {
                format!("{freq} · {when}")
            };
            TaskRow {
                id: s.id,
                title: truncate_display(&s.text, 120),
                status,
                detail: TaskDetail::Schedule(format!(
                    "{}\n\n{}",
                    s.text,
                    ui_text(
                        "仅在当前 Mizar 进程内有效。重复提醒在领取前会合并。",
                        "Runs while Mizar is open. Unclaimed repeats are coalesced."
                    )
                )),
                active: true,
                failed: false,
                can_send: false,
            }
        })
        .collect();
}

fn parse_agent_task(mut text: &str) -> Result<(mizar_subagent::SpawnOptions, &str), String> {
    let mut opts = mizar_subagent::SpawnOptions::default();
    while text.starts_with("--") {
        let (arg, rest) = text
            .split_once(char::is_whitespace)
            .ok_or("Missing agent task")?;
        text = rest.trim_start();
        if arg == "--" {
            break;
        }
        if let Some(mode) = arg.strip_prefix("--mode=") {
            opts.mode = Some(
                serde_json::from_value(serde_json::json!(mode))
                    .map_err(|_| "Expected --mode=read_only|edit|inherit")?,
            );
        } else if let Some(workspace) = arg.strip_prefix("--workspace=") {
            opts.workspace = Some(
                serde_json::from_value(serde_json::json!(workspace))
                    .map_err(|_| "Expected --workspace=shared|worktree|layerfs")?,
            );
        } else if let Some(scope) = arg.strip_prefix("--write-scope=") {
            opts.write_scope
                .get_or_insert_with(Vec::new)
                .push(scope.to_owned());
        } else {
            return Err(format!("Unknown /agents option: {arg}"));
        }
    }
    Ok((opts, text))
}

fn reminder(input: &str) -> Result<(String, Duration, Option<Duration>), String> {
    let input = input.trim();
    let repeated = input.strip_prefix("every ");
    let help = ui_text(
        "格式：5m 提醒内容 或 every 1h 提醒内容",
        "Use 5m prompt or every 1h prompt",
    );
    let (time, text) = repeated
        .unwrap_or(input)
        .trim_start()
        .split_once(char::is_whitespace)
        .ok_or(help)?;
    let text = text.trim();
    if text.is_empty() {
        return Err(ui_text("请输入提醒内容", "Reminder text is required").into());
    }
    if text.len() > 8192 {
        return Err(ui_text(
            "提醒内容不能超过 8192 字节",
            "Reminder text must be at most 8192 bytes",
        )
        .into());
    }
    let factor = match time.as_bytes().last() {
        Some(b's') => 1,
        Some(b'm') => 60,
        Some(b'h') => 3600,
        Some(b'd') => 86400,
        _ => return Err(help.into()),
    };
    let seconds = time[..time.len() - 1]
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(factor))
        .ok_or(help)?;
    let delay = Duration::from_secs(seconds);
    let max = Duration::from_secs(366 * 86400);
    let interval = repeated.map(|_| delay);
    if let Some(d) = interval {
        if d < Duration::from_secs(10) || d > max {
            return Err(ui_text(
                "重复间隔须在 10s–366d 之间",
                "Repeat interval must be between 10s and 366d",
            )
            .into());
        }
    } else if delay < Duration::from_secs(1) || delay > max {
        return Err(ui_text("延时须在 1s–366d 之间", "Delay must be between 1s and 366d").into());
    }
    Ok((text.to_owned(), delay, interval))
}

type Submission = Result<&'static str, String>;

#[derive(Default)]
pub(super) struct Submissions {
    jobs: tokio::task::JoinSet<Submission>,
    owners: std::collections::HashMap<tokio::task::Id, String>,
    failures: std::collections::HashMap<String, Vec<String>>,
}

impl Submissions {
    fn submit(&mut self, owner: &str, future: impl Future<Output = Submission> + Send + 'static) {
        let handle = self.jobs.spawn(future);
        self.owners.insert(handle.id(), owner.to_owned());
    }

    pub(super) fn pending(&self, id: &str) -> bool {
        self.owners.values().any(|owner| owner == id)
    }

    pub(super) async fn next(&mut self) -> Option<(String, Submission)> {
        let (id, result) = match self.jobs.join_next_with_id().await? {
            Ok(pair) => pair,
            Err(error) => (error.id(), Err(error.to_string())),
        };
        Some((self.owners.remove(&id)?, result))
    }

    pub(super) fn finish(&mut self, owner: String, result: Submission, app: &mut AppState) {
        match result {
            Ok(message) if owner == app.session_id => app.set_flash(message),
            Ok(_) => {}
            Err(err) if owner == app.session_id => app.push_notice(NoticeLevel::Warn, err),
            Err(err) => self.failures.entry(owner).or_default().push(err),
        }
    }

    pub(super) fn restore(&mut self, app: &mut AppState) {
        if let Some(errors) = self.failures.remove(&app.session_id) {
            for err in errors {
                app.push_notice(NoticeLevel::Warn, err);
            }
        }
    }
}

pub(super) fn execute(action: &mut super::actions::ActionCtx<'_>, cmd: TaskCommand) {
    let ctx = action.ctx;
    let app = &mut *action.app;
    let sid = &action.active_session.id;
    let agent = || {
        ctx.get::<SubagentRuntime>(SERVICE_SUBAGENT)
            .ok_or_else(|| ui_text("子代理未启用", "Agents unavailable").to_owned())
    };
    let timer = || {
        ctx.get::<ScheduleRuntime>(SERVICE_SCHEDULE)
            .ok_or_else(|| ui_text("定时提醒未启用", "Schedule unavailable").to_owned())
    };
    let result = (|| -> Result<&'static str, String> {
        match cmd {
            TaskCommand::Create(TaskKind::Agents, text) => {
                let (options, task) = parse_agent_task(&text)?;
                let agent = agent()?;
                let task = task.to_owned();
                let sid = sid.clone();
                action
                    .submissions
                    .submit(&action.active_session.id, async move {
                        agent
                            .spawn_delegated(&sid, task, None, None, options)
                            .await?;
                        Ok(ui_text("已启动子代理 · /agents", "Agent started · /agents"))
                    });
                Ok(ui_text("正在启动子代理…", "Starting agent…"))
            }
            TaskCommand::Create(TaskKind::Schedule, input) => {
                let (text, delay, interval) = reminder(&input)?;
                timer()?.create(sid, text, delay, interval)?;
                Ok(ui_text(
                    "已安排提醒，退出后失效 · /schedule",
                    "Scheduled until exit · /schedule",
                ))
            }
            TaskCommand::Send(id, text) => {
                let agent = agent()?;
                let pending = agent.send(sid, &id, text);
                action.submissions.submit(sid, async move {
                    pending.await?;
                    Ok(ui_text("已发送给子代理", "Sent to agent"))
                });
                Ok(ui_text("正在发送…", "Sending…"))
            }
            TaskCommand::Stop(kind, id) => {
                let (stopped, done_msg) = match kind {
                    TaskKind::Agents => (
                        agent()?.stop(sid, &id),
                        ui_text("已请求停止", "Stop requested"),
                    ),
                    TaskKind::Schedule => (
                        timer()?.cancel(sid, &id),
                        ui_text("已取消提醒", "Reminder cancelled"),
                    ),
                };
                if !stopped {
                    return Err(ui_text(
                        "任务已结束或不可用",
                        "Task already finished or unavailable",
                    )
                    .into());
                }
                Ok(done_msg)
            }
        }
    })();
    match result {
        Ok(msg) => {
            app.overlay.tasks.reset();
            app.set_flash(msg);
        }
        Err(err) if app.overlay.tasks_open() => app.overlay.tasks.error = Some(err),
        Err(err) => app.push_notice(NoticeLevel::Warn, err),
    }
    refresh(ctx, sid, app);
}
