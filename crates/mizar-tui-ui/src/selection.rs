use std::io::Write;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

use ratatui::buffer::{Buffer, CellWidth};
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::Line;

use crate::app::TextAnchor;
use crate::theme::Theme;

const MULTI_CLICK_MS: Duration = Duration::from_millis(450);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionPane {
    Chat,
    SidePanel,
    Input,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SelectionGranularity {
    #[default]
    Char,
    Word,
    Line,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellPoint {
    pub col: u16,
    pub row: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LogicalRow {
    ChatItem { item: usize, line: usize },
    SidePanel(usize),
    Screen(u16),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct LogicalPoint {
    pub row: LogicalRow,
    pub col: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragScrollDir {
    Up(u16),
    Down(u16),
}

#[derive(Debug, Clone)]
pub struct SelectableRowSpan {
    pub pane: SelectionPane,
    pub row: u16,
    pub logical_row: LogicalRow,
    pub col_start: u16,
    pub col_end: u16,
    pub soft_wrapped: bool,
}

#[derive(Debug, Default, Clone)]
pub struct SelectionGeometry {
    pub chat_rect: Option<Rect>,
    pub chat_sticky_rows: u16,
    pub chat_has_gutter: bool,
    pub side_panel_rect: Option<Rect>,
    pub side_panel_body_rect: Option<Rect>,
    pub side_panel_max_scroll: usize,
    pub input_rect: Option<Rect>,
    pub rows: Vec<SelectableRowSpan>,
}

impl SelectionGeometry {
    pub fn clear(&mut self) {
        self.chat_rect = None;
        self.chat_sticky_rows = 0;
        self.chat_has_gutter = false;
        self.side_panel_rect = None;
        self.side_panel_body_rect = None;
        self.side_panel_max_scroll = 0;
        self.input_rect = None;
        self.rows.clear();
    }

    pub fn push_row(
        &mut self,
        pane: SelectionPane,
        row: u16,
        logical_row: LogicalRow,
        col_start: u16,
        col_end: u16,
        soft_wrapped: bool,
    ) {
        // Empty input rows represent real newlines or the cursor just past a
        // full-width line. Keep their geometry without copying a padding cell.
        if col_end > col_start || (pane == SelectionPane::Input && col_end == col_start) {
            self.rows.push(SelectableRowSpan {
                pane,
                row,
                logical_row,
                col_start,
                col_end,
                soft_wrapped,
            });
        }
    }

    pub fn pane_rect(&self, pane: SelectionPane) -> Option<Rect> {
        match pane {
            SelectionPane::Chat => self.chat_rect,
            SelectionPane::SidePanel => self.side_panel_body_rect,
            SelectionPane::Input => self.input_rect,
        }
    }

    pub fn pane_at(&self, col: u16, row: u16) -> Option<(SelectionPane, Rect)> {
        if let Some(r) = self.side_panel_body_rect
            && rect_contains(r, col, row)
        {
            return Some((SelectionPane::SidePanel, r));
        }
        if let Some(r) = self.chat_rect
            && rect_contains(r, col, row)
            && row >= r.y.saturating_add(self.chat_sticky_rows)
        {
            return Some((SelectionPane::Chat, r));
        }
        if let Some(r) = self.input_rect
            && rect_contains(r, col, row)
        {
            return Some((SelectionPane::Input, r));
        }
        None
    }

    pub(crate) fn sync_selection_fence(&self, sel: &mut SelectionState) -> bool {
        let Some(pane) = sel.pane else {
            return true;
        };
        let Some(rect) = self.pane_rect(pane) else {
            return false;
        };
        let Some(old) = sel.fence else {
            return false;
        };
        let same_cols = rect.x == old.x && rect.width == old.width;
        let valid = match pane {
            SelectionPane::Input => rect == old,
            SelectionPane::Chat => rect.width == old.width,
            SelectionPane::SidePanel => same_cols,
        };
        if valid {
            sel.fence = Some(rect);
        }
        valid
    }

    pub fn row_meta(&self, pane: SelectionPane, row: u16) -> Option<&SelectableRowSpan> {
        self.rows.iter().find(|r| r.pane == pane && r.row == row)
    }

    pub fn nearest_row(&self, pane: SelectionPane, screen_row: u16) -> Option<&SelectableRowSpan> {
        let mut first: Option<&SelectableRowSpan> = None;
        let mut last: Option<&SelectableRowSpan> = None;
        let mut best: Option<&SelectableRowSpan> = None;
        let mut best_dist = u16::MAX;
        for meta in self.rows.iter().filter(|r| r.pane == pane) {
            if meta.row == screen_row {
                return Some(meta);
            }
            if first.is_none_or(|f| meta.row < f.row) {
                first = Some(meta);
            }
            if last.is_none_or(|l| meta.row > l.row) {
                last = Some(meta);
            }
            let dist = meta.row.abs_diff(screen_row);
            if dist < best_dist {
                best_dist = dist;
                best = Some(meta);
            }
        }
        if let Some(f) = first
            && screen_row < f.row
        {
            return Some(f);
        }
        if let Some(l) = last
            && screen_row > l.row
        {
            return Some(l);
        }
        best
    }

    fn autoscroll_bounds(&self, pane: SelectionPane) -> Option<(u16, u16)> {
        match pane {
            SelectionPane::Chat => {
                let r = self.chat_rect?;
                if r.height == 0 {
                    return None;
                }
                let top = r.y.saturating_add(self.chat_sticky_rows);
                let bottom = r.y.saturating_add(r.height).saturating_sub(1);
                (top <= bottom).then_some((top, bottom))
            }
            SelectionPane::SidePanel => {
                let r = self.side_panel_body_rect?;
                if r.height == 0 {
                    return None;
                }
                Some((r.y, r.y.saturating_add(r.height).saturating_sub(1)))
            }
            SelectionPane::Input => None,
        }
    }
}

pub(crate) fn rect_contains(r: Rect, col: u16, row: u16) -> bool {
    col >= r.x && col < r.x + r.width && row >= r.y && row < r.y + r.height
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct InputLayoutKey {
    rect: Rect,
    text_x: u16,
    scroll_y: usize,
    revision: u64,
}

// Keep the source range even when one or both endpoints fall inside hidden spaces.
#[derive(Debug, Clone)]
pub(crate) struct ChatAnchors {
    pub start: TextAnchor,
    pub end: TextAnchor,
    pub reversed: bool,
    pub leading_spaces: usize,
    pub table: Option<Box<crate::app::TableSelection>>,
}

#[derive(Debug, Default, Clone)]
pub struct SelectionState {
    input_layout: Option<InputLayoutKey>,
    pub(crate) chat_anchors: Option<ChatAnchors>,
    pub anchor: Option<LogicalPoint>,
    pub focus: Option<LogicalPoint>,
    pub dragging: bool,
    pub moved: bool,
    pub granularity: SelectionGranularity,
    pub pane: Option<SelectionPane>,
    pub fence: Option<Rect>,
    drag_pointer: Option<CellPoint>,
    press_row: Option<u16>,
    moved_vertically: bool,
    resume_auto_scroll_on_empty: bool,
    autoscroll_dir_up: Option<bool>,
    autoscroll_ticks: u16,
    pending_drag_sync: bool,
    origin_unit: Option<(LogicalPoint, LogicalPoint)>,
    shift_anchor: Option<(SelectionPane, LogicalPoint)>,
    last_click_at: Option<Instant>,
    last_click_pos: Option<CellPoint>,
    last_click_word: Option<(LogicalRow, u16, u16)>,
    last_click_pane: Option<SelectionPane>,
    click_count: u8,
}

impl SelectionState {
    // The same screen cells can refer to different text after a resize or an edit
    // that bypasses keyboard handling (e.g. yank or file completion).
    pub(crate) fn sync_input_layout(
        &mut self,
        rect: Rect,
        text_x: u16,
        scroll_y: usize,
        revision: u64,
    ) {
        let key = InputLayoutKey {
            rect,
            text_x,
            scroll_y,
            revision,
        };
        if self.input_layout.replace(key) == Some(key) {
            return;
        }
        if self.pane == Some(SelectionPane::Input) {
            self.clear();
        }
        if matches!(self.shift_anchor, Some((SelectionPane::Input, _))) {
            self.shift_anchor = None;
        }
        if self.last_click_pane == Some(SelectionPane::Input) {
            self.last_click_at = None;
            self.click_count = 0;
        }
    }

    pub fn is_active(&self) -> bool {
        // Esc still owns the selection when a wrap hides all selected spaces.
        self.chat_anchors.is_some() || self.normalized_bounds().is_some()
    }

    pub fn clear(&mut self) {
        self.chat_anchors = None;
        self.anchor = None;
        self.focus = None;
        self.dragging = false;
        self.moved = false;
        self.granularity = SelectionGranularity::Char;
        self.pane = None;
        self.fence = None;
        self.drag_pointer = None;
        self.press_row = None;
        self.moved_vertically = false;
        self.resume_auto_scroll_on_empty = false;
        self.autoscroll_dir_up = None;
        self.autoscroll_ticks = 0;
        self.pending_drag_sync = false;
        self.origin_unit = None;
        self.shift_anchor = None;
    }

    pub(crate) fn reflow_chat(
        &mut self,
        rect: Rect,
        anchors: ChatAnchors,
        start: LogicalPoint,
        end: LogicalPoint,
    ) {
        let (anchor, focus) = if anchors.reversed {
            (end, start)
        } else {
            (start, end)
        };
        self.chat_anchors = Some(anchors);
        self.stop_dragging();
        self.origin_unit = None;
        self.shift_anchor = None;
        self.last_click_at = None;
        self.anchor = Some(anchor);
        self.focus = Some(focus);
        self.fence = Some(rect);
    }

    pub fn stop_dragging(&mut self) {
        self.dragging = false;
        self.drag_pointer = None;
        self.press_row = None;
        self.moved_vertically = false;
        self.autoscroll_dir_up = None;
        self.autoscroll_ticks = 0;
        self.pending_drag_sync = false;
    }

    pub(crate) fn set_resume_auto_scroll_on_empty(&mut self, resume: bool) {
        self.resume_auto_scroll_on_empty = resume;
    }

    pub(crate) fn take_resume_auto_scroll_on_empty(&mut self) -> bool {
        std::mem::take(&mut self.resume_auto_scroll_on_empty)
    }

    pub fn mark_pending_drag_sync(&mut self) {
        if self.dragging {
            self.moved = true;
            self.pending_drag_sync = true;
        }
    }

    pub(crate) fn take_pending_drag_sync(&mut self) -> bool {
        std::mem::take(&mut self.pending_drag_sync)
    }

    fn set_unit_selection(&mut self, start: LogicalPoint, end: LogicalPoint) {
        self.origin_unit = Some((start, end));
        self.anchor = Some(start);
        self.focus = Some(end);
    }

    fn extend_unit_selection(&mut self, unit_start: LogicalPoint, unit_end: LogicalPoint) {
        if let Some((orig_start, orig_end)) = self.origin_unit {
            if unit_start < orig_start {
                self.anchor = Some(orig_end);
                self.focus = Some(unit_start);
            } else {
                self.anchor = Some(orig_start);
                self.focus = Some(unit_end);
            }
        } else {
            self.focus = Some(unit_end);
        }
    }

    pub fn shift_extend(
        &mut self,
        col: u16,
        row: u16,
        geom: &SelectionGeometry,
        buf: Option<&Buffer>,
    ) -> bool {
        let Some((pane, rect)) = geom.pane_at(col, row) else {
            return false;
        };
        if self.anchor.is_some() && self.pane == Some(pane) {
            self.fence = Some(rect);
        } else if let Some((saved_pane, saved_anchor)) = self.shift_anchor
            && saved_pane == pane
        {
            self.pane = Some(pane);
            self.fence = Some(rect);
            self.granularity = SelectionGranularity::Char;
            self.anchor = Some(saved_anchor);
            self.focus = None;
            self.origin_unit = None;
        } else {
            return false;
        }
        self.chat_anchors = None;
        self.dragging = true;
        self.drag_pointer = Some(CellPoint { col, row });
        self.press_row = Some(row);
        self.moved_vertically = false;
        self.autoscroll_dir_up = None;
        self.autoscroll_ticks = 0;
        self.pending_drag_sync = false;
        self.last_click_at = None;
        self.last_click_word = None;
        self.click_count = 0;
        self.apply_drag_point(col, row, geom, buf);
        true
    }

    pub fn start_press(
        &mut self,
        col: u16,
        row: u16,
        geom: &SelectionGeometry,
        buf: Option<&Buffer>,
    ) {
        let Some((pane, rect)) = geom.pane_at(col, row) else {
            self.clear();
            self.shift_anchor = None;
            self.last_click_at = None;
            self.last_click_pos = None;
            self.last_click_word = None;
            self.last_click_pane = None;
            self.click_count = 0;
            return;
        };
        let Some(row_meta) = geom.nearest_row(pane, row) else {
            self.clear();
            return;
        };
        self.chat_anchors = None;
        let logical_row = row_meta.logical_row;
        let screen_row = row_meta.row;
        let clamped_col = col.clamp(rect.x, rect.x + rect.width.saturating_sub(1));
        let rel_col = clamped_col.saturating_sub(rect.x);
        let word_bounds = buf.map(|b| {
            let (c0, c1) = expand_word_bounds(b, rect, clamped_col, screen_row);
            (
                logical_row,
                c0.saturating_sub(rect.x),
                c1.saturating_sub(rect.x),
            )
        });

        let now = Instant::now();
        let same_word = word_bounds.is_some() && self.last_click_word == word_bounds;
        let same_cell = self
            .last_click_pos
            .is_some_and(|p| p.row == row && p.col.abs_diff(col) <= 1);
        let same_spot = self.last_click_pane == Some(pane)
            && self
                .last_click_at
                .is_some_and(|t| now.duration_since(t) <= MULTI_CLICK_MS)
            && (same_word || (word_bounds.is_none() && same_cell));
        self.click_count = if same_spot {
            (self.click_count % 3) + 1
        } else {
            1
        };
        self.last_click_at = Some(now);
        self.last_click_pos = Some(CellPoint { col, row });
        self.last_click_word = word_bounds;
        self.last_click_pane = Some(pane);

        self.pane = Some(pane);
        self.fence = Some(rect);
        self.dragging = true;
        self.moved = false;
        self.drag_pointer = Some(CellPoint { col, row });
        self.press_row = Some(row);
        self.moved_vertically = false;
        self.resume_auto_scroll_on_empty = false;
        self.autoscroll_dir_up = None;
        self.autoscroll_ticks = 0;
        self.pending_drag_sync = false;
        self.origin_unit = None;

        match self.click_count {
            2 => {
                self.granularity = SelectionGranularity::Word;
                let (c0, c1) = word_bounds
                    .map(|(_, lo, hi)| (lo, hi))
                    .unwrap_or((rel_col, rel_col));
                self.set_unit_selection(
                    LogicalPoint {
                        row: logical_row,
                        col: c0,
                    },
                    LogicalPoint {
                        row: logical_row,
                        col: c1,
                    },
                );
            }
            3 => {
                self.granularity = SelectionGranularity::Line;
                let c0 = row_meta.col_start.saturating_sub(rect.x);
                let c1 = row_meta
                    .col_end
                    .saturating_sub(1)
                    .saturating_sub(rect.x)
                    .max(c0);
                self.set_unit_selection(
                    LogicalPoint {
                        row: logical_row,
                        col: c0,
                    },
                    LogicalPoint {
                        row: logical_row,
                        col: c1,
                    },
                );
            }
            _ => {
                self.granularity = SelectionGranularity::Char;
                let pt = LogicalPoint {
                    row: logical_row,
                    col: rel_col,
                };
                self.anchor = Some(pt);
                self.focus = None;
                self.shift_anchor = Some((pane, pt));
            }
        }
    }

    pub fn update_drag(
        &mut self,
        col: u16,
        row: u16,
        geom: &SelectionGeometry,
        buf: Option<&Buffer>,
    ) {
        if !self.dragging {
            return;
        }
        let prev = self.drag_pointer;
        self.drag_pointer = Some(CellPoint { col, row });
        if prev != Some(CellPoint { col, row }) {
            self.last_click_at = None;
            self.last_click_word = None;
            self.click_count = 0;
        }
        if self.press_row.is_some_and(|pr| pr != row) {
            self.moved_vertically = true;
        }
        if let Some(pane) = self.pane
            && let Some((top, bottom)) = geom.autoscroll_bounds(pane)
            && row > top
            && row < bottom
        {
            self.autoscroll_dir_up = None;
            self.autoscroll_ticks = 0;
        }
        self.apply_drag_point(col, row, geom, buf);
    }

    pub(crate) fn sync_drag_to_geometry(&mut self, geom: &SelectionGeometry, buf: Option<&Buffer>) {
        if !self.dragging {
            return;
        }
        let Some(ptr) = self.drag_pointer else {
            return;
        };
        self.apply_drag_point(ptr.col, ptr.row, geom, buf);
    }

    fn apply_drag_point(
        &mut self,
        col: u16,
        row: u16,
        geom: &SelectionGeometry,
        buf: Option<&Buffer>,
    ) {
        let Some(pane) = self.pane else {
            return;
        };
        let Some(fence) = self.fence else {
            return;
        };
        if fence.width == 0 || fence.height == 0 {
            return;
        }
        let Some(row_meta) = geom.nearest_row(pane, row) else {
            return;
        };
        let logical_row = row_meta.logical_row;
        let screen_row = row_meta.row;
        let clamped_col = if row < row_meta.row {
            fence.x
        } else if row > row_meta.row {
            fence.x + fence.width - 1
        } else {
            col.clamp(fence.x, fence.x + fence.width - 1)
        };
        let rel_col = clamped_col.saturating_sub(fence.x);
        self.moved = true;

        match self.granularity {
            SelectionGranularity::Char => {
                self.focus = Some(LogicalPoint {
                    row: logical_row,
                    col: rel_col,
                });
            }
            SelectionGranularity::Word => {
                let (c0, c1) = buf.map_or((clamped_col, clamped_col), |b| {
                    expand_word_bounds(b, fence, clamped_col, screen_row)
                });
                self.extend_unit_selection(
                    LogicalPoint {
                        row: logical_row,
                        col: c0.saturating_sub(fence.x),
                    },
                    LogicalPoint {
                        row: logical_row,
                        col: c1.saturating_sub(fence.x),
                    },
                );
            }
            SelectionGranularity::Line => {
                let row_start = LogicalPoint {
                    row: logical_row,
                    col: 0,
                };
                let row_end = LogicalPoint {
                    row: logical_row,
                    col: fence.width.saturating_sub(1),
                };
                self.extend_unit_selection(row_start, row_end);
            }
        }
    }

    pub fn needs_autoscroll(&self, geom: &SelectionGeometry) -> bool {
        if !self.dragging || !self.moved {
            return false;
        }
        let (Some(pane), Some(ptr)) = (self.pane, self.drag_pointer) else {
            return false;
        };
        let Some((top, bottom)) = geom.autoscroll_bounds(pane) else {
            return false;
        };
        if ptr.row < top || ptr.row > bottom {
            return true;
        }
        self.moved_vertically && (ptr.row == top || ptr.row == bottom)
    }

    pub fn advance_autoscroll_step(&mut self, geom: &SelectionGeometry) -> Option<DragScrollDir> {
        if !self.dragging || !self.moved {
            return None;
        }
        let (Some(pane), Some(ptr)) = (self.pane, self.drag_pointer) else {
            return None;
        };
        let (top, bottom) = geom.autoscroll_bounds(pane)?;

        let (is_up, base_step) = if ptr.row < top {
            let overshoot = top - ptr.row;
            (true, if overshoot == 1 { 2 } else { 4 })
        } else if ptr.row == top && self.moved_vertically {
            (true, 1)
        } else if ptr.row > bottom {
            let overshoot = ptr.row - bottom;
            let step = match overshoot {
                1 => 1,
                2..=3 => 2,
                _ => 4,
            };
            (false, step)
        } else if ptr.row == bottom && self.moved_vertically {
            (false, 1)
        } else {
            self.autoscroll_dir_up = None;
            self.autoscroll_ticks = 0;
            return None;
        };

        if self.autoscroll_dir_up == Some(is_up) {
            self.autoscroll_ticks = self.autoscroll_ticks.saturating_add(1);
        } else {
            self.autoscroll_dir_up = Some(is_up);
            self.autoscroll_ticks = 1;
        }
        let ramp = match self.autoscroll_ticks {
            0..=10 => 1,
            11..=25 => 2,
            _ => 4,
        };
        let step = base_step.max(ramp);
        Some(if is_up {
            DragScrollDir::Up(step)
        } else {
            DragScrollDir::Down(step)
        })
    }

    pub fn finish_release(&mut self) -> bool {
        if !self.dragging {
            return false;
        }
        self.stop_dragging();
        if self.granularity == SelectionGranularity::Char && !self.moved {
            let keep_resume = self.resume_auto_scroll_on_empty;
            let keep_shift_anchor = self.shift_anchor;
            self.clear();
            self.resume_auto_scroll_on_empty = keep_resume;
            self.shift_anchor = keep_shift_anchor;
            return false;
        }
        self.is_active()
    }

    pub fn normalized_bounds(&self) -> Option<(LogicalPoint, LogicalPoint)> {
        let a = self.anchor?;
        let f = self.focus?;
        if let Some(anchors) = &self.chat_anchors
            && anchors.table.is_none()
        {
            // When only whitespace was selected, wrapping can hide the whole range.
            let (start, end) = if anchors.reversed { (f, a) } else { (a, f) };
            return (start <= end).then_some((start, end));
        }
        if a <= f { Some((a, f)) } else { Some((f, a)) }
    }
}

fn is_word_char(sym: &str) -> bool {
    let Some(ch) = sym.chars().next() else {
        return false;
    };
    if ch.is_whitespace() {
        return false;
    }
    ch.is_alphanumeric() || matches!(ch, '/' | '-' | '+' | '\\' | '~' | '_' | '.' | ':' | '@')
}

fn expand_word_bounds(buf: &Buffer, fence: Rect, col: u16, row: u16) -> (u16, u16) {
    let min_x = fence.x;
    let max_x = (fence.x + fence.width).saturating_sub(1);
    let col = col.clamp(min_x, max_x);
    let row = row.clamp(fence.y, (fence.y + fence.height).saturating_sub(1));

    if !is_word_char(buf[(col, row)].symbol()) {
        return (col, col);
    }

    let mut lo = col;
    while lo > min_x {
        let prev = lo - 1;
        let sym = buf[(prev, row)].symbol();
        if sym.is_empty() || is_word_char(sym) {
            lo = prev;
        } else {
            break;
        }
    }
    let mut hi = col;
    while hi < max_x {
        let next = hi + 1;
        let sym = buf[(next, row)].symbol();
        if sym.is_empty() || is_word_char(sym) {
            hi = next;
        } else {
            break;
        }
    }
    (lo, hi)
}

pub fn paint_selection_overlay(
    buf: &mut Buffer,
    sel: &SelectionState,
    geom: &SelectionGeometry,
    theme: &Theme,
) {
    let Some((start, end)) = sel.normalized_bounds() else {
        return;
    };
    let Some(pane) = sel.pane else {
        return;
    };
    let area = buf.area;
    let fence = sel.fence.unwrap_or(area);
    let col_lo_fence = fence.x.max(area.x);
    let col_hi_fence = (fence.x + fence.width)
        .min(area.x + area.width)
        .saturating_sub(1);
    if col_hi_fence < col_lo_fence {
        return;
    }

    let table = sel.chat_anchors.as_ref().and_then(|a| a.table.as_ref());
    for meta in geom.rows.iter().filter(|r| r.pane == pane) {
        if meta.row < area.y || meta.row >= area.y + area.height {
            continue;
        }
        let mut paint = |c_start: u16, c_end: u16| {
            for col in c_start..=c_end {
                let cell = &mut buf[(col, meta.row)];
                if theme.truecolor {
                    cell.set_bg(theme.selection_bg);
                    cell.set_fg(theme.selection_fg);
                } else {
                    cell.modifier.insert(Modifier::REVERSED);
                }
            }
        };
        if let Some(table) = table {
            if let Some(spans) = table.highlights.get(&meta.logical_row) {
                for span in spans {
                    paint(
                        fence.x.saturating_add(span.start).max(col_lo_fence),
                        fence.x.saturating_add(span.end - 1).min(col_hi_fence),
                    );
                }
            }
            continue;
        }
        if meta.logical_row < start.row || meta.logical_row > end.row {
            continue;
        }
        let c_start = if meta.logical_row == start.row {
            fence.x.saturating_add(start.col).max(col_lo_fence)
        } else {
            col_lo_fence
        };
        let c_end = if meta.logical_row == end.row {
            fence.x.saturating_add(end.col).min(col_hi_fence)
        } else {
            col_hi_fence
        };
        let (c_start, c_end) = if pane == SelectionPane::Chat {
            (
                c_start.max(meta.col_start),
                c_end.min(meta.col_end.saturating_sub(1)),
            )
        } else {
            (c_start, c_end)
        };
        paint(c_start, c_end);
    }
}

pub(crate) fn extract_row_slice_from_buffer(
    buf: &Buffer,
    row: u16,
    c_start: u16,
    c_end: u16,
) -> String {
    let mut line_str = String::new();
    let mut col = c_start;
    while col <= c_end {
        if col >= buf.area.x + buf.area.width || row >= buf.area.y + buf.area.height {
            break;
        }
        let sym = buf[(col, row)].symbol();
        if sym.contains(['\x1b', '\u{10EEEE}']) {
            col += 1;
            continue;
        }
        let step = buf[(col, row)].cell_width().max(1);
        if sym == "\u{e0b6}" || sym == "\u{e0b4}" {
            col = col.saturating_add(step);
            continue;
        }
        if !sym.is_empty() {
            line_str.push_str(sym);
        }
        col = col.saturating_add(step);
    }
    line_str.replace('\u{00a0}', " ")
}

pub(crate) fn extract_line_slice(
    scratch: &mut Buffer,
    line: &Line<'_>,
    width: u16,
    col_lo: u16,
    col_hi: u16,
) -> String {
    if width == 0 || col_hi < col_lo {
        return String::new();
    }
    scratch.reset();
    let (end_x, _) = scratch.set_line(0, 0, line, width);
    let max_c = end_x.max(1).saturating_sub(1).min(width.saturating_sub(1));
    let c_start = col_lo.min(width.saturating_sub(1));
    let c_end = col_hi.min(max_c);
    if c_end < c_start {
        return String::new();
    }
    extract_row_slice_from_buffer(scratch, 0, c_start, c_end)
        .trim_end()
        .to_owned()
}

pub fn extract_selected_text(
    buf: &Buffer,
    sel: &SelectionState,
    geom: &SelectionGeometry,
) -> Option<String> {
    let (start, end) = sel.normalized_bounds()?;
    let pane = sel.pane?;
    let fence = sel.fence.unwrap_or(buf.area);

    let mut out = String::new();
    let mut first_emitted = true;

    for meta in geom.rows.iter().filter(|r| r.pane == pane) {
        if meta.logical_row < start.row || meta.logical_row > end.row {
            continue;
        }
        let row_min_c = meta.col_start;
        let row_max_c = meta.col_end.saturating_sub(1);
        let c_start = if meta.logical_row == start.row {
            fence.x.saturating_add(start.col).max(row_min_c)
        } else {
            row_min_c
        };
        let c_end = if meta.logical_row == end.row {
            fence.x.saturating_add(end.col).min(row_max_c)
        } else {
            row_max_c
        };
        let empty = meta.col_start == meta.col_end;
        if !empty && c_end < c_start {
            continue;
        }

        if !first_emitted && !meta.soft_wrapped {
            out.push('\n');
        }
        if !empty {
            let clean = extract_row_slice_from_buffer(buf, meta.row, c_start, c_end);
            // Input spans stop at the actual text, including spaces at a wrap.
            out.push_str(if pane == SelectionPane::Input {
                &clean
            } else {
                clean.trim_end()
            });
        }
        first_emitted = false;
    }

    if out.trim().is_empty() {
        None
    } else {
        Some(out)
    }
}

pub fn copy_to_clipboard(text: &str) -> Result<(), String> {
    if text.is_empty() {
        return Ok(());
    }
    let b64 = STANDARD.encode(text.as_bytes());
    let mut stdout = std::io::stdout();
    let _ = write!(stdout, "\x1b]52;c;{b64}\x07");
    let _ = stdout.flush();

    static PENDING: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
    static WORKER: std::sync::OnceLock<Option<std::thread::Thread>> = std::sync::OnceLock::new();
    if let Some(worker) = WORKER.get_or_init(|| {
        std::thread::Builder::new()
            .name("mizar-clipboard".into())
            .spawn(|| {
                loop {
                    let next = PENDING
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take();
                    if let Some(text) = next {
                        let _ = write_native_clipboard(&text);
                    } else {
                        std::thread::park();
                    }
                }
            })
            .ok()
            .map(|h| h.thread().clone())
    }) {
        *PENDING
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(text.to_owned());
        worker.unpark();
    }
    Ok(())
}

fn write_native_clipboard(text: &str) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    let candidates: &[(&str, &[&str])] = &[("pbcopy", &[])];
    #[cfg(target_os = "linux")]
    let candidates: &[(&str, &[&str])] = &[
        ("wl-copy", &[]),
        ("xclip", &["-selection", "clipboard"]),
        ("xsel", &["--clipboard", "--input"]),
    ];
    #[cfg(target_os = "windows")]
    let candidates: &[(&str, &[&str])] = &[("clip.exe", &[])];
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    let candidates: &[(&str, &[&str])] = &[];

    for (cmd_name, args) in candidates {
        let mut cmd = std::process::Command::new(cmd_name);
        cmd.args(*args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            // SAFETY: setsid(2) 与 setpgid(2) 均为异步信号安全调用，避免剪贴板子进程干扰宿主控制终端。
            unsafe {
                cmd.pre_exec(|| {
                    if libc::setsid() == -1 {
                        let err = std::io::Error::last_os_error();
                        if err.raw_os_error() == Some(libc::EPERM) {
                            if libc::setpgid(0, 0) == -1 {
                                return Err(std::io::Error::last_os_error());
                            }
                        } else {
                            return Err(err);
                        }
                    }
                    Ok(())
                });
            }
        }
        if let Ok(mut child) = cmd.spawn() {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            let _ = child.wait();
            return Ok(());
        }
    }
    Ok(())
}
