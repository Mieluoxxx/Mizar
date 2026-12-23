pub mod js;
pub mod manager;
pub mod manifest;
pub mod tool;

pub use js::{ALLOWED_JS_EVENTS, JsToolSpec, ValidatedJsPlugin, validate_js_plugin};
pub use manager::{
    EVENT_PLUGINS_CONFIG_CHANGED, PluginEntryStatus, PluginManager, PluginSnapshot,
    PluginsContextExt, SERVICE_PLUGINS, ShadowedSkillReport,
};
pub use manifest::{
    DiscoveredBundle, GLOBAL_PLUGIN_SKILL_RANK, PROJECT_PLUGIN_SKILL_RANK, PluginComponentFilter,
    PluginManifest, PluginOrigin, PluginsConfig, collect_bundle_trust_files,
    collect_trust_files_for_bundles, collect_trust_files_for_config, collect_workspace_trust_files,
    discover_plugin_candidates, discover_plugin_dirs, load_bundle, parse_plugin_manifest,
};
pub use tool::PLUGIN_MANAGE_TOOL_NAME;
