use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

use cordis::Logger;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::config::{McpConfigOrigin, McpProtocol, McpServerConfig};
use crate::transport::{McpError, McpTransport};

pub(crate) const STATELESS: &str = "2026-07-28";

fn stateless_params(params: Option<Value>) -> Value {
    let mut params = params.unwrap_or_else(|| json!({}));
    let meta = &mut params["_meta"];
    meta["io.modelcontextprotocol/protocolVersion"] = json!(STATELESS);
    meta["io.modelcontextprotocol/clientInfo"] =
        json!({"name":"mizar","version":env!("CARGO_PKG_VERSION")});
    meta["io.modelcontextprotocol/clientCapabilities"] = json!({});
    params
}

const DEFAULT_TIMEOUT_MS: u64 = 30_000;
const MAX_LIST_PAGES: usize = 200;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpRemoteTool {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub input_schema: Option<Value>,
    #[serde(default)]
    pub output_schema: Option<Value>,
    #[serde(default)]
    pub annotations: Option<McpRemoteAnnotations>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct McpRemoteAnnotations {
    #[serde(default)]
    pub read_only_hint: Option<bool>,
    #[serde(default)]
    pub destructive_hint: Option<bool>,
    #[serde(default)]
    pub idempotent_hint: Option<bool>,
    #[serde(default)]
    pub open_world_hint: Option<bool>,
}

#[derive(Clone)]
pub struct McpClient {
    pub server_name: String,
    pub instructions: Option<String>,
    pub has_tools: bool,
    pub has_resources: bool,
    timeout: Duration,
    transport: McpTransport,
    lifetime: CancellationToken,
    stateless: bool,
}

impl McpClient {
    pub async fn connect(
        server_name: &str,
        config: &McpServerConfig,
        origin: McpConfigOrigin,
        workspace: &Path,
        logger: Logger,
        cancel: &CancellationToken,
    ) -> Result<Self, McpError> {
        if cancel.is_cancelled() {
            return Err(McpError::Cancelled);
        }
        let timeout = Duration::from_millis(config.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS));
        let transport =
            McpTransport::connect(server_name, config, origin, workspace, logger).await?;

        let negotiated = async {
            if config.protocol == McpProtocol::Auto {
                match transport
                    .request(
                        "initialize",
                        Some(json!({
                            "protocolVersion":"2025-03-26", "capabilities":{},
                            "clientInfo":{"name":"mizar", "version":env!("CARGO_PKG_VERSION")}
                        })),
                        timeout,
                        cancel,
                    )
                    .await
                {
                    Ok(init) if init["protocolVersion"] != STATELESS => {
                        if let Some(version) = init["protocolVersion"].as_str() {
                            transport.set_version(version);
                        }
                        transport.notify("notifications/initialized", None).await?;
                        return Ok((init, false));
                    }
                    Ok(_) | Err(McpError::Rpc { .. } | McpError::InitializeRejected(_)) => (),
                    Err(e) => return Err(e),
                }
            }
            transport.set_version(STATELESS);
            let info = transport
                .request(
                    "server/discover",
                    Some(stateless_params(None)),
                    timeout,
                    cancel,
                )
                .await?;
            if !info["supportedVersions"]
                .as_array()
                .is_some_and(|vs| vs.iter().any(|v| v == STATELESS))
            {
                return Err(McpError::Transport(format!(
                    "server/discover does not support {STATELESS}"
                )));
            }
            Ok((info, true))
        };
        let (init, stateless) = match tokio::select! {
            _ = cancel.cancelled() => Err(McpError::Cancelled),
            result = negotiated => result,
        } {
            Ok(pair) => pair,
            Err(err) => {
                transport.close().await;
                return Err(err);
            }
        };

        let instructions = init
            .get("instructions")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let caps = init.get("capabilities");
        let has_tools = caps.and_then(|c| c.get("tools")).is_some();
        let has_resources = caps.and_then(|c| c.get("resources")).is_some();

        Ok(Self {
            server_name: server_name.to_string(),
            instructions,
            has_tools,
            has_resources,
            timeout,
            transport,
            lifetime: cancel.child_token(),
            stateless,
        })
    }

    async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        cancel: &CancellationToken,
    ) -> Result<Value, McpError> {
        let params = if self.stateless {
            Some(stateless_params(params))
        } else {
            params
        };
        // Tool definitions and resource lists can retain a client after removal.
        // Check its lifetime before polling the transport, including on HTTP.
        let result = tokio::select! {
            biased;
            _ = self.lifetime.cancelled() => return Err(McpError::Cancelled),
            result = self.transport.request(method, params, self.timeout, cancel) => result?,
        };
        if self.stateless
            && let Some(kind) = result["resultType"].as_str()
            && kind != "complete"
        {
            return Err(McpError::Transport(format!(
                "unsupported {method} resultType: {kind}"
            )));
        }
        Ok(result)
    }

    pub async fn list_all_tools(
        &self,
        cancel: &CancellationToken,
    ) -> Result<Vec<McpRemoteTool>, McpError> {
        if self.stateless && !self.has_tools {
            return Ok(Vec::new());
        }
        let mut all = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen = HashSet::new();
        for _ in 0..MAX_LIST_PAGES {
            let params = cursor.as_ref().map(|c| json!({ "cursor": c }));
            let mut res = self.request("tools/list", params, cancel).await?;
            if let Some(arr) = res.get_mut("tools").and_then(Value::as_array_mut) {
                for item in arr.drain(..) {
                    if let Ok(tool) = serde_json::from_value::<McpRemoteTool>(item) {
                        all.push(tool);
                    }
                }
            }
            match res.get("nextCursor").and_then(Value::as_str) {
                Some(next) if !next.is_empty() => {
                    if !seen.insert(next.to_string()) {
                        return Err(McpError::Transport(format!(
                            "tools/list repeated cursor: {next}"
                        )));
                    }
                    cursor = Some(next.to_string());
                }
                _ => break,
            }
        }
        Ok(all)
    }

    pub async fn call_tool(
        &self,
        name: &str,
        arguments: Value,
        cancel: &CancellationToken,
    ) -> Result<Value, McpError> {
        self.request(
            "tools/call",
            Some(json!({
                "name": name,
                "arguments": arguments,
            })),
            cancel,
        )
        .await
    }

    pub async fn list_resources_page(
        &self,
        cursor: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<Value, McpError> {
        let params = cursor.map(|c| json!({ "cursor": c }));
        self.request("resources/list", params, cancel).await
    }

    pub async fn list_resource_templates_page(
        &self,
        cursor: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<Value, McpError> {
        let params = cursor.map(|c| json!({ "cursor": c }));
        self.request("resources/templates/list", params, cancel)
            .await
    }

    pub async fn read_resource(
        &self,
        uri: &str,
        cancel: &CancellationToken,
    ) -> Result<Value, McpError> {
        self.request("resources/read", Some(json!({ "uri": uri })), cancel)
            .await
    }

    pub(crate) fn cancel_requests(&self) {
        self.lifetime.cancel();
    }

    pub async fn close(&self) {
        self.cancel_requests();
        self.transport.close().await;
    }
}
