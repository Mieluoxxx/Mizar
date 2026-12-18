use crate::types::QueuedPrompt;

/// Read-only projection of one session's pending prompts. Only the agent may claim a message.
#[derive(Default, Debug, Clone)]
pub struct PromptQueue {
    items: Vec<QueuedPrompt>,
    selected: Option<String>,
}

impl PromptQueue {
    pub fn inserted(&mut self, item: QueuedPrompt) {
        self.items.push(item);
    }
    pub fn deferred(&mut self, ids: &[String]) {
        for item in &mut self.items {
            if ids.contains(&item.id) {
                item.next_step = false;
            }
        }
        self.items.sort_by_key(|item| !ids.contains(&item.id));
    }
    pub fn removed(&mut self, ids: &[String]) {
        self.items.retain(|m| !ids.contains(&m.id));
        if self.selected.as_ref().is_some_and(|id| ids.contains(id)) {
            self.selected = None;
        }
    }
    pub fn items(&self) -> &[QueuedPrompt] {
        &self.items
    }
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
    pub fn selected_id(&self) -> Option<&str> {
        self.selected.as_deref()
    }
    pub fn clear_selection(&mut self) {
        self.selected = None;
    }
    pub fn open_selector_at_tail(&mut self) -> bool {
        self.selected = self.items.last().map(|m| m.id.clone());
        self.selected.is_some()
    }
    pub fn move_selection(&mut self, delta: isize) {
        self.selected = self
            .selected_id()
            .and_then(|id| self.items.iter().position(|m| m.id == id))
            .and_then(|i| i.checked_add_signed(delta))
            .and_then(|i| self.items.get(i))
            .map(|m| m.id.clone());
    }
    pub fn rows(&self) -> u16 {
        if self.selected.is_some() {
            return 1 + self.items.len().min(3) as u16;
        }
        u16::from(self.items.iter().any(|m| m.next_step))
            + u16::from(self.items.iter().any(|m| !m.next_step))
    }
}
