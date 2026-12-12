//! 对话流的常驻行高索引、视口富文本缓存与正在追加的 Markdown。

use std::collections::HashMap;
use std::sync::Arc;

use crate::emphasis::EmphasisConfig;
use crate::markdown::{RenderedLine, StreamingMarkdown};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemRenderKey {
    pub revision: u64,
    pub has_reasoning: bool,
    pub reasoning_len: usize,
    pub text_len: usize,
    pub folded_lines: usize,
}

pub const MAX_CACHED_RENDER_ITEMS: usize = 96;

#[derive(Debug, Clone)]
pub struct CachedItemLines {
    pub key: ItemRenderKey,
    pub lines: Arc<Vec<RenderedLine>>,
}

#[derive(Debug, Default, Clone)]
pub(crate) struct AssistantRows {
    pub generation: u64,
    pub reasoning: StreamingMarkdown,
    pub body: StreamingMarkdown,
    pub leading: Vec<RenderedLine>,
    pub heading: Option<(usize, bool)>,
    pub blank: RenderedLine,
}

impl AssistantRows {
    fn head_len(&self) -> usize {
        self.reasoning.len() + self.leading.len()
    }
    fn separator(&self) -> usize {
        usize::from(self.head_len() > 0 && self.body.len() > 0)
    }
    pub fn len(&self) -> usize {
        self.head_len() + self.separator() + self.body.len() + 1
    }
    pub fn row_with_part(&self, i: usize) -> (&RenderedLine, bool) {
        if i < self.reasoning.len() {
            return (self.reasoning.row(i), true);
        }
        if i < self.head_len() {
            return (&self.leading[i - self.reasoning.len()], true);
        }
        let body_start = self.head_len() + self.separator();
        if i >= body_start && i < body_start + self.body.len() {
            (self.body.row(i - body_start), false)
        } else {
            (&self.blank, false)
        }
    }
}

/// Fenwick nodes cover the unarchived suffix in Inline mode and all items in Fullscreen.
#[derive(Debug, Default, Clone)]
pub struct TranscriptRenderCache {
    heights: HashMap<usize, (ItemRenderKey, usize)>,
    entries: HashMap<usize, (CachedItemLines, u64)>,
    pub(crate) stream: Option<AssistantRows>,
    pub(crate) welcome_rows: usize,
    layout: Option<(usize, usize, EmphasisConfig, bool, bool)>,
    first: usize,
    sums: Vec<usize>,
    clock: u64,
}

impl TranscriptRenderCache {
    pub fn clear(&mut self) {
        *self = Self::default();
    }
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.heights.is_empty()
    }
    pub fn height_count(&self) -> usize {
        self.heights.len()
    }
    pub(crate) fn measured_end(&self) -> usize {
        self.first + self.sums.len()
    }

    pub(crate) fn measured_height(&self, idx: usize) -> Option<usize> {
        self.heights.get(&idx).map(|(_, h)| *h)
    }

    pub(crate) fn anchor(&self, scroll: usize) -> Option<(usize, usize)> {
        let row = scroll.checked_sub(self.welcome_rows)?;
        let i = self.item_at(row);
        (i < self.measured_end()).then(|| (i, row - self.top(i)))
    }

    pub(crate) fn invalidate_layout(&mut self) {
        // 下次 configure 前保留旧高度，用于求取回看锚点。
        self.layout = None;
    }

    pub(crate) fn append_estimate(&mut self, height: usize) {
        let i = self.sums.len() + 1;
        let base = self.first + (i & (i - 1));
        self.sums
            .push(self.top(self.measured_end()) - self.top(base) + height);
    }

    pub(crate) fn configure(
        &mut self,
        first: usize,
        width: usize,
        emphasis: EmphasisConfig,
        thinking: bool,
        expanded: bool,
    ) {
        let layout = (first, width, emphasis, thinking, expanded);
        if self.layout != Some(layout) {
            self.clear();
            self.first = first;
            self.layout = Some(layout);
        }
    }

    pub(crate) fn truncate(&mut self, end: usize) {
        for i in end.max(self.first)..self.measured_end() {
            self.heights.remove(&i);
            self.entries.remove(&i);
        }
        self.sums.truncate(end.saturating_sub(self.first));
        self.stream = None;
    }

    pub fn invalidate_item(&mut self, idx: usize) {
        if idx >= self.first && idx < self.measured_end() {
            self.heights.remove(&idx);
            self.entries.remove(&idx);
        }
    }

    pub(crate) fn top(&self, item: usize) -> usize {
        let mut i = item.saturating_sub(self.first).min(self.sums.len());
        let mut sum = 0;
        while i > 0 {
            sum += self.sums[i - 1];
            i &= i - 1;
        }
        sum
    }

    pub(crate) fn item_at(&self, row: usize) -> usize {
        let (mut i, mut sum) = (0, 0);
        let mut step = self.sums.len().next_power_of_two();
        while step > 0 {
            let next = i + step;
            if next <= self.sums.len() && self.sums[next - 1] <= row - sum {
                sum += self.sums[next - 1];
                i = next;
            }
            step >>= 1;
        }
        self.first + i
    }

    pub fn get_height(&self, idx: usize, key: &ItemRenderKey) -> Option<usize> {
        self.heights
            .get(&idx)
            .filter(|(k, _)| k == key)
            .map(|(_, n)| *n)
    }

    pub fn record_height_only(&mut self, idx: usize, key: ItemRenderKey, height: usize) {
        let mut i = idx - self.first + 1;
        if i == self.sums.len() + 1 {
            self.append_estimate(height);
        } else {
            let old = self.top(idx + 1) - self.top(idx);
            if height != old {
                while i <= self.sums.len() {
                    self.sums[i - 1] = self.sums[i - 1] - old + height;
                    i += i.isolate_lowest_one();
                }
            }
        }
        self.heights.insert(idx, (key, height));
    }

    pub fn get_lines(&mut self, idx: usize, key: &ItemRenderKey) -> Option<Arc<Vec<RenderedLine>>> {
        let (entry, used) = self.entries.get_mut(&idx)?;
        if &entry.key != key {
            return None;
        }
        self.clock = self.clock.wrapping_add(1);
        *used = self.clock;
        Some(Arc::clone(&entry.lines))
    }

    pub fn insert_lines(&mut self, idx: usize, key: ItemRenderKey, lines: Arc<Vec<RenderedLine>>) {
        self.record_height_only(idx, key.clone(), lines.len());
        self.clock = self.clock.wrapping_add(1);
        self.entries
            .insert(idx, (CachedItemLines { key, lines }, self.clock));
        if self.entries.len() > MAX_CACHED_RENDER_ITEMS
            && let Some((&old, _)) = self.entries.iter().min_by_key(|(_, (_, used))| *used)
        {
            self.entries.remove(&old);
        }
    }
}
