use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Component, Path, PathBuf};

use chrono::DateTime;
use mizar_llm_types::sha256_hex;
use mizar_session::{
    CwdPatch, LoadedSession, PersistenceError, PersistenceResult, SESSION_FORMAT_VERSION,
    SegmentMeta, SessionEntry, SessionEvent, SessionHeader, SessionHeaderPatch, SessionSelection,
    TitlePatch, TitleSource, TitleSourcePatch,
};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::blob::BlobStore;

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
    if raw.is_empty() {
        return String::new();
    }
    match std::fs::canonicalize(raw) {
        Ok(canon) => normalize_path_text(&canon.to_string_lossy()),
        Err(_) => normalize_lexical_path(raw),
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

pub fn encode_cwd_bucket(cwd: Option<&str>) -> String {
    let Some(raw) = cwd.filter(|s| !s.is_empty()) else {
        return GLOBAL_BUCKET.to_string();
    };
    let canon = canonicalize_cwd(raw);
    if canon.is_empty() {
        return GLOBAL_BUCKET.to_string();
    }

    let mut sanitized: String = canon
        .chars()
        .map(|ch| {
            if matches!(ch, '/' | '\\' | ':' | '\0') || ch.is_ascii_control() {
                '-'
            } else {
                ch
            }
        })
        .collect();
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

pub(crate) fn session_file_id(file_name: &str) -> Option<&str> {
    let stem = file_name.strip_suffix(".jsonl")?;
    if stem.len() > 17 && stem.as_bytes()[16] == b'_' && is_utc_stamp(&stem.as_bytes()[..16]) {
        return Some(&stem[17..]);
    }
    Some(stem)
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
    #[serde(skip_serializing_if = "Option::is_none")]
    owner_session_id: &'a Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    root_session_id: &'a Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    delegation: &'a Option<mizar_session::delegation::Delegation>,
    created_at_ms: u128,
    updated_at_ms: u128,
    event_count: u64,
    surface_count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    sealed_up_to_seq: &'a Option<u64>,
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
    owner_session_id: Option<String>,
    root_session_id: Option<String>,
    delegation: Option<mizar_session::delegation::Delegation>,
    created_at_ms: u128,
    updated_at_ms: u128,
    event_count: u64,
    surface_count: u64,
    sealed_up_to_seq: Option<u64>,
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
    sealed_up_to_seq: Option<u64>,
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
    sealed_up_to_seq: Option<u64>,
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
        owner_session_id: &header.owner_session_id,
        root_session_id: &header.root_session_id,
        delegation: &header.delegation,
        created_at_ms: header.created_at_ms,
        updated_at_ms: header.updated_at_ms,
        event_count: 0,
        surface_count: 0,
        sealed_up_to_seq: &header.sealed_up_to_seq,
    }
}

fn push_json_line<T: Serialize>(buf: &mut Vec<u8>, value: &T) -> PersistenceResult<()> {
    serde_json::to_writer(&mut *buf, value)?;
    buf.push(b'\n');
    Ok(())
}

pub(crate) fn push_header(buf: &mut Vec<u8>, header: &SessionHeader) -> PersistenceResult<()> {
    push_json_line(buf, &session_header_line(header))
}

pub(crate) fn push_entry(
    buf: &mut Vec<u8>,
    entry: &SessionEntry,
    blobs: &BlobStore,
) -> PersistenceResult<()> {
    let event = blobs.externalize_event(&entry.event)?;
    push_json_line(
        buf,
        &EntryLineOut {
            record: "entry",
            seq: entry.seq,
            ts: entry.ts,
            event: &event,
        },
    )
}

pub(crate) fn push_patch(buf: &mut Vec<u8>, patch: &SessionHeaderPatch) -> PersistenceResult<()> {
    if let Some(line) = header_patch_line(patch) {
        push_json_line(buf, &line)?;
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
        && patch.sealed_up_to_seq.is_none()
    {
        return None;
    }
    Some(HeaderPatchLineOut {
        record: "header-patch",
        cwd,
        title,
        title_source,
        updated_at_ms: patch.updated_at_ms,
        sealed_up_to_seq: patch.sealed_up_to_seq,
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
    header.sealed_up_to_seq = header.sealed_up_to_seq.max(patch.sealed_up_to_seq);
}

pub(crate) fn parse_u128_value(val: &Value) -> Option<u128> {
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

fn for_each_jsonl_line(file: File, mut visit: impl FnMut(u64, &str)) -> std::io::Result<()> {
    let mut reader = BufReader::new(file);
    let mut raw_buf = Vec::new();
    let mut offset = 0u64;
    loop {
        raw_buf.clear();
        if reader.read_until(b'\n', &mut raw_buf)? == 0 {
            break;
        }
        let start = offset;
        offset += raw_buf.len() as u64;
        let Ok(line) = std::str::from_utf8(&raw_buf) else {
            continue;
        };
        let trimmed = line.trim().trim_start_matches('\u{FEFF}');
        if !trimmed.is_empty() {
            visit(start, trimmed);
        }
    }
    Ok(())
}

pub fn read_session_seqs(path: &Path) -> PersistenceResult<HashSet<u64>> {
    let file = File::open(path)?;
    let mut seqs = HashSet::new();
    for_each_jsonl_line(file, |_, trimmed| {
        let seq = match serde_json::from_str::<SeqEnvelope>(trimmed) {
            Ok(SeqEnvelope {
                record: SeqRecord::Entry,
                seq,
                ..
            }) => seq,
            Ok(_) => None,
            Err(_) => serde_json::from_str::<Value>(trimmed).ok().and_then(|row| {
                row.get("seq")?
                    .as_u64()
                    .filter(|_| row["record"] == "entry")
            }),
        };
        if let Some(seq) = seq {
            seqs.insert(seq);
        }
    })?;
    Ok(seqs)
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct FileSummary {
    pub header: SessionHeader,
    pub latest_selection: Option<(u64, SessionSelection)>,
    #[serde(default)]
    pub last_turn_seq: u64,
    counted_events: u64,
    counted_surface: u64,
}

impl FileSummary {
    pub fn new(mut header: SessionHeader) -> Self {
        header.event_count = 0;
        header.surface_count = 0;
        header.last_turn_reason = None;
        Self {
            header,
            latest_selection: None,
            last_turn_seq: 0,
            counted_events: 0,
            counted_surface: 0,
        }
    }

    pub fn append(&mut self, entry: &SessionEntry) {
        if entry.seq > self.last_turn_seq && self.header.observe_turn(&entry.event) {
            self.last_turn_seq = entry.seq;
        }
        self.counted_events += 1;
        self.counted_surface += u64::from(entry.is_surface());
        self.header.event_count = self.header.event_count.max(self.counted_events);
        self.header.surface_count = self.header.surface_count.max(self.counted_surface);
        self.header.updated_at_ms = self.header.updated_at_ms.max(entry.ts);
        if let SessionEvent::Handoff { first_kept_seq, .. } = entry.event {
            self.header.sealed_up_to_seq = self.header.sealed_up_to_seq.max(Some(first_kept_seq));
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

// v0.2.x also wrote format v1. Keep the original row intact and supply only the
// metadata absent from a compaction; the remaining fields use the Handoff schema.
pub(crate) fn decode_event(
    mut value: Value,
    seq: u64,
    segment_start: u64,
) -> serde_json::Result<SessionEvent> {
    if value.get("type").and_then(Value::as_str) == Some("compaction")
        && let Some(first) = value["first_kept_seq"].as_u64()
        && (segment_start..=seq).contains(&first)
    {
        let end = first.saturating_sub(1);
        value["type"] = Value::from("handoff");
        value["meta"] = serde_json::to_value(SegmentMeta {
            id: format!("seg-legacy-{seq}"),
            title: "Legacy compaction".to_owned(),
            seq_start: segment_start.min(end),
            seq_end: end,
            ..Default::default()
        })?;
    }
    serde_json::from_value(value)
}

pub(crate) fn scan_session_file(
    path: &Path,
    blobs: Option<&BlobStore>,
    logger: Option<&cordis::Logger>,
    load_entries: bool,
    up_to_seq: Option<u64>,
) -> PersistenceResult<Option<(LoadedSession, FileSummary)>> {
    scan_with_offsets(path, blobs, logger, load_entries, up_to_seq, None)
}

pub(crate) fn scan_with_offsets(
    path: &Path,
    blobs: Option<&BlobStore>,
    logger: Option<&cordis::Logger>,
    load_entries: bool,
    up_to_seq: Option<u64>,
    mut offsets: Option<&mut crate::history::Offsets>,
) -> PersistenceResult<Option<(LoadedSession, FileSummary)>> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };

    let mut blob_cache = HashMap::new();
    let mut latest_selection = None;
    let mut last_turn_seq = 0;
    let mut header: Option<SessionHeader> = None;
    let mut patches: Vec<HeaderPatchLineIn> = Vec::new();
    let mut entries = Vec::new();
    let mut legacy = Vec::new();
    let mut seen_seqs = HashSet::new();
    let mut max_persisted_seq: Option<u64> = None;
    let mut skipped_events = 0usize;
    let mut counted_events = 0u64;
    let mut counted_surface = 0u64;
    let mut observed_max_ts = 0u128;
    let mut observed_compacted: Option<u64> = None;

    for_each_jsonl_line(file, |offset, trimmed| {
        if let Some(limit) = up_to_seq
            && let Ok(SeqEnvelope {
                record: SeqRecord::Entry,
                seq: Some(seq),
                ..
            }) = serde_json::from_str(trimmed)
            && seq > limit
        {
            return;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            return;
        };
        let Some(record) = val.get("record").and_then(Value::as_str) else {
            return;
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
                        owner_session_id: rec.owner_session_id,
                        root_session_id: rec.root_session_id,
                        delegation: rec.delegation,
                        last_turn_reason: None,
                        created_at_ms: rec.created_at_ms,
                        updated_at_ms: rec.updated_at_ms,
                        event_count: rec.event_count,
                        surface_count: rec.surface_count,
                        sealed_up_to_seq: rec.sealed_up_to_seq,
                    });
                }
            }
            "entry" => {
                let Some(seq) = val.get("seq").and_then(Value::as_u64) else {
                    return;
                };
                if up_to_seq.is_some_and(|limit| seq > limit) {
                    return;
                }
                max_persisted_seq = max_persisted_seq.max(Some(seq));
                let ts = val.get("ts").and_then(parse_u128_value).unwrap_or(0);
                observed_max_ts = observed_max_ts.max(ts);
                if !seen_seqs.insert(seq) {
                    return;
                }
                let ev_val = match val {
                    Value::Object(mut map) => map.remove("event"),
                    _ => None,
                };
                let event = match ev_val {
                    Some(v) if v["type"] == "compaction" => {
                        legacy.push((seq, offset, ts, v));
                        return;
                    }
                    Some(v) => serde_json::from_value::<SessionEvent>(v).ok(),
                    None => None,
                };
                match event {
                    Some(mut event) => {
                        counted_events += 1;
                        if event.is_surface() {
                            counted_surface += 1;
                        }
                        if let SessionEvent::Handoff { first_kept_seq, .. } = &event {
                            observed_compacted = observed_compacted.max(Some(*first_kept_seq));
                        }
                        if seq > last_turn_seq
                            && let Some(header) = &mut header
                            && header.observe_turn(&event)
                        {
                            last_turn_seq = seq;
                        }
                        if let Some(selection) = event.as_selection()
                            && latest_selection
                                .as_ref()
                                .is_none_or(|(prev, _)| seq > *prev)
                        {
                            latest_selection = Some((seq, selection));
                        }
                        if let Some(index) = offsets.as_deref_mut() {
                            index.observe(seq, offset, &event);
                        } else if load_entries {
                            if let Some(store) = blobs {
                                store.resolve_images(&mut event, logger, &mut blob_cache, true);
                            }
                            entries.push(SessionEntry { seq, event, ts });
                        }
                    }
                    None => skipped_events += 1,
                }
            }
            "header-patch" => {
                if let Ok(patch) = serde_json::from_value::<HeaderPatchLineIn>(val) {
                    patches.push(patch);
                }
            }
            _ => {}
        }
    })?;

    let Some(mut header) = header else {
        return Ok(None);
    };

    // Rows can arrive out of sequence. Each old checkpoint seals only the
    // portion between the previous retained tail and its own first retained entry.
    legacy.sort_unstable_by_key(|row| row.0);
    let mut start = 1;
    for (seq, offset, ts, value) in legacy {
        // Legacy header hints cannot establish a boundary without a readable summary.
        let Ok(event) = decode_event(value, seq, start) else {
            skipped_events += 1;
            continue;
        };
        if let SessionEvent::Handoff { first_kept_seq, .. } = &event {
            start = *first_kept_seq;
            observed_compacted = observed_compacted.max(Some(start));
        }
        counted_events += 1;
        counted_surface += 1;
        if let Some(index) = offsets.as_deref_mut() {
            index.observe(seq, offset, &event);
        } else if load_entries {
            entries.push(SessionEntry { seq, event, ts });
        }
    }

    // Directory scans count persisted rows. Full loads report undecodable rows separately.
    if !load_entries {
        counted_events += skipped_events as u64;
        skipped_events = 0;
    }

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
        observed_compacted = observed_compacted.max(patch.sealed_up_to_seq);
    }

    header.updated_at_ms = header.updated_at_ms.max(observed_max_ts);
    header.event_count = header.event_count.max(counted_events);
    header.surface_count = header.surface_count.max(counted_surface);
    header.sealed_up_to_seq = header.sealed_up_to_seq.max(observed_compacted);

    if load_entries {
        entries.sort_by_key(|e| e.seq);
    }

    let summary = FileSummary {
        header: header.clone(),
        latest_selection,
        last_turn_seq,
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
