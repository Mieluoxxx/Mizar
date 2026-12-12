//! 支持 Unicode / 中文宽度、词级编辑、原子粘贴块与撤销栈的现代终端编辑器
//!（融合 `pi` `editor.ts` + `dsh-TUI` `PromptEditor.tsx`）。

use std::collections::{HashMap, VecDeque};
use std::ops::Range;
use std::sync::Arc;

use mizar_llm_types::ImageAttachment;
use unicode_width::UnicodeWidthChar;

use crate::app::BashInputMode;
use crate::mentions::{MentionCaret, mention_at_caret};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputLayout {
    pub lines: Vec<String>,
    pub cursor_row: u16,
    pub cursor_col: u16,
}

#[derive(Debug, Clone)]
struct UndoEntry {
    text: String,
    cursor: usize,
    pastes: HashMap<String, PasteEntry>,
    paste_seq: usize,
    image_seq: usize,
}

#[derive(Debug, Clone)]
struct PasteEntry {
    token: String,
    raw: Arc<str>,
    image: Option<Arc<ImageAttachment>>,
    image_id: u64,
}

const PASTE_COLLAPSE_MIN_LINES: usize = 8;
const PASTE_COLLAPSE_MIN_CHARS: usize = 600;
const MAX_UNDO_STACK: usize = 100;

#[derive(Debug, Clone)]
struct CachedInputLayout {
    revision: u64,
    width: usize,
    rows: Vec<Range<usize>>,
}

impl CachedInputLayout {
    fn new(text: &str, revision: u64, width: usize) -> Self {
        let mut rows = Vec::new();
        let (mut start, mut col) = (0, 0);
        for (i, ch) in text.char_indices() {
            if ch == '\n' {
                rows.push(start..i);
                start = i + 1;
                col = 0;
            } else {
                let w = char_width(ch);
                if w > 0 && col > 0 && col + w > width {
                    rows.push(start..i);
                    start = i;
                    col = 0;
                }
                col += w;
            }
        }
        rows.push(start..text.len());
        Self {
            revision,
            width,
            rows,
        }
    }

    fn view<'a>(&'a self, text: &'a str, cursor: usize) -> InputLayoutView<'a> {
        let row = self.rows.partition_point(|r| r.end < cursor);
        let col = display_width(&text[self.rows[row].start..cursor]);
        let split = col >= self.width;
        // A full row before a hard newline or EOF acquires a separate cursor row.
        let extra = split
            && self
                .rows
                .get(row + 1)
                .is_none_or(|next| next.start != self.rows[row].end);
        InputLayoutView {
            text,
            rows: &self.rows,
            split: split.then_some((row, cursor)),
            extra,
            cursor_row: row + usize::from(split),
            cursor_col: if split { 0 } else { col as u16 },
        }
    }
}

pub struct InputLayoutView<'a> {
    text: &'a str,
    rows: &'a [Range<usize>],
    split: Option<(usize, usize)>,
    extra: bool,
    pub cursor_row: usize,
    pub cursor_col: u16,
}

impl<'a> InputLayoutView<'a> {
    pub fn line_count(&self) -> usize {
        self.rows.len() + usize::from(self.extra)
    }

    pub fn line(&self, mut idx: usize) -> Option<&'a str> {
        if let Some((row, at)) = self.split {
            if idx == row {
                return Some(&self.text[self.rows[row].start..at]);
            }
            if idx == row + 1 {
                let end = if self.extra {
                    self.rows[row].end
                } else {
                    self.rows[row + 1].end
                };
                return Some(&self.text[at..end]);
            }
            if idx > row && self.extra {
                idx -= 1;
            }
        }
        self.rows.get(idx).map(|r| &self.text[r.clone()])
    }
}

#[derive(Debug, Clone, Default)]
enum HistoryNavState {
    #[default]
    Inactive,
    Recalling {
        index: usize,
        draft_text: String,
        draft_cursor: usize,
        draft_pastes: HashMap<String, PasteEntry>,
        draft_paste_seq: usize,
        draft_image_seq: usize,
    },
}

/// 多行文本编辑器：按 UTF-8 字符边界编辑、原子粘贴块（长文本与图片）、词级导航/撤销，并按终端显示列宽折行定位光标。
#[derive(Debug, Default, Clone)]
pub struct TextInput {
    text: String,
    /// 当前光标在 `text` 中的 UTF-8 字节偏移。
    cursor: usize,
    history: Arc<Vec<String>>,
    history_nav: HistoryNavState,
    undo_stack: VecDeque<UndoEntry>,
    kill_ring: String,
    paste_seq: usize,
    image_seq: usize,
    next_image_id: u64,
    pastes: HashMap<String, PasteEntry>,
    text_revision: u64,
    layout_cache: Option<CachedInputLayout>,
}

impl TextInput {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn cursor_byte(&self) -> usize {
        self.cursor
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn history_snapshot(&self) -> Arc<Vec<String>> {
        Arc::clone(&self.history)
    }

    pub fn history(&self) -> &[String] {
        &self.history
    }

    pub fn has_collapsed_pastes(&self) -> bool {
        !self.pastes.is_empty()
            && self
                .pastes
                .values()
                .any(|entry| entry.image.is_none() && self.text.contains(&entry.token))
    }

    fn alloc_image_id(&mut self) -> u64 {
        self.next_image_id = self.next_image_id.wrapping_add(1).max(1);
        self.next_image_id
    }

    // 排序时借用令牌和附件，只有提交或交给后台工作时才获取所有权。
    fn positioned_images(&self) -> impl Iterator<Item = (u64, &str, &Arc<ImageAttachment>)> {
        let mut positioned = Vec::new();
        for entry in self.pastes.values() {
            let Some(img) = entry.image.as_ref() else {
                continue;
            };
            for (pos, _) in self.text.match_indices(&entry.token) {
                positioned.push((pos, entry.image_id, entry.token.as_str(), img));
            }
        }
        positioned.sort_by_key(|(pos, _, _, _)| *pos);
        positioned
            .into_iter()
            .map(|(_, id, token, img)| (id, token, img))
    }

    pub(crate) fn active_image_refs(&self) -> Vec<(u64, &Arc<ImageAttachment>)> {
        self.positioned_images()
            .map(|(id, _, image)| (id, image))
            .collect()
    }

    pub fn active_images(&self) -> Vec<(String, ImageAttachment)> {
        self.positioned_images()
            .map(|(_, token, image)| (token.to_owned(), image.as_ref().clone()))
            .collect()
    }

    pub fn image_count(&self) -> usize {
        self.pastes
            .values()
            .filter(|p| p.image.is_some())
            .map(|p| self.text.matches(&p.token).count())
            .sum()
    }

    pub fn has_images(&self) -> bool {
        self.pastes
            .values()
            .any(|p| p.image.is_some() && self.text.contains(&p.token))
    }

    fn push_undo(&mut self) {
        if let Some(last) = self.undo_stack.back()
            && last.text == self.text
            && last.cursor == self.cursor
            && last.pastes.len() == self.pastes.len()
            && last.paste_seq == self.paste_seq
            && last.image_seq == self.image_seq
        {
            return;
        }
        if self.undo_stack.len() >= MAX_UNDO_STACK {
            self.undo_stack.pop_front();
        }
        self.undo_stack.push_back(UndoEntry {
            text: self.text.clone(),
            cursor: self.cursor,
            pastes: self.pastes.clone(),
            paste_seq: self.paste_seq,
            image_seq: self.image_seq,
        });
    }

    pub fn undo(&mut self) -> bool {
        let Some(prev) = self.undo_stack.pop_back() else {
            return false;
        };
        self.text_revision = self.text_revision.wrapping_add(1);
        self.text = prev.text;
        self.cursor = prev.cursor.min(self.text.len());
        self.pastes = prev.pastes;
        self.paste_seq = self.paste_seq.max(prev.paste_seq);
        self.image_seq = self.image_seq.max(prev.image_seq);
        self.history_nav = HistoryNavState::Inactive;
        true
    }

    pub fn clear(&mut self) {
        if !self.text.is_empty() || !self.pastes.is_empty() {
            self.push_undo();
        }
        self.text_revision = self.text_revision.wrapping_add(1);
        self.text.clear();
        self.cursor = 0;
        self.history_nav = HistoryNavState::Inactive;
        self.pastes.clear();
        self.image_seq = 0;
    }

    /// 展开所有原子文本粘贴令牌为原始文本（图片令牌保留在正文中）。
    pub fn expand_text(&self) -> String {
        let mut out = self.text.clone();
        for entry in self.pastes.values() {
            if entry.image.is_none() {
                out = out.replace(&entry.token, &entry.raw);
            }
        }
        out
    }

    /// 将编辑器内的折叠文本粘贴块就地展开为可编辑文本（保留图片原子块）。
    pub fn expand_pastes_in_place(&mut self) -> bool {
        if !self.has_collapsed_pastes() {
            return false;
        }
        self.push_undo();
        self.text_revision = self.text_revision.wrapping_add(1);
        self.text = self.expand_text();
        self.cursor = self.text.len();
        self.pastes.retain(|_, entry| entry.image.is_some());
        true
    }

    pub fn take(&mut self) -> String {
        let out = self.expand_text();
        self.reset_draft();
        out
    }

    /// 提取展开后的文本与当前编辑器内按顺序排列的所有有效图片附件，随后清空草稿状态。
    pub fn take_with_images(&mut self) -> (String, Vec<(String, ImageAttachment)>) {
        let images: Vec<_> = self
            .positioned_images()
            .map(|(_, token, image)| (token.to_owned(), Arc::clone(image)))
            .collect();
        let out = self.take();
        (
            out,
            images
                .into_iter()
                .map(|(token, image)| (token, Arc::unwrap_or_clone(image)))
                .collect(),
        )
    }

    fn reset_draft(&mut self) {
        self.text_revision = self.text_revision.wrapping_add(1);
        self.text.clear();
        self.cursor = 0;
        self.history_nav = HistoryNavState::Inactive;
        self.undo_stack.clear();
        self.pastes.clear();
        self.image_seq = 0;
    }

    pub fn push_history(&mut self, entry: &str) {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.history.last().map(String::as_str) != Some(trimmed) {
            Arc::make_mut(&mut self.history).push(trimmed.to_string());
        }
    }

    /// 外部编辑器收到的是展开后的正文；只保留编辑前后都存在的图片令牌。
    pub fn apply_external_edit(&mut self, value: &str) {
        self.push_undo();
        self.pastes.retain(|token, entry| {
            entry.image.is_some() && self.text.contains(token) && value.contains(token)
        });
        self.text_revision = self.text_revision.wrapping_add(1);
        self.text = value.to_owned();
        self.cursor = self.text.len();
        self.history_nav = HistoryNavState::Inactive;
    }

    pub fn set_text_end(&mut self, value: &str) {
        self.push_undo();
        self.text_revision = self.text_revision.wrapping_add(1);
        self.text = value.to_string();
        self.cursor = self.text.len();
        self.history_nav = HistoryNavState::Inactive;
        self.pastes.clear();
        self.image_seq = 0;
    }

    /// 用队列内容替换草稿，并清空撤销栈：被换下的草稿已经停放到队列尾部，
    /// 留着撤销点会让 `Ctrl+Z` 把同一段文字同时还原进输入框，造成重复发送。
    pub fn replace_draft_from_queue(&mut self, value: &str) {
        self.replace_draft_from_queue_with_images(value, &[]);
    }

    /// 用包含图片的队列内容替换草稿，重新注册图片原子令牌以便继续整块编辑或删除。
    pub fn replace_draft_from_queue_with_images(
        &mut self,
        value: &str,
        images: &[(String, ImageAttachment)],
    ) {
        self.restore_queued_draft(value.to_owned(), images.to_vec());
    }

    pub fn restore_queued_draft(&mut self, text: String, images: Vec<(String, ImageAttachment)>) {
        self.text_revision = self.text_revision.wrapping_add(1);
        self.text = text;
        self.cursor = self.text.len();
        self.history_nav = HistoryNavState::Inactive;
        self.undo_stack.clear();
        self.pastes.clear();
        self.image_seq = images.len();
        for (token, image) in images {
            let image_id = self.alloc_image_id();
            self.pastes.insert(
                token.clone(),
                PasteEntry {
                    token,
                    raw: Arc::default(),
                    image: Some(Arc::new(image)),
                    image_id,
                },
            );
        }
    }

    pub fn insert_char(&mut self, ch: char) {
        let normalized = if ch == '\r' { '\n' } else { ch };
        // 在词边界或换行前记录撤销点，避免单字母打字塞满撤销栈
        if normalized.is_whitespace() || self.undo_stack.is_empty() {
            self.push_undo();
        }
        self.history_nav = HistoryNavState::Inactive;
        self.text_revision = self.text_revision.wrapping_add(1);
        self.text.insert(self.cursor, normalized);
        self.cursor += normalized.len_utf8();
    }

    pub fn insert_str(&mut self, raw: &str) {
        if raw.is_empty() {
            return;
        }
        self.push_undo();
        self.history_nav = HistoryNavState::Inactive;
        let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
        self.text_revision = self.text_revision.wrapping_add(1);
        self.text.insert_str(self.cursor, &normalized);
        self.cursor += normalized.len();
    }

    /// 插入剪贴板或 `@` 图片原子占位符（如 `[Image #1]` 或 `[Image #1 · 4032×3024 → 2048×1536]`）。
    pub fn insert_image(&mut self, summary_suffix: Option<&str>, image: ImageAttachment) -> String {
        self.push_undo();
        self.history_nav = HistoryNavState::Inactive;
        let token = loop {
            self.image_seq += 1;
            let candidate = match summary_suffix.map(str::trim).filter(|s| !s.is_empty()) {
                Some(s) => format!("[Image #{} · {s}]", self.image_seq),
                None => format!("[Image #{}]", self.image_seq),
            };
            if !self.pastes.contains_key(&candidate) {
                break candidate;
            }
        };
        let image_id = self.alloc_image_id();
        self.pastes.insert(
            token.clone(),
            PasteEntry {
                token: token.clone(),
                raw: Arc::default(),
                image: Some(Arc::new(image)),
                image_id,
            },
        );
        self.text_revision = self.text_revision.wrapping_add(1);
        self.text.insert_str(self.cursor, &token);
        self.cursor += token.len();
        token
    }

    /// 处理终端 Bracketed Paste：超过阈值自动折叠为 `[paste #N +X lines]` 原子令牌。
    pub fn insert_paste(&mut self, raw: &str) {
        if raw.is_empty() {
            return;
        }
        let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
        let line_count = normalized.lines().count();
        let char_count = normalized.chars().count();
        if line_count > PASTE_COLLAPSE_MIN_LINES || char_count > PASTE_COLLAPSE_MIN_CHARS {
            self.push_undo();
            self.history_nav = HistoryNavState::Inactive;
            self.paste_seq += 1;
            let token = if line_count > 1 {
                format!("[paste #{} +{} lines]", self.paste_seq, line_count)
            } else {
                format!("[paste #{} {} chars]", self.paste_seq, char_count)
            };
            self.pastes.insert(
                token.clone(),
                PasteEntry {
                    token: token.clone(),
                    raw: normalized.into(),
                    image: None,
                    image_id: 0,
                },
            );
            self.text_revision = self.text_revision.wrapping_add(1);
            self.text.insert_str(self.cursor, &token);
            self.cursor += token.len();
        } else {
            self.insert_str(&normalized);
        }
    }

    /// 在当前词内替换为补全内容，并把光标定位到 `replacement` 内指定字节偏移处。
    pub fn replace_byte_range_with_cursor(
        &mut self,
        start: usize,
        end: usize,
        replacement: &str,
        cursor_offset: usize,
    ) {
        if start > end || end > self.text.len() {
            return;
        }
        self.push_undo();
        self.history_nav = HistoryNavState::Inactive;
        self.text_revision = self.text_revision.wrapping_add(1);
        self.text.replace_range(start..end, replacement);
        self.cursor = start + cursor_offset.min(replacement.len());
    }

    /// 在当前词内替换为补全内容（例如 `/` 命令或 `@` 文件路径补全）。
    pub fn replace_byte_range(&mut self, start: usize, end: usize, replacement: &str) {
        self.replace_byte_range_with_cursor(start, end, replacement, replacement.len());
    }

    fn paste_span_containing(&self, byte_idx: usize) -> Option<(usize, usize)> {
        for token in self.pastes.keys() {
            let mut offset = 0usize;
            while let Some(rel) = self.text[offset..].find(token) {
                let start = offset + rel;
                let end = start + token.len();
                if byte_idx > start && byte_idx <= end {
                    return Some((start, end));
                }
                offset = end;
            }
        }
        None
    }

    fn paste_span_starting_at(&self, byte_idx: usize) -> Option<(usize, usize)> {
        for token in self.pastes.keys() {
            if self.text[byte_idx..].starts_with(token) {
                return Some((byte_idx, byte_idx + token.len()));
            }
        }
        None
    }

    pub fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        self.push_undo();
        self.history_nav = HistoryNavState::Inactive;
        if let Some((start, end)) = self.paste_span_containing(self.cursor) {
            self.text_revision = self.text_revision.wrapping_add(1);
            self.text.replace_range(start..end, "");
            self.cursor = start;
            return;
        }
        if let Some((prev_idx, _)) = self.text[..self.cursor].char_indices().next_back() {
            self.text_revision = self.text_revision.wrapping_add(1);
            self.text.replace_range(prev_idx..self.cursor, "");
            self.cursor = prev_idx;
        }
    }

    pub fn delete(&mut self) {
        if self.cursor >= self.text.len() {
            return;
        }
        self.push_undo();
        self.history_nav = HistoryNavState::Inactive;
        if let Some((start, end)) = self.paste_span_starting_at(self.cursor) {
            self.text_revision = self.text_revision.wrapping_add(1);
            self.text.replace_range(start..end, "");
            return;
        }
        if let Some(ch) = self.text[self.cursor..].chars().next() {
            let end = self.cursor + ch.len_utf8();
            self.text_revision = self.text_revision.wrapping_add(1);
            self.text.replace_range(self.cursor..end, "");
        }
    }

    fn line_start_at(&self, byte_idx: usize) -> usize {
        self.text[..byte_idx].rfind('\n').map_or(0, |p| p + 1)
    }

    fn line_end_at(&self, byte_idx: usize) -> usize {
        self.text[byte_idx..]
            .find('\n')
            .map_or(self.text.len(), |p| byte_idx + p)
    }

    fn kill_range(&mut self, start: usize, end: usize) {
        if start >= end {
            return;
        }
        self.push_undo();
        self.history_nav = HistoryNavState::Inactive;
        self.kill_ring = self.text[start..end].to_string();
        self.text_revision = self.text_revision.wrapping_add(1);
        self.text.replace_range(start..end, "");
        self.cursor = start;
    }

    fn move_cursor_to_line_col(&mut self, line_start: usize, line_end: usize, target_col: usize) {
        let mut next = line_start + offset_at_width(&self.text[line_start..line_end], target_col);
        if let Some((start, end)) = self.paste_span_containing(next)
            && next < end
        {
            next = start;
        }
        self.cursor = next;
    }

    pub fn delete_word_backward(&mut self) {
        let target = self.find_word_left();
        self.kill_range(target, self.cursor);
    }

    pub fn delete_to_line_start(&mut self) {
        let line_start = self.line_start_at(self.cursor);
        self.kill_range(line_start, self.cursor);
    }

    pub fn delete_to_line_end(&mut self) {
        let line_end = self.line_end_at(self.cursor);
        self.kill_range(self.cursor, line_end);
    }

    /// 粘回最近一次剪切（Ctrl+W / Ctrl+U / Ctrl+K）的内容（Emacs KillRing）。
    pub fn yank(&mut self) -> bool {
        if self.kill_ring.is_empty() {
            return false;
        }
        let text = self.kill_ring.clone();
        self.insert_str(&text);
        true
    }

    pub fn move_left(&mut self) {
        if self.cursor == 0 {
            return;
        }
        if let Some((start, _)) = self.paste_span_containing(self.cursor) {
            self.cursor = start;
            return;
        }
        if let Some((prev_idx, _)) = self.text[..self.cursor].char_indices().next_back() {
            self.cursor = prev_idx;
        }
    }

    pub fn move_right(&mut self) {
        if self.cursor >= self.text.len() {
            return;
        }
        if let Some((_, end)) = self.paste_span_starting_at(self.cursor) {
            self.cursor = end;
            return;
        }
        if let Some(ch) = self.text[self.cursor..].chars().next() {
            self.cursor += ch.len_utf8();
        }
    }

    fn find_word_left(&self) -> usize {
        if self.cursor == 0 {
            return 0;
        }
        if let Some((start, _)) = self.paste_span_containing(self.cursor) {
            return start;
        }
        let prefix = &self.text[..self.cursor];
        let mut iter = prefix.char_indices().rev().peekable();
        while let Some(&(_, ch)) = iter.peek() {
            if ch.is_whitespace() {
                iter.next();
            } else {
                break;
            }
        }
        let mut target = 0usize;
        for (idx, ch) in iter {
            if ch.is_whitespace() {
                break;
            }
            target = idx;
        }
        if let Some((start, _)) = self.paste_span_containing(target) {
            return start;
        }
        target
    }

    fn find_word_right(&self) -> usize {
        if self.cursor >= self.text.len() {
            return self.text.len();
        }
        if let Some((_, end)) = self.paste_span_starting_at(self.cursor) {
            return end;
        }
        let suffix = &self.text[self.cursor..];
        let mut iter = suffix.char_indices().peekable();
        while let Some(&(_, ch)) = iter.peek() {
            if !ch.is_whitespace() {
                iter.next();
            } else {
                break;
            }
        }
        while let Some(&(idx, ch)) = iter.peek() {
            if ch.is_whitespace() {
                iter.next();
            } else {
                let target = self.cursor + idx;
                if let Some((_, end)) = self.paste_span_containing(target)
                    && target < end
                {
                    return end;
                }
                return target;
            }
        }
        self.text.len()
    }

    pub fn move_word_left(&mut self) {
        self.cursor = self.find_word_left();
    }

    pub fn move_word_right(&mut self) {
        self.cursor = self.find_word_right();
    }

    pub fn move_home(&mut self) {
        self.cursor = self.line_start_at(self.cursor);
    }

    pub fn move_end(&mut self) {
        self.cursor = self.line_end_at(self.cursor);
    }

    /// 向上移动一行；若已在首行则向上翻找历史输入。
    pub fn move_up(&mut self) {
        let line_start = self.line_start_at(self.cursor);
        if line_start == 0 {
            self.recall_prev_history();
            return;
        }
        let target_col = display_width(&self.text[line_start..self.cursor]);
        let prev_end = line_start - 1;
        let prev_start = self.line_start_at(prev_end);
        self.move_cursor_to_line_col(prev_start, prev_end, target_col);
    }

    /// 向下移动一行；若已在末行且处于历史回溯中则向下恢复。
    pub fn move_down(&mut self) {
        let Some(nl_rel) = self.text[self.cursor..].find('\n') else {
            self.recall_next_history();
            return;
        };
        let line_start = self.line_start_at(self.cursor);
        let target_col = display_width(&self.text[line_start..self.cursor]);
        let next_start = self.cursor + nl_rel + 1;
        let next_end = self.line_end_at(next_start);
        self.move_cursor_to_line_col(next_start, next_end, target_col);
    }

    fn recall_prev_history(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let next_idx = match &mut self.history_nav {
            HistoryNavState::Inactive => {
                let idx = self.history.len() - 1;
                self.history_nav = HistoryNavState::Recalling {
                    index: idx,
                    draft_text: std::mem::take(&mut self.text),
                    draft_cursor: self.cursor,
                    draft_pastes: std::mem::take(&mut self.pastes),
                    draft_paste_seq: self.paste_seq,
                    draft_image_seq: self.image_seq,
                };
                self.image_seq = 0;
                idx
            }
            HistoryNavState::Recalling { index, .. } => {
                *index = index.saturating_sub(1);
                *index
            }
        };
        self.text_revision = self.text_revision.wrapping_add(1);
        self.text = self.history[next_idx].clone();
        self.cursor = self.text.len();
    }

    fn recall_next_history(&mut self) {
        let len = self.history.len();
        match &self.history_nav {
            HistoryNavState::Inactive => return,
            HistoryNavState::Recalling { index, .. } if index + 1 < len => {
                let next_idx = index + 1;
                if let HistoryNavState::Recalling { index, .. } = &mut self.history_nav {
                    *index = next_idx;
                }
                self.text_revision = self.text_revision.wrapping_add(1);
                self.text = self.history[next_idx].clone();
                self.cursor = self.text.len();
                return;
            }
            HistoryNavState::Recalling { .. } => {}
        }
        if let HistoryNavState::Recalling {
            draft_text,
            draft_cursor,
            draft_pastes,
            draft_paste_seq,
            draft_image_seq,
            ..
        } = std::mem::take(&mut self.history_nav)
        {
            self.text_revision = self.text_revision.wrapping_add(1);
            self.text = draft_text;
            self.cursor = draft_cursor.min(self.text.len());
            self.pastes = draft_pastes;
            self.paste_seq = self.paste_seq.max(draft_paste_seq);
            self.image_seq = draft_image_seq;
        }
    }

    pub fn bash_mode(&self) -> Option<BashInputMode> {
        BashInputMode::from_input(&self.text)
    }

    /// 检测光标当前是否处于 `/` 命令首行前缀或 `@` 文件引用片段中，返回 `(token_start_byte, query)`。
    pub fn active_slash_trigger(&self) -> Option<(usize, String)> {
        if self.bash_mode().is_some() || !self.text.starts_with('/') {
            return None;
        }
        let up_to_cursor = &self.text[..self.cursor];
        if up_to_cursor.chars().any(char::is_whitespace) {
            return None;
        }
        let token = &up_to_cursor[1..];
        // 对齐 pi / dsh-TUI：包含 `/` 时代表输入文件系统路径（如 `/Users/...`），不弹出命令补全
        if token.contains('/') {
            return None;
        }
        Some((0, token.to_string()))
    }

    pub fn active_mention_caret(&self) -> Option<MentionCaret> {
        mention_at_caret(&self.text, self.cursor)
    }

    pub fn active_mention_trigger(&self) -> Option<(usize, String)> {
        self.active_mention_caret().map(|m| (m.start, m.query))
    }

    /// 按终端显示列宽对输入文本折行，并计算物理光标位置 `(row, col)`。
    pub fn layout(&self, max_width: u16) -> InputLayout {
        let index = CachedInputLayout::new(
            &self.text,
            self.text_revision,
            usize::from(max_width.max(1)),
        );
        let view = index.view(&self.text, self.cursor);
        InputLayout {
            lines: (0..view.line_count())
                .filter_map(|i| view.line(i).map(str::to_owned))
                .collect(),
            cursor_row: view.cursor_row.min(u16::MAX as usize) as u16,
            cursor_col: view.cursor_col,
        }
    }

    pub fn layout_cached(&mut self, max_width: u16) -> InputLayoutView<'_> {
        let width = usize::from(max_width.max(1));
        if self
            .layout_cache
            .as_ref()
            .is_none_or(|c| c.revision != self.text_revision || c.width != width)
        {
            self.layout_cache = Some(CachedInputLayout::new(
                &self.text,
                self.text_revision,
                width,
            ));
        }
        self.layout_cache
            .as_ref()
            .unwrap()
            .view(&self.text, self.cursor)
    }
}

pub fn char_width(ch: char) -> usize {
    UnicodeWidthChar::width(ch).unwrap_or(0)
}

pub fn display_width(s: &str) -> usize {
    s.chars().map(char_width).sum()
}

pub(crate) fn truncate_right_display(text: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if display_width(text) <= max_width {
        return text.to_string();
    }
    if max_width == 1 {
        return "…".to_string();
    }
    let target = max_width - 1;
    let mut out = String::new();
    let mut cur = 0usize;
    for ch in text.chars() {
        let w = char_width(ch);
        if cur + w > target {
            break;
        }
        out.push(ch);
        cur += w;
    }
    out.push('…');
    out
}

pub(crate) fn truncate_left_display(s: &str, max_cols: usize) -> String {
    if display_width(s) <= max_cols {
        return s.to_string();
    }
    if max_cols == 0 {
        return String::new();
    }
    if max_cols == 1 {
        return "…".to_string();
    }
    let budget = max_cols - 1;
    let mut rev_chars = Vec::new();
    let mut used = 0usize;
    for ch in s.chars().rev() {
        let w = char_width(ch);
        if used + w > budget {
            break;
        }
        used += w;
        rev_chars.push(ch);
    }
    let mut out = String::with_capacity(max_cols);
    out.push('…');
    for ch in rev_chars.into_iter().rev() {
        out.push(ch);
    }
    out
}

fn offset_at_width(line: &str, target_col: usize) -> usize {
    let mut col = 0usize;
    for (idx, ch) in line.char_indices() {
        let w = char_width(ch);
        if col + w > target_col {
            return idx;
        }
        col += w;
    }
    line.len()
}
