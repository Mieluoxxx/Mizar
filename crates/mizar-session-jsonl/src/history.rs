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
    HistoryPage, PersistenceError, PersistenceResult, SegmentMeta, SessionEntry, SessionEvent,
    SessionHeader, history_page_slice, project_history_page_with_segments,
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
    #[serde(skip)]
    segments_by_seq: Vec<(u64, SegmentMeta)>,
    pruned: HashMap<u64, (u64, String)>,
}

impl Offsets {
    pub fn observe(&mut self, seq: u64, offset: u64, event: &SessionEvent) {
        match event {
            SessionEvent::Handoff {
                meta,
                first_kept_seq,
                ..
            } => {
                self.segments_by_seq.push((seq, meta.clone()));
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
            _ if event.is_surface() => self.rows.push((seq, offset)),
            _ => {}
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
        let bytes = fs::read(path.with_extension("jsonl.offsets-v2")).ok()?;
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
            && fs::rename(&temp, path.with_extension("jsonl.offsets-v2")).is_ok()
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

    pub fn read(
        &self,
        path: &Path,
        store: &JsonlSessionPersistence,
        id: &str,
        before: Option<u64>,
        limit: Option<usize>,
        version: Option<&str>,
    ) -> PersistenceResult<Option<ArchivedHistory>> {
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
                    offsets.rows.sort_unstable_by_key(|&(seq, _)| seq);
                    offsets
                        .segments_by_seq
                        .sort_unstable_by_key(|(seq, _)| *seq);
                    offsets.segments = offsets
                        .segments_by_seq
                        .drain(..)
                        .map(|(_, meta)| meta)
                        .collect();
                    if let Some((seq, offset, first)) = offsets.checkpoint.take() {
                        let cut = offsets.rows.partition_point(|r| r.0 < first);
                        offsets.rows.splice(..cut, [(seq, offset)]);
                    }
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
            let res =
                ArchivedHistory::read(snapshot.header.clone(), snapshot.last_seq, version, || {
                    snapshot.offsets.page(path, store, before, limit)
                });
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
}
