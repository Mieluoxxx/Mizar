use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use cordis::{BoxFuture, Cleanup, Context, CordisError, Fiber, Inject, Service};
use mizar_hooks::{HookSource, HooksBroker, parse_hooks_manifest, resolve_plugin_data_dir};
use mizar_mcp::{McpConfigOrigin, McpManager, load_mcp_file};
use mizar_skills::{FilesystemSkillConfig, FilesystemSkillProvider, SkillRegistry, SkillSource};
use mizar_tools::config::{CONFIG_DIR_NAME, resolve_global_config_dir};
use mizar_tools::trust::{ProjectTrustStore, TrustStatus, collect_project_mcp_files};
use tokio::sync::Mutex as AsyncMutex;

use crate::manifest::{
    DiscoveredBundle, GLOBAL_PLUGIN_SKILL_RANK, PROJECT_PLUGIN_SKILL_RANK, PluginComponentFilter,
    PluginOrigin, PluginsConfig, collect_bundle_trust_files, collect_workspace_trust_files,
    discover_plugin_dirs, load_bundle,
};

pub const SERVICE_PLUGINS: &str = "plugins";

#[derive(Debug, Clone)]
pub struct ShadowedSkillReport {
    pub name: String,
    pub winner_source: String,
    pub shadowed_source: String,
}

#[derive(Debug, Clone)]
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
                .unwrap_or_else(std::sync::PoisonError::into_inner) = cfg;
        }
        self.teardown_mounted().await;
        self.mount_all(&self.ctx).await;
        self.snapshot()
    }

    /// Unmounts only project-origin MCP and hooks fibers without disturbing global or configured plugins.
    pub async fn revoke_project_trust(self: &Arc<Self>) -> PluginSnapshot {
        self.revoke_project_trust_with_label("untrusted").await
    }

    pub async fn revoke_project_trust_with_label(self: &Arc<Self>, label: &str) -> PluginSnapshot {
        let _guard = self.op_lock.lock().await;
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
                }
            }
        }
        self.snapshot()
    }

    async fn teardown_mounted(&self) {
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

        if cfg.include_project_plugins {
            let proj_dir = cfg.workspace.join(CONFIG_DIR_NAME).join("plugins");
            for path in discover_plugin_dirs(&proj_dir) {
                match load_bundle(&path, PluginOrigin::Project) {
                    Ok(bundle) => candidates.push(bundle),
                    Err(err) => {
                        logger.warn(err.clone());
                        errors.push(err);
                    }
                }
            }
        }
        if cfg.include_global_plugins {
            let global_dir = cfg
                .global_plugins_dir
                .clone()
                .or_else(|| resolve_global_config_dir().map(|d| d.join("plugins")));
            if let Some(dir) = global_dir {
                for path in discover_plugin_dirs(&dir) {
                    match load_bundle(&path, PluginOrigin::Global) {
                        Ok(bundle) => candidates.push(bundle),
                        Err(err) => {
                            logger.warn(err.clone());
                            errors.push(err);
                        }
                    }
                }
            }
        }
        for path in &cfg.extra_paths {
            match load_bundle(path, PluginOrigin::Configured) {
                Ok(bundle) => candidates.push(bundle),
                Err(err) => {
                    logger.warn(err.clone());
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
                logger.warn(msg.clone());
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
                                log.warn(format!(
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
                Err(err) => logger.warn(format!("plugin skills mount fiber failed: {err}")),
            }
        }

        let mut new_project_exec_fibers = Vec::new();
        for is_project in [false, true] {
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
                let workspace = cfg.workspace.clone();
                match ctx.try_inject(["mcp"], move |c| {
                    let mgr = Arc::clone(&mgr);
                    let bundles = group_mcp.clone();
                    let log = log.clone();
                    let workspace = workspace.clone();
                    async move {
                        let mcp_mgr = c.service::<McpManager>("mcp")?;
                        let mut cleanups = Vec::new();
                        let mut mounted_ids: Vec<String> = Vec::new();
                        for item in &bundles {
                            let Some(ref mcp_file) = item.bundle.mcp_file else {
                                continue;
                            };
                            if is_project {
                                let trust = ProjectTrustStore::from_env()
                                    .check(&workspace, &collect_workspace_trust_files(&workspace));
                                if matches!(trust, TrustStatus::NotRequired) || !trust.is_allowed()
                                {
                                    let label = trust.label().to_string();
                                    log.warn(format!(
                                        "plugin `{}` mcp skipped on mount: workspace is {label}; revoking project executable components",
                                        item.bundle.id
                                    ));
                                    let revoke_label = label.clone();
                                    mgr.update_entry(&item.bundle.id, |e| {
                                        e.trust = label;
                                        e.mcp_servers.clear();
                                    });
                                    let mgr_revoke = Arc::clone(&mgr);
                                    tokio::spawn(async move {
                                        let _ = mgr_revoke
                                            .revoke_project_trust_with_label(&revoke_label)
                                            .await;
                                    });
                                    for id in &mounted_ids {
                                        mgr.update_entry(id, |e| e.mcp_servers.clear());
                                    }
                                    run_cleanups(cleanups).await;
                                    return Ok::<_, CordisError>(());
                                }
                            }
                            let mcp_origin = match item.bundle.origin {
                                PluginOrigin::Project => McpConfigOrigin::Project,
                                PluginOrigin::Global | PluginOrigin::Configured => {
                                    McpConfigOrigin::Global
                                }
                            };
                            match load_mcp_file(mcp_file, &item.bundle.id, mcp_origin) {
                                Ok(entries) if !entries.is_empty() => {
                                    let names: Vec<String> =
                                        entries.iter().map(|e| e.name.clone()).collect();
                                    match mcp_mgr.register_source(
                                        &format!("plugin:{}", item.bundle.id),
                                        entries,
                                    ) {
                                        Ok(cleanup) => {
                                            cleanups.push(cleanup);
                                            mounted_ids.push(item.bundle.id.clone());
                                            mgr.update_entry(&item.bundle.id, |e| {
                                                e.mcp_servers = names;
                                            });
                                        }
                                        Err(err) => {
                                            let msg = format!("mcp: {err}");
                                            log.warn(format!(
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
                                    log.warn(format!(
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
                    Err(err) => logger.warn(format!("plugin mcp mount fiber failed: {err}")),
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
                let workspace = cfg.workspace.clone();
                match ctx.try_inject(["hooks"], move |c| {
                    let mgr = Arc::clone(&mgr);
                    let bundles = group_hooks.clone();
                    let log = log.clone();
                    let workspace = workspace.clone();
                    async move {
                        let broker = c.service::<HooksBroker>("hooks")?;
                        let mut cleanups = Vec::new();
                        let mut mounted_ids: Vec<String> = Vec::new();
                        for item in &bundles {
                            let Some(ref hooks_file) = item.bundle.hooks_file else {
                                continue;
                            };
                            if is_project {
                                let trust = ProjectTrustStore::from_env()
                                    .check(&workspace, &collect_workspace_trust_files(&workspace));
                                if matches!(trust, TrustStatus::NotRequired) || !trust.is_allowed()
                                {
                                    let label = trust.label().to_string();
                                    log.warn(format!(
                                        "plugin `{}` hooks skipped on mount: workspace is {label}; revoking project executable components",
                                        item.bundle.id
                                    ));
                                    let revoke_label = label.clone();
                                    mgr.update_entry(&item.bundle.id, |e| {
                                        e.trust = label;
                                        e.hooks_events.clear();
                                    });
                                    let mgr_revoke = Arc::clone(&mgr);
                                    tokio::spawn(async move {
                                        let _ = mgr_revoke
                                            .revoke_project_trust_with_label(&revoke_label)
                                            .await;
                                    });
                                    for id in &mounted_ids {
                                        mgr.update_entry(id, |e| e.hooks_events.clear());
                                    }
                                    run_cleanups(cleanups).await;
                                    return Ok::<_, CordisError>(());
                                }
                            }
                            match (
                                parse_hooks_manifest(hooks_file),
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
                                    match broker.register_source(
                                        format!("plugin:{}", item.bundle.id),
                                        source,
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
                                            log.warn(format!(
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
                                    log.warn(format!(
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
                    Err(err) => logger.warn(format!("plugin hooks mount fiber failed: {err}")),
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
                logger.warn(format!("plugin mount fiber failed to settle: {err}"));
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
