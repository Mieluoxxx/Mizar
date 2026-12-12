//! 鼠标点击、拖拽选区、侧栏分割线调整、时间轴导轨与滚轮交互。

use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

use crate::app::{AppAction, AppState, LaunchpadQuickAction};
use crate::selection::rect_contains;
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
        let total_w = self.frame.last_frame_width;

        match mouse.kind {
            MouseEventKind::Moved => {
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
            MouseEventKind::Down(MouseButton::Left) => {
                // Cmd/Ctrl + 左键点击命中超链接时直接打开，不启动文本选区
                if mouse
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::SUPER)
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
                // 4. 启动应用级文本选区
                if self.features.selection {
                    self.selection.start_press(
                        col,
                        row,
                        &self.frame.selection_geom,
                        self.frame.last_buffer.as_ref(),
                    );
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if self.features.side_panel && self.side_panel.dragging_divider {
                    self.side_panel.set_width_from_divider_col(total_w, col);
                    return AppAction::None;
                }
                if self.features.selection {
                    self.selection
                        .update_drag(col, row, self.frame.last_buffer.as_ref());
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if self.features.side_panel && self.side_panel.dragging_divider {
                    self.side_panel.dragging_divider = false;
                    return AppAction::None;
                }
                if self.features.selection && self.selection.finish_release() {
                    let _ = self.copy_active_selection();
                    return AppAction::None;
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
