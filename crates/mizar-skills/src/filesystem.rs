use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, RwLock};
use std::time::SystemTime;

use cordis::Context;
use mizar_tools::config::{CONFIG_DIR_NAME, resolve_global_config_dir};

use crate::frontmatter::{ParsedSkillFile, parse_skill_markdown};
use crate::registry::{BoxFuture, SkillProvider, SkillProviderSettings, SkillProviderUpdate};
use crate::types::{
    BUNDLED_SKILL_RANK, SkillCandidate, SkillDefinition, SkillLookupOptions,
    SkillProviderObservation, SkillResourceBase, SkillSource, SkillSummary,
};

pub const PROJECT_MIZAR_RANK: u32 = 190;
pub const PROJECT_AGENTS_RANK: u32 = 200;
pub const CUSTOM_RANK: u32 = 300;
pub const USER_MIZAR_RANK: u32 = 490;
pub const USER_AGENTS_RANK: u32 = 500;
const MAX_SKILL_SCAN_DEPTH: usize = 8;

#[derive(Debug, Clone)]
pub struct FilesystemSkillConfig {
    pub provider_name: String,
    pub include_default_roots: bool,
    pub include_user_roots: bool,
    pub mizar_home: Option<PathBuf>,
    pub agents_home: Option<PathBuf>,
    pub custom_skill_dirs: Vec<PathBuf>,
    pub custom_rank: Option<u32>,
    pub custom_source: Option<SkillSource>,
    pub bundled_skill_dir: Option<PathBuf>,
}

impl Default for FilesystemSkillConfig {
    fn default() -> Self {
        Self {
            provider_name: "filesystem".to_string(),
            include_default_roots: true,
            include_user_roots: true,
            mizar_home: None,
            agents_home: None,
            custom_skill_dirs: Vec::new(),
            custom_rank: None,
            custom_source: None,
            bundled_skill_dir: None,
        }
    }
}

#[derive(Debug, Clone)]
struct SkillRoot {
    path: PathBuf,
    source: SkillSource,
    rank: u32,
    excluded: Vec<PathBuf>,
}

impl SkillRoot {
    fn excludes(&self, canonical: &Path) -> bool {
        self.excluded.iter().any(|dir| canonical.starts_with(dir))
    }
}

#[derive(Debug, Clone)]
struct LocalLocator {
    path: PathBuf,
    directory: PathBuf,
    source: SkillSource,
}

pub fn resolve_agents_home(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(dir) = explicit {
        return Some(dir.to_path_buf());
    }
    if let Ok(env) = std::env::var("MIZAR_AGENTS_HOME") {
        let trimmed = env.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    dirs::home_dir().map(|h| h.join(".agents"))
}

pub fn find_project_root(cwd: &Path) -> PathBuf {
    let mut cur = cwd.to_path_buf();
    loop {
        if cur.join(".git").exists() {
            return cur;
        }
        match cur.parent() {
            Some(parent) if parent != cur => cur = parent.to_path_buf(),
            _ => return cwd.to_path_buf(),
        }
    }
}

fn should_skip_entry_name(name: &str) -> bool {
    name.starts_with('.') || name == "node_modules"
}

fn canonical_or_raw(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

pub fn is_potential_skill_path(root: &Path, target: &Path) -> bool {
    let Ok(rel) = target.strip_prefix(root) else {
        return false;
    };
    let comps: Vec<String> = rel
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    if comps.is_empty() {
        return false;
    }
    if comps.iter().any(|c| should_skip_entry_name(c)) {
        return false;
    }
    if comps.len() == 1 {
        comps[0].ends_with(".md") && comps[0] != "SKILL.md"
    } else {
        comps.last().is_some_and(|last| last == "SKILL.md")
    }
}

#[derive(Debug, PartialEq, Eq, Hash, Clone)]
struct FileStamp {
    size: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}
impl FileStamp {
    fn from(meta: &std::fs::Metadata) -> Self {
        Self {
            size: meta.len(),
            modified: meta.modified().ok(),
            #[cfg(unix)]
            identity: {
                use std::os::unix::fs::MetadataExt;
                (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec())
            },
        }
    }
}

type FileCache = HashMap<PathBuf, (FileStamp, Arc<ParsedSkillFile>)>;
struct DiscoveredSkill {
    locator: LocalLocator,
    canonical: PathBuf,
    stamp: FileStamp,
    rank: u32,
}

#[derive(Clone)]
pub struct FilesystemSkillProvider {
    ctx: Context,
    provider_name: String,
    config: Arc<RwLock<FilesystemSkillConfig>>,
    default_cwd: Option<PathBuf>,
    headers: Arc<Mutex<FileCache>>,
}

impl FilesystemSkillProvider {
    pub fn new(ctx: Context, config: FilesystemSkillConfig, default_cwd: Option<PathBuf>) -> Self {
        Self {
            ctx,
            provider_name: config.provider_name.clone(),
            config: Arc::new(RwLock::new(config)),
            default_cwd,
            headers: Arc::default(),
        }
    }

    fn resolve_roots(&self, cwd: Option<&Path>) -> Vec<SkillRoot> {
        let config = self.config.read().unwrap();
        let mut roots = Vec::new();
        let mut seen_paths = HashSet::new();
        let mut push_root = |path: PathBuf, source: SkillSource, rank: u32, skip: &[PathBuf]| {
            let key = canonical_or_raw(&path);
            let root = SkillRoot {
                path,
                source,
                rank,
                excluded: skip.to_vec(),
            };
            if !root.excludes(&key) && seen_paths.insert(key) {
                roots.push(root);
            }
        };

        let mut user_roots = Vec::new();
        if config.include_default_roots {
            if let Some(home) = config.mizar_home.clone().or_else(resolve_global_config_dir) {
                user_roots.push((home.join("skills"), SkillSource::UserMizar, USER_MIZAR_RANK));
            }
            if let Some(home) = resolve_agents_home(config.agents_home.as_deref()) {
                user_roots.push((
                    home.join("skills"),
                    SkillSource::UserAgents,
                    USER_AGENTS_RANK,
                ));
            }

            if let Some(dir) = cwd.or(self.default_cwd.as_deref()) {
                let abs_cwd = canonical_or_raw(dir);
                let project_root = find_project_root(&abs_cwd);
                // A workspace can be the home directory or link to either user root.
                // Keep these paths out of the project tier even in isolated mode.
                let user_keys: Vec<_> = user_roots
                    .iter()
                    .map(|(path, _, _)| canonical_or_raw(path))
                    .collect();
                for (name, source, rank) in [
                    (
                        CONFIG_DIR_NAME,
                        SkillSource::ProjectMizar,
                        PROJECT_MIZAR_RANK,
                    ),
                    (".agents", SkillSource::ProjectAgents, PROJECT_AGENTS_RANK),
                ] {
                    if abs_cwd != project_root {
                        push_root(
                            abs_cwd.join(name).join("skills"),
                            source.clone(),
                            rank,
                            &user_keys,
                        );
                    }
                    push_root(
                        project_root.join(name).join("skills"),
                        source,
                        rank,
                        &user_keys,
                    );
                }
            }
        }

        let custom_source = config.custom_source.clone().unwrap_or(SkillSource::Custom);
        let custom_rank = config.custom_rank.unwrap_or(CUSTOM_RANK);
        for dir in &config.custom_skill_dirs {
            push_root(dir.clone(), custom_source.clone(), custom_rank, &[]);
        }

        if config.include_user_roots {
            for (path, source, rank) in user_roots {
                push_root(path, source, rank, &[]);
            }
        }

        let bundled = config.bundled_skill_dir.clone().or_else(|| {
            config
                .include_default_roots
                .then(|| std::env::var("MIZAR_BUNDLED_SKILL_DIR").ok())
                .flatten()
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from)
        });
        if let Some(bundled_dir) = bundled {
            push_root(bundled_dir, SkillSource::Bundled, BUNDLED_SKILL_RANK, &[]);
        }

        roots
    }

    fn build_summary(
        &self,
        canonical: PathBuf,
        parsed: &ParsedSkillFile,
        locator: &LocalLocator,
    ) -> SkillSummary {
        SkillSummary {
            path: Some(canonical),
            name: parsed.name.clone(),
            description: parsed.description.clone(),
            when_to_use: parsed.when_to_use.clone(),
            invocation: parsed.invocation,
            source: locator.source.clone(),
            provider: self.provider_name.clone(),
            resource_base: Some(SkillResourceBase::Directory {
                path: locator.directory.clone(),
            }),
        }
    }

    pub fn matches_mutation_path(&self, target: &Path, cwd: Option<&Path>) -> bool {
        let abs_target = canonical_or_raw(target);
        if self.headers.lock().unwrap().contains_key(&abs_target) {
            return true;
        }
        self.resolve_roots(cwd).into_iter().any(|root| {
            !root.excludes(&abs_target)
                && is_potential_skill_path(&canonical_or_raw(&root.path), &abs_target)
        })
    }
}

fn scan_root_skill_files(
    root: &SkillRoot,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Vec<(PathBuf, PathBuf)>, String> {
    let root_path = &root.path;
    if !root_path.exists() {
        return Ok(Vec::new());
    }

    let mut visited_dirs = HashSet::new();
    let mut stack = vec![(root_path.to_path_buf(), true, 0usize)];
    let mut discovered = Vec::new();

    while let Some((dir, is_root, depth)) = stack.pop() {
        if cancel.is_cancelled() {
            return Err("skill discovery cancelled".into());
        }
        let canonical_dir = canonical_or_raw(&dir);
        if root.excludes(&canonical_dir) || !visited_dirs.insert(canonical_dir) {
            continue;
        }

        let rd = match std::fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(err) if is_root => return Err(format!("read_dir {}: {err}", dir.display())),
            Err(_) => continue,
        };

        let mut entries: Vec<(String, PathBuf)> = rd
            .flatten()
            .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
            .collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));

        let mut next_subdirs = Vec::new();
        for (name, entry_path) in entries {
            if cancel.is_cancelled() {
                return Err("skill discovery cancelled".into());
            }
            if should_skip_entry_name(&name) {
                continue;
            }
            let Ok(meta) = std::fs::metadata(&entry_path) else {
                continue;
            };
            if meta.is_dir() {
                let skill_md = entry_path.join("SKILL.md");
                if std::fs::metadata(&skill_md).is_ok_and(|m| m.is_file()) {
                    discovered.push((skill_md, entry_path));
                } else if depth < MAX_SKILL_SCAN_DEPTH {
                    next_subdirs.push((entry_path, false, depth + 1));
                }
            } else if is_root && meta.is_file() && name.ends_with(".md") && name != "SKILL.md" {
                discovered.push((entry_path, root_path.to_path_buf()));
            }
        }

        for item in next_subdirs.into_iter().rev() {
            stack.push(item);
        }
    }

    discovered.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(discovered)
}

impl FilesystemSkillProvider {
    fn scan(
        &self,
        options: &SkillLookupOptions,
    ) -> Result<(u64, Vec<DiscoveredSkill>, bool), String> {
        let mut hasher = DefaultHasher::new();
        let mut files = Vec::new();
        let mut complete = true;
        for root in self.resolve_roots(options.cwd.as_deref()) {
            if options.cancel.is_cancelled() {
                return Err("skill discovery cancelled".into());
            }
            root.path.hash(&mut hasher);
            std::fs::metadata(&root.path)
                .ok()
                .map(|m| FileStamp::from(&m))
                .hash(&mut hasher);
            let found = match scan_root_skill_files(&root, &options.cancel) {
                Ok(items) => items,
                Err(err) => {
                    self.ctx.logger_named("skills").warn(format!(
                        "skill root `{}` skipped: {err}",
                        root.path.display()
                    ));
                    complete = false;
                    continue;
                }
            };
            for (path, directory) in found {
                let Ok(canonical) = std::fs::canonicalize(&path) else {
                    continue;
                };
                // A leaf SKILL.md can itself be a symlink into a user directory.
                if root.excludes(&canonical) {
                    continue;
                }
                let Ok(meta) = std::fs::metadata(&canonical) else {
                    continue;
                };
                let stamp = FileStamp::from(&meta);
                path.hash(&mut hasher);
                canonical.hash(&mut hasher);
                stamp.hash(&mut hasher);
                files.push(DiscoveredSkill {
                    locator: LocalLocator {
                        path,
                        directory,
                        source: root.source.clone(),
                    },
                    canonical,
                    stamp,
                    rank: root.rank,
                });
            }
        }
        Ok((hasher.finish(), files, complete))
    }

    fn header(&self, file: &DiscoveredSkill) -> Result<(Arc<ParsedSkillFile>, bool), String> {
        if let Some((stamp, parsed)) = self.headers.lock().unwrap().get(&file.canonical)
            && *stamp == file.stamp
            && stamp.modified.is_some()
        {
            return Ok((parsed.clone(), true));
        }
        let mut reader =
            BufReader::new(std::fs::File::open(&file.canonical).map_err(|e| e.to_string())?);
        let mut header = String::new();
        loop {
            let start = header.len();
            let n = reader.read_line(&mut header).map_err(|e| e.to_string())?;
            let line = header[start..].trim_end_matches(['\r', '\n']);
            if n == 0 || (start == 0 && line.strip_prefix('\u{feff}').unwrap_or(line) != "---") {
                return Err("missing YAML frontmatter (`--- ... ---`)".into());
            }
            if start > 0 && line == "---" {
                break;
            }
        }
        mizar_tools::truncate::visit_utf8(&mut reader, |_| {}).map_err(|e| e.to_string())?;
        let parsed = Arc::new(parse_skill_markdown(&header)?);
        let stable = reader
            .get_ref()
            .metadata()
            .is_ok_and(|m| FileStamp::from(&m) == file.stamp);
        if stable && file.stamp.modified.is_some() {
            let mut cache = self.headers.lock().unwrap();
            if cache.len() >= 4096 {
                cache.clear();
            }
            cache.insert(file.canonical.clone(), (file.stamp.clone(), parsed.clone()));
        }
        Ok((parsed, stable))
    }

    fn observe_files(
        &self,
        options: &SkillLookupOptions,
        previous: Option<Option<u64>>,
    ) -> Result<SkillProviderUpdate, String> {
        let (fp, files, mut complete) = self.scan(options)?;
        if complete && previous == Some(Some(fp)) {
            return Ok(SkillProviderUpdate::Unchanged);
        }
        let mut candidates = Vec::new();
        for file in files {
            if options.cancel.is_cancelled() {
                return Err("skill discovery cancelled".into());
            }
            match self.header(&file) {
                Ok((parsed, stable)) => {
                    complete &= stable;
                    candidates.push(SkillCandidate {
                        summary: self.build_summary(file.canonical, &parsed, &file.locator),
                        rank: file.rank,
                        locator: Arc::new(file.locator),
                        metadata: parsed.metadata.clone(),
                    });
                }
                Err(reason) => self.ctx.logger_named("skills").warn(format!(
                    "skill file {} ignored: {reason}",
                    file.locator.path.display()
                )),
            }
        }
        Ok(SkillProviderUpdate::Listed {
            fingerprint: Some(fp),
            observation: SkillProviderObservation {
                candidates,
                complete,
            },
        })
    }
}

async fn read_and_parse_skill(
    path: &Path,
) -> Result<Option<(PathBuf, crate::frontmatter::ParsedSkillFile)>, String> {
    let canonical = match tokio::fs::canonicalize(path).await {
        Ok(p) => p,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let raw = match tokio::fs::read_to_string(&canonical).await {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", canonical.display(),)),
    };
    let parsed = parse_skill_markdown(&raw)?;
    Ok(Some((canonical, parsed)))
}

async fn run_cancellable<T, F>(
    cancel: &tokio_util::sync::CancellationToken,
    fut: F,
) -> Result<T, String>
where
    F: Future<Output = Result<T, String>>,
{
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err("skill operation cancelled".to_string()),
        res = fut => res,
    }
}

impl SkillProvider for FilesystemSkillProvider {
    fn name(&self) -> &str {
        &self.provider_name
    }

    fn apply_settings(&self, settings: &SkillProviderSettings) -> bool {
        let mut config = self.config.write().unwrap();
        let changed = config.custom_skill_dirs != settings.custom_skill_dirs
            || config.bundled_skill_dir != settings.bundled_skill_dir;
        if changed {
            config
                .custom_skill_dirs
                .clone_from(&settings.custom_skill_dirs);
            config
                .bundled_skill_dir
                .clone_from(&settings.bundled_skill_dir);
            self.headers.lock().unwrap().clear();
        }
        changed
    }

    fn fingerprint(
        &self,
        options: &SkillLookupOptions,
    ) -> Pin<Box<dyn Future<Output = Option<u64>> + Send + '_>> {
        let provider = self.clone();
        let options = options.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || provider.scan(&options).ok().map(|(fp, _, _)| fp))
                .await
                .ok()
                .flatten()
        })
    }

    fn observe(
        &self,
        options: SkillLookupOptions,
        previous: Option<Option<u64>>,
    ) -> BoxFuture<'_, Result<SkillProviderUpdate, String>> {
        let provider = self.clone();
        Box::pin(async move {
            let cancel = options.cancel.clone();
            run_cancellable(&cancel, async move {
                tokio::task::spawn_blocking(move || provider.observe_files(&options, previous))
                    .await
                    .map_err(|e| e.to_string())?
            })
            .await
        })
    }

    fn list(
        &self,
        options: SkillLookupOptions,
    ) -> BoxFuture<'_, Result<SkillProviderObservation, String>> {
        Box::pin(async move {
            match self.observe(options, None).await? {
                SkillProviderUpdate::Listed { observation, .. } => Ok(observation),
                SkillProviderUpdate::Unchanged => unreachable!(),
            }
        })
    }

    fn get(
        &self,
        candidate: SkillCandidate,
        options: SkillLookupOptions,
    ) -> BoxFuture<'_, Result<Option<SkillDefinition>, String>> {
        Box::pin(async move {
            let Some(locator) = candidate.locator.downcast_ref::<LocalLocator>() else {
                return Err("invalid skill locator".to_string());
            };
            let fut = read_and_parse_skill(&locator.path);
            let parsed_opt = run_cancellable(&options.cancel, fut).await?;
            let Some((canonical, parsed)) = parsed_opt else {
                return Ok(None);
            };
            Ok(Some(SkillDefinition {
                summary: self.build_summary(canonical, &parsed, locator),
                content: parsed.body,
                metadata: parsed.metadata,
            }))
        })
    }
}
