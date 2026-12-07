//! 输出截断与临时文件落盘工具（对齐 `pi` 的 `truncate.ts` 规则：2000 行 / 50KB 阈值，按 UTF-8 与行边界安全截断）。

use std::path::PathBuf;

pub const DEFAULT_MAX_LINES: usize = 2000;
pub const DEFAULT_MAX_BYTES: usize = 50 * 1024;
pub const GREP_MAX_LINE_LENGTH: usize = 500;
pub const BASH_MAX_LINES: usize = 400;
pub const BASH_MAX_BYTES: usize = 20 * 1024;
pub const BASH_MAX_LINE_BYTES: usize = 768;
pub const READ_MAX_LINE_CHARS: usize = 2000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TruncatedBy {
    Lines,
    Bytes,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TruncateResult {
    pub content: String,
    pub truncated: bool,
    pub truncated_by: Option<TruncatedBy>,
    pub total_lines: usize,
    pub total_bytes: usize,
    pub output_lines: usize,
    pub output_bytes: usize,
    pub last_line_partial: bool,
    pub first_line_exceeds_limit: bool,
}

pub fn format_size(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes}B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1}KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1}MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

/// 在不超过 `max_bytes` 的前提下返回合法 UTF-8 前缀切片。
pub fn slice_utf8_head(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// 在不超过 `max_bytes` 的前提下返回合法 UTF-8 后缀切片（用于超长末行截断）。
pub fn slice_utf8_tail(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut start = s.len().saturating_sub(max_bytes);
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

impl TruncateResult {
    fn unchanged(content: &str, total_lines: usize, total_bytes: usize) -> Self {
        Self {
            content: content.to_string(),
            truncated: false,
            truncated_by: None,
            total_lines,
            total_bytes,
            output_lines: total_lines,
            output_bytes: total_bytes,
            last_line_partial: false,
            first_line_exceeds_limit: false,
        }
    }
}

/// 头部截断：用于 `read` / `grep` / `find`。绝不在多字节 UTF-8 或普通行中间切断。
pub fn truncate_head(content: &str, max_lines: usize, max_bytes: usize) -> TruncateResult {
    let total_bytes = content.len();
    let lines: Vec<&str> = content.split('\n').collect();
    let total_lines = lines.len();

    if total_lines <= max_lines && total_bytes <= max_bytes {
        return TruncateResult::unchanged(content, total_lines, total_bytes);
    }

    if let Some(first) = lines.first()
        && first.len() > max_bytes
    {
        return TruncateResult {
            content: String::new(),
            truncated: true,
            truncated_by: Some(TruncatedBy::Bytes),
            total_lines,
            total_bytes,
            output_lines: 0,
            output_bytes: 0,
            last_line_partial: false,
            first_line_exceeds_limit: true,
        };
    }

    let mut out = Vec::new();
    let mut bytes_used = 0usize;
    let mut truncated_by = TruncatedBy::Lines;

    for (idx, line) in lines.iter().enumerate() {
        if idx >= max_lines {
            truncated_by = TruncatedBy::Lines;
            break;
        }
        let add_bytes = line.len() + usize::from(idx > 0);
        if bytes_used + add_bytes > max_bytes {
            truncated_by = TruncatedBy::Bytes;
            break;
        }
        out.push(*line);
        bytes_used += add_bytes;
    }

    let output_lines = out.len();
    let joined = out.join("\n");
    let output_bytes = joined.len();

    TruncateResult {
        content: joined,
        truncated: true,
        truncated_by: Some(truncated_by),
        total_lines,
        total_bytes,
        output_lines,
        output_bytes,
        last_line_partial: false,
        first_line_exceeds_limit: false,
    }
}

/// 尾部截断：用于 `bash` 等命令输出，保留最近输出；若最后一行本身超过 `max_bytes` 则保留其合法 UTF-8 尾部。
pub fn truncate_tail(content: &str, max_lines: usize, max_bytes: usize) -> TruncateResult {
    let total_bytes = content.len();
    let lines: Vec<&str> = content.split('\n').collect();
    let total_lines = lines.len();

    if total_lines <= max_lines && total_bytes <= max_bytes {
        return TruncateResult::unchanged(content, total_lines, total_bytes);
    }

    let mut selected: Vec<&str> = Vec::new();
    let mut bytes_used = 0usize;
    let mut truncated_by = TruncatedBy::Lines;
    let mut last_line_partial = false;

    for line in lines.iter().rev() {
        if selected.len() >= max_lines {
            truncated_by = TruncatedBy::Lines;
            break;
        }
        let add_bytes = line.len() + usize::from(!selected.is_empty());
        if bytes_used + add_bytes > max_bytes {
            truncated_by = TruncatedBy::Bytes;
            if selected.is_empty() {
                let tail = slice_utf8_tail(line, max_bytes);
                selected.push(tail);
                last_line_partial = true;
            }
            break;
        }
        selected.push(*line);
        bytes_used += add_bytes;
    }

    selected.reverse();
    let output_lines = selected.len();
    let joined = selected.join("\n");
    let output_bytes = joined.len();

    TruncateResult {
        content: joined,
        truncated: true,
        truncated_by: Some(truncated_by),
        total_lines,
        total_bytes,
        output_lines,
        output_bytes,
        last_line_partial,
        first_line_exceeds_limit: false,
    }
}

/// 截断单行过长文本（按字节数），保证输出总字节数不超过 `max_bytes` 且落在合法 UTF-8 边界。
pub fn truncate_line_bytes(line: &str, max_bytes: usize) -> (String, bool) {
    if line.len() <= max_bytes {
        return (line.to_string(), false);
    }
    const SUFFIX: &str = "... [truncated]";
    if max_bytes <= SUFFIX.len() {
        return (slice_utf8_head(line, max_bytes).to_string(), true);
    }
    let prefix = slice_utf8_head(line, max_bytes - SUFFIX.len());
    (format!("{prefix}{SUFFIX}"), true)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadTailTruncateResult {
    pub content: String,
    pub truncated: bool,
    pub truncated_by: Option<TruncatedBy>,
    pub lines_capped: bool,
    pub total_lines: usize,
    pub total_bytes: usize,
    pub head_lines: usize,
    pub tail_lines: usize,
    pub omitted_lines: usize,
    pub output_bytes: usize,
}

fn collect_budgeted_lines<'a>(
    lines: impl Iterator<Item = &'a str>,
    max_lines: usize,
    max_bytes: usize,
    fallback_slice: fn(&str, usize) -> &str,
) -> (Vec<&'a str>, bool) {
    let mut selected = Vec::new();
    let mut bytes = 0usize;
    let mut stopped_by_bytes = false;
    for line in lines {
        if selected.len() >= max_lines {
            break;
        }
        let add = line.len() + usize::from(!selected.is_empty());
        if bytes + add > max_bytes {
            if selected.is_empty() {
                selected.push(fallback_slice(line, max_bytes));
            }
            stopped_by_bytes = true;
            break;
        }
        selected.push(line);
        bytes += add;
    }
    (selected, stopped_by_bytes)
}

/// 按约 40% 头部 / 60% 尾部预算从给定候选行切片拼装中间省略文本，供内存与流式落盘路径共用。
pub fn join_head_tail_lines(
    head_candidates: &[String],
    tail_candidates: Option<&[String]>,
    total_lines: usize,
    max_lines: usize,
    max_bytes: usize,
) -> (String, usize, usize, usize, Option<TruncatedBy>) {
    let eff_max_lines = max_lines.max(2);
    let head_line_budget = (eff_max_lines * 2 / 5).max(1);
    let tail_line_budget = eff_max_lines.saturating_sub(head_line_budget).max(1);

    const MARKER_RESERVE: usize = 96;
    let usable_bytes = max_bytes.saturating_sub(MARKER_RESERVE);
    let head_byte_budget = (usable_bytes * 2 / 5).max(1);
    let tail_byte_budget = usable_bytes.saturating_sub(head_byte_budget).max(1);

    let (head, head_stopped) = collect_budgeted_lines(
        head_candidates.iter().map(String::as_str),
        head_line_budget,
        head_byte_budget,
        slice_utf8_head,
    );
    let head_count = head.len();

    let tail_slice = tail_candidates.unwrap_or(&head_candidates[head_count..]);
    let (mut tail, tail_stopped) = collect_budgeted_lines(
        tail_slice.iter().rev().map(String::as_str),
        tail_line_budget,
        tail_byte_budget,
        slice_utf8_tail,
    );
    tail.reverse();
    let tail_count = tail.len();

    let omitted_lines = total_lines.saturating_sub(head_count + tail_count);
    let marker = (omitted_lines > 0).then(|| format!("... [{omitted_lines} lines omitted] ..."));
    let mut parts: Vec<&str> =
        Vec::with_capacity(head_count + tail_count + usize::from(marker.is_some()));
    parts.extend(head);
    if let Some(m) = marker.as_deref() {
        parts.push(m);
    }
    parts.extend(tail);

    let joined = parts.join("\n");
    let truncated_by =
        if (head_stopped || tail_stopped) && (head_count + tail_count < eff_max_lines) {
            Some(TruncatedBy::Bytes)
        } else {
            Some(TruncatedBy::Lines)
        };
    (joined, head_count, tail_count, omitted_lines, truncated_by)
}

/// 头部 + 尾部双向截断（中间省略）：先按单行最大字节数收紧行宽，再按约 40% 头部 / 60% 尾部预算保留上下文。
pub fn truncate_head_tail(
    content: &str,
    max_lines: usize,
    max_bytes: usize,
    max_line_bytes: usize,
) -> HeadTailTruncateResult {
    let total_bytes = content.len();
    if content.is_empty() {
        return HeadTailTruncateResult {
            content: String::new(),
            truncated: false,
            truncated_by: None,
            lines_capped: false,
            total_lines: 0,
            total_bytes: 0,
            head_lines: 0,
            tail_lines: 0,
            omitted_lines: 0,
            output_bytes: 0,
        };
    }

    // 剥离单个末尾换行符以对齐逻辑行数（例如 `seq 1 2100` 共 2100 行，末行为 "2100"）。
    let logical = content.strip_suffix('\n').unwrap_or(content);
    let raw_lines: Vec<&str> = logical.split('\n').collect();
    let total_lines = raw_lines.len();

    let mut capped_lines = Vec::with_capacity(total_lines);
    let mut lines_capped = false;
    let mut capped_total_bytes = 0usize;
    for (idx, raw) in raw_lines.iter().enumerate() {
        let (capped, was_capped) = truncate_line_bytes(raw, max_line_bytes);
        if was_capped {
            lines_capped = true;
        }
        capped_total_bytes += capped.len() + usize::from(idx > 0);
        capped_lines.push(capped);
    }

    if total_lines <= max_lines && capped_total_bytes <= max_bytes {
        let joined = capped_lines.join("\n");
        let output_bytes = joined.len();
        return HeadTailTruncateResult {
            content: joined,
            truncated: lines_capped,
            truncated_by: lines_capped.then_some(TruncatedBy::Bytes),
            lines_capped,
            total_lines,
            total_bytes,
            head_lines: total_lines,
            tail_lines: 0,
            omitted_lines: 0,
            output_bytes,
        };
    }

    let (joined, head_lines, tail_lines, omitted_lines, truncated_by) =
        join_head_tail_lines(&capped_lines, None, total_lines, max_lines, max_bytes);
    let output_bytes = joined.len();

    HeadTailTruncateResult {
        content: joined,
        truncated: true,
        truncated_by,
        lines_capped,
        total_lines,
        total_bytes,
        head_lines,
        tail_lines,
        omitted_lines,
        output_bytes,
    }
}

/// 截断单行过长文本（按字符数），避免 minified 文件炸掉上下文。
pub fn truncate_line(line: &str, max_chars: usize) -> (String, bool) {
    match line.char_indices().nth(max_chars) {
        None => (line.to_string(), false),
        Some((end, _)) => (format!("{}... [truncated]", &line[..end]), true),
    }
}

/// Incremental UTF-8 validation with at most one incomplete scalar between chunks.
#[derive(Default)]
pub struct Utf8Chunks {
    pending: [u8; 4],
    len: usize,
}

impl Utf8Chunks {
    pub fn push(&mut self, mut bytes: &[u8], mut visit: impl FnMut(&str)) -> std::io::Result<()> {
        while self.len != 0 && !bytes.is_empty() {
            self.pending[self.len] = bytes[0];
            self.len += 1;
            bytes = &bytes[1..];
            match str::from_utf8(&self.pending[..self.len]) {
                Ok(text) => {
                    visit(text);
                    self.len = 0;
                }
                Err(err) if err.error_len().is_some() => return Err(invalid_utf8()),
                Err(_) => {}
            }
        }
        match str::from_utf8(bytes) {
            Ok(text) => visit(text),
            Err(err) if err.error_len().is_none() => {
                let (valid, tail) = bytes.split_at(err.valid_up_to());
                visit(str::from_utf8(valid).unwrap());
                self.pending[..tail.len()].copy_from_slice(tail);
                self.len = tail.len();
            }
            Err(_) => return Err(invalid_utf8()),
        }
        Ok(())
    }

    pub fn finish(&self) -> std::io::Result<()> {
        if self.len == 0 {
            Ok(())
        } else {
            Err(invalid_utf8())
        }
    }
}

fn invalid_utf8() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "stream did not contain valid UTF-8",
    )
}

pub fn visit_utf8(
    mut reader: impl std::io::Read,
    mut visit: impl FnMut(&str),
) -> std::io::Result<()> {
    let mut buf = [0; 32 * 1024];
    let mut utf8 = Utf8Chunks::default();
    loop {
        match reader.read(&mut buf) {
            Ok(0) => return utf8.finish(),
            Ok(n) => utf8.push(&buf[..n], &mut visit)?,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

fn temp_output_path(prefix: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join("mizar");
    let path = dir.join(format!("{prefix}{}.log", uuid::Uuid::new_v4()));
    (dir, path)
}

/// Create a seekable output archive on a blocking I/O thread.
pub fn create_temp_output_file_sync(prefix: &str) -> std::io::Result<(PathBuf, std::fs::File)> {
    let (dir, path) = temp_output_path(prefix);
    std::fs::create_dir_all(&dir)?;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)?;
    Ok((path, file))
}

/// 创建用于流式落盘的唯一临时输出文件。
pub async fn create_temp_output_file(prefix: &str) -> std::io::Result<(PathBuf, tokio::fs::File)> {
    let (dir, path) = temp_output_path(prefix);
    tokio::fs::create_dir_all(&dir).await?;
    let file = tokio::fs::File::create(&path).await?;
    Ok((path, file))
}

/// 把原始字节落盘到系统临时目录，供截断提示引用并保持内容逐字节一致。
pub async fn write_temp_bytes(prefix: &str, content: &[u8]) -> std::io::Result<PathBuf> {
    let (dir, path) = temp_output_path(prefix);
    tokio::fs::create_dir_all(&dir).await?;
    tokio::fs::write(&path, content).await?;
    Ok(path)
}

/// 把完整输出落盘到系统临时目录，供截断提示引用。
pub async fn write_temp_output(prefix: &str, content: &str) -> std::io::Result<PathBuf> {
    write_temp_bytes(prefix, content.as_bytes()).await
}
