use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use cordis::{BoxFuture, Cleanup, Context, CordisError, Inject, Service};
use mizar_hooks::{HookSource, HooksBroker, parse_hooks_manifest, resolve_plugin_data_dir};
use mizar_mcp::{McpConfigOrigin, McpManager, load_mcp_file};
use mizar_skills::{FilesystemSkillConfig, FilesystemSkillProvider, SkillRegistry, SkillSource};
use mizar_tools::config::{CONFIG_DIR_NAME, resolve_global_config_dir};
use mizar_tools::trust::{ProjectTrustStore, TrustStatus, collect_project_mcp_files};
use tokio::sync::Mutex as AsyncMutex;

use crate::manifest::{
    GLOBAL_PLUGIN_SKILL_RANK, PROJECT_PLUGIN_SKILL_RANK, PluginOrigin, PluginsConfig,
    collect_bundle_trust_files, discover_plugin_dirs, load_bundle,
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

pub struct PluginManager {
    ctx: Context,
    config: Mutex<PluginsConfig>,
    snapshot: Mutex<PluginSnapshot>,
    cleanups: Mutex<Vec<Cleanup>>,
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

    pub async fn reload(&self, new_config: Option<PluginsConfig>) -> PluginSnapshot {
        let _guard = self.op_lock.lock().await;
        if let Some(cfg) = new_config {
            *self
                .config
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = cfg;
        }
        self.teardown_mounted().await;
        let snap = self.mount_all().await;
        *self
            .snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = snap.clone();
        snap
    }

    async fn teardown_mounted(&self) {
        let cleanups: Vec<Cleanup> = self
            .cleanups
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain(..)
            .collect();
        for c in cleanups {
            match c {
                Cleanup::Sync(f) => f(),
                Cleanup::Async(f) => f().await,
            }
        }
    }

    async fn mount_all(&self) -> PluginSnapshot {
        let cfg = self
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if !cfg.enabled {
            return PluginSnapshot::default();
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
        let mut mounted_cleanups = Vec::new();
        let skills_reg = self.ctx.get::<SkillRegistry>("skills");
        let mcp_mgr = self.ctx.get::<McpManager>("mcp");
        let hooks_broker = self.ctx.get::<HooksBroker>("hooks");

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

            let mut entry_status = PluginEntryStatus {
                id: bundle.id.clone(),
                display_name: bundle.manifest.display_name.clone(),
                version: bundle.manifest.version.clone(),
                origin: bundle.origin,
                root: bundle.root.display().to_string(),
                trust: match bundle.origin {
                    PluginOrigin::Project => trust_status.label().to_string(),
                    PluginOrigin::Global | PluginOrigin::Configured => "trusted".to_string(),
                },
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

            if let Some(ref skills_dir) = bundle.skills_dir
                && filter.skills.unwrap_or(true)
                && let Some(ref reg) = skills_reg
            {
                let rank = match bundle.origin {
                    PluginOrigin::Project => PROJECT_PLUGIN_SKILL_RANK,
                    PluginOrigin::Global | PluginOrigin::Configured => GLOBAL_PLUGIN_SKILL_RANK,
                };
                let provider = FilesystemSkillProvider::new(
                    self.ctx.clone(),
                    FilesystemSkillConfig {
                        provider_name: format!("plugin:{}", bundle.id),
                        include_default_roots: false,
                        include_user_roots: false,
                        agents_home: None,
                        custom_skill_dirs: vec![skills_dir.clone()],
                        custom_rank: Some(rank),
                        custom_source: Some(SkillSource::Other(format!("plugin:{}", bundle.id))),
                        bundled_skill_dir: None,
                    },
                    Some(cfg.workspace.clone()),
                );
                match reg.register_provider(Arc::new(provider)) {
                    Ok(cleanup) => {
                        mounted_cleanups.push(cleanup);
                        entry_status.skills_mounted = true;
                    }
                    Err(err) => {
                        logger.warn(format!("plugin `{}` skills error: {err}", bundle.id));
                        entry_status.errors.push(format!("skills: {err}"));
                    }
                }
            }

            if let Some(ref mcp_file) = bundle.mcp_file
                && filter.mcp.unwrap_or(true)
            {
                if !trusted {
                    let msg = format!(
                        "mcp skipped: project plugin `{}` is {}",
                        bundle.id, entry_status.trust
                    );
                    logger.warn(msg.clone());
                    entry_status.errors.push(msg);
                } else if let Some(ref mgr) = mcp_mgr {
                    let mcp_origin = match bundle.origin {
                        PluginOrigin::Project => McpConfigOrigin::Project,
                        PluginOrigin::Global | PluginOrigin::Configured => McpConfigOrigin::Global,
                    };
                    match load_mcp_file(mcp_file, &bundle.id, mcp_origin) {
                        Ok(entries) if !entries.is_empty() => {
                            let names: Vec<String> =
                                entries.iter().map(|e| e.name.clone()).collect();
                            match mgr.register_source(&format!("plugin:{}", bundle.id), entries) {
                                Ok(cleanup) => {
                                    mounted_cleanups.push(cleanup);
                                    entry_status.mcp_servers = names;
                                }
                                Err(err) => {
                                    logger.warn(format!(
                                        "plugin `{}` mcp register error: {err}",
                                        bundle.id
                                    ));
                                    entry_status.errors.push(format!("mcp: {err}"));
                                }
                            }
                        }
                        Ok(_) => {}
                        Err(err) => {
                            logger.warn(format!("plugin `{}` mcp.json error: {err}", bundle.id));
                            entry_status.errors.push(format!("mcp: {err}"));
                        }
                    }
                }
            }

            if let Some(ref hooks_file) = bundle.hooks_file
                && filter.hooks.unwrap_or(true)
            {
                if !trusted {
                    let msg = format!(
                        "hooks skipped: project plugin `{}` is {}",
                        bundle.id, entry_status.trust
                    );
                    logger.warn(msg.clone());
                    entry_status.errors.push(msg);
                } else if let Some(ref broker) = hooks_broker {
                    match (
                        parse_hooks_manifest(hooks_file),
                        resolve_plugin_data_dir(&bundle.id),
                    ) {
                        (Ok(manifest), Ok(plugin_data)) => {
                            let events: Vec<String> = manifest
                                .hooks
                                .iter()
                                .filter(|(_, hs)| !hs.is_empty())
                                .map(|(ev, _)| ev.as_str().to_string())
                                .collect();
                            let source = HookSource {
                                plugin_id: bundle.id.clone(),
                                plugin_root: bundle.root.clone(),
                                plugin_data,
                                manifest,
                                trusted: true,
                            };
                            match broker.register_source(format!("plugin:{}", bundle.id), source) {
                                Ok(cleanup) => {
                                    mounted_cleanups.push(cleanup);
                                    entry_status.hooks_events = events;
                                }
                                Err(err) => {
                                    logger.warn(format!(
                                        "plugin `{}` hooks register error: {err}",
                                        bundle.id
                                    ));
                                    entry_status.errors.push(format!("hooks: {err}"));
                                }
                            }
                        }
                        (Err(err), _) | (_, Err(err)) => {
                            logger.warn(format!("plugin `{}` hooks error: {err}", bundle.id));
                            entry_status.errors.push(format!("hooks: {err}"));
                        }
                    }
                }
            }

            statuses.push(entry_status);
        }

        self.cleanups
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(mounted_cleanups);

        let shadowed_skills = skills_reg
            .map(|reg| {
                reg.shadowed_skills()
                    .into_iter()
                    .map(|s| ShadowedSkillReport {
                        name: s.name,
                        winner_source: s.winner_source,
                        shadowed_source: s.shadowed_source,
                    })
                    .collect()
            })
            .unwrap_or_default();

        PluginSnapshot {
            plugins: statuses,
            shadowed_skills,
            errors,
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
            cleanups: Mutex::new(Vec::new()),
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
            let snap = self.mount_all().await;
            *self
                .snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = snap;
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
