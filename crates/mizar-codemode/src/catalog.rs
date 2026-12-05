use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use mizar_tools::{ToolCatalog, ToolRuntime, ToolRuntimeInfo};
use serde_json::{Value, json};

use crate::{CODEMODE_TOOL_NAME, to_codemode_identifier};

#[derive(Default)]
pub(super) struct CallableCatalog {
    pub ids: Vec<usize>,
    pub describe: HashMap<String, usize>,
    pub dispatch: HashMap<String, usize>,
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
            // describeTool historically found the first match, while the call map kept the last.
            for name in [&t.name, &js] {
                view.describe.entry(name.clone()).or_insert(i);
                view.dispatch.insert(name.clone(), i);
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
