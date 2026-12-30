use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use mizar_llm::{BoxChunkStream, FinishReason, LlmError, LlmErrorCode, StreamChunk};
use mizar_llm_http::{
    BODY_TIMEOUT, CHUNK_QUEUE_CAPACITY, DEFAULT_CONNECT_TIMEOUT, build_header_map, check_response,
    error_chunk_stream, parse_stream_frame, stream_idle_timeout, upgrade_client,
};
use reqwest_websocket::{Message, RequestBuilderExt, WebSocket};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, sleep, timeout, timeout_at};
use tokio_util::sync::CancellationToken;

mod continuation;

use super::ResponsesRequest;
use continuation::{Continuation, previous_not_found};

const MAX_IDLE: usize = 16;
const KEEP_ALIVE: Duration = Duration::from_secs(120);
const COOLDOWN: Duration = Duration::from_secs(300);

type Sender = mpsc::Sender<Result<StreamChunk, LlmError>>;

struct Connection {
    socket: WebSocket,
    continuation: Option<Continuation>,
}

// The adapter owns a single provider and endpoint. Resolve credentials and
// header hooks on every request, without retaining their raw values in the pool.
struct Key {
    session: String,
    scope: Arc<CancellationToken>,
    model: String,
    headers: [u8; 32],
}

impl Key {
    fn matches(&self, other: &Self) -> bool {
        self.session == other.session
            && Arc::ptr_eq(&self.scope, &other.scope)
            && self.model == other.model
            && self.headers == other.headers
    }
}

struct Idle {
    key: Key,
    checkout: oneshot::Sender<oneshot::Sender<Connection>>,
}

#[derive(Default)]
pub(super) struct Pool {
    idle: Mutex<VecDeque<Idle>>,
    unsupported_until: Mutex<Option<Instant>>,
}

impl Pool {
    pub(super) fn stream(
        self: &Arc<Self>,
        session: String,
        scope: Arc<CancellationToken>,
        request: ResponsesRequest,
    ) -> BoxChunkStream {
        let mut digest = Sha256::new();
        for (name, value) in &request.headers {
            for field in [name, value] {
                digest.update(field.len().to_le_bytes());
                digest.update(field.as_bytes());
            }
        }
        let key = Key {
            session,
            scope,
            model: request.decoder.model.clone(),
            headers: digest.finalize().into(),
        };
        let pool = Arc::clone(self);
        Box::pin(futures::stream::once(async move {
            let result = tokio::select! {
                biased;
                _ = request.cancel.cancelled() => return error_chunk_stream(LlmError::cancelled()),
                _ = key.scope.cancelled() => return error_chunk_stream(LlmError::cancelled()),
                result = pool.acquire(&key, &request) => result,
            };
            match result {
                Ok(Some(conn)) => pool.spawn(conn, key, request),
                Ok(None) => request.sse(),
                Err(err) => error_chunk_stream(err),
            }
        }).flatten())
    }

    async fn acquire(
        &self,
        key: &Key,
        req: &ResponsesRequest,
    ) -> Result<Option<Connection>, LlmError> {
        let parked = {
            let mut idle = self.idle.lock().unwrap();
            idle.retain(|entry| !entry.checkout.is_closed());
            idle.iter()
                .position(|entry| entry.key.session == key.session)
                .and_then(|index| idle.remove(index))
        };
        if let Some(entry) = parked
            && key.matches(&entry.key)
        {
            let (tx, rx) = oneshot::channel();
            if entry.checkout.send(tx).is_ok()
                && let Ok(conn) = rx.await
            {
                return Ok(Some(conn));
            }
        }
        if self
            .unsupported_until
            .lock()
            .unwrap()
            .is_some_and(|until| until > Instant::now())
        {
            return Ok(None);
        }
        let headers = build_header_map(&req.headers)?;
        let upgrade = upgrade_client()
            .get(&req.url)
            .headers(headers)
            .upgrade()
            .send();
        // No generation request has been submitted before the upgrade completes.
        let Ok(Ok(response)) = timeout(DEFAULT_CONNECT_TIMEOUT, upgrade).await else {
            return Ok(None);
        };
        match response.status().as_u16() {
            101 => match timeout(DEFAULT_CONNECT_TIMEOUT, response.into_websocket()).await {
                Ok(Ok(socket)) => Ok(Some(Connection {
                    socket,
                    continuation: None,
                })),
                _ => Ok(None),
            },
            200 | 404 | 405 | 426 | 501 => {
                *self.unsupported_until.lock().unwrap() = Some(Instant::now() + COOLDOWN);
                Ok(None)
            }
            _ => {
                check_response(
                    response.into_inner(),
                    Instant::now() + BODY_TIMEOUT,
                    &req.cancel,
                )
                .await?;
                Ok(None)
            }
        }
    }

    // Keep reading control frames even while the agent executes tools. Dropping
    // the checkout sender (eviction or adapter disposal) closes its socket.
    fn park(&self, key: Key, mut conn: Connection) {
        let (checkout, mut take) = oneshot::channel::<oneshot::Sender<Connection>>();
        let scope = Arc::clone(&key.scope);
        {
            let mut idle = self.idle.lock().unwrap();
            idle.retain(|entry| entry.key.session != key.session && !entry.checkout.is_closed());
            if idle.len() >= MAX_IDLE {
                idle.pop_front();
            }
            idle.push_back(Idle { key, checkout });
        }
        tokio::spawn(async move {
            let expiry = sleep(KEEP_ALIVE);
            tokio::pin!(expiry);
            loop {
                tokio::select! {
                    biased;
                    _ = scope.cancelled() => break,
                    _ = &mut expiry => break,
                    frame = conn.socket.next() => match frame {
                        Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                        // A stale data frame or close must not reach a new request.
                        _ => break,
                    },
                    slot = &mut take => {
                        if let Ok(slot) = slot {
                            let _ = slot.send(conn);
                        }
                        break;
                    }
                }
            }
        });
    }

    fn spawn(
        self: Arc<Self>,
        mut conn: Connection,
        key: Key,
        mut request: ResponsesRequest,
    ) -> BoxChunkStream {
        let (tx, mut rx) = mpsc::channel(CHUNK_QUEUE_CAPACITY);
        tokio::spawn(async move {
            let cancel = request.cancel.clone();
            let result = tokio::select! {
                biased;
                _ = tx.closed() => return,
                _ = cancel.cancelled() => Err(LlmError::cancelled()),
                _ = key.scope.cancelled() => Err(LlmError::cancelled()),
                result = conn.generate(&mut request, &tx) => result,
            };
            match result {
                Ok(finish) => {
                    if matches!(
                        finish,
                        Some(StreamChunk::Finish {
                            reason: FinishReason::Stop | FinishReason::ToolCalls,
                            ..
                        })
                    ) && !cancel.is_cancelled()
                        && !tx.is_closed()
                    {
                        self.park(key, conn);
                    }
                    if let Some(chunk) = finish {
                        let _ = tx.send(Ok(chunk)).await;
                    }
                }
                Err(err) => {
                    let _ = tx.send(Err(err)).await;
                }
            }
        });
        Box::pin(futures::stream::poll_fn(move |cx| rx.poll_recv(cx)))
    }
}

// Sending a frame may fail after the server has accepted it. In particular,
// the agent loop normally retries transport errors even after partial output.
fn uncertain(detail: &str) -> LlmError {
    let mut err = LlmError::transport(format!(
        "Responses WebSocket: {detail}; request acceptance unknown"
    ));
    err.should_retry = Some(false);
    err
}

impl Connection {
    async fn send(&mut self, bytes: Vec<u8>, idle: Duration) -> Result<(), LlmError> {
        let frame = String::from_utf8(bytes).expect("encoded JSON");
        timeout(idle, self.socket.send(Message::Text(frame)))
            .await
            .map_err(|_| uncertain("send timed out"))?
            .map_err(|_| uncertain("send failed"))
    }

    async fn generate(
        &mut self,
        request: &mut ResponsesRequest,
        tx: &Sender,
    ) -> Result<Option<StreamChunk>, LlmError> {
        let idle = stream_idle_timeout(request.idle_timeout);
        request
            .body
            .as_object_mut()
            .expect("Responses request object")
            .remove("stream");
        request.body["type"] = Value::from("response.create");
        let delta = self
            .continuation
            .take()
            .and_then(|prev| prev.delta(request));
        let mut can_retry_full = delta.is_some();
        let bytes = delta.unwrap_or_else(|| request.input.finish(request.body.clone(), "input"));
        self.send(bytes, idle).await?;

        let decoder = &mut request.decoder;
        let mut deadline = Instant::now() + idle;
        loop {
            // A continuously readable socket must not defeat the idle deadline.
            if Instant::now() >= deadline {
                return Err(uncertain("stream idle timeout"));
            }
            let message = timeout_at(deadline, self.socket.next())
                .await
                .map_err(|_| uncertain("stream idle timeout"))?;
            let text = match message {
                Some(Ok(Message::Text(text))) => text,
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                _ => return Err(uncertain("stream interrupted before terminal event")),
            };
            let payload = parse_stream_frame(&text).map_err(|_| uncertain("invalid JSON frame"))?;
            // An explicit rejection before any response progress is the only
            // safe way to retry the same generation on the full history.
            if can_retry_full && previous_not_found(&payload) {
                can_retry_full = false;
                self.send(request.input.finish(request.body.clone(), "input"), idle)
                    .await?;
                deadline = Instant::now() + idle;
                continue;
            }
            can_retry_full = false;
            if payload["type"] == "response.cancelled" {
                return Err(LlmError::cancelled());
            }
            let mut chunks = Vec::new();
            let done = decoder.on_payload(&payload, None, &mut |chunk| {
                chunks.push(chunk);
                true
            });
            if !chunks.is_empty() {
                for chunk in chunks {
                    if tx.send(Ok(chunk)).await.is_err() {
                        return Ok(None);
                    }
                }
                deadline = Instant::now() + idle;
            }
            let done = done.map_err(|mut error| {
                // A gateway can report the same upstream disconnect in an error
                // frame instead of closing the socket. It may have sent the request.
                if matches!(error.code, LlmErrorCode::Transport | LlmErrorCode::Timeout) {
                    error.should_retry = Some(false);
                }
                error
            })?;
            if done {
                let mut finish = None;
                decoder
                    .finish(&mut |chunk| {
                        finish = Some(chunk);
                        true
                    })
                    .map_err(|mut error| {
                        // A terminal event with unfinished tool arguments is not a
                        // safe signal to submit the same generation again.
                        error.should_retry = Some(false);
                        error
                    })?;
                self.continuation = finish
                    .as_ref()
                    .and_then(|chunk| Continuation::capture(request, &payload, chunk));
                return Ok(finish);
            }
        }
    }
}
