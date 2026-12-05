use std::collections::HashMap;
use std::future::{Future, poll_fn};
use std::io::{self, BufRead};
use std::pin::pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use mizar_llm_types::{ErrorDiagnostic, env_secret_values};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::AsyncWriteExt;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Serialize)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl RpcError {
    pub fn from_diagnostic(code: i64, diag: ErrorDiagnostic) -> Self {
        let diag = diag.sanitized(&env_secret_values());
        let message = diag.message.clone();
        let data = serde_json::to_value(&diag).ok();
        Self {
            code,
            message,
            data,
        }
    }

    pub fn invalid_params(message: impl Into<String>) -> Self {
        let diag = ErrorDiagnostic::new("rpc.invalid_params", message)
            .with_hint("Verify request parameter names and types against the bridge protocol.");
        Self::from_diagnostic(-32602, diag)
    }

    pub fn method_not_found(method: &str) -> Self {
        let diag = ErrorDiagnostic::new(
            "rpc.method_not_found",
            format!("method not found: {method}"),
        )
        .with_ctx("method", method);
        Self::from_diagnostic(-32601, diag)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        let diag = ErrorDiagnostic::new("rpc.internal", message);
        Self::from_diagnostic(-32603, diag)
    }

    pub fn app(code: i64, message: impl Into<String>) -> Self {
        let err_code = match code {
            -32001 => "rpc.timeout",
            -32004 => "rpc.not_found",
            -32005 => "rpc.tool_error",
            -32006 => "rpc.busy",
            _ => "rpc.app_error",
        };
        let diag = ErrorDiagnostic::new(err_code, message)
            .with_retryable(matches!(code, -32001 | -32006))
            .with_ctx("rpcCode", code.to_string());
        Self::from_diagnostic(code, diag)
    }

    pub fn trace_id(&self) -> Option<&str> {
        self.data
            .as_ref()
            .and_then(|v| v.get("traceId"))
            .and_then(Value::as_str)
    }

    pub fn diagnostic_code(&self) -> Option<&str> {
        self.data
            .as_ref()
            .and_then(|v| v.get("code"))
            .and_then(Value::as_str)
    }

    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).expect("RPC error contains only JSON values")
    }
}

#[derive(Debug, Deserialize)]
struct IncomingEnvelope {
    #[serde(default)]
    id: Option<Value>,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    params: Option<Value>,
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    error: Option<IncomingError>,
}

#[derive(Debug, Deserialize, Serialize)]
struct IncomingError {
    code: i64,
    message: String,
    #[serde(default)]
    data: Option<Value>,
}

const BATCH_BYTES: usize = 64 * 1024;
const OUTPUT_HIGH_WATER: usize = 1024 * 1024;
const INPUT_CAPACITY: usize = 32;

// Infer each field's type so event callbacks can serialize borrowed payloads directly.
macro_rules! rpc_params {
    ($($field:ident: $value:expr),+ $(,)?) => {{
        #[allow(non_camel_case_types, reason = "field names also name their inferred types")]
        mod wire {
            #[derive(serde::Serialize)]
            #[serde(rename_all = "camelCase")]
            pub(super) struct Params<$($field),+> { $(pub(super) $field: $field),+ }
        }
        wire::Params { $($field: $value),+ }
    }};
}
pub(crate) use rpc_params;

#[derive(Serialize)]
struct RequestFrame<'a, P> {
    jsonrpc: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<&'a str>,
    method: &'a str,
    params: P,
}

#[derive(Serialize)]
#[serde(rename_all = "lowercase")]
enum Reply<'a> {
    Result(&'a Value),
    Error(&'a RpcError),
}

#[derive(Serialize)]
struct ResponseFrame<'a> {
    jsonrpc: &'static str,
    id: &'a Value,
    #[serde(flatten)]
    reply: Reply<'a>,
}

fn encode(frame: impl Serialize) -> serde_json::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    serde_json::to_writer(&mut bytes, &frame)?;
    bytes.push(b'\n');
    Ok(bytes)
}

enum WriterCmd {
    Frame { bytes: Vec<u8>, immediate: bool },
    Flush(oneshot::Sender<()>),
}

#[derive(Default)]
struct OutputPressure {
    bytes: AtomicUsize,
    drained: Notify,
}

impl OutputPressure {
    fn sent(&self, bytes: usize) {
        let before = self.bytes.fetch_sub(bytes, Ordering::AcqRel);
        if before >= OUTPUT_HIGH_WATER && before - bytes < OUTPUT_HIGH_WATER {
            self.drained.notify_waiters();
        }
    }
}

async fn write_frames(
    mut rx: mpsc::UnboundedReceiver<WriterCmd>,
    pressure: &OutputPressure,
) -> io::Result<()> {
    let mut stdout = tokio::io::stdout();
    let mut next = None;
    loop {
        let cmd = match next.take() {
            Some(cmd) => cmd,
            None => match rx.recv().await {
                Some(cmd) => cmd,
                None => return Ok(()),
            },
        };
        let (mut bytes, immediate) = match cmd {
            WriterCmd::Frame { bytes, immediate } => (bytes, immediate),
            WriterCmd::Flush(done) => {
                stdout.flush().await?;
                let _ = done.send(());
                continue;
            }
        };
        if !immediate {
            while bytes.len() < BATCH_BYTES {
                match rx.try_recv() {
                    Ok(WriterCmd::Frame {
                        bytes: following,
                        immediate: false,
                    }) if following.len() <= BATCH_BYTES - bytes.len() => {
                        bytes.extend_from_slice(&following)
                    }
                    Ok(cmd) => {
                        next = Some(cmd);
                        break;
                    }
                    Err(_) => break,
                }
            }
        }
        stdout.write_all(&bytes).await?;
        stdout.flush().await?;
        pressure.sent(bytes.len());
    }
}

type PendingMap = Arc<Mutex<HashMap<String, oneshot::Sender<Result<Value, RpcError>>>>>;

#[derive(Clone)]
pub struct RpcPeer {
    writer_tx: mpsc::UnboundedSender<WriterCmd>,
    pressure: Arc<OutputPressure>,
    pending: PendingMap,
    next_id: Arc<AtomicU64>,
    pub(crate) shutdown: Arc<Notify>,
    pub(crate) stop_reading: CancellationToken,
}

impl RpcPeer {
    pub fn spawn_stdio<H, Fut>(handler: H) -> (Self, tokio::task::JoinHandle<()>)
    where
        H: Fn(String, Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Value, RpcError>> + Send + 'static,
    {
        let (writer_tx, writer_rx) = mpsc::unbounded_channel();
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let pressure = Arc::new(OutputPressure::default());
        let writer_pressure = Arc::clone(&pressure);
        tokio::spawn(async move {
            if let Err(err) = write_frames(writer_rx, &writer_pressure).await {
                eprintln!("[E] mizar-bridge: stdout: {err}");
            }
            writer_pressure.drained.notify_waiters();
        });

        let peer = Self {
            writer_tx,
            pressure,
            pending: Arc::clone(&pending),
            next_id: Arc::new(AtomicU64::new(1)),
            shutdown: Arc::default(),
            stop_reading: CancellationToken::new(),
        };

        let (line_tx, mut line_rx) = mpsc::channel(INPUT_CAPACITY);
        // Use a dedicated OS thread instead of tokio::io::stdin() so Runtime::drop
        // does not block forever waiting on a tokio blocking-pool read when the
        // parent process leaves stdin open across runtime.shutdown or SIGTERM.
        if let Err(err) = std::thread::Builder::new()
            .name("mizar-bridge-stdin".to_string())
            .spawn(move || {
                let stdin = std::io::stdin();
                let mut reader = stdin.lock();
                let mut buf = Vec::new();
                loop {
                    buf.clear();
                    match reader.read_until(b'\n', &mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            let line = String::from_utf8_lossy(&buf);
                            let line = line.trim();
                            if line.is_empty() {
                                continue;
                            }
                            let message = serde_json::from_str::<IncomingEnvelope>(line);
                            if line_tx.blocking_send(message).is_err() {
                                break;
                            }
                        }
                    }
                }
            })
        {
            eprintln!("[E] mizar-bridge: failed to spawn stdin reader thread: {err}");
        }

        let read_peer = peer.clone();
        let handler = Arc::new(handler);
        let reader_handle = tokio::spawn(async move {
            let mut handlers = tokio::task::JoinSet::new();
            loop {
                let message = tokio::select! {
                    biased;
                    _ = read_peer.stop_reading.cancelled(), if !line_rx.is_closed() => {
                        line_rx.close();
                        continue;
                    }
                    message = line_rx.recv() => match message { Some(m) => m, None => break },
                };
                while handlers.try_join_next().is_some() {}
                let msg = match message {
                    Ok(v) => v,
                    Err(err) => {
                        let diag = ErrorDiagnostic::new(
                            "rpc.parse_error",
                            format!("parse error: {err}"),
                        )
                        .with_hint(
                            "Send one valid JSON-RPC 2.0 object per newline-delimited frame.",
                        )
                        .sanitized(&env_secret_values());
                        eprintln!("[W] bridge.rpc {}", diag.format_for_log());
                        read_peer.send_error(Value::Null, RpcError::from_diagnostic(-32700, diag));
                        continue;
                    }
                };

                if let Some(method) = msg.method {
                    let params = msg.params.unwrap_or(Value::Null);
                    let peer = read_peer.clone();
                    let handler = Arc::clone(&handler);
                    handlers.spawn(async move {
                        let shutdown = method == "runtime.shutdown";
                        let result = handler(method, params).await;
                        let stop = shutdown && result.is_ok();
                        if let Some(id) = msg.id {
                            match result {
                                Ok(result) => peer.send_result(id, result),
                                Err(err) => peer.send_error(id, err),
                            }
                        }
                        if stop {
                            peer.shutdown.notify_one();
                        }
                    });
                    continue;
                }

                // Incoming response to a reverse request sent by the bridge.
                if let Some(id_val) = msg.id {
                    let key = id_key(&id_val);
                    let tx = read_peer.pending.lock().unwrap().remove(&key);
                    if let Some(tx) = tx {
                        if let Some(err) = msg.error {
                            let _ = tx.send(Err(RpcError {
                                code: err.code,
                                message: err.message,
                                data: err.data,
                            }));
                        } else {
                            let _ = tx.send(Ok(msg.result.unwrap_or(Value::Null)));
                        }
                    }
                }
            }
            read_peer.shutdown.notify_one();
            while handlers.join_next().await.is_some() {}
        });

        (peer, reader_handle)
    }

    pub fn notify(&self, method: &str, params: Value) {
        self.notify_params(method, &params);
    }

    pub(crate) fn notify_params(&self, method: &str, params: impl Serialize) {
        let immediate = matches!(
            method,
            "bridge.ready"
                | "turn.completed"
                | "agent.turn_end"
                | "agent.step_end"
                | "agent.tool_result"
                | "compaction.end"
        );
        if let Ok(bytes) = encode(RequestFrame {
            jsonrpc: "2.0",
            id: None,
            method,
            params,
        }) {
            self.enqueue(bytes, immediate);
            // Cordis emits synchronously. Hand the worker back to Tokio if a burst fills stdout.
            if !immediate
                && self.congested()
                && let Ok(handle) = tokio::runtime::Handle::try_current()
                && handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
            {
                tokio::task::block_in_place(|| handle.block_on(self.wait_for_output()));
            }
        }
    }

    fn enqueue(&self, bytes: Vec<u8>, immediate: bool) -> bool {
        let len = bytes.len();
        self.pressure.bytes.fetch_add(len, Ordering::AcqRel);
        if self
            .writer_tx
            .send(WriterCmd::Frame { bytes, immediate })
            .is_err()
        {
            self.pressure.sent(len);
            return false;
        }
        true
    }

    fn congested(&self) -> bool {
        self.pressure.bytes.load(Ordering::Acquire) >= OUTPUT_HIGH_WATER
            && !self.writer_tx.is_closed()
    }

    async fn wait_for_output(&self) {
        loop {
            let drained = self.pressure.drained.notified();
            tokio::pin!(drained);
            drained.as_mut().enable();
            if !self.congested() {
                return;
            }
            drained.await;
        }
    }

    // On single-thread runtimes the producer must yield asynchronously between stream polls.
    pub(crate) async fn produce<F: Future>(&self, future: F) -> F::Output {
        let mut future = pin!(future);
        loop {
            let result = poll_fn(|cx| {
                if self.congested() {
                    Poll::Ready(None)
                } else {
                    future.as_mut().poll(cx).map(Some)
                }
            })
            .await;
            if let Some(result) = result {
                return result;
            }
            self.wait_for_output().await;
        }
    }

    pub async fn flush(&self) {
        let _ = self.flush_output().await;
    }

    pub(crate) async fn flush_output(&self) -> io::Result<()> {
        let closed = || io::Error::new(io::ErrorKind::BrokenPipe, "rpc stdout channel closed");
        let (tx, rx) = oneshot::channel();
        self.writer_tx
            .send(WriterCmd::Flush(tx))
            .map_err(|_| closed())?;
        rx.await.map_err(|_| closed())
    }

    pub async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, RpcError> {
        self.request_params(method, &params, timeout).await
    }

    pub(crate) async fn request_params(
        &self,
        method: &str,
        params: impl Serialize,
        timeout: Duration,
    ) -> Result<Value, RpcError> {
        let id = format!("srv-{}", self.next_id.fetch_add(1, Ordering::Relaxed));
        let bytes = encode(RequestFrame {
            jsonrpc: "2.0",
            id: Some(&id),
            method,
            params,
        })
        .map_err(|e| RpcError::internal(format!("serialize request failed: {e}")))?;
        let key = format!("s:{id}");
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(key.clone(), tx);
        let _pending = PendingRequest {
            pending: &self.pending,
            key,
        };
        if !self.enqueue(bytes, true) {
            return Err(RpcError::internal("rpc stdout channel closed"));
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(RpcError::internal("rpc response channel dropped")),
            Err(_) => Err(RpcError::app(
                -32001,
                format!("reverse rpc `{method}` timed out"),
            )),
        }
    }

    fn send_result(&self, id: Value, result: Value) {
        if let Ok(bytes) = encode(ResponseFrame {
            jsonrpc: "2.0",
            id: &id,
            reply: Reply::Result(&result),
        }) {
            self.enqueue(bytes, true);
        }
    }

    fn send_error(&self, id: Value, err: RpcError) {
        if let Ok(bytes) = encode(ResponseFrame {
            jsonrpc: "2.0",
            id: &id,
            reply: Reply::Error(&err),
        }) {
            self.enqueue(bytes, true);
        }
    }
}

struct PendingRequest<'a> {
    pending: &'a PendingMap,
    key: String,
}

impl Drop for PendingRequest<'_> {
    fn drop(&mut self) {
        self.pending.lock().unwrap().remove(&self.key);
    }
}

fn id_key(id: &Value) -> String {
    match id {
        Value::String(s) => format!("s:{s}"),
        Value::Number(n) => format!("n:{n}"),
        other => format!("j:{other}"),
    }
}
