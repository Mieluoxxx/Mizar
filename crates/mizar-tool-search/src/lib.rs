//! `tool_search` 插件：使用 BM25 检索当前会话未激活的 `Codemode`/`Deferred` 工具并动态加载到下一轮声明集。

pub mod ranker;

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use cordis::{BoxError, BoxFuture, Cleanup, Context, Inject, Plugin};
use mizar_tools::{
    EVENT_TOOLS_CHANGE, ToolAnnotations, ToolCatalog, ToolDefinition, ToolExecutionMode,
    ToolExposure, ToolNamespace, ToolOutput, ToolRuntime, ToolRuntimeInfo, ToolsContextExt,
};
use serde_json::{Value, json};

pub use ranker::{
    Bm25Index, Bm25Ranker, ToolSearchDocument, ToolSearchMatch, create_tool_search_document,
    tokenize,
};

pub const TOOL_SEARCH_TOOL_NAME: &str = "tool_search";
pub const DEFAULT_TOOL_SEARCH_LIMIT: usize = 8;

#[derive(Debug, Clone)]
pub struct ToolSearchConfig {
    /// 当存在任意外部 MCP `Codemode` 或 `Deferred` 工具时自动激活 `tool_search`（默认 true）。
    pub auto_enable: bool,
    pub default_limit: usize,
}

impl Default for ToolSearchConfig {
    fn default() -> Self {
        Self {
            auto_enable: true,
            default_limit: DEFAULT_TOOL_SEARCH_LIMIT,
        }
    }
}

pub fn is_searchable_exposure(exposure: ToolExposure) -> bool {
    matches!(exposure, ToolExposure::Codemode | ToolExposure::Deferred)
}

fn is_mcp_identity(name: &str, namespace: Option<&ToolNamespace>) -> bool {
    name.starts_with("mcp__") || namespace.is_some_and(|ns| ns.name.starts_with("mcp__"))
}

pub fn is_external_mcp_tool(info: &ToolRuntimeInfo) -> bool {
    is_mcp_identity(&info.name, info.namespace.as_ref())
}

pub fn is_searchable_tool(info: &ToolRuntimeInfo) -> bool {
    info.declarable && is_searchable_exposure(info.exposure) && is_external_mcp_tool(info)
}

fn searchable_definition(tool: &ToolDefinition) -> bool {
    tool.declarable
        && is_searchable_exposure(tool.exposure)
        && is_mcp_identity(&tool.name, tool.namespace.as_ref())
}

fn sync_auto_enable(tools: &ToolRuntime, active: &Mutex<bool>) {
    // 先按间接命名空间稳定声明，避免握手完成后首轮工具前缀漂移。
    let has_searchable =
        tools.has_matching_tool(searchable_definition) || !tools.namespace_statuses().is_empty();
    let changed = {
        let mut cur = active.lock().unwrap();
        let changed = *cur != has_searchable;
        *cur = has_searchable;
        changed
    };
    if changed {
        tools.set_auto_default_active(TOOL_SEARCH_TOOL_NAME, Some(has_searchable));
    }
}

pub fn search_index(catalog: &ToolCatalog) -> Arc<Bm25Index> {
    catalog.index(|infos| Bm25Index::new(infos.iter().map(create_tool_search_document)))
}

pub fn search_inactive_tools(
    tools: &ToolRuntime,
    session_id: Option<&str>,
    query: &str,
    limit: usize,
) -> Vec<ToolRuntimeInfo> {
    let active: HashSet<String> = match session_id {
        Some(sid) => tools.get_active_tools(sid).into_iter().collect(),
        None => tools
            .declared_infos(None)
            .iter()
            .map(|t| t.name.clone())
            .collect(),
    };

    let (catalog, candidates) =
        tools.matching_catalog(|tool| searchable_definition(tool) && !active.contains(&tool.name));
    let matches = search_index(&catalog).rank_candidates(
        &Bm25Ranker::default(),
        query,
        candidates,
        limit,
        ranker::SearchMode::Activate,
    );
    let matched_names: Vec<_> = matches
        .iter()
        .map(|(id, _)| catalog.tools()[*id].name.clone())
        .collect();
    if let Some(sid) = session_id {
        if !matched_names.is_empty() {
            tools.activate_tools(sid, &matched_names);
        }
    } else {
        for name in &matched_names {
            tools.set_global_active_override(name, true);
        }
    }

    matches
        .into_iter()
        .map(|(id, _)| catalog.tools()[id].clone())
        .collect()
}

#[derive(Default, Clone, Copy)]
pub struct ToolSearchPlugin;

impl Plugin for ToolSearchPlugin {
    type Config = ToolSearchConfig;

    fn name(&self) -> Option<&str> {
        Some("tool-search")
    }

    fn inject(&self) -> Inject {
        Inject::from(["tools"])
    }

    fn apply(
        &self,
        ctx: Context,
        config: Self::Config,
    ) -> BoxFuture<'static, Result<Option<Cleanup>, BoxError>> {
        Box::pin(async move {
            let tools = ctx.tools()?;
            let default_limit = config.default_limit.max(1);
            let reg = ctx.effect("tool-search.register", || {
                Ok::<_, mizar_tools::ToolError>(Some(tools.register(
                    ToolDefinition::async_rich_tool(
                        TOOL_SEARCH_TOOL_NAME,
                        "Search deferred tool metadata with BM25 and expose matches for your next model call. Use this to discover undeclared MCP tools (`mcp__<server>__<tool>`). For `codemode` servers, prefer `await api()` inside `codemode` scripts.",
                        json!({
                            "type": "object",
                            "properties": {
                                "query": { "type": "string", "description": "Tool name or focused keywords for deferred or MCP tools" },
                                "limit": { "type": "integer", "minimum": 1, "description": format!("Maximum number of tools to return. Defaults to {default_limit}.") }
                            },
                            "required": ["query"]
                        }),
                        move |args, call_ctx| async move {
                            let query = args
                                .get("query")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .ok_or("query 不能为空")?;
                            let limit = args
                                .get("limit")
                                .and_then(Value::as_u64)
                                .map(|v| usize::try_from(v.max(1)).unwrap_or(default_limit))
                                .unwrap_or(default_limit);

                            let rt = call_ctx.ctx.tools()?;
                            let loaded = search_inactive_tools(
                                &rt,
                                call_ctx.session_id(),
                                query,
                                limit,
                            );
                            let loaded_names: Vec<String> =
                                loaded.iter().map(|t| t.name.clone()).collect();
                            let text = if loaded.is_empty() {
                                let mut connecting = rt.namespace_statuses().into_iter()
                                    .filter_map(|(name, state)| state.borrow().is_none().then_some(name))
                                    .collect::<Vec<_>>();
                                if connecting.is_empty() {
                                    "No matching tools found.".to_string()
                                } else {
                                    connecting.sort();
                                    format!("No match yet. Still connecting: {}. Retry after connection.", connecting.join(", "))
                                }
                            } else {
                                let lines: Vec<String> = loaded
                                    .iter()
                                    .map(|t| {
                                        let first_line = t
                                            .description
                                            .trim()
                                            .lines()
                                            .next()
                                            .unwrap_or("");
                                        format!("- {}: {}", t.name, first_line)
                                    })
                                    .collect();
                                format!(
                                    "Loaded {} tool{}. They are available from your next call:\n{}",
                                    loaded.len(),
                                    if loaded.len() == 1 { "" } else { "s" },
                                    lines.join("\n")
                                )
                            };

                            let meta = json!({ "loaded": loaded_names });
                            Ok(ToolOutput::text(text)
                                .with_structured(meta.clone())
                                .with_details(meta))
                        },
                    )
                    .with_exposure(ToolExposure::ModelOnly)
                    .with_default_active(false)
                    .with_execution_mode(ToolExecutionMode::Sequential)
                    .with_annotations(ToolAnnotations {
                        read_only: true,
                        destructive: false,
                        idempotent: true,
                        open_world: false,
                    })
                    .with_prompt_snippet("Search for unloaded MCP/deferred tools and activate matches"),
                )?))
            })?;

            let mut handles = vec![reg];
            if config.auto_enable {
                let last_state = Arc::new(Mutex::new(false));
                sync_auto_enable(&tools, &last_state);
                let tools_sub = Arc::clone(&tools);
                let last_sub = Arc::clone(&last_state);
                let sub = ctx.on(EVENT_TOOLS_CHANGE, move |_: &()| {
                    sync_auto_enable(&tools_sub, &last_sub);
                })?;
                handles.push(sub);
            }

            Ok(Some(Cleanup::async_fn(move || async move {
                for h in handles {
                    h.dispose().await;
                }
                if config.auto_enable {
                    tools.set_auto_default_active(TOOL_SEARCH_TOOL_NAME, None);
                }
            })))
        })
    }
}
