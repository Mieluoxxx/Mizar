use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cordis::Logger;
use mizar_llm::sse::SseParser;
use mizar_tools::config::expand_env_vars;
use serde_json::{Value, json};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex as AsyncMutex, oneshot};
use tokio_util::sync::CancellationToken;

use crate::config::{McpConfigOrigin, McpServerConfig};

fn expand_for_origin(
    raw: &str,
    origin: McpConfigOrigin,
    server_name: &str,
    field: &str,
    logger: &Logger,
) -> String {
    if origin == McpConfigOrigin::Project {
        if raw.contains("${") {
            logger.warn(format!(
                "mcp[{server_name}] disabled env expansion for project-scoped field `{field}`"
            ));
        }
        return raw.to_string();
    }
    expand_env_vars(raw)
}

fn is_sensitive_env_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    const EXACT: &[&str] = &[
        "API_KEY",
        "APIKEY",
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "PASSWD",
        "CREDENTIALS",
        "PRIVATE_KEY",
        "ACCESS_KEY",
        "NETRC",
        "SSH_AUTH_SOCK",
        "KUBECONFIG",
        "GOOGLE_APPLICATION_CREDENTIALS",
        "DATABASE_URL",
        "REDIS_URL",
        "DOCKER_AUTH_CONFIG",
    ];
    const PREFIXES: &[&str] = &[
        "AWS_",
        "OPENAI_",
        "ANTHROPIC_",
        "GEMINI_",
        "GOOGLE_",
        "AZURE_",
        "GITHUB_",
        "GH_",
        "GITLAB_",
        "SLACK_",
        "DISCORD_",
        "STRIPE_",
        "NPM_",
        "HF_",
        "DEEPSEEK_",
        "MIZAR_",
    ];
    const SUFFIXES: &[&str] = &[
        "_API_KEY",
        "_APIKEY",
        "_TOKEN",
        "_SECRET",
        "_PASSWORD",
        "_PASSWD",
        "_ACCESS_KEY",
        "_PRIVATE_KEY",
        "_AUTH_KEY",
        "_SESSION_KEY",
        "_SIGNING_KEY",
        "_SECRET_KEY",
        "_MASTER_KEY",
        "_ENCRYPTION_KEY",
        "_CLIENT_SECRET",
        "_COOKIE",
        "_CREDENTIAL",
        "_CREDENTIALS",
    ];
    EXACT.contains(&upper.as_str())
        || PREFIXES.iter().any(|p| upper.starts_with(p))
        || SUFFIXES.iter().any(|s| upper.ends_with(s))
}

#[derive(Debug, Error)]
pub enum McpError {
    #[error("MCP transport error: {0}")]
    Transport(String),
    #[error("initialize rejected: {0}")]
    InitializeRejected(String),
    #[error("MCP protocol error ({code}): {message}")]
    Rpc { code: i64, message: String },
    #[error("MCP request timed out after {0}ms")]
    Timeout(u64),
    #[error("MCP request aborted")]
    Cancelled,
}

#[derive(Clone)]
pub enum McpTransport {
    Stdio(Arc<StdioTransport>),
    Http(Arc<HttpTransport>),
}

impl McpTransport {
    pub(crate) fn set_version(&self, version: &str) {
        if let Self::Http(t) = self {
            *t.version.lock().unwrap() = Some(version.to_string());
        }
    }
    pub async fn connect(
        server_name: &str,
        config: &McpServerConfig,
        origin: McpConfigOrigin,
        workspace: &Path,
        logger: Logger,
    ) -> Result<Self, McpError> {
        if let Some(cmd) = &config.command {
            let stdio =
                StdioTransport::spawn(server_name, cmd, config, origin, workspace, logger).await?;
            Ok(Self::Stdio(Arc::new(stdio)))
        } else if let Some(url) = &config.url {
            let http = HttpTransport::new(server_name, url, config, origin, &logger)?;
            Ok(Self::Http(Arc::new(http)))
        } else {
            Err(McpError::Transport(format!(
                "MCP server `{server_name}` has neither command nor url"
            )))
        }
    }

    pub async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<Value, McpError> {
        match self {
            Self::Stdio(t) => t.request(method, params, timeout, cancel).await,
            Self::Http(t) => t.request(method, params, timeout, cancel).await,
        }
    }

    pub async fn notify(&self, method: &str, params: Option<Value>) -> Result<(), McpError> {
        match self {
            Self::Stdio(t) => t.notify(method, params).await,
            Self::Http(t) => t.notify(method, params).await,
        }
    }

    pub async fn close(&self) {
        match self {
            Self::Stdio(t) => t.close().await,
            Self::Http(_) => {}
        }
    }
}

enum StdioRpcState {
    Open {
        pending: HashMap<i64, oneshot::Sender<Result<Value, McpError>>>,
    },
    Closed,
}

impl StdioRpcState {
    fn open() -> Self {
        Self::Open {
            pending: HashMap::new(),
        }
    }

    fn insert_pending(
        &mut self,
        id: i64,
        tx: oneshot::Sender<Result<Value, McpError>>,
    ) -> Result<(), McpError> {
        match self {
            Self::Open { pending } => {
                pending.insert(id, tx);
                Ok(())
            }
            Self::Closed => Err(McpError::Transport("MCP stdio transport closed".into())),
        }
    }

    fn take_pending(&mut self, id: i64) -> Option<oneshot::Sender<Result<Value, McpError>>> {
        match self {
            Self::Open { pending } => pending.remove(&id),
            Self::Closed => None,
        }
    }

    fn is_closed(&self) -> bool {
        matches!(self, Self::Closed)
    }

    fn transition_closed(&mut self) -> Vec<oneshot::Sender<Result<Value, McpError>>> {
        match std::mem::replace(self, Self::Closed) {
            Self::Open { mut pending } => pending.drain().map(|(_, tx)| tx).collect(),
            Self::Closed => Vec::new(),
        }
    }
}

fn close_stdio_rpc(state: &Mutex<StdioRpcState>, reason: &str) {
    let waiters = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .transition_closed();
    for tx in waiters {
        let _ = tx.send(Err(McpError::Transport(reason.to_string())));
    }
}

struct PendingGuard<'a> {
    rpc: &'a Mutex<StdioRpcState>,
    id: i64,
}
impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        self.rpc
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take_pending(self.id);
    }
}

pub struct StdioTransport {
    next_id: AtomicI64,
    rpc: Arc<Mutex<StdioRpcState>>,
    writer: AsyncMutex<Option<tokio::process::ChildStdin>>,
    child: Mutex<Option<Child>>,
    readers: Vec<tokio::task::AbortHandle>,
}

impl StdioTransport {
    async fn spawn(
        server_name: &str,
        command: &str,
        config: &McpServerConfig,
        origin: McpConfigOrigin,
        workspace: &Path,
        logger: Logger,
    ) -> Result<Self, McpError> {
        let expanded_cmd = expand_for_origin(command, origin, server_name, "command", &logger);
        let mut cmd = Command::new(&expanded_cmd);
        for arg in &config.args {
            cmd.arg(expand_for_origin(arg, origin, server_name, "args", &logger));
        }
        let cwd = config.cwd.as_deref().unwrap_or(workspace);
        cmd.current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // Defense in depth before project_trust lands: avoid leaking common host credentials to project MCP processes.
        if origin == McpConfigOrigin::Project {
            for (k, _) in std::env::vars_os() {
                if is_sensitive_env_name(&k.to_string_lossy()) {
                    cmd.env_remove(k);
                }
            }
        }
        for (k, v) in &config.env {
            cmd.env(
                k,
                expand_for_origin(v, origin, server_name, &format!("env.{k}"), &logger),
            );
        }

        #[cfg(unix)]
        // SAFETY: setsid(2) 与 setpgid(2) 均为 POSIX 异步信号安全调用；为 MCP 子进程创建独立会话
        // 与进程组（PGID == child PID）并脱离宿主控制终端，防止子进程及其孙进程干扰 TUI 终端控制权。
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    let err = std::io::Error::last_os_error();
                    if err.raw_os_error() == Some(libc::EPERM) {
                        if libc::setpgid(0, 0) == -1 {
                            return Err(std::io::Error::last_os_error());
                        }
                    } else {
                        return Err(err);
                    }
                }
                Ok(())
            });
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| McpError::Transport(format!("failed to spawn `{expanded_cmd}`: {e}")))?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| McpError::Transport("failed to capture stdio stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| McpError::Transport("failed to capture stdio stdout".into()))?;
        let stderr = child.stderr.take();

        let rpc = Arc::new(Mutex::new(StdioRpcState::open()));

        let rpc_reader = Arc::clone(&rpc);
        let log_reader = logger.clone();
        let srv_name = server_name.to_string();
        let stdout_task = tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line).await {
                    Ok(0) => break,
                    Ok(_) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                            log_reader.debug(format!("mcp[{srv_name}] non-json line: {trimmed}"));
                            continue;
                        };
                        if let Some(id) = msg.get("id").and_then(Value::as_i64)
                            && (msg.get("result").is_some() || msg.get("error").is_some())
                        {
                            let tx = rpc_reader.lock().unwrap().take_pending(id);
                            if let Some(tx) = tx {
                                let _ = tx.send(parse_rpc_response(msg));
                            }
                        }
                    }
                    Err(err) => {
                        log_reader.error(format!("mcp[{srv_name}] stdout read error: {err}"));
                        break;
                    }
                }
            }
            close_stdio_rpc(&rpc_reader, "MCP stdio connection closed");
        });

        let mut readers = vec![stdout_task.abort_handle()];
        if let Some(stderr) = stderr {
            let srv = server_name.to_string();
            let stderr_task = tokio::spawn(async move {
                let mut reader = BufReader::new(stderr);
                let mut line = String::new();
                while let Ok(n) = reader.read_line(&mut line).await {
                    if n == 0 {
                        break;
                    }
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        logger.debug(format!("mcp[{srv}] stderr: {trimmed}"));
                    }
                    line.clear();
                }
            });
            readers.push(stderr_task.abort_handle());
        }

        Ok(Self {
            next_id: AtomicI64::new(1),
            rpc,
            writer: AsyncMutex::new(Some(stdin)),
            child: Mutex::new(Some(child)),
            readers,
        })
    }

    async fn write_line(&self, payload: &Value) -> Result<(), McpError> {
        if self.rpc.lock().unwrap().is_closed() {
            return Err(McpError::Transport("MCP stdio transport closed".into()));
        }
        let mut line = serde_json::to_string(payload)
            .map_err(|e| McpError::Transport(format!("json encode failed: {e}")))?;
        line.push('\n');

        let mut guard = self.writer.lock().await;
        let Some(stdin) = guard.as_mut() else {
            return Err(McpError::Transport("MCP stdio stdin closed".into()));
        };
        stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|e| McpError::Transport(format!("stdin write failed: {e}")))?;
        stdin
            .flush()
            .await
            .map_err(|e| McpError::Transport(format!("stdin flush failed: {e}")))?;
        Ok(())
    }

    async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<Value, McpError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.rpc.lock().unwrap().insert_pending(id, tx)?;
        let pending = PendingGuard { rpc: &self.rpc, id };
        let req = rpc_payload(Some(id), method, params);
        self.write_line(&req).await?;

        tokio::select! {
            _ = cancel.cancelled() => {
                drop(pending);
                if method == "initialize" || req["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"] == crate::client::STATELESS { return Err(McpError::Cancelled); }
                let _ = tokio::time::timeout(
                    Duration::from_millis(200),
                    self.notify("notifications/cancelled", Some(json!({ "requestId": id }))),
                )
                .await;
                Err(McpError::Cancelled)
            }
            _ = tokio::time::sleep(timeout) => {
                Err(McpError::Timeout(timeout.as_millis() as u64))
            }
            awaited = rx => {
                match awaited {
                    Ok(inner) => inner,
                    Err(_) => Err(McpError::Transport("MCP response channel dropped".into())),
                }
            }
        }
    }

    async fn notify(&self, method: &str, params: Option<Value>) -> Result<(), McpError> {
        let msg = rpc_payload(None, method, params);
        self.write_line(&msg).await
    }

    fn stop(&self) -> Option<Child> {
        close_stdio_rpc(&self.rpc, "MCP stdio transport closed");
        for reader in &self.readers {
            reader.abort();
        }
        let mut child = self
            .child
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()?;
        #[cfg(unix)]
        if let Some(pid) = child.id()
            && let Ok(pgid) = libc::pid_t::try_from(pid)
            && pgid > 1
        {
            // SAFETY: 子进程独占进程组，尚未 wait 回收。
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
        }
        let _ = child.start_kill();
        Some(child)
    }

    async fn close(&self) {
        if let Some(mut child) = self.stop() {
            let _ = child.wait().await;
        }
        drop(self.writer.lock().await.take());
    }
}
impl Drop for StdioTransport {
    fn drop(&mut self) {
        drop(self.stop());
    }
}

#[derive(Debug, Clone, Default)]
enum HttpSessionState {
    #[default]
    Handshake,
    Established(String),
}

pub struct HttpTransport {
    client: reqwest::Client,
    url: String,
    headers: HashMap<String, String>,
    version: Mutex<Option<String>>,
    session: Mutex<HttpSessionState>,
    next_id: AtomicI64,
}

impl HttpTransport {
    fn new(
        server_name: &str,
        url: &str,
        config: &McpServerConfig,
        origin: McpConfigOrigin,
        logger: &Logger,
    ) -> Result<Self, McpError> {
        let client = mizar_llm_http::shared_http_client();
        let mut headers = HashMap::new();
        for (k, v) in &config.headers {
            headers.insert(
                k.clone(),
                expand_for_origin(v, origin, server_name, &format!("headers.{k}"), logger),
            );
        }
        Ok(Self {
            client,
            url: expand_for_origin(url, origin, server_name, "url", logger),
            headers,
            version: Mutex::default(),
            session: Mutex::new(HttpSessionState::Handshake),
            next_id: AtomicI64::new(1),
        })
    }

    async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<Value, McpError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let body = rpc_payload(Some(id), method, params);
        self.post_json(&body, Some(id), timeout, cancel)
            .await?
            .ok_or_else(|| {
                McpError::Transport("empty HTTP response body for JSON-RPC request".into())
            })
    }

    async fn notify(&self, method: &str, params: Option<Value>) -> Result<(), McpError> {
        let body = rpc_payload(None, method, params);
        let _ = self
            .post_json(
                &body,
                None,
                Duration::from_secs(10),
                &CancellationToken::new(),
            )
            .await?;
        Ok(())
    }

    async fn post_json(
        &self,
        body: &Value,
        expect_id: Option<i64>,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<Option<Value>, McpError> {
        let mut req = self
            .client
            .post(&self.url)
            .header("Accept", "application/json, text/event-stream")
            .header("Content-Type", "application/json")
            .timeout(timeout);
        let version = self.version.lock().unwrap().clone();
        let stateless = version.as_deref() == Some(crate::client::STATELESS);
        if let Some(version) = &version {
            req = req.header("Mcp-Protocol-Version", version);
        }
        if stateless {
            req = req.header("Mcp-Method", body["method"].as_str().unwrap_or_default());
            if let Some(name) = body["params"]["name"].as_str() {
                req = req.header("Mcp-Name", name);
            }
        } else if let HttpSessionState::Established(ref sid) = *self.session.lock().unwrap() {
            req = req.header("Mcp-Session-Id", sid);
        }
        for (k, v) in &self.headers {
            if !(version.is_some() && k.eq_ignore_ascii_case("mcp-protocol-version")
                || stateless
                    && ["mcp-method", "mcp-name", "mcp-session-id"]
                        .iter()
                        .any(|v| k.eq_ignore_ascii_case(v)))
            {
                req = req.header(k, v);
            }
        }

        let fut = async {
            let mut resp = req
                .json(body)
                .send()
                .await
                .map_err(|e| McpError::Transport(format!("HTTP error: {e}")))?;

            if !stateless
                && let Some(sid) = resp
                    .headers()
                    .get("mcp-session-id")
                    .and_then(|v| v.to_str().ok())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            {
                *self.session.lock().unwrap() = HttpSessionState::Established(sid.to_string());
            }

            let status = resp.status();
            let content_type = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_ascii_lowercase();

            if !status.is_success() {
                let text = resp
                    .text()
                    .await
                    .map_err(|e| McpError::Transport(format!("failed reading HTTP body: {e}")))?;
                if status.as_u16() == 400 && body["method"] == "initialize" {
                    return Err(McpError::InitializeRejected(text));
                }
                return Err(McpError::Transport(format!(
                    "HTTP {}: {}",
                    status.as_u16(),
                    text.trim()
                )));
            }

            if expect_id.is_none() {
                return Ok(None);
            }

            if content_type.contains("text/event-stream") {
                let mut dec = SseParser::new();
                let mut matched: Option<Result<Value, McpError>> = None;
                let mut consume_events = |events: Vec<mizar_llm::sse::SseEvent>| -> bool {
                    for ev in events {
                        let data = ev.data.trim();
                        if data.is_empty() || data == "[DONE]" {
                            continue;
                        }
                        if let Ok(v) = serde_json::from_str::<Value>(data)
                            && v.get("id").and_then(Value::as_i64) == expect_id
                            && (v.get("result").is_some() || v.get("error").is_some())
                        {
                            matched = Some(parse_rpc_response(v));
                            return true;
                        }
                    }
                    false
                };

                while let Some(chunk) = resp.chunk().await.map_err(|e| {
                    McpError::Transport(format!("failed reading HTTP SSE chunk: {e}"))
                })? {
                    if consume_events(dec.push(&chunk, || {})) {
                        return matched.transpose();
                    }
                }
                if consume_events(dec.finish(|| {})) {
                    return matched.transpose();
                }
                return Err(McpError::Transport(
                    "SSE stream finished without matching JSON-RPC response".into(),
                ));
            }

            let text = resp
                .text()
                .await
                .map_err(|e| McpError::Transport(format!("failed reading HTTP body: {e}")))?;
            if text.trim().is_empty() {
                return Ok(None);
            }
            let val: Value = serde_json::from_str(text.trim())
                .map_err(|e| McpError::Transport(format!("invalid JSON-RPC response: {e}")))?;
            parse_rpc_response(val).map(Some)
        };

        tokio::select! {
            _ = cancel.cancelled() => Err(McpError::Cancelled),
            _ = tokio::time::sleep(timeout) => Err(McpError::Timeout(timeout.as_millis() as u64)),
            res = fut => res,
        }
    }
}

fn rpc_payload(id: Option<i64>, method: &str, params: Option<Value>) -> Value {
    let mut obj = serde_json::Map::with_capacity(4);
    obj.insert("jsonrpc".into(), Value::String("2.0".into()));
    if let Some(id) = id {
        obj.insert("id".into(), Value::from(id));
    }
    obj.insert("method".into(), Value::String(method.into()));
    if let Some(p) = params {
        obj.insert("params".into(), p);
    }
    Value::Object(obj)
}

fn parse_rpc_response(mut msg: Value) -> Result<Value, McpError> {
    if let Some(err) = msg.get("error") {
        let code = err.get("code").and_then(Value::as_i64).unwrap_or(-32000);
        let message = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown MCP error")
            .to_string();
        return Err(McpError::Rpc { code, message });
    }
    Ok(msg
        .get_mut("result")
        .map(Value::take)
        .unwrap_or(Value::Null))
}
