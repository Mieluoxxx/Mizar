//! 鼠标点击、拖拽选区、侧栏分割线调整、时间轴导轨与滚轮交互。

use termina::event::{Modifiers, MouseButton, MouseEvent, MouseEventKind};

use crate::app::{AppAction, AppState, LaunchpadQuickAction};
use crate::selection::{SelectionPane, rect_contains};
use crate::timeline_rail::{RailHit, hit_test_rail};
use crate::trajectory_scene::TrajectoryKeyOutcome;

impl AppState {
    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> AppAction {
        if self.features.trajectory_view && self.trajectory_scene.open {
            return match self.trajectory_scene.handle_mouse(mouse) {
                TrajectoryKeyOutcome::ReloadReport => {
                    AppAction::OpenTrajectoryScene(self.trajectory_scene.mode)
                }
                _ => AppAction::None,
            };
        }

        if let Some(action) = self.overlay.handle_mouse(mouse, &self.user_skill_names) {
            return self.apply_overlay_action(action);
        }

        let col = mouse.column;
        let row = mouse.row;
        if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left))
            && !self.overlay.is_open()
            && self
                .frame
                .jobs_rect
                .is_some_and(|r| rect_contains(r, col, row))
        {
            self.selection.clear();
            self.overlay.open_jobs();
            return AppAction::None;
        }
        let total_w = self.frame.last_frame_width;

        match mouse.kind {
            MouseEventKind::Moved => {
                // 在终端窗口外松开左键导致 MouseUp 丢失时，回到窗口收到无按键 Moved 立即兜底收口选区，避免持续自动滚动。
                if self.features.selection && self.selection.dragging {
                    let copied = self.selection.finish_release();
                    let resume = self.selection.take_resume_auto_scroll_on_empty();
                    if copied {
                        let _ = self.copy_active_selection();
                    } else if resume {
                        self.viewport.auto_scroll = true;
                    }
                }
                if self.features.side_panel {
                    self.side_panel.hovered_divider = self.side_panel.divider_col == Some(col);
                }
                if self.features.timeline_rail {
                    self.frame.hovered_rail_row = self
                        .frame
                        .rail_geo
                        .as_ref()
                        .and_then(|g| hit_test_rail(g, col, row).map(|_| row));
                }
                self.frame.hovered_link_group =
                    self.frame.link_map.hit_test(col, row).map(|h| h.group_id);
            }
            MouseEventKind::Down(MouseButton::Right) => {
                if self.selection.dragging {
                    self.selection.stop_dragging();
                }
                // 对齐 Codex：在已选中栏内右键单击直接复制当前选区
                if self.features.selection
                    && self.selection.is_active()
                    && self
                        .frame
                        .selection_geom
                        .pane_at(col, row)
                        .is_some_and(|(pane, _)| Some(pane) == self.selection.pane)
                {
                    let _ = self.copy_active_selection();
                }
            }
            MouseEventKind::Down(MouseButton::Middle) => {
                // 对齐 OMP：拖拽中收到其他按键按下立即结束残留拖拽
                if self.selection.dragging {
                    self.selection.stop_dragging();
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                // Cmd/Ctrl + 左键点击命中超链接时直接打开，不启动文本选区
                if mouse
                    .modifiers
                    .intersects(Modifiers::CONTROL | Modifiers::SUPER)
                    && let Some(hit) = self.frame.link_map.hit_test(col, row)
                {
                    let url = hit.url.to_string();
                    self.selection.clear();
                    return AppAction::OpenUrl(url);
                }
                if self.features.side_panel {
                    // 1. 侧栏分割线拖拽
                    if self.side_panel.divider_col == Some(col) {
                        self.side_panel.dragging_divider = true;
                        return AppAction::None;
                    }
                    // 2. 侧栏页签点击
                    if let Some(&(tab, _)) = self
                        .side_panel
                        .tab_hit_boxes
                        .iter()
                        .find(|(_, rect)| rect_contains(*rect, col, row))
                    {
                        self.side_panel.tab = tab;
                        self.side_panel.scroll = 0;
                        if self.selection.pane == Some(SelectionPane::SidePanel) {
                            self.selection.clear();
                        }
                        return AppAction::RefreshSidePanelData;
                    }
                }
                // 3. 时间轴导轨点击跳转
                if self.features.timeline_rail
                    && let Some(geo) = &self.frame.rail_geo
                    && let Some(hit) = hit_test_rail(geo, col, row)
                {
                    let target_idx = match hit {
                        RailHit::Up => self.frame.timeline_snap.up_idx,
                        RailHit::Down => self.frame.timeline_snap.down_idx,
                        RailHit::Tick(idx) => Some(idx),
                    };
                    if let Some(line) = target_idx.and_then(|i| self.frame.timeline_snap.target(i))
                    {
                        self.viewport.auto_scroll = false;
                        self.viewport.scroll_from_top = line;
                    }
                    return AppAction::None;
                }
                // 4. 启动应用级文本选区（Shift+左键延伸已有选区或锚点，普通左键开启新选区）
                if self.features.selection {
                    let extended = mouse.modifiers.contains(Modifiers::SHIFT)
                        && self.selection.shift_extend(
                            col,
                            row,
                            &self.frame.selection_geom,
                            self.frame.last_buffer.as_ref(),
                        );
                    if !extended {
                        self.selection.start_press(
                            col,
                            row,
                            &self.frame.selection_geom,
                            self.frame.last_buffer.as_ref(),
                        );
                    }
                    // 对齐 Codex：在贴底流式输出时按下即暂停自动滚底，避免点击/双击瞬间文字跳走；
                    // 若松手只是空点击，则由 `resume_auto_scroll_on_empty` 自动恢复贴底。
                    if self.selection.pane == Some(SelectionPane::Chat) && self.viewport.auto_scroll
                    {
                        let max_scroll = self
                            .viewport
                            .last_total_lines
                            .saturating_sub(usize::from(self.viewport.last_viewport_height));
                        if max_scroll > 0 {
                            self.viewport.auto_scroll = false;
                            self.viewport.scroll_from_top = max_scroll;
                            self.selection.set_resume_auto_scroll_on_empty(!extended);
                        }
                    }
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if self.features.side_panel && self.side_panel.dragging_divider {
                    self.side_panel.set_width_from_divider_col(total_w, col);
                    return AppAction::None;
                }
                if self.features.selection {
                    self.selection.update_drag(
                        col,
                        row,
                        &self.frame.selection_geom,
                        self.frame.last_buffer.as_ref(),
                    );
                    if self.selection.pane == Some(SelectionPane::Chat)
                        && self.selection.moved
                        && self.viewport.auto_scroll
                    {
                        let max_scroll = self
                            .viewport
                            .last_total_lines
                            .saturating_sub(usize::from(self.viewport.last_viewport_height));
                        if max_scroll > 0 {
                            self.viewport.auto_scroll = false;
                            self.viewport.scroll_from_top = max_scroll;
                        }
                    }
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if self.features.side_panel && self.side_panel.dragging_divider {
                    self.side_panel.dragging_divider = false;
                    return AppAction::None;
                }
                if self.features.selection {
                    let copied = self.selection.finish_release();
                    let resume = self.selection.take_resume_auto_scroll_on_empty();
                    if copied {
                        let _ = self.copy_active_selection();
                        return AppAction::None;
                    }
                    if resume {
                        self.viewport.auto_scroll = true;
                    }
                }
                if let Some((rect, idx, header)) = self
                    .frame
                    .diagram_hits
                    .iter()
                    .find(|(rect, _, _)| rect_contains(*rect, col, row))
                {
                    let x = usize::from(col - rect.x);
                    let copy = header.copy.contains(&x);
                    if copy || header.toggle.contains(&x) {
                        self.diagram_action(*idx, header.clone(), copy);
                        return AppAction::None;
                    }
                }
                // 单击未拖动：检查是否点中 Launchpad 快捷入口
                if let Some(qa) = self
                    .frame
                    .launchpad_hit_rects
                    .iter()
                    .find(|(_, rect)| rect_contains(*rect, col, row))
                    .map(|(qa, _)| qa.clone())
                {
                    return match qa {
                        LaunchpadQuickAction::ModelPicker => self.open_model_selector(),
                        LaunchpadQuickAction::ThemePicker => {
                            self.overlay.open_theme_picker(self.theme_preset);
                            AppAction::None
                        }
                        LaunchpadQuickAction::SkillPicker => AppAction::OpenSkillPicker,
                        LaunchpadQuickAction::TrajectoryScene => {
                            if !self.features.trajectory_view {
                                return AppAction::None;
                            }
                            AppAction::OpenTrajectoryScene(self.trajectory_scene.mode)
                        }
                        LaunchpadQuickAction::ToggleSidePanel => self.toggle_side_panel(false),
                    };
                }
                // 单击未拖动：检查是否点中超链接
                if let Some(hit) = self.frame.link_map.hit_test(col, row) {
                    let url = hit.url.to_string();
                    self.selection.clear();
                    return AppAction::OpenUrl(url);
                }
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                self.frame.hovered_link_group = None;
                let up = matches!(mouse.kind, MouseEventKind::ScrollUp);
                if self.features.selection && self.selection.dragging {
                    let lines = if self.selection.pane == Some(SelectionPane::SidePanel) {
                        2
                    } else {
                        3
                    };
                    let _ = self.scroll_drag_pane(up, lines);
                    return AppAction::None;
                }
                let in_side = self.features.side_panel
                    && self
                        .frame
                        .selection_geom
                        .side_panel_rect
                        .is_some_and(|r| col >= r.x);
                match (in_side, up) {
                    (true, true) => {
                        self.side_panel.scroll = self.side_panel.scroll.saturating_sub(2)
                    }
                    (true, false) => {
                        self.side_panel.scroll = self.side_panel.scroll.saturating_add(2)
                    }
                    (false, true) => self.scroll_up(3),
                    (false, false) => self.scroll_down(3),
                }
            }
            _ => {}
        }
        AppAction::None
    }
}
