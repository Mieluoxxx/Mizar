use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cordis::{BoxFuture, Cleanup, Context, CordisError, Next};
use mizar_agent_loop::{
    AgentUserPromptSubmitEvent, EVENT_AGENT_USER_PROMPT_SUBMIT, HOOK_USER_PROMPT_SOURCE,
    HookContextNote,
};
use mizar_tools::{
    EVENT_TOOLS_POST_EXECUTE, EVENT_TOOLS_PRE_EXECUTE, PRIORITY_PRE_EXECUTE_EXTERNAL_HOOKS,
    PostExecuteInput, PreExecuteDecision, ToolAnnotations, ToolContextNote, ToolDefinition,
    ToolExecution, ToolExecutionMode, ToolExposure, ToolResult, ToolRuntime,
};
use rquickjs::function::{Async, Func};
use rquickjs::{AsyncContext, AsyncRuntime, CatchResultExt, Function, Module, Promise};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

const JS_PLUGIN_MEMORY_LIMIT_BYTES: usize = 16 * 1024 * 1024;
const JS_PLUGIN_STACK_SIZE_BYTES: usize = 512 * 1024;
const JS_VALIDATE_TIMEOUT: Duration = Duration::from_secs(3);
const JS_TOOL_TIMEOUT: Duration = Duration::from_secs(30);
const JS_EVENT_TIMEOUT: Duration = Duration::from_secs(5);
const JS_MAX_NESTED_DEPTH: usize = 4;

tokio::task_local! {
    static JS_CALL_STACK: Vec<String>;
}

pub const ALLOWED_JS_EVENTS: &[&str] = &[
    EVENT_AGENT_USER_PROMPT_SUBMIT,
    EVENT_TOOLS_PRE_EXECUTE,
    EVENT_TOOLS_POST_EXECUTE,
];

#[derive(Clone)]
pub(crate) struct ProjectScope {
    pub workspace: PathBuf,
    pub validate: Arc<dyn Fn() -> bool + Send + Sync>,
}

fn session_matches_workspace(
    tools_rt: &ToolRuntime,
    session_id: Option<&str>,
    project: Option<&ProjectScope>,
) -> bool {
    project.is_none_or(|scope| {
        session_id
            .and_then(|sid| tools_rt.session_config(sid))
            .is_none_or(|cfg| cfg.matches_workspace(&scope.workspace))
            && (scope.validate)()
    })
}

#[derive(Debug, Clone)]
pub struct JsToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Debug, Clone)]
pub struct ValidatedJsPlugin {
    pub plugin_id: String,
    pub root: PathBuf,
    pub entry: PathBuf,
    pub source: Arc<str>,
    pub tools: Vec<JsToolSpec>,
    pub events: Vec<String>,
}

const INSPECT_HARNESS: &str = r#"
export function __inspect(mod) {
  const def = mod && mod.default;
  if (!def || typeof def !== "object") {
    throw new Error("JS plugin must use `export default { tools?: [...], events?: {...} }`");
  }
  const tools = [];
  if (def.tools !== undefined) {
    if (!Array.isArray(def.tools)) {
      throw new Error("`tools` must be an array");
    }
    const seen = new Set();
    for (const t of def.tools) {
      if (!t || typeof t !== "object") throw new Error("each tool must be an object");
      if (typeof t.name !== "string" || !/^[a-zA-Z0-9_-]{1,64}$/.test(t.name)) {
        throw new Error(`invalid tool name: ${String(t.name)}`);
      }
      if (seen.has(t.name)) throw new Error(`duplicate tool name: ${t.name}`);
      seen.add(t.name);
      if (typeof t.description !== "string" || !t.description.trim()) {
        throw new Error(`tool \`${t.name}\` requires a non-empty description`);
      }
      if (typeof t.run !== "function") {
        throw new Error(`tool \`${t.name}\` requires a run(args, ctx) function`);
      }
      let parameters;
      if (t.parameters === undefined) {
        parameters = { type: "object", properties: {} };
      } else if (!t.parameters || typeof t.parameters !== "object" || Array.isArray(t.parameters)) {
        throw new Error(`tool \`${t.name}\` parameters must be a JSON Schema object`);
      } else if (t.parameters.type !== "object") {
        throw new Error(`tool \`${t.name}\` parameters schema must have type "object"`);
      } else {
        parameters = t.parameters;
      }
      tools.push({ name: t.name, description: t.description, parameters });
    }
  }
  const events = [];
  if (def.events !== undefined) {
    if (!def.events || typeof def.events !== "object" || Array.isArray(def.events)) {
      throw new Error("`events` must be an object mapping event name to handler function");
    }
    for (const [k, fn] of Object.entries(def.events)) {
      if (typeof fn !== "function") {
        throw new Error(`event \`${k}\` handler must be a function`);
      }
      events.push(k);
    }
  }
  return JSON.stringify({ tools, events });
}
"#;

const CALL_CTX_PRELUDE: &str = r#"
function __makeCtx(pluginId, pluginRoot, sessionId) {
  const tools = new Proxy({}, {
    get(_target, prop) {
      if (typeof prop !== "string") return undefined;
      return async (args) => {
        const raw = await __host_call_tool(prop, JSON.stringify(args === undefined ? {} : args));
        const parsed = JSON.parse(raw);
        if (parsed && parsed.__error) {
          throw new Error(String(parsed.__error));
        }
        return parsed.value;
      };
    }
  });
  return { plugin: { id: pluginId, root: pluginRoot }, sessionId, tools };
}
const console = {
  log: (...args) => __host_log(args.map((a) => typeof a === "string" ? a : JSON.stringify(a)).join(" ")),
  warn: (...args) => __host_log(args.map((a) => typeof a === "string" ? a : JSON.stringify(a)).join(" ")),
  error: (...args) => __host_log(args.map((a) => typeof a === "string" ? a : JSON.stringify(a)).join(" ")),
};
"#;

async fn init_runtime(
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<(AsyncRuntime, AsyncContext), String> {
    let started = Instant::now();
    let rt = AsyncRuntime::new().map_err(|e| format!("Failed to init QuickJS runtime: {e}"))?;
    rt.set_memory_limit(JS_PLUGIN_MEMORY_LIMIT_BYTES).await;
    rt.set_max_stack_size(JS_PLUGIN_STACK_SIZE_BYTES).await;
    rt.set_interrupt_handler(Some(Box::new(move || {
        cancel.is_cancelled() || started.elapsed() >= timeout
    })))
    .await;
    let qctx = AsyncContext::full(&rt)
        .await
        .map_err(|e| format!("Failed to init QuickJS context: {e}"))?;
    Ok((rt, qctx))
}

fn format_caught(err: rquickjs::CaughtError<'_>) -> String {
    match err {
        rquickjs::CaughtError::Error(e) => e.to_string(),
        rquickjs::CaughtError::Exception(ex) => ex.message().unwrap_or_else(|| format!("{ex:?}")),
        rquickjs::CaughtError::Value(v) => format!("{v:?}"),
    }
}

fn install_console(ctx: &rquickjs::Ctx<'_>, logs: Arc<Mutex<Vec<String>>>) -> Result<(), String> {
    ctx.globals()
        .set(
            "__host_log",
            Func::from(move |line: String| {
                let mut g = logs
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if g.len() < 64 {
                    g.push(line);
                }
            }),
        )
        .map_err(|e| e.to_string())?;
    Ok(())
}

pub async fn validate_js_plugin(
    plugin_id: &str,
    root: &std::path::Path,
    entry: &std::path::Path,
    expected_sha256: Option<&str>,
) -> Result<ValidatedJsPlugin, String> {
    let bytes = std::fs::read(entry).map_err(|e| format!("{}: {e}", entry.display()))?;
    if let Some(expected) = expected_sha256 {
        let actual = mizar_tools::sha256_hex(&bytes);
        if actual != expected {
            return Err(format!(
                "JS plugin `{plugin_id}` digest mismatch (expected {expected}, got {actual}); re-approve project trust"
            ));
        }
    }
    validate_js_bytes(plugin_id, root, entry, bytes).await
}

pub(crate) async fn validate_js_bytes(
    plugin_id: &str,
    root: &std::path::Path,
    entry: &std::path::Path,
    bytes: Vec<u8>,
) -> Result<ValidatedJsPlugin, String> {
    let source =
        String::from_utf8(bytes).map_err(|e| format!("{}: invalid UTF-8: {e}", entry.display()))?;
    let cancel = CancellationToken::new();
    let (_rt, qctx) = init_runtime(JS_VALIDATE_TIMEOUT, cancel).await?;
    let logs = Arc::new(Mutex::new(Vec::new()));
    let mod_name = format!("plugin:{plugin_id}");
    let raw_json: String = tokio::time::timeout(
        JS_VALIDATE_TIMEOUT,
        qctx.async_with(async |ctx| {
            install_console(&ctx, Arc::clone(&logs))?;
            ctx.globals()
                .set(
                    "__host_call_tool",
                    Func::from(|_name: String, _args: String| {
                        Ok::<String, rquickjs::Error>(
                            json!({ "__error": "ctx.tools cannot be called during validation" })
                                .to_string(),
                        )
                    }),
                )
                .map_err(|e| e.to_string())?;
            ctx.eval::<(), _>(CALL_CTX_PRELUDE)
                .catch(&ctx)
                .map_err(format_caught)?;
            let (user_mod, user_promise) =
                Module::declare(ctx.clone(), mod_name.as_str(), source.as_str())
                    .catch(&ctx)
                    .map_err(format_caught)?
                    .eval()
                    .catch(&ctx)
                    .map_err(format_caught)?;
            let () = user_promise
                .into_future()
                .await
                .catch(&ctx)
                .map_err(format_caught)?;
            let user_ns: rquickjs::Object =
                user_mod.namespace().catch(&ctx).map_err(format_caught)?;
            let (inspect_mod, inspect_promise) =
                Module::declare(ctx.clone(), "__mizar_inspect__", INSPECT_HARNESS)
                    .catch(&ctx)
                    .map_err(format_caught)?
                    .eval()
                    .catch(&ctx)
                    .map_err(format_caught)?;
            let () = inspect_promise
                .into_future()
                .await
                .catch(&ctx)
                .map_err(format_caught)?;
            let inspect_fn: Function = inspect_mod.get("__inspect").map_err(|e| e.to_string())?;
            let out: String = inspect_fn
                .call((user_ns,))
                .catch(&ctx)
                .map_err(format_caught)?;
            Ok::<String, String>(out)
        }),
    )
    .await
    .map_err(|_| format!("JS plugin `{plugin_id}` validation timed out"))?
    .map_err(|e| format!("JS plugin `{plugin_id}` runtime error: {e}"))??;

    let parsed: Value = serde_json::from_str(&raw_json).map_err(|e| e.to_string())?;
    let mut tools = Vec::new();
    if let Some(arr) = parsed.get("tools").and_then(Value::as_array) {
        for t in arr {
            let name = t
                .get("name")
                .and_then(Value::as_str)
                .ok_or("missing tool name")?
                .to_string();
            let description = t
                .get("description")
                .and_then(Value::as_str)
                .ok_or("missing tool description")?
                .to_string();
            let parameters = t
                .get("parameters")
                .cloned()
                .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
            if !parameters.is_object()
                || parameters.get("type").and_then(Value::as_str) != Some("object")
                || !mizar_mcp::is_mcp_input_schema_declarable(&parameters)
            {
                return Err(format!(
                    "tool `{name}` parameters must be a valid object JSON Schema compatible with model declarations"
                ));
            }
            tools.push(JsToolSpec {
                name,
                description,
                parameters,
            });
        }
    }
    let mut events = Vec::new();
    if let Some(arr) = parsed.get("events").and_then(Value::as_array) {
        for ev in arr {
            let ev_name = ev
                .as_str()
                .ok_or("event name must be a string")?
                .to_string();
            if !ALLOWED_JS_EVENTS.contains(&ev_name.as_str()) {
                return Err(format!(
                    "unsupported JS plugin event `{ev_name}` (allowed: {})",
                    ALLOWED_JS_EVENTS.join(", ")
                ));
            }
            events.push(ev_name);
        }
    }
    Ok(ValidatedJsPlugin {
        plugin_id: plugin_id.to_string(),
        root: root.to_path_buf(),
        entry: entry.to_path_buf(),
        source: Arc::from(source),
        tools,
        events,
    })
}

async fn rollback_cleanups(cleanups: Vec<Cleanup>) {
    for cleanup in cleanups.into_iter().rev() {
        match cleanup {
            Cleanup::Sync(f) => f(),
            Cleanup::Async(f) => f().await,
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn invoke_js_export(
    plugin_id: &str,
    root: &std::path::Path,
    source: Arc<str>,
    kind: &str,
    target_name: &str,
    payload: Value,
    session_id: Option<String>,
    parent_ctx: Context,
    tools_rt: Arc<ToolRuntime>,
    project: Option<ProjectScope>,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<Value, String> {
    let call_key = format!("{plugin_id}:{kind}:{target_name}");
    let next_stack = JS_CALL_STACK
        .try_with(|stack| {
            if stack.contains(&call_key) {
                return Err(format!("JS plugin call cycle detected at `{call_key}`"));
            }
            if stack.len() >= JS_MAX_NESTED_DEPTH {
                return Err(format!(
                    "JS plugin nested call depth limit ({JS_MAX_NESTED_DEPTH}) exceeded at `{call_key}`"
                ));
            }
            let mut next = stack.clone();
            next.push(call_key.clone());
            Ok(next)
        })
        .unwrap_or_else(|_| Ok(vec![call_key.clone()]))?;

    let child_cancel = cancel.child_token();
    let (_rt, qctx) = init_runtime(timeout, child_cancel.clone()).await?;
    let logs = Arc::new(Mutex::new(Vec::new()));
    let logs_eval = Arc::clone(&logs);
    let mod_name = format!("plugin:{plugin_id}");
    let root_str = root.display().to_string();
    let payload_str = payload.to_string();
    let plugin_id_owned = plugin_id.to_string();
    let target_owned = target_name.to_string();
    let kind_owned = kind.to_string();
    let nested_cancel = child_cancel.clone();

    let eval_fut = JS_CALL_STACK.scope(next_stack, async move {
        qctx.async_with(async |ctx| {
            install_console(&ctx, logs_eval)?;
            let tools_for_cb = Arc::clone(&tools_rt);
            let sid_for_cb = session_id.clone();
            let cancel_for_cb = nested_cancel.clone();
            let call_tool = Function::new(
                ctx.clone(),
                Async(move |name: String, args_json: String| {
                    let rt = Arc::clone(&tools_for_cb);
                    let sid = sid_for_cb.clone();
                    let scope = project.clone();
                    let cancel = cancel_for_cb.clone();
                    async move {
                        let args: Value = match serde_json::from_str(&args_json) {
                            Ok(v) => v,
                            Err(e) => {
                                return json!({ "__error": format!("invalid tool args JSON: {e}") })
                                    .to_string();
                            }
                        };
                        if scope.as_ref().is_some_and(|scope| !(scope.validate)()) {
                            return json!({"__error": "Plugin approval is no longer valid"})
                                .to_string();
                        }
                        let res = rt
                            .execute_nested_in_workspace(
                                ToolExecution::new(name, args, sid),
                                cancel,
                                scope.as_ref().map(|s| s.workspace.as_path()),
                            )
                            .await;
                        if res.is_error {
                            json!({ "__error": res.content }).to_string()
                        } else if let Ok(v) = serde_json::from_str::<Value>(&res.content) {
                            json!({ "value": v }).to_string()
                        } else {
                            json!({ "value": res.content }).to_string()
                        }
                    }
                }),
            )
            .map_err(|e| e.to_string())?;
            ctx.globals()
                .set("__host_call_tool", call_tool)
                .map_err(|e| e.to_string())?;
            ctx.eval::<(), _>(CALL_CTX_PRELUDE)
                .catch(&ctx)
                .map_err(format_caught)?;
            let (user_mod, user_promise) =
                Module::declare(ctx.clone(), mod_name.as_str(), source.as_ref())
                    .catch(&ctx)
                    .map_err(format_caught)?
                    .eval()
                    .catch(&ctx)
                    .map_err(format_caught)?;
            let () = user_promise
                .into_future()
                .await
                .catch(&ctx)
                .map_err(format_caught)?;
            let user_ns: rquickjs::Object =
                user_mod.namespace().catch(&ctx).map_err(format_caught)?;
            let def: rquickjs::Object =
                user_ns.get("default").catch(&ctx).map_err(format_caught)?;
            let run_fn: Function = ctx
                .eval(
                    r#"(async (def, kind, name, payloadJson, pluginId, pluginRoot, sessionId) => {
  const ctx = __makeCtx(pluginId, pluginRoot, sessionId || null);
  const payload = JSON.parse(payloadJson);
  let out;
  if (kind === "tool") {
    const t = (def.tools || []).find((it) => it && it.name === name);
    if (!t || typeof t.run !== "function") throw new Error(`tool \`${name}\` not found`);
    out = await t.run(payload, ctx);
  } else {
    const fn = def.events && def.events[name];
    if (typeof fn !== "function") return null;
    out = await fn(payload, ctx);
  }
  return out === undefined ? null : JSON.stringify(out);
})"#,
                )
                .catch(&ctx)
                .map_err(format_caught)?;
            let prom: Promise = run_fn
                .call((
                    def,
                    kind_owned.as_str(),
                    target_owned.as_str(),
                    payload_str.as_str(),
                    plugin_id_owned.as_str(),
                    root_str.as_str(),
                    session_id.as_deref(),
                ))
                .catch(&ctx)
                .map_err(format_caught)?;
            let maybe_json: Option<String> = prom
                .into_future()
                .await
                .catch(&ctx)
                .map_err(format_caught)?;
            Ok::<Option<String>, String>(maybe_json)
        })
        .await
    });

    let call_result = tokio::select! {
        res = eval_fut => res.map_err(|e| format!("JS plugin `{plugin_id}` runtime error: {e}"))??,
        () = cancel.cancelled() => {
            child_cancel.cancel();
            return Err(format!("JS plugin `{plugin_id}` ({kind} `{target_name}`) cancelled"));
        }
        () = tokio::time::sleep(timeout) => {
            child_cancel.cancel();
            return Err(format!("JS plugin `{plugin_id}` ({kind} `{target_name}`) timed out"));
        }
    };

    let logger = parent_ctx.logger_named(format!("plugin:{plugin_id}"));
    for line in logs
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .drain(..)
    {
        logger.info(line);
    }

    match call_result {
        None => Ok(Value::Null),
        Some(raw) => serde_json::from_str(&raw).map_err(|e| e.to_string()),
    }
}

pub(crate) async fn mount_js_plugin(
    ctx: &Context,
    tools_rt: Arc<ToolRuntime>,
    spec: ValidatedJsPlugin,
    project: Option<ProjectScope>,
) -> Result<Vec<Cleanup>, String> {
    let mut cleanups = Vec::new();
    let logger = ctx.logger_named(format!("plugin:{}", spec.plugin_id));

    for tool in &spec.tools {
        let plugin_id = spec.plugin_id.clone();
        let root = spec.root.clone();
        let source = Arc::clone(&spec.source);
        let tool_name = tool.name.clone();
        let tools_for_exec = Arc::clone(&tools_rt);
        let auth_ws = project.clone();
        let mut def = ToolDefinition::async_rich_tool(
            tool.name.clone(),
            tool.description.clone(),
            tool.parameters.clone(),
            move |args, call_ctx| {
                let plugin_id = plugin_id.clone();
                let root = root.clone();
                let source = Arc::clone(&source);
                let tool_name = tool_name.clone();
                let tools_for_exec = Arc::clone(&tools_for_exec);
                let auth_ws = auth_ws.clone();
                async move {
                    if !session_matches_workspace(
                        &tools_for_exec,
                        call_ctx.exec.session_id.as_deref(),
                        auth_ws.as_ref(),
                    ) {
                        return Err(format!(
                            "project JS plugin `{plugin_id}` is not authorized for this session workspace"
                        )
                        .into());
                    }
                    let val = invoke_js_export(
                        &plugin_id,
                        &root,
                        source,
                        "tool",
                        &tool_name,
                        args,
                        call_ctx.exec.session_id.clone(),
                        call_ctx.ctx.clone(),
                        tools_for_exec,
                        auth_ws,
                        JS_TOOL_TIMEOUT,
                        call_ctx.cancel.clone(),
                    )
                    .await?;
                    let text = match val {
                        Value::Null => String::new(),
                        Value::String(s) => s,
                        other => serde_json::to_string_pretty(&other).unwrap_or_default(),
                    };
                    Ok(mizar_tools::ToolOutput::text(text))
                }
            },
        )
        .with_exposure(ToolExposure::Direct)
        .with_default_active(true)
        .with_execution_mode(ToolExecutionMode::Sequential)
        .with_annotations(ToolAnnotations::default());

        def.authorized_workspace = project.as_ref().map(|scope| scope.workspace.clone());
        match tools_rt.register_stable_loadout(def) {
            Ok(cleanup) => cleanups.push(cleanup),
            Err(e) => {
                rollback_cleanups(cleanups).await;
                return Err(format!("register JS tool `{}` failed: {e}", tool.name));
            }
        }
    }

    for event_name in &spec.events {
        let reg_result: Result<Cleanup, String> = match event_name.as_str() {
            EVENT_AGENT_USER_PROMPT_SUBMIT => {
                let plugin_id = spec.plugin_id.clone();
                let root = spec.root.clone();
                let source = Arc::clone(&spec.source);
                let pctx = ctx.clone();
                let tools_for_ev = Arc::clone(&tools_rt);
                let auth_ws = project.clone();
                let log = logger.clone();
                ctx.on_serial::<AgentUserPromptSubmitEvent, (), _, _>(
                    EVENT_AGENT_USER_PROMPT_SUBMIT,
                    move |ev: AgentUserPromptSubmitEvent| {
                        let plugin_id = plugin_id.clone();
                        let root = root.clone();
                        let source = Arc::clone(&source);
                        let pctx = pctx.clone();
                        let tools_for_ev = Arc::clone(&tools_for_ev);
                        let auth_ws = auth_ws.clone();
                        let log = log.clone();
                        async move {
                            if !session_matches_workspace(
                                &tools_for_ev,
                                Some(ev.session.id.as_str()),
                                auth_ws.as_ref(),
                            ) {
                                return None;
                            }
                            let payload = json!({
                                "event": EVENT_AGENT_USER_PROMPT_SUBMIT,
                                "session_id": ev.session.id,
                                "prompt": ev.input,
                                "is_subagent": ev.is_subagent,
                            });
                            match invoke_js_export(
                                &plugin_id,
                                &root,
                                source,
                                "event",
                                EVENT_AGENT_USER_PROMPT_SUBMIT,
                                payload,
                                Some(ev.session.id.clone()),
                                pctx,
                                tools_for_ev,
                                auth_ws,
                                JS_EVENT_TIMEOUT,
                                ev.cancel.clone(),
                            )
                            .await
                            {
                                Ok(Value::Object(map)) => {
                                    let mut dec = ev
                                        .decision
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                    if let Some(reason) = map.get("deny").and_then(Value::as_str) {
                                        dec.denied_reason = Some(reason.to_string());
                                        dec.contexts.clear();
                                    } else if let Some(text) =
                                        map.get("context").and_then(Value::as_str)
                                    {
                                        dec.contexts.push(HookContextNote {
                                            source: format!(
                                                "{HOOK_USER_PROMPT_SOURCE}:js:{plugin_id}"
                                            ),
                                            text: text.to_string(),
                                        });
                                    }
                                }
                                Ok(_) => {}
                                Err(err) => log.error(format!("event error: {err}")),
                            }
                            None
                        }
                    },
                )
                .map(|handle| {
                    Cleanup::async_fn(move || async move {
                        handle.dispose().await;
                    })
                })
                .map_err(|e| e.to_string())
            }
            EVENT_TOOLS_PRE_EXECUTE => {
                let plugin_id = spec.plugin_id.clone();
                let root = spec.root.clone();
                let source = Arc::clone(&spec.source);
                let pctx = ctx.clone();
                let tools_for_ev = Arc::clone(&tools_rt);
                let auth_ws = project.clone();
                let log = logger.clone();
                ctx.on_waterfall_with(
                    EVENT_TOOLS_PRE_EXECUTE,
                    move |exec: ToolExecution,
                          next: Next<ToolExecution, BoxFuture<'static, PreExecuteDecision>>| {
                        let plugin_id = plugin_id.clone();
                        let root = root.clone();
                        let source = Arc::clone(&source);
                        let pctx = pctx.clone();
                        let tools_for_ev = Arc::clone(&tools_for_ev);
                        let auth_ws = auth_ws.clone();
                        let log = log.clone();
                        Box::pin(async move {
                            if exec.nested
                                || auth_ws.as_ref().is_some_and(|scope| !exec.matches_workspace(&scope.workspace))
                                || !session_matches_workspace(
                                    &tools_for_ev,
                                    exec.session_id.as_deref(),
                                    auth_ws.as_ref(),
                                )
                            {
                                return next.call(exec).await;
                            }
                            let payload = json!({
                                "event": EVENT_TOOLS_PRE_EXECUTE,
                                "tool_name": exec.name,
                                "tool_input": exec.args,
                                "session_id": exec.session_id,
                                "call_id": exec.call_id,
                            });
                            match invoke_js_export(
                                &plugin_id,
                                &root,
                                source,
                                "event",
                                EVENT_TOOLS_PRE_EXECUTE,
                                payload,
                                exec.session_id.clone(),
                                pctx,
                                tools_for_ev,
                                auth_ws,
                                JS_EVENT_TIMEOUT,
                                CancellationToken::new(),
                            )
                            .await
                            {
                                Ok(Value::Object(map)) => {
                                    if let Some(reason) = map.get("deny").and_then(Value::as_str) {
                                        return PreExecuteDecision::deny(reason.to_string());
                                    }
                                }
                                Ok(_) => {}
                                Err(err) => log.error(format!("event error: {err}")),
                            }
                            next.call(exec).await
                        }) as BoxFuture<'static, PreExecuteDecision>
                    },
                    cordis::EventOptions {
                        priority: PRIORITY_PRE_EXECUTE_EXTERNAL_HOOKS,
                        ..Default::default()
                    },
                )
                .map(|handle| {
                    Cleanup::async_fn(move || async move {
                        handle.dispose().await;
                    })
                })
                .map_err(|e: CordisError| e.to_string())
            }
            EVENT_TOOLS_POST_EXECUTE => {
                let plugin_id = spec.plugin_id.clone();
                let root = spec.root.clone();
                let source = Arc::clone(&spec.source);
                let pctx = ctx.clone();
                let tools_for_ev = Arc::clone(&tools_rt);
                let auth_ws = project.clone();
                let log = logger.clone();
                ctx.on_waterfall(
                    EVENT_TOOLS_POST_EXECUTE,
                    move |input: PostExecuteInput,
                          next: Next<PostExecuteInput, BoxFuture<'static, ToolResult>>| {
                        let plugin_id = plugin_id.clone();
                        let root = root.clone();
                        let source = Arc::clone(&source);
                        let pctx = pctx.clone();
                        let tools_for_ev = Arc::clone(&tools_for_ev);
                        let auth_ws = auth_ws.clone();
                        let log = log.clone();
                        Box::pin(async move {
                            if input.result.blocked
                                || input.exec.nested
                                || auth_ws.as_ref().is_some_and(|scope| !input.exec.matches_workspace(&scope.workspace))
                                || !session_matches_workspace(
                                    &tools_for_ev,
                                    input.exec.session_id.as_deref(),
                                    auth_ws.as_ref(),
                                )
                            {
                                return next.call(input).await;
                            }
                            let payload = json!({
                                "event": EVENT_TOOLS_POST_EXECUTE,
                                "tool_name": input.exec.name,
                                "tool_input": input.exec.args,
                                "tool_result": {
                                    "content": input.result.content,
                                    "is_error": input.result.is_error,
                                },
                                "session_id": input.exec.session_id,
                                "call_id": input.exec.call_id,
                            });
                            let out = invoke_js_export(
                                &plugin_id,
                                &root,
                                source,
                                "event",
                                EVENT_TOOLS_POST_EXECUTE,
                                payload,
                                input.exec.session_id.clone(),
                                pctx,
                                tools_for_ev,
                                auth_ws,
                                JS_EVENT_TIMEOUT,
                                input.cancel.clone(),
                            )
                            .await;
                            let mut result = next.call(input).await;
                            match out {
                                Ok(Value::Object(map)) => {
                                    if let Some(note) = map.get("note").and_then(Value::as_str) {
                                        result.additional_contexts.push(ToolContextNote {
                                            source: format!("plugin-js:{plugin_id}"),
                                            text: note.to_string(),
                                        });
                                    }
                                }
                                Ok(_) => {}
                                Err(err) => log.error(format!("event error: {err}")),
                            }
                            result
                        }) as BoxFuture<'static, ToolResult>
                    },
                )
                .map(|handle| {
                    Cleanup::async_fn(move || async move {
                        handle.dispose().await;
                    })
                })
                .map_err(|e: CordisError| e.to_string())
            }
            _ => continue,
        };
        match reg_result {
            Ok(cleanup) => cleanups.push(cleanup),
            Err(err) => {
                rollback_cleanups(cleanups).await;
                return Err(err);
            }
        }
    }

    Ok(cleanups)
}
