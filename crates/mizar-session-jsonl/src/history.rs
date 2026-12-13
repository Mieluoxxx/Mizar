//! 归档会话的轻量分页目录：仅缓存可见行偏移，不缓存正文和图片。不同会话独立建索引。
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use mizar_llm_types::sha256_hex;
use mizar_session::persistence::ArchivedHistory;
use mizar_session::{
    HistoryPage, PersistenceError, PersistenceResult, SegmentDetail, SegmentMeta,
    SegmentReadRecord, SessionEntry, SessionEvent, SessionHeader, history_page_slice,
    project_history_page_with_segments, read_segment_record_from_entries,
};
use serde_json::Value;

use crate::JsonlSessionPersistence;
use crate::format::{parse_u128_value, scan_with_offsets};
use crate::index::FileStamp;

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Offsets {
    rows: Vec<(u64, u64)>,
    #[serde(skip)]
    checkpoint: Option<(u64, u64, u64)>,
    #[serde(default)]
    segments: Vec<SegmentMeta>,
    /// 每个已封存章节对应的 `(segment_id, handoff_seq, handoff_offset)`，供冷读直接 seek。
    #[serde(default)]
    handoff_rows: Vec<(String, u64, u64)>,
    /// 落在已封存章节范围内的可渲染事件 `(seq, byte_offset)`，按 `seq` 升序排列。
    #[serde(default)]
    archived_rows: Vec<(u64, u64)>,
    #[serde(skip)]
    segments_by_seq: Vec<(u64, u64, SegmentMeta)>,
    #[serde(skip)]
    segment_candidates: Vec<(u64, u64)>,
    pruned: HashMap<u64, (u64, String)>,
}

fn is_segment_transcript_event(event: &SessionEvent) -> bool {
    matches!(
        event,
        SessionEvent::User { .. }
            | SessionEvent::ContextNotice { .. }
            | SessionEvent::Assistant { .. }
            | SessionEvent::ToolResult { .. }
            | SessionEvent::BashExecution {
                exclude_from_context: false,
                ..
            }
    )
}

impl Offsets {
    pub fn observe(&mut self, seq: u64, offset: u64, event: &SessionEvent) {
        match event {
            SessionEvent::Handoff {
                meta,
                first_kept_seq,
                ..
            } => {
                self.segments_by_seq.push((seq, offset, meta.clone()));
                if self.checkpoint.is_none_or(|(last, ..)| seq > last) {
                    self.checkpoint = Some((seq, offset, *first_kept_seq));
                }
            }
            SessionEvent::ToolResultPrune { pruned } => {
                for item in pruned {
                    if self
                        .pruned
                        .get(&item.target_seq)
                        .is_none_or(|(last, _)| seq >= *last)
                    {
                        self.pruned
                            .insert(item.target_seq, (seq, item.replacement.clone()));
                    }
                }
            }
            _ => {
                if is_segment_transcript_event(event) {
                    self.segment_candidates.push((seq, offset));
                }
                if event.is_surface() {
                    self.rows.push((seq, offset));
                }
            }
        }
    }

    fn finalize(&mut self) {
        self.rows.sort_unstable_by_key(|&(seq, _)| seq);
        self.segments_by_seq
            .sort_unstable_by_key(|(seq, _, _)| *seq);
        self.segments.reserve(self.segments_by_seq.len());
        self.handoff_rows.reserve(self.segments_by_seq.len());
        for (seq, offset, meta) in self.segments_by_seq.drain(..) {
            self.handoff_rows.push((meta.id.clone(), seq, offset));
            self.segments.push(meta);
        }
        if !self.segments.is_empty() {
            let segments = &self.segments;
            self.archived_rows = self
                .segment_candidates
                .drain(..)
                .filter(|&(seq, _)| {
                    segments
                        .iter()
                        .any(|m| seq >= m.seq_start && seq <= m.seq_end)
                })
                .collect();
            self.archived_rows.sort_unstable_by_key(|&(seq, _)| seq);
        } else {
            self.segment_candidates.clear();
        }
        if let Some((seq, offset, first)) = self.checkpoint.take() {
            let cut = self.rows.partition_point(|r| r.0 < first);
            self.rows.splice(..cut, [(seq, offset)]);
        }
    }

    fn page(
        &self,
        path: &Path,
        store: &JsonlSessionPersistence,
        before: Option<u64>,
        limit: Option<usize>,
    ) -> PersistenceResult<HistoryPage> {
        let (selected, has_more) = history_page_slice(&self.rows, before, limit, |r| r.0);
        let mut entries = Vec::with_capacity(selected.len());
        let mut reader = BufReader::new(File::open(path)?);
        let mut line = String::new();
        let mut blobs = HashMap::new();
        let mut position = 0;
        for &(seq, offset) in selected {
            if position != offset {
                reader.seek(SeekFrom::Start(offset))?;
            }
            line.clear();
            position = offset + reader.read_line(&mut line)? as u64;
            let mut row: Value = serde_json::from_str(line.trim().trim_start_matches('\u{feff}'))?;
            if row["seq"].as_u64() != Some(seq) {
                return Err(PersistenceError::Backend("历史分页索引已失效".into()));
            }
            let ts = parse_u128_value(&row["ts"]).unwrap_or_default();
            let mut event: SessionEvent = serde_json::from_value(row["event"].take())?;
            if let SessionEvent::ToolResult {
                content, images, ..
            } = &mut event
                && let Some((_, replacement)) = self.pruned.get(&seq)
            {
                content.clone_from(replacement);
                images.clear();
            } else {
                store
                    .blobs
                    .resolve_images(&mut event, store.logger.as_ref(), &mut blobs, true);
            }
            entries.push(SessionEntry { seq, ts, event });
        }
        let mut page = project_history_page_with_segments(&entries, None, None, &self.segments);
        page.has_more = has_more;
        Ok(page)
    }

    fn read_segment(
        &self,
        path: &Path,
        segment_id: &str,
        detail: SegmentDetail,
    ) -> PersistenceResult<Result<SegmentReadRecord, String>> {
        let Some((meta, &(_, handoff_seq, handoff_offset))) = self
            .segments
            .iter()
            .find(|m| m.id == segment_id)
            .zip(self.handoff_rows.iter().find(|(id, _, _)| id == segment_id))
        else {
            let msg = if self.segments.is_empty() {
                format!(
                    "Unknown segment '{segment_id}': this session has no sealed handoff segments yet."
                )
            } else {
                let known: Vec<&str> = self.segments.iter().map(|m| m.id.as_str()).collect();
                format!(
                    "Unknown segment '{segment_id}'. Available segments: {}",
                    known.join(", ")
                )
            };
            return Ok(Err(msg));
        };

        let start = self.archived_rows.partition_point(|r| r.0 < meta.seq_start);
        let end = self.archived_rows.partition_point(|r| r.0 <= meta.seq_end);
        let range_rows = &self.archived_rows[start..end];

        let mut selected = Vec::with_capacity(range_rows.len() + 1);
        selected.extend_from_slice(range_rows);
        if !selected.iter().any(|&(seq, _)| seq == handoff_seq) {
            selected.push((handoff_seq, handoff_offset));
        }
        selected.sort_unstable_by_key(|&(seq, _)| seq);

        let mut entries = Vec::with_capacity(selected.len());
        let mut reader = BufReader::new(File::open(path)?);
        let mut line = String::new();
        let mut position = 0;
        for (seq, offset) in selected {
            if position != offset {
                reader.seek(SeekFrom::Start(offset))?;
            }
            line.clear();
            position = offset + reader.read_line(&mut line)? as u64;
            let mut row: Value = serde_json::from_str(line.trim().trim_start_matches('\u{feff}'))?;
            if row["seq"].as_u64() != Some(seq) {
                return Err(PersistenceError::Backend("历史章节索引已失效".into()));
            }
            let ts = parse_u128_value(&row["ts"]).unwrap_or_default();
            // 章节正文回读只展示图片附件数量，不读取/解码外置图片 blob。
            let event: SessionEvent = serde_json::from_value(row["event"].take())?;
            entries.push(SessionEntry { seq, ts, event });
        }

        Ok(read_segment_record_from_entries(
            &entries, segment_id, detail,
        ))
    }
}

#[derive(Serialize, Deserialize)]
struct Snapshot {
    stamp: FileStamp,
    header: SessionHeader,
    last_seq: u64,
    offsets: Offsets,
}

impl Snapshot {
    // 小会话不生成附属文件。大归档重启后也可以直接定位页面；JSONL 始终为事实来源。
    const DISK_THRESHOLD: u64 = 1024 * 1024;
    fn load(path: &Path, stamp: FileStamp, id: &str) -> Option<Self> {
        if stamp.file_size < Self::DISK_THRESHOLD {
            return None;
        }
        let bytes = fs::read(path.with_extension("jsonl.offsets-v3")).ok()?;
        // 对原始 JSON 字节校验，缺行、剪枝信息损坏或旧版无摘要时均回退到日志。
        let (digest, json) = bytes.split_at_checked(64)?;
        if digest != sha256_hex(json).as_bytes() {
            return None;
        }
        let snapshot: Self = serde_json::from_slice(json).ok()?;
        (snapshot.stamp == stamp && snapshot.header.id == id).then_some(snapshot)
    }

    fn save(&self, path: &Path) {
        if self.stamp.file_size < Self::DISK_THRESHOLD {
            return;
        }
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let temp = path.with_extension(format!(
            "offsets.{}.{}.tmp",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let Ok(json) = serde_json::to_vec(self) else {
            return;
        };
        let Ok(mut file) = File::create_new(&temp) else {
            return;
        };
        if file.write_all(sha256_hex(&json).as_bytes()).is_ok()
            && file.write_all(&json).is_ok()
            && fs::rename(&temp, path.with_extension("jsonl.offsets-v3")).is_ok()
        {
            return;
        }
        let _ = fs::remove_file(temp);
    }
}

type Slot = Arc<Mutex<Option<Arc<Snapshot>>>>;

#[derive(Default)]
pub(crate) struct HistoryCache(Mutex<VecDeque<(PathBuf, Slot)>>);

impl HistoryCache {
    fn slot(&self, path: &Path) -> Slot {
        let mut slots = self.0.lock().unwrap();
        let slot = slots
            .iter()
            .position(|(key, _)| key == path)
            .and_then(|pos| slots.remove(pos))
            .map(|(_, slot)| slot)
            .unwrap_or_default();
        slots.push_front((path.to_owned(), Arc::clone(&slot)));
        slots.truncate(8);
        slot
    }

    fn with_snapshot<T>(
        &self,
        path: &Path,
        id: &str,
        mut read: impl FnMut(&Snapshot) -> PersistenceResult<T>,
    ) -> PersistenceResult<Option<T>> {
        let slot = self.slot(path);
        // 与其他进程并发追加时，绝不把不同版本的行或头信息拼在一起。
        let mut rebuild = false;
        for _ in 0..3 {
            let mut cached = slot.lock().unwrap();
            let Some(stamp) = FileStamp::at(path) else {
                return Ok(None);
            };
            let snapshot =
                if let Some(hit) = cached.as_ref().filter(|s| !rebuild && s.stamp == stamp) {
                    Arc::clone(hit)
                } else if !rebuild && let Some(snapshot) = Snapshot::load(path, stamp, id) {
                    let snap = Arc::new(snapshot);
                    *cached = Some(Arc::clone(&snap));
                    snap
                } else {
                    let mut offsets = Offsets::default();
                    let Some((loaded, _)) =
                        scan_with_offsets(path, None, None, true, None, Some(&mut offsets))?
                    else {
                        return Ok(None);
                    };
                    if loaded.header.id != id {
                        return Ok(None);
                    }
                    if FileStamp::at(path) != Some(stamp) {
                        continue;
                    }
                    offsets.finalize();
                    let snap = Arc::new(Snapshot {
                        stamp,
                        header: loaded.header,
                        last_seq: loaded.max_persisted_seq.unwrap_or_default(),
                        offsets,
                    });
                    snap.save(path);
                    *cached = Some(Arc::clone(&snap));
                    snap
                };
            drop(cached);
            let res = read(&snapshot);
            if FileStamp::at(path) == Some(stamp) {
                if res.is_err() && !rebuild {
                    // 即使派生文件可解析，错误偏移也不能阻断原始 JSONL 的恢复。
                    rebuild = true;
                    continue;
                }
                return res.map(Some);
            }
        }
        Err(PersistenceError::Backend("历史会话正在更新，请重试".into()))
    }

    pub fn read(
        &self,
        path: &Path,
        store: &JsonlSessionPersistence,
        id: &str,
        before: Option<u64>,
        limit: Option<usize>,
        version: Option<&str>,
    ) -> PersistenceResult<Option<ArchivedHistory>> {
        self.with_snapshot(path, id, |snapshot| {
            ArchivedHistory::read(snapshot.header.clone(), snapshot.last_seq, version, || {
                snapshot.offsets.page(path, store, before, limit)
            })
        })
    }

    pub fn list_segments(
        &self,
        path: &Path,
        id: &str,
    ) -> PersistenceResult<Option<Vec<SegmentMeta>>> {
        self.with_snapshot(path, id, |snapshot| Ok(snapshot.offsets.segments.clone()))
    }

    pub fn read_segment(
        &self,
        path: &Path,
        id: &str,
        segment_id: &str,
        detail: SegmentDetail,
    ) -> PersistenceResult<Option<Result<SegmentReadRecord, String>>> {
        self.with_snapshot(path, id, |snapshot| {
            snapshot.offsets.read_segment(path, segment_id, detail)
        })
    }
}
