use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const DEFAULT_HOOK_TIMEOUT_MS: u64 = 15_000;
pub const DEFAULT_MAX_STDOUT_BYTES: usize = 256 * 1024;
pub const DEFAULT_MAX_STDERR_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum HookEvent {
    SessionStart,
    UserPromptSubmit,
    PreToolUse,
    PostToolUse,
    Stop,
}

impl HookEvent {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SessionStart => "SessionStart",
            Self::UserPromptSubmit => "UserPromptSubmit",
            Self::PreToolUse => "PreToolUse",
            Self::PostToolUse => "PostToolUse",
            Self::Stop => "Stop",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HookHandlerConfig {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub extensions: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HooksManifest {
    #[serde(rename = "$schema", default)]
    pub schema: Option<String>,
    #[serde(default)]
    pub hooks: BTreeMap<HookEvent, Vec<HookHandlerConfig>>,
    #[serde(default)]
    pub extensions: BTreeMap<String, Value>,
}

#[derive(Debug, Clone)]
pub struct HookSource {
    pub plugin_id: String,
    pub plugin_root: PathBuf,
    pub plugin_data: PathBuf,
    pub manifest: HooksManifest,
    pub trusted: bool,
}

#[derive(Debug, Clone)]
pub struct HooksConfig {
    pub enabled: bool,
    pub timeout_ms: u64,
    pub max_stdout_bytes: usize,
    pub max_stderr_bytes: usize,
    pub run_nested_tool_calls: bool,
}

impl Default for HooksConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            timeout_ms: DEFAULT_HOOK_TIMEOUT_MS,
            max_stdout_bytes: DEFAULT_MAX_STDOUT_BYTES,
            max_stderr_bytes: DEFAULT_MAX_STDERR_BYTES,
            run_nested_tool_calls: false,
        }
    }
}

pub fn is_valid_plugin_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.starts_with('.')
        && !id.contains("..")
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

pub fn resolve_plugin_data_dir(plugin_id: &str) -> Result<PathBuf, String> {
    if !is_valid_plugin_id(plugin_id) {
        return Err(format!("invalid plugin id `{plugin_id}` for PLUGIN_DATA"));
    }
    let base = mizar_tools::config::resolve_global_config_dir()
        .ok_or_else(|| "cannot resolve global config directory for PLUGIN_DATA".to_string())?;
    Ok(base.join("plugin-data").join(plugin_id))
}

pub fn parse_hooks_manifest(path: &Path) -> Result<HooksManifest, String> {
    let raw = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    parse_hooks_bytes(path, &raw)
}

pub fn parse_hooks_bytes(path: &Path, bytes: &[u8]) -> Result<HooksManifest, String> {
    let raw = std::str::from_utf8(bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    let no_bom = raw.strip_prefix('\u{FEFF}').unwrap_or(raw);
    let manifest: HooksManifest =
        serde_json::from_str(no_bom).map_err(|e| format!("{}: {e}", path.display()))?;
    for (event, handlers) in &manifest.hooks {
        for (idx, handler) in handlers.iter().enumerate() {
            if handler.command.trim().is_empty() {
                return Err(format!(
                    "{}: hook {}[{idx}] has empty command",
                    path.display(),
                    event.as_str()
                ));
            }
        }
    }
    Ok(manifest)
}

/// Expands `${PLUGIN_ROOT}` and `${PLUGIN_DATA}` in a single non-recursive pass.
pub fn expand_hook_arg(raw: &str, plugin_root: &Path, plugin_data: &Path) -> String {
    let root = plugin_root.to_string_lossy();
    let data = plugin_data.to_string_lossy();
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(idx) = rest.find("${") {
        out.push_str(&rest[..idx]);
        let after = &rest[idx..];
        if let Some(tail) = after.strip_prefix("${PLUGIN_ROOT}") {
            out.push_str(&root);
            rest = tail;
        } else if let Some(tail) = after.strip_prefix("${PLUGIN_DATA}") {
            out.push_str(&data);
            rest = tail;
        } else {
            out.push_str("${");
            rest = &after[2..];
        }
    }
    out.push_str(rest);
    out
}

/// Collects local executable/script paths referenced by a hooks manifest for trust fingerprinting.
pub fn referenced_hook_files(plugin_root: &Path, manifest: &HooksManifest) -> Vec<PathBuf> {
    referenced_hook_files_with_data(plugin_root, Path::new(""), manifest)
}

// An interpreter can execute a data-directory argument, even without a script
// extension. Only omit operands with known write-only semantics, per invocation.
fn is_data_output(handler: &HookHandlerConfig, index: usize, data: &Path, file: &Path) -> bool {
    if !cfg!(unix) || !handler.args[index].starts_with("${PLUGIN_DATA}/") || !data.is_absolute() {
        return false;
    }
    let Ok(relative) = file.strip_prefix(data) else {
        return false;
    };
    if !relative
        .components()
        .all(|part| matches!(part, std::path::Component::Normal(_)))
    {
        return false;
    }
    // A linked output can redirect writes outside the approved data directory.
    // Check the file, nested directories, plugin id and plugin-data itself.
    let base = data.parent().and_then(Path::parent);
    if !file
        .ancestors()
        .take_while(|p| Some(*p) != base)
        .all(|p| p.symlink_metadata().is_ok_and(|meta| !meta.is_symlink()))
    {
        return false;
    }
    // Bare command names can resolve to arbitrary wrappers via PATH.
    match handler.command.as_str() {
        "/bin/tee" | "/usr/bin/tee" => true,
        "/bin/cp" | "/usr/bin/cp" => {
            let args = handler.args.as_slice();
            let operands = if args.first().is_some_and(|arg| arg == "--") {
                &args[1..]
            } else {
                args
            };
            index + 1 == args.len() && operands.len() == 2 && !operands[0].starts_with('-')
        }
        _ => false,
    }
}

pub fn referenced_hook_files_with_data(
    plugin_root: &Path,
    plugin_data: &Path,
    manifest: &HooksManifest,
) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for handlers in manifest.hooks.values() {
        for handler in handlers {
            let command = plugin_root.join(&handler.command);
            if command.is_file() {
                files.push(command);
            }
            for (index, arg) in handler.args.iter().enumerate() {
                // Interpreters resolve bare script arguments from the same
                // working directory as the hook process.
                if plugin_data.as_os_str().is_empty() && arg.contains("${PLUGIN_DATA}") {
                    continue;
                }
                let expanded = expand_hook_arg(arg, plugin_root, plugin_data);
                // An interpreter can load a script through an option such as
                // node --require=./setup.js as well as a standalone argument.
                let option_value = expanded
                    .strip_prefix("--")
                    .and_then(|arg| arg.split_once('='))
                    .map(|(_, value)| value);
                for path in std::iter::once(expanded.as_str()).chain(option_value) {
                    let candidate = plugin_root.join(path);
                    if candidate.is_file()
                        && !is_data_output(handler, index, plugin_data, &candidate)
                    {
                        files.push(candidate);
                    }
                }
            }
        }
    }
    files.sort();
    files.dedup();
    files
}
