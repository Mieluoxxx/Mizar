use std::collections::HashMap;
use std::fs::{self, File, Metadata};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use mizar_session::{PersistenceResult, SessionHeader, SessionListQuery};
use serde::{Deserialize, Serialize};

use crate::format::{
    FileSummary, canonicalize_cwd, encode_cwd_bucket, scan_session_file, session_file_id,
    validate_session_id,
};

const SIDECAR: &str = ".mizar-index.json";

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FileStamp {
    // Older sidecars and history offsets skipped v1 compaction checkpoints.
    decoder_version: u8,
    pub file_size: u64,
    mtime_secs: i64,
    mtime_nanos: u32,
}

impl FileStamp {
    pub fn from_metadata(meta: &Metadata) -> io::Result<Self> {
        #[cfg(unix)]
        let (mtime_secs, mtime_nanos) = {
            use std::os::unix::fs::MetadataExt;
            (meta.mtime(), meta.mtime_nsec() as u32)
        };
        #[cfg(not(unix))]
        let (mtime_secs, mtime_nanos) = {
            let mtime = chrono::DateTime::<chrono::Utc>::from(meta.modified()?);
            (mtime.timestamp(), mtime.timestamp_subsec_nanos())
        };
        Ok(Self {
            decoder_version: 2,
            file_size: meta.len(),
            mtime_secs,
            mtime_nanos,
        })
    }

    pub fn at(path: &Path) -> Option<Self> {
        Self::from_metadata(&fs::metadata(path).ok()?).ok()
    }
}

#[derive(Serialize, Deserialize)]
struct IndexedFile {
    stamp: FileStamp,
    summary: FileSummary,
    #[serde(skip)]
    visited: bool,
}

#[derive(Default)]
struct Bucket {
    files: HashMap<String, IndexedFile>,
    sidecar_stamp: Option<FileStamp>,
    dirty: bool,
}

impl Bucket {
    fn read_sidecar(path: &Path) -> HashMap<String, IndexedFile> {
        let mut files: HashMap<String, IndexedFile> = fs::read(path)
            .ok()
            .and_then(|data| serde_json::from_slice(&data).ok())
            .unwrap_or_default();
        // Earlier sidecars omitted turn outcomes. Rebuild only the affected child summaries.
        files.retain(|_, file| {
            !file.summary.header.is_subagent() || file.summary.last_turn_seq != 0
        });
        files
    }

    fn refresh_sidecar(&mut self, dir: &Path) {
        let path = dir.join(SIDECAR);
        let stamp = FileStamp::at(&path);
        if stamp != self.sidecar_stamp && !self.dirty {
            self.files = Self::read_sidecar(&path);
            self.sidecar_stamp = stamp;
            self.dirty = false;
        }
    }

    fn save(&mut self, dir: &Path) {
        if !self.dirty {
            return;
        }
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let tmp = dir.join(format!(
            ".mizar-index.{}.{}.tmp",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let path = dir.join(SIDECAR);
        let mut write = || -> io::Result<()> {
            let lock = File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(dir.join(".mizar-index.lock"))?;
            lock.lock()?;
            if FileStamp::at(&path) != self.sidecar_stamp {
                for (name, file) in Self::read_sidecar(&path) {
                    if self
                        .files
                        .get(&name)
                        .is_some_and(|local| local.stamp == file.stamp)
                    {
                        continue;
                    }
                    let relative = Path::new(&name);
                    if relative.file_name() == Some(relative.as_os_str())
                        && relative.extension().is_some_and(|ext| ext == "jsonl")
                        && FileStamp::at(&dir.join(relative)) == Some(file.stamp)
                    {
                        self.files.insert(name, file);
                    }
                }
            }
            let mut file = BufWriter::new(File::create_new(&tmp)?);
            serde_json::to_writer(&mut file, &self.files)?;
            file.flush()?;
            drop(file);
            fs::rename(&tmp, &path)?;
            self.sidecar_stamp = FileStamp::at(&path);
            Ok(())
        };
        if write().is_ok() {
            self.dirty = false;
        } else {
            let _ = fs::remove_file(tmp);
        }
    }
}

#[derive(Default)]
struct Names {
    stamp: Option<FileStamp>,
    by_id: HashMap<String, Vec<PathBuf>>,
}

#[derive(Default)]
pub(crate) struct DirectoryIndex {
    buckets: Mutex<HashMap<PathBuf, Arc<Mutex<Bucket>>>>,
    names: Mutex<HashMap<PathBuf, Names>>,
}

impl DirectoryIndex {
    fn bucket(&self, dir: &Path) -> Arc<Mutex<Bucket>> {
        Arc::clone(
            self.buckets
                .lock()
                .unwrap()
                .entry(dir.to_owned())
                .or_default(),
        )
    }

    pub fn paths(&self, root: &Path, blobs: &Path, id: &str) -> PersistenceResult<Vec<PathBuf>> {
        if !root.exists() {
            return Ok(Vec::new());
        }
        let mut paths = Vec::new();
        let mut names = self.names.lock().unwrap();
        for item in fs::read_dir(root)? {
            let dir = item?.path();
            if dir == blobs
                || dir.file_name().and_then(|n| n.to_str()) == Some(crate::lease::LOCKS_DIR_NAME)
                || !dir.is_dir()
            {
                continue;
            }
            let stamp = FileStamp::at(&dir);
            let bucket = names.entry(dir.clone()).or_default();
            if stamp.is_none() || stamp != bucket.stamp {
                let mut by_id = HashMap::<String, Vec<PathBuf>>::new();
                for entry in fs::read_dir(&dir)? {
                    let entry = entry?;
                    if let Some(key) = entry.file_name().to_str().and_then(session_file_id) {
                        by_id.entry(key.to_owned()).or_default().push(entry.path());
                    }
                }
                *bucket = Names { stamp, by_id };
            }
            if let Some(matches) = bucket.by_id.get(id) {
                paths.extend(matches.iter().filter(|p| p.is_file()).cloned());
            }
        }
        Ok(paths)
    }

    pub fn save_dirty(&self) {
        let buckets: Vec<_> = self
            .buckets
            .lock()
            .unwrap()
            .iter()
            .map(|(p, b)| (p.clone(), Arc::clone(b)))
            .collect();
        for (dir, bucket) in buckets {
            bucket.lock().unwrap().save(&dir);
        }
    }
    pub fn publish(&self, path: &Path, stamp: Option<FileStamp>, summary: &FileSummary) {
        let (Some(dir), Some(name), Some(stamp)) = (
            path.parent(),
            path.file_name().and_then(|n| n.to_str()),
            stamp,
        ) else {
            return;
        };
        let bucket = self.bucket(dir);
        let Ok(mut bucket) = bucket.try_lock() else {
            return;
        };
        bucket.refresh_sidecar(dir);
        if bucket
            .files
            .get(name)
            .is_some_and(|item| item.stamp == stamp)
        {
            return;
        }
        bucket.files.insert(
            name.to_owned(),
            IndexedFile {
                stamp,
                summary: summary.clone(),
                visited: false,
            },
        );
        bucket.dirty = true;
    }

    pub fn forget_file(&self, path: &Path) {
        let (Some(dir), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str()))
        else {
            return;
        };
        self.names.lock().unwrap().remove(dir);
        let bucket = self.bucket(dir);
        if let Ok(mut bucket) = bucket.try_lock()
            && bucket.files.remove(name).is_some()
        {
            bucket.dirty = true;
        }
    }

    fn visit_bucket(
        &self,
        dir: &Path,
        mut visit: impl FnMut(&Path, &Path, &FileSummary, Option<FileStamp>),
    ) -> PersistenceResult<()> {
        if !dir.is_dir() {
            return Ok(());
        }
        let bucket = self.bucket(dir);
        let mut bucket = bucket.lock().unwrap();
        bucket.refresh_sidecar(dir);
        for item in fs::read_dir(dir)? {
            let item = item?;
            let name = item.file_name();
            let name = Path::new(&name);
            if name.extension().is_none_or(|ext| ext != "jsonl") {
                continue;
            }
            let Ok(meta) = item.metadata() else { continue };
            let meta = if meta.is_symlink() {
                let Ok(target) = fs::metadata(item.path()) else {
                    continue;
                };
                target
            } else {
                meta
            };
            if !meta.is_file() {
                continue;
            }
            let stamp = FileStamp::from_metadata(&meta).ok();
            if let Some(hit) = name.to_str().and_then(|n| bucket.files.get_mut(n))
                && Some(hit.stamp) == stamp
            {
                hit.visited = true;
                visit(dir, name, &hit.summary, stamp);
                continue;
            }
            let path = item.path();
            if let Ok(Some((_, summary))) = scan_session_file(&path, None, None, false, None) {
                visit(dir, name, &summary, stamp);
                if let (Some(name), Some(stamp)) = (name.to_str(), stamp)
                    && FileStamp::at(&path) == Some(stamp)
                {
                    bucket.files.insert(
                        name.to_owned(),
                        IndexedFile {
                            stamp,
                            summary,
                            visited: true,
                        },
                    );
                    bucket.dirty = true;
                }
            }
        }
        let before = bucket.files.len();
        bucket
            .files
            .retain(|_, file| std::mem::take(&mut file.visited));
        bucket.dirty |= bucket.files.len() != before;
        bucket.save(dir);
        Ok(())
    }

    fn visit(
        &self,
        root: &Path,
        blobs: &Path,
        mut visit: impl FnMut(&Path, &Path, &FileSummary, Option<FileStamp>),
    ) -> PersistenceResult<()> {
        if !root.exists() {
            return Ok(());
        }
        // A cwd patch changes the header without moving the JSONL file.
        // Filter by the latest indexed header after resolving duplicate IDs.
        for item in fs::read_dir(root)? {
            let dir = item?.path();
            if dir != blobs
                && dir.file_name().and_then(|n| n.to_str()) != Some(crate::lease::LOCKS_DIR_NAME)
            {
                self.visit_bucket(&dir, &mut visit)?;
            }
        }
        Ok(())
    }

    pub fn find(
        &self,
        root: &Path,
        blobs: &Path,
        id: &str,
    ) -> PersistenceResult<Option<(PathBuf, FileSummary, Option<FileStamp>)>> {
        validate_session_id(id)?;
        let mut best: Option<(PathBuf, FileSummary, Option<FileStamp>)> = None;
        for path in self.paths(root, blobs, id)? {
            let (Some(dir), Some(name)) =
                (path.parent(), path.file_name().and_then(|n| n.to_str()))
            else {
                continue;
            };
            let stamp = FileStamp::at(&path);
            let bucket = self.bucket(dir);
            let hit = {
                let mut bucket = bucket.lock().unwrap();
                bucket.refresh_sidecar(dir);
                bucket
                    .files
                    .get(name)
                    .filter(|hit| Some(hit.stamp) == stamp)
                    .map(|hit| hit.summary.clone())
            };
            let summary = if let Some(summary) = hit {
                summary
            } else {
                let Ok(Some((_, summary))) = scan_session_file(&path, None, None, false, None)
                else {
                    continue;
                };
                if FileStamp::at(&path) == stamp {
                    self.publish(&path, stamp, &summary);
                }
                summary
            };
            if summary.header.id == id
                && best.as_ref().is_none_or(|(_, prev, _)| {
                    prev.header.updated_at_ms <= summary.header.updated_at_ms
                })
            {
                best = Some((path, summary, stamp));
            }
        }
        Ok(best)
    }

    pub fn list(
        &self,
        root: &Path,
        blobs: &Path,
        query: &SessionListQuery,
    ) -> PersistenceResult<Vec<SessionHeader>> {
        let target = query
            .cwd
            .as_deref()
            .map(|cwd| root.join(encode_cwd_bucket(Some(cwd))));
        let mut by_id: HashMap<String, (SessionHeader, bool)> = HashMap::new();
        self.visit(root, blobs, |dir, _, summary, _| {
            let h = &summary.header;
            if by_id
                .get(&h.id)
                .is_none_or(|(prev, _)| prev.updated_at_ms <= h.updated_at_ms)
            {
                let in_target = target.as_deref().is_none_or(|path| dir == path);
                by_id.insert(h.id.clone(), (h.clone(), in_target));
            }
        })?;
        by_id.retain(|_, (h, _)| {
            if let Some(owner_id) = query.owner_session_id.as_deref() {
                h.owner_session_id.as_deref() == Some(owner_id)
            } else {
                query.include_subagents || !h.is_subagent()
            }
        });
        if let Some(cwd) = query.cwd.as_deref() {
            let mut stable_cwd = cwd.to_owned();
            crate::stabilize_cwd(&mut stable_cwd)?;
            let canon = canonicalize_cwd(&stable_cwd);
            let legacy_canon = (stable_cwd != cwd).then(|| canonicalize_cwd(cwd));
            let mut matches = HashMap::new();
            by_id.retain(|_, (h, in_target)| {
                let raw = h.cwd.as_deref().unwrap_or_default();
                if cwd.is_empty() {
                    return raw.is_empty();
                }
                // Legacy relative paths have no stable base outside the original bucket.
                let expected = if Path::new(raw).is_relative() {
                    if !*in_target {
                        return false;
                    }
                    legacy_canon.as_ref().unwrap_or(&canon)
                } else {
                    &canon
                };
                *matches
                    .entry(raw.to_owned())
                    .or_insert_with(|| canonicalize_cwd(raw) == *expected)
            });
        }
        let mut headers: Vec<_> = by_id.into_values().map(|(header, _)| header).collect();
        headers.sort_by(|a, b| {
            b.updated_at_ms
                .cmp(&a.updated_at_ms)
                .then_with(|| a.id.cmp(&b.id))
        });
        if let Some(limit) = query.limit {
            headers.truncate(limit);
        }
        Ok(headers)
    }
}
