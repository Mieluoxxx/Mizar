//! Per-bucket derived metadata. The JSONL files and their directory order remain authoritative.
use std::collections::HashMap;
use std::fs::{self, File, Metadata};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use mizar_session::{PersistenceResult, SessionHeader, SessionListQuery};
use serde::{Deserialize, Serialize};

use crate::format::{
    FileSummary, canonicalize_cwd, encode_cwd_bucket, matches_session_file, scan_session_file,
    validate_session_id,
};

const SIDECAR: &str = ".mizar-index.json";

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FileStamp {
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
        fs::read(path)
            .ok()
            .and_then(|data| serde_json::from_slice(&data).ok())
            .unwrap_or_default()
    }

    fn refresh_sidecar(&mut self, dir: &Path) {
        let path = dir.join(SIDECAR);
        let stamp = FileStamp::at(&path);
        if stamp != self.sidecar_stamp {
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
            // Another writer can publish a different session between our scan and rename.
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
pub(crate) struct DirectoryIndex(Mutex<HashMap<PathBuf, Bucket>>);

impl DirectoryIndex {
    pub fn publish(&self, path: &Path, stamp: Option<FileStamp>, summary: &FileSummary) {
        let (Some(dir), Some(name), Some(stamp)) = (
            path.parent(),
            path.file_name().and_then(|n| n.to_str()),
            stamp,
        ) else {
            return;
        };
        let mut cache = self.0.lock().unwrap();
        let bucket = cache.entry(dir.to_owned()).or_default();
        bucket.refresh_sidecar(dir);
        bucket.files.insert(
            name.to_owned(),
            IndexedFile {
                stamp,
                summary: summary.clone(),
                visited: false,
            },
        );
        bucket.dirty = true;
        bucket.save(dir);
    }

    fn visit_bucket(
        &self,
        dir: &Path,
        mut visit: impl FnMut(&Path, &Path, &FileSummary, Option<FileStamp>),
    ) -> PersistenceResult<()> {
        if !dir.is_dir() {
            return Ok(());
        }
        let mut cache = self.0.lock().unwrap();
        let bucket = cache.entry(dir.to_owned()).or_default();
        bucket.refresh_sidecar(dir);
        for item in fs::read_dir(dir)? {
            let item = item?;
            let name = item.file_name();
            let name = Path::new(&name);
            if name.extension().is_none_or(|ext| ext != "jsonl") {
                continue;
            }
            // Relative metadata avoids resolving the full bucket path for every unchanged file.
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
        bucket.files.retain(|_, file| {
            let keep = std::mem::take(&mut file.visited);
            bucket.dirty |= !keep;
            keep
        });
        bucket.save(dir);
        Ok(())
    }

    fn visit(
        &self,
        root: &Path,
        blobs: &Path,
        cwd: Option<&str>,
        mut visit: impl FnMut(&Path, &Path, &FileSummary, Option<FileStamp>),
    ) -> PersistenceResult<()> {
        if !root.exists() {
            return Ok(());
        }
        if let Some(cwd) = cwd {
            return self.visit_bucket(&root.join(encode_cwd_bucket(Some(cwd))), visit);
        }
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
        self.visit(root, blobs, None, |dir, name, summary, stamp| {
            if summary.header.id == id
                && name.to_str().is_some_and(|n| matches_session_file(n, id))
                && best.as_ref().is_none_or(|(_, prev, _)| {
                    prev.header.updated_at_ms <= summary.header.updated_at_ms
                })
            {
                best = Some((dir.join(name), summary.clone(), stamp));
            }
        })?;
        Ok(best)
    }

    pub fn list(
        &self,
        root: &Path,
        blobs: &Path,
        query: &SessionListQuery,
    ) -> PersistenceResult<Vec<SessionHeader>> {
        let mut by_id: HashMap<String, SessionHeader> = HashMap::new();
        self.visit(root, blobs, query.cwd.as_deref(), |_, _, summary, _| {
            let h = &summary.header;
            if by_id
                .get(&h.id)
                .is_none_or(|prev| prev.updated_at_ms <= h.updated_at_ms)
            {
                by_id.insert(h.id.clone(), h.clone());
            }
        })?;
        if let Some(cwd) = query.cwd.as_deref().map(str::trim) {
            let canon = canonicalize_cwd(cwd);
            let mut matches = HashMap::new();
            by_id.retain(|_, h| {
                let raw = h.cwd.as_deref().unwrap_or_default();
                if cwd.is_empty() {
                    return raw.trim().is_empty();
                }
                *matches
                    .entry(raw.to_owned())
                    .or_insert_with(|| canonicalize_cwd(raw) == canon)
            });
        }
        let mut headers: Vec<_> = by_id.into_values().collect();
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
