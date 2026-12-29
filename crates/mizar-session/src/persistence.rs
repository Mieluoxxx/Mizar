use std::ops::Deref;
use std::sync::Arc;

use cordis::{BoxFuture, Context};
use mizar_llm::{ErrorDiagnostic, ToDiagnostic};
use thiserror::Error;

use crate::model::{
    LoadedSession, SessionEntry, SessionHeader, SessionHeaderPatch, SessionListQuery,
    SessionSelection,
};

pub const SERVICE_SESSION_PERSISTENCE: &str = "sessionPersistence";

#[derive(Debug, Error)]
pub enum PersistenceError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("serialization error: {0}")]
    Serialization(#[from] serde_json::Error),
    #[error("session \"{0}\" not found")]
    NotFound(String),
    #[error("invalid persistence argument: {0}")]
    InvalidArgument(String),
    #[error("session \"{0}\" is currently locked by another active writer")]
    SessionBusy(String),
    #[error("persistence backend is closed")]
    Closed,
    #[error("persistence backend error: {0}")]
    Backend(String),
}

pub type PersistenceResult<T> = Result<T, PersistenceError>;

impl ToDiagnostic for PersistenceError {
    fn to_diagnostic(&self) -> ErrorDiagnostic {
        match self {
            Self::Io(err) => ErrorDiagnostic::new("persistence.io", self.to_string())
                .with_error_chain(err)
                .with_hint("Verify disk permissions and free space for the sessions directory."),
            Self::Serialization(err) => {
                ErrorDiagnostic::new("persistence.serialization", self.to_string())
                    .with_error_chain(err)
            }
            Self::NotFound(sid) => ErrorDiagnostic::new("persistence.not_found", self.to_string())
                .with_ctx("sessionId", sid.clone())
                .with_hint("Check session.list to confirm the session ID exists."),
            Self::InvalidArgument(msg) => {
                ErrorDiagnostic::new("persistence.invalid_argument", msg.clone())
                    .with_hint("Check the session ID format and request arguments.")
            }
            Self::SessionBusy(sid) => {
                ErrorDiagnostic::new("persistence.session_busy", self.to_string())
                    .with_retryable(true)
                    .with_ctx("sessionId", sid.clone())
                    .with_hint(
                        "Another active writer holds the lock for this session; close the other writer or retry shortly.",
                    )
            }
            Self::Closed => ErrorDiagnostic::new("persistence.closed", self.to_string())
                .with_hint("Persistence backend has already shut down."),
            Self::Backend(msg) => ErrorDiagnostic::new("persistence.backend", msg.clone()),
        }
    }
}

pub struct ArchivedHistory {
    pub header: SessionHeader,
    pub last_seq: u64,
    pub version: Option<String>,
    pub page: Option<crate::HistoryPage>,
}

impl ArchivedHistory {
    pub fn read(
        header: SessionHeader,
        last_seq: u64,
        requested: Option<&str>,
        read: impl FnOnce() -> PersistenceResult<crate::HistoryPage>,
    ) -> PersistenceResult<Self> {
        let version = requested.map(|_| {
            format!(
                "cold:v3:{}:{}:{}:{}",
                header.updated_at_ms,
                last_seq,
                header.event_count,
                header.sealed_up_to_seq.unwrap_or(0)
            )
        });
        let page = if requested.is_some() && requested == version.as_deref() {
            None
        } else {
            Some(read()?)
        };
        Ok(Self {
            header,
            last_seq,
            version,
            page,
        })
    }
}

pub trait SessionPersistence: Send + Sync + 'static {
    /// Check a caller-supplied ID before creating it. Shared writers should hold
    /// the write lease until release_session_lock if no existing header is returned.
    fn reserve_new_session(&self, id: &str) -> PersistenceResult<Option<SessionHeader>> {
        self.load_header(id)
    }

    fn create_session(&self, header: &SessionHeader) -> PersistenceResult<()>;

    fn update_header(&self, session_id: &str, patch: SessionHeaderPatch) -> PersistenceResult<()>;

    fn load_session(&self, session_id: &str) -> PersistenceResult<Option<LoadedSession>>;

    fn load_history(
        &self,
        id: &str,
        before: Option<u64>,
        limit: Option<usize>,
        version: Option<&str>,
    ) -> PersistenceResult<Option<ArchivedHistory>> {
        let Some(loaded) = self.load_session(id)? else {
            return Ok(None);
        };
        let last_seq = loaded
            .entries
            .last()
            .map_or(0, |e| e.seq)
            .max(loaded.max_persisted_seq.unwrap_or(0));
        ArchivedHistory::read(loaded.header, last_seq, version, || {
            Ok(crate::project_history_page(&loaded.entries, before, limit))
        })
        .map(Some)
    }

    fn load_segments(
        &self,
        session_id: &str,
    ) -> PersistenceResult<Option<Vec<crate::model::SegmentMeta>>> {
        Ok(self
            .load_session(session_id)?
            .map(|loaded| crate::list_segments_from_entries(&loaded.entries)))
    }

    fn load_segment(
        &self,
        session_id: &str,
        segment_id: &str,
        detail: crate::SegmentDetail,
    ) -> PersistenceResult<Option<Result<crate::SegmentReadRecord, String>>> {
        Ok(self.load_session(session_id)?.map(|loaded| {
            crate::read_segment_record_from_entries(&loaded.entries, segment_id, detail)
        }))
    }

    fn load_header(&self, session_id: &str) -> PersistenceResult<Option<SessionHeader>> {
        Ok(self.load_session(session_id)?.map(|loaded| loaded.header))
    }

    fn peek_selection(&self, session_id: &str) -> PersistenceResult<Option<SessionSelection>> {
        Ok(self.load_session(session_id)?.and_then(|loaded| {
            loaded
                .entries
                .iter()
                .rev()
                .find_map(|entry| entry.event.as_selection())
        }))
    }

    fn list_sessions(&self, query: &SessionListQuery) -> PersistenceResult<Vec<SessionHeader>>;

    fn append_events(&self, session_id: &str, entries: &[SessionEntry]) -> PersistenceResult<()>;

    fn flush(&self, session_id: Option<&str>) -> PersistenceResult<()>;

    fn flush_async(&self, session_id: Option<String>) -> BoxFuture<'static, PersistenceResult<()>>;

    /// Return true if this call acquired a new lease, so a failed resume can
    /// release it without dropping the lease of a session already being driven.
    fn acquire_session_lock(&self, _session_id: &str) -> PersistenceResult<bool> {
        Ok(false)
    }

    fn release_session_lock(&self, _session_id: &str) -> PersistenceResult<()> {
        Ok(())
    }

    fn delete_session(&self, _session_id: &str) -> PersistenceResult<bool> {
        Ok(false)
    }

    fn fork_session(
        &self,
        from_session_id: &str,
        up_to_seq: u64,
        new_header: &SessionHeader,
    ) -> PersistenceResult<LoadedSession>;

    fn last_error(&self) -> Option<String> {
        None
    }
}

#[derive(Clone)]
pub struct SessionPersistenceHandle {
    backend: Arc<dyn SessionPersistence>,
}

impl SessionPersistenceHandle {
    pub fn new(backend: Arc<dyn SessionPersistence>) -> Self {
        Self { backend }
    }

    pub fn backend(&self) -> &Arc<dyn SessionPersistence> {
        &self.backend
    }
}

impl Deref for SessionPersistenceHandle {
    type Target = dyn SessionPersistence;

    fn deref(&self) -> &Self::Target {
        &*self.backend
    }
}

pub trait SessionPersistenceContextExt {
    fn session_persistence(&self) -> Option<Arc<SessionPersistenceHandle>>;
}

impl SessionPersistenceContextExt for Context {
    fn session_persistence(&self) -> Option<Arc<SessionPersistenceHandle>> {
        self.get::<SessionPersistenceHandle>(SERVICE_SESSION_PERSISTENCE)
    }
}
