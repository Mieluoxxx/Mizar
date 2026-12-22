use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const PROJECT_PLUGIN_SKILL_RANK: u32 = 280;
pub const GLOBAL_PLUGIN_SKILL_RANK: u32 = 520;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PluginOrigin {
    Global,
    Project,
    Configured,
}

impl PluginOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Project => "project",
            Self::Configured => "configured",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginManifest {
    #[serde(rename = "$schema", default)]
    pub schema: Option<String>,
    pub name: String,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub privacy_policy_url: Option<String>,
    #[serde(default)]
    pub terms_of_service_url: Option<String>,
    #[serde(default)]
    pub entry: Option<String>,
    #[serde(default)]
    pub extensions: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PluginComponentFilter {
    pub skills: Option<bool>,
    pub mcp: Option<bool>,
    pub hooks: Option<bool>,
    pub js: Option<bool>,
}

#[derive(Debug, Clone, Default)]
pub struct PluginsConfig {
    pub workspace: PathBuf,
    pub global_plugins_dir: Option<PathBuf>,
    pub settings_path: Option<PathBuf>,
    pub enabled: bool,
    pub include_project_plugins: bool,
    pub include_global_plugins: bool,
    pub extra_paths: Vec<PathBuf>,
    pub project_extra_paths: Vec<PathBuf>,
    pub disabled_plugins: Vec<String>,
    pub inherited_disabled_plugins: Vec<String>,
    pub component_filters: BTreeMap<String, PluginComponentFilter>,
}

#[derive(Debug, Clone)]
pub struct DiscoveredBundle {
    pub id: String,
    pub root: PathBuf,
    pub origin: PluginOrigin,
    pub manifest: PluginManifest,
    pub skills_dir: Option<PathBuf>,
    pub mcp_file: Option<PathBuf>,
    pub hooks_file: Option<PathBuf>,
    pub js_entry: Option<PathBuf>,
    pub has_mizar_ext: bool,
}

pub fn parse_plugin_manifest(path: &Path) -> Result<PluginManifest, String> {
    let raw = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let no_bom = raw.strip_prefix('\u{FEFF}').unwrap_or(&raw);
    let manifest: PluginManifest =
        serde_json::from_str(no_bom).map_err(|e| format!("{}: {e}", path.display()))?;
    if !mizar_hooks::is_valid_plugin_id(&manifest.name) {
        return Err(format!(
            "{}: invalid plugin name `{}`",
            path.display(),
            manifest.name
        ));
    }
    Ok(manifest)
}

pub fn load_bundle(root: &Path, origin: PluginOrigin) -> Result<DiscoveredBundle, String> {
    let manifest_path = root.join("plugin.json");
    if !manifest_path.is_file() {
        return Err(format!("missing plugin.json in {}", root.display()));
    }
    let manifest = parse_plugin_manifest(&manifest_path)?;
    let canon = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let skills_dir = Some(canon.join("skills")).filter(|p| p.is_dir());
    let mcp_file = Some(canon.join("mcp.json")).filter(|p| p.is_file());
    let hooks_file = Some(canon.join("hooks.json")).filter(|p| p.is_file());
    let js_entry = resolve_js_entry(&canon, manifest.entry.as_deref())?;
    let has_mizar_ext =
        manifest.extensions.contains_key("dev.mizar") || canon.join("dev.mizar").is_dir();
    Ok(DiscoveredBundle {
        id: manifest.name.clone(),
        root: canon,
        origin,
        manifest,
        skills_dir,
        mcp_file,
        hooks_file,
        js_entry,
        has_mizar_ext,
    })
}

fn resolve_js_entry(root: &Path, entry: Option<&str>) -> Result<Option<PathBuf>, String> {
    let Some(raw) = entry.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let rel = Path::new(raw);
    if rel.is_absolute()
        || rel
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(format!(
            "plugin entry `{raw}` must be a relative path inside {}",
            root.display()
        ));
    }
    let candidate = root.join(rel);
    if !candidate.is_file() {
        return Err(format!(
            "plugin entry `{raw}` not found in {}",
            root.display()
        ));
    }
    let canon_entry = std::fs::canonicalize(&candidate).map_err(|e| format!("{raw}: {e}"))?;
    if !canon_entry.starts_with(root) {
        return Err(format!(
            "plugin entry `{raw}` escapes plugin root {}",
            root.display()
        ));
    }
    Ok(Some(canon_entry))
}

pub fn discover_plugin_dirs(parent: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut dirs = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        if path.is_dir() && path.join("plugin.json").is_file() {
            dirs.push(path);
        }
    }
    dirs.sort();
    dirs
}

pub fn collect_bundle_trust_files(bundle: &DiscoveredBundle) -> Vec<PathBuf> {
    let mut files = vec![bundle.root.join("plugin.json")];
    if let Some(ref mcp) = bundle.mcp_file {
        files.push(mcp.clone());
    }
    if let Some(ref hooks) = bundle.hooks_file {
        files.push(hooks.clone());
        if let Ok(manifest) = mizar_hooks::parse_hooks_manifest(hooks) {
            files.extend(mizar_hooks::referenced_hook_files(&bundle.root, &manifest));
        }
    }
    if let Some(ref js_entry) = bundle.js_entry {
        files.push(js_entry.clone());
    }
    files.sort();
    files.dedup();
    files
}

/// Discovers plugin bundles in canonical runtime priority order.
///
/// Project extra paths are gated by `cfg.include_project_plugins` so disabling
/// project plugin discovery covers every project-origin source.
pub fn discover_plugin_candidates(cfg: &PluginsConfig) -> (Vec<DiscoveredBundle>, Vec<String>) {
    let mut candidates = Vec::new();
    let mut errors = Vec::new();

    if cfg.include_project_plugins {
        let proj_dir = cfg
            .workspace
            .join(mizar_tools::config::CONFIG_DIR_NAME)
            .join("plugins");
        for path in discover_plugin_dirs(&proj_dir) {
            match load_bundle(&path, PluginOrigin::Project) {
                Ok(bundle) => candidates.push(bundle),
                Err(err) => errors.push(err),
            }
        }
    }
    if cfg.include_global_plugins {
        let global_dir = cfg.global_plugins_dir.clone().or_else(|| {
            mizar_tools::config::resolve_global_config_dir().map(|d| d.join("plugins"))
        });
        if let Some(dir) = global_dir {
            for path in discover_plugin_dirs(&dir) {
                match load_bundle(&path, PluginOrigin::Global) {
                    Ok(bundle) => candidates.push(bundle),
                    Err(err) => errors.push(err),
                }
            }
        }
    }
    for path in &cfg.extra_paths {
        match load_bundle(path, PluginOrigin::Configured) {
            Ok(bundle) => candidates.push(bundle),
            Err(err) => errors.push(err),
        }
    }
    if cfg.include_project_plugins {
        for path in &cfg.project_extra_paths {
            match load_bundle(path, PluginOrigin::Project) {
                Ok(bundle) => candidates.push(bundle),
                Err(err) => errors.push(err),
            }
        }
    }
    (candidates, errors)
}

/// Collects project MCP files and executable trust files for all Project-origin bundles.
pub fn collect_trust_files_for_bundles(
    workspace: &Path,
    bundles: &[DiscoveredBundle],
) -> Vec<PathBuf> {
    let mut files = mizar_tools::trust::collect_project_mcp_files(workspace);
    for bundle in bundles {
        if bundle.origin == PluginOrigin::Project {
            files.extend(collect_bundle_trust_files(bundle));
        }
    }
    files.sort();
    files.dedup();
    files
}

/// Collects executable workspace trust files matching an effective `PluginsConfig`.
pub fn collect_trust_files_for_config(cfg: &PluginsConfig) -> Vec<PathBuf> {
    let project_cfg = PluginsConfig {
        workspace: cfg.workspace.clone(),
        include_project_plugins: cfg.include_project_plugins,
        include_global_plugins: false,
        project_extra_paths: cfg.project_extra_paths.clone(),
        ..Default::default()
    };
    let (bundles, _) = discover_plugin_candidates(&project_cfg);
    collect_trust_files_for_bundles(&cfg.workspace, &bundles)
}

/// Collects all executable workspace files (project mcp.json and default project plugin manifests/scripts).
pub fn collect_workspace_trust_files(workspace: &Path) -> Vec<PathBuf> {
    let cfg = PluginsConfig {
        workspace: workspace.to_path_buf(),
        include_project_plugins: true,
        include_global_plugins: false,
        ..Default::default()
    };
    collect_trust_files_for_config(&cfg)
}
