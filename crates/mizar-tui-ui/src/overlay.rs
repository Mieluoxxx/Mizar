use futures::channel::oneshot;
pub use mizar_client_core::{
    ApprovalDecision, MentionCandidate, MentionCandidateKind, ModelPickerItem, PendingApproval,
    SessionPickerItem, SessionTreeEntry, SettingEntry, SettingItemKind, SkillPickerItem,
    WorkspaceFileCache,
};
use mizar_llm_types::{ImageAttachment, ProviderInfo, ReasoningEffort};
use ratatui::layout::Rect;

use crate::theme::ThemePreset;

mod help;
mod input;
mod jobs;
mod tasks;
pub use jobs::{JobRow, JobsPanel};
pub use tasks::{AgentEntry, TaskCommand, TaskDetail, TaskKind, TaskPanel, TaskRow};
mod list;
mod render;
mod render_modals;

use list::visible_setting_indices;
pub use list::{
    HistoryMatches, SessionMatches, SlashEntry, all_efforts, builtin_slash_entries,
    filter_session_picker_indices,
};
pub use render::{format_session_picker_row, render_overlay};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingColdStartSubmit {
    Prompt {
        text: String,
        images: Vec<ImageAttachment>,
        steer: bool,
    },
    ResumeInterruptedTurn,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingProviderSwitch {
    pub from_provider: String,
    pub to_provider: String,
    pub target_model: String,
    pub estimated_tokens: u64,
    pub pending: PendingColdStartSubmit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderSwitchDecision {
    LocalHandoffFirst,
    KeepFullContext,
    Cancel,
}

pub enum OverlayKind {
    Jobs,
    Tasks(TaskKind),
    SlashComplete {
        token_start: usize,
        query: String,
        selected: usize,
    },
    FileMention {
        token_start: usize,
        token_end: usize,
        path_end: usize,
        is_quoted: bool,
        query: String,
        matches: Vec<MentionCandidate>,
        selected: usize,
    },
    ModelPicker {
        items: Vec<ModelPickerItem>,
        query: String,
        selected: usize,
    },
    EffortPicker {
        selected: usize,
    },
    ThemePicker {
        selected: usize,
        original: ThemePreset,
    },
    HistorySearch {
        query: String,
        matches: HistoryMatches,
        selected: usize,
    },
    SkillPicker {
        items: Vec<SkillPickerItem>,
        query: String,
        selected: usize,
    },
    SessionPicker {
        items: Vec<SessionPickerItem>,
        matches: SessionMatches,
        query: String,
        selected: usize,
    },
    SessionTree {
        entries: Vec<SessionTreeEntry>,
        selected: usize,
        pan_x: usize,
    },
    HelpModal {
        scroll: usize,
    },
    SettingsModal {
        items: Vec<SettingEntry>,
        query: String,
        active_tab: usize,
        selected: usize,
        save_path_hint: String,
    },
    Approval(PendingApproval),
    ProviderSwitch(PendingProviderSwitch),
}

pub enum OverlayAction {
    StopJob(String),
    Task(TaskCommand),
    None,
    Close,
    CompleteSlash {
        token_start: usize,
        command: String,
        execute_now: bool,
    },
    CompleteMention {
        token_start: usize,
        token_end: usize,
        path_end: usize,
        is_quoted: bool,
        candidate: MentionCandidate,
    },
    SelectModel {
        provider: String,
        model: String,
    },
    SelectEffort(ReasoningEffort),
    PreviewTheme(ThemePreset),
    CommitTheme(ThemePreset),
    RevertTheme(ThemePreset),
    ApplyHistory(String),
    InsertSkillSlash(String),
    SelectSession(String),
    ForkSessionAtSeq(u64),
    OpenSettingModelPicker {
        key: String,
    },
    UpdateSetting {
        key: String,
        value: String,
    },
    ResolveApproval {
        decision: ApprovalDecision,
    },
    ResolveProviderSwitch {
        decision: ProviderSwitchDecision,
    },
}

#[derive(Default)]
struct OverlayGeometry {
    last_box: Option<Rect>,
    item_rects: Vec<(usize, Rect)>,
}

#[derive(Default)]
pub struct OverlayState {
    pub active: Option<OverlayKind>,
    pub approval_queue: std::collections::VecDeque<PendingApproval>,
    pub jobs: JobsPanel,
    pub tasks: TaskPanel,
    geometry: OverlayGeometry,
    help: help::HelpView,
}

impl OverlayState {
    pub fn is_modal(&self) -> bool {
        matches!(
            self.active,
            Some(ref kind)
                if !matches!(
                    kind,
                    OverlayKind::SlashComplete { .. } | OverlayKind::FileMention { .. }
                )
        )
    }

    pub fn is_open(&self) -> bool {
        self.active.is_some()
    }

    pub fn last_box(&self) -> Option<Rect> {
        self.geometry.last_box
    }

    pub fn promote_next_approval(&mut self) -> Option<String> {
        if self.active.is_some() {
            return None;
        }
        let next = self.approval_queue.pop_front()?;
        let tool = next.tool_name.clone();
        self.active = Some(OverlayKind::Approval(next));
        Some(tool)
    }

    pub fn resolve_all_approvals(&mut self, decision: ApprovalDecision) {
        if let Some(OverlayKind::Approval(mut ap)) = self.active.take()
            && let Some(tx) = ap.responder.take()
        {
            let _ = tx.send(decision.clone());
        }
        while let Some(mut ap) = self.approval_queue.pop_front() {
            if let Some(tx) = ap.responder.take() {
                let _ = tx.send(decision.clone());
            }
        }
    }

    pub fn open_model_picker(&mut self, providers: &[ProviderInfo], current_model: Option<&str>) {
        self.open_model_picker_with_follow(providers, current_model, None);
    }

    pub fn open_setting_model_picker(
        &mut self,
        providers: &[ProviderInfo],
        current_model: Option<&str>,
        empty_option: (&str, &str),
    ) {
        self.open_model_picker_with_follow(providers, current_model, Some(empty_option));
    }

    fn open_model_picker_with_follow(
        &mut self,
        providers: &[ProviderInfo],
        current_model: Option<&str>,
        empty_option: Option<(&str, &str)>,
    ) {
        let mut items = Vec::new();
        if let Some((label, detail)) = empty_option {
            items.push(ModelPickerItem {
                provider_id: String::new(),
                model_id: String::new(),
                label: label.to_string(),
                detail: detail.to_string(),
            });
        }
        for p in providers {
            for m in &p.models {
                let ctx = m
                    .context_window
                    .map(|c| format!("ctx {}k", c / 1000))
                    .unwrap_or_default();
                items.push(ModelPickerItem {
                    provider_id: p.id.clone(),
                    model_id: m.id.clone(),
                    label: format!("{}/{}", p.id, m.id),
                    detail: format!("{} {}", p.protocol, ctx).trim().to_string(),
                });
            }
        }
        let selected = current_model
            .and_then(|cur| {
                items.iter().position(|it| {
                    !it.model_id.is_empty() && (it.model_id == cur || it.label == cur)
                })
            })
            .unwrap_or(0);
        self.active = Some(OverlayKind::ModelPicker {
            items,
            query: String::new(),
            selected,
        });
    }

    pub fn open_effort_picker(&mut self, current: Option<ReasoningEffort>) {
        let all = all_efforts();
        let selected = all
            .iter()
            .position(|&e| e == current.unwrap_or(ReasoningEffort::Medium))
            .unwrap_or_default();
        self.active = Some(OverlayKind::EffortPicker { selected });
    }

    pub fn open_theme_picker(&mut self, current: ThemePreset) {
        let selected = ThemePreset::all()
            .iter()
            .position(|p| *p == current)
            .unwrap_or(0);
        self.active = Some(OverlayKind::ThemePicker {
            selected,
            original: current,
        });
    }

    pub fn open_history_search(&mut self, history: std::sync::Arc<[std::sync::Arc<str>]>) {
        let matches = HistoryMatches::new(history);
        self.active = Some(OverlayKind::HistorySearch {
            query: String::new(),
            matches,
            selected: 0,
        });
    }

    pub fn open_skill_picker(&mut self, items: Vec<SkillPickerItem>) {
        self.active = Some(OverlayKind::SkillPicker {
            items,
            query: String::new(),
            selected: 0,
        });
    }

    pub fn open_session_picker(&mut self, items: Vec<SessionPickerItem>) {
        self.active = Some(OverlayKind::SessionPicker {
            matches: SessionMatches::new(&items, ""),
            items,
            query: String::new(),
            selected: 0,
        });
    }

    pub fn open_session_tree(&mut self, entries: Vec<SessionTreeEntry>) {
        let selected = entries.len().saturating_sub(1);
        self.active = Some(OverlayKind::SessionTree {
            entries,
            selected,
            pan_x: 0,
        });
    }

    pub fn open_tasks(&mut self, kind: TaskKind) {
        self.tasks.reset();
        self.active = Some(OverlayKind::Tasks(kind));
    }

    pub fn tasks_open(&self) -> bool {
        matches!(self.active, Some(OverlayKind::Tasks(_)))
    }

    pub fn open_jobs(&mut self) {
        self.jobs.reset_view();
        self.active = Some(OverlayKind::Jobs);
    }

    pub fn jobs_open(&self) -> bool {
        matches!(self.active, Some(OverlayKind::Jobs))
    }

    pub fn open_help(&mut self) {
        self.help = help::HelpView::default();
        self.active = Some(OverlayKind::HelpModal { scroll: 0 });
    }

    pub fn open_settings(
        &mut self,
        items: Vec<SettingEntry>,
        initial_query: Option<String>,
        save_path_hint: String,
    ) {
        self.active = Some(OverlayKind::SettingsModal {
            items,
            query: initial_query.unwrap_or_default(),
            active_tab: 0,
            selected: 0,
            save_path_hint,
        });
    }

    pub fn is_settings_open(&self) -> bool {
        matches!(self.active, Some(OverlayKind::SettingsModal { .. }))
    }

    pub fn refresh_settings(&mut self, new_items: Vec<SettingEntry>) {
        if let Some(OverlayKind::SettingsModal {
            items,
            query,
            active_tab,
            selected,
            ..
        }) = &mut self.active
        {
            refresh_settings_items(items, query, active_tab, selected, new_items);
        }
    }

    pub fn set_setting_toggle(&mut self, key: &str, new_value: bool) {
        if let Some(OverlayKind::SettingsModal { items, .. }) = &mut self.active
            && let Some(item) = items.iter_mut().find(|entry| entry.key == key)
            && let SettingItemKind::Toggle { value } = &mut item.kind
        {
            *value = new_value;
        }
    }

    pub fn open_approval(
        &mut self,
        tool_name: String,
        args_preview: String,
        responder: oneshot::Sender<ApprovalDecision>,
    ) -> bool {
        let req = PendingApproval {
            tool_name,
            args_preview,
            editing_reason: false,
            deny_reason: String::new(),
            responder: Some(responder),
        };
        if self.is_modal() {
            self.approval_queue.push_back(req);
            false
        } else {
            self.active = Some(OverlayKind::Approval(req));
            true
        }
    }

    pub fn open_provider_switch(&mut self, req: PendingProviderSwitch) {
        self.active = Some(OverlayKind::ProviderSwitch(req));
    }
}

pub(crate) fn refresh_settings_items(
    items: &mut Vec<SettingEntry>,
    query: &str,
    active_tab: &mut usize,
    selected: &mut usize,
    new_items: Vec<SettingEntry>,
) {
    let prev_tab = list::collect_setting_tabs(items)
        .get(*active_tab)
        .map(|s| (*s).to_string());
    let prev_key = visible_setting_indices(items, *active_tab, query)
        .get(*selected)
        .and_then(|&idx| items.get(idx))
        .map(|entry| entry.key.clone());
    *items = new_items;
    let tabs = list::collect_setting_tabs(items);
    if tabs.is_empty() {
        *active_tab = 0;
    } else if let Some(prev) = prev_tab.as_deref()
        && let Some(pos) = tabs.iter().position(|&tab| tab == prev)
    {
        *active_tab = pos;
    } else {
        *active_tab = (*active_tab).min(tabs.len() - 1);
    }
    let visible = visible_setting_indices(items, *active_tab, query);
    if visible.is_empty() {
        *selected = 0;
    } else if let Some(prev) = prev_key
        && let Some(pos) = visible.iter().position(|&idx| items[idx].key == prev)
    {
        *selected = pos;
    } else {
        *selected = (*selected).min(visible.len() - 1);
    }
}
