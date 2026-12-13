//! 工作区文件与目录索引缓存（遵守 `.gitignore` 的后台非阻塞刷新与路径直列模式）。
//!
//! 迁移自 `mizar-tui-ui/src/overlay.rs`，供 TUI `@` 补全与 Merak 共用。

use std::cmp::Reverse;
use std::fs::DirEntry;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ignore::WalkBuilder;

pub use crate::mentions::{MentionCandidate, MentionCandidateKind, fuzzy_subsequence_score};
use crate::mentions::{is_path_like_query, normalized_score};

const WORKSPACE_INDEX_TTL: Duration = Duration::from_secs(5);
const WORKSPACE_INDEX_MAX_ENTRIES: usize = 8_192;
const DIRECTORY_TTL: Duration = Duration::from_secs(1);
const MENTION_RESULT_LIMIT: usize = 25;

#[derive(Debug)]
struct IndexedCandidate {
    candidate: MentionCandidate,
    path_lower: String,
    basename_start: usize,
    other_name_lower: Option<String>,
    depth: i32,
}

impl IndexedCandidate {
    fn new(candidate: MentionCandidate) -> Self {
        let path = candidate.path.trim_end_matches('/');
        let basename_start = path.rfind('/').map_or(0, |i| i + 1);
        // A literal backslash in a Unix filename is normalized only in the display path.
        let other_name_lower =
            (path[basename_start..] != candidate.name).then(|| candidate.name.to_ascii_lowercase());
        Self {
            path_lower: candidate.path.to_ascii_lowercase(),
            depth: path.matches('/').count() as i32,
            basename_start,
            other_name_lower,
            candidate,
        }
    }

    fn score(&self, query: &str) -> Option<i32> {
        let name = self.other_name_lower.as_deref().unwrap_or_else(|| {
            &self.path_lower[self.basename_start..self.basename_start + self.candidate.name.len()]
        });
        normalized_score(
            query,
            &self.path_lower,
            name,
            self.candidate.kind,
            self.depth,
        )
    }
}

/// 将字符串中出现的 ASCII 字符映射为 64 位存在性位掩码（非 ASCII 字符忽略），
/// 用作子序列匹配的必要条件预过滤，只允许假阳性、绝不漏匹配。
fn ascii_char_mask(text: &str) -> u64 {
    let mut mask = 0u64;
    for b in text.bytes() {
        if b >= 128 {
            continue;
        }
        let bit = match b.to_ascii_lowercase() {
            c @ b'a'..=b'z' => u32::from(c - b'a'),
            c @ b'0'..=b'9' => 26 + u32::from(c - b'0'),
            b'/' => 36,
            b'.' => 37,
            b'_' => 38,
            b'-' => 39,
            b' ' => 40,
            other => 41 + (u32::from(other) % 23),
        };
        mask |= 1u64 << bit;
    }
    mask
}

#[derive(Clone, Debug, Default)]
struct WorkspaceIndex {
    entries: Arc<[IndexedCandidate]>,
    masks: Arc<[u64]>,
    empty_query: Arc<[usize]>,
}

impl WorkspaceIndex {
    fn new(entries: Vec<MentionCandidate>) -> Self {
        let entries: Arc<[IndexedCandidate]> =
            entries.into_iter().map(IndexedCandidate::new).collect();
        let masks: Arc<[u64]> = entries
            .iter()
            .map(|entry| ascii_char_mask(&entry.path_lower))
            .collect();
        let empty_query = Self::rank(&entries, &masks, "").into();
        Self {
            entries,
            masks,
            empty_query,
        }
    }

    fn rank(entries: &[IndexedCandidate], masks: &[u64], query: &str) -> Vec<usize> {
        let query_mask = ascii_char_mask(query);
        top_indices(
            entries
                .iter()
                .zip(masks)
                .enumerate()
                .filter_map(|(i, (entry, &mask))| {
                    if mask & query_mask != query_mask {
                        return None;
                    }
                    Some((
                        i,
                        entry.score(query)?,
                        entry.candidate.kind,
                        entry.candidate.path.as_str(),
                    ))
                }),
            MENTION_RESULT_LIMIT,
        )
    }
}

#[derive(Debug, Default)]
struct CachedWorkspaceState {
    workspace: Option<PathBuf>,
    index: WorkspaceIndex,
    refreshed_at: Option<Instant>,
    scanning: bool,
    epoch: u64,
    generation: u64,
}

/// 工作区文件与目录索引缓存（遵守 `.gitignore`，在后台发布浅层与完整快照）。
#[derive(Debug, Clone, Default)]
pub struct WorkspaceFileCache {
    shared: Arc<Mutex<CachedWorkspaceState>>,
    last_seen_gen: u64,
}

impl WorkspaceFileCache {
    fn snapshot(&mut self, workspace: &Path, need_index: bool) -> WorkspaceIndex {
        let mut state = self.shared.lock().unwrap();
        let mut previous = None;
        if state.workspace.as_deref() != Some(workspace) {
            state.workspace = Some(workspace.to_path_buf());
            previous = Some(std::mem::take(&mut state.index));
            state.refreshed_at = None;
            state.scanning = false;
            state.epoch = state.epoch.wrapping_add(1);
            state.generation = state.generation.wrapping_add(1);
        }
        let stale = state
            .refreshed_at
            .is_none_or(|t| t.elapsed() > WORKSPACE_INDEX_TTL);
        let scan = (need_index && !state.scanning && stale)
            .then_some((state.epoch, state.refreshed_at.is_none()));
        state.scanning |= scan.is_some();
        self.last_seen_gen = state.generation;
        let index = state.index.clone();
        drop(state);
        if let Some((epoch, cold)) = scan {
            let shared = Arc::clone(&self.shared);
            let workspace = workspace.to_path_buf();
            std::thread::spawn(move || {
                drop(previous);
                let publish = |entries, complete| {
                    let index = WorkspaceIndex::new(entries);
                    let mut state = shared.lock().unwrap();
                    if state.epoch != epoch || state.workspace.as_deref() != Some(&workspace) {
                        return false;
                    }
                    let previous = std::mem::replace(&mut state.index, index);
                    state.generation = state.generation.wrapping_add(1);
                    if complete {
                        state.scanning = false;
                        state.refreshed_at = Some(Instant::now());
                    }
                    drop(state);
                    drop(previous);
                    true
                };
                if cold && !publish(list_shallow_workspace_entries(&workspace), false) {
                    return;
                }
                publish(scan_workspace_entries(&workspace), true);
            });
        }
        index
    }

    /// 检查后台索引是否刚更新了新代次，供展开的 `@` 浮层无感刷新候选列表。
    pub fn consume_generation_update(&mut self) -> bool {
        let generation = self.shared.lock().unwrap().generation;
        let changed = self.last_seen_gen != generation;
        self.last_seen_gen = generation;
        changed
    }

    pub fn files(&mut self, workspace: &Path) -> Vec<String> {
        self.snapshot(workspace, true)
            .entries
            .iter()
            .map(|e| &e.candidate)
            .filter(|c| c.kind == MentionCandidateKind::File)
            .map(|c| c.path.clone())
            .collect()
    }

    pub fn match_query(&mut self, workspace: &Path, query: &str) -> Vec<MentionCandidate> {
        let path_like = is_path_like_query(query);
        let index = self.snapshot(workspace, !path_like);
        if path_like {
            return list_path_candidates(workspace, query, MENTION_RESULT_LIMIT);
        }
        let query = query.trim().to_ascii_lowercase();
        let ranked;
        let indices = if query.is_empty() {
            &index.empty_query[..]
        } else {
            ranked = WorkspaceIndex::rank(&index.entries, &index.masks, &query);
            &ranked
        };
        indices
            .iter()
            .map(|&i| index.entries[i].candidate.clone())
            .collect()
    }
}

fn scan_workspace_entries(workspace: &Path) -> Vec<MentionCandidate> {
    let mut found = Vec::new();
    let walker = WalkBuilder::new(workspace)
        .hidden(false)
        .max_depth(Some(8))
        .filter_entry(|e| {
            e.depth() == 0 || e.file_name() != ".git" || !e.file_type().is_some_and(|t| t.is_dir())
        })
        .build();
    for entry in walker.flatten() {
        if found.len() >= WORKSPACE_INDEX_MAX_ENTRIES {
            break;
        }
        let Ok(rel) = entry.path().strip_prefix(workspace) else {
            continue;
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if rel_str.is_empty() {
            continue;
        }
        let Some(ft) = entry.file_type() else {
            continue;
        };
        let (kind, path) = if ft.is_dir() {
            (
                MentionCandidateKind::Directory,
                format!("{}/", rel_str.trim_end_matches('/')),
            )
        } else if ft.is_file() {
            (MentionCandidateKind::File, rel_str)
        } else {
            continue;
        };
        found.push(MentionCandidate {
            path,
            name: entry.file_name().to_string_lossy().into_owned(),
            kind,
        });
    }
    found.sort_by(|a, b| a.path.cmp(&b.path));
    found
}

fn entry_kind(entry: &DirEntry) -> MentionCandidateKind {
    let is_dir = entry
        .file_type()
        .is_ok_and(|t| t.is_dir() || (t.is_symlink() && entry.path().is_dir()));
    if is_dir {
        MentionCandidateKind::Directory
    } else {
        MentionCandidateKind::File
    }
}

fn is_ignored_name(name: &str) -> bool {
    matches!(name, ".git" | ".DS_Store")
}

fn list_shallow_workspace_entries(workspace: &Path) -> Vec<MentionCandidate> {
    let Ok(rd) = std::fs::read_dir(workspace) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_ignored_name(&name) {
            continue;
        }
        let kind = entry_kind(&entry);
        let path = if kind == MentionCandidateKind::Directory {
            format!("{name}/")
        } else {
            name.clone()
        };
        out.push(MentionCandidate { path, name, kind });
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

pub fn expand_home_dir_prefix(raw: &str) -> PathBuf {
    if raw == "~" {
        return dirs::home_dir().unwrap_or_else(|| PathBuf::from("~"));
    }
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

struct DirectoryEntry {
    name: String,
    name_lower: String,
    kind: MentionCandidateKind,
}

struct CachedDirectory {
    path: PathBuf,
    refreshed: Instant,
    entries: Arc<[DirectoryEntry]>,
}

fn directory_entries(path: PathBuf) -> Arc<[DirectoryEntry]> {
    static CACHE: Mutex<Vec<CachedDirectory>> = Mutex::new(Vec::new());
    let path = std::path::absolute(&path).unwrap_or(path);
    if let Some(hit) = CACHE
        .lock()
        .unwrap()
        .iter()
        .find(|d| d.path == path && d.refreshed.elapsed() < DIRECTORY_TTL)
    {
        return Arc::clone(&hit.entries);
    }
    let Ok(dir) = std::fs::read_dir(&path) else {
        return Arc::default();
    };
    let entries = dir
        .flatten()
        .map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            DirectoryEntry {
                name_lower: name.to_ascii_lowercase(),
                name,
                kind: entry_kind(&e),
            }
        })
        .collect::<Arc<[_]>>();
    let mut cache = CACHE.lock().unwrap();
    cache.retain(|d| d.path != path && d.refreshed.elapsed() < DIRECTORY_TTL);
    if cache.len() == 8 {
        cache.remove(0);
    }
    cache.push(CachedDirectory {
        path,
        refreshed: Instant::now(),
        entries: Arc::clone(&entries),
    });
    entries
}

pub fn list_path_candidates(workspace: &Path, query: &str, limit: usize) -> Vec<MentionCandidate> {
    let bare_dir = matches!(query, "." | ".." | "~");
    let split = query.rfind(['/', '\\']).map_or(0, |p| p + 1);
    let display_dir = if bare_dir {
        format!("{query}/")
    } else {
        query[..split].to_owned()
    };
    let sep = if display_dir.ends_with('\\') {
        '\\'
    } else {
        '/'
    };
    let name_query = if bare_dir { "" } else { &query[split..] };
    let expanded = expand_home_dir_prefix(&display_dir.replace('\\', "/"));
    let entries = directory_entries(workspace.join(expanded));
    let show_hidden = name_query.starts_with('.');
    let query_lower = name_query.trim().to_ascii_lowercase();
    let mut path_lower = display_dir.to_ascii_lowercase();
    let depth = display_dir.matches('/').count() as i32;
    let ranked = top_indices(
        entries.iter().enumerate().filter_map(|(i, e)| {
            if !show_hidden && is_ignored_name(&e.name) {
                return None;
            }
            path_lower.truncate(display_dir.len());
            path_lower.push_str(&e.name_lower);
            if e.kind == MentionCandidateKind::Directory {
                path_lower.push(sep);
            }
            let score = normalized_score(&query_lower, &path_lower, &e.name_lower, e.kind, depth)?;
            // Within one kind the display prefix and trailing separator are identical.
            Some((i, score, e.kind, e.name.as_str()))
        }),
        limit,
    );
    ranked
        .into_iter()
        .map(|i| {
            let e = &entries[i];
            let mut path = format!("{display_dir}{}", e.name);
            if e.kind == MentionCandidateKind::Directory {
                path.push(sep);
            }
            MentionCandidate {
                path,
                name: e.name.clone(),
                kind: e.kind,
            }
        })
        .collect()
}

fn top_indices<'a>(
    matches: impl Iterator<Item = (usize, i32, MentionCandidateKind, &'a str)>,
    limit: usize,
) -> Vec<usize> {
    if limit == 0 {
        return Vec::new();
    }
    let mut ranked: Vec<_> = matches
        .map(|(i, score, kind, path)| {
            (
                Reverse(score),
                Reverse(kind == MentionCandidateKind::Directory),
                path.len(),
                path,
                i,
            )
        })
        .collect();
    if ranked.len() > limit {
        ranked.select_nth_unstable_by(limit, Ord::cmp);
        ranked.truncate(limit);
    }
    ranked.sort_unstable();
    ranked.into_iter().map(|(_, _, _, _, i)| i).collect()
}

pub fn rank_mention_candidates(
    entries: &[MentionCandidate],
    query: &str,
    limit: usize,
) -> Vec<MentionCandidate> {
    let query = query.trim().to_ascii_lowercase();
    top_indices(
        entries.iter().enumerate().filter_map(|(i, c)| {
            let score = normalized_score(
                &query,
                &c.path.to_ascii_lowercase(),
                &c.name.to_ascii_lowercase(),
                c.kind,
                c.path.trim_end_matches('/').matches('/').count() as i32,
            )?;
            Some((i, score, c.kind, c.path.as_str()))
        }),
        limit,
    )
    .into_iter()
    .map(|i| entries[i].clone())
    .collect()
}
