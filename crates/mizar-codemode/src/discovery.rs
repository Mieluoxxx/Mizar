use std::collections::BTreeSet;

use mizar_tools::{ToolRuntime, ToolRuntimeInfo};

use crate::catalog::{CallableCatalog, callable_catalog};
use crate::schema_ts::{discovery_signature, schema_to_type};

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

    pub async fn wait(
        &self,
        rt: &ToolRuntime,
        session: Option<&str>,
        name: &str,
    ) -> Result<(), String> {
        let name = clean(name);
        if name.is_empty() {
            return Ok(());
        }
        let statuses = rt.namespace_statuses_for(session);
        let mut matches = statuses.into_iter().filter(|(ns, _)| {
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

fn signatures(tools: &[ToolRuntimeInfo], ids: &[usize], single: bool, full: bool) -> String {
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
        if single || full {
            let description = if full {
                &t.description
            } else {
                t.prompt_snippet.as_ref().unwrap_or(&t.description)
            };
            lines.push(description.clone());
            lines.extend(t.prompt_guidelines.iter().cloned());
        }
        lines.push(discovery_signature(t, single, full));
    }
    lines.join("\n")
}

pub(super) fn api(
    rt: &ToolRuntime,
    session: Option<&str>,
    name: &str,
    page: usize,
    full: bool,
) -> Result<String, String> {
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
        for (ns, status) in rt.namespace_statuses_for(session) {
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
        return Ok(index.into_iter().collect::<Vec<_>>().join("\n"));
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
            signatures(tools, slice, false, full)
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
        return Ok(format!(
            "{} ({page}/{pages}; api(\"{name}\", {{page: N}}))\n{}\n{}\n{body}",
            ns.name,
            ns.description.as_deref().unwrap_or_default(),
            ns.instructions.as_deref().unwrap_or_default()
        ));
    }
    if let Some(id) = view.resolve(name) {
        return Ok(signatures(tools, &[id], true, full));
    }
    Err(format!(
        "Unknown or ambiguous tool or namespace {name:?}; see api()"
    ))
}
