use std::collections::BTreeSet;

use mizar_tools::{ToolRuntime, ToolRuntimeInfo};

use crate::catalog::{CallableCatalog, callable_catalog};
use crate::schema_ts::{
    DEFAULT_INPUT_SCHEMA_MAX_CHARS, describe_output, render_tool_signature, schema_to_type,
};

pub(super) fn loose(name: &str) -> String {
    name.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn clean(name: &str) -> &str {
    let name = name.trim().trim_end_matches("()");
    name.strip_prefix("tools.").unwrap_or(name)
}

impl CallableCatalog {
    pub fn resolve(&self, name: &str) -> Option<usize> {
        let name = clean(name);
        self.describe
            .get(name)
            .copied()
            .or_else(|| self.loose.get(&loose(name)).copied().flatten())
    }
}

// 只等待明确点名的命名空间，不因短工具名相似而启动等待。
#[derive(Default)]
pub(super) struct Waiting(std::sync::Mutex<Vec<String>>);

impl Waiting {
    pub fn detail(&self) -> String {
        let names = self.0.lock().unwrap();
        if names.is_empty() {
            String::new()
        } else {
            format!(" while connecting to {}", names.join(", "))
        }
    }

    pub async fn wait(&self, rt: &ToolRuntime, name: &str) -> Result<(), String> {
        let name = clean(name);
        if name.is_empty() {
            return Ok(());
        }
        let mut matches = rt.namespace_statuses().into_iter().filter(|(ns, _)| {
            let short = ns.strip_prefix("mcp__").unwrap_or(ns);
            let dotted = ns.replace("__", ".");
            [ns.as_str(), short, &dotted].into_iter().any(|alias| {
                let lower = name.to_ascii_lowercase();
                lower
                    .strip_prefix(&alias.to_ascii_lowercase())
                    .is_some_and(|rest| {
                        rest.is_empty() || rest.starts_with('.') || rest.starts_with("__")
                    })
                    || loose(name) == loose(alias)
            })
        });
        let Some((ns, mut status)) = matches.next() else {
            return Ok(());
        };
        if matches.next().is_some() {
            return Err(format!("Ambiguous namespace: {name}; see api()"));
        }
        self.0.lock().unwrap().push(ns.clone());
        let ready = status.wait_for(Option::is_some).await;
        {
            let mut names = self.0.lock().unwrap();
            if let Some(i) = names.iter().position(|n| n == &ns) {
                names.swap_remove(i);
            }
        }
        let ready = ready.map_err(|_| format!("{ns}: disconnected"))?;
        ready
            .as_ref()
            .unwrap()
            .clone()
            .map_err(|e| format!("{ns}: connection failed: {e}"))
    }
}

fn signatures(tools: &[ToolRuntimeInfo], ids: &[usize], full: bool) -> String {
    let mut lines = Vec::new();
    if let Some(schema) = ids
        .iter()
        .filter_map(|&i| {
            tools[i]
                .output_schema
                .as_ref()?
                .pointer("/properties/content/items")
        })
        .find(|v| v["title"] == "McpContent")
    {
        lines.push(format!(
            "type McpContent = {};",
            schema_to_type(schema, None)
        ));
    }
    for &id in ids {
        let t = &tools[id];
        if full {
            lines.push(t.description.clone());
            lines.extend(t.prompt_guidelines.iter().cloned());
        }
        lines.push(format!(
            "tools.{}",
            render_tool_signature(t, DEFAULT_INPUT_SCHEMA_MAX_CHARS)
        ));
        if full {
            lines.push(format!(
                "// resolves to {}",
                describe_output(&t.name, t.output_schema.as_ref())
                    .lines()
                    .collect::<Vec<_>>()
                    .join(" ")
            ));
        }
    }
    lines.join("\n")
}

pub(super) fn api(rt: &ToolRuntime, session: Option<&str>, name: &str, page: usize) -> String {
    let (catalog, view) = callable_catalog(rt, session);
    let tools = catalog.tools();
    let name = clean(name);
    if name.is_empty() {
        let mut index = BTreeSet::new();
        for &i in &view.ids {
            let t = &tools[i];
            index.insert(
                t.namespace
                    .as_ref()
                    .map_or_else(|| format!("tools.{}", t.name), |ns| ns.name.clone()),
            );
        }
        for (ns, status) in rt.namespace_statuses() {
            match &*status.borrow() {
                None => {
                    index.insert(format!("{ns} (connecting; await api(\"{ns}\"))"));
                }
                Some(Err(_)) => {
                    index.insert(format!("{ns} (failed)"));
                }
                _ => (),
            }
        }
        return index.into_iter().collect::<Vec<_>>().join("\n");
    }
    let key = loose(name);
    let mut namespaces = view.namespaces.iter().filter(|(n, _)| loose(n) == key);
    let namespace = view.namespaces.get(name).or_else(|| {
        let (_, ids) = namespaces.next()?;
        namespaces.all(|(_, other)| other == ids).then_some(ids)
    });
    if let Some(ids) = namespace {
        const SIZE: usize = 20;
        let pages = ids.len().div_ceil(SIZE);
        let page = page.clamp(1, pages);
        let slice = &ids[(page - 1) * SIZE..ids.len().min(page * SIZE)];
        let mut body = if pages == 1 {
            signatures(tools, slice, false)
        } else {
            String::new()
        };
        if body.is_empty() || body.len() > 16_000 {
            body = slice
                .iter()
                .map(|&i| tools[i].name.as_str())
                .collect::<Vec<_>>()
                .join("\n");
        }
        let ns = tools[ids[0]].namespace.as_ref().unwrap();
        return format!(
            "{} ({page}/{pages}; api(\"{name}\", {{page: N}}))\n{}\n{}\n{body}",
            ns.name,
            ns.description.as_deref().unwrap_or_default(),
            ns.instructions.as_deref().unwrap_or_default()
        );
    }
    if let Some(id) = view.resolve(name) {
        return signatures(tools, &[id], true);
    }
    format!("Unknown or ambiguous tool or namespace {name:?}; see api()")
}
