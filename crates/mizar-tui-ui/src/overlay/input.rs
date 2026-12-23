use mizar_client_core::{ApprovalDecision, SettingEntry, SettingItemKind};
use termina::event::{KeyCode, KeyEvent, Modifiers, MouseButton, MouseEvent, MouseEventKind};

use super::list::{
    ListNavOutcome, SETTINGS_TAB_HIT_BASE, SessionMatches, all_efforts, collect_setting_tabs,
    edit_query_key, filter_models, filter_skills, filter_slash, handle_searchable_list_key,
    move_sel_down, visible_setting_indices,
};
use super::{OverlayAction, OverlayKind, OverlayState, ProviderSwitchDecision};
use crate::selection::rect_contains;
use crate::theme::ThemePreset;

impl OverlayState {
    pub fn handle_key(&mut self, key: KeyEvent, skill_names: &[String]) -> Option<OverlayAction> {
        let active = self.active.as_mut()?;
        match active {
            OverlayKind::SlashComplete {
                token_start,
                query,
                selected,
            } => handle_slash_key(key, skill_names, *token_start, query, selected),
            OverlayKind::FileMention {
                token_start,
                token_end,
                path_end,
                is_quoted,
                matches,
                selected,
                ..
            } => match key.code {
                KeyCode::Escape => Some(OverlayAction::Close),
                KeyCode::Up => {
                    *selected = selected.saturating_sub(1);
                    Some(OverlayAction::None)
                }
                KeyCode::Down => {
                    move_sel_down(selected, matches.len());
                    Some(OverlayAction::None)
                }
                KeyCode::Tab | KeyCode::Enter
                    if key.modifiers == Modifiers::NONE && !matches.is_empty() =>
                {
                    Some(OverlayAction::CompleteMention {
                        token_start: *token_start,
                        token_end: *token_end,
                        path_end: *path_end,
                        is_quoted: *is_quoted,
                        candidate: matches[*selected].clone(),
                    })
                }
                _ => None,
            },
            OverlayKind::ModelPicker {
                items,
                query,
                selected,
            } => {
                let filtered = filter_models(items, query);
                handle_filtered_key(key, query, selected, filtered, |it| {
                    OverlayAction::SelectModel {
                        provider: it.provider_id.clone(),
                        model: it.model_id.clone(),
                    }
                })
            }
            OverlayKind::EffortPicker { selected } => {
                let all = all_efforts();
                match key.code {
                    KeyCode::Escape => Some(OverlayAction::Close),
                    KeyCode::Up | KeyCode::Left => {
                        *selected = selected.saturating_sub(1);
                        Some(OverlayAction::None)
                    }
                    KeyCode::Down | KeyCode::Right => {
                        move_sel_down(selected, all.len());
                        Some(OverlayAction::None)
                    }
                    KeyCode::Enter => Some(OverlayAction::SelectEffort(all[*selected])),
                    _ => Some(OverlayAction::None),
                }
            }
            OverlayKind::ThemePicker { selected, original } => {
                let all = ThemePreset::all();
                match key.code {
                    KeyCode::Escape => Some(OverlayAction::RevertTheme(*original)),
                    KeyCode::Up => {
                        *selected = selected.saturating_sub(1);
                        Some(OverlayAction::PreviewTheme(all[*selected]))
                    }
                    KeyCode::Down => {
                        move_sel_down(selected, all.len());
                        Some(OverlayAction::PreviewTheme(all[*selected]))
                    }
                    KeyCode::Enter => Some(OverlayAction::CommitTheme(all[*selected])),
                    _ => Some(OverlayAction::None),
                }
            }
            OverlayKind::HistorySearch {
                query,
                matches,
                selected,
            } => handle_history_key(key, query, matches, selected),
            OverlayKind::SkillPicker {
                items,
                query,
                selected,
            } => {
                let filtered = filter_skills(items, query);
                handle_filtered_key(key, query, selected, filtered, |it| {
                    OverlayAction::InsertSkillSlash(it.name.clone())
                })
            }
            OverlayKind::SessionPicker {
                items,
                matches,
                query,
                selected,
            } => {
                match handle_searchable_list_key(key, query, selected, matches.indices.len(), true)
                {
                    ListNavOutcome::Close => Some(OverlayAction::Close),
                    ListNavOutcome::Submit => matches
                        .indices
                        .get(*selected)
                        .and_then(|&idx| items.get(idx))
                        .map(|it| OverlayAction::SelectSession(it.session_id.clone())),
                    ListNavOutcome::ClearedQuery | ListNavOutcome::QueryChanged => {
                        *matches = SessionMatches::new(items, query);
                        Some(OverlayAction::None)
                    }
                    ListNavOutcome::Moved | ListNavOutcome::Unhandled => Some(OverlayAction::None),
                }
            }
            OverlayKind::SessionTree {
                entries,
                selected,
                pan_x,
            } => handle_tree_key(key, entries, selected, pan_x),
            OverlayKind::HelpModal { scroll } => Some(self.help.handle_key(key, scroll)),
            OverlayKind::SettingsModal {
                items,
                query,
                active_tab,
                selected,
                ..
            } => handle_settings_key(key, items, query, active_tab, selected),
            OverlayKind::Jobs => Some(self.jobs.key(key.code)),
            OverlayKind::Tasks(kind) => Some(self.tasks.key(*kind, key)),
            OverlayKind::Approval(ap) => handle_approval_key(key, ap),
            OverlayKind::ProviderSwitch(_) => handle_provider_switch_key(key),
        }
    }

    pub fn handle_mouse(
        &mut self,
        mouse: MouseEvent,
        skill_names: &[String],
    ) -> Option<OverlayAction> {
        let active = self.active.as_mut()?;
        if let OverlayKind::Tasks(kind) = active {
            return Some(self.tasks.mouse(*kind, mouse, &self.geometry));
        }
        if matches!(active, OverlayKind::Jobs) {
            return Some(self.jobs.mouse(mouse, &self.geometry));
        }
        let (col, row) = (mouse.column, mouse.row);
        if !matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left)) {
            let OverlayKind::HelpModal { scroll } = active else {
                return None;
            };
            let delta = match mouse.kind {
                MouseEventKind::ScrollUp => -3,
                MouseEventKind::ScrollDown => 3,
                _ => return None,
            };
            self.help.scroll_by(scroll, delta);
            return Some(OverlayAction::None);
        }
        if let Some(&(idx, _)) = self
            .geometry
            .item_rects
            .iter()
            .find(|(_, rect)| rect_contains(*rect, col, row))
        {
            return match active {
                OverlayKind::SlashComplete {
                    token_start, query, ..
                } => filter_slash(skill_names, query).get(idx).map(|e| {
                    OverlayAction::CompleteSlash {
                        token_start: *token_start,
                        command: e.command.clone(),
                        execute_now: !e.takes_arg,
                    }
                }),
                OverlayKind::FileMention {
                    token_start,
                    token_end,
                    path_end,
                    is_quoted,
                    matches,
                    ..
                } => matches.get(idx).map(|c| OverlayAction::CompleteMention {
                    token_start: *token_start,
                    token_end: *token_end,
                    path_end: *path_end,
                    is_quoted: *is_quoted,
                    candidate: c.clone(),
                }),
                OverlayKind::ModelPicker { items, query, .. } => filter_models(items, query)
                    .get(idx)
                    .map(|it| OverlayAction::SelectModel {
                        provider: it.provider_id.clone(),
                        model: it.model_id.clone(),
                    }),
                OverlayKind::EffortPicker { .. } => all_efforts()
                    .get(idx)
                    .copied()
                    .map(OverlayAction::SelectEffort),
                OverlayKind::ThemePicker { .. } => ThemePreset::all()
                    .get(idx)
                    .copied()
                    .map(OverlayAction::CommitTheme),
                OverlayKind::HistorySearch { matches, .. } => matches
                    .get(idx)
                    .map(str::to_owned)
                    .map(OverlayAction::ApplyHistory),
                OverlayKind::SkillPicker { items, query, .. } => filter_skills(items, query)
                    .get(idx)
                    .map(|it| OverlayAction::InsertSkillSlash(it.name.clone())),
                OverlayKind::SessionPicker { items, matches, .. } => matches
                    .indices
                    .get(idx)
                    .and_then(|&item_idx| items.get(item_idx))
                    .map(|it| OverlayAction::SelectSession(it.session_id.clone())),
                OverlayKind::SessionTree { entries, .. } => entries
                    .get(idx)
                    .filter(|node| node.can_fork)
                    .map(|node| OverlayAction::ForkSessionAtSeq(node.seq)),
                OverlayKind::Approval(ap) => match idx {
                    0 => Some(OverlayAction::ResolveApproval {
                        decision: ApprovalDecision::AllowOnce,
                    }),
                    1 => Some(OverlayAction::ResolveApproval {
                        decision: ApprovalDecision::AllowAlwaysForTool,
                    }),
                    2 => {
                        ap.editing_reason = true;
                        Some(OverlayAction::None)
                    }
                    _ => Some(OverlayAction::ResolveApproval {
                        decision: ApprovalDecision::Deny,
                    }),
                },
                OverlayKind::ProviderSwitch(_) => Some(OverlayAction::ResolveProviderSwitch {
                    decision: match idx {
                        0 => ProviderSwitchDecision::LocalHandoffFirst,
                        1 => ProviderSwitchDecision::KeepFullContext,
                        _ => ProviderSwitchDecision::Cancel,
                    },
                }),
                OverlayKind::SettingsModal {
                    items,
                    query,
                    active_tab,
                    selected,
                    ..
                } => {
                    if let Some(tab_idx) = idx.checked_sub(SETTINGS_TAB_HIT_BASE) {
                        let tabs = collect_setting_tabs(items);
                        if tab_idx < tabs.len() {
                            query.clear();
                            *active_tab = tab_idx;
                            *selected = 0;
                        }
                        return Some(OverlayAction::None);
                    }
                    let visible_indices = visible_setting_indices(items, *active_tab, query);
                    let &item_idx = visible_indices.get(idx)?;
                    *selected = idx;
                    Some(activate_setting(&mut items[item_idx]))
                }
                OverlayKind::Jobs | OverlayKind::Tasks(_) => None,
                OverlayKind::HelpModal { scroll } => {
                    self.help.select_tab(idx, scroll);
                    Some(OverlayAction::None)
                }
            };
        }
        if let Some(box_r) = self.geometry.last_box
            && !rect_contains(box_r, col, row)
        {
            if let OverlayKind::ThemePicker { original, .. } = active {
                return Some(OverlayAction::RevertTheme(*original));
            }
            if matches!(active, OverlayKind::ProviderSwitch(_)) {
                return Some(OverlayAction::ResolveProviderSwitch {
                    decision: ProviderSwitchDecision::Cancel,
                });
            }
            if !matches!(active, OverlayKind::Approval(_)) {
                return Some(OverlayAction::Close);
            }
        }
        Some(OverlayAction::None)
    }
}

fn handle_slash_key(
    key: KeyEvent,
    skill_names: &[String],
    token_start: usize,
    query: &str,
    selected: &mut usize,
) -> Option<OverlayAction> {
    let entries = filter_slash(skill_names, query);
    match key.code {
        KeyCode::Escape => Some(OverlayAction::Close),
        KeyCode::Up => {
            *selected = selected.saturating_sub(1);
            Some(OverlayAction::None)
        }
        KeyCode::Down => {
            move_sel_down(selected, entries.len());
            Some(OverlayAction::None)
        }
        KeyCode::Tab if key.modifiers == Modifiers::NONE => {
            entries
                .get(*selected)
                .map(|e| OverlayAction::CompleteSlash {
                    token_start,
                    command: e.command.clone(),
                    execute_now: false,
                })
        }
        KeyCode::Enter if key.modifiers == Modifiers::NONE && !entries.is_empty() => {
            let chosen = &entries[(*selected).min(entries.len() - 1)];
            Some(OverlayAction::CompleteSlash {
                token_start,
                command: chosen.command.clone(),
                execute_now: !chosen.takes_arg,
            })
        }
        _ => None,
    }
}

fn handle_filtered_key<T>(
    key: KeyEvent,
    query: &mut String,
    selected: &mut usize,
    filtered: Vec<&T>,
    choose: impl FnOnce(&T) -> OverlayAction,
) -> Option<OverlayAction> {
    match handle_searchable_list_key(key, query, selected, filtered.len(), false) {
        ListNavOutcome::Close => Some(OverlayAction::Close),
        ListNavOutcome::Submit => filtered.get(*selected).copied().map(choose),
        ListNavOutcome::Moved
        | ListNavOutcome::QueryChanged
        | ListNavOutcome::ClearedQuery
        | ListNavOutcome::Unhandled => Some(OverlayAction::None),
    }
}

fn handle_history_key(
    key: KeyEvent,
    query: &mut String,
    matches: &mut super::HistoryMatches,
    selected: &mut usize,
) -> Option<OverlayAction> {
    if matches!(key.code, KeyCode::Char('r')) && key.modifiers.contains(Modifiers::CONTROL) {
        if !matches.is_empty() {
            *selected = (*selected + 1) % matches.len();
        }
        return Some(OverlayAction::None);
    }
    match handle_searchable_list_key(key, query, selected, matches.len(), false) {
        ListNavOutcome::Close => Some(OverlayAction::Close),
        ListNavOutcome::Submit => matches
            .get(*selected)
            .map(str::to_owned)
            .map(OverlayAction::ApplyHistory)
            .or(Some(OverlayAction::Close)),
        ListNavOutcome::QueryChanged => {
            matches.filter(query);
            Some(OverlayAction::None)
        }
        ListNavOutcome::Moved | ListNavOutcome::ClearedQuery | ListNavOutcome::Unhandled => {
            Some(OverlayAction::None)
        }
    }
}

fn handle_tree_key(
    key: KeyEvent,
    entries: &[super::SessionTreeEntry],
    selected: &mut usize,
    pan_x: &mut usize,
) -> Option<OverlayAction> {
    match key.code {
        KeyCode::Escape | KeyCode::Char('q') => Some(OverlayAction::Close),
        KeyCode::Up | KeyCode::Char('k') => {
            *selected = selected.saturating_sub(1);
            Some(OverlayAction::None)
        }
        KeyCode::Down | KeyCode::Char('j') => {
            move_sel_down(selected, entries.len());
            Some(OverlayAction::None)
        }
        KeyCode::Left | KeyCode::Char('h') => {
            *pan_x = pan_x.saturating_sub(8);
            Some(OverlayAction::None)
        }
        KeyCode::Right | KeyCode::Char('l') => {
            *pan_x = pan_x.saturating_add(8);
            Some(OverlayAction::None)
        }
        KeyCode::Enter | KeyCode::Char('f') => {
            if let Some(node) = entries.get(*selected)
                && node.can_fork
            {
                Some(OverlayAction::ForkSessionAtSeq(node.seq))
            } else {
                Some(OverlayAction::None)
            }
        }
        _ => Some(OverlayAction::None),
    }
}

fn handle_settings_key(
    key: KeyEvent,
    items: &mut [SettingEntry],
    query: &mut String,
    active_tab: &mut usize,
    selected: &mut usize,
) -> Option<OverlayAction> {
    let tabs = collect_setting_tabs(items);
    let visible_indices = visible_setting_indices(items, *active_tab, query);
    match key.code {
        KeyCode::Escape if !query.is_empty() => {
            query.clear();
            *selected = 0;
            Some(OverlayAction::None)
        }
        KeyCode::Escape => Some(OverlayAction::Close),
        KeyCode::Tab if !tabs.is_empty() => {
            if !query.is_empty() {
                query.clear();
            } else {
                *active_tab = (*active_tab + 1) % tabs.len();
            }
            *selected = 0;
            Some(OverlayAction::None)
        }
        KeyCode::BackTab if !tabs.is_empty() => {
            if !query.is_empty() {
                query.clear();
            } else {
                *active_tab = (*active_tab + tabs.len() - 1) % tabs.len();
            }
            *selected = 0;
            Some(OverlayAction::None)
        }
        KeyCode::Up => {
            *selected = selected.saturating_sub(1);
            Some(OverlayAction::None)
        }
        KeyCode::Down => {
            move_sel_down(selected, visible_indices.len());
            Some(OverlayAction::None)
        }
        KeyCode::Left => {
            if let Some(&item_idx) = visible_indices.get(*selected) {
                let item = &mut items[item_idx];
                if matches!(item.kind, SettingItemKind::Model { .. }) {
                    Some(OverlayAction::None)
                } else {
                    let value = item.step_value(-1);
                    Some(OverlayAction::UpdateSetting {
                        key: item.key.clone(),
                        value,
                    })
                }
            } else {
                Some(OverlayAction::None)
            }
        }
        KeyCode::Delete | KeyCode::Backspace
            if matches!(key.code, KeyCode::Delete) || query.is_empty() =>
        {
            if let Some(&item_idx) = visible_indices.get(*selected)
                && let item = &mut items[item_idx]
                && let SettingItemKind::Model { provider, model } = &mut item.kind
            {
                *provider = None;
                *model = None;
                Some(OverlayAction::UpdateSetting {
                    key: item.key.clone(),
                    value: String::new(),
                })
            } else {
                Some(OverlayAction::None)
            }
        }
        KeyCode::Right | KeyCode::Enter => Some(
            visible_indices
                .get(*selected)
                .map_or(OverlayAction::None, |&item_idx| {
                    activate_setting(&mut items[item_idx])
                }),
        ),
        KeyCode::Char(' ') if query.is_empty() => Some(
            visible_indices
                .get(*selected)
                .map_or(OverlayAction::None, |&item_idx| {
                    activate_setting(&mut items[item_idx])
                }),
        ),
        _ => {
            edit_query_key(key, query, selected);
            Some(OverlayAction::None)
        }
    }
}

fn handle_approval_key(key: KeyEvent, ap: &mut super::PendingApproval) -> Option<OverlayAction> {
    if ap.editing_reason {
        match key.code {
            KeyCode::Escape => {
                ap.editing_reason = false;
                Some(OverlayAction::None)
            }
            KeyCode::Enter => {
                let reason = ap.deny_reason.trim().to_string();
                let decision = if reason.is_empty() {
                    ApprovalDecision::Deny
                } else {
                    ApprovalDecision::DenyWithReason(reason)
                };
                Some(OverlayAction::ResolveApproval { decision })
            }
            KeyCode::Backspace => {
                ap.deny_reason.pop();
                Some(OverlayAction::None)
            }
            KeyCode::Char(c) if !key.modifiers.contains(Modifiers::CONTROL) => {
                ap.deny_reason.push(c);
                Some(OverlayAction::None)
            }
            _ => Some(OverlayAction::None),
        }
    } else {
        match key.code {
            KeyCode::Char('y') | KeyCode::Enter => Some(OverlayAction::ResolveApproval {
                decision: ApprovalDecision::AllowOnce,
            }),
            KeyCode::Char('a') => Some(OverlayAction::ResolveApproval {
                decision: ApprovalDecision::AllowAlwaysForTool,
            }),
            KeyCode::Char('r') => {
                ap.editing_reason = true;
                Some(OverlayAction::None)
            }
            KeyCode::Char('n') | KeyCode::Escape => Some(OverlayAction::ResolveApproval {
                decision: ApprovalDecision::Deny,
            }),
            _ => Some(OverlayAction::None),
        }
    }
}

fn handle_provider_switch_key(key: KeyEvent) -> Option<OverlayAction> {
    match key.code {
        KeyCode::Char('h') | KeyCode::Enter => Some(OverlayAction::ResolveProviderSwitch {
            decision: ProviderSwitchDecision::LocalHandoffFirst,
        }),
        KeyCode::Char('k') => Some(OverlayAction::ResolveProviderSwitch {
            decision: ProviderSwitchDecision::KeepFullContext,
        }),
        KeyCode::Char('c' | 'q') | KeyCode::Escape => Some(OverlayAction::ResolveProviderSwitch {
            decision: ProviderSwitchDecision::Cancel,
        }),
        _ => Some(OverlayAction::None),
    }
}

fn activate_setting(item: &mut SettingEntry) -> OverlayAction {
    if matches!(item.kind, SettingItemKind::Model { .. }) {
        OverlayAction::OpenSettingModelPicker {
            key: item.key.clone(),
        }
    } else {
        let value = item.step_value(1);
        OverlayAction::UpdateSetting {
            key: item.key.clone(),
            value,
        }
    }
}
