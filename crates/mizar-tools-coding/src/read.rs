//! `read` 工具：按行分页流式读取文件（支持 `offset` 与 `limit`，输出 `<line>\t<text>` 行号，限制单行字符数与总输出上限）。

use std::collections::VecDeque;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use mizar_image::{MAX_IMAGE_INPUT_BYTES, process_image_bytes, sniff_image_format};
use mizar_session::{SegmentDetail, SessionStore};
use mizar_tools::truncate::{
    DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES, READ_MAX_LINE_CHARS, TruncatedBy, Utf8Chunks,
    format_size, truncate_head, truncate_line,
};
use mizar_tools::{ToolAnnotations, ToolDefinition, ToolExecutionMode, ToolOutput};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncSeekExt, BufReader};

use crate::path_utils::resolve_read_path_with_extra;

async fn read_image(
    reader: BufReader<tokio::fs::File>,
    path: &str,
    file_size: u64,
) -> Result<ToolOutput, cordis::BoxError> {
    let size_error = || format!("Image exceeds the 32 MiB input limit: {path}");
    if file_size > MAX_IMAGE_INPUT_BYTES as u64 {
        return Err(size_error().into());
    }
    let mut bytes = Vec::new();
    reader
        .take(MAX_IMAGE_INPUT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() > MAX_IMAGE_INPUT_BYTES {
        return Err(size_error().into());
    }
    let image = tokio::task::spawn_blocking(move || process_image_bytes(&bytes)).await??;
    let mut text = format!(
        "{path}: {}×{} ({})",
        image.original_width, image.original_height, image.attachment.media_type
    );
    if let Some(changes) = image.marker_suffix() {
        text.push_str(&format!(" · {changes}"));
    }
    let metadata = json!({
        "path": path,
        "media_type": image.attachment.media_type,
        "width": image.attachment.width,
        "height": image.attachment.height,
        "original_width": image.original_width,
        "original_height": image.original_height,
    });
    Ok(ToolOutput::text(text)
        .with_structured(metadata)
        .with_images(vec![image.attachment]))
}

const STRIDE: usize = 256;
const MAX_CHECKPOINTS: usize = 64 * 1024;
const MAX_CACHED_FILES: usize = 32;

#[derive(PartialEq, Eq)]
struct FileVersion {
    path: PathBuf,
    size: u64,
    modified: SystemTime,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

impl FileVersion {
    fn new(path: &Path, meta: &std::fs::Metadata) -> Option<Self> {
        if !meta.is_file() || meta.len() == 0 {
            return None;
        }
        Some(Self {
            path: path.to_owned(),
            size: meta.len(),
            modified: meta.modified().ok()?,
            #[cfg(unix)]
            identity: {
                use std::os::unix::fs::MetadataExt;
                (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec())
            },
        })
    }
}

struct LineIndex {
    // Entry i is the start of 1-based line 1 + STRIDE * i.
    offsets: Vec<u64>,
    total_lines: usize,
    complete: bool,
}

static INDEXES: Mutex<VecDeque<(FileVersion, Arc<LineIndex>)>> = Mutex::new(VecDeque::new());

pub(crate) async fn invalidate_index(path: &Path) {
    let canonical = tokio::fs::canonicalize(path)
        .await
        .unwrap_or_else(|_| path.to_owned());
    INDEXES
        .lock()
        .unwrap()
        .retain(|(key, _)| key.path != canonical);
}

impl LineIndex {
    fn record_line(&mut self, line: usize, position: u64) {
        if line <= self.total_lines {
            return;
        }
        self.total_lines = line;
        if line.is_multiple_of(STRIDE) && self.offsets.len() < MAX_CHECKPOINTS {
            self.offsets.push(position);
        }
    }
}

#[derive(Default)]
struct Page {
    lines: Vec<String>,
    bytes: usize,
    line_truncated: bool,
}

impl Page {
    fn push_line(&mut self, line: usize, raw: &str) {
        let clean = raw.strip_suffix('\r').unwrap_or(raw);
        let (short, capped) = truncate_line(clean, READ_MAX_LINE_CHARS);
        self.line_truncated |= capped;
        let numbered = format!("{line}\t{short}");
        self.bytes += numbered.len() + 1;
        self.lines.push(numbered);
    }
}

async fn scan_page(
    reader: &mut BufReader<tokio::fs::File>,
    path: &Path,
    offset: usize,
    limit: Option<usize>,
    cached: Option<&LineIndex>,
    progressive: bool,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<(Page, LineIndex), cordis::BoxError> {
    let cap = limit.unwrap_or(usize::MAX).min(DEFAULT_MAX_LINES + 1);
    let mut page = Page::default();
    // 大文件按需延长稀疏行号索引；已完成的索引只读，不复制检查点。
    let mut index = LineIndex {
        offsets: cached
            .filter(|c| !c.complete)
            .map_or_else(|| vec![0], |c| c.offsets.clone()),
        total_lines: cached.map_or(0, |c| c.total_lines),
        complete: cached.is_some_and(|c| c.complete),
    };
    let mut position = 0;
    let mut line = 1;
    if let Some(known) = cached {
        let checkpoint = ((offset - 1) / STRIDE).min(known.offsets.len() - 1);
        position = known.offsets[checkpoint];
        if position != 0 {
            reader.seek(SeekFrom::Start(position)).await?;
        }
        line += checkpoint * STRIDE;
    }
    let mut prefix = String::new();
    let mut retained = 0;
    let mut utf8 = Utf8Chunks::default();
    let mut unfinished = false;
    let invalid = |_| format!("File is not valid UTF-8 text: {}", path.display());
    loop {
        if cancel.is_cancelled() {
            return Err("Operation aborted".into());
        }
        let room = page.lines.len() < cap && page.bytes <= DEFAULT_MAX_BYTES + 4096;
        if index.complete && (!room || offset > index.total_lines) {
            break;
        }
        let buf = reader.fill_buf().await?;
        if buf.is_empty() {
            index.complete = true;
            if unfinished {
                if room && line >= offset {
                    utf8.finish().map_err(invalid)?;
                    page.push_line(line, &prefix);
                }
                index.record_line(line, position);
            }
            break;
        }

        // 缓冲区中还有至少一个字节，证明下页存在；无需为一个精确总数继续扫描到 EOF。
        if progressive && !room {
            break;
        }
        // 在同一块读缓冲内同步消费全部完整行，避免按行反复触发 async fill_buf 状态机。
        let mut cursor = 0usize;
        while cursor < buf.len() {
            let room = page.lines.len() < cap && page.bytes <= DEFAULT_MAX_BYTES + 4096;
            if (progressive || index.complete) && !room {
                break;
            }
            let rem = &buf[cursor..];
            let lf = rem.iter().position(|&b| b == b'\n');
            let bytes = &rem[..lf.unwrap_or(rem.len())];
            if line == 1
                && position < 512
                && bytes.iter().take(512 - position as usize).any(|&b| b == 0)
            {
                return Err(format!("Cannot read binary file as text: {}", path.display()).into());
            }
            let selected = room && line >= offset;
            if selected {
                utf8.push(bytes, |text| {
                    for ch in text.chars().take((READ_MAX_LINE_CHARS + 2) - retained) {
                        prefix.push(ch);
                        retained += 1;
                    }
                })
                .map_err(invalid)?;
            }
            let consumed = bytes.len() + usize::from(lf.is_some());
            cursor += consumed;
            position += consumed as u64;
            if lf.is_some() {
                unfinished = false;
                if selected {
                    utf8.finish().map_err(invalid)?;
                    page.push_line(line, &prefix);
                    prefix.clear();
                    retained = 0;
                }
                index.record_line(line, position);
                line += 1;
            } else {
                unfinished = true;
            }
        }
        reader.consume(cursor);
    }

    Ok((page, index))
}

async fn indexed_page(
    mut reader: BufReader<tokio::fs::File>,
    path: &Path,
    before: Option<FileVersion>,
    offset: usize,
    limit: Option<usize>,
    exact_total: bool,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<(Page, Option<usize>), cordis::BoxError> {
    let cached = before.as_ref().and_then(|key| {
        INDEXES
            .lock()
            .unwrap()
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, index)| index.clone())
    });
    let progressive = !exact_total && before.as_ref().is_some_and(|key| key.size > 1024 * 1024);
    let scanned = scan_page(
        &mut reader,
        path,
        offset,
        limit,
        cached.as_deref(),
        progressive,
        cancel,
    )
    .await;
    if let Some(key) = before {
        if FileVersion::new(&key.path, &reader.get_ref().metadata().await?).as_ref() != Some(&key) {
            reader.seek(SeekFrom::Start(0)).await?;
            let (page, index) =
                scan_page(&mut reader, path, offset, limit, None, progressive, cancel).await?;
            return Ok((page, index.complete.then_some(index.total_lines)));
        }
        let (page, index) = scanned?;
        let total = index.complete.then_some(index.total_lines);
        if cached.as_ref().is_none_or(|old| {
            !old.complete && (index.complete || index.total_lines > old.total_lines)
        }) {
            let mut entries = INDEXES.lock().unwrap();
            if !entries
                .iter()
                .any(|(k, old)| *k == key && (old.complete || old.total_lines > index.total_lines))
            {
                entries.retain(|(old, _)| old.path != key.path);
                if entries.len() == MAX_CACHED_FILES {
                    entries.pop_front();
                }
                entries.push_back((key, Arc::new(index)));
            }
        }
        return Ok((page, total));
    }
    let (page, index) = scanned?;
    Ok((page, Some(index.total_lines)))
}

fn parse_session_uri(raw_rest: &str) -> Result<(Option<String>, SegmentDetail), String> {
    // 支持 `session://current#seg-001?detail=tools` 与 `session://current?detail=tools#seg-001` 两种写法。
    let (before_hash, hash_part) = match raw_rest.split_once('#') {
        Some((head, tail)) => (head, Some(tail)),
        None => (raw_rest, None),
    };
    let (host, query_before) = match before_hash.split_once('?') {
        Some((h, q)) => (h, Some(q)),
        None => (before_hash, None),
    };
    let host = host.trim_end_matches('/');
    if host != "current" {
        return Err(format!(
            "Unsupported session URI host '{host}': only 'session://current' is allowed"
        ));
    }
    let (fragment, query_after) = match hash_part {
        Some(tail) => match tail.split_once('?') {
            Some((f, q)) => (Some(f), Some(q)),
            None => (Some(tail), None),
        },
        None => (None, None),
    };
    let mut detail = SegmentDetail::Default;
    for query in [query_before, query_after].into_iter().flatten() {
        for pair in query.split('&').filter(|s| !s.is_empty()) {
            if let Some((key, val)) = pair.split_once('=')
                && key == "detail"
            {
                detail = match val {
                    "" | "default" => SegmentDetail::Default,
                    "tools" => SegmentDetail::Tools,
                    "full" => SegmentDetail::Full,
                    other => {
                        return Err(format!(
                            "Invalid session URI detail='{other}': expected default, tools, or full"
                        ));
                    }
                };
            }
        }
    }
    let target = fragment
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "index")
        .map(ToOwned::to_owned);
    Ok((target, detail))
}

pub type SessionsSlot = Arc<Mutex<Option<Arc<SessionStore>>>>;

fn read_session_uri(
    raw_path: &str,
    raw_rest: &str,
    offset: usize,
    limit: Option<usize>,
    call_ctx: &mizar_tools::ToolCallContext,
    sessions_slot: Option<&SessionsSlot>,
) -> Result<ToolOutput, cordis::BoxError> {
    let (segment_id, detail) = parse_session_uri(raw_rest)?;
    let session_id = call_ctx
        .session_id()
        .ok_or("session://current requires an active session context")?;
    let sessions = sessions_slot
        .and_then(|slot| slot.lock().unwrap_or_else(|e| e.into_inner()).clone())
        .ok_or("session service unavailable")?;
    let session = sessions
        .get(session_id)
        .ok_or_else(|| format!("active session '{session_id}' not found"))?;

    let content = match segment_id {
        None => session.render_segment_index(),
        Some(ref id) => session.read_segment(id, detail)?,
    };

    let all_lines: Vec<&str> = content.lines().collect();
    let total_lines = all_lines.len();
    if total_lines == 0 {
        let empty_meta = json!({
            "path": raw_path,
            "start_line": 1,
            "end_line": 0,
            "total_lines": 0,
            "has_more": false,
            "truncated": false,
        });
        return Ok(ToolOutput::text("(empty session view)")
            .with_structured(empty_meta.clone())
            .with_details(empty_meta));
    }
    if offset > total_lines {
        return Err(format!(
            "Offset {offset} is beyond end of session view ({total_lines} lines total)"
        )
        .into());
    }

    let start_idx = offset.saturating_sub(1);
    let end_idx = limit
        .map(|l| start_idx.saturating_add(l).min(total_lines))
        .unwrap_or(total_lines);
    let mut numbered = Vec::with_capacity(end_idx - start_idx);
    for (idx, line) in all_lines[start_idx..end_idx].iter().enumerate() {
        numbered.push(format!("{}\t{}", offset + idx, line));
    }
    let joined = numbered.join("\n");
    let truncation = truncate_head(&joined, DEFAULT_MAX_LINES, DEFAULT_MAX_BYTES);
    let (output_text, truncated, end_line, next_offset) = if truncation.truncated {
        let end_line = offset + truncation.output_lines.saturating_sub(1);
        let next = end_line + 1;
        let mut text = truncation.content;
        text.push_str(&format!(
            "\n\n[Showing lines {offset}-{end_line} of {total_lines}. Use offset={next} to continue.]"
        ));
        (text, true, end_line, Some(next))
    } else if end_idx < total_lines {
        let end_line = end_idx;
        let next = end_line + 1;
        let mut text = truncation.content;
        text.push_str(&format!(
            "\n\n[Showing lines {offset}-{end_line} of {total_lines}. Use offset={next} to continue.]"
        ));
        (text, true, end_line, Some(next))
    } else {
        let end_line = offset + truncation.output_lines.saturating_sub(1);
        (truncation.content, false, end_line, None)
    };

    let meta_json = json!({
        "path": raw_path,
        "start_line": offset,
        "end_line": end_line,
        "total_lines": total_lines,
        "has_more": next_offset.is_some(),
        "truncated": truncated,
        "next_offset": next_offset,
    });
    Ok(ToolOutput::text(output_text)
        .with_structured(meta_json.clone())
        .with_details(meta_json))
}

pub fn create_read_tool(cwd: PathBuf, restrict_to_workspace: bool) -> ToolDefinition {
    create_read_tool_with_sessions(cwd, restrict_to_workspace, None)
}

pub fn create_read_tool_with_sessions(
    cwd: PathBuf,
    restrict_to_workspace: bool,
    sessions_slot: Option<SessionsSlot>,
) -> ToolDefinition {
    ToolDefinition::async_rich_tool(
        "read",
        format!(
            "Read a PNG, JPEG, WebP or GIF image, or a text file with 1-indexed `<line>\\t<text>` line numbers. Text output is truncated to {} lines, {}KB, or {} chars per line (whichever is reached first). Use offset and limit to paginate text files.",
            DEFAULT_MAX_LINES,
            DEFAULT_MAX_BYTES / 1024,
            READ_MAX_LINE_CHARS
        ),
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Path to the file to read (relative or absolute), or session://current#index / session://current#<segment-id>[?detail=tools|full]" },
                "offset": { "type": "integer", "minimum": 1, "description": "1-indexed line number to start reading from" },
                "limit": { "type": "integer", "minimum": 1, "description": "Maximum number of lines to read" },
                "exact_total": { "type":"boolean", "description":"Scan to EOF for an exact total_lines on large files (slower). Otherwise follow next_offset while has_more is true." }
            },
            "required": ["path"]
        }),
        move |args, call_ctx| {
            let cwd = cwd.clone();
            let sessions_slot = sessions_slot.clone();
            async move {
                let raw_path = args
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or("Missing required parameter: path")?;
                let offset = args
                    .get("offset")
                    .and_then(Value::as_u64)
                    .map(|v| usize::try_from(v.max(1)).unwrap_or(usize::MAX))
                    .unwrap_or(1);
                let limit = args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .map(|v| usize::try_from(v.max(1)).unwrap_or(usize::MAX));

                if call_ctx.cancel.is_cancelled() {
                    return Err("Operation aborted".into());
                }

                if let Some(rest) = raw_path.strip_prefix("session://") {
                    return read_session_uri(
                        raw_path,
                        rest,
                        offset,
                        limit,
                        &call_ctx,
                        sessions_slot.as_ref(),
                    );
                }

                let (eff_cwd, eff_restrict, extra_dirs) =
                    call_ctx.resolve_workspace(&cwd, restrict_to_workspace);
                let target =
                    resolve_read_path_with_extra(&eff_cwd, raw_path, eff_restrict, &extra_dirs)
                        .await
                        .map_err(|e| -> cordis::BoxError { e.into() })?;

                let meta = tokio::fs::metadata(&target).await.map_err(|e| {
                    if e.kind() == std::io::ErrorKind::NotFound {
                        format!("File not found: {}", target.display())
                    } else {
                        e.to_string()
                    }
                })?;
                if meta.is_dir() {
                    return Err(
                        format!("Path is a directory, not a file: {}", target.display()).into(),
                    );
                }

                let file = tokio::fs::File::open(&target).await?;
                let file_meta = file.metadata().await?;
                let canonical = tokio::fs::canonicalize(&target).await.unwrap_or_else(|_| target.clone());
                let version = FileVersion::new(&canonical, &file_meta);
                let mut reader = BufReader::with_capacity(64 * 1024, file);
                if sniff_image_format(reader.fill_buf().await?).is_some() {
                    return read_image(reader, raw_path, file_meta.len()).await;
                }
                let exact_total = args.get("exact_total").and_then(Value::as_bool).unwrap_or(false);
                let (page, total_lines) = indexed_page(reader, &target, version, offset, limit, exact_total, &call_ctx.cancel).await?;
                let selected_lines = page.lines;
                let any_line_truncated = page.line_truncated;

                if total_lines == Some(0) {
                    let empty_meta = json!({
                        "path": raw_path,
                        "start_line": 1,
                        "end_line": 0,
                        "total_lines": 0,
                        "has_more": false,
                        "truncated": false,
                    });
                    return Ok(ToolOutput::text("(empty file)")
                        .with_structured(empty_meta.clone())
                        .with_details(empty_meta));
                }

                if let Some(total_lines) = total_lines && offset > total_lines {
                    return Err(format!(
                        "Offset {offset} is beyond end of file ({total_lines} lines total)"
                    )
                    .into());
                }

                let of_total = total_lines.map_or_else(String::new, |n| format!(" of {n}"));
                let selected_joined = selected_lines.join("\n");
                let truncation =
                    truncate_head(&selected_joined, DEFAULT_MAX_LINES, DEFAULT_MAX_BYTES);

                let (mut output_text, truncated, end_line, next_offset) =
                    if truncation.first_line_exceeds_limit {
                        let first_line_bytes =
                            selected_lines.first().map(|l| l.len()).unwrap_or(0);
                        let msg = format!(
                            "[Line {} is {}, exceeding {} limit. Use bash (e.g. `sed -n '{}p' {} | head -c 4096`) to inspect it.]",
                            offset,
                            format_size(first_line_bytes),
                            format_size(DEFAULT_MAX_BYTES),
                            offset,
                            raw_path
                        );
                        (msg, true, offset, Some(offset + 1))
                    } else if truncation.truncated {
                        let shown = truncation.output_lines;
                        let end_line = offset + shown.saturating_sub(1);
                        let next = end_line + 1;
                        let mut text = truncation.content;
                        match truncation.truncated_by {
                            Some(TruncatedBy::Bytes) => {
                                text.push_str(&format!(
                                    "\n\n[Showing lines {offset}-{end_line}{of_total} ({} limit). Use offset={next} to continue.]",
                                    format_size(DEFAULT_MAX_BYTES)
                                ));
                            }
                            _ => {
                                text.push_str(&format!(
                                    "\n\n[Showing lines {offset}-{end_line}{of_total}. Use offset={next} to continue.]"
                                ));
                            }
                        }
                        (text, true, end_line, Some(next))
                    } else if let Some(lim) = limit
                        && total_lines.is_none_or(|n| offset + selected_lines.len().saturating_sub(1) < n)
                    {
                        let end_line = offset + selected_lines.len().saturating_sub(1);
                        let next = end_line + 1;
                        let remaining = total_lines.map_or_else(|| "more lines".to_owned(), |n| format!("{} more lines", n-end_line));
                        let mut text = truncation.content;
                        text.push_str(&format!(
                            "\n\n[Showing lines {offset}-{end_line}{of_total} ({remaining}, limit={lim}). Use offset={next} to continue.]"
                        ));
                        (text, true, end_line, Some(next))
                    } else {
                        let end_line = offset + truncation.output_lines.saturating_sub(1);
                        (truncation.content, false, end_line, None)
                    };

                if any_line_truncated {
                    output_text.push_str(&format!(
                        "\n[Some lines exceeded {READ_MAX_LINE_CHARS} chars and were truncated.]"
                    ));
                }

                let truncated = truncated || any_line_truncated;
                let mut meta_json = json!({
                    "path": raw_path,
                    "start_line": offset,
                    "end_line": end_line,
                    "has_more": next_offset.is_some(),
                    "truncated": truncated,
                    "line_truncated": any_line_truncated,
                    "next_offset": next_offset,
                });

                if let Some(total) = total_lines {meta_json["total_lines"] = json!(total);}
                Ok(ToolOutput::text(output_text)
                    .with_structured(meta_json.clone())
                    .with_details(meta_json))
            }
        },
    )
    .with_execution_mode(ToolExecutionMode::Parallel)
    .with_annotations(ToolAnnotations {
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
    })
    .with_output_schema(json!({
        "type": "object",
        "properties": {
            "path": { "type": "string" },
            "media_type": { "type": "string" },
            "width": { "type": "integer" },
            "height": { "type": "integer" },
            "original_width": { "type": "integer" },
            "original_height": { "type": "integer" },
            "start_line": { "type": "integer" },
            "end_line": { "type": "integer" },
            "total_lines": { "type": "integer" },
            "has_more": { "type": "boolean" },
            "truncated": { "type": "boolean" },
            "line_truncated": { "type": "boolean" },
            "next_offset": { "type": ["integer", "null"] }
        }
    }))
    .with_prompt_snippet("Read images or inspect text files with line numbers, offset and limit")
    .with_prompt_guidelines(vec!["Use read to examine files instead of cat or sed.".into()])
}
