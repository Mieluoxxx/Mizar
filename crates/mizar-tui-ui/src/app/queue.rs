use mizar_client_core::{NoticeLevel, QueuedPrompt};
use mizar_client_core::{ui_format, ui_text};
use mizar_llm_types::ImageAttachment;

use super::{AppAction, AppState};

impl AppState {
    pub(super) fn enqueue_prompt_with_images(
        &mut self,
        prompt: String,
        images: Vec<(String, ImageAttachment)>,
    ) {
        let _id = self.queue.enqueue(prompt, images);
        self.set_flash(ui_format!(
            "已加入队列 (共 {} 条待发)，↑ 可撤回编辑",
            "Queued ({} pending). Up to edit.",
            self.queue.len()
        ));
    }

    pub fn reject_unsupported_images_notice(&mut self) {
        let model = self.active_model_label();
        let msg = ui_format!(
            "当前模型 {model} 不支持图片输入，请按 Ctrl+L 切换支持视觉的模型或删除图片占位符后重试",
            "{model} has no image support. Change models (Ctrl+L) or remove images."
        );
        self.set_flash(msg.clone());
        self.push_notice(NoticeLevel::Error, msg);
    }

    pub fn dequeue_prompt(&mut self, id: u64) -> Option<QueuedPrompt> {
        self.queue.dequeue_by_id(id)
    }

    pub fn dequeue_next(&mut self) -> Option<QueuedPrompt> {
        self.queue.dequeue_next()
    }

    pub(super) fn retract_queued(&mut self, id: u64) -> bool {
        if !self.queue.items().iter().any(|item| item.id == id) {
            return false;
        }
        let had_draft = !self.input.text().trim().is_empty() || self.input.has_images();
        let (draft_raw, draft_images) = if had_draft {
            self.input.take_with_images()
        } else {
            (String::new(), Vec::new())
        };
        let Some((text, images)) = self.queue.retract_by_id(id, &draft_raw, draft_images) else {
            return false;
        };
        self.input.restore_queued_draft(text, images);
        if had_draft {
            self.set_flash(ui_text(
                "已交换：草稿已存入队尾",
                "Swapped: draft moved to end of queue",
            ));
        } else {
            self.set_flash(ui_text(
                "已撤回队列项，Enter 重新发送",
                "Recalled message. Enter to resend.",
            ));
        }
        self.sync_input_completion_overlay();
        true
    }

    pub(super) fn discard_queued(&mut self, id: u64) -> bool {
        let dropped = self.queue.discard_by_id(id);
        if dropped {
            self.set_flash(ui_text("已丢弃队列项", "Discarded queued message"));
        }
        dropped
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

    pub(super) fn dispatch_queued_item(
        &mut self,
        item: QueuedPrompt,
        steer: bool,
        flash: Option<&str>,
    ) -> AppAction {
        if !item.images.is_empty() && !self.active_model_supports_images() {
            self.input.restore_queued_draft(item.text, item.images);
            self.reject_unsupported_images_notice();
            return AppAction::None;
        }
        if let Some(msg) = flash {
            self.set_flash(msg);
        }
        if !steer {
            self.push_user_message(&item.text);
        }
        let images = item.images.into_iter().map(|(_, img)| img).collect();
        Self::prompt_action(item.text, images, steer)
    }

    pub(super) fn steer_queue_head(&mut self) -> AppAction {
        let Some(item) = self.dequeue_next() else {
            return AppAction::None;
        };
        self.dispatch_queued_item(
            item,
            true,
            Some(ui_text(
                "⚡ 已将队首消息提交为步间插话，本步完成后注入…",
                "Steering with queued message after current step...",
            )),
        )
    }

    pub(super) fn submit_queue_head(&mut self) -> AppAction {
        let Some(item) = self.dequeue_next() else {
            return AppAction::None;
        };
        self.dispatch_queued_item(item, false, None)
    }
}
