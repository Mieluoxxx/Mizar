use std::fs::{File, OpenOptions, TryLockError};
use std::path::Path;

use mizar_session::{PersistenceError, PersistenceResult};

pub(crate) const LOCKS_DIR_NAME: &str = ".locks";

pub(crate) struct SessionWriteLease {
    _file: File,
}

impl SessionWriteLease {
    pub(crate) fn acquire(sessions_dir: &Path, session_id: &str) -> PersistenceResult<Self> {
        let locks_dir = sessions_dir.join(LOCKS_DIR_NAME);
        std::fs::create_dir_all(&locks_dir)?;
        let path = locks_dir.join(format!("{session_id}.lock"));

        for _ in 0..3 {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&path)?;

            match file.try_lock() {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => {
                    return Err(PersistenceError::SessionBusy(session_id.to_string()));
                }
                Err(TryLockError::Error(err)) => return Err(PersistenceError::Io(err)),
            }

            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let held = file.metadata()?;
                let current = match std::fs::metadata(&path) {
                    Ok(meta) => meta,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(err) => return Err(PersistenceError::Io(err)),
                };
                if current.ino() != held.ino() || current.dev() != held.dev() {
                    continue;
                }
            }

            return Ok(Self { _file: file });
        }

        Err(PersistenceError::SessionBusy(session_id.to_string()))
    }
}
