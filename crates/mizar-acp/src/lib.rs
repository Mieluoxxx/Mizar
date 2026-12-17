mod agent;
mod approval;
mod commands;
mod config_options;
mod foreground;
mod git_patch;
mod mcp_session;
mod projector;
mod prompt;
mod replay;
mod runtime;
mod terminal;

pub use agent::run_acp;
pub use config_options::AcpApprovalMode;
pub use runtime::AcpCliConfig;

pub const ACP_PROTOCOL_VERSION: u16 = 2;

pub fn acp_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
