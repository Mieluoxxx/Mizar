use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use cordis::Context;

use crate::frontmatter::{ParsedSkillFile, parse_skill_markdown};
use crate::registry::{BoxFuture, SkillProvider, SkillProviderUpdate};
use crate::types::{
    BUNDLED_SKILL_RANK, SkillCandidate, SkillDefinition, SkillLookupOptions,
    SkillProviderObservation, SkillResourceBase, SkillSource, SkillSummary,
};

pub const PROJECT_AGENTS_RANK: u32 = 200;
pub const CUSTOM_RANK: u32 = 300;
pub const USER_AGENTS_RANK: u32 = 500;
const MAX_SKILL_SCAN_DEPTH: usize = 8;

#[derive(Debug, Clone)]
pub struct FilesystemSkillConfig {
    pub provider_name: String,
    pub include_default_roots: bool,
    pub include_user_roots: bool,
    pub agents_home: Option<PathBuf>,
    pub custom_skill_dirs: Vec<PathBuf>,
    pub bundled_skill_dir: Option<PathBuf>,
}

impl Default for FilesystemSkillConfig {
    fn default() -> Self {
        Self {
            provider_name: "filesystem".to_string(),
            include_default_roots: true,
            include_user_roots: true,
            agents_home: None,
            custom_skill_dirs: Vec::new(),
            bundled_skill_dir: None,
        }
    }
}

#[derive(Debug, Clone)]
struct SkillRoot {
    path: PathBuf,
    source: SkillSource,
    rank: u32,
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

/// 向上查找最近的 `.git` 祖先目录作为项目根；找不到时回退到 `cwd` 本身。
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

/// 判断目标路径是否可能命中任一潜在技能路径（根下 `<name>.md` 或任意非隐藏子目录 `<dir>/.../SKILL.md`）。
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
    config: FilesystemSkillConfig,
    default_cwd: Option<PathBuf>,
    headers: Arc<Mutex<FileCache>>,
}

impl FilesystemSkillProvider {
    pub fn new(ctx: Context, config: FilesystemSkillConfig, default_cwd: Option<PathBuf>) -> Self {
        Self {
            ctx,
            config,
            default_cwd,
            headers: Arc::default(),
        }
    }

    fn resolve_roots(&self, cwd: Option<&Path>) -> Vec<SkillRoot> {
        let mut roots = Vec::new();
        let mut seen_paths = HashSet::new();

        let excluded_user_key = self
            .config
            .include_default_roots
            .then(|| {
                resolve_agents_home(self.config.agents_home.as_deref()).map(|h| h.join("skills"))
            })
            .flatten()
            .map(|p| std::fs::canonicalize(&p).unwrap_or(p));
        let user_agents_dir = (self.config.include_default_roots && self.config.include_user_roots)
            .then(|| {
                resolve_agents_home(self.config.agents_home.as_deref()).map(|h| h.join("skills"))
            })
            .flatten();
        let user_agents_key = excluded_user_key;

        let effective_cwd = cwd.or(self.default_cwd.as_deref());
        if self.config.include_default_roots
            && let Some(dir) = effective_cwd
        {
            let abs_cwd = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
            let project_root = find_project_root(&abs_cwd);
            let mut candidates = Vec::new();
            if abs_cwd != project_root {
                candidates.push(abs_cwd.join(".agents").join("skills"));
            }
            candidates.push(project_root.join(".agents").join("skills"));
            for path in candidates {
                let key = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                if user_agents_key.as_ref() == Some(&key) {
                    continue;
                }
                if seen_paths.insert(key) {
                    roots.push(SkillRoot {
                        path,
                        source: SkillSource::ProjectAgents,
                        rank: PROJECT_AGENTS_RANK,
                    });
                }
            }
        }

        for dir in &self.config.custom_skill_dirs {
            let key = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.clone());
            if seen_paths.insert(key) {
                roots.push(SkillRoot {
                    path: dir.clone(),
                    source: SkillSource::Custom,
                    rank: CUSTOM_RANK,
                });
            }
        }

        if let Some(path) = user_agents_dir {
            let key = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if seen_paths.insert(key) {
                roots.push(SkillRoot {
                    path,
                    source: SkillSource::UserAgents,
                    rank: USER_AGENTS_RANK,
                });
            }
        }

        let bundled = self.config.bundled_skill_dir.clone().or_else(|| {
            self.config
                .include_default_roots
                .then(|| std::env::var("MIZAR_BUNDLED_SKILL_DIR").ok())
                .flatten()
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from)
        });
        if let Some(bundled_dir) = bundled {
            let key = std::fs::canonicalize(&bundled_dir).unwrap_or_else(|_| bundled_dir.clone());
            if seen_paths.insert(key) {
                roots.push(SkillRoot {
                    path: bundled_dir,
                    source: SkillSource::Bundled,
                    rank: BUNDLED_SKILL_RANK,
                });
            }
        }

        roots
    }

    pub fn matches_mutation_path(&self, target: &Path, cwd: Option<&Path>) -> bool {
        let abs_target = std::fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
        self.resolve_roots(cwd).into_iter().any(|root| {
            let root_abs = std::fs::canonicalize(&root.path).unwrap_or(root.path);
            is_potential_skill_path(&root_abs, &abs_target)
        })
    }
}

/// 扫描单个技能根目录，返回排序后的 `(skill_md_path, resource_base_dir)` 列表。
/// 若某子目录直接包含 `SKILL.md`，加载后停止继续下钻；否则递归扫描下级目录以兼容技能包结构。
fn scan_root_skill_files(
    root_path: &Path,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Vec<(PathBuf, PathBuf)>, String> {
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
        let canonical_dir = std::fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
        if !visited_dirs.insert(canonical_dir) {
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

        // LIFO 栈逆序压入以保持字典序遍历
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
            let found = match scan_root_skill_files(&root.path, &options.cancel) {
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
        // Invalid UTF-8 anywhere in a skill has always disqualified the file from discovery.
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
                        summary: SkillSummary {
                            path: Some(file.canonical),
                            name: parsed.name.clone(),
                            description: parsed.description.clone(),
                            when_to_use: parsed.when_to_use.clone(),
                            invocation: parsed.invocation,
                            source: file.locator.source.clone(),
                            provider: self.config.provider_name.clone(),
                            resource_base: Some(SkillResourceBase::Directory {
                                path: file.locator.directory.clone(),
                            }),
                        },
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
        &self.config.provider_name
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
                summary: SkillSummary {
                    path: Some(canonical),
                    name: parsed.name,
                    description: parsed.description,
                    when_to_use: parsed.when_to_use,
                    invocation: parsed.invocation,
                    source: locator.source.clone(),
                    provider: self.config.provider_name.clone(),
                    resource_base: Some(SkillResourceBase::Directory {
                        path: locator.directory.clone(),
                    }),
                },
                content: parsed.body,
                metadata: parsed.metadata,
            }))
        })
    }
}
