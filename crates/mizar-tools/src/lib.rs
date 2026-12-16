//! 工具注册表、分层暴露策略与三段执行管线（对齐 `NamiDSH` + `pi` 工具装载机制）。
//!
//! 每次工具调用经过三道 `waterfall`：
//! - `tools/pre-execute`  → 执行前：拦截 / 检查（返回 `allow: false` 就不执行）
//! - `tools/execute`      → 执行：可包一层超时、监控
//! - `tools/post-execute` → 执行后：可改写结果或追加上下文提醒

pub mod config;
pub mod mutation_queue;
pub mod truncate;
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

#[derive(Debug, Error)]
pub enum ToolError {
    #[error("tool \"{0}\" already registered")]
    DuplicateTool(String),
}

/// 工具暴露级别：决定工具是否声明给模型、能否被 `codemode` 脚本调用、能否被 `tool_search` 检索激活。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ToolExposure {
    /// 激活时既声明给模型，也可被 `codemode` 脚本调用（内置核心工具默认模式）。
    #[default]
    Direct,
    /// 激活时声明给模型，但禁止被 `codemode` 脚本嵌套调用（适用于 `codemode`、`tool_search` 等编排工具）。
    ModelOnly,
    Codemode,
    Deferred,
    /// 已注册但彻底不可达，无法激活，也不被脚本或模型调用。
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

/// 工具并发执行模式。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ToolExecutionMode {
    #[default]
    Sequential,
    Parallel,
}

/// 语义提示注解（兼容 MCP ToolAnnotations）。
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

/// 工具所属命名空间（例如 MCP Server）。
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
    #[serde(default)]
    pub nested: bool,
}

impl ToolExecution {
    pub fn new(name: impl Into<String>, args: Value, session_id: Option<String>) -> Self {
        Self {
            name: name.into(),
            args,
            session_id,
            call_id: String::new(),
            nested: false,
        }
    }

    pub fn with_call_id(mut self, call_id: impl Into<String>) -> Self {
        self.call_id = call_id.into();
        self
    }

    pub fn with_nested(mut self, nested: bool) -> Self {
        self.nested = nested;
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolContextNote {
    pub source: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolResult {
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageAttachment>,
    /// 持久化的子调用摘要，独立于仅供实时 UI 使用的 details。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nested_calls: Vec<NestedToolCall>,
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub blocked: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub additional_contexts: Vec<ToolContextNote>,
    /// 面向脚本/编排层的结构化返回值（如 `codemode` 直接消费 JSON）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_content: Option<Value>,
    /// 面向 UI 展示的附加细节（例如 diff、exit_code、loaded_tools，不拼进发给模型的纯文本）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    /// 结构化可追溯错误诊断（仅失败时存在，与 `content` 中的 `trace=` 同源）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorDiagnostic>,
    /// 为 `true` 时，Agent Loop 在写完本步工具结果后优雅让出回合（不再发下一轮模型请求）。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub yield_turn: bool,
    /// 执行器内部标记：该调用确实阻塞等待并被正常超时或插话唤醒，重复调用守卫跳过本次计数。
    #[serde(skip)]
    pub skip_repeat_count: bool,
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

/// 工具执行返回的富输出结构。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ToolOutput {
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageAttachment>,
    /// 持久化的子调用摘要，独立于仅供实时 UI 使用的 details。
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

// 插件可能把附件复制到任意 JSON 字段，保留旁边的元数据供脚本使用。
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

/// 工具执行期间流式上报给 UI 的增量进度。
#[derive(Debug, Clone)]
pub struct ToolUpdate {
    pub preview: String,
    pub details: Option<Value>,
}

pub type ToolUpdateCallback = Arc<dyn Fn(ToolUpdate) + Send + Sync>;

/// 单会话级工具运行环境配置（仅驻留内存，`secret_env` 永不落盘）。
#[derive(Debug, Clone, Default)]
pub struct SessionToolConfig {
    pub cwd: Option<PathBuf>,
    pub restrict_to_workspace: Option<bool>,
    pub extra_dirs: Vec<PathBuf>,
    pub env: HashMap<String, String>,
    pub secret_env: HashMap<String, String>,
}

const MIN_SECRET_REDACTION_LEN: usize = 4;

impl SessionToolConfig {
    /// 按值长度降序生成脱敏替换表，过滤过短值避免误伤正常文本。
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

/// 传给富工具执行函数的上下文。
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
}

#[derive(Debug, Clone)]
pub struct ToolResultPayload {
    pub exec: ToolExecution,
    pub result: ToolResult,
}

/// Cordis consumes the event envelope. Listeners borrow the same result as the dispatcher.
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

/// 仅用于文档的重载信息。字段类型取自工具输入 Schema，返回类型可用 title 标注公共结构。
/// 不参与模型工具声明、调用路由或权限判断。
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

/// 已注册工具的只读元数据视图（供 `tool_search`、`codemode`、`prepare_loadout` 与系统提示词读取）。
#[derive(Debug, Clone)]
pub struct ToolRuntimeInfo {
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

/// 传给 `prepare_loadout` 钩子的当前会话工具装配视图。
#[derive(Debug, Clone)]
pub struct ToolLoadout {
    pub declared: Vec<ToolRuntimeInfo>,
    pub callable: Vec<ToolRuntimeInfo>,
    pub registered: Vec<ToolRuntimeInfo>,
}

#[derive(Debug, Clone, Default)]
pub struct ToolLoadoutChanges {
    pub descriptions: HashMap<String, String>,
    /// 附加到可见工具的提示规则，不改变发给提供方的工具声明。
    pub additional_guidelines: HashMap<String, Vec<String>>,
    pub hidden_declarations: Vec<String>,
}

pub type PrepareLoadoutFn = Arc<dyn Fn(&ToolLoadout) -> Option<ToolLoadoutChanges> + Send + Sync>;

pub type ToolRichExecFn = Arc<
    dyn Fn(Value, ToolCallContext) -> BoxFuture<'static, Result<ToolOutput, BoxError>>
        + Send
        + Sync,
>;

/// 按参数判定工具调用是否只读的可选回调。
pub type ReadOnlyWithFn = Arc<dyn Fn(&Value) -> bool + Send + Sync>;

#[derive(Clone)]
pub struct ToolDefinition {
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
    pub declarable: bool,
    pub prepare_loadout: Option<PrepareLoadoutFn>,
    /// 可选按参数判定只读回调（例如 `job` 的 `list/status/read/wait`）。
    pub read_only_with: Option<ReadOnlyWithFn>,
    pub execute: ToolRichExecFn,
}

impl ToolDefinition {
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
            namespace: None,
            default_active: None,
            prompt_snippet: None,
            prompt_guidelines: Vec::new(),
            declarable: true,
            prepare_loadout: None,
            read_only_with: None,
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

    pub fn with_read_only_with<F>(mut self, f: F) -> Self
    where
        F: Fn(&Value) -> bool + Send + Sync + 'static,
    {
        self.read_only_with = Some(Arc::new(f));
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

/// 向上追溯至最近已存在祖先并解析真实规范路径（支持尚不存在的尾路径及悬空/循环符号链接）。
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

/// 单个会话的工具激活策略：与「默认继承 + 增量激活」、「显式指定工具集」或「差量启用/禁用」互斥。
#[derive(Debug, Clone)]
enum SessionToolPolicy {
    IncrementalAdded(Vec<String>),
    Explicit(Vec<String>),
    Delta {
        enable: HashSet<String>,
        disable: HashSet<String>,
    },
}

/// Immutable metadata sorted by exposure and name. Derived indexes live
/// exactly as long as this catalog and can be shared by independent consumers.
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
    /// 显式全局覆盖（例如手动覆盖默认激活或无会话上下文下动态启用）。
    global_active_overrides: HashMap<String, bool>,
    /// 由激活来源撤销，避免工具热重载时丢失仍生效的自动激活配置。
    auto_default_active: HashMap<String, bool>,
    /// 若设置了 `Some(patterns)`，默认只激活匹配这些模式且未关闭的工具。
    include_patterns: Option<Vec<String>>,
    /// 屏蔽规则（即使注册或尝试激活也不对外暴露）。
    exclude_patterns: Vec<String>,
    /// 按会话管理的工具激活策略。
    session_policies: HashMap<String, SessionToolPolicy>,
    /// 按会话管理的运行环境（cwd / 路径策略 / 环境变量 / 受控密钥）。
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

    fn is_activatable_name(&self, name: &str) -> bool {
        self.find(name)
            .is_some_and(|t| Self::is_activatable(t, self.is_excluded(name)))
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

    fn is_tool_active_for_session(&self, session_id: Option<&str>, tool: &ToolDefinition) -> bool {
        if !Self::is_activatable(tool, self.is_excluded(&tool.name)) {
            return false;
        }
        if let Some(sid) = session_id
            && let Some(policy) = self.session_policies.get(sid)
        {
            return match policy {
                SessionToolPolicy::Explicit(names) => names.iter().any(|n| n == &tool.name),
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
        names: &'a [String],
        seen: &mut HashSet<&'a str>,
        out: &mut Vec<&'a ToolDefinition>,
    ) {
        for name in names {
            if seen.insert(name.as_str())
                && let Some(def) = self.find(name)
                && Self::is_activatable(def, self.is_excluded(name))
            {
                out.push(def.as_ref());
            }
        }
    }

    fn resolve_active_defs(&self, session_id: Option<&str>) -> Vec<&ToolDefinition> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let policy = session_id.and_then(|sid| self.session_policies.get(sid));
        match policy {
            Some(SessionToolPolicy::Explicit(explicit)) => {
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
        self.callable_ids(session_id)
            .into_iter()
            .map(|i| self.tools[i].info())
            .collect()
    }

    fn is_callable_in_sandbox(&self, session_id: Option<&str>, tool_name: &str) -> bool {
        let Some(tool) = self.find(tool_name) else {
            return false;
        };
        if self.is_excluded(tool_name) {
            return false;
        }
        match tool.exposure {
            ToolExposure::Direct => self.is_tool_active_for_session(session_id, tool),
            ToolExposure::Codemode | ToolExposure::Deferred => {
                if let Some(sid) = session_id
                    && let Some(SessionToolPolicy::Delta { disable, .. }) =
                        self.session_policies.get(sid)
                    && disable.contains(tool_name)
                {
                    return false;
                }
                true
            }
            ToolExposure::ModelOnly | ToolExposure::Hidden => false,
        }
    }
}

/// 由发布者持有；刷新或卸载时释放旧代，等待方不会误等下一代。
pub type NamespacePublisher = tokio::sync::watch::Sender<Option<Result<(), String>>>;
pub type NamespaceStatus = tokio::sync::watch::Receiver<Option<Result<(), String>>>;

pub struct ToolRuntime {
    namespaces: Mutex<HashMap<String, Weak<NamespacePublisher>>>,
    ctx: Context,
    state: Mutex<ToolState>,
}

/// Results are in input order. A server can revoke its entire batch atomically,
/// while plugins with independent lifetimes can retain a cleanup per tool.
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
    /// 工具插件调用它登记自己。返回的 `Cleanup` 放入 `ctx.effect` 即可随插件自动注销。
    pub fn register(self: &Arc<Self>, tool: ToolDefinition) -> Result<Cleanup, ToolError> {
        self.register_many([tool]).into_cleanups().pop().unwrap()
    }

    /// Register a hook whose output depends only on its loadout and immutable configuration.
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
        // 暂时卸载不等于用户取消激活；实际声明始终基于当前注册表与过滤策略。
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

    pub fn catalog_version(&self) -> u64 {
        self.state.lock().unwrap().catalog_version
    }
    pub fn policy_version(&self) -> u64 {
        self.state.lock().unwrap().policy_version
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

    /// 判断具体工具调用是否只读：静态注解为真，或工具声明的按参数回调返回真。
    pub fn is_tool_call_read_only(&self, name: &str, args: &Value) -> bool {
        let st = self.state.lock().unwrap();
        st.find(name).is_some_and(|t| {
            !st.is_excluded(&t.name)
                && (t.annotations.read_only || t.read_only_with.as_ref().is_some_and(|f| f(args)))
        })
    }

    /// Select unexcluded document IDs from the same generation as the returned catalog.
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

    /// 配置全局工具选择（白名单模式列表 + 黑名单屏蔽模式列表）。
    pub fn set_tool_selection(&self, include: Option<Vec<String>>, exclude: Vec<String>) {
        self.update_policy(|st| {
            let changed = st.include_patterns != include || st.exclude_patterns != exclude;
            st.include_patterns = include;
            st.exclude_patterns = exclude;
            changed
        });
    }

    /// 全局覆盖某个工具的激活状态（仅在全局黑白名单允许的范围内覆盖默认激活状态）。
    pub fn set_global_active_override(&self, name: &str, active: bool) {
        self.update_policy(|st| {
            st.global_active_overrides.insert(name.to_string(), active) != Some(active)
        });
    }

    /// 更新插件的按需自动默认启用状态（不绕过显式 `include_patterns` 白名单）。
    pub fn set_auto_default_active(&self, name: &str, active: Option<bool>) {
        self.update_policy(|st| {
            let prev = match active {
                Some(v) => st.auto_default_active.insert(name.to_string(), v),
                None => st.auto_default_active.remove(name),
            };
            prev != active
        });
    }

    /// 尚未连接的 MCP 工具先保留名字；实际声明和执行始终重新检查策略。
    pub fn restore_active_tools(&self, session_id: &str, names: Vec<String>) {
        self.update_policy(|st| {
            st.session_policies
                .insert(session_id.to_owned(), SessionToolPolicy::Explicit(names));
            true
        });
    }

    /// 等待中的远端工具尚未注册；不能让首轮快照覆盖之前保存的激活意图。
    pub fn active_tool_snapshot(&self, session_id: &str) -> Vec<String> {
        let st = self.state.lock().unwrap();
        if let Some(SessionToolPolicy::Explicit(names)) = st.session_policies.get(session_id) {
            return names
                .iter()
                .filter(|name| {
                    !st.is_excluded(name)
                        && st
                            .find(name)
                            .is_none_or(|def| ToolState::is_activatable(def, false))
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

    /// 设置会话级激活工具集合：保留仍处于激活集内的原顺序，新加入的工具追加到末尾，保证 Prompt Cache 稳定。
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
                .filter(|n| st.is_activatable_name(n))
                .collect();
            if !matches!(st.session_policies.get(session_id), Some(SessionToolPolicy::Explicit(old)) if *old == valid)
            {
                st.session_policies.insert(
                    session_id.to_string(),
                    SessionToolPolicy::Explicit(valid.clone()),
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

    /// 按会话设置差量工具策略：在保留热加载默认激活工具的前提下叠加 `enable` / `disable`。
    /// 传 `None` 表示保留当前已配置集合；`disable` 始终优先于 `enable` 与默认激活。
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
        self.state
            .lock()
            .unwrap()
            .session_configs
            .remove(session_id)
            .is_some()
    }

    /// 在不破坏现有激活集合的前提下，增量激活一批工具（常用于 `tool_search`）。返回本次新增的工具名。
    pub fn activate_tools(&self, session_id: &str, names: &[String]) -> Vec<String> {
        let added = {
            let mut st = self.state.lock().unwrap();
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
                if st.is_activatable_name(name) && !newly_added.contains(name) {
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
                    SessionToolPolicy::Explicit(list)
                    | SessionToolPolicy::IncrementalAdded(list) => {
                        list.extend(newly_added.iter().cloned());
                    }
                    SessionToolPolicy::Delta { enable, disable } => {
                        for name in &newly_added {
                            disable.remove(name);
                            enable.insert(name.clone());
                        }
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

    /// 重置指定会话的动态激活/显式工具集（常用于上下文压缩边界清理旧阶段按需激活的延迟工具）。
    /// 返回是否实际清除了会话级状态。
    pub fn reset_session_activations(&self, session_id: &str) -> bool {
        self.update_policy(|st| st.session_policies.remove(session_id).is_some())
    }

    /// 给模型看的工具清单（无特定会话上下文时返回默认声明集）。
    pub fn list(&self) -> Vec<ToolSchema> {
        self.list_declared(None)
    }

    /// 给模型看的会话级声明工具清单（执行 `prepare_loadout`、动态替换描述并过滤 `hidden_declarations`）。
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
        let key = session_id.map(str::to_owned);
        let (hooks, loadout, versions, stable) = {
            let st = self.state.lock().unwrap();
            if let Some(cached) = st.declarations.get(&key) {
                return cached.clone();
            }
            let active = st.resolve_active_defs(session_id);
            let declared = active.iter().map(|t| t.info()).collect();
            let stable = active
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
                    st.resolve_callable_infos(session_id),
                    st.tools.iter().map(|t| t.info()).collect(),
                )
            };
            (
                hooks,
                ToolLoadout {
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

    /// 供 `codemode` 沙箱使用的可调用工具列表（包含当前活跃 `Direct` 工具以及所有 `Codemode`/`Deferred` 工具）。
    pub fn list_callable(&self, session_id: Option<&str>) -> Vec<ToolRuntimeInfo> {
        let st = self.state.lock().unwrap();
        st.resolve_callable_infos(session_id)
    }

    /// 全局已注册且未被 `exclude` 屏蔽的全部工具元数据（供 `tool_search` 建立检索索引）。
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
        self.execute_internal(exec, cancel, on_update, false).await
    }

    /// 供 `codemode` 沙箱发出的嵌套工具调用：禁止调用 `ModelOnly`/`Hidden`/未激活的工具，仍完整走三段管线。
    pub async fn execute_nested(
        self: &Arc<Self>,
        exec: ToolExecution,
        cancel: CancellationToken,
        on_update: Option<ToolUpdateCallback>,
    ) -> ToolResult {
        self.execute_internal(exec, cancel, on_update, true).await
    }

    async fn execute_internal(
        self: &Arc<Self>,
        mut exec: ToolExecution,
        cancel: CancellationToken,
        on_update: Option<ToolUpdateCallback>,
        nested: bool,
    ) -> ToolResult {
        let is_nested = nested || exec.nested;
        exec.nested = is_nested;
        let session_cfg = exec
            .session_id
            .as_deref()
            .and_then(|sid| self.session_config(sid));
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

        let result = if !decision.allow {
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
                                .filter(|t| t.exposure != ToolExposure::Hidden)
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
                                    // 后置处理统一从原始请求补齐 tool/sessionId/callId。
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

        let mut result = self
            .ctx
            .waterfall(
                EVENT_TOOLS_POST_EXECUTE,
                PostExecuteInput {
                    exec: exec.clone(),
                    result,
                },
                |input| -> BoxFuture<'static, ToolResult> { Box::pin(async move { input.result }) },
            )
            .await;

        // 统一为所有 `is_error = true` 工具返回补齐定位上下文与可追溯 `trace_id`，
        // 并在日志中记录同源 `trace_id`，确保模型输出与后台日志一一对应。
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

        // 在日志落盘、事件分发与返回模型前统一执行会话级受控密钥脱敏，
        // 避免任意内置工具、MCP 或动态工具泄漏明文凭证。
        if !redaction_pairs.is_empty() {
            redact_in_place(&mut result.content, &redaction_pairs);
            for call in &mut result.nested_calls {
                redact_in_place(&mut call.name, &redaction_pairs);
                redact_in_place(&mut call.id, &redaction_pairs);
            }
            if let Some(details) = &mut result.details {
                redact_secrets_in_value(details, &redaction_pairs);
            }
            if let Some(structured) = &mut result.structured_content {
                redact_secrets_in_value(structured, &redaction_pairs);
            }
            for note in &mut result.additional_contexts {
                redact_in_place(&mut note.text, &redaction_pairs);
            }
            if let Some(diag) = &mut result.error {
                redact_secrets_in_diagnostic(diag, &redaction_pairs);
            }
        }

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

    /// 按嵌套调用的实际策略检查单个工具，避免复制整份沙箱目录。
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
