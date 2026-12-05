//! 全链路可追溯错误诊断结构（纯同步数据结构，零异步/运行时依赖）。
//!
//! 每个对外或对模型暴露的错误都携带进程内唯一 `trace_id`（如 `e_4a9f_0001`）、
//! 稳定层级错误码（如 `tool.invalid_args`、`llm.rate_limit`）、可重试标记、
//! 可执行自愈建议 `hint`、因果链 `causes` 与稀疏定位上下文 `context`。

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

fn process_tag() -> u16 {
    static TAG: OnceLock<u16> = OnceLock::new();
    *TAG.get_or_init(|| {
        let pid = std::process::id();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let mixed = pid ^ nanos.rotate_left(7);
        ((mixed >> 16) ^ mixed) as u16
    })
}

/// 生成短小、跨进程低碰撞、日志可直接 grep 的错误追溯 ID（形如 `e_4a9f_0001`）。
pub fn next_error_trace_id() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("e_{:04x}_{seq:04}", process_tag())
}

/// 统一结构化错误诊断：同时服务「模型调用自愈」与「开发者查日志/RPC/轨迹」。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ErrorDiagnostic {
    pub trace_id: String,
    pub code: String,
    pub message: String,
    #[serde(default)]
    pub retryable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub causes: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub context: BTreeMap<String, String>,
}

impl ErrorDiagnostic {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            trace_id: next_error_trace_id(),
            code: code.into(),
            message: message.into(),
            retryable: false,
            hint: None,
            causes: Vec::new(),
            context: BTreeMap::new(),
        }
    }

    pub fn with_trace_id(mut self, trace_id: impl Into<String>) -> Self {
        self.trace_id = trace_id.into();
        self
    }

    pub fn with_retryable(mut self, retryable: bool) -> Self {
        self.retryable = retryable;
        self
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        let hint = hint.into();
        if !hint.trim().is_empty() {
            self.hint = Some(hint);
        }
        self
    }

    /// 沿 `std::error::Error::source()` 自动采集完整根因链，便于日志一次定位根因。
    pub fn with_error_chain(mut self, err: &(dyn Error + 'static)) -> Self {
        let mut cursor = err.source();
        while let Some(src) = cursor {
            let text = src.to_string();
            if !text.trim().is_empty()
                && text != self.message
                && self.causes.last().is_none_or(|prev| prev != &text)
            {
                self.causes.push(text);
            }
            cursor = src.source();
        }
        self
    }

    pub fn with_ctx(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        let value = value.into();
        if !value.is_empty() {
            self.context.insert(key.into(), value);
        }
        self
    }

    pub fn with_opt_ctx(self, key: impl Into<String>, value: Option<impl Into<String>>) -> Self {
        if let Some(val) = value {
            return self.with_ctx(key, val);
        }
        self
    }

    /// 面向模型的紧凑自愈格式：首行给出错误码、追溯 ID、可重试标记与摘要，可选附带可执行 `Hint`。
    pub fn format_for_model(&self) -> String {
        let mut out = format!(
            "[ERROR {} | trace={} | retryable={}] {}",
            self.code, self.trace_id, self.retryable, self.message
        );
        if let Some(hint) = &self.hint {
            out.push_str("\nHint: ");
            out.push_str(hint);
        }
        out
    }

    /// 面向日志 grep 的单行结构化输出：包含 `trace`、`code`、`retryable`、`msg`、`ctx` 与 `causes`。
    pub fn format_for_log(&self) -> String {
        let mut out = format!(
            "trace={} code={} retryable={} msg={:?}",
            self.trace_id, self.code, self.retryable, self.message
        );
        if !self.context.is_empty() {
            out.push_str(" ctx={");
            for (idx, (k, v)) in self.context.iter().enumerate() {
                if idx > 0 {
                    out.push_str(", ");
                }
                out.push_str(k);
                out.push('=');
                out.push_str(&format!("{v:?}"));
            }
            out.push('}');
        }
        if !self.causes.is_empty() {
            out.push_str(" causes=");
            out.push_str(&format!("{:?}", self.causes));
        }
        out
    }

    /// 对诊断对象全部面向外部/日志的文本字段做凭据脱敏。
    pub fn sanitize_in_place(&mut self, secrets: &[String]) {
        let mut sorted = secrets.to_vec();
        sort_secrets(&mut sorted);
        self.message = sanitize_sorted_text(&self.message, &sorted);
        if let Some(ref mut hint) = self.hint {
            *hint = sanitize_sorted_text(hint, &sorted);
        }
        for cause in &mut self.causes {
            *cause = sanitize_sorted_text(cause, &sorted);
        }
        for val in self.context.values_mut() {
            *val = sanitize_sorted_text(val, &sorted);
        }
    }

    /// 消费并返回脱敏后的诊断对象。
    pub fn sanitized(mut self, secrets: &[String]) -> Self {
        self.sanitize_in_place(secrets);
        self
    }
}

/// 收集常见环境变量中的 API 凭据值，用于对错误诊断和日志做精确脱敏。
pub fn env_secret_values() -> Vec<String> {
    [
        "API_KEY",
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "DEEPSEEK_API_KEY",
        "OPENROUTER_API_KEY",
    ]
    .into_iter()
    .filter_map(|key| std::env::var(key).ok())
    .collect()
}

/// 对错误文本与警告日志做凭据脱敏：先精确替换已知密钥，再匹配 Bearer / Header / Query 参数与常见 Key 前缀。
pub fn sanitize_diagnostic_text(input: &str, secrets: &[String]) -> String {
    let mut sorted = secrets.to_vec();
    sort_secrets(&mut sorted);
    sanitize_sorted_text(input, &sorted)
}

fn single_line(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_space = false;
    for ch in input.chars() {
        if ch.is_whitespace() || ch.is_control() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out.trim().to_string()
}

fn sort_secrets(secrets: &mut Vec<String>) {
    secrets.retain(|s| !s.trim().is_empty());
    secrets.sort_unstable_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    secrets.dedup();
}

fn sanitize_sorted_text(input: &str, secrets: &[String]) -> String {
    let mut out = input.to_string();
    for secret in secrets {
        out = out.replace(secret, "[REDACTED]");
    }
    out = redact_named_secrets(&single_line(&out));
    out = redact_bearer_tokens(&out);
    redact_prefixed_tokens(&out)
}

fn is_token_delimiter(b: u8) -> bool {
    b.is_ascii_whitespace()
        || matches!(
            b,
            b'"' | b'\'' | b',' | b';' | b')' | b']' | b'}' | b'<' | b'>'
        )
}

pub fn is_secret_key(key: &str) -> bool {
    let normalized = key.to_ascii_lowercase().replace(['-', '_'], "");
    normalized.ends_with("apikey")
        || normalized.ends_with("secret")
        || normalized.ends_with("password")
        || normalized.ends_with("authtoken")
        || normalized.ends_with("accesstoken")
        || normalized.ends_with("refreshtoken")
        || normalized.ends_with("idtoken")
        || normalized.ends_with("bearertoken")
        || normalized.ends_with("sessiontoken")
        || normalized.ends_with("apitoken")
        || normalized.ends_with("clienttoken")
        || matches!(
            normalized.as_str(),
            "authorization" | "proxyauthorization" | "token" | "passwd" | "pwd"
        )
}

fn redact_named_secrets(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut copied = 0;
    let mut i = 0;
    while i < bytes.len() {
        let start = i;
        while i < bytes.len()
            && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'-' | b'_'))
        {
            i += 1;
        }
        if start == i {
            i += 1;
            continue;
        }
        let key = &input[start..i];
        // 保留内核生成的 `[secret:<KEY>]` 脱敏占位符，避免二次脱敏破坏变量名提示。
        if start > 0
            && bytes[start - 1] == b'['
            && key == "secret"
            && bytes.get(i) == Some(&b':')
            && let Some(rel_end) = input[i + 1..].find(']')
        {
            i = i + 1 + rel_end + 1;
            continue;
        }
        let rest = input[i..].trim_start_matches(['\"', '\'']).trim_start();
        let Some(value) = rest.strip_prefix([':', '=']).map(str::trim_start) else {
            continue;
        };
        if !is_secret_key(key) {
            continue;
        }
        let mut pos = input.len() - value.len();
        let quoted = matches!(bytes.get(pos), Some(b'\"' | b'\''));
        if quoted {
            pos += 1;
        }
        let mut end = pos;
        if quoted {
            let quote = bytes[pos - 1];
            while end < bytes.len() && bytes[end] != quote {
                if bytes[end] == b'\\' && end + 1 < bytes.len() {
                    end += 1;
                }
                end += 1;
            }
        } else {
            if key.to_ascii_lowercase().ends_with("authorization")
                && let Some((scheme, token)) = value.split_once(' ')
                && (scheme.eq_ignore_ascii_case("bearer") || scheme.eq_ignore_ascii_case("basic"))
            {
                pos = input.len() - token.trim_start().len();
                end = pos;
            }
            if input[pos..].starts_with("[REDACTED]") {
                end += "[REDACTED]".len();
            }
            while end < bytes.len() && bytes[end] != b'&' && !is_token_delimiter(bytes[end]) {
                end += 1;
            }
        }
        out.push_str(&input[copied..pos]);
        out.push_str("[REDACTED]");
        copied = end;
        i = end;
    }
    out.push_str(&input[copied..]);
    out
}

fn redact_bearer_tokens(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let mut result = String::with_capacity(input.len());
    let mut cursor = 0usize;

    while let Some(rel) = lower[cursor..].find("bearer ") {
        let pos = cursor + rel;
        let boundary_ok = pos == 0 || !input.as_bytes()[pos - 1].is_ascii_alphanumeric();
        let after_prefix = pos + "bearer ".len();
        if !boundary_ok {
            result.push_str(&input[cursor..after_prefix]);
            cursor = after_prefix;
            continue;
        }
        result.push_str(&input[cursor..after_prefix]);
        let mut tok_start = after_prefix;
        while tok_start < input.len() && input.as_bytes()[tok_start] == b' ' {
            result.push(' ');
            tok_start += 1;
        }
        let mut tok_end = tok_start;
        let bytes = input.as_bytes();
        while tok_end < bytes.len() && !is_token_delimiter(bytes[tok_end]) {
            tok_end += 1;
        }
        let tok = &input[tok_start..tok_end];
        if !tok.is_empty() && !input[tok_start..].starts_with("[REDACTED]") {
            result.push_str("[REDACTED]");
        } else {
            result.push_str(tok);
        }
        cursor = tok_end;
    }
    result.push_str(&input[cursor..]);
    result
}

fn redact_prefixed_tokens(input: &str) -> String {
    let prefixes = ["sk-", "ghp_", "github_pat_"];
    let mut result = String::with_capacity(input.len());
    let mut cursor = 0usize;
    let bytes = input.as_bytes();

    while cursor < input.len() {
        let mut next_match: Option<(usize, &str)> = None;
        for &pat in &prefixes {
            if let Some(rel) = input[cursor..].find(pat) {
                let pos = cursor + rel;
                if next_match.is_none_or(|(best, _)| pos < best) {
                    next_match = Some((pos, pat));
                }
            }
        }
        let Some((pos, pat)) = next_match else {
            result.push_str(&input[cursor..]);
            break;
        };
        let boundary_ok =
            pos == 0 || (!bytes[pos - 1].is_ascii_alphanumeric() && bytes[pos - 1] != b'_');
        let body_start = pos + pat.len();
        let mut body_end = body_start;
        while body_end < bytes.len()
            && (bytes[body_end].is_ascii_alphanumeric()
                || matches!(bytes[body_end], b'-' | b'_' | b'.'))
        {
            body_end += 1;
        }
        let body_len = body_end - body_start;
        if boundary_ok && body_len >= 8 {
            result.push_str(&input[cursor..pos]);
            result.push_str("[REDACTED]");
            cursor = body_end;
        } else {
            result.push_str(&input[cursor..body_start]);
            cursor = body_start;
        }
    }
    result
}

impl fmt::Display for ErrorDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "[{} | trace={}] {}",
            self.code, self.trace_id, self.message
        )
    }
}

/// 将任意领域错误投影为统一可追溯诊断对象。
pub trait ToDiagnostic {
    fn to_diagnostic(&self) -> ErrorDiagnostic;
}

impl ToDiagnostic for ErrorDiagnostic {
    fn to_diagnostic(&self) -> ErrorDiagnostic {
        self.clone()
    }
}
