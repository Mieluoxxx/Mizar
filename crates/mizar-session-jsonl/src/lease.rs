//! 跨进程会话写租约（对照 DeepSeek Harness `session-persistence-jsonl/src/lease.ts`）。
//!
//! 委托 OS 内核锁（`File::try_lock`）仲裁跨进程独占写权：
//! - 冲突直接返回 `PersistenceError::SessionBusy`；
//! - Unix 下加锁后核对 `dev/ino` 防陈旧 inode（最多重试 3 次）；
//! - 释放即关闭文件句柄，永不删除锁文件，进程意外终止由内核自动释放。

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
