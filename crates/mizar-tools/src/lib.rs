pub mod config;
pub mod delegation;
pub mod mutation_queue;
pub mod profile;
pub mod truncate;
pub mod trust;
pub use profile::{
    FileModifyOp, ToolProfile, ToolProfileProjector, ToolProfileResultProjector,
    file_modify_result_projection, shell_result_projection,
};
pub use truncate::write_temp_bytes;

use std::any::{Any, TypeId};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use cordis::{BoxError, BoxFuture, Cleanup, Context, CordisError, Service};
use mizar_llm::ToolSchema;
pub use mizar_llm::{
    ErrorDiagnostic, ImageAttachment, MAX_IMAGES_PER_MESSAGE, NestedToolCall, NestedToolStatus,
    ToDiagnostic, escape_xml_attr, normalize_lexical, now_millis, sha256_hex, wildcard_matches,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use tokio_util::sync::CancellationToken;

pub const EVENT_TOOLS_PRE_EXECUTE: &str = "tools/pre-execute";
pub const EVENT_TOOLS_EXECUTE: &str = "tools/execute";
pub const EVENT_TOOLS_POST_EXECUTE: &str = "tools/post-execute";
pub const EVENT_SESSION_TOOLS_CHANGED: &str = "tools/session-changed";
pub const EVENT_TOOLS_CHANGE: &str = "tools/change";
pub const EVENT_TOOLS_RESULT: &str = "tools/result";

/// Smaller priority runs earlier in Cordis waterfall pipelines.
pub const PRIORITY_PRE_EXECUTE_HARD_GUARD: i32 = -100;
pub const PRIORITY_PRE_EXECUTE_EXTERNAL_HOOKS: i32 = -50;
pub const PRIORITY_PRE_EXECUTE_APPROVAL: i32 = 0;

#[derive(Debug, Error)]
pub enum ToolError {
    #[error("tool \"{0}\" already registered")]
    DuplicateTool(String),
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ToolExposure {
    #[default]
    Direct,
    ModelOnly,
    Codemode,
    Deferred,
    Hidden,
}

impl ToolExposure {
    const fn sort_rank(self) -> u8 {
        match self {
            Self::Direct => 0,
            Self::ModelOnly => 1,
            Self::Codemode => 2,
            Self::Deferred => 3,
            Self::Hidden => 4,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ToolExecutionMode {
    #[default]
    Sequential,
    Parallel,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct ToolAnnotations {
    #[serde(rename = "readOnlyHint")]
    pub read_only: bool,
    #[serde(rename = "destructiveHint")]
    pub destructive: bool,
    #[serde(rename = "idempotentHint")]
    pub idempotent: bool,
    #[serde(rename = "openWorldHint")]
    pub open_world: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolNamespace {
    pub name: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub instructions: Option<String>,
}

impl ToolNamespace {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            aliases: Vec::new(),
            description: None,
            instructions: None,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ToolExecution {
    pub name: String,
    pub args: Value,
    pub session_id: Option<String>,
    #[serde(default)]
    pub call_id: String,
    /// Session cwd captured for this call before any asynchronous hooks or approvals.
    #[serde(skip)]
    pub execution_cwd: Option<PathBuf>,
    /// Foreground item that owns a nested call, separate from its display ID.
    #[serde(skip)]
    pub parent_call_id: Option<String>,
    #[serde(default)]
    pub nested: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_profile: Option<ToolProfile>,
}

impl ToolExecution {
    pub fn new(name: impl Into<String>, args: Value, session_id: Option<String>) -> Self {
        Self {
            name: name.into(),
            args,
            session_id,
            call_id: String::new(),
            execution_cwd: None,
            parent_call_id: None,
            nested: false,
            tool_profile: None,
        }
    }

    pub fn matches_workspace(&self, root: &Path) -> bool {
        matches_workspace(self.execution_cwd.as_deref(), root)
    }

    pub fn with_call_id(mut self, call_id: impl Into<String>) -> Self {
        self.call_id = call_id.into();
        self
    }

    pub fn with_nested(mut self, nested: bool) -> Self {
        self.nested = nested;
        self
    }

    pub fn with_tool_profile(mut self, profile: Option<ToolProfile>) -> Self {
        self.tool_profile = profile;
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolContextNote {
    pub source: String,
    pub text: String,
}

type DeliveryCallback = Box<dyn FnOnce() + Send>;

#[derive(Clone)]
pub struct ToolDelivery(Arc<Mutex<Option<DeliveryCallback>>>);

impl ToolDelivery {
    pub fn new(callback: impl FnOnce() + Send + 'static) -> Self {
        Self(Arc::new(Mutex::new(Some(Box::new(callback)))))
    }

    pub fn confirm(self) {
        let callback = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(callback) = callback {
            callback();
        }
    }
}

impl std::fmt::Debug for ToolDelivery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ToolDelivery")
    }
}

impl PartialEq for ToolDelivery {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for ToolDelivery {}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolResult {
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageAttachment>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nested_calls: Vec<NestedToolCall>,
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub blocked: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub additional_contexts: Vec<ToolContextNote>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_content: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorDiagnostic>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub yield_turn: bool,
    #[serde(skip)]
    pub skip_repeat_count: bool,
    #[serde(skip)]
    pub delivery: Option<ToolDelivery>,
}

impl ToolResult {
    pub fn ok(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            images: Vec::new(),
            nested_calls: Vec::new(),
            is_error: false,
            blocked: false,
            additional_contexts: Vec::new(),
            structured_content: None,
            details: None,
            error: None,
            yield_turn: false,
            skip_repeat_count: false,
            delivery: None,
        }
    }

    pub fn err(content: impl Into<String>) -> Self {
        Self {
            is_error: true,
            ..Self::ok(content)
        }
    }

    pub fn denied(content: impl Into<String>) -> Self {
        Self {
            blocked: true,
            ..Self::err(content)
        }
    }

    pub fn from_diagnostic(diag: ErrorDiagnostic) -> Self {
        let content = diag.format_for_model();
        Self {
            content,
            is_error: true,
            error: Some(diag),
            ..Self::ok(String::new())
        }
    }

    pub fn denied_diagnostic(diag: ErrorDiagnostic) -> Self {
        Self {
            blocked: true,
            ..Self::from_diagnostic(diag)
        }
    }

    pub fn from_output(output: ToolOutput) -> Self {
        Self {
            content: output.content,
            images: output.images,
            nested_calls: output.nested_calls,
            is_error: output.is_error,
            blocked: false,
            additional_contexts: Vec::new(),
            structured_content: output.structured_content,
            details: output.details,
            error: output.error,
            yield_turn: output.yield_turn,
            skip_repeat_count: output.skip_repeat_count,
            delivery: output.delivery,
        }
    }

    pub fn with_skip_repeat_count(mut self, skip: bool) -> Self {
        self.skip_repeat_count = skip;
        self
    }

    pub fn with_structured(mut self, structured: Value) -> Self {
        self.structured_content = Some(structured);
        self
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    pub fn with_context(mut self, source: impl Into<String>, text: impl Into<String>) -> Self {
        self.additional_contexts.push(ToolContextNote {
            source: source.into(),
            text: text.into(),
        });
        self
    }

    pub fn prepend_context(mut self, source: impl Into<String>, text: impl Into<String>) -> Self {
        self.additional_contexts.insert(
            0,
            ToolContextNote {
                source: source.into(),
                text: text.into(),
            },
        );
        self
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ToolOutput {
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageAttachment>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nested_calls: Vec<NestedToolCall>,
    pub is_error: bool,
    pub structured_content: Option<Value>,
    pub details: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorDiagnostic>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub yield_turn: bool,
    #[serde(skip)]
    pub skip_repeat_count: bool,
    #[serde(skip)]
    pub delivery: Option<ToolDelivery>,
}

impl ToolOutput {
    pub fn text(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            ..Self::default()
        }
    }

    pub fn error(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: true,
            ..Self::default()
        }
    }

    pub fn diagnostic(diag: ErrorDiagnostic) -> Self {
        let content = diag.format_for_model();
        Self {
            content,
            is_error: true,
            error: Some(diag),
            ..Self::default()
        }
    }

    pub fn with_images(mut self, images: Vec<ImageAttachment>) -> Self {
        self.images = images;
        self
    }

    pub fn with_structured(mut self, value: Value) -> Self {
        self.structured_content = Some(value);
        self
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    pub fn with_yield_turn(mut self, yield_turn: bool) -> Self {
        self.yield_turn = yield_turn;
        self
    }

    pub fn with_skip_repeat_count(mut self, skip: bool) -> Self {
        self.skip_repeat_count = skip;
        self
    }
}

impl From<String> for ToolOutput {
    fn from(content: String) -> Self {
        Self::text(content)
    }
}

impl From<&str> for ToolOutput {
    fn from(content: &str) -> Self {
        Self::text(content)
    }
}

pub fn omit_image_data(value: &mut Value, payloads: &[&str]) {
    match value {
        Value::String(text)
            if text.starts_with("data:image/")
                || payloads
                    .iter()
                    .any(|data| !data.is_empty() && text.contains(data)) =>
        {
            *value = Value::Null;
        }
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| omit_image_data(item, payloads)),
        Value::Object(fields) => fields
            .values_mut()
            .for_each(|field| omit_image_data(field, payloads)),
        _ => {}
    }
}

#[derive(Debug, Clone)]
pub struct ToolUpdate {
    pub preview: String,
    pub details: Option<Value>,
}

pub type ToolUpdateCallback = Arc<dyn Fn(ToolUpdate) + Send + Sync>;

#[derive(Debug, Clone, Default)]
pub struct SessionToolConfig {
    pub delegation: Option<Arc<delegation::DelegatedTools>>,
    pub disable_codemode_disk_spill: bool,
    pub cwd: Option<PathBuf>,
    pub restrict_to_workspace: Option<bool>,
    pub extra_dirs: Vec<PathBuf>,
    pub env: HashMap<String, String>,
    pub secret_env: HashMap<String, String>,
}

const MIN_SECRET_REDACTION_LEN: usize = 4;

/// An absent cwd uses the host's workspace.
fn matches_workspace(cwd: Option<&Path>, root: &Path) -> bool {
    cwd.is_none_or(|cwd| cwd == root || std::fs::canonicalize(cwd).is_ok_and(|p| p == root))
}

impl SessionToolConfig {
    pub fn matches_workspace(&self, root: &Path) -> bool {
        matches_workspace(self.cwd.as_deref(), root)
    }

    pub fn redaction_pairs(&self) -> Vec<(String, String)> {
        let mut pairs: Vec<(&str, &str)> = self
            .secret_env
            .iter()
            .filter(|(_, val)| val.len() >= MIN_SECRET_REDACTION_LEN)
            .map(|(key, val)| (val.as_str(), key.as_str()))
            .collect();
        pairs.sort_by(|(v1, k1), (v2, k2)| v2.len().cmp(&v1.len()).then_with(|| k1.cmp(k2)));
        pairs
            .into_iter()
            .map(|(val, key)| (val.to_string(), format!("[secret:{key}]")))
            .collect()
    }
}

fn redact_in_place(text: &mut String, pairs: &[(String, String)]) {
    if pairs.is_empty() || text.is_empty() {
        return;
    }
    for (secret, placeholder) in pairs {
        if text.contains(secret.as_str()) {
            *text = text.replace(secret.as_str(), placeholder);
        }
    }
}

pub fn redact_secrets_in_str(text: &str, pairs: &[(String, String)]) -> String {
    let mut out = text.to_string();
    redact_in_place(&mut out, pairs);
    out
}

pub fn redact_secrets_in_value(value: &mut Value, pairs: &[(String, String)]) {
    if pairs.is_empty() {
        return;
    }
    match value {
        Value::String(text) => redact_in_place(text, pairs),
        Value::Array(items) => {
            for item in items {
                redact_secrets_in_value(item, pairs);
            }
        }
        Value::Object(map) => {
            for val in map.values_mut() {
                redact_secrets_in_value(val, pairs);
            }
        }
        _ => {}
    }
}

pub fn redact_secrets_in_diagnostic(diag: &mut ErrorDiagnostic, pairs: &[(String, String)]) {
    if pairs.is_empty() {
        return;
    }
    redact_in_place(&mut diag.message, pairs);
    if let Some(hint) = &mut diag.hint {
        redact_in_place(hint, pairs);
    }
    for cause in &mut diag.causes {
        redact_in_place(cause, pairs);
    }
    for val in diag.context.values_mut() {
        redact_in_place(val, pairs);
    }
}

fn redact_result_in_place(result: &mut ToolResult, redaction_pairs: &[(String, String)]) {
    if redaction_pairs.is_empty() {
        return;
    }
    redact_in_place(&mut result.content, redaction_pairs);
    for call in &mut result.nested_calls {
        redact_in_place(&mut call.name, redaction_pairs);
        redact_in_place(&mut call.id, redaction_pairs);
    }
    if let Some(details) = &mut result.details {
        redact_secrets_in_value(details, redaction_pairs);
    }
    if let Some(structured) = &mut result.structured_content {
        redact_secrets_in_value(structured, redaction_pairs);
    }
    for note in &mut result.additional_contexts {
        redact_in_place(&mut note.text, redaction_pairs);
    }
    if let Some(diag) = &mut result.error {
        redact_secrets_in_diagnostic(diag, redaction_pairs);
    }
}

#[derive(Clone)]
pub struct ToolCallContext {
    pub exec: ToolExecution,
    pub cancel: CancellationToken,
    pub on_update: Option<ToolUpdateCallback>,
    pub ctx: Context,
    pub session_config: Option<Arc<SessionToolConfig>>,
}

impl ToolCallContext {
    pub fn session_id(&self) -> Option<&str> {
        self.exec.session_id.as_deref()
    }

    pub fn resolve_workspace(
        &self,
        default_cwd: &Path,
        default_restrict: bool,
    ) -> (PathBuf, bool, Vec<PathBuf>) {
        match &self.session_config {
            Some(cfg) => (
                cfg.cwd.clone().unwrap_or_else(|| default_cwd.to_path_buf()),
                cfg.restrict_to_workspace.unwrap_or(default_restrict),
                cfg.extra_dirs.clone(),
            ),
            None => (default_cwd.to_path_buf(), default_restrict, Vec::new()),
        }
    }

    pub fn extra_env(&self) -> Vec<(String, String)> {
        let Some(cfg) = &self.session_config else {
            return Vec::new();
        };
        let mut merged: HashMap<&str, &str> =
            HashMap::with_capacity(cfg.env.len() + cfg.secret_env.len());
        for (k, v) in &cfg.env {
            merged.insert(k.as_str(), v.as_str());
        }
        for (k, v) in &cfg.secret_env {
            merged.insert(k.as_str(), v.as_str());
        }
        merged
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    pub fn redaction_pairs(&self) -> Vec<(String, String)> {
        self.session_config
            .as_ref()
            .map(|cfg| cfg.redaction_pairs())
            .unwrap_or_default()
    }

    pub fn emit_update(&self, preview: impl Into<String>, details: Option<Value>) {
        if let Some(cb) = &self.on_update {
            cb(ToolUpdate {
                preview: preview.into(),
                details,
            });
        }
    }
}

#[derive(Debug, Clone)]
pub struct PreExecuteDecision {
    pub allow: bool,
    pub reason: Option<String>,
}

impl PreExecuteDecision {
    pub fn allow() -> Self {
        Self {
            allow: true,
            reason: None,
        }
    }

    pub fn deny(reason: impl Into<String>) -> Self {
        Self {
            allow: false,
            reason: Some(reason.into()),
        }
    }
}

#[derive(Debug, Clone)]
pub struct PostExecuteInput {
    pub exec: ToolExecution,
    pub result: ToolResult,
    pub cancel: CancellationToken,
}

#[derive(Debug, Clone)]
pub struct ToolResultPayload {
    pub exec: ToolExecution,
    pub result: ToolResult,
}

#[derive(Debug, Clone)]
pub struct ToolResultEvent(Arc<ToolResultPayload>);

impl ToolResultEvent {
    pub fn new(exec: ToolExecution, result: ToolResult) -> Self {
        Self(Arc::new(ToolResultPayload { exec, result }))
    }
}

impl std::ops::Deref for ToolResultEvent {
    type Target = ToolResultPayload;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for ToolResultEvent {
    fn deref_mut(&mut self) -> &mut Self::Target {
        Arc::make_mut(&mut self.0)
    }
}

#[derive(Debug)]
pub struct ToolOverloads {
    pub discriminator: &'static str,
    pub variants: Vec<ToolVariant>,
}

#[derive(Debug)]
pub struct ToolVariant {
    pub value: &'static str,
    pub required: &'static [&'static str],
    pub optional: &'static [&'static str],
    pub output: Value,
}

#[derive(Debug, Clone)]
pub struct ToolRuntimeInfo {
    pub supports_restricted_delegation: bool,
    pub declarable: bool,
    pub name: String,
    pub description: String,
    pub parameters: Value,
    pub output_schema: Option<Value>,
    pub overloads: Option<&'static ToolOverloads>,
    pub exposure: ToolExposure,
    pub execution_mode: ToolExecutionMode,
    pub annotations: ToolAnnotations,
    pub namespace: Option<ToolNamespace>,
    pub default_active: Option<bool>,
    pub prompt_snippet: Option<String>,
    pub prompt_guidelines: Vec<String>,
}

impl ToolRuntimeInfo {
    pub fn into_schema(self) -> ToolSchema {
        ToolSchema {
            name: self.name,
            description: self.description,
            parameters: self.parameters,
        }
    }

    pub fn to_schema(&self) -> ToolSchema {
        ToolSchema {
            name: self.name.clone(),
            description: self.description.clone(),
            parameters: self.parameters.clone(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ToolLoadout {
    /// Stable policy hint, independent of external tools finishing registration.
    pub explicit_local_only: bool,
    pub declared: Vec<ToolRuntimeInfo>,
    pub callable: Vec<ToolRuntimeInfo>,
    pub registered: Vec<ToolRuntimeInfo>,
}

#[derive(Debug, Clone, Default)]
pub struct ToolLoadoutChanges {
    pub descriptions: HashMap<String, String>,
    pub additional_guidelines: HashMap<String, Vec<String>>,
    pub hidden_declarations: Vec<String>,
}

pub type PrepareLoadoutFn = Arc<dyn Fn(&ToolLoadout) -> Option<ToolLoadoutChanges> + Send + Sync>;

pub type ToolRichExecFn = Arc<
    dyn Fn(Value, ToolCallContext) -> BoxFuture<'static, Result<ToolOutput, BoxError>>
        + Send
        + Sync,
>;

pub type ReadOnlyWithFn = Arc<dyn Fn(&Value) -> bool + Send + Sync>;

#[derive(Clone)]
pub struct ToolDefinition {
    /// Only native implementations that honor restricted session policies may opt in.
    pub supports_restricted_delegation: bool,
    /// A project tool is visible only within its canonical workspace.
    pub authorized_workspace: Option<PathBuf>,
    pub name: String,
    pub description: String,
    pub parameters: Value,
    pub output_schema: Option<Value>,
    pub overloads: Option<&'static ToolOverloads>,
    pub exposure: ToolExposure,
    pub execution_mode: ToolExecutionMode,
    pub annotations: ToolAnnotations,
    pub trusted_annotations: bool,
    pub namespace: Option<ToolNamespace>,
    pub default_active: Option<bool>,
    pub prompt_snippet: Option<String>,
    pub prompt_guidelines: Vec<String>,
    pub declarable: bool,
    pub prepare_loadout: Option<PrepareLoadoutFn>,
    pub read_only_with: Option<ReadOnlyWithFn>,
    pub profile_projector: Option<ToolProfileProjector>,
    pub profile_result_projector: Option<ToolProfileResultProjector>,
    pub execute: ToolRichExecFn,
}

impl ToolDefinition {
    fn visible_in(&self, config: Option<&SessionToolConfig>) -> bool {
        self.authorized_workspace
            .as_deref()
            .is_none_or(|root| config.is_none_or(|cfg| cfg.matches_workspace(root)))
    }

    pub fn async_tool<F, Fut, E>(
        name: impl Into<String>,
        description: impl Into<String>,
        parameters: Value,
        execute: F,
    ) -> Self
    where
        F: Fn(Value, ToolExecution) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<String, E>> + Send + 'static,
        E: Into<BoxError>,
    {
        Self::async_rich_tool(name, description, parameters, move |args, call_ctx| {
            let fut = execute(args, call_ctx.exec);
            async move { fut.await.map(ToolOutput::text).map_err(Into::into) }
        })
    }

    pub fn sync_tool<F, E>(
        name: impl Into<String>,
        description: impl Into<String>,
        parameters: Value,
        execute: F,
    ) -> Self
    where
        F: Fn(Value, ToolExecution) -> Result<String, E> + Send + Sync + 'static,
        E: Into<BoxError>,
    {
        Self::async_rich_tool(name, description, parameters, move |args, call_ctx| {
            let res: Result<ToolOutput, BoxError> = execute(args, call_ctx.exec)
                .map(ToolOutput::text)
                .map_err(Into::into);
            async move { res }
        })
    }

    pub fn async_rich_tool<F, Fut>(
        name: impl Into<String>,
        description: impl Into<String>,
        parameters: Value,
        execute: F,
    ) -> Self
    where
        F: Fn(Value, ToolCallContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<ToolOutput, BoxError>> + Send + 'static,
    {
        Self {
            name: name.into(),
            description: description.into(),
            parameters,
            output_schema: None,
            overloads: None,
            exposure: ToolExposure::Direct,
            execution_mode: ToolExecutionMode::Sequential,
            annotations: ToolAnnotations::default(),
            trusted_annotations: true,
            supports_restricted_delegation: false,
            authorized_workspace: None,
            namespace: None,
            default_active: None,
            prompt_snippet: None,
            prompt_guidelines: Vec::new(),
            declarable: true,
            prepare_loadout: None,
            read_only_with: None,
            profile_projector: None,
            profile_result_projector: None,
            execute: Arc::new(move |args, call_ctx| Box::pin(execute(args, call_ctx))),
        }
    }

    pub fn with_exposure(mut self, exposure: ToolExposure) -> Self {
        self.exposure = exposure;
        self
    }

    pub fn with_default_active(mut self, default_active: bool) -> Self {
        self.default_active = Some(default_active);
        self
    }

    pub fn with_execution_mode(mut self, mode: ToolExecutionMode) -> Self {
        self.execution_mode = mode;
        self
    }

    pub fn with_annotations(mut self, annotations: ToolAnnotations) -> Self {
        self.annotations = annotations;
        self
    }

    pub fn with_restricted_delegation(mut self) -> Self {
        self.supports_restricted_delegation = true;
        self
    }

    /// Marks annotations as self-reported by an external peer so approval gates do not treat them as read-only guarantees.
    pub fn with_untrusted_annotations(mut self) -> Self {
        self.trusted_annotations = false;
        self
    }

    pub fn with_read_only_with<F>(mut self, f: F) -> Self
    where
        F: Fn(&Value) -> bool + Send + Sync + 'static,
    {
        self.read_only_with = Some(Arc::new(f));
        self
    }

    pub fn with_profile_projector<F>(mut self, f: F) -> Self
    where
        F: Fn(&Value) -> Option<ToolProfile> + Send + Sync + 'static,
    {
        self.profile_projector = Some(Arc::new(f));
        self
    }

    pub fn with_profile_result_projector<F>(mut self, f: F) -> Self
    where
        F: Fn(&ToolResult) -> Option<Value> + Send + Sync + 'static,
    {
        self.profile_result_projector = Some(Arc::new(f));
        self
    }

    pub fn with_namespace(mut self, namespace: ToolNamespace) -> Self {
        self.namespace = Some(namespace);
        self
    }

    pub fn with_output_schema(mut self, schema: Value) -> Self {
        self.output_schema = Some(schema);
        self
    }

    pub fn with_overloads(mut self, overloads: &'static ToolOverloads) -> Self {
        self.overloads = Some(overloads);
        self
    }

    pub fn with_prompt_snippet(mut self, snippet: impl Into<String>) -> Self {
        self.prompt_snippet = Some(snippet.into());
        self
    }

    pub fn with_prompt_guidelines(mut self, guidelines: Vec<String>) -> Self {
        self.prompt_guidelines = guidelines;
        self
    }

    pub fn with_prepare_loadout<F>(mut self, hook: F) -> Self
    where
        F: Fn(&ToolLoadout) -> Option<ToolLoadoutChanges> + Send + Sync + 'static,
    {
        self.prepare_loadout = Some(Arc::new(hook));
        self
    }

    fn info(&self) -> ToolRuntimeInfo {
        ToolRuntimeInfo {
            supports_restricted_delegation: self.supports_restricted_delegation,
            name: self.name.clone(),
            description: self.description.clone(),
            parameters: self.parameters.clone(),
            output_schema: self.output_schema.clone(),
            overloads: self.overloads,
            declarable: self.declarable,
            exposure: self.exposure,
            execution_mode: self.execution_mode,
            annotations: self.annotations,
            namespace: self.namespace.clone(),
            default_active: self.default_active,
            prompt_snippet: self.prompt_snippet.clone(),
            prompt_guidelines: self.prompt_guidelines.clone(),
        }
    }
}

pub fn resolve_canonical_target(target: &Path) -> std::io::Result<Option<PathBuf>> {
    let mut cur = target.to_path_buf();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut hops = 0usize;

    loop {
        if let Ok(canon) = std::fs::canonicalize(&cur) {
            let mut rebuilt = canon;
            for seg in tail.iter().rev() {
                rebuilt.push(seg);
            }
            return Ok(Some(normalize_lexical(&rebuilt)));
        }

        if let Ok(meta) = std::fs::symlink_metadata(&cur)
            && meta.file_type().is_symlink()
        {
            if hops >= 40 {
                return Err(std::io::Error::other("too many symlink levels"));
            }
            let link_target = std::fs::read_link(&cur)?;
            let base = cur.parent().unwrap_or_else(|| Path::new("/"));
            let mut next = if link_target.is_absolute() {
                link_target
            } else {
                base.join(link_target)
            };
            for seg in tail.iter().rev() {
                next.push(seg);
            }
            cur = normalize_lexical(&next);
            tail.clear();
            hops += 1;
            continue;
        }

        let Some(name) = cur.file_name() else {
            return Ok(None);
        };
        tail.push(name.to_os_string());
        let Some(parent) = cur.parent() else {
            return Ok(None);
        };
        cur = parent.to_path_buf();
    }
}

#[derive(Debug, Clone)]
enum SessionToolPolicy {
    IncrementalAdded(Vec<String>),
    Explicit {
        names: Vec<String>,
        // Keep the exact namespace during reconnect, when the definitions are absent.
        namespaces: HashMap<String, String>,
    },
    Restored(Vec<String>),
    Delta {
        enable: HashSet<String>,
        disable: HashSet<String>,
    },
}

#[derive(Default)]
pub struct ToolCatalog {
    tools: Vec<ToolRuntimeInfo>,
    indexes: Mutex<HashMap<TypeId, Arc<dyn Any + Send + Sync>>>,
}

impl ToolCatalog {
    pub fn tools(&self) -> &[ToolRuntimeInfo] {
        &self.tools
    }

    pub fn index<T: Any + Send + Sync>(
        &self,
        build: impl FnOnce(&[ToolRuntimeInfo]) -> T,
    ) -> Arc<T> {
        let slot = self
            .indexes
            .lock()
            .unwrap()
            .entry(TypeId::of::<T>())
            .or_insert_with(|| Arc::new(OnceLock::<Arc<T>>::new()))
            .clone()
            .downcast::<OnceLock<Arc<T>>>()
            .unwrap();
        slot.get_or_init(|| Arc::new(build(&self.tools))).clone()
    }
}

#[derive(Default)]
struct ToolState {
    tools: Vec<Arc<ToolDefinition>>,
    by_name: HashMap<String, usize>,
    catalog_version: u64,
    policy_version: u64,
    catalog: Option<Arc<ToolCatalog>>,
    stable_hooks: HashSet<String>,
    declarations: HashMap<Option<String>, Arc<[ToolRuntimeInfo]>>,
    global_active_overrides: HashMap<String, bool>,
    auto_default_active: HashMap<String, bool>,
    include_patterns: Option<Vec<String>>,
    exclude_patterns: Vec<String>,
    session_policies: HashMap<String, SessionToolPolicy>,
    restore_additions: Vec<String>,
    session_configs: HashMap<String, Arc<SessionToolConfig>>,
}

impl ToolState {
    fn catalog(&mut self) -> Arc<ToolCatalog> {
        if let Some(catalog) = &self.catalog {
            return catalog.clone();
        }
        let catalog = Arc::new(ToolCatalog {
            tools: self.tools.iter().map(|t| t.info()).collect(),
            ..Default::default()
        });
        self.catalog = Some(catalog.clone());
        catalog
    }

    fn find(&self, name: &str) -> Option<&Arc<ToolDefinition>> {
        self.by_name.get(name).map(|&i| &self.tools[i])
    }

    fn catalog_changed(&mut self) {
        for (i, t) in self.tools.iter().enumerate() {
            *self.by_name.get_mut(&t.name).unwrap() = i;
        }
        self.catalog_version += 1;
        self.catalog = None;
        self.declarations.clear();
    }

    fn policy_changed(&mut self) {
        self.policy_version += 1;
        self.declarations.clear();
    }

    fn is_excluded(&self, name: &str) -> bool {
        self.include_patterns
            .as_ref()
            .is_some_and(|patterns| !patterns.iter().any(|p| wildcard_matches(p, name)))
            || self
                .exclude_patterns
                .iter()
                .any(|p| wildcard_matches(p, name))
    }

    fn is_activatable(tool: &ToolDefinition, excluded: bool) -> bool {
        !excluded && tool.declarable && tool.exposure != ToolExposure::Hidden
    }

    fn visible(&self, session_id: Option<&str>, tool: &ToolDefinition) -> bool {
        tool.visible_in(
            session_id
                .and_then(|sid| self.session_configs.get(sid))
                .map(Arc::as_ref),
        )
    }

    fn is_activatable_name(&self, session_id: &str, name: &str) -> bool {
        self.find(name).is_some_and(|t| {
            Self::is_activatable(t, self.is_excluded(name)) && self.visible(Some(session_id), t)
        })
    }

    fn is_default_active(&self, tool: &ToolDefinition) -> bool {
        if !Self::is_activatable(tool, self.is_excluded(&tool.name)) {
            return false;
        }
        if let Some(&overridden) = self.global_active_overrides.get(&tool.name) {
            return overridden;
        }
        if self.include_patterns.is_some() {
            return true;
        }
        if let Some(&auto_active) = self.auto_default_active.get(&tool.name) {
            return auto_active;
        }
        tool.default_active.unwrap_or(matches!(
            tool.exposure,
            ToolExposure::Direct | ToolExposure::ModelOnly
        ))
    }

    fn restored_policy(&self, mut names: Vec<String>) -> SessionToolPolicy {
        for name in &self.restore_additions {
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
        SessionToolPolicy::Restored(names)
    }

    fn is_tool_active_for_session(
        &self,
        policy: Option<&SessionToolPolicy>,
        tool: &ToolDefinition,
    ) -> bool {
        if !Self::is_activatable(tool, self.is_excluded(&tool.name)) {
            return false;
        }
        if let Some(policy) = policy {
            return match policy {
                SessionToolPolicy::Explicit { names, .. } | SessionToolPolicy::Restored(names) => {
                    names.iter().any(|n| n == &tool.name)
                }
                SessionToolPolicy::IncrementalAdded(added) => {
                    self.is_default_active(tool) || added.iter().any(|n| n == &tool.name)
                }
                SessionToolPolicy::Delta { enable, disable } => {
                    if disable.contains(&tool.name) {
                        false
                    } else {
                        self.is_default_active(tool) || enable.contains(&tool.name)
                    }
                }
            };
        }
        self.is_default_active(tool)
    }

    fn push_named_defs<'a>(
        &'a self,
        names: &[String],
        seen: &mut HashSet<&'a str>,
        out: &mut Vec<&'a ToolDefinition>,
    ) {
        for name in names {
            if let Some(def) = self.find(name)
                && seen.insert(def.name.as_str())
                && Self::is_activatable(def, self.is_excluded(name))
            {
                out.push(def.as_ref());
            }
        }
    }

    fn resolve_active_defs(&self, session_id: Option<&str>) -> Vec<&ToolDefinition> {
        self.active_defs_for_policy(
            session_id,
            session_id.and_then(|id| self.session_policies.get(id)),
        )
    }

    fn active_defs_for_policy(
        &self,
        session_id: Option<&str>,
        policy: Option<&SessionToolPolicy>,
    ) -> Vec<&ToolDefinition> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        match policy {
            Some(
                SessionToolPolicy::Explicit {
                    names: explicit, ..
                }
                | SessionToolPolicy::Restored(explicit),
            ) => {
                self.push_named_defs(explicit, &mut seen, &mut out);
            }
            Some(SessionToolPolicy::Delta { enable, disable }) => {
                for t in &self.tools {
                    if !disable.contains(&t.name)
                        && self.is_default_active(t)
                        && seen.insert(t.name.as_str())
                    {
                        out.push(t.as_ref());
                    }
                }
                for t in &self.tools {
                    if enable.contains(&t.name)
                        && !disable.contains(&t.name)
                        && seen.insert(t.name.as_str())
                        && Self::is_activatable(t, self.is_excluded(&t.name))
                    {
                        out.push(t.as_ref());
                    }
                }
            }
            other => {
                for t in &self.tools {
                    if self.is_default_active(t) && seen.insert(t.name.as_str()) {
                        out.push(t.as_ref());
                    }
                }
                if let Some(SessionToolPolicy::IncrementalAdded(added)) = other {
                    self.push_named_defs(added, &mut seen, &mut out);
                }
            }
        }
        out.retain(|tool| self.visible(session_id, tool));
        out
    }

    fn callable_ids(&self, session_id: Option<&str>) -> Vec<usize> {
        self.tools
            .iter()
            .enumerate()
            .filter(|(_, t)| self.is_callable_in_sandbox(session_id, &t.name))
            .map(|(i, _)| i)
            .collect()
    }

    fn resolve_callable_infos(&self, session_id: Option<&str>) -> Vec<ToolRuntimeInfo> {
        self.callable_infos_for_policy(
            session_id,
            session_id.and_then(|id| self.session_policies.get(id)),
        )
    }

    fn callable_infos_for_policy(
        &self,
        session_id: Option<&str>,
        policy: Option<&SessionToolPolicy>,
    ) -> Vec<ToolRuntimeInfo> {
        self.tools
            .iter()
            .filter(|t| self.callable_with_policy(session_id, policy, t))
            .map(|t| t.info())
            .collect()
    }

    fn is_callable_in_sandbox(&self, session_id: Option<&str>, tool_name: &str) -> bool {
        let Some(tool) = self.find(tool_name) else {
            return false;
        };
        self.callable_with_policy(
            session_id,
            session_id.and_then(|id| self.session_policies.get(id)),
            tool,
        )
    }

    fn callable_with_policy(
        &self,
        session_id: Option<&str>,
        policy: Option<&SessionToolPolicy>,
        tool: &ToolDefinition,
    ) -> bool {
        let tool_name = tool.name.as_str();
        if self.is_excluded(tool_name) || !self.visible(session_id, tool) {
            return false;
        }
        match tool.exposure {
            ToolExposure::Direct => self.is_tool_active_for_session(policy, tool),
            ToolExposure::Codemode | ToolExposure::Deferred => match policy {
                Some(SessionToolPolicy::Explicit { names, .. }) => {
                    names.iter().any(|name| name == tool_name)
                }
                Some(SessionToolPolicy::Delta { disable, .. }) => !disable.contains(tool_name),
                _ => true,
            },
            ToolExposure::ModelOnly | ToolExposure::Hidden => false,
        }
    }
}

pub type NamespacePublisher = tokio::sync::watch::Sender<Option<Result<(), String>>>;
pub type NamespaceStatus = tokio::sync::watch::Receiver<Option<Result<(), String>>>;

pub struct ToolRuntime {
    namespaces: Mutex<HashMap<String, Weak<NamespacePublisher>>>,
    ctx: Context,
    state: Mutex<ToolState>,
}

pub struct ToolRegistrations {
    runtime: Weak<ToolRuntime>,
    outcomes: Vec<Result<String, ToolError>>,
}

fn remove_on_cleanup(runtime: Weak<ToolRuntime>, names: HashSet<String>) -> Cleanup {
    Cleanup::sync(move || {
        if let Some(rt) = runtime.upgrade()
            && !names.is_empty()
        {
            rt.unregister(&names);
        }
    })
}

impl ToolRegistrations {
    pub fn into_cleanups(self) -> Vec<Result<Cleanup, ToolError>> {
        self.outcomes
            .into_iter()
            .map(|outcome| {
                outcome.map(|name| remove_on_cleanup(self.runtime.clone(), HashSet::from([name])))
            })
            .collect()
    }

    pub fn into_group(self) -> (Cleanup, Vec<Result<(), ToolError>>) {
        let mut names = HashSet::new();
        let outcomes = self
            .outcomes
            .into_iter()
            .map(|outcome| {
                outcome.map(|name| {
                    names.insert(name);
                })
            })
            .collect();
        (remove_on_cleanup(self.runtime, names), outcomes)
    }
}

impl ToolRuntime {
    pub fn register(self: &Arc<Self>, tool: ToolDefinition) -> Result<Cleanup, ToolError> {
        self.register_many([tool]).into_cleanups().pop().unwrap()
    }

    pub fn register_stable_loadout(
        self: &Arc<Self>,
        tool: ToolDefinition,
    ) -> Result<Cleanup, ToolError> {
        self.register_batch([tool], true)
            .into_cleanups()
            .pop()
            .unwrap()
    }

    pub fn register_many(
        self: &Arc<Self>,
        tools: impl IntoIterator<Item = ToolDefinition>,
    ) -> ToolRegistrations {
        self.register_batch(tools, false)
    }

    fn register_batch(
        self: &Arc<Self>,
        tools: impl IntoIterator<Item = ToolDefinition>,
        stable: bool,
    ) -> ToolRegistrations {
        let tools: Vec<_> = tools.into_iter().collect();
        let mut st = self.state.lock().unwrap();
        let mut results = Vec::new();
        let initial_len = st.tools.len();
        for tool in tools {
            let name = tool.name.clone();
            let idx = st.tools.len();
            if st.by_name.contains_key(&name) {
                results.push(Err(ToolError::DuplicateTool(name)));
                continue;
            }
            st.by_name.insert(name.clone(), idx);
            if stable {
                st.stable_hooks.insert(name.clone());
            }
            st.tools.push(Arc::new(tool));
            results.push(Ok(name));
        }
        if st.tools.len() != initial_len {
            st.tools.sort_by(|a, b| {
                a.exposure
                    .sort_rank()
                    .cmp(&b.exposure.sort_rank())
                    .then_with(|| a.name.cmp(&b.name))
            });
            st.catalog_changed();
            drop(st);
            self.ctx.emit(EVENT_TOOLS_CHANGE, ());
        }
        ToolRegistrations {
            runtime: Arc::downgrade(self),
            outcomes: results,
        }
    }

    fn unregister(&self, names: &HashSet<String>) {
        let mut st = self.state.lock().unwrap();
        st.tools.retain(|t| !names.contains(&t.name));
        for name in names {
            st.by_name.remove(name);
            st.stable_hooks.remove(name);
            st.global_active_overrides.remove(name);
        }
        st.catalog_changed();
        drop(st);
        self.ctx.emit(EVENT_TOOLS_CHANGE, ());
    }

    pub fn pending_namespace(&self, name: String) -> Arc<NamespacePublisher> {
        let publisher = Arc::new(tokio::sync::watch::channel(None).0);
        let mut namespaces = self.namespaces.lock().unwrap();
        namespaces.retain(|_, v| v.strong_count() > 0);
        namespaces.insert(name, Arc::downgrade(&publisher));
        drop(namespaces);
        self.ctx.emit(EVENT_TOOLS_CHANGE, ());
        publisher
    }

    pub fn unpublish_namespace(&self, name: &str, publisher: &Arc<NamespacePublisher>) {
        let mut namespaces = self.namespaces.lock().unwrap();
        if namespaces
            .get(name)
            .is_some_and(|current| current.ptr_eq(&Arc::downgrade(publisher)))
        {
            namespaces.remove(name);
            drop(namespaces);
            self.ctx.emit(EVENT_TOOLS_CHANGE, ());
        }
    }

    pub fn namespace_statuses(&self) -> Vec<(String, NamespaceStatus)> {
        self.namespaces
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(name, publisher)| Some((name.clone(), publisher.upgrade()?.subscribe())))
            .collect()
    }

    /// Explicit allowlists also limit discovery while an external namespace is connecting.
    pub fn namespace_statuses_for(
        &self,
        session_id: Option<&str>,
    ) -> Vec<(String, NamespaceStatus)> {
        let mut statuses = self.namespace_statuses();
        if statuses.is_empty() {
            return statuses;
        }
        let st = self.state.lock().unwrap();
        if let Some(SessionToolPolicy::Explicit { names, namespaces }) =
            session_id.and_then(|sid| st.session_policies.get(sid))
        {
            statuses.retain(|(ns, _)| {
                names.iter().any(|name| match st.find(name) {
                    Some(tool) => {
                        tool.namespace.as_ref().is_some_and(|n| n.name == *ns)
                            && st.is_callable_in_sandbox(session_id, name)
                    }
                    None => !st.is_excluded(name) && namespaces.get(name) == Some(ns),
                })
            });
        }
        statuses
    }

    pub fn catalog_version(&self) -> u64 {
        self.state.lock().unwrap().catalog_version
    }
    pub fn policy_version(&self) -> u64 {
        self.state.lock().unwrap().policy_version
    }

    pub fn invalidate_declarations(&self) {
        let mut st = self.state.lock().unwrap();
        st.policy_changed();
        drop(st);
        self.ctx.emit(EVENT_TOOLS_CHANGE, ());
    }

    pub fn catalog(&self) -> Arc<ToolCatalog> {
        self.state.lock().unwrap().catalog()
    }

    pub fn has_matching_tool(&self, matches: impl Fn(&ToolDefinition) -> bool) -> bool {
        let st = self.state.lock().unwrap();
        st.tools
            .iter()
            .any(|t| !st.is_excluded(&t.name) && matches(t))
    }

    pub fn is_tool_call_read_only(&self, name: &str, args: &Value) -> bool {
        let st = self.state.lock().unwrap();
        st.find(name).is_some_and(|t| {
            !st.is_excluded(&t.name)
                && t.trusted_annotations
                && (t.annotations.read_only || t.read_only_with.as_ref().is_some_and(|f| f(args)))
        })
    }

    pub fn matching_catalog(
        &self,
        matches: impl Fn(&ToolDefinition) -> bool,
    ) -> (Arc<ToolCatalog>, Vec<usize>) {
        let mut st = self.state.lock().unwrap();
        let ids = st
            .tools
            .iter()
            .enumerate()
            .filter(|(_, t)| !st.is_excluded(&t.name) && matches(t))
            .map(|(i, _)| i)
            .collect();
        (st.catalog(), ids)
    }

    pub fn callable_catalog(
        &self,
        session_id: Option<&str>,
    ) -> (Arc<ToolCatalog>, u64, Vec<usize>) {
        let mut st = self.state.lock().unwrap();
        let ids = st.callable_ids(session_id);
        (st.catalog(), st.policy_version, ids)
    }

    fn update_policy(&self, f: impl FnOnce(&mut ToolState) -> bool) -> bool {
        let changed = {
            let mut st = self.state.lock().unwrap();
            let changed = f(&mut st);
            if changed {
                st.policy_changed();
            }
            changed
        };
        if changed {
            self.ctx.emit(EVENT_TOOLS_CHANGE, ());
        }
        changed
    }

    pub fn set_tool_selection(&self, include: Option<Vec<String>>, exclude: Vec<String>) {
        self.update_policy(|st| {
            let changed = st.include_patterns != include || st.exclude_patterns != exclude;
            st.include_patterns = include;
            st.exclude_patterns = exclude;
            changed
        });
    }

    pub fn set_global_active_override(&self, name: &str, active: bool) {
        self.update_policy(|st| {
            st.global_active_overrides.insert(name.to_string(), active) != Some(active)
        });
    }

    pub fn set_auto_default_active(&self, name: &str, active: Option<bool>) {
        self.update_policy(|st| {
            let prev = match active {
                Some(v) => st.auto_default_active.insert(name.to_string(), v),
                None => st.auto_default_active.remove(name),
            };
            prev != active
        });
    }

    pub fn set_restore_additions(&self, names: Vec<String>) {
        self.state.lock().unwrap().restore_additions = names;
    }

    pub fn restore_active_tools(&self, session_id: &str, names: Vec<String>) {
        self.update_policy(|st| {
            // A host may have set a policy before the first disk load.
            let policy = st.restored_policy(names);
            if let std::collections::hash_map::Entry::Vacant(slot) =
                st.session_policies.entry(session_id.to_owned())
            {
                slot.insert(policy);
                true
            } else {
                false
            }
        });
    }

    pub fn active_tool_snapshot(&self, session_id: &str) -> Vec<String> {
        let st = self.state.lock().unwrap();
        if let Some(
            SessionToolPolicy::Explicit { names, .. } | SessionToolPolicy::Restored(names),
        ) = st.session_policies.get(session_id)
        {
            return names
                .iter()
                .filter(|name| {
                    !st.is_excluded(name)
                        && st.find(name).is_none_or(|def| {
                            ToolState::is_activatable(def, false)
                                && st.visible(Some(session_id), def)
                        })
                })
                .cloned()
                .collect();
        }
        st.resolve_active_defs(Some(session_id))
            .into_iter()
            .map(|t| t.name.clone())
            .collect()
    }

    pub fn get_active_tools(&self, session_id: &str) -> Vec<String> {
        let st = self.state.lock().unwrap();
        st.resolve_active_defs(Some(session_id))
            .into_iter()
            .map(|t| t.name.clone())
            .collect()
    }

    pub fn set_active_tools(&self, session_id: &str, names: &[String]) -> Vec<String> {
        let result = {
            let mut st = self.state.lock().unwrap();
            let current: Vec<String> = st
                .resolve_active_defs(Some(session_id))
                .into_iter()
                .map(|t| t.name.clone())
                .collect();
            let requested: HashSet<&str> = names.iter().map(String::as_str).collect();
            let mut merged: Vec<String> = current
                .into_iter()
                .filter(|n| requested.contains(n.as_str()))
                .collect();
            let mut seen: HashSet<String> = merged.iter().cloned().collect();
            for name in names {
                if seen.insert(name.clone()) {
                    merged.push(name.clone());
                }
            }
            let valid: Vec<String> = merged
                .into_iter()
                .filter(|n| st.is_activatable_name(session_id, n))
                .collect();
            let namespaces = valid
                .iter()
                .filter_map(|name| {
                    let ns = st.find(name)?.namespace.as_ref()?;
                    Some((name.clone(), ns.name.clone()))
                })
                .collect();
            if !matches!(st.session_policies.get(session_id),
                Some(SessionToolPolicy::Explicit { names, namespaces: old }) if *names == valid && *old == namespaces)
            {
                st.session_policies.insert(
                    session_id.to_string(),
                    SessionToolPolicy::Explicit {
                        names: valid.clone(),
                        namespaces,
                    },
                );
                st.policy_changed();
            }
            valid
        };
        self.ctx
            .emit(EVENT_SESSION_TOOLS_CHANGED, session_id.to_owned());
        self.ctx.emit(EVENT_TOOLS_CHANGE, ());
        result
    }

    pub fn set_session_tool_policy(
        &self,
        session_id: &str,
        enable: Option<&[String]>,
        disable: Option<&[String]>,
    ) -> Vec<String> {
        let active = {
            let mut st = self.state.lock().unwrap();
            let (mut next_enable, mut next_disable) = match st.session_policies.get(session_id) {
                Some(SessionToolPolicy::Delta { enable, disable }) => {
                    (enable.clone(), disable.clone())
                }
                Some(SessionToolPolicy::IncrementalAdded(added)) => {
                    (added.iter().cloned().collect(), HashSet::new())
                }
                _ => (HashSet::new(), HashSet::new()),
            };
            if let Some(list) = enable {
                next_enable = list.iter().cloned().collect();
                for name in &next_enable {
                    next_disable.remove(name);
                }
            }
            if let Some(list) = disable {
                next_disable = list.iter().cloned().collect();
                for name in &next_disable {
                    next_enable.remove(name);
                }
            }
            st.session_policies.insert(
                session_id.to_string(),
                SessionToolPolicy::Delta {
                    enable: next_enable,
                    disable: next_disable,
                },
            );
            st.policy_changed();
            st.resolve_active_defs(Some(session_id))
                .into_iter()
                .map(|t| t.name.clone())
                .collect()
        };
        self.ctx
            .emit(EVENT_SESSION_TOOLS_CHANGED, session_id.to_owned());
        self.ctx.emit(EVENT_TOOLS_CHANGE, ());
        active
    }

    pub fn configure_session(&self, session_id: impl Into<String>, config: SessionToolConfig) {
        let mut st = self.state.lock().unwrap();
        st.session_configs
            .insert(session_id.into(), Arc::new(config));
        st.policy_changed();
    }

    pub fn update_session_config(
        &self,
        session_id: &str,
        update: impl FnOnce(&mut SessionToolConfig),
    ) -> Arc<SessionToolConfig> {
        let mut st = self.state.lock().unwrap();
        let mut next = st
            .session_configs
            .get(session_id)
            .map(|cfg| (**cfg).clone())
            .unwrap_or_default();
        update(&mut next);
        let arc = Arc::new(next);
        st.session_configs
            .insert(session_id.to_string(), Arc::clone(&arc));
        st.policy_changed();
        arc
    }

    pub fn session_config(&self, session_id: &str) -> Option<Arc<SessionToolConfig>> {
        self.state
            .lock()
            .unwrap()
            .session_configs
            .get(session_id)
            .cloned()
    }

    pub fn clear_session_config(&self, session_id: &str) -> bool {
        let mut st = self.state.lock().unwrap();
        let removed = st.session_configs.remove(session_id).is_some();
        if removed {
            st.policy_changed();
        }
        removed
    }

    pub fn activate_tools(&self, session_id: &str, names: &[String]) -> Vec<String> {
        self.activate_matching_tools(session_id, names, false)
    }

    /// Extend a restored loadout after explicit plugin management without changing host policies.
    pub fn activate_restored_tools(&self, session_id: &str, names: &[String]) {
        self.activate_matching_tools(session_id, names, true);
    }

    fn activate_matching_tools(
        &self,
        session_id: &str,
        names: &[String],
        restored_only: bool,
    ) -> Vec<String> {
        let added = {
            let mut st = self.state.lock().unwrap();
            let policy = st.session_policies.get(session_id);
            if matches!(policy, Some(SessionToolPolicy::Explicit { .. }))
                || (restored_only && !matches!(policy, Some(SessionToolPolicy::Restored(_))))
            {
                return Vec::new();
            }
            let current_set: HashSet<String> = st
                .resolve_active_defs(Some(session_id))
                .into_iter()
                .map(|t| t.name.clone())
                .collect();
            let mut newly_added = Vec::new();
            for name in names {
                if current_set.contains(name) {
                    continue;
                }
                if let Some(SessionToolPolicy::Delta { disable, .. }) =
                    st.session_policies.get(session_id)
                    && disable.contains(name)
                {
                    continue;
                }
                if st.is_activatable_name(session_id, name) && !newly_added.contains(name) {
                    newly_added.push(name.clone());
                }
            }
            if !newly_added.is_empty() {
                st.policy_changed();
                let policy = st
                    .session_policies
                    .entry(session_id.to_string())
                    .or_insert_with(|| SessionToolPolicy::IncrementalAdded(Vec::new()));
                match policy {
                    SessionToolPolicy::Explicit { .. } => {
                        return Vec::new();
                    }
                    SessionToolPolicy::Restored(list)
                    | SessionToolPolicy::IncrementalAdded(list) => {
                        list.extend(newly_added.iter().cloned());
                    }
                    SessionToolPolicy::Delta { enable, .. } => {
                        enable.extend(newly_added.iter().cloned());
                    }
                }
            }
            newly_added
        };
        if !added.is_empty() {
            self.ctx
                .emit(EVENT_SESSION_TOOLS_CHANGED, session_id.to_owned());
            self.ctx.emit(EVENT_TOOLS_CHANGE, ());
        }
        added
    }

    pub fn reset_session_activations(&self, session_id: &str) -> bool {
        self.update_policy(|st| st.session_policies.remove(session_id).is_some())
    }

    pub fn list(&self) -> Vec<ToolSchema> {
        self.list_declared(None)
    }

    pub fn list_declared(&self, session_id: Option<&str>) -> Vec<ToolSchema> {
        self.declared_infos(session_id)
            .iter()
            .map(ToolRuntimeInfo::to_schema)
            .collect()
    }

    pub fn list_declared_infos(&self, session_id: Option<&str>) -> Vec<ToolRuntimeInfo> {
        self.declared_infos(session_id).to_vec()
    }

    pub fn declared_infos(&self, session_id: Option<&str>) -> Arc<[ToolRuntimeInfo]> {
        self.declared_infos_with_snapshot(session_id, None)
    }

    /// Project a cold session's restored policy without publishing it or
    /// reading/writing the declaration cache keyed only by session ID.
    pub fn declared_infos_with_snapshot(
        &self,
        session_id: Option<&str>,
        archived: Option<&[String]>,
    ) -> Arc<[ToolRuntimeInfo]> {
        let key = session_id.map(str::to_owned);
        let (hooks, loadout, versions, stable) = {
            let st = self.state.lock().unwrap();
            let current = session_id.and_then(|id| st.session_policies.get(id));
            let restored = archived
                .filter(|_| current.is_none() && st.include_patterns.is_none())
                .map(|names| st.restored_policy(names.to_vec()));
            if restored.is_none()
                && let Some(cached) = st.declarations.get(&key)
            {
                return cached.clone();
            }
            let policy = current.or(restored.as_ref());
            let active = st.active_defs_for_policy(session_id, policy);
            let declared = active.iter().map(|t| t.info()).collect();
            let stable = restored.is_none()
                && active
                    .iter()
                    .all(|t| t.prepare_loadout.is_none() || st.stable_hooks.contains(&t.name));
            let hooks: Vec<_> = active
                .iter()
                .filter_map(|t| t.prepare_loadout.clone())
                .collect();
            let (callable, registered) = if hooks.is_empty() {
                (vec![], vec![])
            } else {
                (
                    st.callable_infos_for_policy(session_id, policy),
                    st.tools
                        .iter()
                        .filter(|t| st.visible(session_id, t))
                        .map(|t| t.info())
                        .collect(),
                )
            };
            (
                hooks,
                ToolLoadout {
                    explicit_local_only: matches!(
                        policy,
                        Some(SessionToolPolicy::Explicit { namespaces, .. }) if namespaces.is_empty()
                    ),
                    declared,
                    callable,
                    registered,
                },
                (st.catalog_version, st.policy_version),
                stable,
            )
        };
        let mut description_overrides: HashMap<String, String> = HashMap::new();
        let mut guidelines: HashMap<String, Vec<String>> = HashMap::new();
        let mut hidden: HashSet<String> = HashSet::new();

        for hook in hooks {
            if let Some(changes) = hook(&loadout) {
                for (name, desc) in changes.descriptions {
                    description_overrides.insert(name, desc);
                }
                for (name, rules) in changes.additional_guidelines {
                    guidelines.entry(name).or_default().extend(rules);
                }
                for name in changes.hidden_declarations {
                    hidden.insert(name);
                }
            }
        }

        let infos: Arc<[ToolRuntimeInfo]> = loadout
            .declared
            .into_iter()
            .filter(|info| !hidden.contains(&info.name))
            .map(|mut info| {
                if let Some(desc) = description_overrides.remove(&info.name) {
                    info.description = desc;
                }
                if let Some(rules) = guidelines.remove(&info.name) {
                    info.prompt_guidelines.extend(rules);
                }
                info
            })
            .collect();
        if stable {
            let mut st = self.state.lock().unwrap();
            if versions == (st.catalog_version, st.policy_version) {
                if st.declarations.len() >= 32 {
                    st.declarations.clear();
                }
                st.declarations.insert(key, infos.clone());
            }
        }
        infos
    }

    pub fn list_callable(&self, session_id: Option<&str>) -> Vec<ToolRuntimeInfo> {
        let st = self.state.lock().unwrap();
        st.resolve_callable_infos(session_id)
    }

    pub fn list_all(&self) -> Vec<ToolRuntimeInfo> {
        let st = self.state.lock().unwrap();
        st.tools
            .iter()
            .filter(|t| !st.is_excluded(&t.name))
            .map(|t| t.info())
            .collect()
    }

    pub fn execution_mode(&self, name: &str) -> ToolExecutionMode {
        let st = self.state.lock().unwrap();
        st.find(name).map(|t| t.execution_mode).unwrap_or_default()
    }

    fn still_delegated(
        &self,
        id: Option<&str>,
        cfg: Option<&SessionToolConfig>,
        implementation: &Arc<ToolDefinition>,
    ) -> bool {
        let name = &implementation.name;
        let Some(d) = cfg.and_then(|c| c.delegation.as_ref()) else {
            return true;
        };
        if !d.allowed.contains(name) {
            return false;
        }
        let st = self.state.lock().unwrap();
        let Some(sid) = id else {
            return false;
        };
        let Some(child) = st.session_configs.get(sid) else {
            return false;
        };
        if !child
            .delegation
            .as_ref()
            .is_some_and(|active| Arc::ptr_eq(active, d))
        {
            return false;
        }
        let Some(tool) = st.find(name) else {
            return false;
        };
        if !Arc::ptr_eq(tool, implementation)
            || (d.restricted && !tool.supports_restricted_delegation)
        {
            return false;
        }
        if tool.exposure == ToolExposure::ModelOnly {
            st.visible(Some(&d.owner), tool)
                && st.is_tool_active_for_session(st.session_policies.get(&d.owner), tool)
        } else {
            st.is_callable_in_sandbox(Some(&d.owner), name)
        }
    }

    fn find_tool(&self, name: &str) -> Option<Arc<ToolDefinition>> {
        let st = self.state.lock().unwrap();
        if st.is_excluded(name) {
            return None;
        }
        st.find(name).cloned()
    }

    pub async fn execute(self: &Arc<Self>, exec: ToolExecution) -> ToolResult {
        self.execute_with(exec, CancellationToken::new(), None)
            .await
    }

    pub async fn execute_with(
        self: &Arc<Self>,
        exec: ToolExecution,
        cancel: CancellationToken,
        on_update: Option<ToolUpdateCallback>,
    ) -> ToolResult {
        self.execute_internal(exec, cancel, on_update, false, None)
            .await
    }

    pub async fn execute_nested(
        self: &Arc<Self>,
        exec: ToolExecution,
        cancel: CancellationToken,
        on_update: Option<ToolUpdateCallback>,
    ) -> ToolResult {
        self.execute_internal(exec, cancel, on_update, true, None)
            .await
    }

    pub async fn execute_nested_in_workspace(
        self: &Arc<Self>,
        exec: ToolExecution,
        cancel: CancellationToken,
        workspace: Option<&Path>,
    ) -> ToolResult {
        self.execute_internal(exec, cancel, None, true, workspace)
            .await
    }

    async fn execute_internal(
        self: &Arc<Self>,
        mut exec: ToolExecution,
        cancel: CancellationToken,
        on_update: Option<ToolUpdateCallback>,
        nested: bool,
        workspace: Option<&Path>,
    ) -> ToolResult {
        let is_nested = nested || exec.nested;
        exec.nested = is_nested;
        let session_cfg = exec
            .session_id
            .as_deref()
            .and_then(|sid| self.session_config(sid));
        exec.execution_cwd = session_cfg.as_ref().and_then(|cfg| cfg.cwd.clone());
        if let Some(root) = workspace
            && !exec.matches_workspace(root)
        {
            return ToolResult::denied_diagnostic(attach_exec_ctx(
                ErrorDiagnostic::new(
                    "tool.blocked",
                    "Plugin workspace does not match the current session",
                ),
                &exec,
            ));
        }
        let redaction_pairs: Arc<[(String, String)]> = Arc::from(
            session_cfg
                .as_ref()
                .map(|cfg| cfg.redaction_pairs())
                .unwrap_or_default(),
        );
        let on_update: Option<ToolUpdateCallback> = match on_update {
            Some(cb) if !redaction_pairs.is_empty() => {
                let pairs = Arc::clone(&redaction_pairs);
                Some(Arc::new(move |mut upd: ToolUpdate| {
                    redact_in_place(&mut upd.preview, &pairs);
                    if let Some(details) = &mut upd.details {
                        redact_secrets_in_value(details, &pairs);
                    }
                    cb(upd);
                }))
            }
            other => other,
        };
        let tool_for_profile = self
            .find_tool(&exec.name)
            .filter(|t| t.exposure != ToolExposure::Hidden);
        if exec.tool_profile.is_none()
            && let Some(ref tool) = tool_for_profile
            && let Some(ref proj) = tool.profile_projector
        {
            exec.tool_profile = proj(&exec.args);
        }
        let decision: PreExecuteDecision = tokio::select! {
            biased;
            _ = cancel.cancelled() => PreExecuteDecision::deny("cancelled"),
            decision = async {
                self.ctx.waterfall(
                    EVENT_TOOLS_PRE_EXECUTE,
                    exec.clone(),
                    |_| -> BoxFuture<'static, PreExecuteDecision> {
                        Box::pin(async { PreExecuteDecision::allow() })
                    },
                ).await
            } => decision,
        };

        let mut result = if !decision.allow {
            let reason = decision.reason.as_deref().unwrap_or("policy denied call");
            let diag = attach_exec_ctx(
                ErrorDiagnostic::new(
                    "tool.blocked",
                    format!("Tool '{}' call blocked: {reason}", exec.name),
                )
                .with_hint(
                    "Do not repeat this blocked call; adjust your approach or ask the user.",
                ),
                &exec,
            );
            ToolResult::denied_diagnostic(diag)
        } else if is_nested && !self.can_call_nested(exec.session_id.as_deref(), &exec.name) {
            let diag = attach_exec_ctx(
                ErrorDiagnostic::new(
                    "tool.sandbox_forbidden",
                    format!("Sandbox script is not allowed to call tool '{}'", exec.name),
                )
                .with_hint("Only tools with direct or codemode exposure are callable from sandbox scripts."),
                &exec,
            );
            ToolResult::from_diagnostic(diag)
        } else {
            let runtime = Arc::clone(self);
            let cancel_for_exec = cancel.clone();
            let update_for_exec = on_update.clone();
            let session_cfg_for_exec = session_cfg.clone();
            self.ctx
                .waterfall(
                    EVENT_TOOLS_EXECUTE,
                    exec.clone(),
                    move |exec| -> BoxFuture<'static, ToolResult> {
                        let runtime = Arc::clone(&runtime);
                        let cancel = cancel_for_exec.clone();
                        let on_update = update_for_exec.clone();
                        let session_config = session_cfg_for_exec.clone();
                        Box::pin(async move {
                            let Some(tool) = runtime
                                .find_tool(&exec.name)
                                .filter(|t| t.exposure != ToolExposure::Hidden && t.visible_in(session_config.as_deref()))
                            else {
                                return ToolResult::from_diagnostic(attach_exec_ctx(
                                    ErrorDiagnostic::new(
                                        "tool.not_found",
                                        format!("Tool '{}' does not exist or is hidden", exec.name),
                                    )
                                    .with_hint("Check the declared tool list or call `tool_search` to discover deferred tools."),
                                    &exec,
                                ));
                            };
                            if !runtime.still_delegated(exec.session_id.as_deref(), session_config.as_deref(), &tool) {
                                return ToolResult::denied_diagnostic(attach_exec_ctx(
                                    ErrorDiagnostic::new("tool.blocked", "Tool outside current delegation"), &exec));
                            }
                            let args = exec.args.clone();
                            let call_ctx = ToolCallContext {
                                exec,
                                cancel,
                                on_update,
                                ctx: runtime.ctx.clone(),
                                session_config,
                            };
                            match (tool.execute)(args, call_ctx).await {
                                Ok(output) => ToolResult::from_output(output),
                                Err(err) => {
                                    let diag = ErrorDiagnostic::new(
                                        "tool.execution_failed",
                                        format!("Tool '{}' failed: {err}", tool.name),
                                    )
                                    .with_error_chain(&*err)
                                    .with_hint("Inspect the error message and adjust arguments before retrying.");
                                    ToolResult::from_diagnostic(diag)
                                }
                            }
                        })
                    },
                )
                .await
        };

        // Redact secrets before POST_EXECUTE so external hooks never see raw secret_env values.
        redact_result_in_place(&mut result, &redaction_pairs);
        let mut post_exec = exec.clone();
        if let Some(ref mut profile) = post_exec.tool_profile
            && let Some(ref tool) = tool_for_profile
            && let Some(ref proj) = tool.profile_result_projector
        {
            profile.result = proj(&result);
        }

        let mut result = self
            .ctx
            .waterfall(
                EVENT_TOOLS_POST_EXECUTE,
                PostExecuteInput {
                    exec: post_exec,
                    result,
                    cancel: cancel.clone(),
                },
                |input| -> BoxFuture<'static, ToolResult> { Box::pin(async move { input.result }) },
            )
            .await;

        if result.is_error {
            if let Some(diag) = result.error.take() {
                let mut diag = diag;
                diag.context
                    .entry("tool".to_string())
                    .or_insert_with(|| exec.name.clone());
                if let Some(sid) = &exec.session_id {
                    diag.context
                        .entry("sessionId".to_string())
                        .or_insert_with(|| sid.clone());
                }
                if !exec.call_id.is_empty() {
                    diag.context
                        .entry("callId".to_string())
                        .or_insert_with(|| exec.call_id.clone());
                }
                result.error = Some(diag);
            } else {
                let summary = result
                    .content
                    .lines()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("tool returned an error")
                    .chars()
                    .take(240)
                    .collect::<String>();
                let code = if result.blocked {
                    "tool.blocked"
                } else {
                    "tool.returned_error"
                };
                let mut diag = attach_exec_ctx(ErrorDiagnostic::new(code, summary), &exec);
                if result.blocked {
                    diag = diag.with_hint(
                        "This tool call was blocked by policy or approval. Explain the block or pick an allowed alternative.",
                    );
                }
                if !result.content.starts_with("[ERROR ") {
                    let header = format!(
                        "[ERROR {} | trace={} | retryable={}]",
                        diag.code, diag.trace_id, diag.retryable
                    );
                    let body = if result.content.is_empty() {
                        header
                    } else {
                        format!("{header}\n{}", result.content)
                    };
                    result.content = if let Some(hint) = &diag.hint {
                        format!("{body}\nHint: {hint}")
                    } else {
                        body
                    };
                }
                result.error = Some(diag);
            }
        }

        redact_result_in_place(&mut result, &redaction_pairs);

        if result.is_error
            && let Some(ref diag) = result.error
        {
            let logger = self.ctx.logger_named("tools");
            if cancel.is_cancelled() || diag.code == "tool.cancelled" {
                logger.debug(diag.format_for_log());
            } else {
                logger.warn(diag.format_for_log());
            }
        }

        if result.images.len() > MAX_IMAGES_PER_MESSAGE {
            result.images.truncate(MAX_IMAGES_PER_MESSAGE);
            result.content.push_str(&format!(
                "\n[Image limit reached: only the first {MAX_IMAGES_PER_MESSAGE} images were kept.]"
            ));
        }

        let event = ToolResultEvent::new(exec, result);
        self.ctx.emit(EVENT_TOOLS_RESULT, event.clone());
        match Arc::try_unwrap(event.0) {
            Ok(payload) => payload.result,
            Err(retained) => retained.result.clone(),
        }
    }

    pub fn can_call_nested(&self, session_id: Option<&str>, name: &str) -> bool {
        let st = self.state.lock().unwrap();
        st.is_callable_in_sandbox(session_id, name)
    }
}

fn attach_exec_ctx(diag: ErrorDiagnostic, exec: &ToolExecution) -> ErrorDiagnostic {
    diag.with_ctx("tool", exec.name.clone())
        .with_opt_ctx("sessionId", exec.session_id.clone())
        .with_opt_ctx(
            "callId",
            (!exec.call_id.is_empty()).then(|| exec.call_id.clone()),
        )
}

impl Service for ToolRuntime {
    type Config = ();

    fn service_name() -> &'static str {
        "tools"
    }

    fn plugin_name() -> &'static str {
        "ToolRuntime"
    }

    fn create(ctx: &Context, _config: Self::Config) -> Result<Arc<Self>, CordisError> {
        Ok(Arc::new(Self {
            ctx: ctx.clone(),
            namespaces: Mutex::default(),
            state: Mutex::new(ToolState::default()),
        }))
    }
}

pub trait ToolsContextExt {
    fn tools(&self) -> Result<Arc<ToolRuntime>, CordisError>;
}

impl ToolsContextExt for Context {
    fn tools(&self) -> Result<Arc<ToolRuntime>, CordisError> {
        self.service::<ToolRuntime>("tools")
    }
}
