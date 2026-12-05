//! 终端超链接元数据、URL 安全清洗、屏幕点击命中索引与 Hover 叠绘。
//!
//! 链接元数据与可见文本严格分离，不向 `ratatui::Buffer` cell 写入任何 OSC 8 转义字节，
//! 以免破坏列宽计算、宽字符对齐与鼠标划词复制结果。

use std::path::PathBuf;
use std::sync::Arc;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Modifier;

use crate::theme::Theme;

/// 单个超链接目标的最大字节数上限，防止异常长序列撑爆终端解析缓冲。
pub const MAX_HYPERLINK_URL_BYTES: usize = 2048;

/// 单行内的超链接列区间（相对于该行首列的显示列偏移 `[col_start, col_end)`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineLink {
    pub col_start: u16,
    pub col_end: u16,
    pub url: Arc<str>,
    pub group_id: u32,
}

impl LineLink {
    pub fn shifted(&self, delta: u16) -> Self {
        Self {
            col_start: self.col_start.saturating_add(delta),
            col_end: self.col_end.saturating_add(delta),
            url: Arc::clone(&self.url),
            group_id: self.group_id,
        }
    }

    pub fn clipped(&self, max_w: u16) -> Option<Self> {
        let start = self.col_start.min(max_w);
        let end = self.col_end.min(max_w);
        if end <= start {
            return None;
        }
        Some(Self {
            col_start: start,
            col_end: end,
            url: Arc::clone(&self.url),
            group_id: self.group_id,
        })
    }
}

/// 投影到终端屏幕绝对坐标后的单行超链接命中段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenLinkHit {
    pub row: u16,
    pub col_start: u16,
    pub col_end: u16,
    pub url: Arc<str>,
    pub group_id: u64,
}

/// 每帧重建的屏幕超链接索引，同时服务于鼠标 Hover/Click 命中与后端 OSC 8 发射。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ScreenLinkMap {
    pub hits: Vec<ScreenLinkHit>,
}

impl ScreenLinkMap {
    pub fn clear(&mut self) {
        self.hits.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.hits.is_empty()
    }

    /// 登记一行可见文本中的超链接区间，按 `[0, max_w)` 裁剪并平移至屏幕坐标 `(x_offset, row)`。
    pub fn push_line_links(
        &mut self,
        row: u16,
        x_offset: u16,
        max_w: u16,
        scope_id: u32,
        links: &[LineLink],
    ) {
        if max_w == 0 || links.is_empty() {
            return;
        }
        let mut need_sort = false;
        for link in links {
            let Some(clipped) = link.clipped(max_w) else {
                continue;
            };
            let col_start = x_offset.saturating_add(clipped.col_start);
            let col_end = x_offset.saturating_add(clipped.col_end);
            if col_end <= col_start {
                continue;
            }
            let group_id = ((scope_id as u64) << 32) | (clipped.group_id as u64);
            if let Some(last) = self.hits.last()
                && (row, col_start) < (last.row, last.col_start)
            {
                need_sort = true;
            }
            self.hits.push(ScreenLinkHit {
                row,
                col_start,
                col_end,
                url: clipped.url,
                group_id,
            });
        }
        if need_sort {
            self.hits.sort_by_key(|h| (h.row, h.col_start, h.col_end));
        }
    }

    pub fn hit_test(&self, col: u16, row: u16) -> Option<&ScreenLinkHit> {
        let start = self.hits.partition_point(|h| h.row < row);
        for hit in &self.hits[start..] {
            if hit.row != row || hit.col_start > col {
                break;
            }
            if col < hit.col_end {
                return Some(hit);
            }
        }
        None
    }

    pub fn url_and_group_at(&self, col: u16, row: u16) -> Option<(&str, u64)> {
        self.hit_test(col, row)
            .map(|h| (h.url.as_ref(), h.group_id))
    }

    pub fn has_group(&self, group_id: u64) -> bool {
        self.hits.iter().any(|h| h.group_id == group_id)
    }

    pub fn group_url(&self, group_id: u64) -> Option<&str> {
        self.hits
            .iter()
            .find(|h| h.group_id == group_id)
            .map(|h| h.url.as_ref())
    }

    pub fn group_hits(&self, group_id: u64) -> impl Iterator<Item = &ScreenLinkHit> {
        self.hits.iter().filter(move |h| h.group_id == group_id)
    }

    /// 按行有序归并找出两帧之间超链接归属发生变化的屏幕坐标，跳过整行未变区域避免全屏展开。
    pub fn diff_changed_cells(&self, prev: &ScreenLinkMap, area: Rect) -> Vec<(u16, u16)> {
        if self.hits == prev.hits || area.width == 0 || area.height == 0 {
            return Vec::new();
        }
        let min_x = area.x;
        let max_x = area.x.saturating_add(area.width);
        let min_y = area.y;
        let max_y = area.y.saturating_add(area.height);

        let mut pi = prev.hits.partition_point(|h| h.row < min_y);
        let mut ci = self.hits.partition_point(|h| h.row < min_y);
        let p_end = prev.hits.partition_point(|h| h.row < max_y);
        let c_end = self.hits.partition_point(|h| h.row < max_y);

        let mut changed = Vec::new();
        let mut row_cols: Vec<u16> = Vec::new();

        while pi < p_end || ci < c_end {
            let p_row = prev.hits.get(pi).filter(|_| pi < p_end).map(|h| h.row);
            let c_row = self.hits.get(ci).filter(|_| ci < c_end).map(|h| h.row);
            let row = match (p_row, c_row) {
                (Some(pr), Some(cr)) => pr.min(cr),
                (Some(pr), None) => pr,
                (None, Some(cr)) => cr,
                (None, None) => break,
            };

            let p_start = pi;
            while pi < p_end && prev.hits[pi].row == row {
                pi += 1;
            }
            let c_start = ci;
            while ci < c_end && self.hits[ci].row == row {
                ci += 1;
            }
            let p_slice = &prev.hits[p_start..pi];
            let c_slice = &self.hits[c_start..ci];
            if p_slice == c_slice {
                continue;
            }

            row_cols.clear();
            for hit in p_slice.iter().chain(c_slice.iter()) {
                let s = hit.col_start.max(min_x);
                let e = hit.col_end.min(max_x);
                if e > s {
                    row_cols.push(s);
                    row_cols.push(e);
                }
            }
            if row_cols.is_empty() {
                continue;
            }
            row_cols.sort_unstable();
            row_cols.dedup();

            fn lookup(slice: &[ScreenLinkHit], col: u16) -> Option<(&str, u64)> {
                slice
                    .iter()
                    .find(|h| col >= h.col_start && col < h.col_end)
                    .map(|h| (h.url.as_ref(), h.group_id))
            }
            for seg in row_cols.windows(2) {
                let (seg_s, seg_e) = (seg[0], seg[1]);
                if lookup(p_slice, seg_s) != lookup(c_slice, seg_s) {
                    for col in seg_s..seg_e {
                        changed.push((col, row));
                    }
                }
            }
        }
        changed
    }
}

/// 校验并清洗超链接目标：
/// - 拒绝控制字符（防止 OSC 8 终端转义注入）及超长 URL；
/// - 仅放行安全 scheme：`http://`、`https://`、`mailto:` 与本地 `file:///`（拒绝远程 host/UNC）。
pub fn sanitize_link_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_HYPERLINK_URL_BYTES {
        return None;
    }
    if trimmed.chars().any(char::is_control) {
        return None;
    }

    // 尖括号目标允许含空格，统一百分号编码以避免破坏 OSC 8 或系统打开器解析。
    let encoded = if trimmed.contains(' ') {
        trimmed.replace(' ', "%20")
    } else {
        trimmed.to_string()
    };
    if encoded.len() > MAX_HYPERLINK_URL_BYTES || encoded.chars().any(char::is_whitespace) {
        return None;
    }

    let (scheme_raw, rest) = encoded.split_once(':')?;
    if !scheme_raw
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        return None;
    }
    let scheme = scheme_raw.to_ascii_lowercase();

    match scheme.as_str() {
        "http" | "https" => {
            let after_slashes = rest.strip_prefix("//")?;
            let host_port = after_slashes
                .split(['/', '?', '#'])
                .next()
                .unwrap_or_default();
            let host = host_port
                .rsplit_once('@')
                .map_or(host_port, |(_, h)| h)
                .trim();
            if host.is_empty() {
                return None;
            }
            if let Some(ipv6) = host.strip_prefix('[') {
                let end = ipv6.find(']')?;
                if end == 0 {
                    return None;
                }
            } else {
                let host_only = host.split(':').next().unwrap_or_default();
                if host_only.is_empty()
                    || host_only
                        .bytes()
                        .any(|b| !b.is_ascii_alphanumeric() && !matches!(b, b'.' | b'-' | b'_'))
                {
                    return None;
                }
            }
            Some(encoded)
        }
        "mailto" => {
            let addr = rest.split('?').next().unwrap_or_default();
            let (local, domain) = addr.split_once('@')?;
            if local.is_empty() || domain.is_empty() || !domain.contains('.') {
                return None;
            }
            Some(encoded)
        }
        "file" => {
            // 仅允许本地 file:/// 或 file://localhost/，阻断远程 authority/UNC 凭据泄漏。
            let after_slashes = rest.strip_prefix("//")?;
            let is_local = after_slashes.starts_with('/')
                || after_slashes
                    .get(..10)
                    .is_some_and(|p| p.eq_ignore_ascii_case("localhost/"));
            if !is_local {
                return None;
            }
            parse_local_file_path(&encoded)?;
            Some(encoded)
        }
        _ => None,
    }
}

/// 将已校验的本地 `file://` URI 解码为本地文件系统路径（自动剥离 `#L10-L20` 等片段与查询串）。
pub fn parse_local_file_path(url: &str) -> Option<PathBuf> {
    let (scheme, rest) = url.split_once(':')?;
    if !scheme.eq_ignore_ascii_case("file") {
        return None;
    }
    let after_slashes = rest.strip_prefix("//")?;
    let path_part = if after_slashes.starts_with('/') {
        after_slashes
    } else if after_slashes
        .get(..10)
        .is_some_and(|p| p.eq_ignore_ascii_case("localhost/"))
    {
        &after_slashes[9..]
    } else {
        return None;
    };

    let without_frag = path_part.split(['#', '?']).next().unwrap_or_default();
    let decoded = percent_decode_utf8(without_frag)?;
    if decoded.is_empty() || decoded.contains('\0') {
        return None;
    }

    #[cfg(windows)]
    {
        let trimmed = decoded.strip_prefix('/').unwrap_or(&decoded);
        Some(PathBuf::from(trimmed))
    }
    #[cfg(not(windows))]
    {
        Some(PathBuf::from(decoded))
    }
}

fn percent_decode_utf8(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = hex_val(bytes[i + 1])?;
            let lo = hex_val(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// 从 `http://` 或 `https://` 起始位置扫描裸 URL 的结束字节偏移，
/// 自动剔除句尾中英文标点与不平衡外层右括号。
pub fn find_bare_url_end(s: &str) -> usize {
    let mut end = 0usize;
    for (idx, ch) in s.char_indices() {
        if ch.is_whitespace()
            || ch.is_control()
            || matches!(ch, '<' | '>' | '"' | '`' | '\'')
            || !ch.is_ascii()
        {
            break;
        }
        end = idx + ch.len_utf8();
    }

    while end > 0 {
        let slice = &s[..end];
        let Some(last) = slice.chars().next_back() else {
            break;
        };
        if matches!(last, '.' | ',' | ';' | ':' | '!' | '?') {
            end -= last.len_utf8();
            continue;
        }
        let unmatched_close = match last {
            ')' => count_byte(slice, b')') > count_byte(slice, b'('),
            ']' => count_byte(slice, b']') > count_byte(slice, b'['),
            '}' => count_byte(slice, b'}') > count_byte(slice, b'{'),
            _ => false,
        };
        if unmatched_close {
            end -= 1;
            continue;
        }
        break;
    }

    end
}

fn count_byte(s: &str, needle: u8) -> usize {
    s.bytes().filter(|&b| b == needle).count()
}

/// 在当前帧 `Buffer` 上叠绘 Hover 中的超链接高亮（同 `group_id` 跨行联动）。
pub fn paint_link_hover_overlay(
    buf: &mut Buffer,
    link_map: &ScreenLinkMap,
    hovered_group: u64,
    theme: &Theme,
) {
    let area = buf.area;
    let max_x = area.x.saturating_add(area.width);
    let max_y = area.y.saturating_add(area.height);
    for hit in link_map.group_hits(hovered_group) {
        if hit.row < area.y || hit.row >= max_y {
            continue;
        }
        let start = hit.col_start.max(area.x);
        let end = hit.col_end.min(max_x);
        for col in start..end {
            let cell = &mut buf[(col, hit.row)];
            cell.set_fg(theme.accent);
            cell.modifier.insert(Modifier::UNDERLINED | Modifier::BOLD);
        }
    }
}
