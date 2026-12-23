use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use cordis::{BoxFuture, Cleanup, Context, CordisError, Fiber, Inject, Service};
use mizar_hooks::{HookSource, HooksBroker, parse_hooks_manifest, resolve_plugin_data_dir};
use mizar_mcp::{McpConfigOrigin, McpManager, load_mcp_file};
use mizar_skills::{FilesystemSkillConfig, FilesystemSkillProvider, SkillRegistry, SkillSource};
use mizar_tools::trust::{ProjectTrustStore, TrustStatus};
use tokio::sync::Mutex as AsyncMutex;

use crate::manifest::{
    DiscoveredBundle, GLOBAL_PLUGIN_SKILL_RANK, PROJECT_PLUGIN_SKILL_RANK, PluginComponentFilter,
    PluginOrigin, PluginsConfig, collect_trust_files_for_bundles, discover_plugin_candidates,
};

pub const SERVICE_PLUGINS: &str = "plugins";
pub const EVENT_PLUGINS_CONFIG_CHANGED: &str = "plugins/config-changed";

#[derive(Debug, Clone)]
pub struct ShadowedSkillReport {
    pub name: String,
    pub winner_source: String,
    pub shadowed_source: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct PluginEntryStatus {
    pub id: String,
    pub display_name: Option<String>,
    pub version: Option<String>,
    pub origin: PluginOrigin,
    pub root: String,
    pub trust: String,
    pub enabled: bool,
    pub skills_mounted: bool,
    pub mcp_servers: Vec<String>,
    pub hooks_events: Vec<String>,
    pub js_tools: Vec<String>,
    pub js_events: Vec<String>,
    pub has_mizar_ext: bool,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct PluginSnapshot {
    pub plugins: Vec<PluginEntryStatus>,
    pub shadowed_skills: Vec<ShadowedSkillReport>,
    pub errors: Vec<String>,
}

#[derive(Clone)]
struct PreparedBundle {
    bundle: DiscoveredBundle,
    filter: PluginComponentFilter,
    trusted: bool,
    authorized_workspace: Option<PathBuf>,
    expected_js_digest: Option<String>,
    approved_digests: BTreeMap<String, String>,
    workspace_trust_files: Vec<PathBuf>,
}

fn verify_project_files_digest(item: &PreparedBundle, files: &[PathBuf]) -> Result<(), String> {
    if item.bundle.origin != PluginOrigin::Project {
        return Ok(());
    }
    let Some(canon_root) = item.authorized_workspace.as_deref() else {
        return Err("missing authorized workspace for project plugin".to_string());
    };
    if !ProjectTrustStore::from_env()
        .check(canon_root, &item.workspace_trust_files)
        .is_allowed()
    {
        return Err(
            "workspace trust revoked or modified; re-run `mizar trust approve`".to_string(),
        );
    }
    for path in files {
        let canon = std::fs::canonicalize(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let rel = canon
            .strip_prefix(canon_root)
            .unwrap_or(&canon)
            .to_string_lossy()
            .replace('\\', "/");
        let Some(expected) = item.approved_digests.get(&rel) else {
            return Err(format!(
                "missing approved SHA-256 digest for `{rel}` (re-run `mizar trust approve`)"
            ));
        };
        let bytes = std::fs::read(&canon).map_err(|e| format!("{}: {e}", canon.display()))?;
        let actual = mizar_tools::sha256_hex(&bytes);
        if actual != *expected {
            return Err(format!(
                "SHA-256 mismatch for `{rel}` (re-run `mizar trust approve`)"
            ));
        }
    }
    Ok(())
}

async fn run_cleanups(cleanups: Vec<Cleanup>) {
    for c in cleanups {
        match c {
            Cleanup::Sync(f) => f(),
            Cleanup::Async(f) => f().await,
        }
    }
}

pub struct PluginManager {
    ctx: Context,
    config: Mutex<PluginsConfig>,
    snapshot: Mutex<PluginSnapshot>,
    mounted_fibers: Mutex<Vec<Fiber>>,
    manage_tool_cleanup: AsyncMutex<Option<Cleanup>>,
    op_lock: AsyncMutex<()>,
}

impl PluginManager {
    pub fn snapshot(&self) -> PluginSnapshot {
        let mut snap = self
            .snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(skills) = self.ctx.get::<SkillRegistry>("skills") {
            snap.shadowed_skills = skills
                .shadowed_skills()
                .into_iter()
                .map(|s| ShadowedSkillReport {
                    name: s.name,
                    winner_source: s.winner_source,
                    shadowed_source: s.shadowed_source,
                })
                .collect();
        }
        snap
    }

    pub async fn reload(self: &Arc<Self>, new_config: Option<PluginsConfig>) -> PluginSnapshot {
        let _guard = self.op_lock.lock().await;
        if let Some(cfg) = new_config {
            *self
                .config
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = cfg.clone();
            self.ctx.emit(EVENT_PLUGINS_CONFIG_CHANGED, cfg);
        }
        self.teardown_mounted().await;
        self.mount_all(&self.ctx).await;
        self.snapshot()
    }

    pub fn workspace(&self) -> PathBuf {
        self.config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .workspace
            .clone()
    }

    async fn sync_manage_tool(self: &Arc<Self>, enabled: bool) {
        let mut slot = self.manage_tool_cleanup.lock().await;
        if enabled {
            if slot.is_none()
                && let Ok(tools_rt) = self.ctx.service::<mizar_tools::ToolRuntime>("tools")
            {
                match crate::tool::register_plugin_manage_tool(tools_rt, Arc::clone(self)) {
                    Ok(cleanup) => *slot = Some(cleanup),
                    Err(err) => self.ctx.logger_named("plugins").error(err),
                }
            }
        } else if let Some(cleanup) = slot.take() {
            run_cleanups(vec![cleanup]).await;
        }
    }

    pub(crate) async fn set_plugin_enabled_transactional(
        self: &Arc<Self>,
        id: &str,
        enabled: bool,
        persist: impl FnOnce(&Path) -> Result<(), String>,
    ) -> Result<PluginSnapshot, String> {
        let _guard = self.op_lock.lock().await;
        let exists = self
            .snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .plugins
            .iter()
            .any(|p| p.id == id);
        if !exists {
            return Err(format!("plugin `{id}` not found"));
        }
        let settings_path = {
            let cfg = self
                .config
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if enabled
                && cfg
                    .inherited_disabled_plugins
                    .iter()
                    .any(|p| p.trim() == id)
            {
                return Err(format!(
                    "plugin `{id}` is disabled in global plugins.disabledPlugins; remove it from global settings first"
                ));
            }
            cfg.settings_path.clone()
        };
        if let Some(path) = settings_path {
            persist(&path)?;
        }
        let next_cfg = {
            let mut cfg = self
                .config
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cfg.disabled_plugins.retain(|s| s.trim() != id);
            if !enabled {
                cfg.disabled_plugins.push(id.to_owned());
            }
            cfg.disabled_plugins.sort();
            cfg.disabled_plugins.dedup();
            cfg.clone()
        };
        self.ctx.emit(EVENT_PLUGINS_CONFIG_CHANGED, next_cfg);
        self.teardown_mounted().await;
        self.mount_all(&self.ctx).await;
        Ok(self.snapshot())
    }

    async fn teardown_mounted(&self) {
        let fibers: Vec<Fiber> = self
            .mounted_fibers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain(..)
            .collect();
        for fiber in fibers.into_iter().rev() {
            fiber.dispose().await;
        }
    }

    fn update_entry(self: &Arc<Self>, plugin_id: &str, f: impl FnOnce(&mut PluginEntryStatus)) {
        let mut snap = self
            .snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = snap.plugins.iter_mut().find(|e| e.id == plugin_id) {
            f(entry);
        }
    }

    fn prepare_bundles(&self) -> (PluginsConfig, Vec<PreparedBundle>, PluginSnapshot) {
        let cfg = self
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if !cfg.enabled {
            return (cfg, Vec::new(), PluginSnapshot::default());
        }
        let logger = self.ctx.logger_named("plugins");
        let disabled: HashSet<String> = cfg.disabled_plugins.iter().cloned().collect();
        let (candidates, discovery_errors) = discover_plugin_candidates(&cfg);
        let mut errors = Vec::new();
        for err in discovery_errors {
            logger.error(err.clone());
            errors.push(err);
        }

        // Compute one deterministic workspace trust decision over project MCP + project plugin executables.
        let trust_files = collect_trust_files_for_bundles(&cfg.workspace, &candidates);
        let project_trust = ProjectTrustStore::from_env().check(&cfg.workspace, &trust_files);

        let mut seen_ids = HashMap::new();
        let mut statuses = Vec::new();
        let mut prepared = Vec::new();

        for bundle in candidates {
            if let Some(prev_origin) = seen_ids.insert(bundle.id.clone(), bundle.origin) {
                let msg = format!(
                    "plugin `{}` from {} ignored: already loaded from {}",
                    bundle.id,
                    bundle.origin.as_str(),
                    prev_origin.as_str()
                );
                logger.info(msg.clone());
                errors.push(msg);
                continue;
            }
            let enabled = !disabled.contains(&bundle.id);
            let filter = cfg
                .component_filters
                .get(&bundle.id)
                .cloned()
                .unwrap_or_default();
            let trust_status = match bundle.origin {
                PluginOrigin::Project => project_trust.clone(),
                PluginOrigin::Global | PluginOrigin::Configured => TrustStatus::NotRequired,
            };
            let trusted = trust_status.is_allowed();
            let trust_label = match bundle.origin {
                PluginOrigin::Project => trust_status.label().to_string(),
                PluginOrigin::Global | PluginOrigin::Configured => "trusted".to_string(),
            };

            let mut entry_status = PluginEntryStatus {
                id: bundle.id.clone(),
                display_name: bundle.manifest.display_name.clone(),
                version: bundle.manifest.version.clone(),
                origin: bundle.origin,
                root: bundle.root.display().to_string(),
                trust: trust_label.clone(),
                enabled,
                skills_mounted: false,
                mcp_servers: Vec::new(),
                hooks_events: Vec::new(),
                js_tools: Vec::new(),
                js_events: Vec::new(),
                has_mizar_ext: bundle.has_mizar_ext,
                errors: Vec::new(),
            };

            if !enabled {
                statuses.push(entry_status);
                continue;
            }

            if bundle.mcp_file.is_some() && filter.mcp.unwrap_or(true) && !trusted {
                let msg = format!(
                    "mcp skipped: project plugin `{}` is {}",
                    bundle.id, trust_label
                );
                logger.warn(msg.clone());
                entry_status.errors.push(msg);
            }
            if bundle.hooks_file.is_some() && filter.hooks.unwrap_or(true) && !trusted {
                let msg = format!(
                    "hooks skipped: project plugin `{}` is {}",
                    bundle.id, trust_label
                );
                logger.warn(msg.clone());
                entry_status.errors.push(msg);
            }
            if bundle.js_entry.is_some() && filter.js.unwrap_or(true) && !trusted {
                let msg = format!(
                    "js skipped: project plugin `{}` is {}",
                    bundle.id, trust_label
                );
                logger.warn(msg.clone());
                entry_status.errors.push(msg);
            }

            let (authorized_workspace, expected_js_digest, approved_digests, workspace_trust_files) =
                match bundle.origin {
                    PluginOrigin::Project => {
                        let canon_root = mizar_tools::trust::canonical_project_root(&cfg.workspace);
                        let approved = match &trust_status {
                            TrustStatus::Trusted(rec) => rec.approved_digests.clone(),
                            _ => BTreeMap::new(),
                        };
                        let digest = bundle.js_entry.as_ref().and_then(|js_entry| {
                            let canon_entry = std::fs::canonicalize(js_entry)
                                .unwrap_or_else(|_| js_entry.clone());
                            let rel = canon_entry
                                .strip_prefix(&canon_root)
                                .unwrap_or(&canon_entry)
                                .to_string_lossy()
                                .replace('\\', "/");
                            approved.get(&rel).cloned()
                        });
                        (Some(canon_root), digest, approved, trust_files.clone())
                    }
                    PluginOrigin::Global | PluginOrigin::Configured => {
                        (None, None, BTreeMap::new(), Vec::new())
                    }
                };
            statuses.push(entry_status);
            prepared.push(PreparedBundle {
                bundle,
                filter,
                trusted,
                authorized_workspace,
                expected_js_digest,
                approved_digests,
                workspace_trust_files,
            });
        }

        (
            cfg,
            prepared,
            PluginSnapshot {
                plugins: statuses,
                shadowed_skills: Vec::new(),
                errors,
            },
        )
    }

    async fn mount_all(self: &Arc<Self>, ctx: &Context) {
        let (cfg, prepared, base_snapshot) = self.prepare_bundles();
        *self
            .snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = base_snapshot;
        self.sync_manage_tool(cfg.enabled).await;
        if !cfg.enabled || prepared.is_empty() {
            return;
        }

        let logger = ctx.logger_named("plugins");
        let mut new_fibers = Vec::new();
        let mut settle_now = Vec::new();

        // Mount each optional component through its own reactive fiber so plugin loading never
        // races sibling module startup and still works when any optional module is disabled.
        let has_skills = prepared
            .iter()
            .any(|p| p.bundle.skills_dir.is_some() && p.filter.skills.unwrap_or(true));
        if has_skills {
            let mgr = Arc::clone(self);
            let bundles = prepared.clone();
            let workspace = cfg.workspace.clone();
            let log = logger.clone();
            match ctx.try_inject(["skills"], move |c| {
                let mgr = Arc::clone(&mgr);
                let bundles = bundles.clone();
                let workspace = workspace.clone();
                let log = log.clone();
                async move {
                    let reg = c.service::<SkillRegistry>("skills")?;
                    let mut cleanups = Vec::new();
                    let mut mounted_ids = Vec::new();
                    for item in &bundles {
                        let Some(ref skills_dir) = item.bundle.skills_dir else {
                            continue;
                        };
                        if !item.filter.skills.unwrap_or(true) {
                            continue;
                        }
                        let rank = match item.bundle.origin {
                            PluginOrigin::Project => PROJECT_PLUGIN_SKILL_RANK,
                            PluginOrigin::Global | PluginOrigin::Configured => {
                                GLOBAL_PLUGIN_SKILL_RANK
                            }
                        };
                        let provider = FilesystemSkillProvider::new(
                            c.clone(),
                            FilesystemSkillConfig {
                                provider_name: format!("plugin:{}", item.bundle.id),
                                include_default_roots: false,
                                include_user_roots: false,
                                agents_home: None,
                                custom_skill_dirs: vec![skills_dir.clone()],
                                custom_rank: Some(rank),
                                custom_source: Some(SkillSource::Other(format!(
                                    "plugin:{}",
                                    item.bundle.id
                                ))),
                                bundled_skill_dir: None,
                            },
                            Some(workspace.clone()),
                        );
                        match reg.register_provider(Arc::new(provider)) {
                            Ok(cleanup) => {
                                cleanups.push(cleanup);
                                mounted_ids.push(item.bundle.id.clone());
                                mgr.update_entry(&item.bundle.id, |e| e.skills_mounted = true);
                            }
                            Err(err) => {
                                let msg = format!("skills: {err}");
                                log.error(format!(
                                    "plugin `{}` skills error: {err}",
                                    item.bundle.id
                                ));
                                mgr.update_entry(&item.bundle.id, |e| e.errors.push(msg));
                            }
                        }
                    }
                    let mgr_cleanup = Arc::clone(&mgr);
                    c.effect("plugins.skills", move || {
                        Ok::<_, CordisError>(Some(Cleanup::async_fn(move || async move {
                            for id in &mounted_ids {
                                mgr_cleanup.update_entry(id, |e| e.skills_mounted = false);
                            }
                            run_cleanups(cleanups).await;
                        })))
                    })?;
                    Ok::<_, CordisError>(())
                }
            }) {
                Ok(fiber) => {
                    if ctx.get::<SkillRegistry>("skills").is_some() {
                        settle_now.push(fiber.clone());
                    }
                    new_fibers.push(fiber);
                }
                Err(err) => logger.error(format!("plugin skills mount fiber failed: {err}")),
            }
        }

        let has_mcp = prepared
            .iter()
            .any(|p| p.bundle.mcp_file.is_some() && p.filter.mcp.unwrap_or(true) && p.trusted);
        if has_mcp {
            let mgr = Arc::clone(self);
            let bundles = prepared.clone();
            let log = logger.clone();
            match ctx.try_inject(["mcp"], move |c| {
                let mgr = Arc::clone(&mgr);
                let bundles = bundles.clone();
                let log = log.clone();
                async move {
                    let mcp_mgr = c.service::<McpManager>("mcp")?;
                    let mut cleanups = Vec::new();
                    let mut mounted_ids = Vec::new();
                    for item in &bundles {
                        let Some(ref mcp_file) = item.bundle.mcp_file else {
                            continue;
                        };
                        if !item.filter.mcp.unwrap_or(true) || !item.trusted {
                            continue;
                        }
                        let mcp_origin = match item.bundle.origin {
                            PluginOrigin::Project => McpConfigOrigin::Project,
                            PluginOrigin::Global | PluginOrigin::Configured => {
                                McpConfigOrigin::Global
                            }
                        };
                        if let Err(err) =
                            verify_project_files_digest(item, std::slice::from_ref(mcp_file))
                        {
                            let msg = format!("mcp: {err}");
                            log.error(format!(
                                "plugin `{}` mcp trust error: {err}",
                                item.bundle.id
                            ));
                            mgr.update_entry(&item.bundle.id, |e| e.errors.push(msg));
                            continue;
                        }
                        match load_mcp_file(mcp_file, &item.bundle.id, mcp_origin) {
                            Ok(entries) if !entries.is_empty() => {
                                let names: Vec<String> =
                                    entries.iter().map(|e| e.name.clone()).collect();
                                match mcp_mgr
                                    .register_source(&format!("plugin:{}", item.bundle.id), entries)
                                {
                                    Ok(cleanup) => {
                                        cleanups.push(cleanup);
                                        mounted_ids.push(item.bundle.id.clone());
                                        mgr.update_entry(&item.bundle.id, |e| {
                                            e.mcp_servers = names;
                                        });
                                    }
                                    Err(err) => {
                                        let msg = format!("mcp: {err}");
                                        log.error(format!(
                                            "plugin `{}` mcp register error: {err}",
                                            item.bundle.id
                                        ));
                                        mgr.update_entry(&item.bundle.id, |e| e.errors.push(msg));
                                    }
                                }
                            }
                            Ok(_) => {}
                            Err(err) => {
                                let msg = format!("mcp: {err}");
                                log.error(format!(
                                    "plugin `{}` mcp.json error: {err}",
                                    item.bundle.id
                                ));
                                mgr.update_entry(&item.bundle.id, |e| e.errors.push(msg));
                            }
                        }
                    }
                    let mgr_cleanup = Arc::clone(&mgr);
                    c.effect("plugins.mcp", move || {
                        Ok::<_, CordisError>(Some(Cleanup::async_fn(move || async move {
                            for id in &mounted_ids {
                                mgr_cleanup.update_entry(id, |e| e.mcp_servers.clear());
                            }
                            run_cleanups(cleanups).await;
                        })))
                    })?;
                    Ok::<_, CordisError>(())
                }
            }) {
                Ok(fiber) => {
                    if ctx.get::<McpManager>("mcp").is_some() {
                        settle_now.push(fiber.clone());
                    }
                    new_fibers.push(fiber);
                }
                Err(err) => logger.error(format!("plugin mcp mount fiber failed: {err}")),
            }
        }

        let has_hooks = prepared
            .iter()
            .any(|p| p.bundle.hooks_file.is_some() && p.filter.hooks.unwrap_or(true) && p.trusted);
        if has_hooks {
            let mgr = Arc::clone(self);
            let bundles = prepared.clone();
            let log = logger.clone();
            match ctx.try_inject(["hooks"], move |c| {
                let mgr = Arc::clone(&mgr);
                let bundles = bundles.clone();
                let log = log.clone();
                async move {
                    let broker = c.service::<HooksBroker>("hooks")?;
                    let mut cleanups = Vec::new();
                    let mut mounted_ids = Vec::new();
                    for item in &bundles {
                        let Some(ref hooks_file) = item.bundle.hooks_file else {
                            continue;
                        };
                        if !item.filter.hooks.unwrap_or(true) || !item.trusted {
                            continue;
                        }
                        if let Err(err) =
                            verify_project_files_digest(item, std::slice::from_ref(hooks_file))
                        {
                            let msg = format!("hooks: {err}");
                            log.error(format!(
                                "plugin `{}` hooks trust error: {err}",
                                item.bundle.id
                            ));
                            mgr.update_entry(&item.bundle.id, |e| e.errors.push(msg));
                            continue;
                        }
                        match (
                            parse_hooks_manifest(hooks_file),
                            resolve_plugin_data_dir(&item.bundle.id),
                        ) {
                            (Ok(manifest), Ok(plugin_data)) => {
                                let refs = mizar_hooks::referenced_hook_files(
                                    &item.bundle.root,
                                    &manifest,
                                );
                                if let Err(err) = verify_project_files_digest(item, &refs) {
                                    let msg = format!("hooks: {err}");
                                    log.error(format!(
                                        "plugin `{}` hooks script trust error: {err}",
                                        item.bundle.id
                                    ));
                                    mgr.update_entry(&item.bundle.id, |e| e.errors.push(msg));
                                    continue;
                                }
                                let events: Vec<String> = manifest
                                    .hooks
                                    .iter()
                                    .filter(|(_, hs)| !hs.is_empty())
                                    .map(|(ev, _)| ev.as_str().to_string())
                                    .collect();
                                let source = HookSource {
                                    plugin_id: item.bundle.id.clone(),
                                    plugin_root: item.bundle.root.clone(),
                                    plugin_data,
                                    manifest,
                                    trusted: true,
                                };
                                match broker
                                    .register_source(format!("plugin:{}", item.bundle.id), source)
                                {
                                    Ok(cleanup) => {
                                        cleanups.push(cleanup);
                                        mounted_ids.push(item.bundle.id.clone());
                                        mgr.update_entry(&item.bundle.id, |e| {
                                            e.hooks_events = events;
                                        });
                                    }
                                    Err(err) => {
                                        let msg = format!("hooks: {err}");
                                        log.error(format!(
                                            "plugin `{}` hooks register error: {err}",
                                            item.bundle.id
                                        ));
                                        mgr.update_entry(&item.bundle.id, |e| e.errors.push(msg));
                                    }
                                }
                            }
                            (Err(err), _) | (_, Err(err)) => {
                                let msg = format!("hooks: {err}");
                                log.error(format!(
                                    "plugin `{}` hooks error: {err}",
                                    item.bundle.id
                                ));
                                mgr.update_entry(&item.bundle.id, |e| e.errors.push(msg));
                            }
                        }
                    }
                    let mgr_cleanup = Arc::clone(&mgr);
                    c.effect("plugins.hooks", move || {
                        Ok::<_, CordisError>(Some(Cleanup::async_fn(move || async move {
                            for id in &mounted_ids {
                                mgr_cleanup.update_entry(id, |e| e.hooks_events.clear());
                            }
                            run_cleanups(cleanups).await;
                        })))
                    })?;
                    Ok::<_, CordisError>(())
                }
            }) {
                Ok(fiber) => {
                    if ctx.get::<HooksBroker>("hooks").is_some() {
                        settle_now.push(fiber.clone());
                    }
                    new_fibers.push(fiber);
                }
                Err(err) => logger.error(format!("plugin hooks mount fiber failed: {err}")),
            }
        }

        let has_js = prepared
            .iter()
            .any(|p| p.bundle.js_entry.is_some() && p.filter.js.unwrap_or(true) && p.trusted);
        if has_js {
            let mgr = Arc::clone(self);
            let bundles = prepared.clone();
            let log = logger.clone();
            match ctx.try_inject(["tools"], move |c| {
                let mgr = Arc::clone(&mgr);
                let bundles = bundles.clone();
                let log = log.clone();
                async move {
                    let tools_rt = c.service::<mizar_tools::ToolRuntime>("tools")?;
                    let mut cleanups = Vec::new();
                    let mut mounted_ids = Vec::new();
                    for item in &bundles {
                        let Some(ref js_entry) = item.bundle.js_entry else {
                            continue;
                        };
                        if !item.filter.js.unwrap_or(true) || !item.trusted {
                            continue;
                        }
                        if item.bundle.origin == PluginOrigin::Project
                            && item.expected_js_digest.is_none()
                        {
                            let msg = format!(
                                "js: project plugin `{}` missing approved SHA-256 digest",
                                item.bundle.id
                            );
                            log.error(msg.clone());
                            mgr.update_entry(&item.bundle.id, |e| e.errors.push(msg));
                            continue;
                        }
                        match crate::js::validate_js_plugin(
                            &item.bundle.id,
                            &item.bundle.root,
                            js_entry,
                            item.expected_js_digest.as_deref(),
                        )
                        .await
                        {
                            Ok(spec) => {
                                let tool_names: Vec<String> =
                                    spec.tools.iter().map(|t| t.name.clone()).collect();
                                let event_names = spec.events.clone();
                                match crate::js::mount_js_plugin(
                                    &c,
                                    Arc::clone(&tools_rt),
                                    spec,
                                    item.authorized_workspace.clone(),
                                )
                                .await
                                {
                                    Ok(js_cleanups) => {
                                        cleanups.extend(js_cleanups);
                                        mounted_ids.push(item.bundle.id.clone());
                                        mgr.update_entry(&item.bundle.id, |e| {
                                            e.js_tools = tool_names;
                                            e.js_events = event_names;
                                        });
                                    }
                                    Err(err) => {
                                        let msg = format!("js: {err}");
                                        log.error(format!(
                                            "plugin `{}` js mount error: {err}",
                                            item.bundle.id
                                        ));
                                        mgr.update_entry(&item.bundle.id, |e| e.errors.push(msg));
                                    }
                                }
                            }
                            Err(err) => {
                                let msg = format!("js: {err}");
                                log.error(format!(
                                    "plugin `{}` js validation error: {err}",
                                    item.bundle.id
                                ));
                                mgr.update_entry(&item.bundle.id, |e| e.errors.push(msg));
                            }
                        }
                    }
                    let mgr_cleanup = Arc::clone(&mgr);
                    let cleanups_slot = Arc::new(tokio::sync::Mutex::new(Some(cleanups)));
                    let mounted_slot = Arc::new(Mutex::new(Some(mounted_ids)));
                    let cleanups_for_effect = Arc::clone(&cleanups_slot);
                    let mounted_for_effect = Arc::clone(&mounted_slot);
                    let effect_res = c.effect("plugins.js", move || {
                        let cleanups_inner = Arc::clone(&cleanups_for_effect);
                        let mounted_inner = Arc::clone(&mounted_for_effect);
                        let mgr_inner = Arc::clone(&mgr_cleanup);
                        Ok::<_, CordisError>(Some(Cleanup::async_fn(move || async move {
                            if let Some(ids) = mounted_inner
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .take()
                            {
                                for id in &ids {
                                    mgr_inner.update_entry(id, |e| {
                                        e.js_tools.clear();
                                        e.js_events.clear();
                                    });
                                }
                            }
                            if let Some(pending) = cleanups_inner.lock().await.take() {
                                run_cleanups(pending).await;
                            }
                        })))
                    });
                    if let Err(err) = effect_res {
                        if let Some(ids) = mounted_slot
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .take()
                        {
                            for id in &ids {
                                mgr.update_entry(id, |e| {
                                    e.js_tools.clear();
                                    e.js_events.clear();
                                });
                            }
                        }
                        if let Some(pending) = cleanups_slot.lock().await.take() {
                            run_cleanups(pending).await;
                        }
                        return Err(err);
                    }
                    Ok::<_, CordisError>(())
                }
            }) {
                Ok(fiber) => {
                    if ctx.get::<mizar_tools::ToolRuntime>("tools").is_some() {
                        settle_now.push(fiber.clone());
                    }
                    new_fibers.push(fiber);
                }
                Err(err) => logger.error(format!("plugin js mount fiber failed: {err}")),
            }
        }

        self.mounted_fibers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(new_fibers);

        for fiber in settle_now {
            if let Err(err) = fiber.wait_settled().await {
                logger.error(format!("plugin mount fiber failed to settle: {err}"));
            }
        }
    }
}

impl Service for PluginManager {
    type Config = PluginsConfig;

    fn service_name() -> &'static str {
        SERVICE_PLUGINS
    }

    fn plugin_name() -> &'static str {
        "PluginManager"
    }

    fn inject() -> Inject {
        Inject::from(["tools"])
    }

    fn create(ctx: &Context, config: Self::Config) -> Result<Arc<Self>, CordisError> {
        Ok(Arc::new(Self {
            ctx: ctx.clone(),
            config: Mutex::new(config),
            snapshot: Mutex::new(PluginSnapshot::default()),
            mounted_fibers: Mutex::new(Vec::new()),
            manage_tool_cleanup: AsyncMutex::new(None),
            op_lock: AsyncMutex::new(()),
        }))
    }

    fn init(self: Arc<Self>, ctx: &Context) -> BoxFuture<'static, Result<(), CordisError>> {
        let mgr_unload = Arc::clone(&self);
        let ctx = ctx.clone();
        Box::pin(async move {
            ctx.effect("plugins.teardown", move || {
                Ok::<_, CordisError>(Some(Cleanup::async_fn(move || async move {
                    mgr_unload.teardown_mounted().await;
                    mgr_unload.sync_manage_tool(false).await;
                })))
            })?;
            self.mount_all(&ctx).await;
            Ok(())
        })
    }
}

pub trait PluginsContextExt {
    fn plugins(&self) -> Result<Arc<PluginManager>, CordisError>;
}

impl PluginsContextExt for Context {
    fn plugins(&self) -> Result<Arc<PluginManager>, CordisError> {
        self.service::<PluginManager>(SERVICE_PLUGINS)
    }
}
