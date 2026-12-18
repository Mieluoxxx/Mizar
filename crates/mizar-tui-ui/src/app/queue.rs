use super::{AppAction, AppState};
use mizar_client_core::{NoticeLevel, PromptQueue, ui_format, ui_text};
use mizar_llm_types::ImageAttachment;

impl AppState {
    pub fn reject_unsupported_images_notice(&mut self) {
        let model = self.active_model_label();
        let msg = ui_format!(
            "当前模型 {model} 不支持图片输入，请按 Ctrl+L 切换支持视觉的模型或删除图片占位符后重试",
            "{model} has no image support. Change models (Ctrl+L) or remove images."
        );
        self.set_flash(msg.clone());
        self.push_notice(NoticeLevel::Error, msg);
    }

    pub(super) fn prompt_action(
        text: String,
        images: Vec<ImageAttachment>,
        steer: bool,
    ) -> AppAction {
        match (steer, images.is_empty()) {
            (true, true) => AppAction::SteerPrompt(text),
            (true, false) => AppAction::SteerPromptWithImages { text, images },
            (false, true) => AppAction::SubmitPrompt(text),
            (false, false) => AppAction::SubmitPromptWithImages { text, images },
        }
    }

    pub(crate) fn prompts(&self) -> Option<&PromptQueue> {
        self.inbox.get(&self.session_id).map(|p| &p.prompts)
    }
    pub(super) fn selected_prompt(&self) -> Option<&str> {
        self.prompts()?.selected_id()
    }
    pub fn close_prompt_selector(&mut self) {
        if let Some(p) = self.inbox.get_mut(&self.session_id) {
            p.prompts.clear_selection();
        }
    }
    pub(super) fn edit_prompt(&mut self, id: String) -> AppAction {
        if !self.input.is_empty() || self.input.has_images() {
            self.set_flash(ui_text(
                "请先清空草稿再撤回",
                "Clear the draft before recalling a message",
            ));
            return AppAction::None;
        }
        AppAction::RecallPrompt(id)
    }
}
