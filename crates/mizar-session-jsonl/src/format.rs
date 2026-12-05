//! 宽容单会话 JSONL 文件格式、按 `cwd` 分桶的路径编解码与恢复扫描。

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Component, Path, PathBuf};

use chrono::DateTime;
use mizar_session::{
    CwdPatch, LoadedSession, PersistenceError, PersistenceResult, SESSION_FORMAT_VERSION,
    SessionEntry, SessionEvent, SessionHeader, SessionHeaderPatch, SessionListQuery,
    SessionSelection, TitlePatch, TitleSource, TitleSourcePatch,
};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::blob::{BlobStore, sha256_hex};

const MAX_BUCKET_BYTES: usize = 120;
const GLOBAL_BUCKET: &str = "_global";

pub fn validate_session_id(session_id: &str) -> PersistenceResult<()> {
    if session_id.trim().is_empty()
        || session_id == "."
        || session_id.contains('/')
        || session_id.contains('\\')
        || session_id.contains("..")
        || session_id.contains('\0')
    {
        return Err(PersistenceError::InvalidArgument(format!(
            "invalid session id \"{session_id}\""
        )));
    }
    Ok(())
}

pub fn canonicalize_cwd(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    match std::fs::canonicalize(trimmed) {
        Ok(canon) => normalize_path_text(&canon.to_string_lossy()),
        Err(_) => normalize_lexical_path(trimmed),
    }
}

fn normalize_path_text(raw: &str) -> String {
    let stripped = raw.strip_prefix(r"\\?\").unwrap_or(raw);
    if stripped == "/" || (stripped.len() == 3 && stripped.ends_with(":\\")) {
        return stripped.to_string();
    }
    stripped.trim_end_matches(['/', '\\']).to_string()
}

fn normalize_lexical_path(raw: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut prefix_root = String::new();
    for comp in Path::new(raw).components() {
        match comp {
            Component::Prefix(p) => prefix_root.push_str(&p.as_os_str().to_string_lossy()),
            Component::RootDir => prefix_root.push('/'),
            Component::CurDir => {}
            Component::ParentDir => {
                if !parts.is_empty() && parts.last().map(String::as_str) != Some("..") {
                    parts.pop();
                } else if prefix_root.is_empty() {
                    parts.push("..".to_string());
                }
            }
            Component::Normal(seg) => parts.push(seg.to_string_lossy().into_owned()),
        }
    }
    if prefix_root.is_empty() {
        if parts.is_empty() {
            raw.to_string()
        } else {
            parts.join("/")
        }
    } else if parts.is_empty() {
        prefix_root
    } else {
        format!("{prefix_root}{}", parts.join("/"))
    }
}

/// 基于 canonicalize 后的 `cwd` 构造稳定且路径安全的目录桶名。
pub fn encode_cwd_bucket(cwd: Option<&str>) -> String {
    let Some(raw) = cwd.map(str::trim).filter(|s| !s.is_empty()) else {
        return GLOBAL_BUCKET.to_string();
    };
    let canon = canonicalize_cwd(raw);
    if canon.is_empty() {
        return GLOBAL_BUCKET.to_string();
    }

    let mut sanitized = String::with_capacity(canon.len());
    for ch in canon.chars() {
        if matches!(ch, '/' | '\\' | ':' | '\0') || ch.is_ascii_control() {
            sanitized.push('-');
        } else {
            sanitized.push(ch);
        }
    }
    while sanitized.contains("..") {
        sanitized = sanitized.replace("..", "__");
    }
    if sanitized == GLOBAL_BUCKET || sanitized == "." || sanitized.is_empty() {
        return format!("_cwd-{}", &sha256_hex(canon.as_bytes())[..16]);
    }

    if sanitized.len() > MAX_BUCKET_BYTES {
        let budget = MAX_BUCKET_BYTES - 1 - 16;
        let mut end = 0usize;
        for (idx, ch) in sanitized.char_indices() {
            let next = idx + ch.len_utf8();
            if next > budget {
                break;
            }
            end = next;
        }
        let prefix = sanitized[..end].trim_end_matches('-');
        let prefix = if prefix.is_empty() { "_cwd" } else { prefix };
        format!("{prefix}-{}", &sha256_hex(canon.as_bytes())[..16])
    } else {
        sanitized
    }
}

pub fn session_file_name(created_at_ms: u128, session_id: &str) -> String {
    let secs = i64::try_from(created_at_ms / 1_000).unwrap_or(0);
    let nanos = ((created_at_ms % 1_000) * 1_000_000) as u32;
    let dt = DateTime::from_timestamp(secs, nanos).unwrap_or(DateTime::UNIX_EPOCH);
    format!("{}_{session_id}.jsonl", dt.format("%Y%m%dT%H%M%SZ"))
}

pub fn session_file_path(
    sessions_dir: &Path,
    header: &SessionHeader,
) -> PersistenceResult<PathBuf> {
    validate_session_id(&header.id)?;
    let bucket = encode_cwd_bucket(header.cwd.as_deref());
    let file_name = session_file_name(header.created_at_ms, &header.id);
    Ok(sessions_dir.join(bucket).join(file_name))
}

fn is_utc_stamp(bytes: &[u8]) -> bool {
    bytes.len() == 16
        && bytes[..8].iter().all(u8::is_ascii_digit)
        && bytes[8] == b'T'
        && bytes[9..15].iter().all(u8::is_ascii_digit)
        && bytes[15] == b'Z'
}

pub(crate) fn matches_session_file(file_name: &str, target_id: &str) -> bool {
    let Some(stem) = file_name.strip_suffix(".jsonl") else {
        return false;
    };
    if stem.len() > 17 && stem.as_bytes()[16] == b'_' && is_utc_stamp(&stem.as_bytes()[..16]) {
        return &stem[17..] == target_id;
    }
    stem == target_id
}

fn deserialize_tolerant_format_version<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: Deserializer<'de>,
{
    let val = Option::<Value>::deserialize(deserializer)?;
    let version = val
        .as_ref()
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(SESSION_FORMAT_VERSION);
    Ok(version)
}

fn deserialize_double_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

fn deserialize_tolerant_title_source<'de, D>(
    deserializer: D,
) -> Result<Option<TitleSource>, D::Error>
where
    D: Deserializer<'de>,
{
    let val = Option::<Value>::deserialize(deserializer)?;
    Ok(val
        .as_ref()
        .and_then(Value::as_str)
        .and_then(TitleSource::parse))
}

fn deserialize_tolerant_title_source_patch<'de, D>(
    deserializer: D,
) -> Result<Option<Option<TitleSource>>, D::Error>
where
    D: Deserializer<'de>,
{
    let val = Value::deserialize(deserializer)?;
    if val.is_null() {
        return Ok(Some(None));
    }
    match val.as_str().and_then(TitleSource::parse) {
        Some(ts) => Ok(Some(Some(ts))),
        None => Ok(None),
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionLineOut<'a> {
    record: &'static str,
    id: &'a str,
    format_version: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    cwd: &'a Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: &'a Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    title_source: &'a Option<TitleSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_id: &'a Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fork_seq: &'a Option<u64>,
    created_at_ms: u128,
    updated_at_ms: u128,
    event_count: u64,
    surface_count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    compacted_up_to_seq: &'a Option<u64>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct SessionLineIn {
    id: String,
    #[serde(deserialize_with = "deserialize_tolerant_format_version")]
    format_version: u32,
    cwd: Option<String>,
    title: Option<String>,
    #[serde(deserialize_with = "deserialize_tolerant_title_source")]
    title_source: Option<TitleSource>,
    parent_id: Option<String>,
    fork_seq: Option<u64>,
    created_at_ms: u128,
    updated_at_ms: u128,
    event_count: u64,
    surface_count: u64,
    compacted_up_to_seq: Option<u64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct EntryLineOut<'a> {
    record: &'static str,
    seq: u64,
    ts: u128,
    event: &'a SessionEvent,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HeaderPatchLineOut<'a> {
    record: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    cwd: Option<Option<&'a str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<Option<&'a str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    title_source: Option<Option<TitleSource>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    updated_at_ms: Option<u128>,
    #[serde(skip_serializing_if = "Option::is_none")]
    compacted_up_to_seq: Option<u64>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct HeaderPatchLineIn {
    #[serde(deserialize_with = "deserialize_double_option")]
    cwd: Option<Option<String>>,
    #[serde(deserialize_with = "deserialize_double_option")]
    title: Option<Option<String>>,
    #[serde(deserialize_with = "deserialize_tolerant_title_source_patch")]
    title_source: Option<Option<TitleSource>>,
    updated_at_ms: Option<u128>,
    compacted_up_to_seq: Option<u64>,
}

fn session_header_line(header: &SessionHeader) -> SessionLineOut<'_> {
    SessionLineOut {
        record: "session",
        id: &header.id,
        format_version: header.format_version,
        cwd: &header.cwd,
        title: &header.title,
        title_source: &header.title_source,
        parent_id: &header.parent_id,
        fork_seq: &header.fork_seq,
        created_at_ms: header.created_at_ms,
        updated_at_ms: header.updated_at_ms,
        // 首行写 0 计数，由读取端按实际 `entry` 行数累加还原，避免 append-only 模式重写首行
        event_count: 0,
        surface_count: 0,
        compacted_up_to_seq: &header.compacted_up_to_seq,
    }
}

pub fn serialize_session_header_line(header: &SessionHeader) -> PersistenceResult<String> {
    Ok(serde_json::to_string(&session_header_line(header))?)
}

pub(crate) fn push_header(buf: &mut Vec<u8>, header: &SessionHeader) -> PersistenceResult<()> {
    serde_json::to_writer(&mut *buf, &session_header_line(header))?;
    buf.push(b'\n');
    Ok(())
}

pub fn serialize_entry_line(entry: &SessionEntry, blobs: &BlobStore) -> PersistenceResult<String> {
    let event = blobs.externalize_event(&entry.event)?;
    Ok(serde_json::to_string(&EntryLineOut {
        record: "entry",
        seq: entry.seq,
        ts: entry.ts,
        event: &event,
    })?)
}

pub(crate) fn push_entry(
    buf: &mut Vec<u8>,
    entry: &SessionEntry,
    blobs: &BlobStore,
) -> PersistenceResult<()> {
    let event = blobs.externalize_event(&entry.event)?;
    serde_json::to_writer(
        &mut *buf,
        &EntryLineOut {
            record: "entry",
            seq: entry.seq,
            ts: entry.ts,
            event: &event,
        },
    )?;
    buf.push(b'\n');
    Ok(())
}

pub fn serialize_header_patch_line(
    patch: &SessionHeaderPatch,
) -> PersistenceResult<Option<String>> {
    Ok(header_patch_line(patch)
        .map(|line| serde_json::to_string(&line))
        .transpose()?)
}

pub(crate) fn push_patch(buf: &mut Vec<u8>, patch: &SessionHeaderPatch) -> PersistenceResult<()> {
    if let Some(line) = header_patch_line(patch) {
        serde_json::to_writer(&mut *buf, &line)?;
        buf.push(b'\n');
    }
    Ok(())
}

fn header_patch_line(patch: &SessionHeaderPatch) -> Option<HeaderPatchLineOut<'_>> {
    let cwd = match &patch.cwd {
        CwdPatch::Keep => None,
        CwdPatch::Set(v) => Some(Some(v.as_str())),
        CwdPatch::Clear => Some(None),
    };
    let title = match &patch.title {
        TitlePatch::Keep => None,
        TitlePatch::Set(v) => Some(Some(v.as_str())),
        TitlePatch::Clear => Some(None),
    };
    let title_source = match patch.title_source {
        TitleSourcePatch::Keep => None,
        TitleSourcePatch::Set(s) => Some(Some(s)),
        TitleSourcePatch::Clear => Some(None),
    };
    if cwd.is_none()
        && title.is_none()
        && title_source.is_none()
        && patch.updated_at_ms.is_none()
        && patch.compacted_up_to_seq.is_none()
    {
        return None;
    }
    Some(HeaderPatchLineOut {
        record: "header-patch",
        cwd,
        title,
        title_source,
        updated_at_ms: patch.updated_at_ms,
        compacted_up_to_seq: patch.compacted_up_to_seq,
    })
}

pub fn apply_header_patch(header: &mut SessionHeader, patch: &SessionHeaderPatch) {
    match &patch.cwd {
        CwdPatch::Keep => {}
        CwdPatch::Set(v) => header.cwd = Some(v.clone()),
        CwdPatch::Clear => header.cwd = None,
    }
    match &patch.title {
        TitlePatch::Keep => {}
        TitlePatch::Set(v) => header.title = Some(v.clone()),
        TitlePatch::Clear => header.title = None,
    }
    match patch.title_source {
        TitleSourcePatch::Keep => {}
        TitleSourcePatch::Set(s) => header.title_source = Some(s),
        TitleSourcePatch::Clear => header.title_source = None,
    }
    if let Some(ts) = patch.updated_at_ms {
        header.updated_at_ms = header.updated_at_ms.max(ts);
    }
    if let Some(seq) = patch.compacted_up_to_seq {
        header.compacted_up_to_seq =
            Some(header.compacted_up_to_seq.map_or(seq, |prev| prev.max(seq)));
    }
}

fn parse_u128_value(val: &Value) -> Option<u128> {
    if let Some(v) = val.as_u64() {
        return Some(u128::from(v));
    }
    serde_json::from_value::<u128>(val.clone()).ok()
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
enum SeqRecord {
    Entry,
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct SeqEnvelope {
    record: SeqRecord,
    seq: Option<u64>,
    #[serde(rename = "event", default)]
    _event: serde::de::IgnoredAny,
}

pub fn read_session_seqs(path: &Path) -> PersistenceResult<HashSet<u64>> {
    let file = File::open(path)?;
    let mut reader = BufReader::new(file);
    let mut raw_buf = Vec::new();
    let mut seqs = HashSet::new();
    loop {
        raw_buf.clear();
        if reader.read_until(b'\n', &mut raw_buf)? == 0 {
            break;
        }
        let Ok(line) = std::str::from_utf8(&raw_buf) else {
            continue;
        };
        let trimmed = line.trim().trim_start_matches('\u{FEFF}');
        if trimmed.is_empty() {
            continue;
        }
        let seq = match serde_json::from_str::<SeqEnvelope>(trimmed) {
            Ok(SeqEnvelope {
                record: SeqRecord::Entry,
                seq,
                ..
            }) => seq,
            Ok(_) => None,
            Err(_) => {
                // The tolerant reader uses the last value for duplicate envelope keys.
                serde_json::from_str::<Value>(trimmed).ok().and_then(|row| {
                    row.get("seq")?
                        .as_u64()
                        .filter(|_| row["record"] == "entry")
                })
            }
        };
        if let Some(seq) = seq {
            seqs.insert(seq);
        }
    }
    Ok(seqs)
}

pub fn read_session_file(
    path: &Path,
    blobs: Option<&BlobStore>,
    logger: Option<&cordis::Logger>,
    load_entries: bool,
) -> PersistenceResult<Option<LoadedSession>> {
    Ok(scan_session_file(path, blobs, logger, load_entries, None)?.map(|(loaded, _)| loaded))
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct FileSummary {
    pub header: SessionHeader,
    pub latest_selection: Option<(u64, SessionSelection)>,
    // 旧首行可能声明比实际行数更大的计数，后续追加仍须按两者最大值还原。
    counted_events: u64,
    counted_surface: u64,
}

impl FileSummary {
    pub fn new(mut header: SessionHeader) -> Self {
        header.event_count = 0;
        header.surface_count = 0;
        Self {
            header,
            latest_selection: None,
            counted_events: 0,
            counted_surface: 0,
        }
    }

    pub fn append(&mut self, entry: &SessionEntry) {
        self.counted_events += 1;
        self.counted_surface += u64::from(entry.is_surface());
        self.header.event_count = self.header.event_count.max(self.counted_events);
        self.header.surface_count = self.header.surface_count.max(self.counted_surface);
        self.header.updated_at_ms = self.header.updated_at_ms.max(entry.ts);
        if let SessionEvent::Compaction { first_kept_seq, .. } = entry.event {
            self.header.compacted_up_to_seq =
                self.header.compacted_up_to_seq.max(Some(first_kept_seq));
        }
        if let Some(selection) = entry.event.as_selection()
            && self
                .latest_selection
                .as_ref()
                .is_none_or(|(seq, _)| *seq < entry.seq)
        {
            self.latest_selection = Some((entry.seq, selection));
        }
    }
}

pub(crate) fn scan_session_file(
    path: &Path,
    blobs: Option<&BlobStore>,
    logger: Option<&cordis::Logger>,
    load_entries: bool,
    up_to_seq: Option<u64>,
) -> PersistenceResult<Option<(LoadedSession, FileSummary)>> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    let mut reader = BufReader::new(file);
    let mut raw_buf = Vec::new();

    let mut blob_cache = HashMap::new();
    let mut latest_selection = None;
    let mut header: Option<SessionHeader> = None;
    let mut patches: Vec<HeaderPatchLineIn> = Vec::new();
    let mut entries = Vec::new();
    let mut seen_seqs = HashSet::new();
    let mut max_persisted_seq: Option<u64> = None;
    let mut skipped_events = 0usize;
    let mut counted_events = 0u64;
    let mut counted_surface = 0u64;
    let mut observed_max_ts = 0u128;
    let mut observed_compacted: Option<u64> = None;

    loop {
        raw_buf.clear();
        // 按字节读行，避免崩溃截断的半个 UTF-8 序列中断整文件恢复
        if reader.read_until(b'\n', &mut raw_buf)? == 0 {
            break;
        }
        let Ok(line) = std::str::from_utf8(&raw_buf) else {
            continue;
        };
        let trimmed = line.trim().trim_start_matches('\u{FEFF}');
        if trimmed.is_empty() {
            continue;
        }
        if let Some(limit) = up_to_seq
            && let Ok(SeqEnvelope {
                record: SeqRecord::Entry,
                seq: Some(seq),
                ..
            }) = serde_json::from_str(trimmed)
            && seq > limit
        {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(record) = val.get("record").and_then(Value::as_str) else {
            continue;
        };

        match record {
            "session" => {
                if header.is_none()
                    && let Ok(rec) = serde_json::from_value::<SessionLineIn>(val)
                    && !rec.id.trim().is_empty()
                    && validate_session_id(&rec.id).is_ok()
                {
                    header = Some(SessionHeader {
                        id: rec.id,
                        format_version: rec.format_version,
                        cwd: rec.cwd,
                        title: rec.title,
                        title_source: rec.title_source,
                        parent_id: rec.parent_id,
                        fork_seq: rec.fork_seq,
                        created_at_ms: rec.created_at_ms,
                        updated_at_ms: rec.updated_at_ms,
                        event_count: rec.event_count,
                        surface_count: rec.surface_count,
                        compacted_up_to_seq: rec.compacted_up_to_seq,
                    });
                }
            }
            "entry" => {
                let Some(seq) = val.get("seq").and_then(Value::as_u64) else {
                    continue;
                };
                if up_to_seq.is_some_and(|limit| seq > limit) {
                    continue;
                }
                max_persisted_seq = Some(max_persisted_seq.map_or(seq, |m| m.max(seq)));
                let ts = val.get("ts").and_then(parse_u128_value).unwrap_or(0);
                observed_max_ts = observed_max_ts.max(ts);
                if !seen_seqs.insert(seq) {
                    continue;
                }
                let ev_val = match val {
                    Value::Object(mut map) => map.remove("event"),
                    _ => None,
                };
                match ev_val.and_then(|v| serde_json::from_value::<SessionEvent>(v).ok()) {
                    Some(mut event) => {
                        counted_events += 1;
                        if event.is_surface() {
                            counted_surface += 1;
                        }
                        if let SessionEvent::Compaction { first_kept_seq, .. } = &event {
                            observed_compacted = Some(
                                observed_compacted
                                    .map_or(*first_kept_seq, |p| p.max(*first_kept_seq)),
                            );
                        }
                        if let Some(selection) = event.as_selection()
                            && latest_selection
                                .as_ref()
                                .is_none_or(|(prev, _)| seq > *prev)
                        {
                            latest_selection = Some((seq, selection));
                        }
                        if load_entries {
                            if let Some(store) = blobs {
                                store.resolve_images(&mut event, logger, &mut blob_cache, true);
                            }
                            entries.push(SessionEntry { seq, event, ts });
                        }
                    }
                    None => {
                        if load_entries {
                            skipped_events += 1;
                        } else {
                            counted_events += 1;
                        }
                    }
                }
            }
            "header-patch" => {
                if let Ok(patch) = serde_json::from_value::<HeaderPatchLineIn>(val) {
                    patches.push(patch);
                }
            }
            _ => {}
        }
    }

    let Some(mut header) = header else {
        return Ok(None);
    };

    for patch in patches {
        if let Some(cwd) = patch.cwd {
            header.cwd = cwd;
        }
        if let Some(title) = patch.title {
            header.title = title;
        }
        if let Some(title_source) = patch.title_source {
            header.title_source = title_source;
        }
        if let Some(ts) = patch.updated_at_ms {
            observed_max_ts = observed_max_ts.max(ts);
        }
        if let Some(seq) = patch.compacted_up_to_seq {
            observed_compacted = Some(observed_compacted.map_or(seq, |p| p.max(seq)));
        }
    }

    header.updated_at_ms = header.updated_at_ms.max(observed_max_ts);
    header.event_count = header.event_count.max(counted_events);
    header.surface_count = header.surface_count.max(counted_surface);
    header.compacted_up_to_seq = match (header.compacted_up_to_seq, observed_compacted) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };

    if load_entries {
        entries.sort_by_key(|e| e.seq);
    }

    let summary = FileSummary {
        header: header.clone(),
        latest_selection,
        counted_events,
        counted_surface,
    };
    Ok(Some((
        LoadedSession {
            header,
            entries,
            max_persisted_seq,
            skipped_events,
        },
        summary,
    )))
}

pub fn find_session_file(
    sessions_dir: &Path,
    blobs_dir: &Path,
    session_id: &str,
) -> PersistenceResult<Option<PathBuf>> {
    Ok(crate::index::DirectoryIndex::default()
        .find(sessions_dir, blobs_dir, session_id)?
        .map(|(path, _, _)| path))
}

pub fn list_sessions_in_dir(
    sessions_dir: &Path,
    blobs_dir: &Path,
    query: &SessionListQuery,
) -> PersistenceResult<Vec<SessionHeader>> {
    crate::index::DirectoryIndex::default().list(sessions_dir, blobs_dir, query)
}
