mod ndjson;

use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cordis::{Context, LogLevel, Service};
use mizar_agent_loop::{
    AgentError, AgentLoop, AgentLoopContextExt, RunOptions, TurnEndReason, TurnRunReport,
};
use mizar_agent_spine::{
    AgentSpinePlugin, AgentToolsMode,
    host::{HostConfig, HostOptions, HostProfile, assemble_host},
};
use mizar_client::mentions::{FileMentionsConfig, FileMentionsPlugin};
use mizar_client_core::{ClientEvent, HostExtensionFlags, NoticeLevel, SessionSelection};
use mizar_llm::{ErrorDiagnostic, LlmError, LlmErrorCode, ToDiagnostic, sanitize_diagnostic_text};
use mizar_llm_router::LlmRouter;
use mizar_mcp::McpManager;
use mizar_session::{
    Session, SessionContextExt, SessionEvent, SessionPersistenceContextExt, SessionStore,
    SessionTraceEvent,
};
use mizar_trajectory::{
    DEFAULT_TOOL_RESULT_SUMMARY_MAX_CHARS, TimelineMode, TraceExportMeta, TrajectoryExport,
    TrajectoryRuntime, write_trace_export_atomic,
};
use tokio_util::sync::CancellationToken;

use crate::runner::{
    ResumeTarget, SelectionSources, resolve_selection, to_ui_selection, wait_for_services,
};
use ndjson::{ExecStream, now_ms, write_event};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum ExecOutputFormat {
    #[default]
    Text,
    Json,
    Ndjson,
}

impl ExecOutputFormat {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Json => "json",
            Self::Ndjson => "ndjson",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ExecConfig {
    pub host: HostOptions,
    pub workspace: PathBuf,
    pub prompt: Option<String>,
    pub prompt_file: Option<PathBuf>,
    pub resume_session: Option<ResumeTarget>,
    pub resume_flags: Vec<String>,
    pub timeout_secs: Option<u64>,
    pub trace_out: Option<PathBuf>,
    pub output_file: Option<PathBuf>,
    pub output_format: ExecOutputFormat,
    pub quiet: bool,
    pub verbose: bool,
    pub system_prompt: Option<String>,
    pub append_system_prompt: Option<String>,
}

struct Input {
    prompt: String,
    prepare_input: Option<String>,
    system: Option<String>,
    append: Option<String>,
    output: Option<std::fs::File>,
}

fn read_text(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))
}
fn system_text(raw: String) -> Result<String, String> {
    let path = Path::new(&raw);
    if path.exists() {
        read_text(path)
    } else {
        Ok(raw)
    }
}
fn open_output(path: &Path) -> io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .mode(0o600);
    }
    let file = opts.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("expected a regular file"));
    }
    Ok(file)
}

fn prepare_input(cfg: ExecConfig) -> Result<Input, String> {
    let force = cfg.prompt.as_deref() == Some("-");
    let explicit = match cfg.prompt_file {
        Some(path) => Some(read_text(&path)?),
        None => cfg.prompt.filter(|_| !force),
    }
    .map(|s| validate_non_blank_prompt(s, "prompt"))
    .transpose()?;
    let system = cfg.system_prompt.map(system_text).transpose()?;
    let append = cfg.append_system_prompt.map(system_text).transpose()?;
    let output = cfg
        .output_file
        .map(|p| open_output(&p).map_err(|e| format!("--output-file {}: {e}", p.display())))
        .transpose()?;
    let mut pipe = String::new();
    if force || !io::stdin().is_terminal() {
        const LIMIT: u64 = 8 * 1024 * 1024;
        let mut bytes = Vec::new();
        io::stdin()
            .lock()
            .take(LIMIT + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| format!("stdin: {e}"))?;
        if bytes.len() as u64 > LIMIT {
            return Err("stdin exceeds 8 MiB".into());
        }
        pipe = String::from_utf8(bytes).map_err(|_| "stdin must be UTF-8")?;
    }
    let (prompt, prepare_input) = match explicit {
        Some(s) if pipe.is_empty() => (s, None),
        Some(s) => (format!("{s}\n\n<stdin>\n{pipe}\n</stdin>"), Some(s)),
        None => (
            validate_non_blank_prompt(pipe, "stdin; provide PROMPT, -p or piped input")?,
            Some(String::new()),
        ),
    };
    Ok(Input {
        prompt,
        prepare_input,
        system,
        append,
        output,
    })
}

async fn read_input(cfg: ExecConfig, cancel: &CancellationToken) -> Result<Input, String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("exec-input".into())
        .spawn(move || {
            let _ = tx.send(prepare_input(cfg));
        })
        .map_err(|e| e.to_string())?;
    tokio::select! {biased;
        ()=cancel.cancelled()=>Err("input cancelled".into()),
        result=rx=>result.map_err(|e|e.to_string())?,
    }
}

fn validate_non_blank_prompt(text: String, source: &str) -> Result<String, String> {
    if text.trim().is_empty() {
        return Err(format!("empty or whitespace-only prompt from {source}"));
    }
    Ok(text)
}

fn format_sanitized_llm_error(err: &LlmError, sanitized_msg: String) -> String {
    let lower = sanitized_msg.to_ascii_lowercase();

    let mut meta = Vec::new();
    if let Some(status) = err.status {
        meta.push(format!("status={status}"));
    }
    if let Some(retry_after_ms) = err.retry_after_ms {
        meta.push(format!("retry_after_ms={retry_after_ms}"));
    }
    meta.push(format!("code={}", err.code.as_str()));

    match err.code {
        LlmErrorCode::ContextWindowExceeded => {
            meta.push("detail=input token count exceeds the maximum number of tokens".to_string());
        }
        LlmErrorCode::Auth | LlmErrorCode::InvalidCredential => {
            const HARBOR_AUTH_PATTERNS: &[&str] = &[
                "invalid_api_key",
                "invalid api key",
                "api key is invalid",
                "incorrect api key provided",
                "unexpected status 401 unauthorized",
            ];
            if !HARBOR_AUTH_PATTERNS.iter().any(|p| lower.contains(p)) {
                let detail = if err.status == Some(401) || err.code == LlmErrorCode::Auth {
                    "detail=unexpected status 401 Unauthorized"
                } else {
                    "detail=Invalid API key"
                };
                meta.push(detail.to_string());
            }
        }
        LlmErrorCode::MissingCredential => {
            meta.push("detail=Not logged in: missing credential".to_string());
        }
        LlmErrorCode::Quota if !lower.contains("quota exceeded") => {
            meta.push("detail=Quota exceeded.".to_string());
        }
        _ => {}
    }

    if sanitized_msg.is_empty() {
        format!("({})", meta.join(", "))
    } else {
        format!("{sanitized_msg} ({})", meta.join(", "))
    }
}

fn configure_exec_logger(app: &Context, secrets: Arc<Mutex<Arc<[String]>>>) {
    app.logger().set_level(LogLevel::Warn);
    app.logger().set_handler(move |rec| {
        if matches!(rec.level, LogLevel::Warn | LogLevel::Error) {
            let line = format!("[{} {}] {}", rec.tag, rec.name, rec.message);
            eprintln!(
                "{}",
                sanitize_diagnostic_text(&line, &secrets.lock().unwrap())
            );
        }
    });
}

fn resolve_exec_session(
    sessions: &SessionStore,
    target: Option<&ResumeTarget>,
    workspace: &Path,
) -> Result<(Arc<Session>, bool), String> {
    match target {
        Some(ResumeTarget::Picker) => {
            Err("use -s ID in non-interactive exec mode (code=invalid_request)".to_string())
        }
        Some(ResumeTarget::Id(target_id)) => sessions
            .get_for_resume(target_id)
            .map(|found| (found, true))
            .ok_or_else(|| format!("session \"{target_id}\" not found (code=invalid_request)")),
        Some(ResumeTarget::LatestInWorkspace) => {
            crate::runner::latest_session_in_workspace(sessions, workspace)
                .map(|s| (s, true))
                .ok_or_else(|| "no previous session in workspace".to_owned())
        }
        None => Ok((sessions.create(None), false)),
    }
}

async fn check_exec_flush_error(
    app: &Context,
    session: &Session,
    run_res: &Result<TurnRunReport, AgentError>,
) -> Option<(String, ErrorDiagnostic)> {
    let covered = !matches!(run_res, Err(AgentError::SessionBusy { .. }))
        && session.with_all_entries(|log| {
            log.last().is_none_or(|entry| {
                matches!(
                    entry.event,
                    SessionEvent::Trace {
                        detail: SessionTraceEvent::TurnEnd { .. }
                    }
                )
            })
        });
    let error = if covered {
        None
    } else {
        session
            .flush_async()
            .await
            .err()
            .map(|e| (e.to_string(), e.to_diagnostic()))
    };
    error.or_else(|| {
        app.session_persistence()
            .and_then(|backend| backend.last_error())
            .map(|msg| {
                let diag = ErrorDiagnostic::new("exec.storage", &msg);
                (msg, diag)
            })
    })
}

fn register_gate(app: &Context, denied: Arc<AtomicBool>) -> Result<(), cordis::CordisError> {
    use cordis::{BoxFuture, Next};
    use mizar_tools::{EVENT_TOOLS_PRE_EXECUTE, PreExecuteDecision, ToolExecution};
    let ctx = app.clone();
    app.on_waterfall_with(
        EVENT_TOOLS_PRE_EXECUTE,
        move |exec: ToolExecution,
              next: Next<ToolExecution, BoxFuture<'static, PreExecuteDecision>>| {
            if mizar_client::tool_call_needs_approval(&ctx, &exec.name, &exec.args) {
                denied.store(true, Ordering::SeqCst);
                Box::pin(async move {
                    PreExecuteDecision::deny(format!("{}: {APPROVAL_ERROR}", exec.name))
                }) as BoxFuture<'static, PreExecuteDecision>
            } else {
                next.call(exec)
            }
        },
        cordis::EventOptions {
            priority: mizar_tools::PRIORITY_PRE_EXECUTE_APPROVAL,
            ..Default::default()
        },
    )?;
    Ok(())
}
const APPROVAL_ERROR: &str = "approval required; headless exec denied the tool. Review the task and use --no-approve only if trusted";

pub async fn run_exec_cli(cfg: ExecConfig) -> i32 {
    let exec_started = std::time::Instant::now();
    let mut log_secrets = mizar_llm::env_secret_values();
    let stream = Arc::new(Mutex::new(ExecStream::default()));
    let cancel = CancellationToken::new();
    let timed_out = Arc::new(AtomicBool::new(false));
    let signal_code = Arc::new(AtomicI32::new(0));

    let _signals = AbortOnDrop(spawn_signal_watcher(
        cancel.clone(),
        Arc::clone(&signal_code),
    ));
    let _timeout = cfg.timeout_secs.map(|secs| {
        let timeout_cancel = cancel.clone();
        let timeout_flag = Arc::clone(&timed_out);
        AbortOnDrop(tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(secs)).await;
            timeout_flag.store(true, Ordering::SeqCst);
            timeout_cancel.cancel();
        }))
    });

    let interruption = || interrupted_exit(&timed_out, cfg.timeout_secs, &signal_code);
    let finish = |secrets: &[String],
                  mut outcome: TurnExitOutcome,
                  app: Option<&Context>,
                  session: Option<(&Session, bool, u64)>,
                  report: Option<&TurnRunReport>,
                  provider: Option<String>,
                  model: Option<String>| {
        let json_meta = (cfg.output_format != ExecOutputFormat::Text).then(|| {
            let mut stream = stream.lock().unwrap();
            if let Some(err) = stream.write_error.take()
                && outcome.exit_code == 0
            {
                outcome =
                    TurnExitOutcome::failure("error", format!("failed to write stdout: {err}"));
            }
            let (session, resumed, duration) = match session {
                Some((s, resumed, duration)) => (Some(s), resumed, duration),
                None => (None, false, exec_started.elapsed().as_millis() as u64),
            };
            stream.result_fields(session, resumed, duration)
        });
        if let Some(detail) = &mut outcome.error_detail {
            detail.sanitize_in_place(secrets);
        }
        if let Some(err) = &mut outcome.error {
            *err = sanitize_diagnostic_text(err, secrets);
            if let Some(detail) = &outcome.error_detail {
                eprintln!("error [{} | trace={}]: {err}", detail.code, detail.trace_id);
            } else {
                eprintln!("error: {err}");
            }
        }
        if let Err(err) = outcome.write_output(cfg.output_format, report, json_meta) {
            if err.kind() == io::ErrorKind::BrokenPipe {
                return 141;
            }
            let msg = sanitize_diagnostic_text(&format!("failed to write stdout: {err}"), secrets);
            eprintln!("error: {msg}");
            if outcome.exit_code == 0 {
                outcome = TurnExitOutcome::failure("error", msg);
            }
        }
        let code = outcome.exit_code;
        export_exec_trace_best_effort(
            cfg.trace_out.as_deref(),
            app,
            session.map(|(session, _, _)| session.id.as_str()),
            TraceExportMeta {
                exit_code: code,
                termination_reason: outcome.termination_reason.to_owned(),
                error: outcome.error,
                duration_ms: exec_started.elapsed().as_millis() as u64,
                provider,
                model,
                isolated: cfg.host.isolated,
                output_format: Some(cfg.output_format.as_str().to_owned()),
            },
            secrets,
        );
        code
    };

    let early = |outcome| {
        finish(
            &log_secrets,
            outcome,
            None,
            None,
            None,
            cfg.host.llm.provider.clone(),
            cfg.host.llm.model.clone(),
        )
    };
    let Input {
        prompt,
        prepare_input,
        system,
        append,
        mut output,
    } = match read_input(cfg.clone(), &cancel).await {
        Ok(input) => input,
        Err(e) => return early(interruption().unwrap_or_else(|| TurnExitOutcome::usage(e))),
    };
    let HostConfig {
        spine: mut spine_cfg,
        mut resolved,
        loaded,
        ask,
        diagnostics,
    } = match assemble_host(&cfg.workspace, HostProfile::HeadlessExec, &cfg.host) {
        Ok(host) => host,
        Err(diagnostics) => {
            return early(TurnExitOutcome::failure(
                "startup",
                diagnostics
                    .into_iter()
                    .filter_map(|d| {
                        if d.is_warning {
                            eprintln!("[{}] {}", d.source, d.message);
                            None
                        } else {
                            Some(d.message)
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("; "),
            ));
        }
    };
    for diag in diagnostics {
        eprintln!("[{}] {}", diag.source, diag.message);
    }
    if let Some(jobs) = spine_cfg.jobs.as_mut()
        && jobs.notify == mizar_jobs::JobNotificationMode::Wakeup
    {
        jobs.notify = mizar_jobs::JobNotificationMode::Quiet;
    }
    log_secrets.extend(
        loaded
            .router
            .providers
            .values()
            .filter_map(|r| r.api_key.clone()),
    );
    let restore_route = cfg.resume_session.is_some() && !cfg.host.has_route_override();
    let route_error = |err: LlmError, secrets: &[String]| {
        let message =
            format_sanitized_llm_error(&err, sanitize_diagnostic_text(&err.message, secrets));
        TurnExitOutcome::failure_with_diagnostic("startup", message, err.to_diagnostic())
    };
    if !cfg.host.mock && !restore_route {
        match resolved.validate_active_route() {
            Ok(Some(secret)) => log_secrets.push(secret),
            Ok(None) => {}
            Err(err) => {
                return finish(
                    &log_secrets,
                    route_error(err, &log_secrets),
                    None,
                    None,
                    None,
                    Some(resolved.active_provider),
                    resolved.active_model,
                );
            }
        }
    }
    if system.is_some() {
        spine_cfg.identity = system;
    }
    if let Some(extra) = append {
        spine_cfg.personality = Some(match spine_cfg.personality {
            Some(s) => format!("{s}\n\n{extra}"),
            None => extra,
        });
    }
    let router = if restore_route {
        resolved.router.clone()
    } else {
        std::mem::take(&mut resolved.router)
    };
    let startup_effort = spine_cfg.agent.reasoning_effort.take();
    let configured_max_steps = spine_cfg.agent.max_steps;
    let configured_max_tokens = spine_cfg.agent.max_tokens;
    let has_sessions_dir = spine_cfg.sessions_dir.is_some();

    let mut log_secrets: Arc<[String]> = log_secrets.into();
    let logger_secrets = Arc::new(Mutex::new(Arc::clone(&log_secrets)));
    let app = Context::new();
    configure_exec_logger(&app, Arc::clone(&logger_secrets));

    let ext_flags = HostExtensionFlags::from_disabled_plugins(&spine_cfg.disabled_plugins);
    let restrict_to_workspace = match &spine_cfg.tools_mode {
        AgentToolsMode::Coding { coding, .. } => coding.restrict_to_workspace,
        _ => false,
    };

    let include_tools = spine_cfg.include_tools.clone();
    let enabled_tools = spine_cfg.enable_tools.clone();
    if let Err(e) = app.try_plugin(AgentSpinePlugin, spine_cfg) {
        app.fiber().dispose().await;
        return finish(
            &log_secrets,
            TurnExitOutcome::failure("startup", e.to_string()),
            None,
            None,
            None,
            Some(resolved.active_provider),
            resolved.active_model,
        );
    }
    let denied = Arc::new(AtomicBool::new(false));
    if ask && let Err(e) = register_gate(&app, Arc::clone(&denied)) {
        app.fiber().dispose().await;
        return finish(
            &log_secrets,
            TurnExitOutcome::failure("approval", e.to_string()),
            None,
            None,
            None,
            Some(resolved.active_provider),
            resolved.active_model,
        );
    }
    if let Err(e) = app.try_plugin(LlmRouter::plugin(), router) {
        app.fiber().dispose().await;
        return finish(
            &log_secrets,
            TurnExitOutcome::failure("startup", e.to_string()),
            None,
            None,
            None,
            Some(resolved.active_provider),
            resolved.active_model,
        );
    }
    if ext_flags.file_mentions {
        let mention_secrets = Arc::clone(&logger_secrets);
        let mention_ws = cfg.workspace.clone();
        if let Err(e) = app.try_plugin(
            FileMentionsPlugin,
            FileMentionsConfig::with_callback(mention_ws, restrict_to_workspace, move |ev| {
                if let ClientEvent::Notice { level, text } = ev {
                    let tag = match level {
                        NoticeLevel::Info => "I",
                        NoticeLevel::Warn => "W",
                        NoticeLevel::Error => "E",
                    };
                    let clean = sanitize_diagnostic_text(&text, &mention_secrets.lock().unwrap());
                    eprintln!("[{tag} mentions] {clean}");
                }
            }),
        ) {
            app.fiber().dispose().await;
            return finish(
                &log_secrets,
                TurnExitOutcome::failure("startup", e.to_string()),
                None,
                None,
                None,
                Some(resolved.active_provider),
                resolved.active_model,
            );
        }
    }

    let init_res = tokio::select! {
        biased;
        () = cancel.cancelled() => Err("startup cancelled".to_string()),
        res = async {
            wait_for_services(&app).await.map_err(|e| e.to_string())?;
            if let Some(mcp) = app.get::<McpManager>("mcp") {
                mcp.wait_for_initial_catalog(include_tools.as_deref()).await;
                if include_tools.is_none() && !enabled_tools.is_empty() {
                    mcp.wait_for_initial_catalog(Some(&enabled_tools)).await;
                }
            }
            Ok::<(), String>(())
        } => res,
    };

    let (outcome, session_info, report) = async {
        if let Err(err_msg) = init_res {
            let outcome =
                interruption().unwrap_or_else(|| TurnExitOutcome::failure("error", err_msg));
            return (outcome, None, None);
        }
        if has_sessions_dir && app.session_persistence().is_none() {
            let outcome = interruption().unwrap_or_else(|| {
                TurnExitOutcome::failure(
                    "storage",
                    "session persistence backend is unavailable (code=storage)",
                )
            });
            return (outcome, None, None);
        }
        let (sessions, agent_loop) = match (app.sessions(), app.service::<AgentLoop>("agentLoop")) {
            (Ok(sessions), Ok(agent_loop)) => (sessions, agent_loop),
            (Err(err), _) | (_, Err(err)) => {
                return (
                    TurnExitOutcome::failure("error", err.to_string()),
                    None,
                    None,
                );
            }
        };
        let (session, resumed) =
            match resolve_exec_session(&sessions, cfg.resume_session.as_ref(), &cfg.workspace) {
                Ok(pair) => pair,
                Err(msg) => return (TurnExitOutcome::failure("invalid_request", msg), None, None),
            };

        let sources = SelectionSources {
            startup: SessionSelection {
                provider: Some(resolved.active_provider.clone()),
                model: resolved.active_model.clone(),
                reasoning_effort: startup_effort,
            },
            session: session.latest_selection().map(to_ui_selection),
            model_from_env: !restore_route,
            effort_from_cli: cfg.host.llm.reasoning_effort.is_some(),
            ..Default::default()
        };
        let selection = resolve_selection(&sources, resumed).unwrap_or(sources.startup);
        if restore_route {
            if let Some(provider) = selection.provider {
                resolved.active_provider = provider;
            }
            resolved.active_model = selection.model.or_else(|| {
                resolved
                    .router
                    .providers
                    .get(&resolved.active_provider)
                    .and_then(|r| r.default_model_id())
            });
            match resolved.validate_active_route() {
                Ok(Some(secret)) => {
                    let mut secrets = log_secrets.to_vec();
                    secrets.push(secret);
                    log_secrets = secrets.into();
                    *logger_secrets.lock().unwrap() = Arc::clone(&log_secrets);
                }
                Ok(None) => {}
                Err(err) => return (route_error(err, &log_secrets), None, None),
            }
        }
        let active_provider = &resolved.active_provider;
        let active_model = &resolved.active_model;
        let effective_effort = selection.reasoning_effort;
        if !cfg.host.mock && has_sessions_dir {
            session.record_selection(
                Some(active_provider.clone()),
                active_model.clone(),
                effective_effort,
            );
        }
        let turn_started = std::time::Instant::now();
        stream.lock().unwrap().configure(&cfg, configured_max_steps);
        ndjson::subscribe(&app, &session.id, &stream, &log_secrets);
        stream.lock().unwrap().emit(
            serde_json::json!({
                "type": "session", "session_id": session.id, "resumed": resumed,
                "provider": active_provider, "model": active_model,
            }),
            now_ms(),
        );
        let opts = RunOptions {
            prepare_input,
            provider: Some(active_provider.clone()),
            model: active_model.clone(),
            max_steps: configured_max_steps,
            max_tokens: configured_max_tokens,
            reasoning_effort: effective_effort,
            ..Default::default()
        };
        let run_res = agent_loop
            .run_with_report(Arc::clone(&session), prompt, cancel.clone(), opts)
            .await;
        let duration_ms = turn_started.elapsed().as_millis() as u64;

        let flush_error =
            if has_sessions_dir && !matches!(run_res, Err(AgentError::Persistence { .. })) {
                check_exec_flush_error(&app, &session, &run_res).await
            } else {
                None
            };
        let mut outcome = interruption()
            .unwrap_or_else(|| classify_turn_result(&run_res, configured_max_steps, &log_secrets));
        if denied.load(Ordering::SeqCst) && matches!(outcome.exit_code, 0 | 3) {
            outcome = TurnExitOutcome::failure("approval", APPROVAL_ERROR);
        }
        if outcome.termination_reason == "max_steps"
            && has_sessions_dir
            && flush_error.is_none()
            && let Some(cmd) = crate::format_resume_command(
                &crate::TuiExitSummary {
                    session_id: session.id.clone(),
                    persisted: true,
                },
                &cfg.resume_flags,
                true,
                None,
                None,
            )
        {
            eprintln!("Resume: {cmd}");
        }
        if let Some((err, diag)) = flush_error {
            let msg = format!("failed to persist session: {err} (code=storage)");
            if outcome.exit_code == 0 {
                outcome = TurnExitOutcome::failure_with_diagnostic("storage", msg, diag);
            } else {
                let clean = sanitize_diagnostic_text(&msg, &log_secrets);
                eprintln!("[W storage] {clean}");
            }
        }
        (outcome, Some((session, resumed, duration_ms)), run_res.ok())
    }
    .await;

    let mut outcome = outcome;
    if let Some(file) = output.as_mut()
        && let Some(r) = &report
        && !r.text.is_empty()
        && let Err(e) = file
            .set_len(0)
            .and_then(|_| file.write_all(r.text.as_bytes()))
            .and_then(|_| file.flush())
    {
        outcome = TurnExitOutcome::failure("output", e.to_string());
    }
    let exit_code = finish(
        &log_secrets,
        outcome,
        Some(&app),
        session_info.as_ref().map(|(s, r, d)| (s.as_ref(), *r, *d)),
        report.as_ref(),
        Some(resolved.active_provider),
        resolved.active_model,
    );
    let cleanup = async {
        if let Ok(agent_loop) = app.agent_loop() {
            agent_loop.shutdown().await;
        }
        if let Some(jobs) = app.get::<mizar_jobs::JobsRuntime>(mizar_jobs::SERVICE_JOBS) {
            jobs.shutdown().await;
        }
        app.fiber().dispose().await;
    };
    if tokio::time::timeout(Duration::from_secs(3), cleanup)
        .await
        .is_err()
    {
        app.logger()
            .warn("exec cleanup exceeded the 3 second shutdown budget");
    }
    exit_code
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct TurnExitOutcome {
    exit_code: i32,
    termination_reason: &'static str,
    error: Option<String>,
    error_detail: Option<ErrorDiagnostic>,
}

fn export_exec_trace_best_effort(
    trace_out: Option<&Path>,
    app: Option<&Context>,
    session_id: Option<&str>,
    mut meta: TraceExportMeta,
    secrets: &[String],
) {
    let Some(path) = trace_out else {
        return;
    };

    if let Some(ref err_msg) = meta.error {
        meta.error = Some(sanitize_diagnostic_text(err_msg, secrets));
    }

    let export = match (app, session_id) {
        (Some(ctx), Some(sid)) => {
            if let Some(traj) = ctx.get::<TrajectoryRuntime>("trajectory") {
                traj.build_trace_export(
                    sid,
                    TimelineMode::Sequence,
                    meta,
                    DEFAULT_TOOL_RESULT_SUMMARY_MAX_CHARS,
                )
            } else {
                TrajectoryExport::empty(sid, meta)
            }
        }
        _ => TrajectoryExport::empty(session_id.unwrap_or(""), meta),
    };

    if let Err(err) = write_trace_export_atomic(path, &export) {
        let message = format!(
            "failed to write trajectory trace to \"{}\": {err}",
            path.display()
        );
        eprintln!("[W trace] {}", sanitize_diagnostic_text(&message, secrets));
    }
}

impl TurnExitOutcome {
    fn usage(message: impl Into<String>) -> Self {
        let mut outcome = Self::failure("invalid_request", message);
        outcome.exit_code = 2;
        outcome
    }
    fn budget(reason: &'static str, message: impl Into<String>) -> Self {
        let mut outcome = Self::failure(reason, message);
        outcome.exit_code = 3;
        outcome
    }
    fn ok(reason: &'static str) -> Self {
        Self {
            exit_code: 0,
            termination_reason: reason,
            error: None,
            error_detail: None,
        }
    }

    fn with_code(
        exit_code: i32,
        reason: &'static str,
        message: impl Into<String>,
        detail: ErrorDiagnostic,
    ) -> Self {
        Self {
            exit_code,
            termination_reason: reason,
            error: Some(message.into()),
            error_detail: Some(detail),
        }
    }

    fn failure(reason: &'static str, message: impl Into<String>) -> Self {
        let msg = message.into();
        let detail = ErrorDiagnostic::new(format!("exec.{reason}"), msg.clone());
        Self::with_code(1, reason, msg, detail)
    }

    fn failure_with_diagnostic(
        reason: &'static str,
        message: impl Into<String>,
        detail: ErrorDiagnostic,
    ) -> Self {
        Self::with_code(1, reason, message, detail)
    }

    fn write_output(
        &self,
        format: ExecOutputFormat,
        report: Option<&TurnRunReport>,
        meta: Option<serde_json::Value>,
    ) -> io::Result<()> {
        let text = report.map_or("", |r| r.text.as_str());
        if format != ExecOutputFormat::Text {
            let mut payload =
                meta.unwrap_or_else(|| ExecStream::default().result_fields(None, false, 0));
            payload["type"] = "result".into();
            payload["reason"] = self.termination_reason.into();
            payload["exit_code"] = self.exit_code.into();
            payload["text"] = text.into();
            payload["error"] = serde_json::Value::Null;
            payload["error_detail"] = serde_json::Value::Null;
            if let Some(error) = &self.error {
                payload["error"] = error.as_str().into();
            }
            if let Some(detail) = &self.error_detail
                && let Ok(val) = serde_json::to_value(detail)
            {
                payload["error_detail"] = val;
            }
            return write_event(payload, now_ms());
        }
        let mut out = io::stdout().lock();
        if !text.is_empty() {
            write!(out, "{text}")?;
            if !text.ends_with('\n') {
                writeln!(out)?;
            }
        }
        out.flush()
    }
}

pub fn report_exec_input_error(format: ExecOutputFormat, message: &str) -> i32 {
    report_early_error(format, TurnExitOutcome::usage(message))
}

pub fn report_exec_startup_error(format: ExecOutputFormat, message: &str) -> i32 {
    report_early_error(format, TurnExitOutcome::failure("startup", message))
}

fn report_early_error(format: ExecOutputFormat, mut outcome: TurnExitOutcome) -> i32 {
    let secrets = mizar_llm::env_secret_values();
    if let Some(detail) = &mut outcome.error_detail {
        detail.sanitize_in_place(&secrets);
        eprintln!(
            "error [{} | trace={}]: {}",
            detail.code, detail.trace_id, detail.message
        );
        outcome.error = Some(detail.message.clone());
    }
    if let Err(e) = outcome.write_output(format, None, None)
        && e.kind() == io::ErrorKind::BrokenPipe
    {
        141
    } else {
        outcome.exit_code
    }
}

fn interrupted_exit(
    timed_out: &AtomicBool,
    timeout_secs: Option<u64>,
    signal_code: &AtomicI32,
) -> Option<TurnExitOutcome> {
    if timed_out.load(Ordering::SeqCst) {
        let secs = timeout_secs.unwrap_or(0);
        let msg = format!("execution timed out after {secs}s (code=timeout)");
        let detail = ErrorDiagnostic::new("exec.timeout", msg.clone())
            .with_retryable(true)
            .with_ctx("timeoutSecs", secs.to_string());
        return Some(TurnExitOutcome::with_code(124, "timeout", msg, detail));
    }
    let sig = signal_code.load(Ordering::SeqCst);
    (sig != 0).then(|| {
        let msg = "execution interrupted by signal (code=cancelled)".to_owned();
        let detail = ErrorDiagnostic::new("exec.cancelled", msg.clone());
        TurnExitOutcome::with_code(sig, "cancelled", msg, detail)
    })
}

fn classify_turn_result(
    run_res: &Result<TurnRunReport, AgentError>,
    configured_max_steps: Option<usize>,
    secrets: &[String],
) -> TurnExitOutcome {
    match run_res {
        Ok(report) => match &report.reason {
            TurnEndReason::Completed => TurnExitOutcome::ok("completed"),
            TurnEndReason::Yielded => TurnExitOutcome::ok("yielded"),
            TurnEndReason::MaxSteps => TurnExitOutcome::budget(
                "max_steps",
                format!(
                    "max steps exceeded (steps={}, max_steps={}, code=max_steps)",
                    report.steps,
                    configured_max_steps.unwrap_or(report.steps)
                ),
            ),
            TurnEndReason::Cancelled => {
                TurnExitOutcome::failure("cancelled", "execution cancelled (code=cancelled)")
            }
            TurnEndReason::Error { message } => TurnExitOutcome::failure("error", message),
            TurnEndReason::Truncated => TurnExitOutcome::budget(
                "truncated",
                "model output truncated: response exceeded model output token maximum (code=max_tokens)",
            ),
        },
        Err(AgentError::Llm(err)) if err.code == LlmErrorCode::Cancelled => {
            TurnExitOutcome::failure_with_diagnostic(
                "cancelled",
                "execution cancelled (code=cancelled)",
                err.to_diagnostic(),
            )
        }
        Err(AgentError::Llm(err)) => TurnExitOutcome::failure_with_diagnostic(
            "error",
            format_sanitized_llm_error(err, sanitize_diagnostic_text(&err.message, secrets)),
            err.to_diagnostic(),
        ),
        Err(err @ AgentError::Persistence { .. }) => TurnExitOutcome::failure_with_diagnostic(
            "storage",
            format!("failed to persist session: {err} (code=storage)"),
            err.to_diagnostic(),
        ),
        Err(err) => {
            TurnExitOutcome::failure_with_diagnostic("error", err.to_string(), err.to_diagnostic())
        }
    }
}

fn spawn_signal_watcher(
    cancel: CancellationToken,
    signal_code: Arc<AtomicI32>,
) -> tokio::task::JoinHandle<()> {
    #[cfg(unix)]
    let mut signals = {
        use tokio::signal::unix::{SignalKind, signal};
        [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGPIPE].map(|sig| {
            signal(SignalKind::from_raw(sig))
                .map_err(|err| eprintln!("[W] signal {sig}: {err}"))
                .ok()
        })
    };
    tokio::spawn(async move {
        loop {
            #[cfg(unix)]
            let code = {
                async fn receive(signal: &mut Option<tokio::signal::unix::Signal>) {
                    if let Some(s) = signal
                        && s.recv().await.is_some()
                    {
                        return;
                    }
                    std::future::pending::<()>().await;
                }
                let [int, term, hup, pipe] = &mut signals;
                tokio::select! {
                    _ = receive(int) => 130,
                    _ = receive(term) => 143,
                    _ = receive(hup) => 129,
                    _ = receive(pipe) => 141,
                }
            };
            #[cfg(not(unix))]
            let code = {
                if tokio::signal::ctrl_c().await.is_err() {
                    return;
                }
                130
            };
            if code == 141 {
                let _ = signal_code.compare_exchange(0, code, Ordering::SeqCst, Ordering::SeqCst);
                cancel.cancel();
                return;
            }
            if signal_code.swap(code, Ordering::SeqCst) != 0 {
                std::process::exit(code);
            }
            cancel.cancel();
        }
    })
}
