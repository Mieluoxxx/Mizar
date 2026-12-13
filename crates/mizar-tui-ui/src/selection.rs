//! 全屏应用级鼠标文本选区与剪贴板引擎（借鉴 `dsh-TUI` `selection.ts` + `pi` `tui-alt-screen.ts`）：
//!
//! - 解决开启 `EnableMouseCapture` 后终端原生划词复制失效的问题；
//! - 聊天区与侧栏均以**文档逻辑坐标**保存选区（免疫虚拟化懒测量高度修正、跨屏滚动与流式追加），
//!   支持向上/向下拖出视口边缘时持续自动滚动并跨多屏完整复制；
//! - 支持单击拖拽按字符选区、双击按词选区（含路径/标识符连接符）、三击选整行；
//! - 方向感知多栏围栏（Direction-Aware Fence）：从聊天区起手拖选绝不越界抓到侧栏/时间轨，
//!   从侧栏起手拖选也只复制侧栏列；
//! - 自动根据渲染阶段登记的 `soft_wrapped` 标志拼接软换行，去除边框装饰并同步写入 OSC 52 + 系统剪贴板。

use std::io::Write;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::Line;

use crate::editor::display_width;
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

/// 跨屏稳定的文档逻辑行定位（同一 `SelectionPane` 内具备严格全序）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LogicalRow {
    /// 聊天区顶部欢迎序言的第 `line` 行。
    ChatWelcome(usize),
    /// 聊天区第 `item` 条消息内的第 `line` 渲染行（免疫上方懒测量高度修正与流式追加）。
    ChatItem { item: usize, line: usize },
    /// 侧栏当前页签内容的第 `row` 逻辑行。
    SidePanel(usize),
    /// 输入框屏幕行（无跨屏滚动）。
    Screen(u16),
}

/// 文档逻辑选区端点：`col` 为相对当前栏左侧 `fence.x` 的列偏移。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct LogicalPoint {
    pub row: LogicalRow,
    pub col: u16,
}

/// 拖拽触及/越过视口上下边缘时的自动滚动方向与本帧步长（行数）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragScrollDir {
    Up(u16),
    Down(u16),
}

/// 每一渲染行登记给选区系统的几何元信息（屏幕行、逻辑行、可选择列范围与软换行标志）。
#[derive(Debug, Clone)]
pub struct SelectableRowSpan {
    pub pane: SelectionPane,
    pub row: u16,
    pub logical_row: LogicalRow,
    pub col_start: u16,
    pub col_end: u16,
    pub soft_wrapped: bool,
}

/// 每帧重建的屏幕可选择区域索引。
#[derive(Debug, Default, Clone)]
pub struct SelectionGeometry {
    pub chat_rect: Option<Rect>,
    /// 聊天区顶部吸顶轮次条占用的行数（0 或 1），不可选中且属于向上自动滚动热区。
    pub chat_sticky_rows: u16,
    /// 侧栏完整区域（含页签栏与底栏，供滚轮命中路由使用）。
    pub side_panel_rect: Option<Rect>,
    /// 侧栏可滚动内容体区域（选区围栏与上下自动滚动边界）。
    pub side_panel_body_rect: Option<Rect>,
    /// 侧栏当前页签可滚动的最大偏移量。
    pub side_panel_max_scroll: usize,
    pub input_rect: Option<Rect>,
    pub rows: Vec<SelectableRowSpan>,
}

impl SelectionGeometry {
    pub fn clear(&mut self) {
        self.chat_rect = None;
        self.chat_sticky_rows = 0;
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
        if col_end > col_start {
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

    /// 校验选区水平围栏是否仍一致（允许纵向高度变化如输入框增高而不丢选区），一致时同步最新围栏。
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
            SelectionPane::Chat | SelectionPane::SidePanel => same_cols,
        };
        if valid {
            sel.fence = Some(rect);
        }
        valid
    }

    pub fn row_meta(&self, pane: SelectionPane, row: u16) -> Option<&SelectableRowSpan> {
        self.rows.iter().find(|r| r.pane == pane && r.row == row)
    }

    /// 查找屏幕行对应的可选行元数据；越出当前已渲染内容上下界时自动吸附到首行或末行。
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

#[derive(Debug, Default, Clone)]
pub struct SelectionState {
    pub anchor: Option<LogicalPoint>,
    pub focus: Option<LogicalPoint>,
    pub dragging: bool,
    pub moved: bool,
    pub granularity: SelectionGranularity,
    pub pane: Option<SelectionPane>,
    pub fence: Option<Rect>,
    /// 拖拽期间最新原始终端坐标（未裁剪，用于边缘自动滚动方向与越界距离判断）。
    drag_pointer: Option<CellPoint>,
    /// 起手按下的屏幕行号（用于区分“边行水平划词”与“纵向拖抵边缘”）。
    press_row: Option<u16>,
    /// 本次拖拽是否发生过纵向跨行移动（对齐 Codex：边行水平划词绝不误滚视口）。
    moved_vertically: bool,
    /// 聊天区起手按下时若处于流式贴底态，先暂停自动滚底；若松手为空点击则恢复贴底（对齐 Codex `resume_on_empty`）。
    resume_auto_scroll_on_empty: bool,
    /// 连续同向自动滚动计数，用于长按贴边时平滑加速。
    autoscroll_dir_up: Option<bool>,
    autoscroll_ticks: u16,
    /// 视口因自动滚动或拖拽滚轮移动后置位，在同帧渲染完成后立即按新几何同步 `focus`。
    pending_drag_sync: bool,
    /// 双击选词或三击选行时锁定的原始单元边界 `[unit_start, unit_end]`，用于双向拖拽不丢首单元。
    origin_unit: Option<(LogicalPoint, LogicalPoint)>,
    /// 最近一次单击的静默逻辑锚点（无高亮，但支持滚屏后 `Shift+Click` 跨屏延伸选区，对齐 Codex）。
    shift_anchor: Option<(SelectionPane, LogicalPoint)>,
    last_click_at: Option<Instant>,
    last_click_pos: Option<CellPoint>,
    last_click_word: Option<(LogicalRow, u16, u16)>,
    last_click_pane: Option<SelectionPane>,
    click_count: u8,
}

impl SelectionState {
    pub fn is_active(&self) -> bool {
        self.normalized_bounds().is_some()
    }

    pub fn clear(&mut self) {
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

    /// 失焦、关鼠标捕获或收到其他按键时中止拖拽自动滚动，但保留已高亮的选区便于随后复制。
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

    /// `Shift + 左键`：若当前栏已有活跃选区或上次单击锚点，则直接跨屏延伸选区（对齐 Codex）。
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

        // 对齐 Pi / OMP：同逻辑行且命中同一单词（或缓冲不可用时列差 <= 1）均计入连击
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
            // 对齐 Codex / Pi：一旦发生实质拖拽即结束连击计数，防止松手后紧接单击误触发双击选词。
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

    /// 视口自动滚动或拖拽滚轮重排后，将当前按住的鼠标位置重新映射到最新可见行以延伸 `focus`。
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
        // 指针向上越出选区视口时向行首延伸，向下越出时向行尾延伸（与浏览器/终端划词直觉一致）。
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

    /// 供事件循环判断当前是否应挂载边缘自动滚动定时器（非边缘拖选时零开销）。
    ///
    /// 对齐 Codex `moved_vertically` 规则：
    /// - 越出视口上下界（`ptr.row < top` 或 `ptr.row > bottom`）立即自动滚动；
    /// - 停留在顶行/底行边缘时，仅在发生过纵向拖移（`moved_vertically`）后才触发自动滚动，
    ///   避免在顶行或底行水平划词时把文字从光标下拽走。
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

    /// 每次自动滚动 tick 推进方向与步长（支持越界距离加速 + 贴边长按渐进加速）。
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
            // 单纯点击（无拖拽）不产生单格幽灵选区，但保留 `shift_anchor` 供后续 `Shift+Click` 延伸。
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
        // 宽字符占位格 symbol 为空或空格时需小心，不跨空格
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

/// 将逻辑选区投影到当前可见帧并叠加高亮到 `ratatui::Buffer`。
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

    for meta in geom.rows.iter().filter(|r| r.pane == pane) {
        if meta.logical_row < start.row || meta.logical_row > end.row {
            continue;
        }
        if meta.row < area.y || meta.row >= area.y + area.height {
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
        if c_end < c_start {
            continue;
        }
        for col in c_start..=c_end {
            let cell = &mut buf[(col, meta.row)];
            if theme.truecolor {
                cell.set_bg(theme.selection_bg);
                cell.set_fg(theme.selection_fg);
            } else {
                cell.modifier.insert(Modifier::REVERSED);
            }
        }
    }
}

/// 从单行缓冲区切片 `[c_start..=c_end]` 提取纯文本（剥离图形序列、胶囊帽与不可折行空格）。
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
        // 图形协议的首格可能包含整张图片的传输序列；Kitty 其余格是 Unicode 占位符。
        if sym.contains(['\x1b', '\u{10EEEE}']) {
            col += 1;
            continue;
        }
        let step = display_width(sym).max(1) as u16;
        // 剥除 pi-emphasis 的 Nerd Font 圆角胶囊帽（复制保持纯文本，对齐 pi-emphasis 约定）
        if sym == "\u{e0b6}" || sym == "\u{e0b4}" {
            col = col.saturating_add(step);
            continue;
        }
        if !sym.is_empty() {
            line_str.push_str(sym);
        }
        col = col.saturating_add(step);
    }
    line_str.replace('\u{00a0}', " ").trim_end().to_string()
}

/// 复用单行草稿 `Buffer` 按与屏幕渲染完全一致的宽字符网格切片提取逻辑行文本。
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
}

/// 从单帧渲染缓冲提取选区文本（供无跨屏滚动的输入框及纯屏幕选区使用）。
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
        if c_end < c_start {
            continue;
        }

        let clean = extract_row_slice_from_buffer(buf, meta.row, c_start, c_end);
        if !first_emitted && !meta.soft_wrapped {
            out.push('\n');
        }
        out.push_str(&clean);
        first_emitted = false;
    }

    if out.trim().is_empty() {
        None
    } else {
        Some(out)
    }
}

/// 写入剪贴板（OSC 52 终端序列 + 后台调用系统剪贴板工具），绝不阻塞事件循环。
pub fn copy_to_clipboard(text: &str) -> Result<(), String> {
    if text.is_empty() {
        return Ok(());
    }
    // 1. 发送 OSC 52（支持 Ghostty / Kitty / WezTerm / iTerm2 / Windows Terminal / SSH）
    let b64 = STANDARD.encode(text.as_bytes());
    let mut stdout = std::io::stdout();
    let _ = write!(stdout, "\x1b]52;c;{b64}\x07");
    let _ = stdout.flush();

    // 只保留一个后台写入者和最新的一次待写请求，避免慢剪贴板无限派生线程。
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
