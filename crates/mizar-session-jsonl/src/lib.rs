pub mod blob;
pub mod format;
mod history;
mod index;
mod lease;
pub mod writer;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;

use cordis::{BoxError, BoxFuture, Cleanup, Context, Logger, Plugin};
use mizar_session::{
    LoadedSession, PersistenceError, PersistenceResult, SERVICE_SESSION_PERSISTENCE, SessionEntry,
    SessionHeader, SessionHeaderPatch, SessionListQuery, SessionPersistence,
    SessionPersistenceHandle, SessionSelection,
};
use tokio::sync::oneshot;

use crate::blob::BlobStore;
use crate::format::{FileSummary, validate_session_id};
use crate::index::{DirectoryIndex, FileStamp};
use crate::writer::{BarrierReply, WriteCmd, run_indexed_writer};

#[derive(Debug, Clone)]
pub struct JsonlPersistenceConfig {
    pub sessions_dir: PathBuf,
}

impl JsonlPersistenceConfig {
    pub fn new(sessions_dir: impl Into<PathBuf>) -> Self {
        Self {
            sessions_dir: sessions_dir.into(),
        }
    }
}

enum WriterLifecycle {
    Open(JoinHandle<()>),
    Closing,
    Closed,
}

pub struct JsonlSessionPersistence {
    sessions_dir: PathBuf,
    blobs: BlobStore,
    index: Arc<DirectoryIndex>,
    history: history::HistoryCache,
    tx: mpsc::Sender<WriteCmd>,
    lifecycle: Mutex<WriterLifecycle>,
    last_error: Arc<Mutex<Option<String>>>,
    logger: Option<Logger>,
}

fn probe_writable_dir(dir: &Path) -> PersistenceResult<()> {
    if dir.as_os_str().is_empty() {
        return Err(PersistenceError::InvalidArgument(
            "sessions_dir cannot be empty".to_string(),
        ));
    }
    std::fs::create_dir_all(dir)?;
    let probe = dir.join(format!(".mizar-write-probe-{}.tmp", std::process::id()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&probe)?;
    use std::io::Write;
    let write_res = file.write_all(b"ok").and_then(|()| file.flush());
    drop(file);
    let remove_res = std::fs::remove_file(&probe);
    write_res?;
    remove_res?;
    Ok(())
}

impl JsonlSessionPersistence {
    pub fn open(sessions_dir: impl AsRef<Path>) -> PersistenceResult<Arc<Self>> {
        Self::open_with_logger(sessions_dir, None)
    }

    pub fn open_with_logger(
        sessions_dir: impl AsRef<Path>,
        logger: Option<Logger>,
    ) -> PersistenceResult<Arc<Self>> {
        let sessions_dir = sessions_dir.as_ref().to_path_buf();
        probe_writable_dir(&sessions_dir)?;

        let blobs = BlobStore::new(&sessions_dir);
        let (tx, rx) = mpsc::channel();
        let last_error = Arc::new(Mutex::new(None));
        let last_error_writer = Arc::clone(&last_error);
        let writer_dir = sessions_dir.clone();
        let writer_blobs = blobs.clone();
        let writer_logger = logger.clone();
        let index = Arc::new(DirectoryIndex::default());
        let writer_index = index.clone();
        let handle = std::thread::Builder::new()
            .name("mizar-jsonl-writer".to_string())
            .spawn(move || {
                run_indexed_writer(
                    writer_index,
                    writer_dir,
                    writer_blobs,
                    writer_logger,
                    rx,
                    last_error_writer,
                )
            })?;

        Ok(Arc::new(Self {
            sessions_dir,
            blobs,
            index,
            history: history::HistoryCache::default(),
            tx,
            lifecycle: Mutex::new(WriterLifecycle::Open(handle)),
            last_error,
            logger,
        }))
    }

    pub fn sessions_dir(&self) -> &Path {
        &self.sessions_dir
    }

    pub fn shutdown(&self) -> PersistenceResult<()> {
        let handle = {
            let mut guard = self
                .lifecycle
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !matches!(*guard, WriterLifecycle::Open(_)) {
                return Ok(());
            }
            match std::mem::replace(&mut *guard, WriterLifecycle::Closing) {
                WriterLifecycle::Open(h) => h,
                WriterLifecycle::Closing | WriterLifecycle::Closed => unreachable!(),
            }
        };
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        let send_res = self.tx.send(WriteCmd::Shutdown(reply_tx));
        let res = if send_res.is_ok() {
            reply_rx.recv().unwrap_or(Err(PersistenceError::Closed))
        } else {
            Ok(())
        };
        let _ = handle.join();
        *self
            .lifecycle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = WriterLifecycle::Closed;
        res
    }

    fn send_cmd(&self, cmd: WriteCmd) -> PersistenceResult<()> {
        {
            let guard = self.lifecycle.lock().unwrap();
            if !matches!(*guard, WriterLifecycle::Open(_)) {
                return Err(PersistenceError::Closed);
            }
        }
        if let Some(ref err_msg) = *self.last_error.lock().unwrap() {
            return Err(PersistenceError::Backend(err_msg.clone()));
        }
        self.tx.send(cmd).map_err(|_| PersistenceError::Closed)
    }

    fn request_sync<T>(
        &self,
        make_cmd: impl FnOnce(mpsc::SyncSender<PersistenceResult<T>>) -> WriteCmd,
    ) -> PersistenceResult<T> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.send_cmd(make_cmd(reply_tx))?;
        reply_rx.recv().map_err(|_| PersistenceError::Closed)?
    }

    fn flushed_path(&self, id: &str) -> PersistenceResult<Option<PathBuf>> {
        validate_session_id(id)?;
        self.flush(Some(id))?;
        let mut paths = self
            .index
            .paths(&self.sessions_dir, self.blobs.blobs_dir(), id)?;
        if paths.len() <= 1 {
            return Ok(paths.pop());
        }
        Ok(self
            .index
            .find(&self.sessions_dir, self.blobs.blobs_dir(), id)?
            .map(|(path, _, _)| path))
    }

    fn find_flushed(
        &self,
        session_id: &str,
    ) -> PersistenceResult<Option<(PathBuf, FileSummary, Option<FileStamp>)>> {
        validate_session_id(session_id)?;
        self.flush(Some(session_id))?;
        self.index
            .find(&self.sessions_dir, self.blobs.blobs_dir(), session_id)
    }
}

impl Drop for JsonlSessionPersistence {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

// Persist the writer's base, so a reader in a different workspace never
// reinterprets a relative cwd against its own process directory.
fn stabilize_cwd(raw: &mut String) -> PersistenceResult<()> {
    let path = Path::new(raw.as_str());
    if !path.as_os_str().is_empty() && path.is_relative() {
        *raw = std::path::absolute(path)?.to_string_lossy().into_owned();
    }
    Ok(())
}

fn stable_header(header: &SessionHeader) -> PersistenceResult<SessionHeader> {
    let mut header = header.clone();
    if let Some(cwd) = &mut header.cwd {
        stabilize_cwd(cwd)?;
    }
    Ok(header)
}

impl SessionPersistence for JsonlSessionPersistence {
    fn reserve_new_session(&self, id: &str) -> PersistenceResult<Option<SessionHeader>> {
        validate_session_id(id)?;
        self.request_sync(|reply| WriteCmd::ReserveNew {
            id: id.to_owned(),
            reply,
        })
    }

    fn create_session(&self, header: &SessionHeader) -> PersistenceResult<()> {
        validate_session_id(&header.id)?;
        self.send_cmd(WriteCmd::CreateSession(stable_header(header)?))
    }

    fn update_header(
        &self,
        session_id: &str,
        mut patch: SessionHeaderPatch,
    ) -> PersistenceResult<()> {
        validate_session_id(session_id)?;
        if let mizar_session::CwdPatch::Set(cwd) = &mut patch.cwd {
            stabilize_cwd(cwd)?;
        }
        self.send_cmd(WriteCmd::UpdateHeader {
            session_id: session_id.to_string(),
            patch,
        })
    }

    fn load_session(&self, session_id: &str) -> PersistenceResult<Option<LoadedSession>> {
        let Some(path) = self.flushed_path(session_id)? else {
            return Ok(None);
        };
        let stamp = FileStamp::at(&path);
        let Some((loaded, summary)) =
            format::scan_session_file(&path, Some(&self.blobs), self.logger.as_ref(), true, None)?
        else {
            return Ok(None);
        };
        if loaded.header.id != session_id {
            return Ok(None);
        }
        if stamp == FileStamp::at(&path) && loaded.skipped_events == 0 {
            self.index.publish(&path, stamp, &summary);
        }
        Ok(Some(loaded))
    }

    fn load_history(
        &self,
        id: &str,
        before: Option<u64>,
        limit: Option<usize>,
        version: Option<&str>,
    ) -> PersistenceResult<Option<mizar_session::persistence::ArchivedHistory>> {
        let Some(path) = self.flushed_path(id)? else {
            return Ok(None);
        };
        self.history.read(&path, self, id, before, limit, version)
    }

    fn load_segments(
        &self,
        id: &str,
    ) -> PersistenceResult<Option<Vec<mizar_session::SegmentMeta>>> {
        let Some(path) = self.flushed_path(id)? else {
            return Ok(None);
        };
        self.history.list_segments(&path, id)
    }

    fn load_segment(
        &self,
        id: &str,
        segment_id: &str,
        detail: mizar_session::SegmentDetail,
    ) -> PersistenceResult<Option<Result<mizar_session::SegmentReadRecord, String>>> {
        let Some(path) = self.flushed_path(id)? else {
            return Ok(None);
        };
        self.history.read_segment(&path, id, segment_id, detail)
    }

    fn load_header(&self, session_id: &str) -> PersistenceResult<Option<SessionHeader>> {
        Ok(self
            .find_flushed(session_id)?
            .map(|(_, summary, _)| summary.header))
    }

    fn peek_selection(&self, session_id: &str) -> PersistenceResult<Option<SessionSelection>> {
        Ok(self
            .find_flushed(session_id)?
            .and_then(|(_, summary, _)| summary.latest_selection.map(|(_, selection)| selection)))
    }

    fn list_sessions(&self, query: &SessionListQuery) -> PersistenceResult<Vec<SessionHeader>> {
        self.flush(None)?;
        self.index
            .list(&self.sessions_dir, self.blobs.blobs_dir(), query)
    }

    fn append_events(&self, session_id: &str, entries: &[SessionEntry]) -> PersistenceResult<()> {
        validate_session_id(session_id)?;
        if entries.is_empty() {
            return Ok(());
        }
        self.send_cmd(WriteCmd::AppendEvents {
            session_id: session_id.to_string(),
            entries: entries.to_vec(),
        })
    }

    fn flush(&self, session_id: Option<&str>) -> PersistenceResult<()> {
        self.request_sync(|reply| WriteCmd::Flush {
            session_id: session_id.map(str::to_string),
            reply: BarrierReply::Sync(reply),
        })
    }

    fn flush_async(&self, session_id: Option<String>) -> BoxFuture<'static, PersistenceResult<()>> {
        let (reply_tx, reply_rx) = oneshot::channel();
        let send_res = self.send_cmd(WriteCmd::Flush {
            session_id,
            reply: BarrierReply::Async(reply_tx),
        });
        Box::pin(async move {
            send_res?;
            reply_rx.await.map_err(|_| PersistenceError::Closed)?
        })
    }

    fn acquire_session_lock(&self, session_id: &str) -> PersistenceResult<bool> {
        validate_session_id(session_id)?;
        self.request_sync(|reply| WriteCmd::AcquireLock {
            session_id: session_id.to_string(),
            reply,
        })
    }

    fn release_session_lock(&self, session_id: &str) -> PersistenceResult<()> {
        validate_session_id(session_id)?;
        self.request_sync(|reply| WriteCmd::ReleaseLock {
            session_id: session_id.to_string(),
            reply,
        })
    }

    fn delete_session(&self, session_id: &str) -> PersistenceResult<bool> {
        validate_session_id(session_id)?;
        self.request_sync(|reply| WriteCmd::DeleteSession {
            session_id: session_id.to_string(),
            reply,
        })
    }

    fn fork_session(
        &self,
        from_session_id: &str,
        up_to_seq: u64,
        new_header: &SessionHeader,
    ) -> PersistenceResult<LoadedSession> {
        validate_session_id(from_session_id)?;
        validate_session_id(&new_header.id)?;
        let new_header = stable_header(new_header)?;
        self.request_sync(|reply| WriteCmd::ForkSession {
            from_id: from_session_id.to_string(),
            up_to_seq,
            new_header,
            reply,
        })
    }

    fn last_error(&self) -> Option<String> {
        self.last_error.lock().unwrap().clone()
    }
}

#[derive(Default, Clone, Copy)]
pub struct JsonlPersistencePlugin;

impl Plugin for JsonlPersistencePlugin {
    type Config = JsonlPersistenceConfig;

    fn name(&self) -> Option<&str> {
        Some("session-persistence-jsonl")
    }

    fn apply(
        &self,
        ctx: Context,
        config: Self::Config,
    ) -> BoxFuture<'static, Result<Option<Cleanup>, BoxError>> {
        Box::pin(async move {
            let logger = ctx.logger_named("session-jsonl");
            let backend = match JsonlSessionPersistence::open_with_logger(
                &config.sessions_dir,
                Some(logger.clone()),
            ) {
                Ok(b) => b,
                Err(err) => {
                    logger.error(format!(
                        "初始化 JSONL 会话持久化失败 ({}): {err}",
                        config.sessions_dir.display()
                    ));
                    return Err(err.into());
                }
            };
            let handle = Arc::new(SessionPersistenceHandle::new(backend.clone()));
            ctx.provide(SERVICE_SESSION_PERSISTENCE, handle)?;

            ctx.effect("sessionPersistence.jsonl.shutdown", move || {
                Ok::<_, cordis::CordisError>(Some(Cleanup::async_fn(move || async move {
                    let _ = tokio::task::spawn_blocking(move || backend.shutdown()).await;
                })))
            })?;

            Ok(None)
        })
    }
}
