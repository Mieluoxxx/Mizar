use std::collections::HashMap;

pub const REVEAL_MIN_STEP_BYTES: usize = 4;
pub const REVEAL_CATCHUP_FRAMES: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RevealSlot {
    AssistantText(usize),
    AssistantReasoning(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlotRevealState {
    Animating {
        revealed_bytes: usize,
        total_bytes: usize,
    },
    CaughtUp {
        revealed_bytes: usize,
    },
    Finalized,
}

#[derive(Debug, Default)]
pub struct RevealController {
    pub enabled: bool,
    slots: HashMap<RevealSlot, SlotRevealState>,
    animating: Vec<RevealSlot>,
    generation: u64,
}

impl RevealController {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            ..Self::default()
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn clear(&mut self) {
        self.slots.clear();
        self.animating.clear();
        self.generation = self.generation.wrapping_add(1);
    }

    pub fn remove_item(&mut self, item_idx: usize) {
        let text = self.slots.remove(&RevealSlot::AssistantText(item_idx));
        let reasoning = self.slots.remove(&RevealSlot::AssistantReasoning(item_idx));
        if matches!(text, Some(SlotRevealState::Animating { .. }))
            || matches!(reasoning, Some(SlotRevealState::Animating { .. }))
        {
            self.animating.retain(|slot| {
                !matches!(*slot, RevealSlot::AssistantText(i) | RevealSlot::AssistantReasoning(i) if i == item_idx)
            });
        }
        if text.is_some() || reasoning.is_some() {
            self.generation = self.generation.wrapping_add(1);
        }
    }

    pub fn has_pending(&self) -> bool {
        self.enabled && !self.animating.is_empty()
    }

    pub fn observe(&mut self, slot: RevealSlot, total_bytes: usize, active: bool) {
        use SlotRevealState::{Animating, CaughtUp, Finalized};
        let previous = self.slots.get(&slot).copied();
        let next = if self.enabled && active {
            let revealed = match previous {
                Some(Finalized) => return,
                Some(Animating { revealed_bytes, .. } | CaughtUp { revealed_bytes }) => {
                    revealed_bytes
                }
                None => 0,
            };
            if revealed > total_bytes {
                self.generation = self.generation.wrapping_add(1);
            }
            if revealed < total_bytes {
                Some(Animating {
                    revealed_bytes: revealed,
                    total_bytes,
                })
            } else {
                Some(CaughtUp {
                    revealed_bytes: total_bytes,
                })
            }
        } else {
            let next = (total_bytes > 0).then_some(Finalized);
            if previous.is_some() && previous != next {
                self.generation = self.generation.wrapping_add(1);
            }
            next
        };
        if previous == next {
            return;
        }
        match (previous, next) {
            (Some(Animating { .. }), Some(Animating { .. })) => {}
            (Some(Animating { .. }), _) => self.animating.retain(|&s| s != slot),
            (_, Some(Animating { .. })) => self.animating.push(slot),
            _ => {}
        }
        if let Some(state) = next {
            self.slots.insert(slot, state);
        } else {
            self.slots.remove(&slot);
        }
    }

    pub fn snap_all(&mut self) {
        self.animating.clear();
        let mut changed = false;
        self.slots.retain(|_, state| match *state {
            SlotRevealState::Finalized => true,
            SlotRevealState::CaughtUp { revealed_bytes: n }
            | SlotRevealState::Animating { total_bytes: n, .. } => {
                changed = true;
                if n > 0 {
                    *state = SlotRevealState::Finalized;
                    true
                } else {
                    false
                }
            }
        });
        if changed {
            self.generation = self.generation.wrapping_add(1);
        }
    }

    pub fn tick(&mut self) -> bool {
        if !self.has_pending() {
            return false;
        }
        self.animating.retain(|slot| {
            let state = self.slots.get_mut(slot).unwrap();
            let SlotRevealState::Animating {
                revealed_bytes,
                total_bytes,
            } = state
            else {
                unreachable!("active reveal slot must be animating");
            };
            let backlog = *total_bytes - *revealed_bytes;
            *revealed_bytes += reveal_step(backlog).min(backlog);
            if *revealed_bytes == *total_bytes {
                *state = SlotRevealState::CaughtUp {
                    revealed_bytes: *total_bytes,
                };
                false
            } else {
                true
            }
        });
        self.generation = self.generation.wrapping_add(1);
        true
    }

    pub fn visible_slice<'a>(&self, slot: RevealSlot, full_text: &'a str) -> &'a str {
        if !self.enabled {
            return full_text;
        }
        let revealed_bytes = match self.slots.get(&slot) {
            None | Some(SlotRevealState::Finalized) => return full_text,
            Some(
                SlotRevealState::CaughtUp { revealed_bytes }
                | SlotRevealState::Animating { revealed_bytes, .. },
            ) => *revealed_bytes,
        };
        &full_text[..full_text.ceil_char_boundary(revealed_bytes)]
    }
}

pub fn reveal_step(backlog: usize) -> usize {
    backlog
        .div_ceil(REVEAL_CATCHUP_FRAMES)
        .max(REVEAL_MIN_STEP_BYTES)
}
