use std::collections::{HashMap, VecDeque};
use std::ops::Range;
use std::sync::Arc;

use mizar_llm_types::ImageAttachment;
use ratatui::buffer::CellWidth;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthChar;

use crate::app::BashInputMode;
use crate::mentions::{MentionCaret, mention_at_caret};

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
    widest_row: u16,
    rows: Vec<Range<usize>>,
}

impl CachedInputLayout {
    fn new(text: &str, revision: u64, width: usize) -> Self {
        let mut rows = Vec::new();
        let (mut start, mut col, mut widest_row) = (0, 0, 0);
        for (i, symbol) in text.grapheme_indices(true) {
            if symbol.ends_with('\n') {
                // End targets the LF byte even when CRLF is a single grapheme.
                let next = i + symbol.len();
                rows.push(start..next - 1);
                start = next;
                col = 0;
            } else {
                let w = grapheme_width(symbol);
                if w > 0 && col > 0 && col + w > width {
                    rows.push(start..i);
                    start = i;
                    col = 0;
                }
                col += w;
                widest_row = widest_row.max(col);
            }
        }
        rows.push(start..text.len());
        Self {
            revision,
            width,
            widest_row: widest_row.min(width) as u16,
            rows,
        }
    }

    fn view<'a>(&'a self, text: &'a str, cursor: usize) -> InputLayoutView<'a> {
        let row = self.rows.partition_point(|r| r.end < cursor);
        let col = text_cell_width(&text[self.rows[row].start..cursor]);
        let split = col >= self.width;
        let extra = split
            && self
                .rows
                .get(row + 1)
                .is_none_or(|next| next.start != self.rows[row].end);
        InputLayoutView {
            text,
            rows: &self.rows,
            widest_row: self.widest_row,
            revision: self.revision,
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
    pub(crate) widest_row: u16,
    pub(crate) revision: u64,
    pub cursor_row: usize,
    pub cursor_col: u16,
}

impl<'a> InputLayoutView<'a> {
    pub fn line_count(&self) -> usize {
        self.rows.len() + usize::from(self.extra)
    }

    pub fn line(&self, idx: usize) -> Option<&'a str> {
        self.line_range(idx).map(|r| &self.text[r])
    }

    pub(crate) fn is_soft_wrap(&self, idx: usize) -> bool {
        self.line_range(idx)
            .is_some_and(|r| r.start > 0 && self.text.as_bytes()[r.start - 1] != b'\n')
    }

    fn line_range(&self, mut idx: usize) -> Option<Range<usize>> {
        if let Some((row, at)) = self.split {
            if idx == row {
                return Some(self.rows[row].start..at);
            }
            if idx == row + 1 {
                let end = if self.extra {
                    self.rows[row].end
                } else {
                    self.rows[row + 1].end
                };
                return Some(at..end);
            }
            if idx > row && self.extra {
                idx -= 1;
            }
        }
        self.rows.get(idx).cloned()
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

#[derive(Debug, Default, Clone)]
pub struct TextInput {
    text: String,
    cursor: usize,
    history: Vec<Arc<str>>,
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

    pub fn history_snapshot(&self) -> Arc<[Arc<str>]> {
        Arc::from(self.history.as_slice())
    }

    pub fn history(&self) -> &[Arc<str>] {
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

    pub fn expand_text(&self) -> String {
        let mut out = self.text.clone();
        for entry in self.pastes.values() {
            if entry.image.is_none() {
                out = out.replace(&entry.token, &entry.raw);
            }
        }
        out
    }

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
        if self.history.last().map(AsRef::as_ref) != Some(trimmed) {
            const MAX_HISTORY: usize = 500;
            if self.history.len() == MAX_HISTORY {
                self.history.remove(0);
            }
            self.history.push(Arc::from(trimmed));
        }
    }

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
        if let Some((prev_idx, _)) = self.text[..self.cursor].grapheme_indices(true).next_back() {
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
        if let Some(symbol) = self.text[self.cursor..].graphemes(true).next() {
            let end = self.cursor + symbol.len();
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

    pub fn delete_to_line_end(&mut self) {
        let line_end = self.line_end_at(self.cursor);
        self.kill_range(self.cursor, line_end);
    }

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
        if let Some((prev_idx, _)) = self.text[..self.cursor].grapheme_indices(true).next_back() {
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
        if let Some(symbol) = self.text[self.cursor..].graphemes(true).next() {
            self.cursor += symbol.len();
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

    pub fn move_up(&mut self) {
        let line_start = self.line_start_at(self.cursor);
        if line_start == 0 {
            self.recall_prev_history();
            return;
        }
        let target_col = text_cell_width(&self.text[line_start..self.cursor]);
        let prev_end = line_start - 1;
        let prev_start = self.line_start_at(prev_end);
        self.move_cursor_to_line_col(prev_start, prev_end, target_col);
    }

    pub fn move_down(&mut self) {
        let Some(nl_rel) = self.text[self.cursor..].find('\n') else {
            self.recall_next_history();
            return;
        };
        let line_start = self.line_start_at(self.cursor);
        let target_col = text_cell_width(&self.text[line_start..self.cursor]);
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
        self.text = self.history[next_idx].to_string();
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
                self.text = self.history[next_idx].to_string();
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

    pub fn active_slash_trigger(&self) -> Option<(usize, String)> {
        if self.bash_mode().is_some() || !self.text.starts_with('/') {
            return None;
        }
        if self.cursor == 0 {
            return None;
        }
        let up_to_cursor = &self.text[..self.cursor];
        if up_to_cursor.chars().any(char::is_whitespace) {
            return None;
        }
        let token = &up_to_cursor[1..];
        if token.contains('/') {
            return None;
        }
        Some((0, token.to_string()))
    }

    pub fn active_mention_caret(&self) -> Option<MentionCaret> {
        mention_at_caret(&self.text, self.cursor)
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

// Mirror Buffer::set_stringn so wrapping, cursor positions and link columns agree
// with the terminal cells occupied by joined emoji and combining marks.
pub(crate) fn grapheme_width(symbol: &str) -> usize {
    if symbol.contains(char::is_control) {
        0
    } else {
        usize::from(symbol.cell_width())
    }
}

pub(crate) fn text_cell_width(text: &str) -> usize {
    text.graphemes(true).map(grapheme_width).sum()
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
    for (idx, symbol) in line.grapheme_indices(true) {
        let w = grapheme_width(symbol);
        if col + w > target_col {
            return idx;
        }
        col += w;
    }
    line.len()
}
