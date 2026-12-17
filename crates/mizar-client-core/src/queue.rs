use mizar_llm_types::ImageAttachment;

use crate::types::QueuedPrompt;

#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub struct PromptQueue {
    items: Vec<QueuedPrompt>,
    selected: Option<u64>,
    next_id: u64,
}

impl PromptQueue {
    pub fn new() -> Self {
        Self::default()
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id.max(1);
        self.next_id = id.wrapping_add(1).max(1);
        id
    }

    fn sync_selection(&mut self) {
        if self
            .selected
            .is_some_and(|id| !self.items.iter().any(|item| item.id == id))
        {
            self.selected = None;
        }
    }

    fn step_selection(&mut self, delta: isize) -> bool {
        self.selected = self
            .selected
            .and_then(|id| self.items.iter().position(|item| item.id == id))
            .and_then(|idx| idx.checked_add_signed(delta))
            .and_then(|idx| self.items.get(idx))
            .map(|item| item.id);
        self.selected.is_some()
    }

    pub fn enqueue(
        &mut self,
        text: impl Into<String>,
        images: Vec<(String, ImageAttachment)>,
    ) -> u64 {
        let id = self.alloc_id();
        self.items.push(QueuedPrompt {
            id,
            text: text.into(),
            images,
        });
        self.selected = None;
        id
    }

    pub fn enqueue_front(
        &mut self,
        text: impl Into<String>,
        images: Vec<(String, ImageAttachment)>,
    ) -> u64 {
        let id = self.alloc_id();
        self.items.insert(
            0,
            QueuedPrompt {
                id,
                text: text.into(),
                images,
            },
        );
        self.selected = None;
        id
    }

    pub fn push_raw(&mut self, item: QueuedPrompt) {
        self.next_id = self.next_id.max(item.id.saturating_add(1));
        self.items.push(item);
    }

    pub fn dequeue_by_id(&mut self, id: u64) -> Option<QueuedPrompt> {
        let index = self.items.iter().position(|item| item.id == id)?;
        let item = self.items.remove(index);
        self.sync_selection();
        Some(item)
    }

    pub fn dequeue_next(&mut self) -> Option<QueuedPrompt> {
        let id = self.items.first()?.id;
        self.dequeue_by_id(id)
    }

    pub fn retract_by_id(
        &mut self,
        id: u64,
        draft_text: &str,
        draft_images: Vec<(String, ImageAttachment)>,
    ) -> Option<(String, Vec<(String, ImageAttachment)>)> {
        let item = self.dequeue_by_id(id)?;
        let trimmed_draft = draft_text.trim();
        if !trimmed_draft.is_empty() || !draft_images.is_empty() {
            self.enqueue(trimmed_draft, draft_images);
        } else {
            self.selected = None;
        }
        Some((item.text, item.images))
    }

    pub fn retract_tail(
        &mut self,
        draft_text: &str,
        draft_images: Vec<(String, ImageAttachment)>,
    ) -> Option<(String, Vec<(String, ImageAttachment)>)> {
        let last_id = self.items.last()?.id;
        self.retract_by_id(last_id, draft_text, draft_images)
    }

    pub fn discard_by_id(&mut self, id: u64) -> bool {
        self.dequeue_by_id(id).is_some()
    }

    pub fn open_selector_at_tail(&mut self) -> bool {
        self.selected = self.items.last().map(|item| item.id);
        self.selected.is_some()
    }

    pub fn move_selection_up(&mut self) -> bool {
        if self.items.is_empty() {
            self.selected = None;
            return false;
        }
        if self.selected.is_none() {
            return self.open_selector_at_tail();
        }
        self.step_selection(-1)
    }

    pub fn move_selection_down(&mut self) -> bool {
        self.step_selection(1)
    }

    pub fn selected_id(&self) -> Option<u64> {
        self.selected
    }

    pub fn set_selected(&mut self, id: Option<u64>) {
        self.selected = id;
        self.sync_selection();
    }

    pub fn clear_selection(&mut self) {
        self.selected = None;
    }

    pub fn items(&self) -> &[QueuedPrompt] {
        &self.items
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn clear(&mut self) {
        self.items.clear();
        self.selected = None;
    }
}
