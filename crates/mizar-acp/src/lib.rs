//! Mizar ACP v2（Agent Client Protocol v2）无头 stdio JSON-RPC 2.0 适配宿主。
//!
//! 零终端 UI 依赖（不引入 `ratatui` / `termina` / `mizar-tui-ui`），
//! 基于官方 `agent-client-protocol` Rust SDK（v2）与 Cordis 微内核装配。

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
