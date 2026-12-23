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
            let data_dir = mizar_hooks::resolve_plugin_data_dir(&bundle.id).unwrap_or_default();
            files.extend(mizar_hooks::referenced_hook_files_with_data(
                &bundle.root,
                &data_dir,
                &manifest,
            ));
        }
    }
    if let Some(ref js_entry) = bundle.js_entry {
        files.push(js_entry.clone());
    }
    files.sort();
    files.dedup();
    files
}

impl PluginsConfig {
    pub fn candidates(&self) -> Vec<(PluginOrigin, PathBuf)> {
        let mut paths = Vec::new();
        if self.include_project_plugins {
            let dir = self
                .workspace
                .join(mizar_tools::config::CONFIG_DIR_NAME)
                .join("plugins");
            paths.extend(
                discover_plugin_dirs(&dir)
                    .into_iter()
                    .chain(self.project_extra_paths.iter().cloned())
                    .map(|path| (PluginOrigin::Project, path)),
            );
        }
        if self.include_global_plugins {
            if let Some(dir) = self.global_plugins_dir.clone().or_else(|| {
                mizar_tools::config::resolve_global_config_dir().map(|d| d.join("plugins"))
            }) {
                paths.extend(
                    discover_plugin_dirs(&dir)
                        .into_iter()
                        .map(|path| (PluginOrigin::Global, path)),
                );
            }
            paths.extend(
                self.extra_paths
                    .iter()
                    .cloned()
                    .map(|path| (PluginOrigin::Configured, path)),
            );
        }
        paths
    }
}

/// Collects all executable workspace files (project mcp.json and project plugin manifests/scripts).
pub fn collect_workspace_trust_files(workspace: &Path) -> Vec<PathBuf> {
    collect_workspace_trust_files_with_extra_paths(workspace, &[])
}

/// Include the host's active project directories even when settings on disk
/// are invalid. Only paths are retained, never approval or file contents.
pub fn collect_workspace_trust_files_with_extra_paths(
    workspace: &Path,
    active_paths: &[PathBuf],
) -> Vec<PathBuf> {
    let mut paths = project_extra_paths(workspace).unwrap_or_default();
    for path in active_paths {
        if !paths.contains(path) {
            paths.push(path.clone());
        }
    }
    collect_project_files(workspace, paths)
}

pub(crate) fn project_extra_paths(workspace: &Path) -> Option<Vec<PathBuf>> {
    let settings = workspace
        .join(mizar_tools::config::CONFIG_DIR_NAME)
        .join("settings.json");
    let raw = match std::fs::read_to_string(settings) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Some(Vec::new()),
        Err(_) => return None,
    };
    let settings = serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}')).ok()?;
    let Some(paths) = settings.pointer("/plugins/extraPaths") else {
        return Some(Vec::new());
    };
    let paths = serde_json::from_value::<Vec<PathBuf>>(paths.clone()).ok()?;
    Some(paths.into_iter().map(|path| workspace.join(path)).collect())
}

pub(crate) fn collect_project_files(
    workspace: &Path,
    project_extra_paths: Vec<PathBuf>,
) -> Vec<PathBuf> {
    let mut files = mizar_tools::trust::collect_project_mcp_files(workspace);
    let project = PluginsConfig {
        workspace: workspace.to_owned(),
        include_project_plugins: true,
        project_extra_paths,
        ..Default::default()
    };
    for (_, path) in project.candidates() {
        if let Ok(bundle) = load_bundle(&path, PluginOrigin::Project) {
            files.extend(collect_bundle_trust_files(&bundle));
        }
    }
    files.sort();
    files.dedup();
    files
}
