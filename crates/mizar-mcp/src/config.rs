pub mod edit;

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use mizar_tools::config::CONFIG_DIR_NAME;
use mizar_tools::{ToolExposure, wildcard_matches};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum McpExposure {
    #[default]
    Codemode,
    Deferred,
    Direct,
    Hidden,
}

impl From<McpExposure> for ToolExposure {
    fn from(value: McpExposure) -> Self {
        match value {
            McpExposure::Codemode => ToolExposure::Codemode,
            McpExposure::Deferred => ToolExposure::Deferred,
            McpExposure::Direct => ToolExposure::Direct,
            McpExposure::Hidden => ToolExposure::Hidden,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct McpServerConfig {
    #[serde(default)]
    pub protocol: McpProtocol,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default)]
    pub cwd: Option<PathBuf>,

    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub headers: HashMap<String, String>,

    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub exposure: McpExposure,
    #[serde(default)]
    pub tool_exposure: HashMap<String, McpExposure>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum McpProtocol {
    #[default]
    #[serde(rename = "auto")]
    Auto,
    #[serde(rename = "2026-07-28")]
    Stateless,
}

fn default_true() -> bool {
    true
}

impl McpServerConfig {
    pub(crate) fn uses_exposure(&self, exposure: McpExposure) -> bool {
        self.enabled
            && (self.exposure == exposure || self.tool_exposure.values().any(|&v| v == exposure))
    }

    pub fn resolve_tool_exposure(&self, raw_tool_name: &str) -> McpExposure {
        if let Some(&exact) = self.tool_exposure.get(raw_tool_name) {
            return exact;
        }
        let mut best: Option<(usize, McpExposure)> = None;
        for (pattern, &exp) in &self.tool_exposure {
            if pattern.contains('*') && wildcard_matches(pattern, raw_tool_name) {
                let specificity = pattern.bytes().filter(|&b| b != b'*').count();
                if best.is_none_or(|(best_spec, _)| specificity > best_spec) {
                    best = Some((specificity, exp));
                }
            }
        }
        best.map(|(_, exp)| exp).unwrap_or(self.exposure)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct RawMcpFile {
    #[serde(default)]
    mcp_servers: HashMap<String, RawMcpEntry>,
    #[serde(default)]
    auto_enable_codemode: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct RawMcpEntry {
    protocol: Option<McpProtocol>,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    args: Option<Vec<String>>,
    #[serde(default)]
    env: Option<HashMap<String, String>>,
    #[serde(default)]
    cwd: Option<PathBuf>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    headers: Option<HashMap<String, String>>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    exposure: Option<McpExposure>,
    #[serde(default)]
    tool_exposure: Option<HashMap<String, McpExposure>>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

impl RawMcpEntry {
    fn is_override_only(&self) -> bool {
        self.command.is_none() && self.url.is_none()
    }

    fn into_full_config(self) -> McpServerConfig {
        McpServerConfig {
            protocol: self.protocol.unwrap_or_default(),
            command: self.command,
            args: self.args.unwrap_or_default(),
            env: self.env.unwrap_or_default(),
            cwd: self.cwd,
            url: self.url,
            headers: self.headers.unwrap_or_default(),
            enabled: self.enabled.unwrap_or(true),
            exposure: self.exposure.unwrap_or_default(),
            tool_exposure: self.tool_exposure.unwrap_or_default(),
            description: self.description,
            timeout_ms: self.timeout_ms,
        }
    }

    fn apply_override_onto(&self, target: &mut McpServerConfig) {
        if let Some(protocol) = self.protocol {
            target.protocol = protocol;
        }
        if let Some(enabled) = self.enabled {
            target.enabled = enabled;
        }
        if let Some(exposure) = self.exposure {
            target.exposure = exposure;
        }
        if let Some(tool_exp) = &self.tool_exposure {
            for (k, v) in tool_exp {
                target.tool_exposure.insert(k.clone(), *v);
            }
        }
        if let Some(desc) = &self.description {
            target.description = Some(desc.clone());
        }
        if let Some(t) = self.timeout_ms {
            target.timeout_ms = Some(t);
        }
    }
}

#[derive(Debug, Clone)]
pub struct LoadedMcpEntry {
    pub name: String,
    pub config: McpServerConfig,
    pub source: String,
    pub override_source: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct LoadedMcpConfig {
    pub entries: Vec<LoadedMcpEntry>,
    pub auto_enable_codemode: bool,
    pub errors: Vec<String>,
}

pub fn sanitize_mcp_identifier(raw: &str) -> String {
    let out: String = raw
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() {
        "server".to_string()
    } else {
        out
    }
}

pub fn mcp_namespace(server_name: &str) -> String {
    format!("mcp__{}", sanitize_mcp_identifier(server_name))
}

pub fn mcp_tool_name(server_name: &str, tool_name: &str) -> String {
    format!("{}__{}", mcp_namespace(server_name), tool_name)
}

fn read_mcp_file(path: &Path) -> Result<Option<RawMcpFile>, String> {
    if !path.exists() {
        return Ok(None);
    }
    let raw = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let no_bom = raw.strip_prefix('\u{FEFF}').unwrap_or(&raw);
    let parsed: RawMcpFile =
        serde_json::from_str(no_bom).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(Some(parsed))
}

pub fn load_mcp_config_with_global(workspace: &Path, global_dir: Option<&Path>) -> LoadedMcpConfig {
    let mut map: HashMap<String, LoadedMcpEntry> = HashMap::new();
    let mut errors = Vec::new();
    let mut auto_enable_codemode = true;

    let mut files = Vec::new();
    if let Some(dir) = global_dir {
        files.push(("global", dir.join("mcp.json")));
    }
    files.push(("project", workspace.join(CONFIG_DIR_NAME).join("mcp.json")));

    for (scope, path) in files {
        match read_mcp_file(&path) {
            Ok(Some(file)) => {
                if let Some(auto) = file.auto_enable_codemode {
                    auto_enable_codemode = auto;
                }
                for (name, raw_entry) in file.mcp_servers {
                    if scope == "project"
                        && raw_entry.is_override_only()
                        && let Some(existing) = map.get_mut(&name)
                    {
                        raw_entry.apply_override_onto(&mut existing.config);
                        existing.override_source = Some(path.display().to_string());
                        continue;
                    }
                    let cfg = raw_entry.into_full_config();
                    if cfg.command.is_none() && cfg.url.is_none() {
                        errors.push(format!(
                            "{}: MCP server `{name}` missing command or url",
                            path.display()
                        ));
                        continue;
                    }
                    map.insert(
                        name.clone(),
                        LoadedMcpEntry {
                            name,
                            config: cfg,
                            source: path.display().to_string(),
                            override_source: None,
                        },
                    );
                }
            }
            Ok(None) => {}
            Err(err) => errors.push(err),
        }
    }

    let mut entries: Vec<LoadedMcpEntry> = map.into_values().collect();
    entries.sort_by(|a, b| a.name.cmp(&b.name));

    LoadedMcpConfig {
        entries,
        auto_enable_codemode,
        errors,
    }
}
