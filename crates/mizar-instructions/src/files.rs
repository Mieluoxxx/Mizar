use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

use mizar_tools::normalize_lexical;

use crate::config::{InstructionScopeKind, InstructionsConfig};
use crate::digest::trimmed_instruction_digest;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredFile {
    pub canonical_path: PathBuf,
    pub display_path: String,
    pub scope_kind: InstructionScopeKind,
    pub content: String,
    pub digest: String,
    pub bytes: usize,
}

#[derive(Debug, Clone, Default)]
pub struct DiscoveryResult {
    pub project_root: PathBuf,
    pub global_files: Vec<DiscoveredFile>,
    pub project_files: Vec<DiscoveredFile>,
    pub warnings: Vec<String>,
}

fn resolve_home_dir(
    explicit: Option<&Path>,
    env_var: &str,
    default_subdir: &str,
) -> Option<PathBuf> {
    if let Some(dir) = explicit {
        return Some(dir.to_path_buf());
    }
    if let Ok(env) = std::env::var(env_var) {
        let trimmed = env.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    dirs::home_dir().map(|h| h.join(default_subdir))
}

pub fn resolve_mizar_home(explicit: Option<&Path>) -> Option<PathBuf> {
    resolve_home_dir(explicit, "MIZAR_HOME", ".mizar")
}

pub fn resolve_agents_home(explicit: Option<&Path>) -> Option<PathBuf> {
    resolve_home_dir(explicit, "MIZAR_AGENTS_HOME", ".agents")
}

pub fn canonical_or_abs(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };
    let lexical = normalize_lexical(&abs);
    if let Ok(canon) = std::fs::canonicalize(&lexical) {
        return canon;
    }
    if let (Some(parent), Some(name)) = (lexical.parent(), lexical.file_name())
        && let Ok(canon_parent) = std::fs::canonicalize(parent)
    {
        return canon_parent.join(name);
    }
    lexical
}

pub fn sanitize_candidates(raw: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for item in raw {
        let trimmed = item.trim();
        if trimmed.is_empty()
            || trimmed == "."
            || trimmed == ".."
            || trimmed.contains('/')
            || trimmed.contains('\\')
        {
            continue;
        }
        if !out.iter().any(|existing| existing == trimmed) {
            out.push(trimmed.to_string());
        }
    }
    out
}

pub fn find_project_root(workspace: &Path, markers: &[String]) -> PathBuf {
    find_root_within(&canonical_or_abs(workspace), markers, None)
}

fn find_root_within(workspace: &Path, markers: &[String], boundary: Option<&Path>) -> PathBuf {
    let markers = sanitize_candidates(markers);
    if markers.is_empty() {
        return workspace.to_path_buf();
    }
    workspace
        .ancestors()
        .take_while(|dir| boundary.is_none_or(|root| dir.starts_with(root)))
        .find(|dir| markers.iter().any(|m| dir.join(m).exists()))
        .unwrap_or(workspace)
        .to_path_buf()
}

pub fn ancestor_chain(project_root: &Path, workspace: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut cur = workspace.to_path_buf();
    loop {
        dirs.push(cur.clone());
        if cur == project_root {
            break;
        }
        match cur.parent() {
            Some(parent) if parent != cur => cur = parent.to_path_buf(),
            _ => break,
        }
    }
    dirs.reverse();
    dirs
}

pub fn relative_display(from_dir: &Path, target: &Path) -> String {
    let from_comps: Vec<Component<'_>> = from_dir.components().collect();
    let target_comps: Vec<Component<'_>> = target.components().collect();
    let mut common = 0usize;
    while common < from_comps.len()
        && common < target_comps.len()
        && from_comps[common] == target_comps[common]
    {
        common += 1;
    }
    if common == 0 {
        return target.to_string_lossy().replace('\\', "/");
    }
    let mut parts: Vec<String> = Vec::new();
    for comp in &from_comps[common..] {
        if matches!(comp, Component::Normal(_)) {
            parts.push("..".to_string());
        }
    }
    for comp in &target_comps[common..] {
        match comp {
            Component::Normal(s) => parts.push(s.to_string_lossy().into_owned()),
            Component::CurDir => {}
            _ => return target.to_string_lossy().replace('\\', "/"),
        }
    }
    if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    }
}

fn format_global_display(dir: &Path, default_suffix: &str, filename: &str) -> String {
    if let Some(home) = dirs::home_dir() {
        let canon_home = canonical_or_abs(&home);
        let canon_dir = canonical_or_abs(dir);
        let default_dir = canon_home.join(default_suffix);
        if canon_dir == default_dir {
            return format!("~/{default_suffix}/{filename}");
        }
    }
    let dir_disp = dir.to_string_lossy().replace('\\', "/");
    format!("{dir_disp}/{filename}")
}

enum ReadCandidate {
    MissingOrEmpty,
    SkipWarn(String),
    Loaded {
        canonical_path: PathBuf,
        content: String,
        digest: String,
        bytes: usize,
    },
}

fn oversized_warning(path: &Path, len: u64, max_source_bytes: usize) -> String {
    format!(
        "跳过超大指令文件 ({}，{len} 字节 > 上限 {max_source_bytes} 字节)",
        path.display()
    )
}

fn path_key(path: &Path) -> PathBuf {
    if cfg!(any(target_os = "macos", windows))
        && let Some(path) = path.to_str()
    {
        return PathBuf::from(path.to_lowercase());
    }
    path.to_owned()
}

fn read_candidate_file(
    path: &Path,
    max_source_bytes: usize,
    seen: &HashSet<PathBuf>,
    boundary: Option<&Path>,
) -> ReadCandidate {
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return ReadCandidate::MissingOrEmpty;
        }
        Err(err) => {
            return ReadCandidate::SkipWarn(format!(
                "读取指令文件元数据失败 ({}): {err}",
                path.display()
            ));
        }
    };
    if !meta.is_file() {
        return ReadCandidate::MissingOrEmpty;
    }
    let len = meta.len();
    if len > max_source_bytes as u64 {
        return ReadCandidate::SkipWarn(oversized_warning(path, len, max_source_bytes));
    }
    let canonical_path = match std::fs::canonicalize(path) {
        Ok(target) => target,
        Err(err) => {
            return ReadCandidate::SkipWarn(format!(
                "解析指令文件路径失败 ({}): {err}",
                path.display()
            ));
        }
    };
    if boundary.is_some_and(|root| !canonical_path.starts_with(root)) {
        return ReadCandidate::SkipWarn(format!("跳过指向项目外的指令文件 ({})", path.display()));
    }
    if seen.contains(&path_key(&canonical_path)) {
        return ReadCandidate::MissingOrEmpty;
    }
    let raw_bytes = match std::fs::read(&canonical_path) {
        Ok(b) => b,
        Err(err) => {
            return ReadCandidate::SkipWarn(format!(
                "读取指令文件失败 ({}): {err}",
                path.display()
            ));
        }
    };
    if raw_bytes.len() > max_source_bytes {
        return ReadCandidate::SkipWarn(oversized_warning(
            path,
            raw_bytes.len() as u64,
            max_source_bytes,
        ));
    }
    let text = match String::from_utf8(raw_bytes) {
        Ok(s) => s,
        Err(_) => {
            return ReadCandidate::SkipWarn(format!("跳过非 UTF-8 指令文件 ({})", path.display()));
        }
    };
    let clean = text.strip_prefix('\u{FEFF}').unwrap_or(&text);
    if clean.trim().is_empty() {
        return ReadCandidate::MissingOrEmpty;
    }
    let digest = trimmed_instruction_digest(clean);
    let bytes = clean.len();
    ReadCandidate::Loaded {
        canonical_path,
        content: clean.to_string(),
        digest,
        bytes,
    }
}

struct DiscoveryState<'a> {
    workspace: &'a Path,
    trusted_root: &'a Path,
    max_source_bytes: usize,
    seen_canonical: HashSet<PathBuf>,
    warnings: Vec<String>,
}

impl DiscoveryState<'_> {
    fn probe_group(
        &mut self,
        dir: &Path,
        scope_kind: &InstructionScopeKind,
        filenames: &[String],
        default_global_suffix: Option<&str>,
        digest_dedup: &mut HashSet<String>,
        out: &mut Vec<DiscoveredFile>,
    ) {
        let boundary =
            (*scope_kind != InstructionScopeKind::UserGlobal).then_some(self.trusted_root);
        for filename in filenames {
            let path = dir.join(filename);
            match read_candidate_file(&path, self.max_source_bytes, &self.seen_canonical, boundary)
            {
                ReadCandidate::MissingOrEmpty => {}
                ReadCandidate::SkipWarn(msg) => self.warnings.push(msg),
                ReadCandidate::Loaded {
                    canonical_path,
                    content,
                    digest,
                    bytes,
                } => {
                    self.seen_canonical.insert(path_key(&canonical_path));
                    if !digest_dedup.insert(digest.clone()) {
                        continue;
                    }
                    let display_path = if let Some(suffix) = default_global_suffix {
                        format_global_display(dir, suffix, filename)
                    } else {
                        let rel_dir = relative_display(self.workspace, dir);
                        if rel_dir == "." {
                            filename.clone()
                        } else {
                            format!("{rel_dir}/{filename}")
                        }
                    };
                    out.push(DiscoveredFile {
                        canonical_path,
                        display_path,
                        scope_kind: scope_kind.clone(),
                        content,
                        digest,
                        bytes,
                    });
                }
            }
        }
    }
}

pub fn discover_instructions(config: &InstructionsConfig) -> DiscoveryResult {
    let effective_ws = canonical_or_abs(&config.workspace);
    let trusted_root = find_root_within(&effective_ws, &config.project_root_markers, None);
    let project_root = match &config.project_root_markers_override {
        Some(markers) => find_root_within(&effective_ws, markers, Some(&trusted_root)),
        None => trusted_root.clone(),
    };
    let base_candidates = sanitize_candidates(&config.candidates);
    let local_candidates = sanitize_candidates(&config.local_candidates);

    let mut state = DiscoveryState {
        workspace: &effective_ws,
        trusted_root: &trusted_root,
        max_source_bytes: config.max_source_bytes,
        seen_canonical: HashSet::new(),
        warnings: Vec::new(),
    };
    let mut global_files = Vec::new();
    let mut project_files = Vec::new();

    if config.include_default_global {
        let mut global_digests = HashSet::new();
        let default_agents = [String::from("AGENTS.md")];
        let global_candidates = sanitize_candidates(&config.global_candidates);
        let mizar_candidates = if global_candidates.is_empty() {
            &default_agents[..]
        } else {
            &global_candidates[..]
        };
        if let Some(mizar_home) = resolve_mizar_home(config.mizar_home.as_deref()) {
            state.probe_group(
                &mizar_home,
                &InstructionScopeKind::UserGlobal,
                mizar_candidates,
                Some(".mizar"),
                &mut global_digests,
                &mut global_files,
            );
        }
        if let Some(agents_home) = resolve_agents_home(config.agents_home.as_deref()) {
            state.probe_group(
                &agents_home,
                &InstructionScopeKind::UserGlobal,
                &default_agents,
                Some(".agents"),
                &mut global_digests,
                &mut global_files,
            );
        }
    }

    for dir in ancestor_chain(&project_root, &effective_ws) {
        let kind = if dir == effective_ws {
            InstructionScopeKind::Workspace
        } else {
            InstructionScopeKind::ProjectAncestor
        };
        for filenames in [&base_candidates, &local_candidates] {
            if !filenames.is_empty() {
                let mut group_digests = HashSet::new();
                state.probe_group(
                    &dir,
                    &kind,
                    filenames,
                    None,
                    &mut group_digests,
                    &mut project_files,
                );
            }
        }
    }

    DiscoveryResult {
        project_root,
        global_files,
        project_files,
        warnings: state.warnings,
    }
}
