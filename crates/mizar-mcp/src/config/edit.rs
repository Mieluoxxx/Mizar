use std::collections::{BTreeMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use mizar_tools::config::{CONFIG_DIR_NAME, resolve_global_config_dir};
use serde_json::{Map, Value};

use super::{McpExposure, McpProtocol, McpServerConfig, mcp_namespace};

const MCP_FILE_NAME: &str = "mcp.json";
const MAX_SYMLINK_HOPS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpScope {
    Global,
    Project,
}

impl McpScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Project => "project",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveMcpResult {
    pub path: PathBuf,
    pub replaced: bool,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoveMcpResult {
    pub path: PathBuf,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetEnabledResult {
    pub path: PathBuf,
    pub created_override: bool,
    pub enabled: bool,
}

pub fn resolve_mcp_path(
    scope: McpScope,
    workspace: &Path,
    global_dir: Option<&Path>,
) -> Result<PathBuf, String> {
    match scope {
        McpScope::Global => {
            let dir = global_dir
                .map(Path::to_path_buf)
                .or_else(resolve_global_config_dir)
                .ok_or_else(|| {
                    "cannot determine global config directory (set MIZAR_HOME or HOME)".to_string()
                })?;
            Ok(dir.join(MCP_FILE_NAME))
        }
        McpScope::Project => Ok(workspace.join(CONFIG_DIR_NAME).join(MCP_FILE_NAME)),
    }
}

/// Rejects isolated project MCP writes that resolve outside `<workspace>/.mizar`
/// or overlap the global MCP config directory (e.g. via symlinks or `workspace == $HOME`).
pub fn ensure_isolated_project_target(
    target_path: &Path,
    workspace: &Path,
    global_dir: Option<&Path>,
) -> Result<(), String> {
    let ws_canon = canonicalize_config_path(workspace)?;
    let expected_dir = ws_canon.join(CONFIG_DIR_NAME);
    let target_parent_raw = target_path.parent().ok_or_else(|| {
        format!(
            "{}: target path has no parent directory",
            target_path.display()
        )
    })?;
    if fs::symlink_metadata(target_parent_raw).is_ok_and(|m| m.file_type().is_symlink()) {
        let link_target = canonicalize_config_path(target_parent_raw)?;
        if link_target != expected_dir {
            return Err(format!(
                "cannot modify MCP config through symlinked directory in --isolated mode: {} resolves to {}",
                target_parent_raw.display(),
                link_target.display()
            ));
        }
    }
    let target_canon = canonicalize_config_path(target_path)?;
    let target_parent = target_canon.parent().ok_or_else(|| {
        format!(
            "{}: target path has no parent directory",
            target_path.display()
        )
    })?;
    if target_parent != expected_dir || !target_canon.starts_with(&expected_dir) {
        return Err(format!(
            "cannot modify MCP config outside project directory in --isolated mode: {} resolves to {}",
            target_path.display(),
            target_canon.display()
        ));
    }
    if let Some(gdir) = global_dir
        .map(Path::to_path_buf)
        .or_else(resolve_global_config_dir)
    {
        let global_dir_canon = canonicalize_config_path(&gdir)?;
        let global_file_canon = canonicalize_config_path(&gdir.join(MCP_FILE_NAME))?;
        if target_parent == global_dir_canon || target_canon == global_file_canon {
            return Err(format!(
                "cannot modify global MCP config in --isolated mode: {} overlaps global config directory {}",
                target_path.display(),
                gdir.display()
            ));
        }
    }
    Ok(())
}

pub fn validate_server_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.trim() != name {
        return Err("server name must be non-empty without leading or trailing spaces".into());
    }
    if !name
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | ':'))
    {
        return Err(format!(
            "invalid server name `{name}`: allowed characters are ASCII letters, digits, '_', '-', '.', ':'"
        ));
    }
    Ok(())
}

pub fn validate_header_pair(key: &str, value: &str) -> Result<(), String> {
    if key.is_empty() {
        return Err("header name must be non-empty".into());
    }
    if key
        .chars()
        .any(|ch| ch == ':' || ch == '\r' || ch == '\n' || ch == '\0' || ch.is_whitespace())
    {
        return Err(format!("invalid header name `{key}`"));
    }
    if value
        .chars()
        .any(|ch| ch == '\r' || ch == '\n' || ch == '\0')
    {
        return Err(format!(
            "header `{key}` value contains invalid control characters"
        ));
    }
    Ok(())
}

pub fn validate_env_pair(key: &str, value: &str) -> Result<(), String> {
    if key.is_empty() {
        return Err("environment variable name must be non-empty".into());
    }
    if key
        .chars()
        .any(|ch| ch == '=' || ch == '\0' || ch.is_whitespace())
    {
        return Err(format!("invalid environment variable name `{key}`"));
    }
    if value.contains('\0') {
        return Err(format!(
            "environment variable `{key}` value contains NUL byte"
        ));
    }
    Ok(())
}

fn substitute_env_placeholders_for_validation(raw: &str) -> Result<String, String> {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    let mut first = true;
    while let Some(start) = rest.find("${") {
        let prefix = &rest[..start];
        out.push_str(prefix);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            return Err("unclosed `${` placeholder".into());
        };
        let var_name = &after[..end];
        if var_name.trim().is_empty() {
            return Err("empty `${}` environment variable placeholder".into());
        }
        let dummy = if first && start == 0 {
            "https://example.invalid"
        } else if out.ends_with(':') {
            // Numeric placeholder when following `:` so `${PORT}` validates as a port (and stays valid in userinfo).
            "443"
        } else {
            "example.invalid"
        };
        out.push_str(dummy);
        rest = &after[end + 1..];
        first = false;
    }
    out.push_str(rest);
    Ok(out)
}

fn validate_server_url(url: &str) -> Result<(), String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err("server `url` must be non-empty".into());
    }
    if let Some(rest) = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
    {
        if rest.starts_with('/') {
            return Err(format!("invalid server URL `{url}`: missing host"));
        }
    } else if !trimmed.starts_with("${") {
        return Err(format!(
            "invalid server URL `{url}`: expected http://, https://, or ${{VAR}} prefix"
        ));
    }
    if trimmed
        .chars()
        .any(|ch| ch.is_ascii_control() || ch.is_whitespace())
    {
        return Err(format!(
            "invalid server URL `{url}`: must not contain whitespace or control characters"
        ));
    }
    let candidate = substitute_env_placeholders_for_validation(trimmed)
        .map_err(|reason| format!("invalid server URL `{url}`: {reason}"))?;
    let parsed = reqwest::Url::parse(&candidate)
        .map_err(|err| format!("invalid server URL `{url}`: {err}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!(
            "invalid server URL `{url}`: expected http:// or https:// scheme"
        ));
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err(format!("invalid server URL `{url}`: missing host"));
    }
    Ok(())
}

pub fn validate_server_config(cfg: &McpServerConfig) -> Result<(), String> {
    match (&cfg.command, &cfg.url) {
        (Some(_), Some(_)) => {
            return Err("server config cannot specify both `command` and `url`".into());
        }
        (None, None) => {
            return Err("server config must specify either `command` or `url`".into());
        }
        (Some(cmd), None) => {
            if cmd.trim().is_empty() {
                return Err("server `command` must be non-empty".into());
            }
        }
        (None, Some(url)) => {
            validate_server_url(url)?;
        }
    }
    if cfg.timeout_ms == Some(0) {
        return Err("`timeoutMs` must be greater than 0".into());
    }
    for (k, v) in &cfg.env {
        validate_env_pair(k, v)?;
    }
    for (k, v) in &cfg.headers {
        validate_header_pair(k, v)?;
    }
    Ok(())
}

/// Scans `${VAR}` placeholders matching `mizar_tools::config::expand_env_vars` semantics.
pub fn collect_unset_env_vars(raw: &str) -> Vec<String> {
    let mut missing = Vec::new();
    let mut seen = HashSet::new();
    let mut rest = raw;
    while let Some(start) = rest.find("${") {
        let after = &rest[start + 2..];
        if let Some(end) = after.find('}') {
            let var_name = &after[..end];
            if !var_name.is_empty()
                && std::env::var_os(var_name).is_none()
                && seen.insert(var_name.to_string())
            {
                missing.push(var_name.to_string());
            }
            rest = &after[end + 1..];
        } else {
            break;
        }
    }
    missing
}

pub fn collect_config_env_warnings(name: &str, cfg: &McpServerConfig) -> Vec<String> {
    let mut missing = Vec::new();
    let mut seen = HashSet::new();
    let mut push_from = |raw: &str| {
        for var in collect_unset_env_vars(raw) {
            if seen.insert(var.clone()) {
                missing.push(var);
            }
        }
    };
    if let Some(cmd) = &cfg.command {
        push_from(cmd);
    }
    for arg in &cfg.args {
        push_from(arg);
    }
    for v in cfg.env.values() {
        push_from(v);
    }
    if let Some(url) = &cfg.url {
        push_from(url);
    }
    for v in cfg.headers.values() {
        push_from(v);
    }
    if missing.is_empty() {
        Vec::new()
    } else {
        vec![format!(
            "server `{name}` references unset environment variable(s): {} (mizar expands unset ${{VAR}} to an empty string)",
            missing.join(", ")
        )]
    }
}

pub fn read_mcp_root_map(path: &Path) -> Result<Map<String, Value>, String> {
    if !path.exists() {
        return Ok(Map::new());
    }
    let raw = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let no_bom = raw.strip_prefix('\u{FEFF}').unwrap_or(&raw);
    if no_bom.trim().is_empty() {
        return Ok(Map::new());
    }
    let val: Value =
        serde_json::from_str(no_bom).map_err(|e| format!("{}: {e}", path.display()))?;
    match val {
        Value::Object(map) => Ok(map),
        _ => Err(format!(
            "{}: top-level JSON value must be an object",
            path.display()
        )),
    }
}

fn mcp_servers_map(root: &Map<String, Value>) -> Option<&Map<String, Value>> {
    root.get("mcpServers").and_then(Value::as_object)
}

fn ensure_mcp_servers_mut<'a>(
    root: &'a mut Map<String, Value>,
    path: &Path,
) -> Result<&'a mut Map<String, Value>, String> {
    if !root.contains_key("mcpServers") {
        root.insert("mcpServers".into(), Value::Object(Map::new()));
    }
    root.get_mut("mcpServers")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| format!("{}: `mcpServers` must be a JSON object", path.display()))
}

fn is_override_only_value(entry: &Value) -> bool {
    entry.as_object().is_some_and(|obj| {
        obj.get("command").is_none_or(Value::is_null) && obj.get("url").is_none_or(Value::is_null)
    })
}

fn check_namespace_collision(
    name: &str,
    target_servers: &Map<String, Value>,
    target_path: &Path,
    other_scope_path: Option<&Path>,
) -> Result<(), String> {
    let target_ns = mcp_namespace(name);
    for existing in target_servers.keys() {
        if existing != name && mcp_namespace(existing) == target_ns {
            return Err(format!(
                "server name `{name}` collides with `{existing}` in {} (both map to namespace `{target_ns}`)",
                target_path.display()
            ));
        }
    }
    if let Some(other_path) = other_scope_path
        && !same_config_path(other_path, target_path)
        && let Ok(other_root) = read_mcp_root_map(other_path)
        && let Some(other_servers) = mcp_servers_map(&other_root)
    {
        for existing in other_servers.keys() {
            if existing != name && mcp_namespace(existing) == target_ns {
                return Err(format!(
                    "server name `{name}` collides with `{existing}` in {} (both map to namespace `{target_ns}`)",
                    other_path.display()
                ));
            }
        }
    }
    Ok(())
}

fn exposure_str(exposure: McpExposure) -> &'static str {
    match exposure {
        McpExposure::Codemode => "codemode",
        McpExposure::Deferred => "deferred",
        McpExposure::Direct => "direct",
        McpExposure::Hidden => "hidden",
    }
}

fn build_entry_value(cfg: &McpServerConfig) -> Value {
    let mut obj = Map::new();
    if cfg.protocol != McpProtocol::Auto {
        obj.insert("protocol".into(), Value::String("2026-07-28".into()));
    }
    if let Some(cmd) = &cfg.command {
        obj.insert("command".into(), Value::String(cmd.clone()));
        if !cfg.args.is_empty() {
            obj.insert(
                "args".into(),
                Value::Array(cfg.args.iter().cloned().map(Value::String).collect()),
            );
        }
        if !cfg.env.is_empty() {
            let env: BTreeMap<_, _> = cfg.env.iter().collect();
            let env_map = env
                .into_iter()
                .map(|(k, v)| (k.clone(), Value::String(v.clone())))
                .collect();
            obj.insert("env".into(), Value::Object(env_map));
        }
        if let Some(cwd) = &cfg.cwd {
            obj.insert("cwd".into(), Value::String(cwd.display().to_string()));
        }
    } else if let Some(url) = &cfg.url {
        obj.insert("url".into(), Value::String(url.clone()));
        if !cfg.headers.is_empty() {
            let headers: BTreeMap<_, _> = cfg.headers.iter().collect();
            let headers_map = headers
                .into_iter()
                .map(|(k, v)| (k.clone(), Value::String(v.clone())))
                .collect();
            obj.insert("headers".into(), Value::Object(headers_map));
        }
    }
    if !cfg.enabled {
        obj.insert("enabled".into(), Value::Bool(false));
    }
    if cfg.exposure != McpExposure::Codemode {
        obj.insert(
            "exposure".into(),
            Value::String(exposure_str(cfg.exposure).into()),
        );
    }
    if !cfg.tool_exposure.is_empty() {
        let tool_exp: BTreeMap<_, _> = cfg.tool_exposure.iter().collect();
        let map = tool_exp
            .into_iter()
            .map(|(k, &v)| (k.clone(), Value::String(exposure_str(v).into())))
            .collect();
        obj.insert("toolExposure".into(), Value::Object(map));
    }
    if let Some(desc) = &cfg.description {
        obj.insert("description".into(), Value::String(desc.clone()));
    }
    if let Some(timeout_ms) = cfg.timeout_ms {
        obj.insert("timeoutMs".into(), Value::from(timeout_ms));
    }
    Value::Object(obj)
}

fn root_has_secrets(root: &Map<String, Value>) -> bool {
    mcp_servers_map(root).is_some_and(|servers| {
        servers.values().any(|entry| {
            entry.as_object().is_some_and(|obj| {
                obj.get("env")
                    .and_then(Value::as_object)
                    .is_some_and(|m| !m.is_empty())
                    || obj
                        .get("headers")
                        .and_then(Value::as_object)
                        .is_some_and(|m| !m.is_empty())
            })
        })
    })
}

fn resolve_write_target(path: &Path) -> Result<PathBuf, String> {
    let mut cur = path.to_path_buf();
    for _ in 0..MAX_SYMLINK_HOPS {
        let meta = match fs::symlink_metadata(&cur) {
            Ok(m) => m,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(cur),
            Err(err) => return Err(format!("{}: {err}", cur.display())),
        };
        if !meta.file_type().is_symlink() {
            return Ok(cur);
        }
        let target = fs::read_link(&cur).map_err(|e| format!("{}: {e}", cur.display()))?;
        cur = if target.is_absolute() {
            target
        } else {
            cur.parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."))
                .join(target)
        };
    }
    Err(format!("{}: too many symlink levels", path.display()))
}

fn write_mcp_root_map_atomic_in(
    path: &Path,
    root: &Map<String, Value>,
    isolated_workspace: Option<&Path>,
) -> Result<PathBuf, String> {
    if let Some(ws) = isolated_workspace {
        ensure_isolated_project_target(path, ws, None)?;
    }
    // Follow symlinks so atomic rename updates the target file instead of replacing the link.
    let target = resolve_write_target(path)?;
    if let Some(ws) = isolated_workspace {
        ensure_isolated_project_target(&target, ws, None)?;
    }
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;

    let mut rendered =
        serde_json::to_string_pretty(&Value::Object(root.clone())).map_err(|e| e.to_string())?;
    rendered.push('\n');

    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(MCP_FILE_NAME);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{nanos}", std::process::id()));

    #[cfg(unix)]
    let existing_mode = fs::metadata(&target).ok().map(|m| {
        use std::os::unix::fs::PermissionsExt;
        m.permissions().mode() & 0o777
    });

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mode = if root_has_secrets(root) {
            0o600
        } else {
            existing_mode.unwrap_or(0o644)
        };
        opts.mode(mode);
    }

    let write_res = (|| -> Result<(), String> {
        let mut file = opts
            .open(&tmp_path)
            .map_err(|e| format!("{}: {e}", tmp_path.display()))?;
        file.write_all(rendered.as_bytes())
            .map_err(|e| format!("{}: {e}", tmp_path.display()))?;
        file.sync_all()
            .map_err(|e| format!("{}: {e}", tmp_path.display()))?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    fs::rename(&tmp_path, &target).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!("{}: {e}", target.display())
    })?;
    Ok(target)
}

fn scope_hint(current: McpScope) -> &'static str {
    match current {
        McpScope::Global => "pass -l/--local to target the project config",
        McpScope::Project => "omit -l/--local to target the global config",
    }
}

fn canonicalize_config_path(path: &Path) -> Result<PathBuf, String> {
    let resolved = resolve_write_target(path)?;
    if let Ok(canon) = fs::canonicalize(&resolved) {
        return Ok(canon);
    }
    let mut missing = Vec::new();
    let mut cur = resolved.as_path();
    while !cur.exists() {
        let Some(name) = cur.file_name() else {
            break;
        };
        missing.push(name.to_os_string());
        match cur.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => cur = parent,
            _ => {
                cur = Path::new(".");
                break;
            }
        }
    }
    let mut base = fs::canonicalize(cur).unwrap_or_else(|_| cur.to_path_buf());
    for part in missing.into_iter().rev() {
        base.push(part);
    }
    Ok(base)
}

fn same_config_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (canonicalize_config_path(a), canonicalize_config_path(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

fn lock_file_path(canonical_target: &Path) -> PathBuf {
    let parent = canonical_target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = canonical_target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(MCP_FILE_NAME);
    parent.join(format!(".{file_name}.lock"))
}

struct LockSpec {
    path: PathBuf,
    create_parent: bool,
    required: bool,
}

fn open_lock_file(
    path: &Path,
    create_parent: bool,
    required: bool,
) -> Result<Option<fs::File>, String> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if !parent.exists() {
        if !create_parent {
            return Ok(None);
        }
        if let Err(err) = fs::create_dir_all(parent) {
            if !required
                && matches!(
                    err.kind(),
                    std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
                )
            {
                return Ok(None);
            }
            return Err(format!("{}: {err}", parent.display()));
        }
    }
    // Never unlink flock files so concurrent processes always contend on the same inode.
    match OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
    {
        Ok(file) => Ok(Some(file)),
        Err(err)
            if !required
                && matches!(
                    err.kind(),
                    std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
                ) =>
        {
            Ok(None)
        }
        Err(err) => Err(format!("{}: {err}", path.display())),
    }
}

fn with_config_locks<T>(
    target_path: &Path,
    other_scope_path: Option<&Path>,
    target_scope: McpScope,
    create_target_parent: bool,
    f: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let target_canon = canonicalize_config_path(target_path)?;
    let target_lock = lock_file_path(&target_canon);
    let mut specs = vec![LockSpec {
        path: target_lock,
        create_parent: create_target_parent,
        required: true,
    }];

    // Only project writes also take the global lock (for cross-scope collision coordination).
    // Global writes never create lock files in the project directory, so read-only workspaces
    // remain writable globally and git working trees stay clean.
    if target_scope == McpScope::Project
        && let Some(other) = other_scope_path
        && let Ok(other_canon) = canonicalize_config_path(other)
        && other_canon != target_canon
    {
        let other_lock = lock_file_path(&other_canon);
        if other_lock != specs[0].path {
            specs.push(LockSpec {
                path: other_lock,
                create_parent: false,
                required: false,
            });
        }
    }

    // Deterministic canonical ordering prevents AB-BA deadlocks across concurrent edits.
    specs.sort_by(|a, b| a.path.cmp(&b.path));
    specs.dedup_by(|later, earlier| {
        if later.path == earlier.path {
            earlier.create_parent |= later.create_parent;
            earlier.required |= later.required;
            true
        } else {
            false
        }
    });

    let mut guards: Vec<fs::File> = Vec::with_capacity(specs.len());
    #[cfg(unix)]
    let mut locked_ids: Vec<(u64, u64)> = Vec::with_capacity(specs.len());

    for spec in specs {
        let Some(file) = open_lock_file(&spec.path, spec.create_parent, spec.required)? else {
            continue;
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let meta = file
                .metadata()
                .map_err(|e| format!("{}: {e}", spec.path.display()))?;
            let id = (meta.dev(), meta.ino());
            // Defense-in-depth against hardlinked lock files causing same-process self-deadlock.
            if locked_ids.contains(&id) {
                continue;
            }
            file.lock()
                .map_err(|e| format!("{}: {e}", spec.path.display()))?;
            locked_ids.push(id);
        }
        #[cfg(not(unix))]
        file.lock()
            .map_err(|e| format!("{}: {e}", spec.path.display()))?;
        guards.push(file);
    }

    let result = f();
    drop(guards);
    result
}

pub fn save_mcp_server(
    target_path: &Path,
    other_scope_path: Option<&Path>,
    target_scope: McpScope,
    name: &str,
    cfg: &McpServerConfig,
    force: bool,
) -> Result<SaveMcpResult, String> {
    save_mcp_server_in(
        target_path,
        other_scope_path,
        target_scope,
        name,
        cfg,
        force,
        None,
    )
}

pub fn save_mcp_server_isolated(
    workspace: &Path,
    target_path: &Path,
    other_scope_path: Option<&Path>,
    target_scope: McpScope,
    name: &str,
    cfg: &McpServerConfig,
    force: bool,
) -> Result<SaveMcpResult, String> {
    save_mcp_server_in(
        target_path,
        other_scope_path,
        target_scope,
        name,
        cfg,
        force,
        Some(workspace),
    )
}

fn save_mcp_server_in(
    target_path: &Path,
    other_scope_path: Option<&Path>,
    target_scope: McpScope,
    name: &str,
    cfg: &McpServerConfig,
    force: bool,
    isolated_workspace: Option<&Path>,
) -> Result<SaveMcpResult, String> {
    validate_server_name(name)?;
    validate_server_config(cfg)?;

    with_config_locks(target_path, other_scope_path, target_scope, true, || {
        if let Some(ws) = isolated_workspace {
            ensure_isolated_project_target(target_path, ws, None)?;
        }
        let mut root = read_mcp_root_map(target_path)?;
        let servers = ensure_mcp_servers_mut(&mut root, target_path)?;
        check_namespace_collision(name, servers, target_path, other_scope_path)?;

        let replaced = servers.contains_key(name);
        if replaced && !force {
            return Err(format!(
                "MCP server `{name}` already exists in {}; pass --force to overwrite",
                target_path.display()
            ));
        }

        servers.insert(name.to_string(), build_entry_value(cfg));
        write_mcp_root_map_atomic_in(target_path, &root, isolated_workspace)?;

        Ok(SaveMcpResult {
            path: target_path.to_path_buf(),
            replaced,
            warnings: collect_config_env_warnings(name, cfg),
        })
    })
}

pub fn remove_mcp_server(
    target_path: &Path,
    other_scope_path: Option<&Path>,
    target_scope: McpScope,
    name: &str,
) -> Result<RemoveMcpResult, String> {
    remove_mcp_server_in(target_path, other_scope_path, target_scope, name, None)
}

pub fn remove_mcp_server_isolated(
    workspace: &Path,
    target_path: &Path,
    other_scope_path: Option<&Path>,
    target_scope: McpScope,
    name: &str,
) -> Result<RemoveMcpResult, String> {
    remove_mcp_server_in(
        target_path,
        other_scope_path,
        target_scope,
        name,
        Some(workspace),
    )
}

fn remove_mcp_server_in(
    target_path: &Path,
    other_scope_path: Option<&Path>,
    target_scope: McpScope,
    name: &str,
    isolated_workspace: Option<&Path>,
) -> Result<RemoveMcpResult, String> {
    validate_server_name(name)?;

    with_config_locks(target_path, other_scope_path, target_scope, false, || {
        if let Some(ws) = isolated_workspace {
            ensure_isolated_project_target(target_path, ws, None)?;
        }
        let mut root = read_mcp_root_map(target_path)?;
        let removed =
            if let Some(servers) = root.get_mut("mcpServers").and_then(Value::as_object_mut) {
                servers.remove(name)
            } else if root.contains_key("mcpServers") {
                return Err(format!(
                    "{}: `mcpServers` must be a JSON object",
                    target_path.display()
                ));
            } else {
                None
            };

        if removed.is_none() {
            if let Some(other_path) = other_scope_path
                && !same_config_path(other_path, target_path)
                && let Ok(other_root) = read_mcp_root_map(other_path)
                && mcp_servers_map(&other_root).is_some_and(|m| m.contains_key(name))
            {
                return Err(format!(
                    "MCP server `{name}` not found in {} scope ({}), but exists in {} ({}); {}",
                    target_scope.as_str(),
                    target_path.display(),
                    match target_scope {
                        McpScope::Global => "project",
                        McpScope::Project => "global",
                    },
                    other_path.display(),
                    scope_hint(target_scope)
                ));
            }
            return Err(format!(
                "MCP server `{name}` not found in {} scope ({})",
                target_scope.as_str(),
                target_path.display()
            ));
        }

        write_mcp_root_map_atomic_in(target_path, &root, isolated_workspace)?;

        let mut warnings = Vec::new();
        if target_scope == McpScope::Global
            && let Some(project_path) = other_scope_path
            && !same_config_path(project_path, target_path)
            && let Ok(project_root) = read_mcp_root_map(project_path)
            && let Some(entry) = mcp_servers_map(&project_root).and_then(|m| m.get(name))
            && is_override_only_value(entry)
        {
            warnings.push(format!(
                "dangling project override-only entry `{name}` remains in {} and will cause a load error; remove it with `mizar mcp remove -l {name}`",
                project_path.display()
            ));
        }

        Ok(RemoveMcpResult {
            path: target_path.to_path_buf(),
            warnings,
        })
    })
}

pub fn set_mcp_enabled(
    target_path: &Path,
    other_scope_path: Option<&Path>,
    target_scope: McpScope,
    name: &str,
    enabled: bool,
) -> Result<SetEnabledResult, String> {
    set_mcp_enabled_in(
        target_path,
        other_scope_path,
        target_scope,
        name,
        enabled,
        None,
    )
}

pub fn set_mcp_enabled_isolated(
    workspace: &Path,
    target_path: &Path,
    other_scope_path: Option<&Path>,
    target_scope: McpScope,
    name: &str,
    enabled: bool,
) -> Result<SetEnabledResult, String> {
    set_mcp_enabled_in(
        target_path,
        other_scope_path,
        target_scope,
        name,
        enabled,
        Some(workspace),
    )
}

fn set_mcp_enabled_in(
    target_path: &Path,
    other_scope_path: Option<&Path>,
    target_scope: McpScope,
    name: &str,
    enabled: bool,
    isolated_workspace: Option<&Path>,
) -> Result<SetEnabledResult, String> {
    validate_server_name(name)?;

    with_config_locks(
        target_path,
        other_scope_path,
        target_scope,
        target_scope == McpScope::Project,
        || {
            if let Some(ws) = isolated_workspace {
                ensure_isolated_project_target(target_path, ws, None)?;
            }
            let mut root = read_mcp_root_map(target_path)?;
            let exists_in_other = other_scope_path
                .filter(|other_path| !same_config_path(other_path, target_path))
                .and_then(|other_path| read_mcp_root_map(other_path).ok())
                .is_some_and(|other_root| {
                    mcp_servers_map(&other_root).is_some_and(|m| m.contains_key(name))
                });
            if let Some(servers) = root.get_mut("mcpServers").and_then(Value::as_object_mut)
                && let Some(entry) = servers.get_mut(name)
            {
                if target_scope == McpScope::Project
                    && enabled
                    && exists_in_other
                    && is_override_only_value(entry)
                {
                    return Err(format!(
                        "project config cannot enable global MCP server `{name}` (only `enabled: false` narrowing is allowed); remove the project override with `mizar mcp remove -l {name}` or enable globally without `-l`"
                    ));
                }
                let obj = entry.as_object_mut().ok_or_else(|| {
                    format!(
                        "{}: MCP server `{name}` must be a JSON object",
                        target_path.display()
                    )
                })?;
                obj.insert("enabled".into(), Value::Bool(enabled));
                write_mcp_root_map_atomic_in(target_path, &root, isolated_workspace)?;
                return Ok(SetEnabledResult {
                    path: target_path.to_path_buf(),
                    created_override: false,
                    enabled,
                });
            } else if root.contains_key("mcpServers") && !root["mcpServers"].is_object() {
                return Err(format!(
                    "{}: `mcpServers` must be a JSON object",
                    target_path.display()
                ));
            }

            if let Some(other_path) = other_scope_path
                && !same_config_path(other_path, target_path)
                && exists_in_other
            {
                if target_scope == McpScope::Project {
                    if enabled {
                        return Err(format!(
                            "project config cannot enable global MCP server `{name}` (only `enabled: false` narrowing is allowed); enable globally without `-l`"
                        ));
                    }
                    // Mirror security narrowing: project toggles on global entries only write `enabled: false`.
                    let servers = ensure_mcp_servers_mut(&mut root, target_path)?;
                    let mut override_obj = Map::new();
                    override_obj.insert("enabled".into(), Value::Bool(false));
                    servers.insert(name.to_string(), Value::Object(override_obj));
                    write_mcp_root_map_atomic_in(target_path, &root, isolated_workspace)?;
                    return Ok(SetEnabledResult {
                        path: target_path.to_path_buf(),
                        created_override: true,
                        enabled: false,
                    });
                }
                return Err(format!(
                    "MCP server `{name}` not found in global scope ({}), but exists in project ({}); {}",
                    target_path.display(),
                    other_path.display(),
                    scope_hint(target_scope)
                ));
            }

            Err(format!(
                "MCP server `{name}` not found in {} scope ({})",
                target_scope.as_str(),
                target_path.display()
            ))
        },
    )
}

pub fn find_dangling_project_overrides(
    workspace: &Path,
    global_dir: Option<&Path>,
) -> Vec<(String, PathBuf)> {
    let project_path = workspace.join(CONFIG_DIR_NAME).join(MCP_FILE_NAME);
    let Ok(project_root) = read_mcp_root_map(&project_path) else {
        return Vec::new();
    };
    let Some(project_servers) = mcp_servers_map(&project_root) else {
        return Vec::new();
    };
    let global_servers = global_dir
        .map(|d| d.join(MCP_FILE_NAME))
        .and_then(|p| read_mcp_root_map(&p).ok());
    let mut dangling: Vec<(String, PathBuf)> = project_servers
        .iter()
        .filter(|(name, entry)| {
            is_override_only_value(entry)
                && !global_servers
                    .as_ref()
                    .and_then(mcp_servers_map)
                    .is_some_and(|m| m.contains_key(*name))
        })
        .map(|(name, _)| (name.clone(), project_path.clone()))
        .collect();
    dangling.sort_by(|a, b| a.0.cmp(&b.0));
    dangling
}

pub fn find_namespace_collisions(
    entries: &[super::LoadedMcpEntry],
) -> Vec<(String, String, String)> {
    let mut seen: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for entry in entries {
        seen.entry(mcp_namespace(&entry.name))
            .or_default()
            .push(entry.name.clone());
    }
    let mut collisions = Vec::new();
    for (ns, names) in seen {
        if names.len() > 1 {
            collisions.push((ns, names[0].clone(), names[1].clone()));
        }
    }
    collisions
}
