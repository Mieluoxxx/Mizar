use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use std::io::BufRead;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, oneshot};

#[derive(Debug, Clone)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

impl RpcError {
    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self {
            code: -32602,
            message: message.into(),
            data: None,
        }
    }

    pub fn method_not_found(method: &str) -> Self {
        Self {
            code: -32601,
            message: format!("method not found: {method}"),
            data: None,
        }
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self {
            code: -32603,
            message: message.into(),
            data: None,
        }
    }

    pub fn app(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn to_json(&self) -> Value {
        let mut obj = serde_json::Map::new();
        obj.insert("code".to_string(), json!(self.code));
        obj.insert("message".to_string(), json!(self.message));
        if let Some(data) = &self.data {
            obj.insert("data".to_string(), data.clone());
        }
        Value::Object(obj)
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

enum WriterCmd {
    Line(String),
    Flush(oneshot::Sender<()>),
}

type PendingMap = Arc<Mutex<HashMap<String, oneshot::Sender<Result<Value, RpcError>>>>>;

#[derive(Clone)]
pub struct RpcPeer {
    writer_tx: mpsc::UnboundedSender<WriterCmd>,
    pending: PendingMap,
    next_id: Arc<AtomicU64>,
}

impl RpcPeer {
    pub fn spawn_stdio<H, Fut>(handler: H) -> (Self, tokio::task::JoinHandle<()>)
    where
        H: Fn(String, Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Value, RpcError>> + Send + 'static,
    {
        let (writer_tx, mut writer_rx) = mpsc::unbounded_channel::<WriterCmd>();
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));

        tokio::spawn(async move {
            let mut stdout = tokio::io::stdout();
            while let Some(cmd) = writer_rx.recv().await {
                match cmd {
                    WriterCmd::Line(line) => {
                        if stdout.write_all(line.as_bytes()).await.is_err() {
                            break;
                        }
                        if stdout.write_all(b"\n").await.is_err() {
                            break;
                        }
                        if stdout.flush().await.is_err() {
                            break;
                        }
                    }
                    WriterCmd::Flush(done) => {
                        let _ = stdout.flush().await;
                        let _ = done.send(());
                    }
                }
            }
        });

        let peer = Self {
            writer_tx,
            pending: Arc::clone(&pending),
            next_id: Arc::new(AtomicU64::new(1)),
        };

        let (line_tx, mut line_rx) = mpsc::unbounded_channel::<String>();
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
                            let line = String::from_utf8_lossy(&buf).into_owned();
                            if line_tx.send(line).is_err() {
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
            while let Some(line) = line_rx.recv().await {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let msg: IncomingEnvelope = match serde_json::from_str(trimmed) {
                    Ok(v) => v,
                    Err(err) => {
                        read_peer.send_error(
                            Value::Null,
                            RpcError {
                                code: -32700,
                                message: format!("parse error: {err}"),
                                data: None,
                            },
                        );
                        continue;
                    }
                };

                if let Some(method) = msg.method {
                    let params = msg.params.unwrap_or(Value::Null);
                    if let Some(req_id) = msg.id {
                        let peer_for_task = read_peer.clone();
                        let handler = Arc::clone(&handler);
                        tokio::spawn(async move {
                            let res = handler(method, params).await;
                            match res {
                                Ok(result) => peer_for_task.send_result(req_id, result),
                                Err(err) => peer_for_task.send_error(req_id, err),
                            }
                        });
                    } else {
                        // Incoming notification from client (no response expected).
                        let handler = Arc::clone(&handler);
                        tokio::spawn(async move {
                            let _ = handler(method, params).await;
                        });
                    }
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
        });

        (peer, reader_handle)
    }

    pub fn notify(&self, method: &str, params: Value) {
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        if let Ok(line) = serde_json::to_string(&payload) {
            let _ = self.writer_tx.send(WriterCmd::Line(line));
        }
    }

    pub async fn flush(&self) {
        let (tx, rx) = oneshot::channel();
        if self.writer_tx.send(WriterCmd::Flush(tx)).is_ok() {
            let _ = rx.await;
        }
    }

    pub async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, RpcError> {
        let id = format!("srv-{}", self.next_id.fetch_add(1, Ordering::Relaxed));
        let key = format!("s:{id}");
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(key.clone(), tx);

        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let line = match serde_json::to_string(&payload) {
            Ok(s) => s,
            Err(err) => {
                self.pending.lock().unwrap().remove(&key);
                return Err(RpcError::internal(format!(
                    "serialize request failed: {err}"
                )));
            }
        };

        if self.writer_tx.send(WriterCmd::Line(line)).is_err() {
            self.pending.lock().unwrap().remove(&key);
            return Err(RpcError::internal("rpc stdout channel closed"));
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(RpcError::internal("rpc response channel dropped")),
            Err(_) => {
                self.pending.lock().unwrap().remove(&key);
                Err(RpcError::app(
                    -32001,
                    format!("reverse rpc `{method}` timed out"),
                ))
            }
        }
    }

    fn send_result(&self, id: Value, result: Value) {
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        });
        if let Ok(line) = serde_json::to_string(&payload) {
            let _ = self.writer_tx.send(WriterCmd::Line(line));
        }
    }

    fn send_error(&self, id: Value, err: RpcError) {
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": err.to_json(),
        });
        if let Ok(line) = serde_json::to_string(&payload) {
            let _ = self.writer_tx.send(WriterCmd::Line(line));
        }
    }
}

fn id_key(id: &Value) -> String {
    match id {
        Value::String(s) => format!("s:{s}"),
        Value::Number(n) => format!("n:{n}"),
        other => format!("j:{other}"),
    }
}
