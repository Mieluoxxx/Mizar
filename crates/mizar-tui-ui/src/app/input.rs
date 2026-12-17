//! 键盘主路由、粘贴与队列选择器快捷交互，受 `AppState.features` 插件开关约束。

use mizar_client_core::{ui_format, ui_text};
use std::time::{Duration, Instant};

use termina::event::{KeyCode, KeyEvent, KeyEventKind, Modifiers};

use super::{AppAction, AppState};
use crate::editor::TextInput;
use crate::overlay::{ApprovalDecision, OverlayAction, OverlayKind};
use crate::selection::{SelectionPane, copy_to_clipboard, extract_selected_text};
use crate::side_panel::extract_side_panel_selection;
use crate::trajectory_scene::TrajectoryKeyOutcome;
use crate::ui::extract_chat_selection;

mod commands;
mod mouse;
mod overlay_actions;

impl AppState {
    fn edit_input(&mut self, op: impl FnOnce(&mut TextInput)) -> AppAction {
        op(&mut self.input);
        self.sync_input_completion_overlay();
        AppAction::None
    }

    fn diagram_action(&mut self, idx: usize, header: crate::markdown::DiagramHeader, copy: bool) {
        let Some(super::ChatItem::Assistant { reasoning, text }) = self.items.get(idx) else {
            return;
        };
        let message = if header.thinking { reasoning } else { text };
        let Some(source) = message.get(header.source.clone()) else {
            return;
        };
        if copy {
            let _ = copy_to_clipboard(source);
            self.set_flash(ui_text("已复制 Mermaid 源码", "Copied Mermaid source"));
        } else {
            let key = (header.thinking, header.source.start);
            let sources = &mut self.item_meta[idx].diagram_sources;
            if let Some(i) = sources.iter().position(|k| *k == key) {
                sources.swap_remove(i);
            } else {
                sources.push(key);
            }
            self.selection.clear();
            self.viewport.auto_scroll = false;
            self.item_changed(idx);
            if self
                .item_cache
                .stream
                .as_ref()
                .is_some_and(|s| s.generation == self.item_meta[idx].generation)
            {
                self.item_cache.stream = None;
            }
        }
    }

    pub(super) fn copy_active_selection(&mut self) -> bool {
        let Some((start, end)) = self.selection.normalized_bounds() else {
            return false;
        };
        let Some(pane) = self.selection.pane else {
            return false;
        };
        let copied = match pane {
            SelectionPane::Chat => extract_chat_selection(self, start, end),
            SelectionPane::SidePanel => {
                let width = self
                    .frame
                    .selection_geom
                    .side_panel_body_rect
                    .or(self.selection.fence)
                    .map_or(0, |r| r.width);
                extract_side_panel_selection(
                    &self.side_panel,
                    &self.side_panel_data,
                    &self.theme,
                    width,
                    start,
                    end,
                )
            }
            SelectionPane::Input => self.frame.last_buffer.as_ref().and_then(|buf| {
                extract_selected_text(buf, &self.selection, &self.frame.selection_geom)
            }),
        };
        let Some(copied) = copied else {
            return false;
        };
        let _ = copy_to_clipboard(&copied);
        self.set_flash(ui_format!(
            "✓ 已复制 {} 字符",
            "Copied {} characters",
            copied.chars().count()
        ));
        true
    }

    pub(super) fn toggle_side_panel(&mut self, clear_selection: bool) -> AppAction {
        if !self.features.side_panel {
            return AppAction::None;
        }
        self.side_panel.open = !self.side_panel.open;
        if clear_selection {
            self.selection.clear();
        }
        self.item_cache.invalidate_layout();
        if self.side_panel.open {
            AppAction::RefreshSidePanelData
        } else {
            AppAction::None
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> AppAction {
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            return AppAction::None;
        }

        // 1. 全屏轨迹场景优先接管全部键盘输入
        if self.features.trajectory_view && self.trajectory_scene.open {
            return match self.trajectory_scene.handle_key(key) {
                TrajectoryKeyOutcome::ReloadReport => {
                    AppAction::OpenTrajectoryScene(self.trajectory_scene.mode)
                }
                TrajectoryKeyOutcome::Consumed | TrajectoryKeyOutcome::Closed => AppAction::None,
            };
        }

        let ctrl = key.modifiers.contains(Modifiers::CONTROL);
        let alt = key.modifiers.contains(Modifiers::ALT);
        let shift = key.modifiers.contains(Modifiers::SHIFT);
        let super_ = key.modifiers.contains(Modifiers::SUPER);

        // 2. 跨平台选区复制快捷键（对齐 Codex：Ctrl+C / Cmd+C / Ctrl+Shift+C / Ctrl+Insert）；
        // 若无活跃选区，Cmd+C / Ctrl+Shift+C / Ctrl+Insert 不做中断，仅 Ctrl+C 继续走清输入/中断/退出链路
        let is_copy_shortcut =
            (matches!(key.code, KeyCode::Char('c' | 'C')) && !alt && (ctrl || super_))
                || (matches!(key.code, KeyCode::Insert) && ctrl && !alt && !shift);
        if is_copy_shortcut
            && self.features.selection
            && self.selection.is_active()
            && self.copy_active_selection()
        {
            return AppAction::None;
        }

        // 2.5 Ctrl+C（无活跃选区时）：队列选择器打开时只收起它；模态弹窗先关闭/拒绝；
        // 非空输入先清空；否则走中断或双击退出
        if matches!(key.code, KeyCode::Char('c')) && ctrl && !shift {
            // 选择器打开时 Ctrl+C 只收起选择器，不能误触成 CancelRun / 退出。
            if self.queue.selected_id().is_some() {
                self.queue.clear_selection();
                return AppAction::None;
            }
            if self.overlay.is_modal() {
                if let Some(OverlayKind::Approval(_)) = self.overlay.active {
                    return self.apply_overlay_action(OverlayAction::ResolveApproval {
                        decision: ApprovalDecision::Deny,
                    });
                }
                if let Some(OverlayKind::ThemePicker { original, .. }) = self.overlay.active {
                    return self.apply_overlay_action(OverlayAction::RevertTheme(original));
                }
                self.pending_settings_model_pick = None;
                return self.apply_overlay_action(OverlayAction::Close);
            }
            if !self.input.is_empty() {
                self.input.clear();
                self.sync_input_completion_overlay();
                self.last_ctrl_c_at = None;
                return AppAction::None;
            }
            if self.is_running_activity() {
                return AppAction::CancelRun;
            }
            let double_press = self
                .last_ctrl_c_at
                .is_some_and(|t| t.elapsed() < Duration::from_millis(1200));
            if double_press || self.items.is_empty() {
                self.should_quit = true;
                return AppAction::Quit;
            }
            self.last_ctrl_c_at = Some(Instant::now());
            self.set_flash(ui_text(
                "再按一次 Ctrl+C 退出",
                "Press Ctrl+C again to exit",
            ));
            return AppAction::None;
        }

        // 3. 浮层栈（模态与补全）按键分派
        if let Some(action) = self.overlay.handle_key(key, &self.user_skill_names) {
            return self.apply_overlay_action(action);
        }

        // 3.5 队列选择器：浮层之后、全局快捷键之前，才不会被补全或历史回溯劫走
        if self.queue.selected_id().is_some()
            && let Some(action) = self.handle_queue_selector_key(key, ctrl, alt, shift)
        {
            return action;
        }

        // 4. 全局功能快捷键
        match key.code {
            KeyCode::Char('d') if ctrl => {
                if !self.is_running_activity() && self.input.is_empty() {
                    self.should_quit = true;
                    return AppAction::Quit;
                }
                return AppAction::None;
            }
            KeyCode::Char('t') if ctrl => {
                if !self.features.trajectory_view {
                    return AppAction::None;
                }
                // 把 Ctrl+T 设为打开全屏轨迹（对齐 dsh-TUI），Ctrl+O 仅切换思考过程显示
                return AppAction::OpenTrajectoryScene(self.trajectory_scene.mode);
            }
            KeyCode::Char('o') if ctrl => {
                self.show_thinking = !self.show_thinking;
                self.item_cache.invalidate_layout();
                let state = if self.show_thinking {
                    ui_text("展开", "expanded")
                } else {
                    ui_text("收起", "collapsed")
                };
                self.set_flash(ui_format!("思考过程已{state}", "Reasoning {state}"));
                return AppAction::None;
            }
            KeyCode::Char('b') if ctrl => return self.toggle_side_panel(true),
            KeyCode::Char('r') if ctrl => {
                self.overlay
                    .open_history_search(self.input.history_snapshot());
                return AppAction::None;
            }
            KeyCode::Char('e') if ctrl => {
                if self.input.expand_pastes_in_place() {
                    self.set_flash(ui_text("已展开折叠粘贴块", "Expanded pasted text"));
                }
                return AppAction::None;
            }
            KeyCode::Char('z') if ctrl => {
                return self.edit_input(|inp| {
                    inp.undo();
                });
            }
            KeyCode::Char('y') if ctrl => {
                if self.input.yank() {
                    self.sync_input_completion_overlay();
                }
                return AppAction::None;
            }
            KeyCode::Char('g') if ctrl => {
                if !self.is_running_activity() {
                    return AppAction::OpenExternalEditor;
                }
                return AppAction::None;
            }
            KeyCode::Function(n @ (3 | 4)) if key.modifiers.is_empty() => {
                if let Some((_, idx, header)) = self.frame.diagram_hits.last()
                    && (n == 4 || header.can_toggle)
                {
                    self.diagram_action(*idx, header.clone(), n == 4);
                }
                return AppAction::None;
            }
            KeyCode::Function(2) if !crate::terminal::is_linux_console() => {
                self.viewport.mouse_capture_enabled = !self.viewport.mouse_capture_enabled;
                if !self.viewport.mouse_capture_enabled {
                    self.selection.stop_dragging();
                }
                return AppAction::SetMouseCapture(self.viewport.mouse_capture_enabled);
            }
            KeyCode::Char('w') if ctrl => return self.edit_input(TextInput::delete_word_backward),
            KeyCode::Char('k') if ctrl => return self.edit_input(TextInput::delete_to_line_end),
            KeyCode::Char('l') if ctrl => return self.open_model_selector(),
            KeyCode::Char('v' | 'V') if (ctrl || super_) && !alt => {
                if !self.features.clipboard {
                    self.set_flash(ui_text("剪贴板扩展已禁用", "Clipboard disabled"));
                    return AppAction::None;
                }
                return AppAction::PasteClipboard;
            }
            KeyCode::Escape => {
                if self.selection.is_active() || self.selection.dragging {
                    self.selection.clear();
                    return AppAction::None;
                }
                if self.is_running_activity() {
                    return AppAction::CancelRun;
                }
                if !self.input.is_empty() {
                    return self.edit_input(TextInput::clear);
                }
                return AppAction::None;
            }
            KeyCode::Char('?') if !ctrl && !alt && self.input.is_empty() => {
                self.overlay.open_help();
                return AppAction::None;
            }
            KeyCode::PageUp => {
                self.scroll_up(self.page_step());
                return AppAction::None;
            }
            KeyCode::Char('u') if ctrl => {
                self.scroll_up(self.page_step());
                return AppAction::None;
            }
            KeyCode::PageDown => {
                self.scroll_down(self.page_step());
                return AppAction::None;
            }
            KeyCode::BackTab if !ctrl && !alt => {
                self.cycle_reasoning_effort();
                return AppAction::None;
            }
            KeyCode::Tab if shift && !ctrl && !alt => {
                self.cycle_reasoning_effort();
                return AppAction::None;
            }
            KeyCode::Enter if ctrl && !alt && !shift => return self.prepare_submit(true),
            KeyCode::Enter if alt && !ctrl && !shift => {
                // 草稿空时 Alt+Enter 原来的语义（往空草稿里塞换行）没有意义，
                // 正好当作不依赖 Kitty 键盘协议的立即发送备用入口。
                if self.input.is_empty() && !self.queue.is_empty() {
                    return self.prepare_submit(true);
                }
                self.input.insert_char('\n');
                return AppAction::None;
            }
            KeyCode::Enter if shift || alt || ctrl => {
                self.input.insert_char('\n');
                return AppAction::None;
            }
            KeyCode::Char('j') if ctrl => {
                self.input.insert_char('\n');
                return AppAction::None;
            }
            KeyCode::Enter => return self.prepare_submit(false),
            KeyCode::Backspace => return self.edit_input(TextInput::backspace),
            KeyCode::Delete => return self.edit_input(TextInput::delete),
            KeyCode::Left if alt || ctrl => return self.edit_input(TextInput::move_word_left),
            KeyCode::Right if alt || ctrl => return self.edit_input(TextInput::move_word_right),
            KeyCode::Left => return self.edit_input(TextInput::move_left),
            KeyCode::Right => return self.edit_input(TextInput::move_right),
            KeyCode::Up if alt && !ctrl && !shift => {
                // Alt+↑：一步把队尾撤回输入框直接编辑，不用先进选择器再按 ⏎。
                // 草稿非空时与草稿交换（草稿进队尾），不会丢字。
                //
                // termina 将 CSI 1;3A 解析为 Alt+↑，但 ESC ESC [ A 不会合成这个按键。
                // 终端无法发送 Alt+↑ 时，可在空草稿上按 ↑ 打开队列选择器。
                if let Some(last) = self.queue.items().last().map(|item| item.id)
                    && !self.is_bash_running()
                {
                    self.retract_queued(last);
                    return AppAction::None;
                }
                return self.edit_input(TextInput::move_up);
            }
            KeyCode::Up => {
                // 草稿空且队列非空时，↑ 进入队列选择器（优先于历史回溯）。
                if self.input.is_empty()
                    && !self.overlay.is_open()
                    && !self.is_bash_running()
                    && self.queue.open_selector_at_tail()
                {
                    return AppAction::None;
                }
                return self.edit_input(TextInput::move_up);
            }
            KeyCode::Down => return self.edit_input(TextInput::move_down),
            KeyCode::Home if ctrl => {
                self.viewport.auto_scroll = false;
                self.viewport.scroll_from_top = 0;
                return AppAction::None;
            }
            KeyCode::End if ctrl => {
                self.scroll_to_bottom();
                return AppAction::None;
            }
            KeyCode::Home => return self.edit_input(TextInput::move_home),
            KeyCode::End => return self.edit_input(TextInput::move_end),
            KeyCode::Char(ch) if !ctrl && !alt => {
                return self.edit_input(|inp| inp.insert_char(ch));
            }
            _ => {}
        }
        AppAction::None
    }

    pub fn handle_paste(&mut self, data: &str) {
        self.input.insert_paste(data);
        self.sync_input_completion_overlay();
    }

    /// 队列选择器的按键处理：↑↓ 移动，⏎ 撤回，Ctrl/Alt+⏎ 撤回并立即发送，Del 丢弃，Esc 关闭。
    fn handle_queue_selector_key(
        &mut self,
        key: KeyEvent,
        ctrl: bool,
        alt: bool,
        shift: bool,
    ) -> Option<AppAction> {
        let selected = self.queue.selected_id()?;
        match key.code {
            KeyCode::Up if !ctrl && !alt && !shift => {
                if !self.queue.move_selection_up() {
                    // 越过首项就交出选择器，把这次按键还给历史回溯。
                    self.input.move_up();
                    self.sync_input_completion_overlay();
                }
                Some(AppAction::None)
            }
            KeyCode::Down if !ctrl && !alt && !shift => {
                if !self.queue.move_selection_down() {
                    self.input.move_down();
                    self.sync_input_completion_overlay();
                }
                Some(AppAction::None)
            }
            KeyCode::Enter if ctrl || alt => {
                let item = self.dequeue_prompt(selected)?;
                if !item.images.is_empty() && !self.active_model_supports_images() {
                    self.queue.clear_selection();
                }
                Some(self.dispatch_queued_item(
                    item,
                    true,
                    Some(ui_text(
                        "⚡ 已将选中队列项提交为步间插话…",
                        "Steering with selected queued message...",
                    )),
                ))
            }
            KeyCode::Enter if !shift => {
                self.retract_queued(selected);
                Some(AppAction::None)
            }
            KeyCode::Delete if !ctrl && !alt => {
                self.discard_queued(selected);
                Some(AppAction::None)
            }
            KeyCode::Char('x') if ctrl => {
                self.discard_queued(selected);
                Some(AppAction::None)
            }
            KeyCode::Escape => {
                self.queue.clear_selection();
                Some(AppAction::None)
            }
            // 其他键（含普通字符）交还给正常编辑：先收起选择器，再让按键继续下落。
            _ => {
                self.queue.clear_selection();
                None
            }
        }
    }
}
