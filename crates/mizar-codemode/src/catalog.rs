use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use mizar_tools::{ToolCatalog, ToolRuntime, ToolRuntimeInfo};
use serde_json::{Value, json};

use crate::{CODEMODE_TOOL_NAME, to_codemode_identifier};

#[derive(Default)]
pub(super) struct CallableCatalog {
    pub ids: Vec<usize>,
    pub describe: HashMap<String, usize>,
    pub loose: HashMap<String, Option<usize>>,
    pub namespaces: HashMap<String, Vec<usize>>,
}

#[derive(Default)]
struct Views {
    policy: u64,
    sessions: HashMap<Option<String>, Arc<CallableCatalog>>,
}

pub(super) fn callable_catalog(
    rt: &ToolRuntime,
    session: Option<&str>,
) -> (Arc<ToolCatalog>, Arc<CallableCatalog>) {
    let key = session.map(str::to_owned);
    loop {
        let catalog = rt.catalog();
        let cache = catalog.index(|_| Mutex::new(Views::default()));
        let mut views = cache.lock().unwrap();
        let policy = rt.policy_version();
        if views.policy != policy {
            views.sessions.clear();
            views.policy = policy;
        }
        if let Some(hit) = views.sessions.get(&key) {
            return (catalog, hit.clone());
        }
        let (current, current_policy, ids) = rt.callable_catalog(session);
        if policy != current_policy || !Arc::ptr_eq(&catalog, &current) {
            continue;
        }
        let mut view = CallableCatalog::default();
        for i in ids {
            let t = &catalog.tools()[i];
            if t.name == CODEMODE_TOOL_NAME {
                continue;
            }
            view.ids.push(i);
            let js = to_codemode_identifier(&t.name);
            view.describe.insert(t.name.clone(), i);
            let mut aliases = vec![js, t.name.clone()];
            if let Some(ns) = &t.namespace
                && let Some(member) = t.name.strip_prefix(&format!("{}__", ns.name))
            {
                for n in std::iter::once(&ns.name).chain(&ns.aliases) {
                    aliases.push(format!("{n}.{member}"));
                    aliases.push(format!("{n}__{member}"));
                }
                aliases.push(member.to_owned());
            }
            for alias in aliases {
                view.loose
                    .entry(crate::discovery::loose(&alias))
                    .and_modify(|hit| {
                        if *hit != Some(i) {
                            *hit = None;
                        }
                    })
                    .or_insert(Some(i));
            }
            if let Some(ns) = &t.namespace {
                for name in std::iter::once(&ns.name).chain(&ns.aliases) {
                    let ids = view.namespaces.entry(name.clone()).or_default();
                    if ids.last() != Some(&i) {
                        ids.push(i);
                    }
                }
            }
        }
        let view = Arc::new(view);
        if views.sessions.len() >= 32 {
            views.sessions.clear();
        }
        views.sessions.insert(key, view.clone());
        return (catalog, view);
    }
}

pub(super) fn metadata(t: &ToolRuntimeInfo) -> Value {
    json!({ "name": t.name, "id": to_codemode_identifier(&t.name), "description": t.description,
        "inputSchema": t.parameters, "outputSchema": t.output_schema })
}
