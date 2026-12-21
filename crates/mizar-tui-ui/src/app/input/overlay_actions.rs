use super::commands::parse_effort;
use crate::app::{AppAction, AppState, ApprovalMode, NoticeLevel, PendingSettingsModelPick};
use crate::mentions::format_mention_replacement;
use crate::overlay::{ApprovalDecision, OverlayAction, OverlayKind, SettingItemKind};
use crate::terminal::ProgramStatusState;
use crate::theme::ThemePreset;
use mizar_client_core::{ui_format, ui_text};

impl AppState {
    pub fn sync_input_completion_overlay(&mut self) {
        if self.overlay.is_modal() {
            return;
        }
        if self.bash_mode().is_none()
            && let Some((start, query)) = self.input.active_slash_trigger()
        {
            self.dismissed_mention = None;
            let selected = match &self.overlay.active {
                Some(OverlayKind::SlashComplete {
                    query: prev_query,
                    selected,
                    ..
                }) if prev_query == &query => *selected,
                _ => 0,
            };
            self.overlay.active = Some(OverlayKind::SlashComplete {
                token_start: start,
                query,
                selected,
            });
            return;
        }
        if let Some(caret) = self.input.active_mention_caret() {
            if self
                .dismissed_mention
                .as_ref()
                .is_some_and(|(s, q)| *s == caret.start && q == &caret.query)
            {
                if matches!(self.overlay.active, Some(OverlayKind::FileMention { .. })) {
                    self.overlay.active = None;
                }
                return;
            }
            self.dismissed_mention = None;
            let matches = self.file_cache.match_query(&self.workspace, &caret.query);
            let selected = match &self.overlay.active {
                Some(OverlayKind::FileMention {
                    matches: prev_matches,
                    selected: prev_sel,
                    ..
                }) => prev_matches
                    .get(*prev_sel)
                    .and_then(|prev| matches.iter().position(|m| m.path == prev.path))
                    .unwrap_or((*prev_sel).min(matches.len().saturating_sub(1))),
                _ => 0,
            };
            self.overlay.active = Some(OverlayKind::FileMention {
                token_start: caret.start,
                token_end: caret.end,
                path_end: caret.path_end,
                is_quoted: caret.is_quoted,
                query: caret.query,
                matches,
                selected,
            });
            return;
        }
        self.dismissed_mention = None;
        if matches!(
            self.overlay.active,
            Some(OverlayKind::SlashComplete { .. } | OverlayKind::FileMention { .. })
        ) {
            self.overlay.active = None;
        }
    }

    fn restore_settings_modal(&mut self, pending: PendingSettingsModelPick) {
        self.overlay.active = Some(OverlayKind::SettingsModal {
            items: pending.items,
            query: pending.query,
            active_tab: pending.active_tab,
            selected: pending.selected,
            save_path_hint: pending.save_path_hint,
        });
    }

    pub(super) fn apply_overlay_action(&mut self, action: OverlayAction) -> AppAction {
        let out = match action {
            OverlayAction::StopJob(id) => AppAction::StopJob(id),
            OverlayAction::Task(cmd) => AppAction::Task(cmd),
            OverlayAction::None => AppAction::None,
            OverlayAction::Close => {
                if let Some(closed) = self.overlay.active.take() {
                    match closed {
                        OverlayKind::Jobs => self.overlay.jobs.reset_view(),
                        OverlayKind::FileMention {
                            token_start, query, ..
                        } => {
                            self.dismissed_mention = Some((token_start, query));
                        }
                        OverlayKind::ModelPicker { .. } => {
                            if let Some(pending) = self.pending_settings_model_pick.take() {
                                self.restore_settings_modal(pending);
                            }
                        }
                        _ => {}
                    }
                }
                AppAction::None
            }
            OverlayAction::CompleteSlash {
                token_start,
                command,
                execute_now,
            } => {
                self.overlay.active = None;
                let end = self.input.cursor_byte();
                if execute_now {
                    self.input.clear();
                    self.handle_slash_command(&command)
                } else {
                    self.input
                        .replace_byte_range(token_start, end, &format!("/{command} "));
                    AppAction::None
                }
            }
            OverlayAction::CompleteMention {
                token_start,
                token_end,
                path_end,
                is_quoted,
                candidate,
            } => {
                self.overlay.active = None;
                self.dismissed_mention = None;
                let len = self.input.text().len();
                let safe_end = token_end.min(len);
                let safe_path_end = path_end.min(safe_end);
                let suffix = self.input.text()[safe_path_end..safe_end].to_string();
                let (replacement, cursor_offset) =
                    format_mention_replacement(&candidate, &suffix, is_quoted);
                self.input.replace_byte_range_with_cursor(
                    token_start,
                    safe_end,
                    &replacement,
                    cursor_offset,
                );
                self.sync_input_completion_overlay();
                AppAction::None
            }
            OverlayAction::SelectModel { provider, model } => {
                if let Some(mut pending) = self.pending_settings_model_pick.take() {
                    let is_default_model = pending.setting_key == "defaultModel";
                    let (next_p, next_m, raw_val, flash_val) = if model.trim().is_empty() {
                        (
                            None,
                            None,
                            String::new(),
                            if is_default_model {
                                ui_text("路由默认", "Router default").to_string()
                            } else {
                                ui_text("跟随会话模型", "Use session model").to_string()
                            },
                        )
                    } else if provider.trim().is_empty() {
                        (None, Some(model.clone()), model.clone(), model)
                    } else {
                        let combined = format!("{provider}/{model}");
                        (Some(provider), Some(model), combined.clone(), combined)
                    };
                    if is_default_model {
                        self.default_provider = next_p.clone();
                        self.default_model = next_m.clone();
                        if next_m.is_some() {
                            if let Some(p) = &next_p {
                                self.provider = Some(p.clone());
                            }
                            self.model = next_m.clone();
                            self.revisions.bump_welcome();
                        }
                    }
                    if let Some(item) = pending
                        .items
                        .iter_mut()
                        .find(|it| it.key == pending.setting_key)
                        && let SettingItemKind::Model {
                            provider: ref mut p_slot,
                            model: ref mut m_slot,
                        } = item.kind
                    {
                        *p_slot = next_p;
                        *m_slot = next_m;
                    }
                    let setting_key = pending.setting_key.clone();
                    self.restore_settings_modal(pending);
                    self.set_flash(ui_format!(
                        "✓ 已更新 {setting_key} = {flash_val}",
                        "Updated {setting_key} = {flash_val}"
                    ));
                    AppAction::ApplySetting {
                        key: setting_key,
                        value: raw_val,
                    }
                } else {
                    self.overlay.active = None;
                    self.provider = Some(provider);
                    self.model = Some(model);
                    self.revisions.bump_welcome();
                    self.push_notice(
                        NoticeLevel::Info,
                        ui_format!(
                            "已切换后续请求模型为：{}",
                            "Model for new requests: {}",
                            self.active_model_label()
                        ),
                    );
                    AppAction::None
                }
            }
            OverlayAction::SelectEffort(effort) => {
                self.overlay.active = None;
                self.set_effort(effort);
                AppAction::None
            }
            OverlayAction::PreviewTheme(preset) => {
                self.set_theme_preset(preset);
                AppAction::None
            }
            OverlayAction::CommitTheme(preset) => {
                self.overlay.active = None;
                self.set_theme_preset(preset);
                self.set_flash(ui_format!("✓ 主题已切换为 {}", "Theme: {}", preset.name()));
                AppAction::None
            }
            OverlayAction::RevertTheme(orig) => {
                self.overlay.active = None;
                self.set_theme_preset(orig);
                AppAction::None
            }
            OverlayAction::ApplyHistory(text) => {
                self.overlay.active = None;
                self.input.set_text_end(&text);
                AppAction::None
            }
            OverlayAction::InsertSkillSlash(skill_name) => {
                self.overlay.active = None;
                self.input.set_text_end(&format!("/{skill_name} "));
                AppAction::None
            }
            OverlayAction::SelectSession(session_id) => {
                self.overlay.active = None;
                if self.is_running_activity() {
                    self.push_notice(
                        NoticeLevel::Warn,
                        ui_text(
                            "请先等待或中断当前任务后再切换会话",
                            "Wait or cancel before switching sessions",
                        ),
                    );
                    AppAction::None
                } else {
                    AppAction::ResumeSession(session_id)
                }
            }
            OverlayAction::ForkSessionAtSeq(seq) => {
                self.overlay.active = None;
                if self.is_running_activity() {
                    self.push_notice(
                        NoticeLevel::Warn,
                        ui_text(
                            "请先等待或中断当前任务后再分支回溯",
                            "Wait or cancel before forking",
                        ),
                    );
                    AppAction::None
                } else {
                    AppAction::ForkSessionAtSeq(seq)
                }
            }
            OverlayAction::OpenSettingModelPicker { key } => {
                if !self.providers.iter().any(|p| !p.models.is_empty()) {
                    self.push_notice(
                        NoticeLevel::Warn,
                        ui_text("当前没有可用的模型路由列表", "No model routes available"),
                    );
                    return AppAction::None;
                }
                if let Some(OverlayKind::SettingsModal {
                    items,
                    query,
                    active_tab,
                    selected,
                    save_path_hint,
                }) = self.overlay.active.take()
                {
                    let current_hint =
                        items
                            .iter()
                            .find(|it| it.key == key)
                            .and_then(|it| match &it.kind {
                                SettingItemKind::Model {
                                    provider: Some(p),
                                    model: Some(m),
                                } if !p.is_empty() && !m.is_empty() => Some(format!("{p}/{m}")),
                                SettingItemKind::Model { model: Some(m), .. } if !m.is_empty() => {
                                    Some(m.clone())
                                }
                                _ => None,
                            });
                    let is_default_model = key == "defaultModel";
                    self.pending_settings_model_pick = Some(PendingSettingsModelPick {
                        setting_key: key,
                        items,
                        query,
                        active_tab,
                        selected,
                        save_path_hint,
                    });
                    let empty_option = if is_default_model {
                        (
                            ui_text("路由默认", "Router default"),
                            ui_text(
                                "按模型路由配置自动选择 (default)",
                                "Use the router default model (default)",
                            ),
                        )
                    } else {
                        (
                            ui_text("跟随会话模型", "Use session model"),
                            ui_text(
                                "随会话当前模型自动切换 (default)",
                                "Follow the current session model (default)",
                            ),
                        )
                    };
                    self.overlay.open_setting_model_picker(
                        &self.providers,
                        current_hint.as_deref(),
                        empty_option,
                    );
                }
                AppAction::None
            }
            OverlayAction::UpdateSetting { key, value } => {
                if key.starts_with("plugin.")
                    || key.starts_with("agentPlugin.")
                    || key.starts_with("mcp.")
                {
                    if self.is_running_activity() {
                        self.overlay.set_setting_toggle(&key, value != "true");
                        let msg = ui_text(
                            "当前有正在执行的任务，请等待完成后再切换",
                            "Wait for the task to finish before changing this setting",
                        );
                        self.push_notice(NoticeLevel::Warn, msg);
                        self.set_flash(msg);
                        return AppAction::None;
                    }
                    return AppAction::ApplySetting { key, value };
                }
                if key.starts_with("skill.") {
                    return AppAction::ApplySetting { key, value };
                }
                match key.as_str() {
                    "ui.theme" => {
                        if let Some(preset) = ThemePreset::parse(&value) {
                            self.set_theme_preset(preset);
                        }
                    }
                    "ui.interactionMode" => {
                        let Some(mode) = mizar_client_core::InteractionMode::parse(&value) else {
                            return AppAction::None;
                        };
                        self.interaction_mode = mode;
                        self.selection.clear();
                        self.item_cache.invalidate_layout();
                        self.set_flash(mode.label());
                        return AppAction::ApplySetting { key, value };
                    }
                    "ui.showThinking" => {
                        self.show_thinking = value == "true";
                        self.item_cache.invalidate_layout();
                    }
                    "ui.verboseExpanded" => {
                        self.verbose_expanded = value == "true";
                        self.item_cache.invalidate_layout();
                    }
                    "ui.logLevel" => {
                        let Some(level) = mizar_client_core::UiLogFilter::parse(&value) else {
                            return AppAction::None;
                        };
                        self.log_level = level;
                    }
                    "ui.sidePanelOpen" => {
                        self.side_panel.open = self.features.side_panel && value == "true";
                        self.selection.clear();
                        self.item_cache.invalidate_layout();
                    }
                    "ui.mouseCapture" => {
                        self.viewport.mouse_capture_enabled = value == "true";
                    }
                    "ui.approvalMode" => {
                        self.approval_mode = if value == "ask" {
                            ApprovalMode::Ask
                        } else {
                            ApprovalMode::Auto
                        };
                    }
                    "defaultModel" => {
                        if value.trim().is_empty() {
                            self.default_provider = None;
                            self.default_model = None;
                            self.set_flash(ui_format!(
                                "✓ 已清除默认模型（恢复路由默认）",
                                "Cleared default model (router default)"
                            ));
                            return AppAction::ApplySetting { key, value };
                        }
                    }
                    "reasoningEffort" => {
                        if value == "default" {
                            self.reasoning_effort = None;
                        } else if let Some(eff) = parse_effort(&value) {
                            self.reasoning_effort = Some(eff);
                        }
                    }
                    _ => {}
                }
                self.set_flash(ui_format!(
                    "✓ 已更新 {key} = {value}",
                    "Updated {key} = {value}"
                ));
                AppAction::ApplySetting { key, value }
            }
            OverlayAction::ResolveApproval { decision } => {
                if let Some(OverlayKind::Approval(mut ap)) = self.overlay.active.take() {
                    if decision == ApprovalDecision::AllowAlwaysForTool
                        && self.always_allowed_tools.insert(ap.tool_name.clone())
                    {
                        self.revisions.approval = self.revisions.approval.wrapping_add(1);
                    }
                    if let Some(tx) = ap.responder.take() {
                        let _ = tx.send(decision);
                    }
                    if !self.promote_next_approval() {
                        self.record_program_status(
                            if self.is_busy() {
                                ProgramStatusState::Working
                            } else {
                                ProgramStatusState::Idle
                            },
                            None,
                            None,
                        );
                    }
                }
                AppAction::None
            }
            OverlayAction::ResolveProviderSwitch { decision } => {
                if let Some(OverlayKind::ProviderSwitch(ps)) = self.overlay.active.take() {
                    AppAction::ResolveProviderSwitch {
                        decision,
                        pending: ps.pending,
                    }
                } else {
                    AppAction::None
                }
            }
        };
        if matches!(out, AppAction::None) && self.overlay.active.is_none() {
            let _ = self.promote_next_approval();
        }
        out
    }
}
