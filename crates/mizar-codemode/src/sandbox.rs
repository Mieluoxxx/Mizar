use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mizar_tool_search::{Bm25Ranker, search_index};
use mizar_tools::truncate::slice_utf8_head;
use mizar_tools::{
    MAX_IMAGES_PER_MESSAGE, NestedToolCall, NestedToolStatus, ToolCallContext, ToolExecution,
    ToolOutput, ToolRuntime, ToolUpdate,
};
use rquickjs::context::EvalOptions;
use rquickjs::prelude::{Async, Func};
use rquickjs::{
    AsyncContext, AsyncRuntime, CatchResultExt, CaughtError, Exception, Function, JobError,
    Promise, Value as JsValue,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Semaphore;

use crate::catalog::{callable_catalog, metadata};
use crate::declarations::to_codemode_identifier;
use crate::output::ScriptLogs;
use crate::store::SessionStore;

pub const CODEMODE_MEMORY_LIMIT_BYTES: usize = 256 * 1024 * 1024;
pub const CODEMODE_STACK_SIZE_BYTES: usize = 1024 * 1024;
pub const DEFAULT_CODEMODE_TIMEOUT_MS: u64 = 120_000;
const ARGS_PREVIEW_CHARS: usize = 160;
const MAX_FAILURE_NESTED_DETAILS: usize = 8;
const MAX_FAILURE_ERROR_BYTES: usize = 4096;
const MAX_FAILURE_ERROR_LINES: usize = 80;

#[derive(Debug, Clone, Default)]
enum ScriptExitSignal {
    #[default]
    Running,
    Requested(Option<String>),
}

enum ScriptOutcome {
    Completed { returned_json: Option<String> },
    Exited { message: Option<String> },
    Aborted,
    TimedOut { timeout_ms: u64 },
    Failed { message: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CodemodeNestedCall {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
    pub id: String,
    pub name: String,
    pub args_preview: String,
    pub status: String,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub blocked: bool,
}

impl From<CodemodeNestedCall> for NestedToolCall {
    fn from(call: CodemodeNestedCall) -> Self {
        let status = call.outcome();
        Self {
            id: call.id,
            name: call.name,
            duration_ms: (status != NestedToolStatus::Unconfirmed).then_some(call.duration_ms),
            status,
            blocked: call.blocked,
        }
    }
}

fn preview_json(v: &Value, max_chars: usize) -> String {
    struct Prefix {
        text: String,
        remaining: usize,
    }
    impl Prefix {
        fn write(&mut self, text: &str) {
            for c in text.chars().take(self.remaining) {
                self.text.push(c);
                self.remaining -= 1;
            }
        }
        fn string(&mut self, text: &str) {
            let end = text
                .char_indices()
                .nth(self.remaining)
                .map_or(text.len(), |(i, _)| i);
            self.write(&serde_json::to_string(&text[..end]).unwrap());
        }
        fn value(&mut self, v: &Value) {
            match v {
                Value::String(s) => self.string(s),
                Value::Array(items) => {
                    self.write("[");
                    for (i, item) in items.iter().enumerate() {
                        if self.remaining == 0 {
                            break;
                        }
                        if i != 0 {
                            self.write(",");
                        }
                        self.value(item);
                    }
                    self.write("]");
                }
                Value::Object(fields) => {
                    self.write("{");
                    for (i, (key, value)) in fields.iter().enumerate() {
                        if self.remaining == 0 {
                            break;
                        }
                        if i != 0 {
                            self.write(",");
                        }
                        self.string(key);
                        self.write(":");
                        self.value(value);
                    }
                    self.write("}");
                }
                scalar => self.write(&scalar.to_string()),
            }
        }
    }
    let mut prefix = Prefix {
        text: String::new(),
        remaining: max_chars + 1,
    };
    prefix.value(v);
    if prefix.remaining == 0 {
        let end = prefix
            .text
            .char_indices()
            .nth(max_chars.saturating_sub(3))
            .unwrap()
            .0;
        prefix.text.truncate(end);
        prefix.text.push_str("...");
    }
    prefix.text
}

fn format_preview_calls(calls: &[CodemodeNestedCall]) -> String {
    calls
        .iter()
        .map(|c| {
            format!(
                "{} {}({}) [{}ms]",
                c.status, c.name, c.args_preview, c.duration_ms
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

impl CodemodeNestedCall {
    fn outcome(&self) -> NestedToolStatus {
        match self.status.as_str() {
            "✓" => NestedToolStatus::Succeeded,
            "✗" => NestedToolStatus::Failed,
            _ => NestedToolStatus::Unconfirmed,
        }
    }
}

fn outcome_label(status: NestedToolStatus) -> &'static str {
    match status {
        NestedToolStatus::Unconfirmed => "unconfirmed",
        NestedToolStatus::Failed => "returned error",
        NestedToolStatus::Succeeded => "returned successfully",
    }
}

fn format_outcome_counts(
    outcomes: impl Iterator<Item = NestedToolStatus>,
    order: [NestedToolStatus; 3],
) -> String {
    let mut counts = [0usize; 3];
    for outcome in outcomes {
        counts[outcome as usize] += 1;
    }
    order
        .into_iter()
        .filter_map(|outcome| {
            let n = counts[outcome as usize];
            (n > 0).then(|| format!("{n} {}", outcome_label(outcome)))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn format_failure_nested_summary(calls: &[CodemodeNestedCall]) -> String {
    if calls.is_empty() {
        return "Nested calls: 0 started".to_string();
    }

    let mut prioritized: Vec<(NestedToolStatus, usize, &CodemodeNestedCall)> = calls
        .iter()
        .enumerate()
        .map(|(idx, call)| (call.outcome(), idx, call))
        .collect();
    let header_counts = format_outcome_counts(
        prioritized.iter().map(|(o, _, _)| *o),
        [
            NestedToolStatus::Succeeded,
            NestedToolStatus::Failed,
            NestedToolStatus::Unconfirmed,
        ],
    );
    let mut lines = vec![format!(
        "Nested calls: {} started, {header_counts}",
        calls.len()
    )];

    prioritized.sort_by_key(|(outcome, idx, _)| (*outcome, *idx));

    for (outcome, _, call) in prioritized.iter().take(MAX_FAILURE_NESTED_DETAILS) {
        lines.push(format!(
            "  {}  {}  ({})",
            call.id,
            call.name,
            outcome_label(*outcome)
        ));
    }

    if prioritized.len() > MAX_FAILURE_NESTED_DETAILS {
        let omitted = &prioritized[MAX_FAILURE_NESTED_DETAILS..];
        let omitted_counts = format_outcome_counts(
            omitted.iter().map(|(o, _, _)| *o),
            [
                NestedToolStatus::Unconfirmed,
                NestedToolStatus::Failed,
                NestedToolStatus::Succeeded,
            ],
        );
        lines.push(format!(
            "  ... ({} more omitted: {omitted_counts})",
            omitted.len()
        ));
    }

    lines.join("\n")
}

fn bound_failure_error_section(err: &str) -> (String, bool) {
    let bounded = slice_utf8_head(err, MAX_FAILURE_ERROR_BYTES);
    let head = bounded
        .match_indices('\n')
        .nth(MAX_FAILURE_ERROR_LINES - 1)
        .map_or(bounded, |(end, _)| &bounded[..end]);
    if head.len() == err.len() {
        return (err.to_owned(), false);
    }
    (format!("{head}\n[... error truncated ...]"), true)
}

fn parse_timeout_override(code: &str, default_ms: u64) -> u64 {
    let Some(first_line) = code.lines().next() else {
        return default_ms;
    };
    let Some(rest) = first_line.trim().strip_prefix("// @options:") else {
        return default_ms;
    };
    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(rest.trim())
        && let Some(ms) = map.get("timeoutMs").and_then(Value::as_u64)
    {
        return ms.clamp(100, 600_000);
    }
    default_ms
}

const PRELUDE_JS: &str = r#"
Object.defineProperty(globalThis, "ALL_TOOLS", {
    get: () => JSON.parse(__host_all_tools()),
    set() { throw new TypeError("ALL_TOOLS is read-only"); }
});

function __number(_key, v) { return typeof v === "number" && !Number.isFinite(v) ? String(v) : v; }
function __formatArg(v) {
    if (typeof v === "string") return v;
    if (v === undefined) return "undefined";
    try { return JSON.stringify(v, __number, 2); } catch { return String(v); }
}

const console = {
    log: (...args) => __host_log("log", args.map(__formatArg).join(" ")),
    info: (...args) => __host_log("info", args.map(__formatArg).join(" ")),
    warn: (...args) => __host_log("warn", args.map(__formatArg).join(" ")),
    error: (...args) => __host_log("error", args.map(__formatArg).join(" ")),
};

function print(...args) {
    __host_log("print", args.map(__formatArg).join(" "));
}

function exit(msg) {
    __host_exit(msg === undefined ? null : String(msg));
    const err = new Error("__codemode_exit__");
    err.__codemodeExit = true;
    throw err;
}

function store(key, value) {
    const error = __host_store_set(String(key), value === undefined ? null : JSON.stringify(value));
    if (error) throw new Error(error);
}

function load(key) {
    const raw = __host_store_get(String(key));
    return raw == null ? undefined : JSON.parse(raw);
}

async function searchTools(query, opts) {
    const limit = opts && typeof opts.limit === "number" ? opts.limit : 8;
    const ns = opts && typeof opts.namespace === "string" ? opts.namespace : null;
    return JSON.parse(__host_search_tools(String(query || ""), limit, ns));
}

async function describeTool(name) {
    const raw = __host_describe_tool(String(name || ""));
    return raw ? JSON.parse(raw) : null;
}

async function describeNamespace(name) {
    const raw = __host_describe_namespace(String(name || ""));
    return raw ? JSON.parse(raw) : null;
}

async function __callTool(prop, args) {
    const rawName = prop;
    const jsonArgs = JSON.stringify(args === undefined ? {} : args);
    const respRaw = await __host_call_tool(rawName, jsonArgs);
    const resp = JSON.parse(respRaw);
    if (!resp.ok) {
        throw new Error(resp.error || ("Tool call failed: " + rawName));
    }
    return resp.value;
}

async function api(name = "", options = {}) {
    if (typeof name === "object" && name) { options = name; name = options.namespace || ""; }
    return await __host_api(String(name), Math.max(1, Math.floor(options.page || 1)), options.full === true);
}
function __members(path) {
    return new Proxy((args) => __callTool(path, args), {
        get(_target, prop) {
            if (prop === Symbol.toPrimitive) return () => path;
            if (typeof prop !== "string" || prop === "then") return undefined;
            return __members(path ? path + "." + prop : prop);
        }
    });
}
const tools = __members("");
"#;

struct ApiResult(Result<String, String>);

impl<'js> rquickjs::IntoJs<'js> for ApiResult {
    fn into_js(self, ctx: &rquickjs::Ctx<'js>) -> rquickjs::Result<JsValue<'js>> {
        self.0
            .map_err(|message| Exception::throw_message(ctx, &message))?
            .into_js(ctx)
    }
}

async fn resolve_job_error(
    qctx: &AsyncContext,
    job_err: &JobError,
    exit_signal: &Arc<Mutex<ScriptExitSignal>>,
    aborted_or_timed_out: bool,
) -> String {
    if aborted_or_timed_out {
        *exit_signal.lock().unwrap() = ScriptExitSignal::Running;
        return job_err.to_string();
    }
    let job_err = job_err.clone();
    let (message, is_exit) = qctx
        .with(|ctx| match job_err.into_value(&ctx) {
            Ok(value) => {
                let is_exit = value
                    .as_object()
                    .and_then(|obj| obj.get::<_, bool>("__codemodeExit").ok())
                    .unwrap_or(false);
                let message = if let Some(ex) = value
                    .as_object()
                    .and_then(|obj| Exception::from_object(obj.clone()))
                {
                    CaughtError::Exception(ex).to_string()
                } else {
                    CaughtError::Value(value).to_string()
                };
                (message, is_exit)
            }
            Err(_) => (job_err.to_string(), false),
        })
        .await;
    if !is_exit {
        *exit_signal.lock().unwrap() = ScriptExitSignal::Running;
    }
    message
}

pub(crate) async fn run_script(
    code: String,
    call_ctx: ToolCallContext,
    tools_rt: Arc<ToolRuntime>,
    session_store: Arc<SessionStore>,
    worker_sem: Arc<Semaphore>,
    default_timeout_ms: u64,
    allow_disk_spill: bool,
) -> Result<ToolOutput, cordis::BoxError> {
    let permit = tokio::select! {
        _ = call_ctx.cancel.cancelled() => return Err("Operation aborted".into()),
        res = worker_sem.acquire_owned() => res.map_err(|_| "codemode worker pool closed")?,
    };
    let _permit = permit;

    let session_key = call_ctx.session_id().unwrap_or("__default__").to_string();

    let store_state = Arc::new(Mutex::new(session_store.begin(&session_key)));
    let logs = Arc::new(Mutex::new(ScriptLogs::new(allow_disk_spill)));
    let nested_calls = Arc::new(Mutex::new(Vec::<CodemodeNestedCall>::new()));
    let attachments = Arc::new(Mutex::new(Vec::new()));
    let nested_seq = Arc::new(AtomicUsize::new(0));
    let exit_signal = Arc::new(Mutex::new(ScriptExitSignal::Running));
    let script_cancel = call_ctx.cancel.child_token();
    let timed_out_hit = Arc::new(AtomicBool::new(false));

    let timeout_ms = parse_timeout_override(&code, default_timeout_ms);
    let timeout = Duration::from_millis(timeout_ms);
    let started = Instant::now();

    let rt = AsyncRuntime::new().map_err(|e| format!("Failed to init QuickJS runtime: {e}"))?;
    rt.set_memory_limit(CODEMODE_MEMORY_LIMIT_BYTES).await;
    rt.set_max_stack_size(CODEMODE_STACK_SIZE_BYTES).await;

    let cancel_interrupt = script_cancel.clone();
    rt.set_interrupt_handler(Some(Box::new(move || {
        cancel_interrupt.is_cancelled() || started.elapsed() >= timeout
    })))
    .await;

    let qctx = AsyncContext::full(&rt)
        .await
        .map_err(|e| format!("Failed to init QuickJS context: {e}"))?;

    let logs_host = Arc::clone(&logs);
    let store_get = Arc::clone(&store_state);
    let store_set = Arc::clone(&store_state);
    let nested_host = Arc::clone(&nested_calls);
    let attachments_host = Arc::clone(&attachments);
    let seq_host = Arc::clone(&nested_seq);
    let tools_host = Arc::clone(&tools_rt);
    let parent_session = call_ctx.exec.session_id.clone();
    let parent_call_id = call_ctx.exec.call_id.clone();
    let updates = call_ctx.on_update.clone();
    let nested_cancel = script_cancel.clone();
    let exit_host = Arc::clone(&exit_signal);

    let waiting = Arc::new(crate::discovery::Waiting::default());
    let deadline = tokio::time::Instant::from_std(started) + timeout;
    let eval_outcome: Result<Result<Option<String>, String>, JobError> = {
        let mut eval_fut = Box::pin(qctx.async_with(async |ctx| {
            let globals = ctx.globals();
            let api_wait = waiting.clone();
            let call_wait = waiting.clone();
            let api_rt = tools_host.clone();
            let api_session = parent_session.clone();
            let discover = Function::new(ctx.clone(), Async(move |name: String, page: usize, full: bool| {
                let wait = api_wait.clone();
                let rt = api_rt.clone();
                let session = api_session.clone();
                async move {
                    ApiResult(wait.wait(&rt, session.as_deref(), &name).await
                        .and_then(|()| crate::discovery::api(&rt, session.as_deref(), &name, page, full)))
                }
            })).map_err(|e| e.to_string())?;
            globals.set("__host_api", discover).map_err(|e| e.to_string())?;
            let all_rt = tools_host.clone();
            let all_session = parent_session.clone();
            globals.set("__host_all_tools", Func::from(move || {
                let (cat, all) = callable_catalog(&all_rt, all_session.as_deref());
                let all: Vec<_> = all.ids.iter().map(|&id| {
                    let t = &cat.tools()[id];
                    let mut value = metadata(t);
                    value["namespace"] = json!(t.namespace.as_ref().map(|ns| &ns.name));
                    value
                }).collect();
                serde_json::to_string(&all).unwrap()
            })).map_err(|e| e.to_string())?;

            let exit_cb = Arc::clone(&exit_host);
            globals
                .set(
                    "__host_exit",
                    Func::from(move |msg: Option<String>| {
                        *exit_cb.lock().unwrap() = ScriptExitSignal::Requested(msg);
                    }),
                )
                .map_err(|e| e.to_string())?;

            let exit_clear_cb = Arc::clone(&exit_host);
            globals
                .set(
                    "__host_clear_exit",
                    Func::from(move || {
                        *exit_clear_cb.lock().unwrap() = ScriptExitSignal::Running;
                    }),
                )
                .map_err(|e| e.to_string())?;

            let logs_cb = Arc::clone(&logs_host);
            globals
                .set(
                    "__host_log",
                    Func::from(move |kind: String, text: String| {
                        let line = match kind.as_str() {
                            "warn" => format!("[warn] {text}"),
                            "error" => format!("[error] {text}"),
                            _ => text,
                        };
                        logs_cb.lock().unwrap().push(line);
                    }),
                )
                .map_err(|e| e.to_string())?;

            globals
                .set(
                    "__host_store_get",
                    Func::from(move |key: String| -> Option<String> {
                        let value = store_get.lock().unwrap().get(&key)?;
                        Some(value.to_string())
                    }),
                )
                .map_err(|e| e.to_string())?;

            globals
                .set(
                    "__host_store_set",
                    Func::from(move |key: String, json_opt: Option<String>| {
                        store_set.lock().unwrap().set(key, json_opt).err()
                    }),
                )
                .map_err(|e| e.to_string())?;

            let rt = tools_host.clone();
            let session = parent_session.clone();
            globals.set("__host_search_tools", Func::from(move |query: String, limit: usize, ns: Option<String>| {
                let (cat, view) = callable_catalog(&rt, session.as_deref());
                let ids = match ns { None => &view.ids[..], Some(ns) => view.namespaces.get(&ns).map_or(&[][..], Vec::as_slice) };
                let hits = search_index(&cat).rank(&Bm25Ranker::default(), &query, ids.iter().copied(), limit.clamp(1,32));
                let out: Vec<_> = hits.into_iter().map(|(id, _)| metadata(&cat.tools()[id])).collect();
                serde_json::to_string(&out).unwrap()
            })).map_err(|e| e.to_string())?;

            let rt = tools_host.clone();
            let session = parent_session.clone();
            globals.set("__host_describe_tool", Func::from(move |name: String| -> Option<String> {
                let (cat, view) = callable_catalog(&rt, session.as_deref());
                let t = &cat.tools()[view.resolve(&name)?];
                let mut desc = metadata(t); desc["guidelines"] = json!(t.prompt_guidelines);
                serde_json::to_string(&desc).ok()
            })).map_err(|e| e.to_string())?;

            let rt = tools_host.clone();
            let session = parent_session.clone();
            globals.set("__host_describe_namespace", Func::from(move |name: String| -> Option<String> {
                let (cat, view) = callable_catalog(&rt, session.as_deref());
                let ids = view.namespaces.get(&name)?;
                let ns = cat.tools()[ids[0]].namespace.as_ref()?;
                Some(json!({"name": ns.name, "description": ns.description, "instructions": ns.instructions,
                    "tools": ids.iter().map(|&id| { let t = &cat.tools()[id]; json!({"name": t.name, "id": to_codemode_identifier(&t.name), "description": t.description}) }).collect::<Vec<_>>() }).to_string())
            })).map_err(|e| e.to_string())?;

            let warned_cwd = Arc::new(AtomicBool::new(false));
            let call_fn = Function::new(
                ctx.clone(),
                Async(move |raw_name: String, args_json: String| {
                    let wait = call_wait.clone();
                    let tools = Arc::clone(&tools_host);
                    let session = parent_session.clone();
                    let parent_call_id = parent_call_id.clone();
                    let updates = updates.clone();

                    let child_cancel = nested_cancel.clone();
                    let warned_cwd = Arc::clone(&warned_cwd);
                    let warnings = Arc::clone(&logs_host);
                    let nested = Arc::clone(&nested_host);
                    let attachments = Arc::clone(&attachments_host);
                    let seq = Arc::clone(&seq_host);
                    async move {
                        if !callable_catalog(&tools, session.as_deref()).1.describe.contains_key(&raw_name) && let Err(error) = wait.wait(&tools, session.as_deref(), &raw_name).await {
                            return Ok(json!({"ok":false,"error":error}).to_string());
                        }
                        let (catalog, view) = callable_catalog(&tools, session.as_deref());
                        let Some(id) = view.resolve(&raw_name) else {
                            return Ok(json!({"ok":false,"error":format!("Unknown or ambiguous tool {raw_name}; check await api({raw_name:?})")}).to_string());
                        };
                        let raw_name = catalog.tools()[id].name.clone();
                        let n = seq.fetch_add(1, Ordering::SeqCst) + 1;
                        let call_id = format!("cm/{n}");
                        let Ok(parsed_args) = serde_json::from_str::<Value>(&args_json) else {
                            return Ok(json!({"ok":false,"error":"Invalid JSON tool arguments"}).to_string());
                        };
                        let tool = &catalog.tools()[id];
                        if raw_name == "bash" && tool.namespace.is_none()
                            && parsed_args.get("cwd").is_some()
                            && tool.parameters.pointer("/properties/cwd").is_none()
                            && !warned_cwd.swap(true, Ordering::Relaxed)
                        {
                            warnings.lock().unwrap().push("[warn] tools.bash ignores cwd and runs in the session workspace. Omit cwd or use cd inside command.".into());
                        }
                        let args_preview = preview_json(&parsed_args, ARGS_PREVIEW_CHARS);

                        let (slot, preview) = {
                            let mut list = nested.lock().unwrap();
                            let slot = list.len();
                            list.push(CodemodeNestedCall { error: String::new(), id: call_id, name: raw_name.clone(), args_preview, status: "⏳".into(), duration_ms: 0, blocked: false });
                            (slot, updates.as_ref().map(|_| format_preview_calls(&list)))
                        };
                        if let (Some(cb), Some(preview)) = (&updates, preview) { cb(ToolUpdate {preview, details: None}); }

                        let t0 = Instant::now();
                        let mut exec = ToolExecution::new(raw_name, parsed_args, session);
                        exec.parent_call_id = Some(parent_call_id);
                        let res = tools.execute_nested(exec, child_cancel, None).await;
                        let elapsed = t0.elapsed().as_millis() as u64;

                        let preview = {
                            let mut list = nested.lock().unwrap();
                            if let Some(entry) = list.get_mut(slot) {
                                entry.status = if res.is_error { "✗" } else { "✓" }.into();
                                entry.duration_ms = elapsed;
                                entry.blocked = res.blocked;
                                if res.is_error || res.blocked {
                                    // execute_nested redacts secrets before returning to the sandbox.
                                    let message = res.error.as_ref().map_or(res.content.as_str(), |e| e.message.as_str());
                                    entry.error = message.trim().chars().take(256).collect();
                                }
                                updates.as_ref().map(|_| format_preview_calls(&list))
                            } else { None }
                        };
                        if let (Some(cb), Some(preview)) = (&updates, preview) { cb(ToolUpdate {preview, details: None}); }

                        let mut structured = res.structured_content;
                        if !res.images.is_empty() {
                            if let Some(value) = &mut structured {
                                let payloads: Vec<_> = res.images.iter().map(|image| image.data.as_ref()).collect();
                                mizar_tools::omit_image_data(value, &payloads);
                            } else {
                                let metadata: Vec<_> = res.images.iter().map(|image| json!({
                                    "media_type": image.media_type, "width": image.width, "height": image.height
                                })).collect();
                                structured = Some(json!({"text": res.content, "images": metadata}));
                            }
                            let mut kept = attachments.lock().unwrap();
                            kept.extend(res.images.into_iter().map(|image| (n, image)));
                            kept.sort_by_key(|(call, _)| *call);
                            kept.truncate(MAX_IMAGES_PER_MESSAGE + 1);
                        }
                        if res.is_error {
                            Ok::<_, rquickjs::Error>(
                                json!({ "ok": false, "error": res.content }).to_string(),
                            )
                        } else {
                            let val = structured.unwrap_or(Value::String(res.content));
                            Ok::<_, rquickjs::Error>(
                                json!({ "ok": true, "value": val }).to_string(),
                            )
                        }
                    }
                }),
            )
            .map_err(|e| e.to_string())?;
            globals
                .set("__host_call_tool", call_fn)
                .map_err(|e| e.to_string())?;

            ctx.eval::<(), _>(PRELUDE_JS)
                .catch(&ctx)
                .map_err(|e| format!("Prelude error: {e}"))?;

            let wrapped = format!(
                "(async () => {{\n  try {{\n    const __v = await (async () => {{\n{code}\n    }})();\n    __host_clear_exit();\n    return __v === undefined ? null : JSON.stringify(__v, __number);\n  }} catch (__e) {{\n    if (!(__e && __e.__codemodeExit === true)) {{\n      __host_clear_exit();\n    }}\n    throw __e;\n  }}\n}})()"
            );
            let mut opts = EvalOptions::default();
            opts.promise = false;
            opts.strict = false;
            let promise: Promise = ctx
                .eval_with_options(wrapped, opts)
                .catch(&ctx)
                .map_err(|e| e.to_string())?;

            let awaited: JsValue = promise
                .into_future::<JsValue>()
                .await
                .catch(&ctx)
                .map_err(|e| format!("{e}"))?;

            let ret_str = awaited.as_string().and_then(|s| s.to_string_lossy().ok());
            Ok(ret_str)
        }));
        tokio::select! {
            biased;
            res = &mut eval_fut => res,
            _ = call_ctx.cancel.cancelled() => {
                script_cancel.cancel();
                Ok(Err("Script aborted".to_string()))
            }
            _ = tokio::time::sleep_until(deadline) => {
                timed_out_hit.store(true, Ordering::SeqCst);
                script_cancel.cancel();
                Ok(Err(format!("Script timed out after {timeout_ms}ms")))
            }
        }
    };
    let mut script_outcome: Result<Option<String>, String> = match eval_outcome {
        Ok(outcome) => outcome,
        Err(job_err) => {
            let aborted_or_timed_out = call_ctx.cancel.is_cancelled()
                || timed_out_hit.load(Ordering::SeqCst)
                || started.elapsed() >= timeout;
            Err(resolve_job_error(&qctx, &job_err, &exit_signal, aborted_or_timed_out).await)
        }
    };

    if script_outcome.is_ok()
        && !call_ctx.cancel.is_cancelled()
        && !timed_out_hit.load(Ordering::SeqCst)
    {
        let idle_res = tokio::select! {
            biased;
            res = rt.idle() => Some(res),
            _ = call_ctx.cancel.cancelled() => {
                script_cancel.cancel();
                None
            }
            _ = tokio::time::sleep_until(deadline) => {
                timed_out_hit.store(true, Ordering::SeqCst);
                script_cancel.cancel();
                None
            }
        };
        if let Some(Err(job_err)) = idle_res {
            let aborted_or_timed_out = call_ctx.cancel.is_cancelled()
                || timed_out_hit.load(Ordering::SeqCst)
                || started.elapsed() >= timeout;
            let err_msg =
                resolve_job_error(&qctx, &job_err, &exit_signal, aborted_or_timed_out).await;
            script_cancel.cancel();
            script_outcome = Err(err_msg);
        }
    } else {
        script_cancel.cancel();
    }

    let calls_snapshot = std::mem::take(&mut *nested_calls.lock().unwrap());
    let mut logs_snapshot = std::mem::take(&mut *logs.lock().unwrap());
    let recorded_exit = exit_signal.lock().unwrap().clone();

    let outcome = if call_ctx.cancel.is_cancelled() {
        ScriptOutcome::Aborted
    } else if timed_out_hit.load(Ordering::SeqCst)
        || (script_outcome.is_err() && started.elapsed() >= timeout)
    {
        ScriptOutcome::TimedOut { timeout_ms }
    } else if script_outcome.is_err()
        && let ScriptExitSignal::Requested(message) = recorded_exit
    {
        ScriptOutcome::Exited { message }
    } else {
        match script_outcome {
            Ok(returned_json) => ScriptOutcome::Completed { returned_json },
            Err(message) => ScriptOutcome::Failed { message },
        }
    };

    let (is_error, returned_val, error_msg) = match outcome {
        ScriptOutcome::Completed { returned_json } => {
            session_store.commit(session_key, &store_state)?;
            (false, returned_json, None)
        }
        ScriptOutcome::Exited { message } => {
            session_store.commit(session_key, &store_state)?;
            if let Some(msg) = message.filter(|m| !m.trim().is_empty()) {
                logs_snapshot.push(msg);
            }
            (false, None, None)
        }
        ScriptOutcome::Aborted => (
            true,
            None,
            Some(format!("Script aborted{}", waiting.detail())),
        ),
        ScriptOutcome::TimedOut { timeout_ms } => (
            true,
            None,
            Some(format!(
                "Script timed out after {timeout_ms}ms{}",
                waiting.detail()
            )),
        ),
        ScriptOutcome::Failed { message } => (true, None, Some(message)),
    };

    let structured = returned_val
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok());
    let mut sections = Vec::new();
    let mut suffix = None;
    let mut failure_sections = None;
    if is_error {
        let store_line =
            "Session store: previous values retained. This run's staged writes were discarded.";
        let calls_summary = format_failure_nested_summary(&calls_snapshot);
        let summary = format!("Script failed\n\n{store_line}\n{calls_summary}");
        let summary_lines = summary.lines().count();
        sections.push(summary);
        if let Some(err) = &error_msg {
            let (bounded_err, err_truncated) = bound_failure_error_section(err);
            failure_sections = Some((summary_lines, bounded_err.split('\n').count()));
            sections.push(format!("Script error:\n{bounded_err}"));
            if err_truncated {
                suffix = Some(format!("Full script error:\n{err}"));
            }
        }
    } else {
        sections.push("Script completed".to_string());
        if let Some(raw) = returned_val {
            let pretty = match &structured {
                Some(Value::String(s)) => s.clone(),
                Some(v) => serde_json::to_string_pretty(v)?,
                None => raw,
            };
            suffix = Some(format!("Return value:\n{pretty}"));
        }
    }
    let output = logs_snapshot
        .finish(sections.join("\n\n"), is_error, suffix)
        .await;

    let mut details = json!({
        "nested_calls": calls_snapshot,
        "duration_ms": started.elapsed().as_millis() as u64,
        "truncated": output.truncated,
    });
    if let Some((summary_lines, error_lines)) = failure_sections {
        details["failure_sections"] = json!({
            "summary_lines": summary_lines,
            "error_lines": error_lines,
            "output_lines": output.log_lines,
        });
    }
    Ok(ToolOutput {
        content: output.content,
        images: attachments
            .lock()
            .unwrap()
            .drain(..)
            .map(|(_, image)| image)
            .collect(),
        is_error,
        structured_content: structured,
        details: Some(details),
        nested_calls: calls_snapshot.into_iter().map(Into::into).collect(),
        ..ToolOutput::default()
    })
}
