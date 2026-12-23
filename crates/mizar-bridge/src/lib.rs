mod bridge_plugin;
mod handlers;
mod rpc;
mod runtime;

use std::sync::{Arc, OnceLock};

use mizar_agent_loop::AgentLoopContextExt;

use crate::bridge_plugin::BridgeState;
use crate::handlers::dispatch_rpc;
use crate::rpc::{RpcError, RpcPeer, rpc_params};
use crate::runtime::start_runtime;
pub use crate::runtime::{BridgeCliConfig, BridgeToolsMode};

pub const BRIDGE_PROTOCOL_VERSION: &str = "2.0";

pub fn bridge_version() -> &'static str {
    option_env!("MIZAR_VERSION")
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or(env!("CARGO_PKG_VERSION"))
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

pub async fn run_bridge(cfg: BridgeCliConfig) -> Result<(), String> {
    let state_slot: Arc<OnceLock<Arc<BridgeState>>> = Arc::new(OnceLock::new());

    let dispatch_slot = Arc::clone(&state_slot);
    let (peer, mut reader_handle) = RpcPeer::spawn_stdio(move |method, params| {
        let slot = Arc::clone(&dispatch_slot);
        async move {
            if method == "runtime.shutdown" {
                return Ok(serde_json::json!({ "ok": true }));
            }
            let Some(state) = slot.get().cloned() else {
                return Err(RpcError::app(-32000, "bridge is still initializing"));
            };
            dispatch_rpc(state, method, params).await
        }
    });

    let started = match start_runtime(cfg, peer.clone()).await {
        Ok(started) => started,
        Err(err) => {
            peer.stop_reading.cancel();
            let _ = reader_handle.await;
            return Err(err);
        }
    };
    // Keep the reader and shutdown signals live during Direct MCP discovery.
    let mut signal = std::pin::pin!(wait_for_shutdown_signal());
    let reader_result = loop {
        tokio::select! {
            biased;
            result = &mut reader_handle => break Some(result),
            _ = peer.shutdown.notified() => break None,
            _ = &mut signal => break None,
            _ = started.wait_for_initial_catalog(), if state_slot.get().is_none() => {
                started.restore_wakeups();
                let route = started.state.route.read().unwrap().clone();
                let _ = state_slot.set(Arc::clone(&started.state));

                peer.notify_params(
                    "bridge.ready",
                    rpc_params! {
                        protocol_version: BRIDGE_PROTOCOL_VERSION,
                        bridge_version: bridge_version(),
                        workspace: started.state.workspace.to_string_lossy(),
                        isolated: started.state.isolated,
                        mock_mode: route.mock_mode,
                        tools_mode: started.state.tools_mode.as_str(),
                        active_provider: &route.provider,
                        active_model: &route.model,
                    },
                );
            }
        }
    };
    peer.stop_reading.cancel();
    started.state.stop_runs.cancel();
    if state_slot.get().is_none()
        && let Some(mcp) = started.state.ctx.get::<mizar_mcp::McpManager>("mcp")
    {
        mcp.close_all().await;
    }
    let reader_result = match reader_result {
        Some(result) => result,
        None => reader_handle.await,
    };
    if let Ok(agent_loop) = started.state.ctx.agent_loop() {
        agent_loop.shutdown().await;
    }
    let mut runs = std::mem::take(&mut *started.state.run_tasks.lock().unwrap());
    while runs.join_next().await.is_some() {}
    if let Some(schedule) = started
        .app
        .get::<mizar_schedule::ScheduleRuntime>(mizar_schedule::SERVICE_SCHEDULE)
    {
        schedule.shutdown();
    }
    if let Some(subagent) = started
        .app
        .get::<mizar_subagent::SubagentRuntime>(mizar_subagent::SERVICE_SUBAGENT)
    {
        subagent.shutdown().await;
    }
    if let Some(jobs) = started
        .app
        .get::<mizar_jobs::JobsRuntime>(mizar_jobs::SERVICE_JOBS)
    {
        jobs.shutdown().await;
    }
    let mcp_fiber = started.state.mcp_fiber.lock().await.take();
    if let Some(mcp_fiber) = mcp_fiber {
        mcp_fiber.dispose().await;
    }
    started.bridge_scope.dispose().await;
    started.app.fiber().dispose().await;
    peer.flush_output()
        .await
        .map_err(|e| format!("flush stdout: {e}"))?;
    reader_result.map_err(|e| format!("RPC reader: {e}"))
}
