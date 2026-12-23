pub mod client;
pub mod config;
mod schema;
pub mod transport;
pub use schema::is_mcp_input_schema_declarable;

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use cordis::{BoxError, BoxFuture, Cleanup, Context, CordisError, Inject, Logger, Service};
use mizar_image::{
    ImageProcessError, MAX_IMAGE_INPUT_BYTES, base64_encoded_len,
    process_image_base64_with_input_limit,
};
use mizar_system_prompt::{PromptSection, SystemPrompt};
use mizar_tools::config::resolve_global_config_dir;
use mizar_tools::truncate::{
    DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES, format_size, truncate_head, write_temp_output,
};
use mizar_tools::trust::{ProjectTrustStore, TrustStatus};
use mizar_tools::{
    MAX_IMAGES_PER_MESSAGE, ToolAnnotations, ToolDefinition, ToolExecutionMode, ToolExposure,
    ToolNamespace, ToolOutput, ToolProfile, ToolsContextExt,
};
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

use client::{McpClient, McpRemoteTool};
use config::{
    LoadedMcpConfig, McpExposure, disambiguated_mcp_namespace, load_mcp_config_with_project_bytes,
    mcp_namespace, sanitize_mcp_identifier,
};
pub use config::{LoadedMcpEntry, McpConfigOrigin, McpProtocol, McpServerConfig, load_mcp_file};

const PRIMARY_MCP_SOURCE: &str = "__config__";

pub const LIST_MCP_RESOURCES_TOOL: &str = "list_mcp_resources";
pub const LIST_MCP_RESOURCE_TEMPLATES_TOOL: &str = "list_mcp_resource_templates";
pub const READ_MCP_RESOURCE_TOOL: &str = "read_mcp_resource";
const MAX_SERVER_DESCRIPTION_CHARS: usize = 250;
const MAX_SERVERS_SECTION_CHARS: usize = 4096;

#[derive(Debug, Clone)]
pub struct McpPluginConfig {
    pub workspace: PathBuf,
    pub global_config_dir: Option<PathBuf>,
    pub skip_global_config: bool,
    pub load_config_files: bool,
    pub only_servers: Option<Vec<String>>,
    pub servers: HashMap<String, McpServerConfig>,
    pub auto_enable_codemode: bool,
    pub background_connect: bool,
    pub trust_files_provider: Option<TrustFilesCallback>,
}

impl McpPluginConfig {
    pub fn new(workspace: impl Into<PathBuf>) -> Self {
        Self {
            workspace: workspace.into(),
            load_config_files: true,
            background_connect: true,
            ..Self::default()
        }
    }

    fn load_servers_with_bytes(&self) -> (LoadedMcpConfig, Option<(PathBuf, Vec<u8>)>) {
        let (mut loaded, project_bytes) = if self.load_config_files {
            let global = if self.skip_global_config {
                None
            } else {
                self.global_config_dir
                    .clone()
                    .or_else(resolve_global_config_dir)
            };
            load_mcp_config_with_project_bytes(&self.workspace, global.as_deref())
        } else {
            (
                LoadedMcpConfig {
                    auto_enable_codemode: true,
                    ..Default::default()
                },
                None,
            )
        };
        loaded.auto_enable_codemode &= self.auto_enable_codemode;
        loaded
            .entries
            .retain(|entry| !self.servers.contains_key(&entry.name));
        loaded
            .entries
            .extend(self.servers.iter().map(|(name, config)| LoadedMcpEntry {
                name: name.clone(),
                config: config.clone(),
                source: "programmatic".into(),
                origin: McpConfigOrigin::Programmatic,
                override_source: None,
            }));
        if let Some(only) = &self.only_servers {
            loaded.entries.retain(|entry| only.contains(&entry.name));
        }
        loaded.entries.sort_by(|a, b| a.name.cmp(&b.name));
        (loaded, project_bytes)
    }
}

type TrustFilesFn = dyn Fn(&Path) -> Vec<PathBuf> + Send + Sync;

#[derive(Clone)]
pub struct TrustFilesCallback(Arc<TrustFilesFn>);

impl TrustFilesCallback {
    pub fn new(f: impl Fn(&Path) -> Vec<PathBuf> + Send + Sync + 'static) -> Self {
        Self(Arc::new(f))
    }

    pub fn collect(&self, workspace: &Path) -> Vec<PathBuf> {
        (self.0)(workspace)
    }
}

impl std::fmt::Debug for TrustFilesCallback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TrustFilesCallback")
    }
}

fn evaluate_project_trust(
    workspace: &Path,
    project_bytes: Option<&(PathBuf, Vec<u8>)>,
    trust_files_provider: Option<&TrustFilesCallback>,
) -> TrustStatus {
    // Approval of other files does not keep a deleted or replaced primary config alive.
    let Some(pair) =
        project_bytes.filter(|(path, bytes)| std::fs::read(path).as_ref().ok() == Some(bytes))
    else {
        return TrustStatus::Untrusted {
            canonical_root: mizar_tools::trust::canonical_project_root(workspace),
            fingerprint: String::new(),
            files: Vec::new(),
        };
    };
    let store = ProjectTrustStore::from_env();
    let status = store.check_contents(workspace, std::slice::from_ref(pair));
    if matches!(status, TrustStatus::NotRequired) {
        return TrustStatus::Untrusted {
            canonical_root: mizar_tools::trust::canonical_project_root(workspace),
            fingerprint: String::new(),
            files: Vec::new(),
        };
    }
    if !status.is_allowed() {
        return status;
    }
    if let Some(provider) = trust_files_provider {
        let pair_canon = std::fs::canonicalize(&pair.0).ok();
        let extra_files: Vec<PathBuf> = provider
            .collect(workspace)
            .into_iter()
            .filter(|p| {
                if p == &pair.0 {
                    return false;
                }
                match (&pair_canon, std::fs::canonicalize(p).ok()) {
                    (Some(a), Some(b)) => a != &b,
                    _ => true,
                }
            })
            .collect();
        if !extra_files.is_empty() {
            let extra_status = store.check(workspace, &extra_files);
            if !matches!(extra_status, TrustStatus::NotRequired) && !extra_status.is_allowed() {
                return extra_status;
            }
        }
    }
    status
}

fn check_and_disable_untrusted_project_entries(
    workspace: &Path,
    entries: &mut [LoadedMcpEntry],
    project_bytes: Option<&(PathBuf, Vec<u8>)>,
    trust_files_provider: Option<&TrustFilesCallback>,
) {
    if !entries.iter().any(|e| e.origin == McpConfigOrigin::Project) {
        return;
    }
    let trust = evaluate_project_trust(workspace, project_bytes, trust_files_provider);
    if !trust.is_allowed() {
        for entry in entries.iter_mut() {
            if entry.origin == McpConfigOrigin::Project {
                entry.config.enabled = false;
            }
        }
    }
}

impl Default for McpPluginConfig {
    fn default() -> Self {
        Self {
            workspace: PathBuf::new(),
            global_config_dir: None,
            skip_global_config: false,
            load_config_files: false,
            only_servers: None,
            servers: HashMap::new(),
            auto_enable_codemode: true,
            background_connect: false,
            trust_files_provider: None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum McpConnectionState {
    Connecting,
    Connected {
        tools_count: usize,
        has_resources: bool,
    },
    Disabled,
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum McpManagerPhase {
    Initializing,
    Ready,
    Closing,
    Closed,
}

impl McpManagerPhase {
    fn is_closing_or_closed(self) -> bool {
        matches!(self, Self::Closing | Self::Closed)
    }
}

#[derive(Debug, Clone)]
pub struct McpServerStatus {
    pub name: String,
    pub exposure: McpExposure,
    pub source: String,
    pub state: McpConnectionState,
    pub registered_tools: Vec<(String, ToolExposure)>,
    pub description: Option<String>,
    pub instructions: Option<String>,
}

struct ConnectedServer {
    source_id: String,
    entry: LoadedMcpEntry,
    client: Arc<McpClient>,
    cleanup: Cleanup,
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    if max_chars <= 1 {
        return String::new();
    }
    let head: String = text.chars().take(max_chars - 1).collect();
    format!("{}…", head.trim_end())
}

fn matches_global_mcp_pattern(pattern: &str) -> bool {
    let prefix = pattern.split('*').next().unwrap_or(pattern);
    (pattern.contains('*') && "mcp__".starts_with(prefix))
        || [
            "tool_search",
            LIST_MCP_RESOURCES_TOOL,
            LIST_MCP_RESOURCE_TEMPLATES_TOOL,
            READ_MCP_RESOURCE_TOOL,
        ]
        .iter()
        .any(|name| mizar_tools::wildcard_matches(pattern, name))
}

fn trimmed_non_empty(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

#[derive(Debug, Clone)]
pub struct McpReloadReport {
    pub statuses: Vec<McpServerStatus>,
    pub config_errors: Vec<String>,
}

/// Recheck an externally mounted source before publishing a completed handshake.
pub type SourceValidator = Arc<dyn Fn() -> bool + Send + Sync>;

pub struct McpManager {
    ctx: Context,
    config: Mutex<LoadedMcpConfig>,
    plugin_config: McpPluginConfig,
    auto_enable_codemode: AtomicBool,
    publishers: Mutex<HashMap<String, Arc<mizar_tools::NamespacePublisher>>>,
    publisher_owners: Mutex<HashMap<String, String>>,
    primary_project_bytes: Mutex<Option<(PathBuf, Vec<u8>)>>,
    workspace: PathBuf,
    background_connect: bool,
    servers: Mutex<HashMap<String, ConnectedServer>>,
    source_servers: Mutex<HashMap<String, Vec<String>>>,
    source_entries: Mutex<HashMap<String, Vec<LoadedMcpEntry>>>,
    source_pending: Mutex<HashMap<String, u64>>,
    next_source_gen: AtomicU64,
    assigned_namespaces: Mutex<HashMap<String, String>>,
    source_cancels: Mutex<HashMap<String, CancellationToken>>,
    statuses: Mutex<HashMap<String, McpServerStatus>>,
    status_owners: Mutex<HashMap<String, String>>,
    resource_cleanups: Mutex<Vec<Cleanup>>,
    connect_lock: AsyncMutex<()>,
    connect_cancel: CancellationToken,
    phase: Mutex<McpManagerPhase>,
    ready_notify: Arc<tokio::sync::Notify>,
    servers_section: Arc<RwLock<Option<String>>>,
}

fn assign_namespaces_in(
    map: &mut HashMap<String, String>,
    entries: &[LoadedMcpEntry],
    logger: &Logger,
) {
    // Prefer exact identifier matches for the bare namespace so adding `foo.bar` does not rename `foo_bar`.
    let mut names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    names.sort_by_key(|name| (sanitize_mcp_identifier(name) != *name, *name));
    let mut used: std::collections::HashSet<String> = map.values().cloned().collect();
    for name in names {
        if map.contains_key(name) {
            continue;
        }
        let base = mcp_namespace(name);
        let chosen = if !used.contains(&base) {
            base
        } else {
            let disambig = disambiguated_mcp_namespace(name);
            let candidate = if !used.contains(&disambig) {
                disambig
            } else {
                let mut suffix = 2u64;
                loop {
                    let numbered = format!("{disambig}_{suffix}");
                    if !used.contains(&numbered) {
                        break numbered;
                    }
                    suffix += 1;
                }
            };
            logger.warn(format!(
                "MCP server `{name}` namespace `{base}` collides with another server; using `{candidate}`"
            ));
            candidate
        };
        used.insert(chosen.clone());
        map.insert(name.to_string(), chosen);
    }
}

impl McpManager {
    fn logger(&self) -> Logger {
        self.ctx.logger_named("mcp")
    }

    fn namespace_for(&self, name: &str) -> String {
        self.assigned_namespaces
            .lock()
            .unwrap()
            .get(name)
            .cloned()
            .unwrap_or_else(|| mcp_namespace(name))
    }

    fn is_closing_or_closed(&self) -> bool {
        self.phase.lock().unwrap().is_closing_or_closed() || self.connect_cancel.is_cancelled()
    }

    pub async fn wait_ready(&self) {
        loop {
            let notified = self.ready_notify.notified();
            if *self.phase.lock().unwrap() != McpManagerPhase::Initializing {
                return;
            }
            notified.await;
        }
    }

    pub async fn wait_ready_for(&self, names: &[String]) {
        loop {
            let notified = self.ready_notify.notified();
            if self.is_closing_or_closed() {
                return;
            }
            let initializing = *self.phase.lock().unwrap() == McpManagerPhase::Initializing;
            let pending = {
                let config = self.config.lock().unwrap();
                let sources = self.source_entries.lock().unwrap();
                let entries = self.catalog_entries(&config, &sources);
                let pending_sources = self.source_pending.lock().unwrap();
                let statuses = self.statuses.lock().unwrap();
                let owners = self.status_owners.lock().unwrap();
                entries.into_iter().any(|(sid, entry)| {
                    if !names.contains(&entry.name) {
                        return false;
                    }
                    if owners.get(&entry.name).is_some_and(|owner| owner == sid)
                        && let Some(status) = statuses.get(&entry.name)
                    {
                        return matches!(status.state, McpConnectionState::Connecting);
                    }
                    if sid == PRIMARY_MCP_SOURCE {
                        initializing
                    } else {
                        pending_sources.contains_key(sid)
                    }
                })
            };
            if !pending {
                return;
            }
            notified.await;
        }
    }

    pub async fn wait_for_initial_catalog(&self, include: Option<&[String]>) {
        let names = {
            let matches_entry = |e: &LoadedMcpEntry, assigned: &HashMap<String, String>| -> bool {
                if !e.config.enabled {
                    return false;
                }
                let direct = e.config.uses_exposure(McpExposure::Direct);
                let ns = assigned
                    .get(&e.name)
                    .map(String::as_str)
                    .map_or_else(|| mcp_namespace(&e.name), str::to_string);
                let prefix = format!("{ns}__");
                include.map_or(direct, |patterns| {
                    patterns.iter().any(|p| {
                        let head = p.split('*').next().unwrap_or_default();
                        (p.starts_with("mcp__")
                            && (head.starts_with(&prefix) || prefix.starts_with(head)))
                            || (direct && matches_global_mcp_pattern(p))
                    })
                })
            };
            let config = self.config.lock().unwrap();
            let source_entries = self.source_entries.lock().unwrap();
            let entries = self.catalog_entries(&config, &source_entries);
            let assigned = self.assigned_namespaces.lock().unwrap();
            entries
                .into_iter()
                .map(|(_, e)| e)
                .filter(|e| matches_entry(e, &assigned))
                .map(|e| e.name.clone())
                .collect::<Vec<_>>()
        };
        if !names.is_empty() {
            self.wait_ready_for(&names).await;
        }
    }

    pub fn statuses(&self) -> Vec<McpServerStatus> {
        let mut list: Vec<McpServerStatus> =
            self.statuses.lock().unwrap().values().cloned().collect();
        list.sort_by(|a, b| a.name.cmp(&b.name));
        list
    }

    // Use the owner of the real connection or pending namespace. A disabled
    // entry (or its old status) cannot claim a name for catalog purposes.
    fn catalog_entries<'a>(
        &self,
        config: &'a LoadedMcpConfig,
        sources: &'a HashMap<String, Vec<LoadedMcpEntry>>,
    ) -> Vec<(&'a str, &'a LoadedMcpEntry)> {
        let mut owners = self.publisher_owners.lock().unwrap().clone();
        for (name, server) in self.servers.lock().unwrap().iter() {
            owners.insert(name.clone(), server.source_id.clone());
        }
        let mut seen = HashSet::new();
        config
            .entries
            .iter()
            .map(|e| (PRIMARY_MCP_SOURCE, e))
            .chain(
                sources
                    .iter()
                    .flat_map(|(sid, entries)| entries.iter().map(move |e| (sid.as_str(), e))),
            )
            .filter(|(sid, e)| {
                e.config.enabled
                    && owners.get(&e.name).is_none_or(|owner| owner == *sid)
                    && seen.insert(e.name.as_str())
            })
            .collect()
    }

    pub fn render_servers_section(&self) -> Option<String> {
        let config = self.config.lock().unwrap();
        let source_entries = self.source_entries.lock().unwrap();
        let entries = self.catalog_entries(&config, &source_entries);
        let assigned = self.assigned_namespaces.lock().unwrap();
        Self::render_servers_section_for(entries.into_iter().map(|(_, e)| e), &assigned)
    }

    fn render_servers_section_for<'a>(
        entries: impl Iterator<Item = &'a LoadedMcpEntry>,
        assigned: &HashMap<String, String>,
    ) -> Option<String> {
        let mut indirect = entries
            .filter(|s| {
                s.config.uses_exposure(McpExposure::Codemode)
                    || s.config.uses_exposure(McpExposure::Deferred)
            })
            .collect::<Vec<_>>();
        indirect.sort_by(|a, b| a.name.cmp(&b.name));
        if indirect.is_empty() {
            return None;
        }

        let intro = "Configured MCP namespaces with indirect tools:";
        let heads: Vec<_> = indirect
            .iter()
            .map(|s| {
                let ns = assigned
                    .get(&s.name)
                    .cloned()
                    .unwrap_or_else(|| mcp_namespace(&s.name));
                format!("- {ns}")
            })
            .collect();

        let omitted = |count: usize| -> Option<String> {
            (count > 0).then(|| {
                let suffix = if count == 1 { "" } else { "s" };
                format!("- … {count} more server{suffix}")
            })
        };
        let size_for = |kept: usize| -> usize {
            let mut len = intro.chars().count();
            for head in heads.iter().take(kept) {
                len += 1 + head.chars().count();
            }
            if let Some(om) = omitted(indirect.len() - kept) {
                len += 1 + om.chars().count();
            }
            len
        };

        let mut kept = indirect.len();
        while kept > 0 && size_for(kept) > MAX_SERVERS_SECTION_CHARS {
            kept -= 1;
        }
        let per_server = if kept == 0 {
            0
        } else {
            let avail = MAX_SERVERS_SECTION_CHARS.saturating_sub(size_for(kept));
            (avail / kept)
                .saturating_sub(2)
                .min(MAX_SERVER_DESCRIPTION_CHARS)
        };

        let mut parts = vec![intro.to_string()];
        for (idx, s) in indirect.iter().take(kept).enumerate() {
            let summary = if per_server > 0 {
                let first_line = s
                    .config
                    .description
                    .as_deref()
                    .unwrap_or_default()
                    .trim()
                    .lines()
                    .next()
                    .unwrap_or_default();
                truncate_chars(first_line, per_server)
            } else {
                String::new()
            };
            if summary.is_empty() {
                parts.push(heads[idx].clone());
            } else {
                parts.push(format!("{}: {summary}", heads[idx]));
            }
        }
        if let Some(om) = omitted(indirect.len() - kept) {
            parts.push(om);
        }
        Some(parts.join("\n"))
    }

    pub async fn connect_configured(&self) {
        let _guard = self.connect_lock.lock().await;
        if *self.phase.lock().unwrap() != McpManagerPhase::Initializing {
            self.ready_notify.notify_waiters();
            return;
        }
        let entries = self.config.lock().unwrap().entries.clone();
        let project_bytes = self.primary_project_bytes.lock().unwrap().clone();
        self.connect_entries(PRIMARY_MCP_SOURCE, entries, project_bytes.as_ref(), None)
            .await;
        {
            let mut phase = self.phase.lock().unwrap();
            if *phase == McpManagerPhase::Initializing {
                *phase = McpManagerPhase::Ready;
            }
        }
        self.ready_notify.notify_waiters();
    }

    fn sync_indirect_catalog_state(&self) {
        if self.is_closing_or_closed() {
            return;
        }
        let (auto, section) = {
            let config = self.config.lock().unwrap();
            let source_entries = self.source_entries.lock().unwrap();
            let entries = self.catalog_entries(&config, &source_entries);
            let assigned = self.assigned_namespaces.lock().unwrap();
            let auto = self.auto_enable_codemode.load(Ordering::SeqCst)
                && config.auto_enable_codemode
                && entries
                    .iter()
                    .any(|(_, s)| s.config.uses_exposure(McpExposure::Codemode));
            let section =
                Self::render_servers_section_for(entries.into_iter().map(|(_, e)| e), &assigned);
            (auto, section)
        };
        *self.servers_section.write().unwrap() = section;
        if let Ok(tools) = self.ctx.tools() {
            tools.set_auto_default_active("codemode", auto.then_some(true));
        }
    }

    pub fn set_auto_enable_codemode(&self, enabled: bool) {
        self.auto_enable_codemode.store(enabled, Ordering::SeqCst);
    }

    pub fn register_source(
        self: &Arc<Self>,
        source_id: &str,
        entries: Vec<LoadedMcpEntry>,
    ) -> Result<Cleanup, CordisError> {
        self.register_checked_source(source_id, entries, None)
    }

    pub fn register_checked_source(
        self: &Arc<Self>,
        source_id: &str,
        entries: Vec<LoadedMcpEntry>,
        validate: Option<SourceValidator>,
    ) -> Result<Cleanup, CordisError> {
        let mgr = Arc::clone(self);
        let sid = source_id.to_string();
        let cancel = self.connect_cancel.child_token();
        let source_gen = self.next_source_gen.fetch_add(1, Ordering::SeqCst);
        let logger = self.logger();
        {
            let mut assigned = self.assigned_namespaces.lock().unwrap();
            assign_namespaces_in(&mut assigned, &entries, &logger);
        }
        let old_names: Vec<String> = self
            .source_servers
            .lock()
            .unwrap()
            .insert(
                sid.clone(),
                entries.iter().map(|e| e.name.clone()).collect(),
            )
            .unwrap_or_default();
        self.source_entries
            .lock()
            .unwrap()
            .insert(sid.clone(), entries.clone());
        self.source_pending
            .lock()
            .unwrap()
            .insert(sid.clone(), source_gen);
        if let Ok(tools) = self.ctx.tools() {
            let assigned = self.assigned_namespaces.lock().unwrap();
            let servers = self.servers.lock().unwrap();
            let mut pubs = self.publishers.lock().unwrap();
            let mut owners = self.publisher_owners.lock().unwrap();
            for e in &entries {
                if !e.config.enabled {
                    continue;
                }
                if servers.get(&e.name).is_some_and(|s| s.source_id != sid) {
                    continue;
                }
                if owners.get(&e.name).is_some_and(|o| o != &sid) {
                    continue;
                }
                if e.config.uses_exposure(McpExposure::Codemode)
                    || e.config.uses_exposure(McpExposure::Deferred)
                {
                    let ns = assigned
                        .get(&e.name)
                        .cloned()
                        .unwrap_or_else(|| mcp_namespace(&e.name));
                    if !pubs.contains_key(&e.name) {
                        pubs.insert(e.name.clone(), tools.pending_namespace(ns));
                        owners.insert(e.name.clone(), sid.clone());
                    }
                }
            }
        }
        self.sync_indirect_catalog_state();
        if let Some(prev_cancel) = self
            .source_cancels
            .lock()
            .unwrap()
            .insert(sid.clone(), cancel.clone())
        {
            prev_cancel.cancel();
        }
        let names_for_cleanup = sid.clone();
        let mgr_for_connect = Arc::clone(self);
        let sid_for_connect = sid.clone();
        tokio::spawn(async move {
            let _guard = mgr_for_connect.connect_lock.lock().await;
            if mgr_for_connect.is_closing_or_closed() || cancel.is_cancelled() {
                let mut pending = mgr_for_connect.source_pending.lock().unwrap();
                if pending.get(&sid_for_connect) == Some(&source_gen) {
                    pending.remove(&sid_for_connect);
                }
                drop(pending);
                mgr_for_connect.ready_notify.notify_waiters();
                return;
            }
            if !old_names.is_empty() {
                mgr_for_connect
                    .disconnect_source(&sid_for_connect, Some(&old_names))
                    .await;
            }
            mgr_for_connect
                .connect_entries(&sid_for_connect, entries, None, validate)
                .await;
            {
                let mut pending = mgr_for_connect.source_pending.lock().unwrap();
                if pending.get(&sid_for_connect) == Some(&source_gen) {
                    pending.remove(&sid_for_connect);
                }
            }
            mgr_for_connect.ready_notify.notify_waiters();
        });
        Ok(Cleanup::async_fn(move || async move {
            mgr.unregister_source(&names_for_cleanup).await;
        }))
    }

    async fn unregister_source(&self, source_id: &str) {
        if let Some(token) = self.source_cancels.lock().unwrap().remove(source_id) {
            token.cancel();
        }
        let names = self.source_servers.lock().unwrap().remove(source_id);
        self.source_entries.lock().unwrap().remove(source_id);
        self.source_pending.lock().unwrap().remove(source_id);
        self.sync_indirect_catalog_state();
        self.ready_notify.notify_waiters();
        let _guard = self.connect_lock.lock().await;
        self.disconnect_source(source_id, names.as_deref()).await;
        self.sync_indirect_catalog_state();
    }

    pub async fn reload(&self) -> Result<McpReloadReport, String> {
        let _guard = self.connect_lock.lock().await;
        if self.is_closing_or_closed() {
            return Err("MCP manager closed".to_string());
        }
        let mut plugin_config = self.plugin_config.clone();
        plugin_config.auto_enable_codemode = self.auto_enable_codemode.load(Ordering::SeqCst);
        let (mut loaded, project_bytes) = plugin_config.load_servers_with_bytes();
        for warning in loaded.warnings.drain(..) {
            self.logger().warn(warning);
        }
        let config_errors = std::mem::take(&mut loaded.errors);
        if !config_errors.is_empty() {
            for err in &config_errors {
                self.logger().warn(err.clone());
            }
            return Ok(McpReloadReport {
                statuses: self.statuses(),
                config_errors,
            });
        }
        check_and_disable_untrusted_project_entries(
            &self.workspace,
            &mut loaded.entries,
            project_bytes.as_ref(),
            self.plugin_config.trust_files_provider.as_ref(),
        );
        *self.primary_project_bytes.lock().unwrap() = project_bytes.clone();
        let old_primary = self
            .source_servers
            .lock()
            .unwrap()
            .remove(PRIMARY_MCP_SOURCE);
        if let Some(token) = self
            .source_cancels
            .lock()
            .unwrap()
            .remove(PRIMARY_MCP_SOURCE)
        {
            token.cancel();
        }
        self.disconnect_source(PRIMARY_MCP_SOURCE, old_primary.as_deref())
            .await;
        {
            let logger = self.logger();
            let assigned_snapshot = {
                let mut assigned = self.assigned_namespaces.lock().unwrap();
                assign_namespaces_in(&mut assigned, &loaded.entries, &logger);
                assigned.clone()
            };
            let other_servers: HashSet<String> = self
                .servers
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, s)| s.source_id != PRIMARY_MCP_SOURCE)
                .map(|(k, _)| k.clone())
                .collect();
            {
                let mut config = self.config.lock().unwrap();
                if let Ok(tools) = self.ctx.tools() {
                    let mut pubs = self.publishers.lock().unwrap();
                    let mut owners = self.publisher_owners.lock().unwrap();
                    for e in &loaded.entries {
                        if !e.config.enabled || other_servers.contains(&e.name) {
                            continue;
                        }
                        if owners.get(&e.name).is_some_and(|o| o != PRIMARY_MCP_SOURCE) {
                            continue;
                        }
                        if e.config.uses_exposure(McpExposure::Codemode)
                            || e.config.uses_exposure(McpExposure::Deferred)
                        {
                            let ns = assigned_snapshot
                                .get(&e.name)
                                .cloned()
                                .unwrap_or_else(|| mcp_namespace(&e.name));
                            pubs.insert(e.name.clone(), tools.pending_namespace(ns));
                            owners.insert(e.name.clone(), PRIMARY_MCP_SOURCE.to_string());
                        }
                    }
                }
                *config = loaded;
            }
            self.sync_indirect_catalog_state();
        }
        let entries = self.config.lock().unwrap().entries.clone();
        self.connect_entries(PRIMARY_MCP_SOURCE, entries, project_bytes.as_ref(), None)
            .await;
        Ok(McpReloadReport {
            statuses: self.statuses(),
            config_errors,
        })
    }

    pub async fn revalidate_project_trust(&self, force_revoke: bool) {
        let _guard = self.connect_lock.lock().await;
        if self.is_closing_or_closed() {
            return;
        }
        self.revalidate_primary_locked(force_revoke).await;
    }

    async fn revalidate_primary_locked(&self, force_revoke: bool) {
        let project_bytes = self.primary_project_bytes.lock().unwrap().clone();
        let trust = evaluate_project_trust(
            &self.workspace,
            project_bytes.as_ref(),
            self.plugin_config.trust_files_provider.as_ref(),
        );
        if !force_revoke && trust.is_allowed() {
            return;
        }
        let revoked: Vec<LoadedMcpEntry> = {
            let mut config = self.config.lock().unwrap();
            let mut out = Vec::new();
            for entry in &mut config.entries {
                if entry.origin == McpConfigOrigin::Project && entry.config.enabled {
                    entry.config.enabled = false;
                    out.push(entry.clone());
                }
            }
            out
        };
        if revoked.is_empty() {
            return;
        }
        let revoked_names: Vec<String> = revoked.iter().map(|e| e.name.clone()).collect();
        let mut drained = Vec::new();
        let other_servers: HashSet<String> = {
            let mut srvs = self.servers.lock().unwrap();
            for name in &revoked_names {
                if srvs
                    .get(name)
                    .is_some_and(|s| s.source_id == PRIMARY_MCP_SOURCE)
                    && let Some(srv) = srvs.remove(name)
                {
                    drained.push(srv);
                }
            }
            srvs.iter()
                .filter(|(_, s)| s.source_id != PRIMARY_MCP_SOURCE)
                .map(|(k, _)| k.clone())
                .collect()
        };
        let other_pub_owners: HashSet<String> = {
            let mut pubs = self.publishers.lock().unwrap();
            let mut owners = self.publisher_owners.lock().unwrap();
            let removed_pubs: Vec<(String, _)> = revoked_names
                .iter()
                .filter_map(|name| {
                    if owners.get(name).is_some_and(|o| o == PRIMARY_MCP_SOURCE) {
                        owners.remove(name);
                        pubs.remove(name).map(|p| (name.clone(), p))
                    } else {
                        None
                    }
                })
                .collect();
            let other_owners: HashSet<String> = owners
                .iter()
                .filter(|(_, o)| o.as_str() != PRIMARY_MCP_SOURCE)
                .map(|(k, _)| k.clone())
                .collect();
            drop(owners);
            drop(pubs);
            if let Ok(tools) = self.ctx.tools() {
                for (name, publisher) in removed_pubs {
                    tools.unpublish_namespace(&self.namespace_for(&name), &publisher);
                }
            }
            other_owners
        };
        {
            let label = if force_revoke {
                "revoked"
            } else {
                trust.label()
            };
            let mut st = self.statuses.lock().unwrap();
            let mut st_owners = self.status_owners.lock().unwrap();
            for entry in &revoked {
                let other_status_owner = st_owners
                    .get(&entry.name)
                    .is_some_and(|o| o != PRIMARY_MCP_SOURCE);
                if other_servers.contains(&entry.name)
                    || other_pub_owners.contains(&entry.name)
                    || other_status_owner
                {
                    continue;
                }
                let msg = format!(
                    "project MCP server `{}` blocked: workspace is {label} (approve project trust first)",
                    entry.name
                );
                self.logger().warn(msg.clone());
                st.insert(
                    entry.name.clone(),
                    McpServerStatus {
                        name: entry.name.clone(),
                        exposure: entry.config.exposure,
                        source: entry.source.clone(),
                        state: McpConnectionState::Failed(msg),
                        registered_tools: Vec::new(),
                        description: entry.config.description.clone(),
                        instructions: None,
                    },
                );
                st_owners.insert(entry.name.clone(), PRIMARY_MCP_SOURCE.to_string());
            }
        }
        self.sync_indirect_catalog_state();
        for srv in drained {
            run_cleanup(srv.cleanup).await;
            srv.client.close().await;
        }
        if !self.is_closing_or_closed() {
            self.sync_resource_tools().await;
        }
    }

    async fn connect_entries(
        &self,
        source_id: &str,
        entries: Vec<LoadedMcpEntry>,
        project_bytes: Option<&(PathBuf, Vec<u8>)>,
        validate: Option<SourceValidator>,
    ) {
        let enforce_project_trust = source_id == PRIMARY_MCP_SOURCE;
        let still_allowed = |entry: &LoadedMcpEntry| {
            if entry.origin != McpConfigOrigin::Project {
                return true;
            }
            if enforce_project_trust {
                evaluate_project_trust(
                    &self.workspace,
                    project_bytes,
                    self.plugin_config.trust_files_provider.as_ref(),
                )
                .is_allowed()
            } else {
                validate.as_ref().is_none_or(|check| check())
            }
        };
        let project_trust = if enforce_project_trust
            && entries.iter().any(|e| e.origin == McpConfigOrigin::Project)
        {
            Some(evaluate_project_trust(
                &self.workspace,
                project_bytes,
                self.plugin_config.trust_files_provider.as_ref(),
            ))
        } else {
            None
        };
        if source_id == PRIMARY_MCP_SOURCE {
            self.source_servers.lock().unwrap().insert(
                source_id.to_string(),
                entries.iter().map(|e| e.name.clone()).collect(),
            );
        }
        let source_cancel = {
            let mut cancels = self.source_cancels.lock().unwrap();
            cancels
                .entry(source_id.to_string())
                .or_insert_with(|| self.connect_cancel.child_token())
                .clone()
        };

        let other_owned: HashSet<String> = {
            let mut set: HashSet<String> = self
                .servers
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, srv)| srv.source_id != source_id)
                .map(|(k, _)| k.clone())
                .collect();
            set.extend(
                self.publisher_owners
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|(_, o)| o.as_str() != source_id)
                    .map(|(k, _)| k.clone()),
            );
            set
        };
        let mut enabled = Vec::new();
        let mut blocked_names = Vec::new();
        {
            let mut st = self.statuses.lock().unwrap();
            let mut st_owners = self.status_owners.lock().unwrap();
            for entry in entries {
                let collision = other_owned.contains(&entry.name);
                if collision {
                    let msg = format!(
                        "MCP server `{}` from source `{source_id}` ignored: name already owned by another source",
                        entry.name
                    );
                    self.logger().warn(msg.clone());
                    continue;
                }
                if enforce_project_trust
                    && entry.origin == McpConfigOrigin::Project
                    && let Some(ref trust) = project_trust
                    && !trust.is_allowed()
                {
                    let msg = format!(
                        "project MCP server `{}` blocked: workspace is {} (approve project trust first)",
                        entry.name,
                        trust.label()
                    );
                    self.logger().warn(msg.clone());
                    blocked_names.push(entry.name.clone());
                    st.insert(
                        entry.name.clone(),
                        McpServerStatus {
                            name: entry.name.clone(),
                            exposure: entry.config.exposure,
                            source: entry.source.clone(),
                            state: McpConnectionState::Failed(msg),
                            registered_tools: Vec::new(),
                            description: entry.config.description.clone(),
                            instructions: None,
                        },
                    );
                    st_owners.insert(entry.name.clone(), source_id.to_string());
                    continue;
                }
                let state = if entry.config.enabled {
                    McpConnectionState::Connecting
                } else {
                    McpConnectionState::Disabled
                };
                st.insert(
                    entry.name.clone(),
                    McpServerStatus {
                        name: entry.name.clone(),
                        exposure: entry.config.exposure,
                        source: entry.source.clone(),
                        state,
                        registered_tools: Vec::new(),
                        description: entry.config.description.clone(),
                        instructions: None,
                    },
                );
                st_owners.insert(entry.name.clone(), source_id.to_string());
                if entry.config.enabled {
                    enabled.push(entry);
                }
            }
        }
        if !blocked_names.is_empty() {
            if source_id == PRIMARY_MCP_SOURCE {
                let mut config = self.config.lock().unwrap();
                for entry in &mut config.entries {
                    if entry.origin == McpConfigOrigin::Project
                        && blocked_names.contains(&entry.name)
                    {
                        entry.config.enabled = false;
                    }
                }
            }
            let removed_pubs: Vec<(String, _)> = {
                let mut pubs = self.publishers.lock().unwrap();
                let mut owners = self.publisher_owners.lock().unwrap();
                blocked_names
                    .iter()
                    .filter_map(|name| {
                        if owners.get(name).is_some_and(|o| o == source_id) {
                            owners.remove(name);
                            pubs.remove(name).map(|p| (name.clone(), p))
                        } else {
                            None
                        }
                    })
                    .collect()
            };
            if let Ok(tools) = self.ctx.tools() {
                for (name, publisher) in removed_pubs {
                    tools.unpublish_namespace(&self.namespace_for(&name), &publisher);
                }
            }
            self.sync_indirect_catalog_state();
        }

        let mut pending = tokio::task::JoinSet::new();
        let mut task_ids = HashMap::new();
        enabled.sort_by_key(|e| !e.config.uses_exposure(McpExposure::Direct));
        let mut launch = 0;

        loop {
            while pending.len() < 8 && launch < enabled.len() && !source_cancel.is_cancelled() {
                let entry = enabled[launch].clone();
                let workspace = self.workspace.clone();
                let cancel = source_cancel.clone();
                let logger = self.logger();
                let allowed = still_allowed(&entry);
                let task = pending.spawn(async move {
                    if !allowed {
                        return Err(transport::McpError::Cancelled);
                    }
                    let client = McpClient::connect(
                        &entry.name,
                        &entry.config,
                        entry.origin,
                        &workspace,
                        logger,
                        &cancel,
                    )
                    .await?;
                    let result = tokio::select! {
                        _ = cancel.cancelled() => Err(transport::McpError::Cancelled),
                        res = client.list_all_tools(&cancel) => res,
                    };
                    match result {
                        Ok(tools) => Ok((Arc::new(client), tools)),
                        Err(err) => {
                            client.close().await;
                            Err(err)
                        }
                    }
                });
                task_ids.insert(task.id(), launch);
                launch += 1;
            }
            let Some(joined) = pending.join_next_with_id().await else {
                break;
            };
            let (id, result) = match joined {
                Ok((id, result)) => (id, result.map_err(|e| e.to_string())),
                Err(err) => (err.id(), Err(err.to_string())),
            };
            {
                let entry = enabled[task_ids.remove(&id).unwrap()].clone();
                let result = match result {
                    Ok((client, _)) if !still_allowed(&entry) => {
                        client.close().await;
                        Err("project trust changed during MCP handshake".to_string())
                    }
                    Ok((client, tools)) => {
                        self.publish_server(
                            source_id,
                            entry.clone(),
                            client,
                            tools,
                            source_cancel.clone(),
                        )
                        .await
                    }
                    Err(err) => Err(err),
                };
                let publisher = self.publishers.lock().unwrap().get(&entry.name).cloned();
                if let Some(publisher) = publisher {
                    publisher.send_replace(Some(result.clone()));
                }
                if let Err(err) = result
                    && !self.is_closing_or_closed()
                {
                    self.logger()
                        .warn(format!("MCP server `{}` failed: {err}", entry.name));
                    if let Some(st) = self.statuses.lock().unwrap().get_mut(&entry.name) {
                        st.state = McpConnectionState::Failed(err);
                    }
                }
                self.ready_notify.notify_waiters();
            }
        }

        if !self.is_closing_or_closed() {
            if project_trust.is_some() {
                // A sibling handshake may have outlived a previously published server's approval.
                self.revalidate_primary_locked(false).await;
            }
            self.sync_indirect_catalog_state();
            self.sync_resource_tools().await;
        }
        self.ready_notify.notify_waiters();
    }

    async fn disconnect_source(&self, source_id: &str, names: Option<&[String]>) {
        let keys: Vec<String> = {
            let srvs = self.servers.lock().unwrap();
            srvs.iter()
                .filter(|(_, s)| s.source_id == source_id)
                .map(|(k, _)| k.clone())
                .collect()
        };
        let mut drained = Vec::new();
        let owned_by_other: HashSet<String> = {
            let mut srvs = self.servers.lock().unwrap();
            for key in &keys {
                if let Some(srv) = srvs.remove(key) {
                    drained.push(srv);
                }
            }
            srvs.iter()
                .filter(|(_, s)| s.source_id != source_id)
                .map(|(k, _)| k.clone())
                .collect()
        };
        let mut remove_names = keys;
        if let Some(extra) = names {
            for name in extra {
                if !remove_names.contains(name) {
                    remove_names.push(name.clone());
                }
            }
        }
        let other_pub_owners: HashSet<String> = {
            // Drain publishers before locking assigned_namespaces to match register_source lock order.
            let mut pubs = self.publishers.lock().unwrap();
            let mut owners = self.publisher_owners.lock().unwrap();
            let removed_pubs: Vec<(String, _)> = remove_names
                .iter()
                .filter_map(|name| {
                    if owners.get(name).is_some_and(|o| o == source_id) {
                        owners.remove(name);
                        pubs.remove(name).map(|p| (name.clone(), p))
                    } else {
                        None
                    }
                })
                .collect();
            let other_owners: HashSet<String> = owners
                .iter()
                .filter(|(_, o)| o.as_str() != source_id)
                .map(|(k, _)| k.clone())
                .collect();
            drop(owners);
            drop(pubs);
            if let Ok(tools) = self.ctx.tools() {
                for (name, publisher) in removed_pubs {
                    tools.unpublish_namespace(&self.namespace_for(&name), &publisher);
                }
            }
            other_owners
        };
        let other_status_owners: HashSet<String> = {
            let mut st = self.statuses.lock().unwrap();
            let mut st_owners = self.status_owners.lock().unwrap();
            for name in &remove_names {
                let owned_by_other_status =
                    st_owners.get(name).is_some_and(|o| o.as_str() != source_id);
                if !owned_by_other.contains(name)
                    && !other_pub_owners.contains(name)
                    && !owned_by_other_status
                {
                    st.remove(name);
                    st_owners.remove(name);
                }
            }
            st_owners
                .iter()
                .filter(|(_, o)| o.as_str() != source_id)
                .map(|(k, _)| k.clone())
                .collect()
        };
        {
            let mut assigned = self.assigned_namespaces.lock().unwrap();
            for name in &remove_names {
                if !owned_by_other.contains(name)
                    && !other_pub_owners.contains(name)
                    && !other_status_owners.contains(name)
                {
                    assigned.remove(name);
                }
            }
        }
        for srv in drained {
            run_cleanup(srv.cleanup).await;
            srv.client.close().await;
        }
        if !self.is_closing_or_closed() {
            self.sync_resource_tools().await;
        }
    }

    async fn disconnect_all(&self) {
        let cancels: Vec<CancellationToken> = self
            .source_cancels
            .lock()
            .unwrap()
            .drain()
            .map(|(_, c)| c)
            .collect();
        for c in cancels {
            c.cancel();
        }
        self.source_servers.lock().unwrap().clear();
        self.source_entries.lock().unwrap().clear();
        self.source_pending.lock().unwrap().clear();
        self.publisher_owners.lock().unwrap().clear();
        self.status_owners.lock().unwrap().clear();
        self.assigned_namespaces.lock().unwrap().clear();
        self.ready_notify.notify_waiters();
        let res_cleanups: Vec<Cleanup> = self.resource_cleanups.lock().unwrap().drain(..).collect();
        for c in res_cleanups {
            run_cleanup(c).await;
        }
        let drained: Vec<ConnectedServer> = self
            .servers
            .lock()
            .unwrap()
            .drain()
            .map(|(_, v)| v)
            .collect();
        for srv in drained {
            run_cleanup(srv.cleanup).await;
            srv.client.close().await;
        }
    }

    async fn publish_server(
        &self,
        source_id: &str,
        entry: LoadedMcpEntry,
        client: Arc<McpClient>,
        remote_tools: Vec<McpRemoteTool>,
        source_cancel: CancellationToken,
    ) -> Result<(), String> {
        if self.is_closing_or_closed() || source_cancel.is_cancelled() {
            client.close().await;
            return Err("MCP manager closed".to_string());
        }

        let tools_rt = match self.ctx.tools() {
            Ok(rt) => rt,
            Err(e) => {
                client.close().await;
                return Err(e.to_string());
            }
        };
        let ns_name = self.namespace_for(&entry.name);
        let ns_desc = trimmed_non_empty(entry.config.description.as_deref());
        let ns_instructions = trimmed_non_empty(client.instructions.as_deref());
        let namespace = ToolNamespace {
            name: ns_name.clone(),
            aliases: vec![entry.name.clone()],
            description: ns_desc.clone(),
            instructions: ns_instructions.clone(),
        };

        let mut registered_tools = Vec::new();

        let tools_count = remote_tools.len();
        let mut names = Vec::with_capacity(tools_count);
        let mut defs = Vec::with_capacity(tools_count);
        for remote in remote_tools {
            let full_name = format!("{ns_name}__{}", remote.name);
            let mut exposure = entry.config.resolve_tool_exposure(&remote.name).into();
            let declarable = remote.input_schema.as_ref().is_none_or(|s| {
                s.is_object()
                    && (s.get("type").is_none() || s["type"] == "object")
                    && is_mcp_input_schema_declarable(s)
            });
            if !declarable && exposure != ToolExposure::Hidden {
                self.logger().warn(format!(
                    "MCP tool {full_name}: invalid model input schema; callable only via codemode"
                ));
                exposure = ToolExposure::Codemode;
            }
            let mut def = make_mcp_tool_def(
                &full_name,
                remote,
                namespace.clone(),
                exposure,
                client.clone(),
                source_cancel.clone(),
            )
            .with_default_active(exposure == ToolExposure::Direct);
            def.declarable = declarable;
            defs.push(def);
            names.push((full_name, exposure));
        }
        let (cleanup, outcomes) = tools_rt.register_many(defs).into_group();
        for ((full_name, exposure), registration) in names.into_iter().zip(outcomes) {
            match registration {
                Ok(()) => {
                    registered_tools.push((full_name, exposure));
                }
                Err(err) => {
                    self.logger()
                        .warn(format!("skipping MCP tool `{full_name}`: {err}"));
                }
            }
        }

        let state = McpConnectionState::Connected {
            tools_count,
            has_resources: client.has_resources,
        };
        let server_name = entry.name.clone();
        self.servers.lock().unwrap().insert(
            entry.name.clone(),
            ConnectedServer {
                source_id: source_id.to_string(),
                entry,
                client,
                cleanup,
            },
        );
        if let Some(st) = self.statuses.lock().unwrap().get_mut(&server_name) {
            st.state = state;
            st.registered_tools = registered_tools;
            if st.description.is_none() {
                st.description = ns_desc;
            }
            st.instructions = ns_instructions;
        }

        Ok(())
    }

    async fn sync_resource_tools(&self) {
        let any_resources = self
            .servers
            .lock()
            .unwrap()
            .values()
            .any(|s| s.client.has_resources);
        if !any_resources {
            let cleanups: Vec<Cleanup> = self.resource_cleanups.lock().unwrap().drain(..).collect();
            for c in cleanups {
                run_cleanup(c).await;
            }
            return;
        }
        if !self.resource_cleanups.lock().unwrap().is_empty() {
            return;
        }
        let Ok(tools_rt) = self.ctx.tools() else {
            return;
        };

        let defs = [
            make_list_resources_def(false),
            make_list_resources_def(true),
            make_read_resource_def(),
        ];
        let cleanups: Vec<_> = defs
            .into_iter()
            .filter_map(|def| tools_rt.register(def).ok())
            .collect();
        self.resource_cleanups.lock().unwrap().extend(cleanups);
    }

    pub async fn close_all(&self) {
        {
            let mut phase = self.phase.lock().unwrap();
            if *phase == McpManagerPhase::Closed {
                return;
            }
            *phase = McpManagerPhase::Closing;
        }
        self.connect_cancel.cancel();
        let old_publishers = {
            let mut pubs = self.publishers.lock().unwrap();
            self.publisher_owners.lock().unwrap().clear();
            std::mem::take(&mut *pubs)
        };
        for publisher in old_publishers.values() {
            publisher.send_replace(Some(Err("MCP manager closed".into())));
        }
        if let Ok(tools) = self.ctx.tools() {
            for (server, publisher) in &old_publishers {
                tools.unpublish_namespace(&self.namespace_for(server), publisher);
            }
            tools.set_auto_default_active("codemode", None);
        }
        self.ready_notify.notify_waiters();
        let _connect_guard = self.connect_lock.lock().await;
        self.disconnect_all().await;

        {
            let mut st = self.statuses.lock().unwrap();
            for s in st.values_mut() {
                s.registered_tools.clear();
                if !matches!(s.state, McpConnectionState::Failed(_)) {
                    s.state = McpConnectionState::Disabled;
                }
            }
        }

        *self.phase.lock().unwrap() = McpManagerPhase::Closed;
        self.ready_notify.notify_waiters();
    }

    fn resource_clients(&self, filter_server: Option<&str>) -> Vec<(String, Arc<McpClient>)> {
        let srvs = self.servers.lock().unwrap();
        let mut list: Vec<(String, Arc<McpClient>)> = srvs
            .values()
            .filter(|s| s.client.has_resources && filter_server.is_none_or(|f| f == s.entry.name))
            .map(|s| (s.entry.name.clone(), Arc::clone(&s.client)))
            .collect();
        list.sort_by(|a, b| a.0.cmp(&b.0));
        list
    }
}

async fn run_cleanup(c: Cleanup) {
    match c {
        Cleanup::Sync(f) => f(),
        Cleanup::Async(f) => f().await,
    }
}

fn make_mcp_tool_def(
    full_name: &str,
    remote: McpRemoteTool,
    namespace: ToolNamespace,
    exposure: ToolExposure,
    client: Arc<McpClient>,
    source_cancel: CancellationToken,
) -> ToolDefinition {
    let mut params = remote
        .input_schema
        .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
    if let Some(map) = params.as_object_mut() {
        map.entry("type").or_insert(json!("object"));
        map.entry("properties").or_insert(json!({}));
    }
    let ann = remote.annotations.unwrap_or_default();
    let annotations = ToolAnnotations {
        read_only: ann.read_only_hint.unwrap_or(false),
        destructive: ann.destructive_hint.unwrap_or(false),
        idempotent: ann.idempotent_hint.unwrap_or(false),
        open_world: ann.open_world_hint.unwrap_or(false),
    };
    // Remote readOnlyHint is self-reported and untrusted: keep it as metadata only.
    let exec_mode = ToolExecutionMode::Sequential;
    let remote_name = remote.name;
    let profile_tool_name = remote_name.clone();
    let desc = remote
        .description
        .unwrap_or_else(|| format!("MCP tool `{remote_name}`"));

    ToolDefinition::async_rich_tool(full_name, desc, params, move |args, call_ctx| {
        let client = Arc::clone(&client);
        let remote_name = remote_name.clone();
        let source_cancel = source_cancel.clone();
        async move {
            let call_cancel = call_ctx.cancel.clone();
            let res = tokio::select! {
                biased;
                _ = source_cancel.cancelled() => return Err(transport::McpError::Cancelled.into()),
                _ = call_cancel.cancelled() => return Err(transport::McpError::Cancelled.into()),
                r = client.call_tool(&remote_name, args, &call_cancel) => r?,
            };
            format_mcp_tool_result(res).await
        }
    })
    .with_exposure(exposure)
    .with_execution_mode(exec_mode)
    .with_annotations(annotations)
    .with_untrusted_annotations()
    .with_profile_projector(move |args| {
        Some(ToolProfile::mcp(profile_tool_name.clone(), args.clone()))
    })
    .with_profile_result_projector(|result| {
        Some(json!({
            "content": [{ "type": "text", "text": result.content }],
            "isError": result.is_error,
        }))
    })
    .with_namespace(namespace)
    .with_output_schema(schema::result_schema(remote.output_schema))
}

async fn format_mcp_tool_result(mut res: Value) -> Result<ToolOutput, BoxError> {
    let is_error = res.get("isError").and_then(Value::as_bool).unwrap_or(false);
    let mut parts = Vec::new();
    let mut images = Vec::new();
    let mut skipped_images = 0;
    let mut structured = res.get_mut("structuredContent").map(Value::take);

    if let Some(blocks) = res.get_mut("content").and_then(Value::as_array_mut) {
        if let Some(value) = &mut structured {
            let payloads: Vec<_> = blocks
                .iter()
                .filter(|block| block["type"] == "image")
                .filter_map(|block| block["data"].as_str())
                .collect();
            if !payloads.is_empty() {
                mizar_tools::omit_image_data(value, &payloads);
            }
        }
        for block in blocks {
            let kind = block.get("type").and_then(Value::as_str).unwrap_or("");
            match kind {
                "text" => {
                    if let Some(text) = block.get("text").and_then(Value::as_str) {
                        parts.push(text.to_string());
                    }
                }
                "image" => {
                    if images.len() == MAX_IMAGES_PER_MESSAGE {
                        skipped_images += 1;
                        continue;
                    }
                    let Value::String(data) = block["data"].take() else {
                        parts.push("[Image omitted: missing base64 data]".into());
                        continue;
                    };
                    if data.len() > base64_encoded_len(MAX_IMAGE_INPUT_BYTES) {
                        parts.push("[Image omitted: exceeds 32 MiB input limit]".into());
                        continue;
                    }
                    let decoded = tokio::task::spawn_blocking(move || -> Result<_, BoxError> {
                        process_image_base64_with_input_limit(
                            Cow::Owned(data),
                            MAX_IMAGE_INPUT_BYTES,
                        )
                        .map_err(|err| match err {
                            ImageProcessError::InputTooLarge { .. } => {
                                "exceeds 32 MiB input limit".into()
                            }
                            other => other.into(),
                        })
                    })
                    .await?;
                    match decoded {
                        Ok(image) => {
                            parts.push(format!(
                                "[Image {}: {}×{}, {}]",
                                images.len() + 1,
                                image.original_width,
                                image.original_height,
                                image.attachment.media_type
                            ));
                            images.push(image.attachment);
                        }
                        Err(error) => parts.push(format!("[Image omitted: {error}]")),
                    }
                }
                "resource" => {
                    if let Some(text) = block
                        .get("resource")
                        .and_then(|r| r.get("text"))
                        .and_then(Value::as_str)
                    {
                        parts.push(text.to_string());
                    } else {
                        parts.push(block.to_string());
                    }
                }
                _ => parts.push(block.to_string()),
            }
        }
    }

    let raw_text = if parts.is_empty() {
        structured
            .as_ref()
            .map(|v| serde_json::to_string_pretty(v).unwrap_or_else(|_| v.to_string()))
            .unwrap_or_else(|| "(empty result)".to_string())
    } else {
        parts.join("\n")
    };

    let trunc = truncate_head(&raw_text, DEFAULT_MAX_LINES, DEFAULT_MAX_BYTES);
    let mut content = if trunc.truncated {
        let spilled = write_temp_output("mizar-mcp-", &raw_text)
            .await
            .ok()
            .map(|p| format!(" Full output saved to: {}", p.display()))
            .unwrap_or_default();
        format!(
            "{}\n\n[Truncated to {} lines / {}.{}]",
            trunc.content,
            trunc.output_lines,
            format_size(DEFAULT_MAX_BYTES),
            spilled
        )
    } else {
        trunc.content
    };

    if skipped_images > 0 {
        content.push_str(&format!("\n[Image limit reached: kept the first {MAX_IMAGES_PER_MESSAGE}, skipped {skipped_images}.]"));
    }
    if let Some(fields) = res.as_object_mut() {
        fields.remove("_meta");
        fields.entry("content").or_insert(json!([]));
        if let Some(value) = structured {
            fields.insert("structuredContent".into(), value);
        }
        if let Some(blocks) = fields.get_mut("content").and_then(Value::as_array_mut) {
            for block in blocks {
                if block["type"] == "image"
                    && let Some(obj) = block.as_object_mut()
                {
                    obj.remove("data");
                }
            }
        }
    }
    Ok(ToolOutput {
        content,
        images,
        is_error,
        structured_content: Some(res),
        ..ToolOutput::default()
    })
}

fn direct_readonly_tool(def: ToolDefinition) -> ToolDefinition {
    def.with_exposure(ToolExposure::Direct)
        .with_execution_mode(ToolExecutionMode::Parallel)
        .with_annotations(ToolAnnotations {
            read_only: true,
            ..Default::default()
        })
}

fn make_list_resources_def(templates: bool) -> ToolDefinition {
    let (name, desc) = if templates {
        (
            LIST_MCP_RESOURCE_TEMPLATES_TOOL,
            "List MCP resource URI templates exposed by connected servers.",
        )
    } else {
        (
            LIST_MCP_RESOURCES_TOOL,
            "List MCP resources exposed by connected servers.",
        )
    };
    direct_readonly_tool(ToolDefinition::async_rich_tool(
        name,
        desc,
        json!({
            "type": "object",
            "properties": {
                "server": { "type": "string", "description": "Optional MCP server name filter" },
                "cursor": { "type": "string", "description": "Optional pagination cursor when filtering one server" }
            }
        }),
        move |args, call_ctx| async move {
            let mgr = call_ctx
                .ctx
                .get::<McpManager>("mcp")
                .ok_or("MCP 服务未就绪")?;
            let server_filter = args.get("server").and_then(Value::as_str);
            let cursor = args.get("cursor").and_then(Value::as_str);
            let clients = mgr.resource_clients(server_filter);

            let key = if templates {
                "resourceTemplates"
            } else {
                "resources"
            };
            let mut items = Vec::new();
            let mut next_cursor: Option<String> = None;

            for (srv_name, client) in clients {
                let page = if templates {
                    client
                        .list_resource_templates_page(cursor, &call_ctx.cancel)
                        .await?
                } else {
                    client.list_resources_page(cursor, &call_ctx.cancel).await?
                };
                if let Some(arr) = page.get(key).and_then(Value::as_array) {
                    for item in arr {
                        let mut obj = item.as_object().cloned().unwrap_or_default();
                        obj.remove("_meta");
                        obj.remove("icons");
                        obj.insert("server".into(), Value::String(srv_name.clone()));
                        items.push(Value::Object(obj));
                    }
                }
                if server_filter.is_some() {
                    next_cursor = page
                        .get("nextCursor")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                }
            }

            let mut payload = json!({ key: items });
            if let Some(srv) = server_filter {
                payload["server"] = Value::String(srv.to_string());
            }
            if let Some(nc) = next_cursor {
                payload["nextCursor"] = Value::String(nc);
            }

            let text = serde_json::to_string_pretty(&payload)?;
            Ok(ToolOutput::text(text).with_structured(payload))
        },
    ))
}

fn make_read_resource_def() -> ToolDefinition {
    direct_readonly_tool(ToolDefinition::async_rich_tool(
        READ_MCP_RESOURCE_TOOL,
        "Read an MCP resource by server name and URI.",
        json!({
            "type": "object",
            "properties": {
                "server": { "type": "string", "description": "MCP server name" },
                "uri": { "type": "string", "description": "Resource URI to read" }
            },
            "required": ["server", "uri"]
        }),
        move |args, call_ctx| async move {
            let server = args
                .get("server")
                .and_then(Value::as_str)
                .ok_or("缺少 server 参数")?;
            let uri = args
                .get("uri")
                .and_then(Value::as_str)
                .ok_or("缺少 uri 参数")?;
            let mgr = call_ctx
                .ctx
                .get::<McpManager>("mcp")
                .ok_or("MCP 服务未就绪")?;
            let clients = mgr.resource_clients(Some(server));
            let Some((_, client)) = clients.into_iter().next() else {
                return Err(format!("Unknown or resource-less MCP server: {server}").into());
            };
            let res = client.read_resource(uri, &call_ctx.cancel).await?;
            let mut texts = Vec::new();
            if let Some(contents) = res.get("contents").and_then(Value::as_array) {
                for item in contents {
                    if let Some(t) = item.get("text").and_then(Value::as_str) {
                        texts.push(t.to_string());
                    } else if let Some(blob) = item.get("blob").and_then(Value::as_str) {
                        let path = write_temp_output("mizar-mcp-blob-", blob).await?;
                        texts.push(format!("[Binary resource saved to: {}]", path.display()));
                    }
                }
            }
            let text = if texts.is_empty() {
                res.to_string()
            } else {
                texts.join("\n")
            };
            Ok(ToolOutput::text(text).with_structured(res))
        },
    ))
}

impl Service for McpManager {
    type Config = McpPluginConfig;

    fn service_name() -> &'static str {
        "mcp"
    }

    fn plugin_name() -> &'static str {
        "McpManager"
    }

    fn inject() -> Inject {
        Inject::from(["tools"])
    }

    fn create(ctx: &Context, config: Self::Config) -> Result<Arc<Self>, CordisError> {
        let workspace = config.workspace.clone();
        let background_connect = config.background_connect;
        let (mut loaded, project_bytes) = config.load_servers_with_bytes();
        for warning in loaded.warnings.drain(..) {
            ctx.logger_named("mcp").warn(warning);
        }
        for error in loaded.errors.drain(..) {
            ctx.logger_named("mcp").warn(error);
        }
        check_and_disable_untrusted_project_entries(
            &workspace,
            &mut loaded.entries,
            project_bytes.as_ref(),
            config.trust_files_provider.as_ref(),
        );
        let logger = ctx.logger_named("mcp");
        let mut assigned_namespaces = HashMap::new();
        assign_namespaces_in(&mut assigned_namespaces, &loaded.entries, &logger);
        let servers_section = Arc::new(RwLock::new(Self::render_servers_section_for(
            loaded.entries.iter().filter(|e| e.config.enabled),
            &assigned_namespaces,
        )));
        let mut publishers = HashMap::new();
        let mut publisher_owners = HashMap::new();
        {
            let tools = ctx.tools()?;
            for e in &loaded.entries {
                if e.config.enabled
                    && (e.config.uses_exposure(McpExposure::Codemode)
                        || e.config.uses_exposure(McpExposure::Deferred))
                {
                    let ns = assigned_namespaces
                        .get(&e.name)
                        .cloned()
                        .unwrap_or_else(|| mcp_namespace(&e.name));
                    publishers.insert(e.name.clone(), tools.pending_namespace(ns));
                    publisher_owners.insert(e.name.clone(), PRIMARY_MCP_SOURCE.to_string());
                }
            }
        }
        Ok(Arc::new(Self {
            ctx: ctx.clone(),
            publishers: Mutex::new(publishers),
            publisher_owners: Mutex::new(publisher_owners),
            primary_project_bytes: Mutex::new(project_bytes),
            auto_enable_codemode: AtomicBool::new(config.auto_enable_codemode),
            plugin_config: config,
            config: Mutex::new(loaded),
            workspace,
            background_connect,
            servers: Mutex::new(HashMap::new()),
            source_servers: Mutex::new(HashMap::new()),
            source_entries: Mutex::new(HashMap::new()),
            source_pending: Mutex::new(HashMap::new()),
            next_source_gen: AtomicU64::new(0),
            assigned_namespaces: Mutex::new(assigned_namespaces),
            source_cancels: Mutex::new(HashMap::new()),
            statuses: Mutex::new(HashMap::new()),
            status_owners: Mutex::new(HashMap::new()),
            resource_cleanups: Mutex::new(Vec::new()),
            connect_lock: AsyncMutex::new(()),
            connect_cancel: CancellationToken::new(),
            phase: Mutex::new(McpManagerPhase::Initializing),
            ready_notify: Arc::new(tokio::sync::Notify::new()),
            servers_section,
        }))
    }

    fn init(self: Arc<Self>, ctx: &Context) -> BoxFuture<'static, Result<(), CordisError>> {
        let mgr_connect = Arc::clone(&self);
        let mgr_close = Arc::clone(&self);
        let ctx = ctx.clone();

        Box::pin(async move {
            ctx.effect("mcp.close-all", move || {
                Ok::<_, CordisError>(Some(Cleanup::async_fn(move || async move {
                    mgr_close.close_all().await;
                })))
            })?;

            self.sync_indirect_catalog_state();
            let section_state = Arc::clone(&self.servers_section);
            let fiber = ctx.try_inject(["systemPrompt"], move |c| {
                let section_state = Arc::clone(&section_state);
                async move {
                    let sp = c.service::<SystemPrompt>("systemPrompt")?;
                    c.effect("mcp.servers-section", move || {
                        Ok::<_, CordisError>(Some(sp.section(PromptSection::new(
                            "mcp_servers",
                            35,
                            move || {
                                section_state.read().unwrap().as_ref().map(|summary| {
                                    format!("<mcp_servers>\n{summary}\n</mcp_servers>")
                                })
                            },
                        ))))
                    })?;
                    Ok::<_, CordisError>(())
                }
            })?;
            if ctx.get::<SystemPrompt>("systemPrompt").is_some() {
                fiber.wait_settled().await?;
            }
            if mgr_connect.background_connect {
                tokio::spawn(async move {
                    mgr_connect.connect_configured().await;
                });
            } else {
                mgr_connect.connect_configured().await;
            }

            Ok(())
        })
    }
}

pub trait McpContextExt {
    fn mcp(&self) -> Result<Arc<McpManager>, CordisError>;
}

impl McpContextExt for Context {
    fn mcp(&self) -> Result<Arc<McpManager>, CordisError> {
        self.service::<McpManager>("mcp")
    }
}
