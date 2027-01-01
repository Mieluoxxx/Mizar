//! Capabilities are enforced again at dispatch, including calls nested in Codemode.
use std::collections::{HashMap, HashSet};
use std::fs::Metadata;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

#[derive(Debug, PartialEq, Eq)]
struct Revision {
    modified: SystemTime,
    len: u64,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

impl Revision {
    fn from_file(meta: &Metadata) -> Option<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Some(Self {
            modified: meta.modified().ok()?,
            len: meta.len(),
            #[cfg(unix)]
            identity: (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec()),
        })
    }
}

#[derive(Debug, Default)]
pub struct DelegatedTools {
    pub owner: String,
    pub allowed: HashSet<String>,
    pub write_scope: Vec<PathBuf>,
    pub guarded_edits: bool,
    pub restricted: bool,
    changed: Mutex<std::collections::BTreeSet<String>>,
    revisions: Mutex<HashMap<PathBuf, Revision>>,
}

impl DelegatedTools {
    pub fn new(
        owner: &str,
        names: &[String],
        write_scope: Vec<PathBuf>,
        guarded_edits: bool,
        restricted: bool,
    ) -> Self {
        Self {
            owner: owner.to_owned(),
            allowed: names.iter().cloned().collect(),
            write_scope,
            guarded_edits,
            restricted,
            ..Default::default()
        }
    }

    pub fn record_write(&self, path: &Path) {
        self.changed
            .lock()
            .unwrap()
            .insert(path.display().to_string());
    }

    pub fn take_changes(&self) -> Vec<String> {
        std::mem::take(&mut *self.changed.lock().unwrap())
            .into_iter()
            .collect()
    }

    pub fn observe(&self, path: &Path, meta: &Metadata) {
        if self.guarded_edits
            && let Some(version) = Revision::from_file(meta)
        {
            self.revisions
                .lock()
                .unwrap()
                .insert(path.to_owned(), version);
        }
    }

    pub fn was_read(&self, path: &Path) -> bool {
        self.revisions.lock().unwrap().contains_key(path)
    }

    pub fn unchanged(&self, path: &Path, meta: &Metadata) -> bool {
        Revision::from_file(meta)
            .is_some_and(|current| self.revisions.lock().unwrap().get(path) == Some(&current))
    }
}
