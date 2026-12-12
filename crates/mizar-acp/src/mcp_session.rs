//! ACP v2 会话级 MCP Server 校验与独立 Cordis Fiber 生命周期挂载。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use agent_client_protocol::v2::schema;
use agent_client_protocol::{Error, Result};
use cordis::{Context, Fiber, Service};
use mizar_mcp::{McpManager, McpPluginConfig, McpServerConfig};

/// 严格校验 ACP v2 `mcpServers` 列表并转换为 Mizar `McpServerConfig` 映射：
/// - 拒绝重复 server name（`-32602`）
/// - 拒绝相对路径 stdio `command`（`-32602`）
/// - 拒绝未广告或未知传输类型（如已废弃的 SSE，`-32602`）
pub fn parse_and_validate_mcp_servers(
    servers: &[schema::McpServer],
    session_cwd: &Path,
) -> Result<HashMap<String, McpServerConfig>> {
    let mut seen = HashSet::with_capacity(servers.len());
    let mut converted = HashMap::with_capacity(servers.len());

    for server in servers {
        match server {
            schema::McpServer::Stdio(stdio) => {
                if stdio.name.trim().is_empty() {
                    return Err(Error::invalid_params().data("MCP server name must not be empty"));
                }
                if !seen.insert(stdio.name.clone()) {
                    return Err(Error::invalid_params()
                        .data(format!("duplicate MCP server name `{}`", stdio.name)));
                }
                if !stdio.command.0.is_absolute() {
                    return Err(Error::invalid_params().data(format!(
                        "stdio MCP server `{}` command must be an absolute path",
                        stdio.name
                    )));
                }
                let mut env = HashMap::new();
                for var in &stdio.env {
                    env.insert(var.name.clone(), var.value.clone());
                }
                converted.insert(
                    stdio.name.clone(),
                    McpServerConfig {
                        command: Some(stdio.command.0.display().to_string()),
                        args: stdio.args.clone(),
                        env,
                        cwd: Some(session_cwd.to_path_buf()),
                        enabled: true,
                        ..McpServerConfig::default()
                    },
                );
            }
            schema::McpServer::Http(http) => {
                if http.name.trim().is_empty() {
                    return Err(Error::invalid_params().data("MCP server name must not be empty"));
                }
                if !seen.insert(http.name.clone()) {
                    return Err(Error::invalid_params()
                        .data(format!("duplicate MCP server name `{}`", http.name)));
                }
                let mut headers = HashMap::new();
                for header in &http.headers {
                    headers.insert(header.name.clone(), header.value.clone());
                }
                converted.insert(
                    http.name.clone(),
                    McpServerConfig {
                        url: Some(http.url.clone()),
                        headers,
                        enabled: true,
                        ..McpServerConfig::default()
                    },
                );
            }
            schema::McpServer::Other(_) => {
                return Err(Error::invalid_params().data("unsupported MCP server transport type"));
            }
            _ => {
                return Err(Error::invalid_params().data("unsupported MCP server transport type"));
            }
        }
    }

    Ok(converted)
}

/// 在独立隔离域 `isolate("mcp")` 下的子 Fiber 中挂载会话专属 MCP Server，
/// 避免与全局 `"mcp"` 服务名冲突，卸载 Fiber 时自动关闭子进程与注销工具。
pub async fn mount_session_mcp_fiber(
    parent_ctx: &Context,
    session_id: &str,
    workspace: PathBuf,
    servers: HashMap<String, McpServerConfig>,
) -> Result<Option<Fiber>> {
    if servers.is_empty() {
        return Ok(None);
    }
    let isolated = parent_ctx.isolate("mcp", format!("acp-mcp-{session_id}"));
    let scope_name = format!("acp-mcp-{session_id}");
    let cfg = McpPluginConfig {
        workspace,
        global_config_dir: None,
        skip_global_config: true,
        load_config_files: false,
        only_servers: None,
        servers,
        auto_enable_codemode: true,
        background_connect: true,
    };
    let fiber = isolated.try_scope(&scope_name).map_err(|e| {
        Error::internal_error().data(format!("failed to create session MCP scope: {e}"))
    })?;
    if let Err(err) = fiber.ctx().try_plugin(McpManager::plugin(), cfg) {
        fiber.dispose().await;
        return Err(Error::internal_error().data(format!("failed to mount session MCP: {err}")));
    }
    let _ = fiber.wait_settled().await;
    Ok(Some(fiber))
}
