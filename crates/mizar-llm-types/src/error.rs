use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum LlmErrorCode {
    NoAdapter,
    DuplicateProvider,
    MissingCredential,
    InvalidCredential,
    Auth,
    RateLimit,
    Quota,
    ContextWindowExceeded,
    InvalidRequest,
    PayloadTooLarge,
    ContentRefused,
    EmptyResponse,
    MalformedResponse,
    Server,
    Timeout,
    Transport,
    Cancelled,
    Unknown,
}

impl LlmErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoAdapter => "no_adapter",
            Self::DuplicateProvider => "duplicate_provider",
            Self::MissingCredential => "missing_credential",
            Self::InvalidCredential => "invalid_credential",
            Self::Auth => "auth",
            Self::RateLimit => "rate_limit",
            Self::Quota => "quota",
            Self::ContextWindowExceeded => "context_window_exceeded",
            Self::InvalidRequest => "invalid_request",
            Self::PayloadTooLarge => "payload_too_large",
            Self::ContentRefused => "content_refused",
            Self::EmptyResponse => "empty_response",
            Self::MalformedResponse => "malformed_response",
            Self::Server => "server",
            Self::Timeout => "timeout",
            Self::Transport => "transport",
            Self::Cancelled => "cancelled",
            Self::Unknown => "unknown",
        }
    }

    pub fn is_retryable(self) -> bool {
        matches!(
            self,
            Self::RateLimit | Self::Server | Self::Timeout | Self::Transport | Self::EmptyResponse
        )
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HttpErrorHints {
    pub retry_after_ms: Option<u64>,
    pub should_retry: Option<bool>,
    pub ratelimit_limit_zero: bool,
}

#[derive(Debug, Clone, Error, PartialEq, Eq)]
#[error("{message}")]
pub struct LlmError {
    pub trace_id: String,
    pub code: LlmErrorCode,
    pub message: String,
    pub status: Option<u16>,
    pub retry_after_ms: Option<u64>,
    pub should_retry: Option<bool>,
}

impl LlmError {
    pub fn new(code: LlmErrorCode, message: impl Into<String>) -> Self {
        Self {
            trace_id: crate::diagnostic::next_error_trace_id(),
            code,
            message: message.into(),
            status: None,
            retry_after_ms: None,
            should_retry: None,
        }
    }

    pub fn with_status(mut self, status: u16) -> Self {
        self.status = Some(status);
        self
    }

    pub fn with_retry_after_ms(mut self, ms: u64) -> Self {
        self.retry_after_ms = Some(ms);
        self
    }

    pub fn no_adapter() -> Self {
        Self::new(LlmErrorCode::NoAdapter, "no llm adapter registered")
    }

    pub fn duplicate_provider(provider: &str) -> Self {
        Self::new(
            LlmErrorCode::DuplicateProvider,
            format!("llm provider \"{provider}\" already registered"),
        )
    }

    pub fn missing_credential(detail: impl Into<String>) -> Self {
        Self::new(LlmErrorCode::MissingCredential, detail)
    }

    pub fn cancelled() -> Self {
        Self::new(LlmErrorCode::Cancelled, "request aborted")
    }

    pub fn transport(detail: impl Into<String>) -> Self {
        Self::new(LlmErrorCode::Transport, detail)
    }

    pub fn timeout(detail: impl Into<String>) -> Self {
        Self::new(LlmErrorCode::Timeout, detail)
    }

    pub fn malformed(detail: impl Into<String>) -> Self {
        Self::new(LlmErrorCode::MalformedResponse, detail)
    }

    pub fn invalid_request(detail: impl Into<String>) -> Self {
        Self::new(LlmErrorCode::InvalidRequest, detail)
    }

    pub fn empty_response(detail: impl Into<String>) -> Self {
        Self::new(LlmErrorCode::EmptyResponse, detail)
    }

    pub fn is_retryable(&self) -> bool {
        match self.should_retry {
            Some(false) => false,
            Some(true) if self.code == LlmErrorCode::Unknown => true,
            _ => self.code.is_retryable(),
        }
    }

    pub fn classify_provider_error(
        status: Option<u16>,
        error_type: Option<&str>,
        error_code: Option<&str>,
        message: &str,
    ) -> Self {
        let lower = format!(
            "{} {} {message}",
            error_type.unwrap_or_default(),
            error_code.unwrap_or_default()
        )
        .to_ascii_lowercase();
        let contains = |patterns: &[&str]| contains_any(&lower, patterns);
        let code = if matches!(status, Some(401 | 403))
            || contains(&[
                "authentication_error",
                "permission_error",
                "permission_denied",
                "unauthenticated",
                "invalid_api_key",
                "unauthorized",
                "invalid api key",
            ]) {
            LlmErrorCode::Auth
        } else if status == Some(402) || is_quota_exceeded(&lower) {
            LlmErrorCode::Quota
        } else if status == Some(429)
            || contains(&[
                "rate_limit",
                "rate limit",
                "too many requests",
                "tokens per minute",
            ])
        {
            LlmErrorCode::RateLimit
        } else if is_context_window_exceeded(&lower) {
            LlmErrorCode::ContextWindowExceeded
        } else if contains(&["refusal", "content_filter", "content_policy_violation"]) {
            LlmErrorCode::ContentRefused
        } else if status == Some(413) {
            LlmErrorCode::PayloadTooLarge
        } else if matches!(status, Some(400 | 404 | 405 | 422 | 501 | 505))
            || is_invalid_request_or_unsupported(&lower)
        {
            LlmErrorCode::InvalidRequest
        } else if matches!(status, Some(408 | 504 | 524)) || contains(&["timeout", "timed out"]) {
            LlmErrorCode::Timeout
        } else if is_interrupted_stream_message(&lower) {
            LlmErrorCode::Transport
        } else if is_transient_server_status(status) || is_transient_server_message(&lower) {
            LlmErrorCode::Server
        } else if is_empty_response_error(&lower) {
            LlmErrorCode::EmptyResponse
        } else {
            LlmErrorCode::Unknown
        };
        let mut err = Self::new(code, bounded_detail(message));
        err.status = status;
        err
    }

    pub fn with_http_hints(mut self, hints: HttpErrorHints) -> Self {
        if self.status == Some(429) && hints.ratelimit_limit_zero {
            self.code = LlmErrorCode::Quota;
        }
        self.retry_after_ms = hints.retry_after_ms.or(self.retry_after_ms);
        if self.should_retry != Some(false) {
            self.should_retry = hints.should_retry.or(self.should_retry);
        }
        self
    }

    pub fn classify_http(status: u16, retry_after_ms: Option<u64>, body: &str) -> Self {
        Self::classify_http_with_hints(
            status,
            HttpErrorHints {
                retry_after_ms,
                ..Default::default()
            },
            body,
        )
    }

    pub fn classify_http_with_hints(status: u16, hints: HttpErrorHints, body: &str) -> Self {
        let parsed = serde_json::from_str::<Value>(body).ok();
        let mut err = if let Some(value) = parsed {
            classify_error_value(&value, Some(status))
        } else {
            Self::classify_provider_error(Some(status), None, None, bounded_detail(body.trim()))
        };
        err.message = if err.message.is_empty() {
            format!("HTTP {status}")
        } else {
            format!("HTTP {status}: {}", err.message)
        };
        err.message.truncate(bounded_detail(&err.message).len());
        err.with_http_hints(hints)
    }
}

fn bounded_detail(text: &str) -> &str {
    text.char_indices()
        .nth(4096)
        .map_or(text, |(end, _)| &text[..end])
}

fn inband_status(value: &Value) -> Option<u16> {
    let status = if let Some(number) = value.as_u64() {
        u16::try_from(number).ok()?
    } else {
        value.as_str()?.trim().parse().ok()?
    };
    matches!(status, 400 | 404 | 408 | 413 | 422 | 429 | 500..=599).then_some(status)
}

fn retry_delay(value: &Value, unit_ms: u64) -> Option<u64> {
    if let Some(n) = value
        .as_u64()
        .or_else(|| value.as_str()?.trim().parse().ok())
    {
        return Some(n.saturating_mul(unit_ms));
    }
    let n = value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse().ok())?;
    (n.is_finite() && n >= 0.0).then(|| (n * unit_ms as f64).ceil() as u64)
}

fn classify_error_value(value: &Value, http_status: Option<u16>) -> LlmError {
    let error = value.get("error").unwrap_or(value);
    let field = |key: &str| error.get(key).or_else(|| value.get(key));
    let status = http_status.or_else(|| {
        ["status_code", "status", "code"]
            .iter()
            .find_map(|key| inband_status(field(key)?))
    });
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| error.as_str())
        .or_else(|| value.get("message").and_then(Value::as_str));
    let fallback;
    let message = match message {
        Some(message) => message,
        None => {
            fallback = error.to_string();
            &fallback
        }
    };
    let provider_codes = ["code", "status", "status_code"]
        .iter()
        .filter_map(|key| field(key)?.as_str())
        .map(bounded_detail)
        .collect::<Vec<_>>()
        .join(" ");
    let mut err = LlmError::classify_provider_error(
        status,
        field("type").and_then(Value::as_str).map(bounded_detail),
        Some(&provider_codes),
        bounded_detail(message),
    );
    err.retry_after_ms = field("retry_after_ms")
        .and_then(|v| retry_delay(v, 1))
        .or_else(|| field("retry_after").and_then(|v| retry_delay(v, 1000)));
    err
}

pub fn classify_inband_error_value(value: &Value) -> LlmError {
    classify_error_value(value, None)
}

pub fn classify_non_json_sse_frame(raw: &str) -> Option<LlmError> {
    let raw = raw.trim();
    let line = raw.strip_prefix("data:").unwrap_or(raw).trim();
    if line.starts_with(['<', '{', '[']) {
        return None;
    }
    let words = line
        .strip_prefix("HTTP/1.1 ")
        .or_else(|| line.strip_prefix("HTTP/2 "))
        .or_else(|| line.strip_prefix("HTTP "))
        .unwrap_or(line);
    let status = words
        .split([' ', ':', '\t'])
        .next()?
        .parse::<u16>()
        .ok()
        .filter(|s| (400..=599).contains(s));
    let err = LlmError::classify_provider_error(status, None, None, bounded_detail(line));
    (status.is_some() || err.code.is_retryable()).then_some(err)
}

fn contains_any(text: &str, patterns: &[&str]) -> bool {
    patterns.iter().any(|pattern| text.contains(pattern))
}

fn is_transient_server_status(status: Option<u16>) -> bool {
    // Only retry well-known transient upstream/gateway 5xx codes; non-transient
    // codes such as 501/505/507/511 or unlabelled 500 responses must not be
    // retried blindly.
    matches!(status, Some(502 | 503 | 520 | 521 | 522 | 523 | 529))
}

fn is_interrupted_stream_message(lower: &str) -> bool {
    const PATTERNS: &[&str] = &[
        "ended before it was complete",
        "stream ended before",
        "stream ended unexpectedly",
        "ended prematurely",
        "unexpected eof",
    ];
    contains_any(lower, PATTERNS)
}

fn is_transient_server_message(lower: &str) -> bool {
    const PATTERNS: &[&str] = &[
        "server_busy",
        "overloaded",
        "internal_error",
        "internal server error",
        "service_unavailable",
        "service unavailable",
        "bad gateway",
        "gateway timeout",
        "at capacity",
        "temporarily unavailable",
        "bad record mac",
        "stream error",
        "server_error",
        "api_error",
    ];
    contains_any(lower, PATTERNS)
}

fn is_invalid_request_or_unsupported(lower: &str) -> bool {
    const PATTERNS: &[&str] = &[
        "invalid_request",
        "invalid request",
        "model_not_found",
        "unsupported_model",
        "unsupported model",
        "model is not supported",
        "not supported by this model",
        "not supported for this model",
        "model does not exist",
        "does not exist or you do not have access",
        "unknown model",
        "invalid model",
        "unsupported_parameter",
        "invalid_parameter",
    ];
    contains_any(lower, PATTERNS)
}

pub fn is_empty_response_error(lower: &str) -> bool {
    const PATTERNS: &[&str] = &[
        "cannot both be empty",
        "must contain either output text or tool calls",
        "empty response from model",
    ];
    contains_any(lower, PATTERNS)
}

pub fn is_context_window_exceeded(lower: &str) -> bool {
    const NON_OVERFLOW_PATTERNS: &[&str] = &[
        "rate limit",
        "rate_limit",
        "quota",
        "billing",
        "unauthorized",
        "tokens per minute",
    ];
    const OVERFLOW_PATTERNS: &[&str] = &[
        "context_length_exceeded",
        "context_window_exceeded",
        "context length exceeded",
        "context window exceeded",
        "exceeds the context window",
        "exceeds the model's context window",
        "maximum context length",
        "exceeds the maximum number of tokens",
        "prompt is too long",
        "input is too long",
        "too many input tokens",
    ];
    !contains_any(lower, NON_OVERFLOW_PATTERNS) && contains_any(lower, OVERFLOW_PATTERNS)
}

pub fn is_quota_exceeded(lower: &str) -> bool {
    const PATTERNS: &[&str] = &[
        "insufficient_quota",
        "insufficient quota",
        "insufficient balance",
        "quota exceeded",
        "exceeded your current quota",
        "out of credits",
        "credit balance is too low",
        "payment required",
        "billing_hard_limit_reached",
        "billing limit",
    ];
    contains_any(lower, PATTERNS)
}

impl crate::diagnostic::ToDiagnostic for LlmError {
    fn to_diagnostic(&self) -> crate::diagnostic::ErrorDiagnostic {
        let hint = match self.code {
            LlmErrorCode::NoAdapter => {
                Some("Configure an LLM provider route before running a turn.")
            }
            LlmErrorCode::MissingCredential
            | LlmErrorCode::InvalidCredential
            | LlmErrorCode::Auth => {
                Some("Check the configured API key, base URL, and provider permissions.")
            }
            LlmErrorCode::RateLimit => Some("Upstream rate limit hit; wait briefly and retry."),
            LlmErrorCode::Quota => {
                Some("Provider account balance or quota is exhausted; top up or switch providers.")
            }
            LlmErrorCode::ContextWindowExceeded => Some(
                "Prompt exceeded the model context window; compact the session or reduce input size.",
            ),
            LlmErrorCode::PayloadTooLarge => {
                Some("Request payload is too large; shrink attached images or prompt content.")
            }
            LlmErrorCode::InvalidRequest => Some(
                "Check model ID, request parameters, and tool schemas for provider compatibility.",
            ),
            LlmErrorCode::Transport | LlmErrorCode::Timeout if self.should_retry == Some(false) => {
                Some("Check whether the previous request completed before submitting it again.")
            }
            LlmErrorCode::Timeout | LlmErrorCode::Transport | LlmErrorCode::Server => {
                Some("Transient upstream failure; retry the request.")
            }
            LlmErrorCode::EmptyResponse => {
                Some("Model returned an empty response; retry the request.")
            }
            LlmErrorCode::Cancelled => Some("Request was cancelled by the caller."),
            LlmErrorCode::ContentRefused
            | LlmErrorCode::MalformedResponse
            | LlmErrorCode::DuplicateProvider
            | LlmErrorCode::Unknown => None,
        };

        let mut diag = crate::diagnostic::ErrorDiagnostic::new(
            format!("llm.{}", self.code.as_str()),
            self.message.clone(),
        )
        .with_trace_id(self.trace_id.clone())
        .with_retryable(self.is_retryable())
        .with_opt_ctx("httpStatus", self.status.map(|s| s.to_string()))
        .with_opt_ctx("retryAfterMs", self.retry_after_ms.map(|ms| ms.to_string()));
        if let Some(hint) = hint {
            diag = diag.with_hint(hint);
        }
        diag
    }
}
