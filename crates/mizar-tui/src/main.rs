mod cli;
mod mcp_cli;
use cli::{Cli, Command, ExecArgs, Launch, TrustAction};
use cordis::{Context, Service};
use mizar_agent_spine::{
    AgentSpinePlugin, AgentToolsMode, collect_workspace_trust_files_with_extra_paths,
    host::{HostConfig, HostProfile, assemble_host, cli_disabled_plugins},
};
use mizar_llm_router::LlmRouter;
use mizar_tui::{
    ApprovalMode, NoticeLevel, ResumeTarget, TuiConfig,
    exec::{report_exec_input_error, report_exec_startup_error, run_exec_cli},
    format_resume_command, run_tui_with_summary,
    runner::interactive_bin_resolver,
    tools_manager::run_install_tools_cli,
    update::{UpdateOptions, is_version_check_disabled, run_update_cli},
};
use std::io::{self, IsTerminal, Write};
use std::sync::{Arc, RwLock};

fn default_tokio_worker_threads(parallelism: usize) -> usize {
    parallelism.clamp(2, 4)
}

fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2);
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(default_tokio_worker_threads(workers))
        .enable_all()
        .build()
}

fn main() {
    let code = match cli::parse() {
        Err(code) => code,
        Ok(cli) => match runtime() {
            Ok(rt) => rt.block_on(dispatch(cli)),
            Err(err) => match cli.command {
                Some(Command::Exec(args)) => {
                    report_exec_startup_error(args.format(), &err.to_string())
                }
                _ => {
                    eprintln!("error: {err}");
                    1
                }
            },
        },
    };
    std::process::exit(code);
}
fn usage(message: String) -> i32 {
    eprintln!("error: {message}");
    2
}
async fn exec(args: ExecArgs) -> i32 {
    let format = args.format();
    match args.config() {
        Ok(cfg) => run_exec_cli(cfg).await,
        Err(e) => report_exec_input_error(format, &e),
    }
}
async fn dispatch(cli: Cli) -> i32 {
    let result = match cli.command {
        Some(Command::Exec(args)) => return exec(*args).await,
        Some(Command::Bridge(args)) => {
            if args.protocol_version || args.version {
                let value = if args.protocol_version {
                    mizar_bridge::BRIDGE_PROTOCOL_VERSION.to_owned()
                } else {
                    format!("mizar {}", mizar_bridge::bridge_version())
                };
                return if writeln!(io::stdout(), "{value}").is_err() {
                    141
                } else {
                    0
                };
            }
            match args.config() {
                Ok(cfg) => mizar_bridge::run_bridge(cfg).await,
                Err(e) => return usage(e),
            }
        }
        Some(Command::Acp(args)) => {
            if args.protocol_version || args.version {
                let value = if args.protocol_version {
                    mizar_acp::ACP_PROTOCOL_VERSION.to_string()
                } else {
                    format!("mizar {}", mizar_acp::acp_version())
                };
                return if writeln!(io::stdout(), "{value}").is_err() {
                    141
                } else {
                    0
                };
            }
            match args.config() {
                Ok(cfg) => mizar_acp::run_acp(cfg).await,
                Err(e) => return usage(e),
            }
        }
        Some(Command::Mcp(args)) => return mcp_cli::run(args).await,
        Some(Command::Update {
            version,
            force,
            check,
        }) => {
            run_update_cli(UpdateOptions {
                version,
                force,
                check_only: check,
            })
            .await
        }
        Some(Command::InstallTools { force, names }) => run_install_tools_cli(force, &names).await,
        Some(Command::Trust { action, workspace }) => return run_trust_cli(action, workspace),
        Some(Command::Plugins { workspace }) => return run_plugins_cli(workspace),
        None if cli.input.prompt.is_some() || cli.input.prompt_file.is_some() => {
            return exec(ExecArgs::shortcut(cli.agent, cli.input)).await;
        }
        None => {
            let launch = match cli.agent.launch() {
                Ok(l) => l,
                Err(e) => return usage(e),
            };
            if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
                return usage("TUI requires a terminal; use mizar exec or -p".into());
            }
            Box::pin(tui(launch, cli.resume, cli.theme))
                .await
                .map_err(|e| e.to_string())
        }
    };
    if let Err(e) = result {
        eprintln!("error: {e}");
        1
    } else {
        0
    }
}

async fn tui(
    launch: Launch,
    picker: bool,
    theme: Option<mizar_tui::ThemePreset>,
) -> Result<(), Box<dyn std::error::Error>> {
    let Launch {
        workspace,
        host,
        resume,
        flags,
    } = launch;
    let HostConfig {
        loaded: loaded_cfg,
        spine,
        resolved,
        ask,
        diagnostics,
    } = assemble_host(&workspace, HostProfile::InteractiveTui, &host).map_err(|ds| {
        ds.into_iter()
            .map(|d| d.message)
            .collect::<Vec<_>>()
            .join("; ")
    })?;
    let app = Context::new();
    let startup_logs = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let startup_logs_sink = std::sync::Arc::clone(&startup_logs);
    app.logger().set_handler(move |record| {
        if record.level >= cordis::LogLevel::Warn {
            startup_logs_sink
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(mizar_client::events::to_ui_log_record(record));
        }
    });
    let mut spine_cfg = if host.isolated {
        spine
    } else {
        spine.with_ensure_bin(interactive_bin_resolver(&app))
    };
    let mut tui_cfg = TuiConfig::new(workspace);
    if let AgentToolsMode::Coding { mcp, .. } = &mut spine_cfg.tools_mode {
        tui_cfg.update_project_plugin_paths(&loaded_cfg);
        let paths = Arc::clone(&tui_cfg.project_plugin_paths);
        mcp.trust_files_provider = Some(mizar_mcp::TrustFilesCallback::new(move |workspace| {
            let active = paths.read().unwrap().clone();
            collect_workspace_trust_files_with_extra_paths(workspace, &active)
        }));
    }
    tui_cfg.startup_logs = startup_logs;
    tui_cfg.isolated = host.isolated;
    tui_cfg.global_dir = loaded_cfg.global_dir.clone();
    tui_cfg.llm_override = host.llm.clone();
    tui_cfg.mock = host.mock;
    tui_cfg.host_disabled_plugins = cli_disabled_plugins(&host);
    tui_cfg.host_options = host.clone();
    tui_cfg.cli_theme = theme;
    tui_cfg.max_steps = spine_cfg.agent.max_steps;
    tui_cfg.sessions_dir = spine_cfg.sessions_dir.clone();
    tui_cfg.provider = spine_cfg.agent.provider.take();
    tui_cfg.model = spine_cfg.agent.model.take();
    tui_cfg.default_provider = loaded_cfg.settings.default_provider.clone();
    tui_cfg.default_model = loaded_cfg.settings.default_model.clone();
    tui_cfg.reasoning_effort = spine_cfg.agent.reasoning_effort.take();
    tui_cfg.reasoning_effort_from_settings = loaded_cfg.settings.reasoning_effort.is_some();
    tui_cfg.model_from_env = host.has_route_override();
    tui_cfg.effort_from_cli = host.llm.reasoning_effort.is_some();
    tui_cfg.model_from_settings = loaded_cfg.settings.default_model.is_some();
    tui_cfg.disabled_plugins = spine_cfg.disabled_plugins.clone();
    let writing_project = loaded_cfg.settings_path.as_deref()
        == Some(loaded_cfg.project_dir.join("settings.json").as_path());
    tui_cfg.settings_path = loaded_cfg.settings_path;
    if writing_project {
        tui_cfg.inherited_disabled_plugins =
            Arc::new(RwLock::new(loaded_cfg.inherited_disabled_plugins));
        tui_cfg.inherited_disabled_skills =
            Arc::new(RwLock::new(loaded_cfg.inherited_disabled_skills));
        tui_cfg.inherited_disabled_agent_plugins =
            Arc::new(RwLock::new(loaded_cfg.inherited_disabled_agent_plugins));
    }
    if let Some(ui) = &loaded_cfg.settings.ui {
        if let Some(ref theme_name) = ui.theme {
            tui_cfg.theme_preset = mizar_tui_ui::theme::ThemePreset::parse(theme_name);
        }
        tui_cfg.interaction_mode = ui
            .interaction_mode
            .as_deref()
            .and_then(mizar_client_core::InteractionMode::parse)
            .unwrap_or_default();
        tui_cfg.show_thinking = ui.show_thinking;
        tui_cfg.verbose_expanded = ui.verbose_expanded;
        tui_cfg.log_level = ui
            .log_level
            .as_deref()
            .and_then(mizar_client_core::UiLogFilter::parse)
            .unwrap_or_default();
        tui_cfg.side_panel_open = ui.side_panel_open;
        tui_cfg.mouse_capture = ui.mouse_capture;
    }
    if theme.is_some() {
        tui_cfg.theme_preset = theme;
    }
    tui_cfg.resume_session = if picker {
        Some(ResumeTarget::Picker)
    } else {
        resume
    };
    tui_cfg.restrict_to_workspace = loaded_cfg.settings.restrict_to_workspace.unwrap_or(false);
    tui_cfg.check_for_updates = !is_version_check_disabled();
    if ask {
        tui_cfg.approval_mode = ApprovalMode::Ask;
    }
    for diag in diagnostics {
        tui_cfg.startup_notices.push((
            NoticeLevel::Warn,
            format!("{}：{}", diag.source, diag.message),
        ));
    }

    app.try_plugin(AgentSpinePlugin, spine_cfg)?;

    app.try_plugin(LlmRouter::plugin(), resolved.router)?;
    tui_cfg.provider = Some(resolved.active_provider);
    tui_cfg.model = resolved.active_model;

    let run_res = Box::pin(run_tui_with_summary(app.clone(), tui_cfg)).await;
    app.fiber().dispose().await;
    let summary = run_res?;
    if std::io::stdout().is_terminal()
        && let Some(cmd) = format_resume_command(
            &summary,
            &flags,
            false,
            std::env::current_exe().ok().as_deref(),
            std::env::current_dir().ok().as_deref(),
        )
    {
        println!(
            "\n{}\n  {cmd}",
            mizar_client_core::ui_text("可使用以下命令恢复此会话：", "Resume this session with:")
        );
    }
    Ok(())
}

fn resolve_cli_workspace(workspace: Option<std::path::PathBuf>) -> std::path::PathBuf {
    workspace
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| std::path::PathBuf::from("."))
}

fn run_trust_cli(action: TrustAction, workspace: Option<std::path::PathBuf>) -> i32 {
    let ws = resolve_cli_workspace(workspace);
    let store = mizar_tools::trust::ProjectTrustStore::from_env();
    let files = mizar_agent_spine::collect_workspace_trust_files(&ws);
    match action {
        TrustAction::Status => {
            let status = store.check(&ws, &files);
            match status {
                mizar_tools::trust::TrustStatus::NotRequired => {
                    println!(
                        "not-required (no executable .mizar/mcp.json, .mizar/plugins, or project plugins.extraPaths files)"
                    );
                    0
                }
                mizar_tools::trust::TrustStatus::Trusted(rec) => {
                    println!("trusted");
                    println!("root: {}", rec.canonical_root.display());
                    println!("fingerprint: {}", rec.fingerprint);
                    for file in rec.approved_files {
                        println!("  - {file}");
                    }
                    0
                }
                mizar_tools::trust::TrustStatus::Untrusted {
                    canonical_root,
                    fingerprint,
                    files,
                } => {
                    println!("untrusted");
                    println!("root: {}", canonical_root.display());
                    println!("fingerprint: {fingerprint}");
                    for file in files {
                        println!("  - {file}");
                    }
                    1
                }
                mizar_tools::trust::TrustStatus::Modified {
                    canonical_root,
                    expected,
                    actual,
                    files,
                } => {
                    println!("modified");
                    println!("root: {}", canonical_root.display());
                    println!("expected: {expected}");
                    println!("actual:   {actual}");
                    for file in files {
                        println!("  - {file}");
                    }
                    1
                }
                mizar_tools::trust::TrustStatus::InvalidStore(err) => {
                    eprintln!("error: {err}");
                    1
                }
            }
        }
        TrustAction::Approve => match store.approve(&ws, &files) {
            Ok(rec) => {
                println!("approved: {}", rec.canonical_root.display());
                println!("fingerprint: {}", rec.fingerprint);
                for file in rec.approved_files {
                    println!("  - {file}");
                }
                0
            }
            Err(err) => {
                eprintln!("error: {err}");
                1
            }
        },
        TrustAction::Revoke => match store.revoke(&ws) {
            Ok(true) => {
                println!(
                    "revoked: {}",
                    mizar_tools::trust::canonical_project_root(&ws).display()
                );
                0
            }
            Ok(false) => {
                println!(
                    "not-found: {}",
                    mizar_tools::trust::canonical_project_root(&ws).display()
                );
                0
            }
            Err(err) => {
                eprintln!("error: {err}");
                1
            }
        },
    }
}

fn run_plugins_cli(workspace: Option<std::path::PathBuf>) -> i32 {
    let ws = resolve_cli_workspace(workspace);
    let trust_store = mizar_tools::trust::ProjectTrustStore::from_env();
    let trust_files = mizar_agent_spine::collect_workspace_trust_files(&ws);
    let trust_status = trust_store.check(&ws, &trust_files);
    println!("workspace trust: {}", trust_status.label());

    let mut found = 0usize;
    let loaded = mizar_agent_spine::load_mizar_config(&ws);
    let config = loaded.plugins_config(&ws);
    let mut errors = loaded.errors;
    let mut seen_ids = std::collections::HashMap::<String, mizar_agent_spine::PluginOrigin>::new();
    for (origin, path) in config.candidates() {
        match mizar_agent_spine::load_bundle(&path, origin) {
            Ok(bundle) => {
                if let Some(prev_origin) = seen_ids.get(&bundle.id) {
                    errors.push(format!(
                        "plugin `{}` from {} ignored: already loaded from {}",
                        bundle.id,
                        origin.as_str(),
                        prev_origin.as_str()
                    ));
                    continue;
                }
                seen_ids.insert(bundle.id.clone(), origin);
                found += 1;
                let mut parts = Vec::new();
                if bundle.skills_dir.is_some() {
                    parts.push("skills");
                }
                if bundle.mcp_file.is_some() {
                    parts.push("mcp");
                }
                if bundle.hooks_file.is_some() {
                    parts.push("hooks");
                }
                if bundle.js_entry.is_some() {
                    parts.push("js");
                }
                if bundle.has_mizar_ext {
                    parts.push("dev.mizar");
                }
                let trust = match origin {
                    mizar_agent_spine::PluginOrigin::Project => trust_status.label(),
                    _ => "trusted",
                };
                let ver = bundle.manifest.version.as_deref().unwrap_or("-");
                println!(
                    "  - {} ({ver}) [{} | {trust} | {}] {}",
                    bundle.id,
                    origin.as_str(),
                    if parts.is_empty() {
                        "empty".to_string()
                    } else {
                        parts.join(",")
                    },
                    bundle.root.display()
                );
            }
            Err(err) => errors.push(err),
        }
    }
    if found == 0 {
        println!("(no plugins discovered)");
    }
    for err in errors {
        eprintln!("warning: {err}");
    }
    0
}
