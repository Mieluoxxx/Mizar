pub mod budget;
pub mod digest;
pub mod guards;
pub mod pruning;
pub mod service;
pub mod tool;

use cordis::CordisError;
use mizar_llm::LlmError;
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub use budget::{
    ContextBudget, compute_budget, estimate_session_context_tokens, estimate_text_tokens,
};
pub use digest::{
    build_emergency_handoff_payload, build_handoff_digest, build_idle_seal_payload,
    collect_active_turn_pinned_inputs,
};
pub use pruning::{
    DEFAULT_IDLE_FLUSH_MS, DEFAULT_WARM_SUFFIX_TOKEN_LIMIT, PruneMarker, SUPERSEDED_NOTICE,
    TailPruneOptions, TailPrunePlan, TailPruneReport, USELESS_NOTICE, last_activity_point,
    last_activity_ts, plan_tail_pruning, prune_session_tail,
};
pub use service::{HandoffContextExt, HandoffRuntime};
pub use tool::HANDOFF_TOOL_NAME;

pub const EVENT_HANDOFF_START: &str = "handoff/start";
pub const EVENT_HANDOFF_PROGRESS: &str = "handoff/progress";
pub const EVENT_HANDOFF_END: &str = "handoff/end";

pub const DEFAULT_IDLE_SEAL_MS: u128 = 60 * 60 * 1_000;
pub const DEFAULT_IDLE_SEAL_MIN_TOKENS: u64 = 20_000;
pub const DEFAULT_PROVIDER_SWITCH_CONFIRM_TOKENS: u64 = 100_000;

#[derive(Debug, Error)]
pub enum HandoffError {
    #[error(transparent)]
    Cordis(#[from] CordisError),
    #[error(transparent)]
    Llm(#[from] LlmError),
    #[error("会话 `{0}` 正在执行交接，请稍候")]
    AlreadyRunning(String),
}

impl mizar_llm::ToDiagnostic for HandoffError {
    fn to_diagnostic(&self) -> mizar_llm::ErrorDiagnostic {
        match self {
            Self::Cordis(err) => mizar_llm::cordis_error_diagnostic(err),
            Self::Llm(err) => err.to_diagnostic(),
            Self::AlreadyRunning(sid) => {
                mizar_llm::ErrorDiagnostic::new("handoff.already_running", self.to_string())
                    .with_retryable(true)
                    .with_ctx("sessionId", sid.clone())
                    .with_hint("Wait for the in-progress handoff on this session to complete.")
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HandoffTrigger {
    ModelTool,
    AutoSoft,
    AutoForced,
    AutoIdle,
    Manual,
    Overflow,
    ProviderSwitch,
}

impl HandoffTrigger {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ModelTool => "model-tool",
            Self::AutoSoft => "auto-soft",
            Self::AutoForced => "auto-forced",
            Self::AutoIdle => "auto-idle",
            Self::Manual => "manual",
            Self::Overflow => "overflow",
            Self::ProviderSwitch => "provider-switch",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderSwitchColdStart {
    pub from_provider: String,
    pub to_provider: String,
    pub estimated_tokens: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HandoffOutcome {
    Sealed,
    Skipped,
    Failed,
}

impl HandoffOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sealed => "sealed",
            Self::Skipped => "skipped",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone)]
pub struct HandoffConfig {
    pub enabled: bool,
    pub auto_handoff: bool,
    pub context_window_override: Option<u64>,
    pub default_context_window: u64,
    pub max_context_tokens: Option<u64>,
    pub soft_trigger_ratio: f64,
    pub hard_trigger_ratio: f64,
    pub supersede_reads: bool,
    pub drop_useless: bool,
    pub prune_warm_suffix_tokens: u64,
    pub prune_idle_flush_ms: u128,
    pub idle_seal_ms: u128,
    pub idle_seal_min_tokens: u64,
}

impl Default for HandoffConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            auto_handoff: true,
            context_window_override: None,
            default_context_window: 128_000,
            max_context_tokens: None,
            soft_trigger_ratio: 0.75,
            hard_trigger_ratio: 0.90,
            supersede_reads: true,
            drop_useless: true,
            prune_warm_suffix_tokens: DEFAULT_WARM_SUFFIX_TOKEN_LIMIT,
            prune_idle_flush_ms: DEFAULT_IDLE_FLUSH_MS,
            idle_seal_ms: DEFAULT_IDLE_SEAL_MS,
            idle_seal_min_tokens: DEFAULT_IDLE_SEAL_MIN_TOKENS,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ManualHandoffOptions {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub focus: Option<String>,
}

#[derive(Debug, Clone)]
pub struct HandoffReport {
    pub outcome: HandoffOutcome,
    pub trigger: HandoffTrigger,
    pub segment_id: Option<String>,
    pub title: Option<String>,
    pub tags: Vec<String>,
    pub tokens_before: u64,
    pub tokens_after: u64,
    pub first_kept_seq: Option<u64>,
    pub summary_preview: Option<String>,
    pub skipped_reason: Option<String>,
}

impl HandoffReport {
    pub fn skipped(reason: impl Into<String>) -> Self {
        Self {
            outcome: HandoffOutcome::Skipped,
            trigger: HandoffTrigger::Manual,
            segment_id: None,
            title: None,
            tags: Vec::new(),
            tokens_before: 0,
            tokens_after: 0,
            first_kept_seq: None,
            summary_preview: None,
            skipped_reason: Some(reason.into()),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ContextPressureReport {
    pub estimated_tokens: u64,
    pub context_window: u64,
    pub trigger_tokens: u64,
    pub hard_trigger_tokens: u64,
    pub effective_window: u64,
    pub ratio: f64,
    pub sealed_up_to_seq: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct HandoffStartEvent {
    pub session_id: String,
    pub trigger: HandoffTrigger,
    pub tokens_before: u64,
    pub context_window: u64,
}

#[derive(Debug, Clone)]
pub struct HandoffProgressEvent {
    pub session_id: String,
    pub stage: String,
    pub delta_chars: usize,
}

#[derive(Debug, Clone)]
pub struct HandoffEndEvent {
    pub session_id: String,
    pub trigger: HandoffTrigger,
    pub outcome: HandoffOutcome,
    pub segment_id: Option<String>,
    pub title: Option<String>,
    pub tags: Vec<String>,
    pub tokens_before: u64,
    pub tokens_after: u64,
    pub first_kept_seq: Option<u64>,
    pub summary_preview: Option<String>,
    pub skipped_reason: Option<String>,
}
