//! 脱敏增量日志环：按绝对字节位置保留最近输出，支持跨块脱敏与 UTF-8 字符边界。

use std::collections::VecDeque;

/// 单任务默认保留的脱敏日志上限。
pub const DEFAULT_LOG_CAPACITY: usize = 1024 * 1024;
/// 单页读取默认字节数与范围。
pub const DEFAULT_PAGE_BYTES: usize = 16 * 1024;
pub const MIN_PAGE_BYTES: usize = 4;
pub const MAX_PAGE_BYTES: usize = 256 * 1024;

/// 单页日志读取结果。
#[derive(Debug, Clone, Default)]
pub struct LogPage {
    pub output: String,
    pub offset: usize,
    pub next_offset: usize,
    pub dropped_bytes: usize,
    pub has_more: bool,
    pub eof: bool,
}

/// 一次解码和脱敏，前台预览、溢写文件与后台日志共用同一份安全输出。
#[derive(Default)]
pub struct OutputDecoder {
    pending: Vec<u8>,
    redactions: Vec<(String, String)>,
}

impl OutputDecoder {
    pub fn new(mut redactions: Vec<(String, String)>) -> Self {
        redactions.retain(|(secret, _)| !secret.is_empty());
        redactions.sort_by_key(|(secret, _)| std::cmp::Reverse(secret.len()));
        Self {
            pending: Vec::new(),
            redactions,
        }
    }

    pub fn decode(&mut self, chunk: &[u8], flush: bool) -> String {
        self.pending.extend_from_slice(chunk);
        let mut out = Vec::with_capacity(self.pending.len());
        let mut i = 0;
        // 只保留实际可能构成敏感值前缀或未完整 UTF-8 字符的尾部。
        'scan: while i < self.pending.len() {
            let rest = &self.pending[i..];
            for (secret, placeholder) in &self.redactions {
                if rest.starts_with(secret.as_bytes()) {
                    out.extend_from_slice(placeholder.as_bytes());
                    i += secret.len();
                    continue 'scan;
                }
                if !flush && secret.as_bytes().starts_with(rest) {
                    break 'scan;
                }
            }
            match utf8_char_len(rest, flush) {
                0 => break,
                usize::MAX => {
                    out.extend_from_slice("�".as_bytes());
                    i += 1;
                }
                n => {
                    out.extend_from_slice(&rest[..n]);
                    i += n;
                }
            }
        }
        self.pending.drain(..i);
        String::from_utf8(out).expect("decoder emits complete UTF-8 characters")
    }
}

/// 只接收已脱敏、完整的 UTF-8 文本。日志坐标始终以该文本的字节数计。
pub struct LogRing {
    data: VecDeque<u8>,
    capacity: usize,
    total_len: usize,
    dropped: usize,
}

impl LogRing {
    pub fn new(capacity: usize) -> Self {
        Self {
            data: VecDeque::new(),
            capacity: capacity.max(MIN_PAGE_BYTES),
            total_len: 0,
            dropped: 0,
        }
    }

    pub fn push(&mut self, text: &str) {
        self.append_bytes(text.as_bytes());
    }

    fn append_bytes(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.total_len += bytes.len();
        if bytes.len() >= self.capacity {
            self.dropped += self.data.len() + (bytes.len() - self.capacity);
            self.data.clear();
            self.data.extend(&bytes[bytes.len() - self.capacity..]);
        } else {
            let overflow = (self.data.len() + bytes.len()).saturating_sub(self.capacity);
            if overflow > 0 {
                let take = overflow.min(self.data.len());
                self.data.drain(..take);
                self.dropped += take;
                let rest = overflow - take;
                self.dropped += rest;
                self.data.extend(&bytes[rest..]);
            } else {
                self.data.extend(bytes);
            }
        }
        // 确保 earliest_offset 落在字符边界上。
        while self.dropped < self.total_len {
            let start = self.dropped;
            if self.data.is_empty() || self.is_char_boundary_at(start) {
                break;
            }
            self.data.pop_front();
            self.dropped += 1;
        }
    }

    fn is_char_boundary_at(&self, logical: usize) -> bool {
        let idx = logical.saturating_sub(self.dropped);
        if idx >= self.data.len() {
            return true;
        }
        self.data[idx] & 0xC0 != 0x80
    }

    pub fn total_bytes(&self) -> usize {
        self.total_len
    }

    pub fn earliest_offset(&self) -> usize {
        self.dropped
    }

    pub fn retained_bytes(&self) -> usize {
        self.data.len()
    }

    /// 按绝对字节位置读取一页；返回错误码字符串（`invalid_offset` / `invalid_limit`）。
    pub fn read(
        &self,
        offset: Option<usize>,
        limit: Option<usize>,
        eof: bool,
    ) -> Result<LogPage, String> {
        let limit = limit.unwrap_or(DEFAULT_PAGE_BYTES);
        if !(MIN_PAGE_BYTES..=MAX_PAGE_BYTES).contains(&limit) {
            return Err("invalid_limit".into());
        }
        let requested = offset.unwrap_or(0);
        let earliest = self.earliest_offset();
        if requested > self.total_len {
            return Err("invalid_offset".into());
        }
        let (logical_start, dropped_bytes) = if requested < earliest {
            // 请求落在淘汰区：从最早可读位置开始并报告跳过字节。
            (earliest, earliest - requested)
        } else {
            if requested > earliest && !self.is_char_boundary_at(requested) {
                return Err("invalid_offset".into());
            }
            (requested, 0)
        };
        let start_idx = logical_start - earliest;
        let available = self.data.len().saturating_sub(start_idx);
        let mut slice_len = available.min(limit);
        while !self.is_char_boundary_at(logical_start + slice_len) {
            slice_len -= 1;
        }
        let bytes: Vec<u8> = self
            .data
            .iter()
            .skip(start_idx)
            .take(slice_len)
            .copied()
            .collect();
        let next_offset = logical_start + slice_len;
        let has_more = next_offset < self.total_len;
        Ok(LogPage {
            output: String::from_utf8(bytes).expect("page ends at UTF-8 boundary"),
            offset: logical_start,
            next_offset,
            dropped_bytes,
            has_more,
            eof: eof && next_offset >= self.total_len,
        })
    }

    /// 每个等待者保留已匹配的前缀长度。即使前一块随后被日志环淘汰也能连续匹配。
    pub(crate) fn scan(
        &self,
        matcher: &mut LiteralMatcher<'_>,
    ) -> Result<Option<(usize, usize)>, String> {
        if matcher.cursor < self.dropped {
            return Err("job.output_gap".into());
        }
        for &byte in self.data.range(matcher.cursor - self.dropped..) {
            if let Some(hit) = matcher.advance(byte) {
                return Ok(Some(hit));
            }
        }
        Ok(None)
    }
}

/// KMP 字面量搜索。每个字节只扫描一次，等待时无需复制整段日志。
pub(crate) struct LiteralMatcher<'a> {
    needle: &'a [u8],
    fallback: Vec<usize>,
    matched: usize,
    cursor: usize,
}
impl<'a> LiteralMatcher<'a> {
    pub(crate) fn new(needle: &'a [u8], cursor: usize) -> Self {
        let mut fallback = vec![0; needle.len()];
        for i in 1..needle.len() {
            let mut len = fallback[i - 1];
            while len > 0 && needle[i] != needle[len] {
                len = fallback[len - 1];
            }
            fallback[i] = len + usize::from(needle[i] == needle[len]);
        }
        Self {
            needle,
            fallback,
            matched: 0,
            cursor,
        }
    }
    fn advance(&mut self, byte: u8) -> Option<(usize, usize)> {
        while self.matched > 0 && self.needle[self.matched] != byte {
            self.matched = self.fallback[self.matched - 1];
        }
        self.matched += usize::from(self.needle[self.matched] == byte);
        self.cursor += 1;
        if self.matched == self.needle.len() {
            self.matched = self.fallback[self.matched - 1];
            Some((self.cursor - self.needle.len(), self.cursor))
        } else {
            None
        }
    }
}

/// 返回当前位置完整 UTF-8 字符的字节数；不完整时返回 0（flush 时按单字节容错）。
fn utf8_char_len(bytes: &[u8], flush: bool) -> usize {
    let Some(&b) = bytes.first() else {
        return 0;
    };
    let need = match b {
        0x00..=0x7F => 1,
        0xC2..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF4 => 4,
        _ => return usize::MAX,
    };
    if bytes.len() >= need && std::str::from_utf8(&bytes[..need]).is_ok() {
        return need;
    }
    if bytes.len() < need {
        if flush {
            return usize::MAX;
        }
        return 0;
    }
    usize::MAX
}
