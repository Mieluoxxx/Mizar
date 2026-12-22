pub mod manager;
pub mod manifest;

pub use manager::{
    PluginEntryStatus, PluginManager, PluginSnapshot, PluginsContextExt, SERVICE_PLUGINS,
    ShadowedSkillReport,
};
pub use manifest::{
    DiscoveredBundle, GLOBAL_PLUGIN_SKILL_RANK, PROJECT_PLUGIN_SKILL_RANK, PluginComponentFilter,
    PluginManifest, PluginOrigin, PluginsConfig, collect_bundle_trust_files,
    collect_workspace_trust_files, collect_workspace_trust_files_with_extra_paths,
    discover_plugin_dirs, load_bundle, parse_plugin_manifest,
};
