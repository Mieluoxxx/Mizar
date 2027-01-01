use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};

use mizar_session::{
    LoadedSession, PersistenceError, PersistenceResult, SessionEntry, SessionEvent, SessionHeader,
    SessionHeaderPatch,
};
use tokio::sync::oneshot;

use crate::blob::BlobStore;
use crate::format::{
    FileSummary, apply_header_patch, push_entry, push_header, push_patch, read_session_seqs,
    scan_session_file, session_file_path,
};
use crate::index::{DirectoryIndex, FileStamp};
use crate::lease::SessionWriteLease;

const MAX_BATCH_COMMANDS: usize = 128;

pub enum BarrierReply {
    Sync(mpsc::SyncSender<PersistenceResult<()>>),
    Async(oneshot::Sender<PersistenceResult<()>>),
}

impl BarrierReply {
    fn send(self, res: PersistenceResult<()>) {
        match self {
            Self::Sync(tx) => {
                let _ = tx.send(res);
            }
            Self::Async(tx) => {
                let _ = tx.send(res);
            }
        }
    }
}

pub enum WriteCmd {
    ReserveNew {
        id: String,
        reply: mpsc::SyncSender<PersistenceResult<Option<SessionHeader>>>,
    },
    CreateSession(SessionHeader),
    AppendEvents {
        session_id: String,
        entries: Vec<SessionEntry>,
    },
    UpdateHeader {
        session_id: String,
        patch: SessionHeaderPatch,
    },
    ForkSession {
        from_id: String,
        up_to_seq: u64,
        new_header: SessionHeader,
        reply: mpsc::SyncSender<PersistenceResult<LoadedSession>>,
    },
    Flush {
        session_id: Option<String>,
        reply: BarrierReply,
    },
    AcquireLock {
        session_id: String,
        reply: mpsc::SyncSender<PersistenceResult<bool>>,
    },
    ReleaseLock {
        session_id: String,
        reply: mpsc::SyncSender<PersistenceResult<()>>,
    },
    DeleteSession {
        session_id: String,
        reply: mpsc::SyncSender<PersistenceResult<bool>>,
    },
    Shutdown(mpsc::SyncSender<PersistenceResult<()>>),
}

impl WriteCmd {
    fn append_target(&self) -> Option<&str> {
        match self {
            Self::AppendEvents { session_id, .. } | Self::UpdateHeader { session_id, .. } => {
                Some(session_id)
            }
            _ => None,
        }
    }
}

struct MaterializedSession {
    path: PathBuf,
    seen_seqs: Option<HashSet<u64>>,
    summary: Option<FileSummary>,
    stamp: Option<FileStamp>,
}

impl MaterializedSession {
    fn refresh(&mut self) -> PersistenceResult<()> {
        let stamp = FileStamp::at(&self.path);
        if stamp.is_none() || self.stamp != stamp {
            self.seen_seqs = None;
            self.summary = scan_session_file(&self.path, None, None, false, None)?.map(|(_, s)| s);
            self.stamp = stamp.filter(|_| FileStamp::at(&self.path) == stamp);
        }
        Ok(())
    }
}

struct WriterState {
    index: Arc<DirectoryIndex>,
    sessions_dir: PathBuf,
    blobs: BlobStore,
    logger: Option<cordis::Logger>,
    pending: HashMap<String, SessionHeader>,
    materialized: HashMap<String, MaterializedSession>,
    leases: HashMap<String, SessionWriteLease>,
}

impl WriterState {
    fn ensure_lease(&mut self, id: &str) -> PersistenceResult<()> {
        if self.leases.contains_key(id) {
            return Ok(());
        }
        let lease = SessionWriteLease::acquire(&self.sessions_dir, id)?;
        self.leases.insert(id.to_owned(), lease);
        Ok(())
    }
    fn lookup(&mut self, id: &str) -> PersistenceResult<bool> {
        let Some((path, summary, stamp)) =
            self.index
                .find(&self.sessions_dir, self.blobs.blobs_dir(), id)?
        else {
            self.materialized.remove(id);
            return Ok(false);
        };
        if !self
            .materialized
            .get(id)
            .is_some_and(|m| stamp.is_some() && m.path == path && m.stamp == stamp)
        {
            self.materialized.insert(
                id.to_owned(),
                MaterializedSession {
                    path,
                    summary: Some(summary),
                    stamp,
                    seen_seqs: None,
                },
            );
        }
        Ok(true)
    }

    fn apply_create_session(&mut self, header: SessionHeader) -> PersistenceResult<()> {
        if self.lookup(&header.id)? {
            self.pending.remove(&header.id);
            return Ok(());
        }
        if let Some(existing) = self.pending.get_mut(&header.id) {
            if existing.cwd.is_none() {
                existing.cwd = header.cwd;
            }
            if existing.title.is_none() {
                existing.title = header.title;
            }
            if existing.title_source.is_none() {
                existing.title_source = header.title_source;
            }
            if existing.parent_id.is_none() {
                existing.parent_id = header.parent_id;
            }
            if existing.fork_seq.is_none() {
                existing.fork_seq = header.fork_seq;
            }
            if existing.owner_session_id.is_none() {
                existing.owner_session_id = header.owner_session_id;
            }
            if existing.root_session_id.is_none() {
                existing.root_session_id = header.root_session_id;
            }
            if existing.delegation.is_none() {
                existing.delegation = header.delegation;
            }
            existing.created_at_ms = existing.created_at_ms.min(header.created_at_ms);
            existing.updated_at_ms = existing.updated_at_ms.max(header.updated_at_ms);
            existing.sealed_up_to_seq = existing.sealed_up_to_seq.max(header.sealed_up_to_seq);
        } else {
            self.pending.insert(header.id.clone(), header);
        }
        Ok(())
    }

    fn apply_group(
        &mut self,
        id: &str,
        commands: &[WriteCmd],
        buf: &mut Vec<u8>,
    ) -> PersistenceResult<()> {
        let mut pending = self.pending.get(id).cloned();
        if pending.is_none() && !self.materialized.contains_key(id) {
            self.lookup(id)?;
        }
        if let Some(mat) = self.materialized.get_mut(id) {
            mat.refresh()?;
            if mat.seen_seqs.is_none() && commands.iter().any(|cmd| matches!(cmd, WriteCmd::AppendEvents { entries, .. } if !entries.is_empty())) {
                mat.seen_seqs = Some(read_session_seqs(&mat.path)?);
            }
        }
        let mat = self.materialized.get(id);
        let mut summary = mat.and_then(|m| m.summary.clone());
        let mut path = mat.map(|m| m.path.clone());
        let existing = path.is_some();
        let seen = mat.and_then(|m| m.seen_seqs.as_ref());
        let mut added = HashSet::new();
        buf.clear();
        if existing {
            buf.push(b'\n');
        }
        for (n, command) in commands.iter().enumerate() {
            match command {
                WriteCmd::UpdateHeader { patch, .. } => {
                    if path.is_some() {
                        push_patch(buf, patch)?;
                        if let Some(s) = &mut summary {
                            apply_header_patch(&mut s.header, patch);
                        }
                    } else if let Some(h) = &mut pending {
                        apply_header_patch(h, patch);
                    }
                }
                WriteCmd::AppendEvents { entries, .. } => {
                    for entry in entries {
                        if seen.is_some_and(|seqs| seqs.contains(&entry.seq))
                            || !added.insert(entry.seq)
                        {
                            continue;
                        }
                        if path.is_none() {
                            let header = pending
                                .take()
                                .unwrap_or_else(|| SessionHeader::new(id, entry.ts));
                            path = Some(session_file_path(&self.sessions_dir, &header)?);
                            push_header(buf, &header)?;
                            summary = Some(FileSummary::new(header));
                        }
                        if let Err(error) = push_entry(buf, entry, &self.blobs) {
                            if n > 0 {
                                self.apply_group(id, &commands[..n], buf)?;
                            }
                            return Err(error);
                        }
                        if let Some(s) = &mut summary {
                            s.append(entry);
                        }
                    }
                }
                _ => unreachable!("only adjacent appends and patches are grouped"),
            }
        }
        let Some(path) = path else {
            if let Some(h) = pending {
                self.pending.insert(id.to_owned(), h);
            }
            return Ok(());
        };
        if existing && buf.len() == 1 {
            return Ok(());
        }
        self.ensure_lease(id)?;
        let mat = if existing {
            let mat = self.materialized.get_mut(id).unwrap();
            let stamp = append_bytes(&path, buf, mat.stamp)?;
            mat.stamp = stamp;
            if let Some(seen) = &mut mat.seen_seqs {
                seen.extend(added);
            }
            mat.summary = summary;
            if stamp.is_none() {
                mat.refresh()?;
            }
            mat
        } else {
            let stamp = write_new_file_atomic(&path, buf)?;
            self.pending.remove(id);
            self.materialized
                .entry(id.to_owned())
                .insert_entry(MaterializedSession {
                    path,
                    seen_seqs: Some(added),
                    summary,
                    stamp,
                })
                .into_mut()
        };
        if let Some(summary) = &mat.summary {
            self.index.publish(&mat.path, mat.stamp, summary);
        }
        Ok(())
    }

    fn exec_fork(
        &mut self,
        from_id: &str,
        up_to_seq: u64,
        new_header: &SessionHeader,
    ) -> ForkOutcome {
        let mut copied_entries = if self.pending.contains_key(from_id) {
            Vec::new()
        } else {
            let from_path =
                match self
                    .index
                    .find(&self.sessions_dir, self.blobs.blobs_dir(), from_id)
                {
                    Ok(Some((path, _, _))) => path,
                    Ok(None) => {
                        return ForkOutcome::CallerErr(PersistenceError::NotFound(
                            from_id.to_owned(),
                        ));
                    }
                    Err(err) => return ForkOutcome::StorageErr(err),
                };
            match scan_session_file(
                &from_path,
                None,
                self.logger.as_ref(),
                true,
                Some(up_to_seq),
            ) {
                Ok(Some((loaded, _))) => loaded.entries,
                Ok(None) => {
                    return ForkOutcome::CallerErr(PersistenceError::NotFound(from_id.to_string()));
                }
                Err(err) => return ForkOutcome::StorageErr(err),
            }
        };

        let max_copied_seq = copied_entries.iter().map(|e| e.seq).max();
        let mut fresh_header = new_header.clone();
        fresh_header.event_count = 0;
        fresh_header.surface_count = 0;
        fresh_header.fork_seq = max_copied_seq;
        fresh_header.sealed_up_to_seq = copied_entries
            .iter()
            .filter_map(|e| match &e.event {
                SessionEvent::Handoff { first_kept_seq, .. } => Some(*first_kept_seq),
                _ => None,
            })
            .max();

        let already_exists = || {
            ForkOutcome::CallerErr(PersistenceError::InvalidArgument(format!(
                "session \"{}\" already exists",
                fresh_header.id
            )))
        };
        if fresh_header.id == from_id || self.pending.contains_key(&fresh_header.id) {
            return already_exists();
        }
        match self
            .index
            .find(&self.sessions_dir, self.blobs.blobs_dir(), &fresh_header.id)
        {
            Ok(Some(_)) => return already_exists(),
            Ok(None) => {}
            Err(err) => return ForkOutcome::StorageErr(err),
        }

        let child_path = match session_file_path(&self.sessions_dir, &fresh_header) {
            Ok(p) => p,
            Err(err) => return ForkOutcome::CallerErr(err),
        };
        if child_path.exists() {
            return already_exists();
        }
        if let Err(err) = self.ensure_lease(&fresh_header.id) {
            return match err {
                PersistenceError::SessionBusy(_) => ForkOutcome::CallerErr(err),
                other => ForkOutcome::StorageErr(other),
            };
        }
        let mut bytes = Vec::new();
        let mut cache = HashMap::new();
        let mut summary = FileSummary::new(fresh_header.clone());
        let mut write = || -> PersistenceResult<Option<FileStamp>> {
            push_header(&mut bytes, &fresh_header)?;
            for entry in &mut copied_entries {
                self.blobs.resolve_images(
                    &mut entry.event,
                    self.logger.as_ref(),
                    &mut cache,
                    false,
                );
                push_entry(&mut bytes, entry, &self.blobs)?;
                self.blobs
                    .resolve_images(&mut entry.event, self.logger.as_ref(), &mut cache, true);
                summary.append(entry);
            }
            write_new_file_atomic(&child_path, &bytes)
        };
        let stamp = match write() {
            Ok(stamp) => stamp,
            Err(err) => return ForkOutcome::StorageErr(err),
        };
        self.index.publish(&child_path, stamp, &summary);
        self.materialized.insert(
            fresh_header.id.clone(),
            MaterializedSession {
                path: child_path,
                seen_seqs: Some(copied_entries.iter().map(|e| e.seq).collect()),
                summary: Some(summary),
                stamp,
            },
        );

        fresh_header.event_count = copied_entries.len() as u64;
        fresh_header.surface_count =
            copied_entries.iter().filter(|e| e.is_surface()).count() as u64;

        ForkOutcome::Ok(Box::new(LoadedSession {
            header: fresh_header,
            entries: copied_entries,
            max_persisted_seq: max_copied_seq,
            skipped_events: 0,
        }))
    }
}

enum ForkOutcome {
    Ok(Box<LoadedSession>),
    CallerErr(PersistenceError),
    StorageErr(PersistenceError),
}

fn write_new_file_atomic(path: &Path, bytes: &[u8]) -> PersistenceResult<Option<FileStamp>> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| PersistenceError::InvalidArgument("invalid session file path".into()))?;
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tmp_path = path.with_file_name(format!(
        ".{file_name}.{}.{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let write = || -> std::io::Result<Option<FileStamp>> {
        let mut file = std::fs::File::create_new(&tmp_path)?;
        file.write_all(bytes)?;
        file.flush()?;
        let stamp = FileStamp::from_metadata(&file.metadata()?).ok();
        drop(file);
        std::fs::rename(&tmp_path, path)?;
        Ok(stamp)
    };
    write()
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp_path);
        })
        .map_err(Into::into)
}

fn append_bytes(
    path: &Path,
    buf: &[u8],
    expected: Option<FileStamp>,
) -> PersistenceResult<Option<FileStamp>> {
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .append(true)
        .open(path)?;
    let before = file.metadata()?;
    let mut last = *b"\n";
    if before.len() > 0 {
        file.seek(SeekFrom::End(-1))?;
        file.read_exact(&mut last)?;
    }
    let bytes = if last[0] == b'\n' { &buf[1..] } else { buf };
    file.write_all(bytes)?;
    file.flush()?;
    let after = FileStamp::from_metadata(&file.metadata()?).ok();
    Ok(after.filter(|s| {
        expected.is_some()
            && expected == FileStamp::from_metadata(&before).ok()
            && s.file_size == before.len() + bytes.len() as u64
    }))
}

fn stops_batch_collection(cmd: &WriteCmd) -> bool {
    matches!(
        cmd,
        WriteCmd::Flush { .. }
            | WriteCmd::ReserveNew { .. }
            | WriteCmd::AcquireLock { .. }
            | WriteCmd::ReleaseLock { .. }
            | WriteCmd::DeleteSession { .. }
            | WriteCmd::ForkSession { .. }
            | WriteCmd::Shutdown(_)
    )
}

fn record_sticky_error(
    sticky_error: &mut Option<String>,
    last_error: &Mutex<Option<String>>,
    err: &PersistenceError,
) {
    let msg = err.to_string();
    *sticky_error = Some(msg.clone());
    *last_error.lock().unwrap() = Some(msg);
}

fn resolve_busy(
    write_res: PersistenceResult<()>,
    busy_errors: &mut HashSet<String>,
    session_id: Option<String>,
) -> PersistenceResult<()> {
    write_res?;
    if let Some(sid) = session_id
        && busy_errors.remove(&sid)
    {
        return Err(PersistenceError::SessionBusy(sid));
    }
    Ok(())
}

pub(crate) fn run_indexed_writer(
    index: Arc<DirectoryIndex>,
    sessions_dir: PathBuf,
    blobs: BlobStore,
    logger: Option<cordis::Logger>,
    rx: mpsc::Receiver<WriteCmd>,
    last_error: Arc<Mutex<Option<String>>>,
) {
    let mut buffer = Vec::new();
    let mut state = WriterState {
        index,
        sessions_dir,
        blobs,
        logger,
        pending: HashMap::new(),
        materialized: HashMap::new(),
        leases: HashMap::new(),
    };
    let mut sticky_error: Option<String> = None;
    let mut busy_errors: HashSet<String> = HashSet::new();

    let mut writes = Vec::with_capacity(MAX_BATCH_COMMANDS);
    while let Ok(first) = rx.recv() {
        writes.clear();
        let mut tail_action = None;
        let batch = std::iter::once(first)
            .chain(rx.try_iter())
            .take(MAX_BATCH_COMMANDS);
        for cmd in batch {
            if stops_batch_collection(&cmd) {
                tail_action = Some(cmd);
                break;
            }
            writes.push(cmd);
        }

        let write_res = if let Some(ref err_msg) = sticky_error {
            Err(PersistenceError::Backend(err_msg.clone()))
        } else if writes.is_empty() {
            Ok(())
        } else {
            let mut batch_res = Ok(());
            for group in writes.chunk_by(|a, b| {
                a.append_target().is_some() && a.append_target() == b.append_target()
            }) {
                if let Some(target) = group[0].append_target()
                    && busy_errors.contains(target)
                {
                    continue;
                }
                let res = match &group[0] {
                    WriteCmd::CreateSession(header) => state.apply_create_session(header.clone()),
                    cmd => state.apply_group(cmd.append_target().unwrap(), group, &mut buffer),
                };
                if let Err(err) = res {
                    if let PersistenceError::SessionBusy(ref sid) = err {
                        busy_errors.insert(sid.clone());
                        continue;
                    }
                    record_sticky_error(&mut sticky_error, &last_error, &err);
                    batch_res = Err(err);
                    break;
                }
            }
            batch_res
        };

        if let Some(action) = tail_action {
            match action {
                WriteCmd::ReserveNew { id, reply } => {
                    let result = resolve_busy(write_res, &mut busy_errors, Some(id.clone()))
                        .and_then(|()| {
                            if state.pending.contains_key(&id) || state.leases.contains_key(&id) {
                                return Err(PersistenceError::SessionBusy(id));
                            }
                            // Empty sessions have no JSONL yet. Hold the lease across
                            // the existence check and the deferred first write.
                            let lease = SessionWriteLease::acquire(&state.sessions_dir, &id)?;
                            if let Some((_, summary, _)) = state.index.find(
                                &state.sessions_dir,
                                state.blobs.blobs_dir(),
                                &id,
                            )? {
                                return Ok(Some(summary.header));
                            }
                            state.leases.insert(id, lease);
                            Ok(None)
                        });
                    let _ = reply.send(result);
                }
                WriteCmd::ForkSession {
                    from_id,
                    up_to_seq,
                    new_header,
                    reply,
                } => {
                    let res = resolve_busy(write_res, &mut busy_errors, Some(from_id.clone()))
                        .and_then(
                            |()| match state.exec_fork(&from_id, up_to_seq, &new_header) {
                                ForkOutcome::Ok(loaded) => Ok(*loaded),
                                ForkOutcome::CallerErr(err) => Err(err),
                                ForkOutcome::StorageErr(err) => {
                                    record_sticky_error(&mut sticky_error, &last_error, &err);
                                    Err(err)
                                }
                            },
                        );
                    let _ = reply.send(res);
                }
                WriteCmd::Shutdown(reply) => {
                    state.index.save_dirty();
                    let _ = reply.send(write_res);
                    break;
                }
                WriteCmd::Flush { session_id, reply } => {
                    reply.send(resolve_busy(write_res, &mut busy_errors, session_id));
                }
                WriteCmd::AcquireLock { session_id, reply } => {
                    let result =
                        resolve_busy(write_res, &mut busy_errors, Some(session_id.clone()))
                            .and_then(|()| {
                                let held = state.leases.contains_key(&session_id);
                                state.ensure_lease(&session_id)?;
                                Ok(!held)
                            });
                    let _ = reply.send(result);
                }
                WriteCmd::ReleaseLock { session_id, reply } => {
                    state.pending.remove(&session_id);
                    state.leases.remove(&session_id);
                    state.materialized.remove(&session_id);
                    let _ = reply.send(resolve_busy(write_res, &mut busy_errors, Some(session_id)));
                }
                WriteCmd::DeleteSession { session_id, reply } => {
                    let res = resolve_busy(write_res, &mut busy_errors, Some(session_id.clone()))
                        .and_then(|()| {
                            let had_pending = state.pending.remove(&session_id).is_some();
                            state.leases.remove(&session_id);
                            state.materialized.remove(&session_id);
                            let paths = state.index.paths(
                                &state.sessions_dir,
                                state.blobs.blobs_dir(),
                                &session_id,
                            )?;
                            let mut deleted = had_pending;
                            for path in paths {
                                match std::fs::remove_file(&path) {
                                    Ok(()) => deleted = true,
                                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                                    Err(err) => return Err(err.into()),
                                }
                                let file_name =
                                    path.file_name().unwrap_or_default().to_string_lossy();
                                for suffix in ["offsets-v1", "offsets-v2", "offsets-v3"] {
                                    let offsets =
                                        path.with_file_name(format!("{file_name}.{suffix}"));
                                    let _ = std::fs::remove_file(offsets);
                                }
                                state.index.forget_file(&path);
                            }
                            let lock_path = state
                                .sessions_dir
                                .join(crate::lease::LOCKS_DIR_NAME)
                                .join(format!("{session_id}.lock"));
                            let _ = std::fs::remove_file(lock_path);
                            Ok(deleted)
                        });
                    let _ = reply.send(res);
                }
                _ => unreachable!("write commands are handled in groups"),
            }
        }
    }
}
