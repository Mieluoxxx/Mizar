use std::path::PathBuf;
use std::sync::Arc;

use cordis::{Context, Fiber, Service};
use mizar_agent_spine::{
    AgentSpinePlugin,
    host::{HostOptions, HostProfile, assemble_host},
};
use mizar_llm_router::LlmRouter;
use mizar_llm_types::{ReasoningEffort, env_secret_values, sanitize_diagnostic_text};
use mizar_tools_coding::CodingToolsPreset;

use crate::config_options::AcpApprovalMode;

#[derive(Debug, Clone)]
pub struct AcpCliConfig {
    pub workspace: PathBuf,
    pub sessions_dir: Option<PathBuf>,
    pub isolated: bool,
    pub mock: bool,
    pub preset: Option<CodingToolsPreset>,
    pub approval_mode: Option<AcpApprovalMode>,
}

pub struct StartedAcpRuntime {
    pub app: Context,
    pub connection_scope: Fiber,
    pub default_provider: String,
    pub default_model: String,
    pub default_reasoning_effort: ReasoningEffort,
    pub default_approval_mode: AcpApprovalMode,
}

pub async fn start_runtime(cfg: AcpCliConfig) -> Result<StartedAcpRuntime, String> {
    let app = Context::new();
    app.logger().set_handler(|rec| {
        let secrets = env_secret_values();
        let clean = sanitize_diagnostic_text(&rec.message, &secrets);
        eprintln!("[{}] {} {}", rec.tag, rec.name, clean);
    });

    let workspace = cfg
        .workspace
        .canonicalize()
        .unwrap_or_else(|_| cfg.workspace.clone());

    let host = assemble_host(
        &workspace,
        HostProfile::Acp,
        &HostOptions {
            isolated: cfg.isolated,
            mock: cfg.mock,
            preset: cfg.preset,
            approve: cfg.approval_mode.map(|m| m == AcpApprovalMode::Ask),
            ..Default::default()
        },
    )
    .map_err(|errors| {
        errors
            .into_iter()
            .map(|e| e.message)
            .collect::<Vec<_>>()
            .join("; ")
    })?;
    for diag in host.diagnostics {
        eprintln!("[{}] {}", diag.source, diag.message);
    }

    let resolved = host.resolved;
    let default_provider = resolved.active_provider.clone();
    let default_model = resolved.active_model.clone().unwrap_or_default();
    let default_reasoning_effort = host
        .spine
        .agent
        .reasoning_effort
        .unwrap_or(ReasoningEffort::Medium);
    let default_approval_mode = cfg.approval_mode.unwrap_or(if host.ask {
        AcpApprovalMode::Ask
    } else if cfg.preset == Some(CodingToolsPreset::ReadOnly) {
        AcpApprovalMode::ReadOnly
    } else {
        AcpApprovalMode::Auto
    });

    let mut spine_cfg = host.spine;
    if let Some(jobs) = spine_cfg.jobs.as_mut()
        && jobs.notify == mizar_jobs::JobNotificationMode::Wakeup
    {
        jobs.notify = mizar_jobs::JobNotificationMode::Quiet;
    }
    if cfg.isolated {
        spine_cfg.sessions_dir = None;
    } else if let Some(dir) = cfg.sessions_dir {
        spine_cfg.sessions_dir = Some(dir);
    }

    app.try_plugin(AgentSpinePlugin, spine_cfg)
        .map_err(|e| format!("failed to mount AgentSpinePlugin: {e}"))?;
    app.try_plugin(LlmRouter::plugin(), resolved.router)
        .map_err(|e| format!("failed to mount LlmRouter: {e}"))?;

    let connection_scope = app
        .try_scope("acp-connection")
        .map_err(|e| format!("failed to create acp-connection scope: {e}"))?;

    app.wait_services_ready(&["llm", "sessions", "tools", "systemPrompt", "agentLoop"])
        .await
        .map_err(|e| format!("core services failed to become ready: {e}"))?;

    app.wait_all_settled().await;
    let _ = Arc::clone(
        &app.service::<mizar_agent_loop::AgentLoop>("agentLoop")
            .map_err(|e| format!("agentLoop unavailable: {e}"))?,
    );

    Ok(StartedAcpRuntime {
        app,
        connection_scope,
        default_provider,
        default_model,
        default_reasoning_effort,
        default_approval_mode,
    })
}
