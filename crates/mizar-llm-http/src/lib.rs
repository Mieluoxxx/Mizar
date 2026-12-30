mod wire;
pub use wire::WireArray;

pub fn parse_stream_frame(data: &str) -> serde_json::Result<serde_json::Value> {
    serde_json::from_str(data).or_else(|error| {
        let bytes = data.as_bytes();
        let mut result = String::new();
        let mut start = 0;
        let mut i = 0;
        while i + 1 < bytes.len() {
            if bytes[i] != b'\\' {
                i += 1;
                continue;
            }
            if bytes[i + 1] == b'u'
                && !bytes
                    .get(i + 2..i + 6)
                    .is_some_and(|s| s.iter().all(u8::is_ascii_hexdigit))
            {
                result.push_str(&data[start..i]);
                result.push('\\');
                start = i;
            }
            i += 2;
        }
        if result.is_empty() {
            return Err(error);
        }
        result.push_str(&data[start..]);
        serde_json::from_str(&result)
    })
}

use std::collections::HashSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::OnceLock;
use std::time::Duration;

use chrono::{DateTime, NaiveDateTime, Utc};
use futures::channel::mpsc as futures_mpsc;
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio::time::{Instant, Sleep, sleep, sleep_until};
use tokio_util::sync::CancellationToken;

use mizar_llm::{
    BoxChunkStream, FinishReason, HttpErrorHints, LlmError, LlmErrorCode, ModelCatalog, ModelInfo,
    ProviderInfo, SseEvent, SseParser, StreamChunk,
};

pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(180);
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
pub const BODY_TIMEOUT: Duration = Duration::from_secs(15);
const ERROR_BODY_LIMIT: usize = 64 * 1024;
const MODELS_BODY_LIMIT: usize = 2 * 1024 * 1024;
const TERMINAL_GRACE: Duration = Duration::from_secs(3);
pub const CHUNK_QUEUE_CAPACITY: usize = 32;

fn format_reqwest_error(err: &reqwest::Error) -> String {
    let mut msg = err.to_string();
    let mut current: &dyn std::error::Error = err;
    while let Some(source) = current.source() {
        let s = source.to_string();
        if !s.is_empty() && !msg.contains(&s) {
            msg.push_str(": ");
            msg.push_str(&s);
        }
        current = source;
    }
    msg
}

fn load_ca_certs_from_path(path: &Path, certs: &mut Vec<reqwest::Certificate>) -> bool {
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    let Ok(parsed) = reqwest::Certificate::from_pem_bundle(&bytes) else {
        return false;
    };
    if parsed.is_empty() {
        return false;
    }
    certs.extend(parsed);
    true
}

pub fn configure_custom_ca_roots(mut builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut loaded_any = false;
    let mut certs = Vec::new();

    for var in [
        "SSL_CERT_FILE",
        "CURL_CA_BUNDLE",
        "REQUESTS_CA_BUNDLE",
        "NODE_EXTRA_CA_CERTS",
    ] {
        if let Some(raw) = std::env::var_os(var)
            && !raw.is_empty()
        {
            let path = PathBuf::from(raw);
            if seen.insert(path.clone()) && load_ca_certs_from_path(&path, &mut certs) {
                loaded_any = true;
            }
        }
    }

    if !loaded_any {
        for fallback in [
            "/etc/ssl/certs/ca-certificates.crt",
            "/etc/pki/tls/certs/ca-bundle.crt",
            "/etc/ssl/cert.pem",
            "/etc/ssl/certs/ca-bundle.crt",
        ] {
            let path = PathBuf::from(fallback);
            if seen.insert(path.clone()) && load_ca_certs_from_path(&path, &mut certs) {
                break;
            }
        }
    }

    for cert in certs {
        builder = builder.add_root_certificate(cert);
    }
    builder
}

pub fn build_http_client() -> reqwest::Client {
    build_client(false)
}

/// WebSocket Upgrade needs HTTP/1.1 even when TLS advertises HTTP/2.
pub fn upgrade_client() -> reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| build_client(true)).clone()
}

fn build_client(upgrade: bool) -> reqwest::Client {
    let builder = || {
        let client = reqwest::Client::builder()
            .connect_timeout(DEFAULT_CONNECT_TIMEOUT)
            .tcp_nodelay(true)
            .tcp_keepalive(Some(Duration::from_secs(30)))
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt
                    .previous()
                    .first()
                    .is_some_and(|url| url.origin() == attempt.url().origin())
                {
                    reqwest::redirect::Policy::limited(3).redirect(attempt)
                } else {
                    attempt.error("cross-origin HTTP redirect refused")
                }
            }));
        if upgrade {
            client
                .http1_only()
                .redirect(reqwest::redirect::Policy::none())
        } else {
            client
        }
    };
    configure_custom_ca_roots(builder())
        .build()
        .unwrap_or_else(|_| builder().build().expect("failed to initialize HTTP client"))
}

pub fn shared_http_client() -> reqwest::Client {
    static SHARED: OnceLock<reqwest::Client> = OnceLock::new();
    SHARED.get_or_init(build_http_client).clone()
}

pub trait SseStreamDecoder: Send + 'static {
    fn on_event(
        &mut self,
        event: SseEvent,
        emit: &mut dyn FnMut(StreamChunk) -> bool,
    ) -> Result<bool, LlmError>;

    fn has_terminal_finish(&self) -> bool {
        false
    }

    fn on_eof_without_done(&self) -> Result<(), LlmError> {
        Err(LlmError::transport(
            "SSE stream ended unexpectedly before completion marker",
        ))
    }

    fn on_finish(&mut self, _emit: &mut dyn FnMut(StreamChunk) -> bool) -> Result<(), LlmError> {
        Ok(())
    }
}

pub struct SseRequest {
    pub client: reqwest::Client,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub cancel: CancellationToken,
    pub idle_timeout: Duration,
}

pub fn build_header_map(headers: &[(String, String)]) -> Result<HeaderMap, LlmError> {
    let mut map = HeaderMap::new();
    for (k, v) in headers {
        let name = HeaderName::from_bytes(k.as_bytes())
            .map_err(|e| LlmError::invalid_request(format!("invalid header name \"{k}\": {e}")))?;
        let val = HeaderValue::from_str(v).map_err(|e| {
            LlmError::invalid_request(format!("invalid header value for \"{k}\": {e}"))
        })?;
        map.insert(name, val);
    }
    Ok(map)
}

fn nonnegative_number(value: &str) -> Option<f64> {
    value
        .parse::<f64>()
        .ok()
        .filter(|n| n.is_finite() && *n >= 0.0)
}

fn remaining_ms(timestamp_ms: i64) -> u64 {
    timestamp_ms
        .saturating_sub(Utc::now().timestamp_millis())
        .max(0) as u64
}

fn http_date_delay_ms(value: &str) -> Option<u64> {
    if let Ok(date) = DateTime::parse_from_rfc2822(value) {
        return Some(remaining_ms(date.timestamp_millis()));
    }
    ["%A, %d-%b-%y %T GMT", "%a %b %e %T %Y"]
        .iter()
        .find_map(|format| {
            let date = NaiveDateTime::parse_from_str(value, format).ok()?;
            Some(remaining_ms(date.and_utc().timestamp_millis()))
        })
}

fn reset_delay_ms(value: &str, unit_ms: f64) -> Option<u64> {
    if let Some(n) = nonnegative_number(value) {
        if n >= 1_000_000_000_000.0 {
            return Some(remaining_ms(n.ceil() as i64));
        }
        if n >= 1_000_000_000.0 {
            return Some(remaining_ms((n * 1000.0).ceil() as i64));
        }
        return Some((n * unit_ms).ceil() as u64);
    }
    if let Ok(date) = DateTime::parse_from_rfc3339(value) {
        return Some(remaining_ms(date.timestamp_millis()));
    }
    let mut rest = value.strip_prefix('+').unwrap_or(value);
    let mut millis = 0.0;
    loop {
        let unit_start = rest.find(|c: char| !c.is_ascii_digit() && c != '.')?;
        let (number, suffix) = rest.split_at(unit_start);
        let n = nonnegative_number(number)?;
        let (unit, factor) = [
            ("ns", 0.000_001),
            ("us", 0.001),
            ("µs", 0.001),
            ("μs", 0.001),
            ("ms", 1.0),
            ("s", 1000.0),
            ("m", 60_000.0),
            ("h", 3_600_000.0),
        ]
        .into_iter()
        .find(|(unit, _)| suffix.starts_with(unit))?;
        millis += n * factor;
        rest = &suffix[unit.len()..];
        if rest.is_empty() {
            return Some(millis.ceil() as u64);
        }
    }
}

fn http_error_hints(headers: &HeaderMap) -> HttpErrorHints {
    let header = |name: &str| {
        std::str::from_utf8(headers.get(name)?.as_bytes())
            .ok()
            .map(str::trim)
    };
    let retry_after_ms = header("retry-after-ms")
        .and_then(nonnegative_number)
        .map(|ms| ms.ceil() as u64)
        .or_else(|| {
            let value = header("retry-after")?;
            nonnegative_number(value)
                .map(|s| (s * 1000.0).ceil() as u64)
                .or_else(|| http_date_delay_ms(value))
        })
        .or_else(|| reset_delay_ms(header("x-ratelimit-reset-ms")?, 1.0))
        .or_else(|| reset_delay_ms(header("x-ratelimit-reset")?, 1000.0));
    let should_retry = headers
        .get_all("x-should-retry")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|value| match value.trim() {
            v if v == "0" || v.eq_ignore_ascii_case("false") => Some(false),
            v if v == "1" || v.eq_ignore_ascii_case("true") => Some(true),
            _ => None,
        })
        .min();
    let mut limits = headers
        .iter()
        .filter(|(name, _)| name.as_str().starts_with("x-ratelimit-limit-"))
        .peekable();
    let ratelimit_limit_zero = limits.peek().is_some()
        && limits.all(|(_, value)| {
            value
                .to_str()
                .is_ok_and(|value| value.split(',').all(|n| n.trim().parse::<u64>() == Ok(0)))
        });
    HttpErrorHints {
        retry_after_ms,
        should_retry,
        ratelimit_limit_zero,
    }
}

fn request_error(context: &str, error: reqwest::Error) -> LlmError {
    let code = if error.is_timeout() {
        LlmErrorCode::Timeout
    } else if error.is_redirect() {
        LlmErrorCode::InvalidRequest
    } else {
        LlmErrorCode::Transport
    };
    LlmError::new(code, format!("{context}: {}", format_reqwest_error(&error)))
}

async fn send_request(
    request: reqwest::RequestBuilder,
    timeout: Sleep,
    cancel: &CancellationToken,
) -> Result<reqwest::Response, LlmError> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(LlmError::cancelled()),
        _ = timeout => Err(LlmError::timeout("timed out waiting for HTTP response headers")),
        response = request.send() => response.map_err(|e| request_error("HTTP request failed", e)),
    }
}

async fn read_bounded_body(
    response: &mut reqwest::Response,
    limit: usize,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, LlmError> {
    let error_body = !response.status().is_success();
    let too_large = || LlmError::malformed(format!("HTTP response body exceeds {limit} bytes"));
    if !error_body
        && response
            .content_length()
            .is_some_and(|len| len > limit as u64)
    {
        return Err(too_large());
    }
    let mut body = Vec::new();
    let timeout = sleep_until(deadline);
    tokio::pin!(timeout);
    loop {
        let next = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(LlmError::cancelled()),
            _ = &mut timeout => Err(LlmError::timeout("HTTP response body timed out")),
            next = response.chunk() => next.map_err(|e| request_error("HTTP response body failed", e)),
        };
        let bytes = match next {
            Ok(Some(bytes)) => bytes,
            Ok(None) => break,
            Err(_) if error_body => break,
            Err(err) => return Err(err),
        };
        let remaining = limit - body.len();
        if !error_body && bytes.len() > remaining {
            return Err(too_large());
        }
        body.extend_from_slice(&bytes[..remaining.min(bytes.len())]);
        if error_body && body.len() == limit {
            break;
        }
    }
    Ok(body)
}

pub async fn check_response(
    mut response: reqwest::Response,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<reqwest::Response, LlmError> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let body = read_bounded_body(&mut response, ERROR_BODY_LIMIT, deadline, cancel).await?;
    Err(LlmError::classify_http_with_hints(
        status.as_u16(),
        http_error_hints(response.headers()),
        &String::from_utf8_lossy(&body),
    ))
}

fn markup_response() -> LlmError {
    LlmError::malformed(
        "received a markup document from the SSE endpoint (check the provider base URL)",
    )
}

#[derive(Default)]
struct SseBody {
    parser: SseParser,
    field: Vec<u8>,
    saw_text: bool,
    started: bool,
}

impl SseBody {
    fn known_field(&self) -> bool {
        matches!(self.field.as_slice(), b"data" | b"event" | b"id" | b"retry")
    }

    fn push(&mut self, mut bytes: &[u8]) -> Result<Vec<SseEvent>, LlmError> {
        const BOM: &[u8] = b"\xef\xbb\xbf";
        while !self.started
            && let Some((&byte, rest)) = bytes.split_first()
        {
            if !self.saw_text
                && BOM.starts_with(&self.field)
                && BOM.get(self.field.len()) == Some(&byte)
            {
                self.field.push(byte);
                if self.field == BOM {
                    self.field.clear();
                }
                bytes = rest;
                continue;
            }
            if !self.saw_text && !byte.is_ascii_whitespace() {
                if byte == b'<' {
                    return Err(markup_response());
                }
                self.saw_text = true;
            }
            if (byte == b':' && self.field.is_empty())
                || (matches!(byte, b':' | b'\r' | b'\n') && self.known_field())
            {
                self.started = true;
                self.parser.push(&self.field, || {});
                break;
            }
            if byte == b'\n' {
                self.field.clear();
            } else if self.field.len() <= b"event".len() {
                self.field.push(byte);
            }
            bytes = rest;
        }
        Ok(self.parser.push(bytes, || {}))
    }

    fn finish(&mut self, declared_sse: bool) -> Result<Vec<SseEvent>, LlmError> {
        if !self.started {
            if self.known_field() {
                self.parser.push(&self.field, || {});
            } else if self.saw_text && !declared_sse {
                return Err(LlmError::malformed(
                    "SSE endpoint returned text without SSE fields (check the provider base URL)",
                ));
            }
        }
        Ok(self.parser.finish(|| {}))
    }
}

pub fn spawn_encoded_sse_stream<D: SseStreamDecoder>(
    req_spec: SseRequest,
    decoder: D,
) -> BoxChunkStream {
    let (tx, mut rx) = mpsc::channel(CHUNK_QUEUE_CAPACITY + 1);
    tokio::spawn(async move {
        let Ok(error_slot) = tx.try_reserve() else {
            return;
        };
        let result = tokio::select! {
            biased;
            _ = tx.closed() => return,
            result = drive_sse_stream(req_spec, decoder, &tx) => result,
        };
        if let Err(err) = result {
            error_slot.send(Err(err));
        }
    });
    Box::pin(futures::stream::poll_fn(move |cx| rx.poll_recv(cx)))
}

type ChunkSender = mpsc::Sender<Result<StreamChunk, LlmError>>;

pub fn stream_idle_timeout(idle_timeout: Duration) -> Duration {
    std::env::var("MIZAR_LLM_IDLE_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .map(|s| Duration::from_secs(s.clamp(10, 1800) as u64))
        .unwrap_or(idle_timeout)
}

async fn drive_sse_stream(
    req_spec: SseRequest,
    decoder: impl SseStreamDecoder,
    tx: &ChunkSender,
) -> Result<(), LlmError> {
    let SseRequest {
        client,
        url,
        headers,
        body,
        cancel,
        idle_timeout,
    } = req_spec;
    let req = client
        .post(url)
        .header("Content-Type", "application/json")
        .header("Accept", "text/event-stream")
        .headers(build_header_map(&headers)?)
        .body(body);
    let idle = stream_idle_timeout(idle_timeout);
    let response = send_request(req, sleep(idle), &cancel).await?;
    let response = check_response(response, Instant::now() + BODY_TIMEOUT, &cancel).await?;
    let hints = http_error_hints(response.headers());
    let mut output = SseOutput {
        tx,
        hints,
        pending: Vec::new(),
    };
    if hints != HttpErrorHints::default() && !output.emit(StreamChunk::ResponseHints(hints)) {
        return Ok(());
    }
    decode_sse(response, decoder, idle, &cancel, &mut output)
        .await
        .map_err(|err| err.with_http_hints(hints))
}

struct SseOutput<'a> {
    tx: &'a ChunkSender,
    hints: HttpErrorHints,
    pending: Vec<StreamChunk>,
}

impl SseOutput<'_> {
    fn emit(&mut self, mut chunk: StreamChunk) -> bool {
        if let StreamChunk::Finish {
            reason: reason @ FinishReason::Error { .. },
            ..
        } = &mut chunk
            && let Some(err) = reason.clone().into_error()
        {
            *reason = err.with_http_hints(self.hints).into();
        }
        if self.pending.is_empty() {
            match self.tx.try_reserve() {
                Ok(slot) => {
                    slot.send(Ok(chunk));
                    return true;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => return false,
                Err(mpsc::error::TrySendError::Full(_)) => {}
            }
        } else if self.tx.is_closed() {
            return false;
        }
        self.pending.push(chunk);
        true
    }

    async fn flush(&mut self, cancel: &CancellationToken) -> Result<(), LlmError> {
        for chunk in self.pending.drain(..) {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(LlmError::cancelled()),
                sent = self.tx.send(Ok(chunk)) => if sent.is_err() { break; },
            }
        }
        Ok(())
    }
}

async fn decode_sse(
    mut response: reqwest::Response,
    mut decoder: impl SseStreamDecoder,
    idle: Duration,
    cancel: &CancellationToken,
    output: &mut SseOutput<'_>,
) -> Result<(), LlmError> {
    if cancel.is_cancelled() {
        return Err(LlmError::cancelled());
    }
    let mime = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .map(str::trim)
        .unwrap_or_default();
    if mime.eq_ignore_ascii_case("text/html") || mime.eq_ignore_ascii_case("application/xhtml+xml")
    {
        return Err(markup_response());
    }
    let declared_sse = mime.eq_ignore_ascii_case("text/event-stream");
    let mut body = SseBody::default();
    let mut terminal = decoder.has_terminal_finish();
    let watchdog = sleep(if terminal {
        idle.min(TERMINAL_GRACE)
    } else {
        idle
    });
    tokio::pin!(watchdog);
    let done = 'stream: loop {
        let next = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(LlmError::cancelled()),
            _ = &mut watchdog => {
                if terminal {
                    break false;
                }
                return Err(LlmError::timeout(format!("stream idle timeout after {}s", idle.as_secs())));
            }
            next = response.chunk() => next.map_err(|e| request_error("stream error", e))?,
        };
        let events = match &next {
            Some(bytes) => body.push(bytes)?,
            None => body.finish(declared_sse)?,
        };
        for event in events {
            let done = decoder.on_event(event, &mut |chunk| {
                if !output.emit(chunk) {
                    return false;
                }
                if !terminal && let Some(deadline) = Instant::now().checked_add(idle) {
                    watchdog.as_mut().reset(deadline);
                }
                true
            });
            if !output.pending.is_empty() {
                let start = Instant::now();
                output.flush(cancel).await?;
                if let Some(deadline) = watchdog.deadline().checked_add(start.elapsed()) {
                    watchdog.as_mut().reset(deadline);
                }
            }
            if output.tx.is_closed() {
                return Ok(());
            }
            if done? {
                break 'stream true;
            }
            if !terminal && decoder.has_terminal_finish() {
                terminal = true;
                let deadline = watchdog.deadline().min(Instant::now() + TERMINAL_GRACE);
                watchdog.as_mut().reset(deadline);
            }
        }
        if next.is_none() {
            break false;
        }
    };
    if !done {
        decoder.on_eof_without_done()?;
    }
    let result = decoder.on_finish(&mut |chunk| output.emit(chunk));
    output.flush(cancel).await?;
    result
}

pub struct PiValue(PiExpression);

enum PiExpression {
    Command(String),
    Template {
        expansions: Vec<(String, String)>,
        tail: String,
    },
}

impl PiValue {
    pub fn parse(raw: &str) -> Self {
        if let Some(cmd) = raw.strip_prefix('!') {
            return Self(PiExpression::Command(cmd.to_string()));
        }
        let mut expansions = Vec::new();
        let mut literal = String::new();
        let mut rest = raw;
        let mut no_closing_brace = false;
        while let Some((prefix, tail)) = rest.split_once('$') {
            literal.push_str(prefix);
            rest = tail;
            if let Some(after) = tail.strip_prefix('$') {
                literal.push('$');
                rest = after;
                continue;
            }
            if let Some(after) = tail.strip_prefix('!') {
                literal.push('!');
                rest = after;
                continue;
            }
            let variable = if !no_closing_brace && let Some(braced) = tail.strip_prefix('{') {
                let pair = braced.split_once('}');
                no_closing_brace = pair.is_none();
                pair
            } else if tail
                .as_bytes()
                .first()
                .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
            {
                let len = tail
                    .bytes()
                    .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
                    .count();
                Some(tail.split_at(len))
            } else {
                None
            };
            if let Some((name, after)) = variable {
                if !name.is_empty() {
                    expansions.push((std::mem::take(&mut literal), name.to_owned()));
                }
                rest = after;
            } else {
                literal.push('$');
            }
        }
        literal.push_str(rest);
        Self(PiExpression::Template {
            expansions,
            tail: literal,
        })
    }

    pub fn resolve(&self, provider: &str) -> Result<(String, Vec<String>), LlmError> {
        match &self.0 {
            PiExpression::Command(cmd) => resolve_command(provider, cmd).map(|s| (s, Vec::new())),
            PiExpression::Template { expansions, tail } => {
                if expansions.is_empty() {
                    return Ok((tail.clone(), Vec::new()));
                }
                let mut out = String::new();
                let mut missing = Vec::new();
                for (prefix, name) in expansions {
                    out.push_str(prefix);
                    match std::env::var(name) {
                        Ok(value) if !value.trim().is_empty() => out.push_str(&value),
                        _ => missing.push(name.clone()),
                    }
                }
                out.push_str(tail);
                Ok((out, missing))
            }
        }
    }
}

fn resolve_command(provider: &str, cmd: &str) -> Result<String, LlmError> {
    let out = std::process::Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .output()
        .map_err(|e| {
            LlmError::missing_credential(format!(
                "failed to execute credential command for provider \"{provider}\": {e}"
            ))
        })?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(LlmError::missing_credential(format!(
            "credential command for provider \"{provider}\" exited with {}: {}",
            out.status,
            stderr.trim()
        )));
    }
    let val = String::from_utf8_lossy(&out.stdout)
        .trim_end_matches(&['\r', '\n'][..])
        .to_string();
    Ok(val)
}

pub fn expand_pi_value(provider: &str, raw: &str) -> Result<(String, Vec<String>), LlmError> {
    if !raw.starts_with('!') && !raw.contains('$') {
        return Ok((raw.to_owned(), Vec::new()));
    }
    PiValue::parse(raw).resolve(provider)
}

pub fn resolve_credential(
    provider: &str,
    api_key: Option<&str>,
    api_key_env: Option<&str>,
) -> Result<Option<String>, LlmError> {
    if let Some(key) = api_key
        && !key.trim().is_empty()
    {
        let (resolved, missing) = expand_pi_value(provider, key)?;
        if resolved.trim().is_empty() {
            let detail = if missing.is_empty() {
                format!("empty credential for provider \"{provider}\"")
            } else {
                format!(
                    "missing credential env \"{}\" for provider \"{provider}\"",
                    missing.join(", ")
                )
            };
            return Err(LlmError::missing_credential(detail));
        }
        return Ok(Some(resolved));
    }
    if let Some(env_name) = api_key_env {
        let val = std::env::var(env_name)
            .ok()
            .filter(|s| !s.trim().is_empty());
        return match val {
            Some(k) => Ok(Some(k)),
            None => Err(LlmError::missing_credential(format!(
                "missing credential env \"{env_name}\" for provider \"{provider}\""
            ))),
        };
    }
    Ok(None)
}

pub fn trim_base_url(base_url: &str) -> &str {
    base_url.trim_end_matches('/')
}

pub fn ensure_v1_root(base_url: &str) -> String {
    let trimmed = trim_base_url(base_url);
    if trimmed.ends_with("/v1") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/v1")
    }
}

pub async fn discover_models_http(
    client: &reqwest::Client,
    url: &str,
    headers: &[(String, String)],
) -> Result<Vec<ModelInfo>, LlmError> {
    let request = client.get(url).headers(build_header_map(headers)?);
    let deadline = Instant::now() + BODY_TIMEOUT;
    let cancel = CancellationToken::new();
    let response = send_request(request, sleep_until(deadline), &cancel).await?;
    let mut response = check_response(response, deadline, &cancel).await?;
    let body = read_bounded_body(&mut response, MODELS_BODY_LIMIT, deadline, &cancel).await?;
    let payload: Value = serde_json::from_slice(&body)
        .map_err(|e| LlmError::malformed(format!("invalid /models json: {e}")))?;
    Ok(parse_models_payload(&payload))
}

pub fn error_chunk_stream(err: LlmError) -> BoxChunkStream {
    let (tx, rx) = futures_mpsc::unbounded();
    let _ = tx.unbounded_send(Err(err));
    Box::pin(rx)
}

pub fn provider_info(
    provider: &str,
    display_name: Option<&str>,
    protocol: &str,
    models: &ModelCatalog,
) -> ProviderInfo {
    ProviderInfo {
        id: provider.to_string(),
        name: display_name.unwrap_or(provider).to_string(),
        protocol: protocol.to_string(),
        models: models.as_slice().to_vec(),
    }
}

pub fn discover_models_or_cached(
    models: &ModelCatalog,
    client: &reqwest::Client,
    url: String,
    headers: Result<Vec<(String, String)>, LlmError>,
) -> Pin<Box<dyn Future<Output = Result<Vec<ModelInfo>, LlmError>> + Send + 'static>> {
    if !models.as_slice().is_empty() {
        let cached = models.as_slice().to_vec();
        return Box::pin(async move { Ok(cached) });
    }
    let headers = match headers {
        Ok(h) => h,
        Err(e) => return Box::pin(async move { Err(e) }),
    };
    let client = client.clone();
    Box::pin(async move { discover_models_http(&client, &url, &headers).await })
}

fn first_str<'a>(obj: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|k| obj.get(*k).and_then(Value::as_str))
}

fn first_u64(obj: &Value, keys: &[&str]) -> Option<u64> {
    keys.iter()
        .find_map(|k| obj.get(*k).and_then(Value::as_u64))
}

fn parse_model_item(
    item: &Value,
    id_keys: &[&str],
    strip_models_prefix: bool,
    name_keys: &[&str],
    ctx_keys: &[&str],
    max_keys: &[&str],
) -> Option<ModelInfo> {
    let raw_id = first_str(item, id_keys)?;
    let id = if strip_models_prefix {
        raw_id.strip_prefix("models/").unwrap_or(raw_id)
    } else {
        raw_id
    }
    .to_string();
    let name = first_str(item, name_keys).unwrap_or(&id).to_string();
    let context_window = first_u64(item, ctx_keys);
    let max_tokens = first_u64(item, max_keys).and_then(|v| u32::try_from(v).ok());
    let input = item
        .get("input")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    Some(ModelInfo {
        id,
        name,
        context_window,
        max_tokens,
        reasoning_efforts: Vec::new(),
        input,
    })
}

pub fn parse_models_payload(payload: &Value) -> Vec<ModelInfo> {
    if let Some(arr) = payload.get("data").and_then(Value::as_array) {
        return arr
            .iter()
            .filter_map(|item| {
                parse_model_item(
                    item,
                    &["id"],
                    false,
                    &["display_name", "name"],
                    &["context_window", "context_length", "max_input_tokens"],
                    &["max_tokens", "max_output_tokens"],
                )
            })
            .collect();
    }
    if let Some(arr) = payload.get("models").and_then(Value::as_array) {
        return arr
            .iter()
            .filter_map(|item| {
                parse_model_item(
                    item,
                    &["id", "name"],
                    true,
                    &["displayName", "display_name"],
                    &["inputTokenLimit", "context_window"],
                    &["outputTokenLimit", "max_tokens"],
                )
            })
            .collect();
    }
    Vec::new()
}
