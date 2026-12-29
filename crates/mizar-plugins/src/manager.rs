use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use cordis::{BoxFuture, Cleanup, Context, CordisError, Fiber, Inject, Service};
use mizar_hooks::{HookSource, HooksBroker, parse_hooks_manifest, resolve_plugin_data_dir};
use mizar_mcp::{McpConfigOrigin, McpManager, load_mcp_file};
use mizar_skills::{FilesystemSkillConfig, FilesystemSkillProvider, SkillRegistry, SkillSource};
use mizar_tools::trust::{
    ProjectTrustStore, TrustStatus, collect_project_mcp_files, fingerprint_files,
};
use tokio::sync::Mutex as AsyncMutex;

use crate::manifest::{
    DiscoveredBundle, GLOBAL_PLUGIN_SKILL_RANK, PROJECT_PLUGIN_SKILL_RANK, PluginComponentFilter,
    PluginOrigin, PluginsConfig, collect_bundle_trust_files, collect_workspace_trust_files,
    load_bundle,
};

/// Approval may cover a subset, but a running group of fibers must still
/// match the files from which it was mounted.
struct ProjectMount {
    workspace: PathBuf,
    trust_files_provider: Option<mizar_mcp::TrustFilesCallback>,
    files: Vec<PathBuf>,
    fingerprint: String,
}

impl ProjectMount {
    fn canonical_workspace(&self) -> PathBuf {
        std::fs::canonicalize(&self.workspace).unwrap_or_else(|_| self.workspace.clone())
    }

    fn capture(config: &PluginsConfig, files: Vec<PathBuf>) -> Result<Self, String> {
        let (fingerprint, _) = fingerprint_files(&config.workspace, &files)?;
        Ok(Self {
            workspace: config.workspace.clone(),
            trust_files_provider: config.trust_files_provider.clone(),
            files,
            fingerprint,
        })
    }

    fn read_approved(&self, path: &Path) -> Result<Vec<u8>, String> {
        let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let pair = (path.to_owned(), bytes);
        if self.files.contains(&pair.0)
            && matches!(
                ProjectTrustStore::from_env()
                    .check_contents(&self.workspace, std::slice::from_ref(&pair)),
                TrustStatus::Trusted(_)
            )
        {
            Ok(pair.1)
        } else {
            Err(format!(
                "{} no longer covered by project approval",
                path.display()
            ))
        }
    }

    fn validate(&self) -> Result<(), &'static str> {
        let live = match &self.trust_files_provider {
            Some(provider) => provider.collect(&self.workspace),
            None => collect_workspace_trust_files(&self.workspace),
        };
        let status = ProjectTrustStore::from_env().check(&self.workspace, &live);
        if !status.is_allowed() {
            return Err(status.label());
        }
        let discovered: HashSet<_> = live.iter().collect();
        if self
            .files
            .iter()
            .any(|p| !discovered.contains(p) || !p.is_file())
        {
            return Err("untrusted");
        }
        if !fingerprint_files(&self.workspace, &self.files)
            .is_ok_and(|(fp, _)| fp == self.fingerprint)
        {
            return Err("modified");
        }
        Ok(())
    }
}

pub const EVENT_PLUGINS_CONFIG_CHANGED: &str = "plugins/config-changed";
pub const SERVICE_PLUGINS: &str = "plugins";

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
    project_exec_fibers: Mutex<Vec<Fiber>>,
    project_mount: Mutex<Option<Arc<ProjectMount>>>,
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

    /// Unmounts project executables without disturbing global or configured plugins.
    pub async fn revoke_project_trust(self: &Arc<Self>) -> PluginSnapshot {
        self.revoke_project_trust_with_label("untrusted").await
    }

    pub async fn revoke_project_trust_with_label(self: &Arc<Self>, label: &str) -> PluginSnapshot {
        let _guard = self.op_lock.lock().await;
        self.revoke_locked(label).await;
        self.snapshot()
    }

    pub async fn revalidate_project_trust(&self) {
        let _guard = self.op_lock.lock().await;
        let mount = self.project_mount.lock().unwrap().clone();
        if let Some(mount) = mount
            && let Err(label) = mount.validate()
        {
            self.revoke_locked(label).await;
        }
    }

    fn is_current(&self, mount: &Arc<ProjectMount>) -> bool {
        self.project_mount
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, mount))
    }

    fn validator(self: &Arc<Self>, mount: &Arc<ProjectMount>) -> mizar_mcp::SourceValidator {
        let weak = Arc::downgrade(self);
        let mount = mount.clone();
        Arc::new(move || weak.upgrade().is_some_and(|mgr| mgr.validate_mount(&mount)))
    }

    fn validate_mount(self: &Arc<Self>, mount: &Arc<ProjectMount>) -> bool {
        if !self.is_current(mount) {
            return false;
        }
        let Err(label) = mount.validate() else {
            return true;
        };
        // A reactive fiber cannot dispose itself inline. A newer reload or explicit
        // revoke may have won the lock by the time this deferred cleanup runs.
        self.ctx.logger_named("plugins").warn(format!(
            "project plugins no longer match workspace approval ({label}); scheduling cleanup"
        ));
        let mgr = self.clone();
        let expected = mount.clone();
        tokio::spawn(async move {
            let _guard = mgr.op_lock.lock().await;
            if mgr.is_current(&expected) {
                mgr.revoke_locked(label).await;
            }
        });
        false
    }

    async fn revoke_locked(&self, label: &str) {
        self.project_mount.lock().unwrap().take();
        let fibers: Vec<Fiber> = self
            .project_exec_fibers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain(..)
            .collect();
        for fiber in fibers.into_iter().rev() {
            fiber.dispose().await;
        }
        {
            let mut snap = self
                .snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for entry in &mut snap.plugins {
                if entry.origin == PluginOrigin::Project {
                    entry.trust = label.to_string();
                    entry.mcp_servers.clear();
                    entry.hooks_events.clear();
                    entry.js_tools.clear();
                    entry.js_events.clear();
                }
            }
        }
    }

    async fn teardown_mounted(&self) {
        self.project_mount.lock().unwrap().take();
        let mut fibers: Vec<Fiber> = self
            .project_exec_fibers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain(..)
            .collect();
        fibers.extend(
            self.mounted_fibers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .drain(..),
        );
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
        let mut errors = Vec::new();
        let mut candidates = Vec::new();

        for (origin, path) in cfg.candidates() {
            match load_bundle(&path, origin) {
                Ok(bundle) => candidates.push(bundle),
                Err(err) => {
                    logger.error(err.clone());
                    errors.push(err);
                }
            }
        }

        // Compute one deterministic workspace trust decision over project MCP + project plugin executables.
        let mut trust_files = collect_project_mcp_files(&cfg.workspace);
        for bundle in &candidates {
            if bundle.origin == PluginOrigin::Project {
                trust_files.extend(collect_bundle_trust_files(bundle));
            }
        }
        trust_files.sort();
        trust_files.dedup();
        let project_trust = ProjectTrustStore::from_env().check(&cfg.workspace, &trust_files);

        let mut seen_ids = HashMap::<String, PluginOrigin>::new();
        let mut statuses = Vec::new();
        let mut prepared = Vec::new();

        for bundle in candidates {
            if let Some(prev_origin) = seen_ids.get(&bundle.id) {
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
            seen_ids.insert(bundle.id.clone(), bundle.origin);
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

            statuses.push(entry_status);
            prepared.push(PreparedBundle {
                bundle,
                filter,
                trusted,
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
                                mizar_home: None,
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

        let mut new_project_exec_fibers = Vec::new();
        let executable = prepared.iter().filter(|item| {
            item.trusted
                && item.bundle.origin == PluginOrigin::Project
                && ((item.bundle.js_entry.is_some() && item.filter.js.unwrap_or(true))
                    || (item.bundle.mcp_file.is_some() && item.filter.mcp.unwrap_or(true))
                    || (item.bundle.hooks_file.is_some() && item.filter.hooks.unwrap_or(true)))
        });
        let files: Vec<_> = executable
            .flat_map(|p| collect_bundle_trust_files(&p.bundle))
            .collect();
        let mount = if files.is_empty() {
            None
        } else {
            match ProjectMount::capture(&cfg, files) {
                Ok(m) => Some(Arc::new(m)),
                Err(err) => {
                    logger.warn(err.clone());
                    self.snapshot.lock().unwrap().errors.push(err);
                    None
                }
            }
        };
        *self.project_mount.lock().unwrap() = mount.clone();
        for is_project in [false, true] {
            let project = if is_project {
                let Some(m) = &mount else { continue };
                Some(m.clone())
            } else {
                None
            };
            let group_mcp: Vec<PreparedBundle> = prepared
                .iter()
                .filter(|p| {
                    (p.bundle.origin == PluginOrigin::Project) == is_project
                        && p.bundle.mcp_file.is_some()
                        && p.filter.mcp.unwrap_or(true)
                        && p.trusted
                })
                .cloned()
                .collect();
            if !group_mcp.is_empty() {
                let mgr = Arc::clone(self);
                let log = logger.clone();
                let project = project.clone();
                match ctx.try_inject(["mcp"], move |c| {
                    let mgr = Arc::clone(&mgr);
                    let bundles = group_mcp.clone();
                    let log = log.clone();
                    let project = project.clone();
                    async move {
                        let mcp_mgr = c.service::<McpManager>("mcp")?;
                        let mut cleanups = Vec::new();
                        let mut mounted_ids: Vec<String> = Vec::new();
                        for item in &bundles {
                            let Some(ref mcp_file) = item.bundle.mcp_file else {
                                continue;
                            };
                            if project
                                .as_ref()
                                .is_some_and(|mount| !mgr.validate_mount(mount))
                            {
                                for id in &mounted_ids {
                                    mgr.update_entry(id, |e| e.mcp_servers.clear());
                                }
                                run_cleanups(cleanups).await;
                                return Ok::<_, CordisError>(());
                            }
                            let mcp_origin = match item.bundle.origin {
                                PluginOrigin::Project => McpConfigOrigin::Project,
                                PluginOrigin::Global | PluginOrigin::Configured => {
                                    McpConfigOrigin::Global
                                }
                            };
                            let loaded = match &project {
                                Some(mount) => mount.read_approved(mcp_file).and_then(|bytes| {
                                    mizar_mcp::config::parse_mcp_file(
                                        mcp_file,
                                        &item.bundle.id,
                                        mcp_origin,
                                        &bytes,
                                    )
                                }),
                                None => load_mcp_file(mcp_file, &item.bundle.id, mcp_origin),
                            };
                            match loaded {
                                Ok(entries) if !entries.is_empty() => {
                                    let validate =
                                        project.as_ref().map(|mount| mgr.validator(mount));
                                    match mcp_mgr.register_checked_source(
                                        &format!("plugin:{}", item.bundle.id),
                                        entries,
                                        validate,
                                    ) {
                                        Ok((cleanup, names)) => {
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
                                            mgr.update_entry(&item.bundle.id, |e| {
                                                e.errors.push(msg)
                                            });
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
                        if is_project {
                            new_project_exec_fibers.push(fiber);
                        } else {
                            new_fibers.push(fiber);
                        }
                    }
                    Err(err) => logger.error(format!("plugin mcp mount fiber failed: {err}")),
                }
            }

            let group_hooks: Vec<PreparedBundle> = prepared
                .iter()
                .filter(|p| {
                    (p.bundle.origin == PluginOrigin::Project) == is_project
                        && p.bundle.hooks_file.is_some()
                        && p.filter.hooks.unwrap_or(true)
                        && p.trusted
                })
                .cloned()
                .collect();
            if !group_hooks.is_empty() {
                let mgr = Arc::clone(self);
                let log = logger.clone();
                let project = project.clone();
                match ctx.try_inject(["hooks"], move |c| {
                    let mgr = Arc::clone(&mgr);
                    let bundles = group_hooks.clone();
                    let log = log.clone();
                    let project = project.clone();
                    async move {
                        let broker = c.service::<HooksBroker>("hooks")?;
                        let mut cleanups = Vec::new();
                        let mut mounted_ids: Vec<String> = Vec::new();
                        for item in &bundles {
                            let Some(ref hooks_file) = item.bundle.hooks_file else {
                                continue;
                            };
                            if project
                                .as_ref()
                                .is_some_and(|mount| !mgr.validate_mount(mount))
                            {
                                for id in &mounted_ids {
                                    mgr.update_entry(id, |e| e.hooks_events.clear());
                                }
                                run_cleanups(cleanups).await;
                                return Ok::<_, CordisError>(());
                            }
                            match (
                                match &project {
                                    Some(mount) => {
                                        mount.read_approved(hooks_file).and_then(|bytes| {
                                            mizar_hooks::config::parse_hooks_bytes(
                                                hooks_file, &bytes,
                                            )
                                        })
                                    }
                                    None => parse_hooks_manifest(hooks_file),
                                },
                                resolve_plugin_data_dir(&item.bundle.id),
                            ) {
                                (Ok(manifest), Ok(data_dir)) => {
                                    let events: Vec<String> = manifest
                                        .hooks
                                        .iter()
                                        .filter(|(_, hs)| !hs.is_empty())
                                        .map(|(e, _)| e.as_str().to_string())
                                        .collect();
                                    let source = HookSource {
                                        plugin_id: item.bundle.id.clone(),
                                        plugin_root: item.bundle.root.clone(),
                                        plugin_data: data_dir,
                                        trusted: item.trusted,
                                        manifest,
                                    };
                                    match broker.register_scoped_source(
                                        format!("plugin:{}", item.bundle.id),
                                        source,
                                        project.as_ref().map(|m| m.canonical_workspace()),
                                        project.as_ref().map(|mount| mgr.validator(mount)),
                                    ) {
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
                                            mgr.update_entry(&item.bundle.id, |e| {
                                                e.errors.push(msg)
                                            });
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
                        if is_project {
                            new_project_exec_fibers.push(fiber);
                        } else {
                            new_fibers.push(fiber);
                        }
                    }
                    Err(err) => logger.error(format!("plugin hooks mount fiber failed: {err}")),
                }
            }
            let bundles: Vec<_> = prepared
                .iter()
                .filter(|p| {
                    (p.bundle.origin == PluginOrigin::Project) == is_project
                        && p.bundle.js_entry.is_some()
                        && p.filter.js.unwrap_or(true)
                        && p.trusted
                })
                .cloned()
                .collect();
            if !bundles.is_empty() {
                let mgr = Arc::clone(self);
                let project = project.clone();
                let log = logger.clone();
                match ctx.try_inject(["tools"], move |c| {
                    let mgr = Arc::clone(&mgr);
                    let bundles = bundles.clone();
                    let project = project.clone();
                    let log = log.clone();
                    async move {
                        let tools_rt = c.service::<mizar_tools::ToolRuntime>("tools")?;
                        let mut cleanups = Vec::new();
                        let mut mounted_ids = Vec::new();
                        for item in &bundles {
                            let Some(ref js_entry) = item.bundle.js_entry else {
                                continue;
                            };
                            let bytes = match &project {
                                Some(mount) if mgr.validate_mount(mount) => {
                                    mount.read_approved(js_entry)
                                }
                                Some(_) => break,
                                None => std::fs::read(js_entry)
                                    .map_err(|err| format!("{}: {err}", js_entry.display())),
                            };
                            let bytes = match bytes {
                                Ok(bytes) => bytes,
                                Err(err) => {
                                    mgr.update_entry(&item.bundle.id, |e| {
                                        e.errors.push(format!("js: {err}"))
                                    });
                                    continue;
                                }
                            };
                            match crate::js::validate_js_bytes(
                                &item.bundle.id,
                                &item.bundle.root,
                                js_entry,
                                bytes,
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
                                        project.as_ref().map(|m| crate::js::ProjectScope {
                                            workspace: m.canonical_workspace(),
                                            validate: mgr.validator(m),
                                        }),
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
                                            mgr.update_entry(&item.bundle.id, |e| {
                                                e.errors.push(msg)
                                            });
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
                        if is_project {
                            new_project_exec_fibers.push(fiber);
                        } else {
                            new_fibers.push(fiber);
                        }
                    }
                    Err(err) => logger.error(format!("plugin js mount fiber failed: {err}")),
                }
            }
        }

        self.mounted_fibers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(new_fibers);
        self.project_exec_fibers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(new_project_exec_fibers);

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
            project_exec_fibers: Mutex::new(Vec::new()),
            project_mount: Mutex::new(None),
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
                    let _guard = mgr_unload.op_lock.lock().await;
                    mgr_unload.teardown_mounted().await;
                    mgr_unload.sync_manage_tool(false).await;
                })))
            })?;
            let _guard = self.op_lock.lock().await;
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
