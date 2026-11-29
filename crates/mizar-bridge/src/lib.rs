mod bridge_plugin;
mod handlers;
mod rpc;
mod runtime;

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use mizar_agent_spine::resolve_default_sessions_dir;
use serde_json::json;
use tokio::sync::Notify;

use crate::bridge_plugin::BridgeState;
use crate::handlers::dispatch_rpc;
use crate::rpc::{RpcError, RpcPeer};

pub use runtime::{BridgeCliConfig, StartedRuntime, start_runtime};

pub const BRIDGE_PROTOCOL_VERSION: &str = "1.0";

pub fn bridge_version() -> &'static str {
    option_env!("MIZAR_VERSION")
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or(env!("CARGO_PKG_VERSION"))
}

enum BridgeCliAction {
    Run(BridgeCliConfig),
    Help,
    Version,
    ProtocolVersion,
}

fn split_flag_value(raw: &str) -> (&str, Option<String>) {
    if raw.starts_with("--")
        && let Some((name, val)) = raw.split_once('=')
    {
        return (name, Some(val.to_string()));
    }
    if let Some(val) = raw.strip_prefix("-C=") {
        return ("-C", Some(val.to_string()));
    }
    (raw, None)
}

fn take_value<'a, I>(flag: &str, inline: Option<String>, args: &mut I) -> Result<String, String>
where
    I: Iterator<Item = &'a String>,
{
    match inline {
        Some(v) => Ok(v),
        None => args
            .next()
            .cloned()
            .ok_or_else(|| format!("missing value for {flag}")),
    }
}

fn format_bridge_help() -> String {
    format!(
        "\
mizar bridge {} (protocol {})
Long-lived NDJSON JSON-RPC 2.0 bridge over stdio

Usage:
  mizar bridge [OPTIONS]

Options:
  -C, --workspace <dir>         Workspace directory (defaults to current directory)
      --sessions-dir <dir|none> JSONL sessions directory, or none/off/memory to disable
      --isolated                Skip personal ~/.mizar config, MCP, skills, and sessions
      --mock                    Force offline mock LLM route
      --identity <text>         Override system identity prompt
      --identity-file <path>    Read system identity prompt from file
      --personality <text>      Optional system personality prompt section
      --protocol-version        Print supported bridge protocol version and exit
  -V, --version                 Print version and exit
  -h, --help                    Print help and exit",
        bridge_version(),
        BRIDGE_PROTOCOL_VERSION
    )
}

fn parse_bridge_cli_args(args: &[String]) -> Result<BridgeCliAction, String> {
    let mut workspace: Option<PathBuf> = None;
    let mut sessions_dir_raw: Option<String> = None;
    let mut isolated = false;
    let mut mock = false;
    let mut identity: Option<String> = None;
    let mut personality: Option<String> = None;

    let mut iter = args.iter();
    while let Some(raw) = iter.next() {
        let (flag, inline) = split_flag_value(raw);
        match flag {
            "-C" | "--workspace" => {
                let val = take_value(flag, inline, &mut iter)?;
                workspace = Some(PathBuf::from(val));
            }
            "--sessions-dir" => {
                sessions_dir_raw = Some(take_value(flag, inline, &mut iter)?);
            }
            "--isolated" => {
                if inline.is_some() {
                    return Err("--isolated does not take a value".to_string());
                }
                isolated = true;
            }
            "--mock" => {
                if inline.is_some() {
                    return Err("--mock does not take a value".to_string());
                }
                mock = true;
            }
            "--identity" => {
                identity = Some(take_value(flag, inline, &mut iter)?);
            }
            "--identity-file" => {
                let path = take_value(flag, inline, &mut iter)?;
                let text = std::fs::read_to_string(&path)
                    .map_err(|e| format!("failed to read --identity-file \"{path}\": {e}"))?;
                identity = Some(text);
            }
            "--personality" => {
                personality = Some(take_value(flag, inline, &mut iter)?);
            }
            "--protocol-version" => return Ok(BridgeCliAction::ProtocolVersion),
            "-V" | "--version" => return Ok(BridgeCliAction::Version),
            "-h" | "--help" => return Ok(BridgeCliAction::Help),
            other => return Err(format!("unknown argument: {other}")),
        }
    }

    let workspace = match workspace {
        Some(w) => w,
        None => std::env::current_dir().map_err(|e| format!("current_dir failed: {e}"))?,
    };

    let sessions_dir = match sessions_dir_raw.as_deref() {
        Some(raw)
            if matches!(
                raw.trim().to_ascii_lowercase().as_str(),
                "none" | "off" | "memory"
            ) =>
        {
            None
        }
        Some(raw) => Some(PathBuf::from(raw)),
        None if isolated => None,
        None => resolve_default_sessions_dir(),
    };

    Ok(BridgeCliAction::Run(BridgeCliConfig {
        workspace,
        sessions_dir,
        isolated,
        mock,
        identity,
        personality,
    }))
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        let mut sigint = signal(SignalKind::interrupt()).ok();
        tokio::select! {
            _ = async {
                if let Some(ref mut s) = sigterm {
                    let _ = s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
            _ = async {
                if let Some(ref mut s) = sigint {
                    let _ = s.recv().await;
                } else {
                    let _ = tokio::signal::ctrl_c().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

pub async fn run_bridge_cli(args: &[String]) -> Result<(), String> {
    let cfg = match parse_bridge_cli_args(args)? {
        BridgeCliAction::Run(cfg) => cfg,
        BridgeCliAction::Help => {
            println!("{}", format_bridge_help());
            return Ok(());
        }
        BridgeCliAction::Version => {
            println!("mizar {}", bridge_version());
            return Ok(());
        }
        BridgeCliAction::ProtocolVersion => {
            println!("{BRIDGE_PROTOCOL_VERSION}");
            return Ok(());
        }
    };

    let state_slot: Arc<OnceLock<Arc<BridgeState>>> = Arc::new(OnceLock::new());
    let shutdown = Arc::new(Notify::new());

    let dispatch_slot = Arc::clone(&state_slot);
    let (peer, mut reader_handle) = RpcPeer::spawn_stdio(move |method, params| {
        let slot = Arc::clone(&dispatch_slot);
        async move {
            let Some(state) = slot.get().cloned() else {
                return Err(RpcError::app(-32000, "bridge is still initializing"));
            };
            dispatch_rpc(state, method, params).await
        }
    });

    let started = start_runtime(cfg, peer.clone(), Arc::clone(&shutdown)).await?;
    let _ = state_slot.set(Arc::clone(&started.state));

    peer.notify(
        "bridge.ready",
        json!({
            "protocolVersion": BRIDGE_PROTOCOL_VERSION,
            "bridgeVersion": bridge_version(),
            "workspace": started.state.workspace.display().to_string(),
            "isolated": started.state.isolated,
            "mockMode": started.state.mock_mode,
            "activeProvider": started.active_provider,
            "activeModel": started.active_model,
        }),
    );

    tokio::select! {
        _ = shutdown.notified() => {}
        _ = &mut reader_handle => {}
        _ = wait_for_shutdown_signal() => {}
    }
    reader_handle.abort();

    // Allow the runtime.shutdown RPC handler to enqueue its response before flushing.
    tokio::task::yield_now().await;
    peer.flush().await;

    {
        let runs = started.state.active_runs.lock().unwrap();
        for run in runs.values() {
            run.cancel.cancel();
        }
    }
    if let Some(mcp_fiber) = started.state.mcp_fiber.lock().await.take() {
        mcp_fiber.dispose().await;
    }
    let _ = started.app.fiber().dispose().await;
    peer.flush().await;

    Ok(())
}
