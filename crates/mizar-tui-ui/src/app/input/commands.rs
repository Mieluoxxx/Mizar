use mizar_client_core::{ui_format, ui_text};
use std::path::PathBuf;

use mizar_llm_types::{MAX_IMAGES_PER_MESSAGE, ReasoningEffort};

use crate::app::{ActivityState, AppAction, AppState, ApprovalMode, NoticeLevel};
use crate::theme::ThemePreset;

fn builtin_command(text: &str) -> Option<&str> {
    let cmd = text.trim_start().strip_prefix('/')?.trim_start();
    let name = cmd.split_whitespace().next()?;
    is_builtin_slash_cmd(&name.to_ascii_lowercase()).then_some(cmd)
}

impl AppState {
    pub fn accepts_image_paste(&self) -> bool {
        self.bash_mode().is_none()
            && builtin_command(self.input.text()).is_none()
            && self.input.active_mention_caret().is_none()
    }

    pub(super) fn prepare_submit(&mut self, immediate: bool) -> AppAction {
        let preview = self.input.text().trim();
        if preview.is_empty() {
            self.input.take();
            if self.selected_prompt().is_some() {
                return AppAction::None;
            }
            if !immediate
                && self.can_resume_interrupted_turn
                && !self.is_running_activity()
                && !self.is_bash_running()
                && !self.is_handing_off()
                && self.bash_mode().is_none()
            {
                return AppAction::ResumeInterruptedTurn;
            }
            if immediate
                && let Some(item) = self
                    .prompts()
                    .and_then(|q| q.items().iter().find(|m| !m.next_step))
            {
                return AppAction::PromotePrompt(item.id.clone());
            }
            return AppAction::None;
        }

        let bash = self.bash_mode();
        if (bash.is_some() || builtin_command(preview).is_some()) && self.input.has_images() {
            self.set_flash(ui_text(
                "命令不能携带图片附件，请先移除图片或改为普通消息",
                "Remove images before running a command",
            ));
            return AppAction::None;
        }
        if let Some(mode) = bash {
            let expanded = self.input.expand_text();
            let cmd = mode.extract_command(&expanded);
            if cmd.is_empty() {
                self.set_flash(ui_text(
                    "请输入要在 Bash 中执行的命令（或按 Esc 退出）",
                    "Enter a Bash command or press Esc to exit",
                ));
                return AppAction::None;
            }
            if self.is_busy() {
                self.set_flash(ui_text(
                    "模型正在生成中，请等待回合结束或按 Esc 取消后再运行 Bash 命令",
                    "Wait for the response or press Esc before running Bash",
                ));
                return AppAction::None;
            }
            if self.is_bash_running() {
                self.set_flash(ui_text(
                    "已有 Bash 命令正在运行，请先按 Esc 取消",
                    "Bash already running. Press Esc to cancel.",
                ));
                return AppAction::None;
            }
            if self.is_handing_off() {
                self.set_flash(ui_text(
                    "上下文正在交接中，请等待完成或按 Esc 取消后再运行 Bash 命令",
                    "Wait for handoff or press Esc before running Bash",
                ));
                return AppAction::None;
            }

            let raw = self.input.take();
            let trimmed = raw.trim();
            let command = mode.extract_command(trimmed).to_string();
            self.overlay.active = None;
            self.dismissed_mention = None;
            self.input.push_history(trimmed);
            self.scroll_to_bottom();
            return AppAction::RunLocalBash {
                command,
                exclude_from_context: mode.exclude_from_context(),
            };
        }

        if (self.is_bash_running() || matches!(self.activity, ActivityState::HandingOff { .. }))
            && let Some(cmd) = builtin_command(preview)
            && !matches!(
                cmd.split_whitespace()
                    .next()
                    .unwrap_or_default()
                    .to_ascii_lowercase()
                    .as_str(),
                "exit"
                    | "quit"
                    | "q"
                    | "help"
                    | "h"
                    | "mouse"
                    | "session"
                    | "jobs"
                    | "agents"
                    | "schedule"
            )
        {
            self.set_flash(ui_text(
                "请等待当前操作结束后再执行命令",
                "Wait for the current operation before running a command",
            ));
            return AppAction::None;
        }

        let image_count = self.input.image_count();
        if image_count > 0 {
            if image_count > MAX_IMAGES_PER_MESSAGE {
                let msg = ui_format!(
                    "单条消息最多附加 {MAX_IMAGES_PER_MESSAGE} 张图片，请先删减多余图片后再发送",
                    "Remove extra images (limit: {MAX_IMAGES_PER_MESSAGE})"
                );
                self.set_flash(msg.clone());
                self.push_notice(NoticeLevel::Warn, msg);
                return AppAction::None;
            }
            if !self.active_model_supports_images() {
                self.reject_unsupported_images_notice();
                return AppAction::None;
            }
        }

        let (raw, images) = self.input.take_with_images();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return AppAction::None;
        }
        self.overlay.active = None;
        self.dismissed_mention = None;
        self.input.push_history(trimmed);
        self.scroll_to_bottom();

        if let Some(cmd_line) = builtin_command(trimmed) {
            return self.handle_slash_command(cmd_line);
        }

        let steer = immediate && self.is_busy();
        if steer {
            self.set_flash(ui_text("已提交插话", "Steer submitted"));
        } else if self.is_running_activity() {
            self.set_flash(ui_text("已加入下一轮排队", "Queued for the next turn"));
        }
        let raw_images = images.into_iter().map(|(_, img)| img).collect();
        Self::prompt_action(trimmed.to_string(), raw_images, steer)
    }

    pub(super) fn handle_slash_command(&mut self, cmd_line: &str) -> AppAction {
        let mut parts = cmd_line.splitn(2, char::is_whitespace);
        let cmd = parts.next().unwrap_or("").to_ascii_lowercase();
        let arg = parts.next().map(str::trim).filter(|s| !s.is_empty());

        match cmd.as_str() {
            "exit" | "quit" | "q" => {
                self.should_quit = true;
                AppAction::Quit
            }
            "jobs" => {
                self.selection.clear();
                self.overlay.open_jobs();
                AppAction::None
            }
            "agents" | "schedule" => {
                use crate::overlay::{TaskCommand, TaskKind};
                let kind = if cmd == "agents" {
                    TaskKind::Agents
                } else {
                    TaskKind::Schedule
                };
                if let Some(text) = arg {
                    AppAction::Task(TaskCommand::Create(kind, text.to_owned()))
                } else {
                    self.overlay.open_tasks(kind);
                    AppAction::None
                }
            }
            "help" | "h" => {
                self.overlay.open_help();
                AppAction::None
            }
            "settings" | "config" => AppAction::OpenSettings(arg.map(ToString::to_string)),
            "reload" => AppAction::ReloadRuntime,
            "tools" => AppAction::ShowTools,
            "mcp" => AppAction::ShowMcp,
            "skills" => match arg {
                Some("list") => AppAction::ShowSkills,
                _ => AppAction::OpenSkillPicker,
            },
            "instructions" => AppAction::ShowInstructions,
            "tree" => AppAction::OpenSessionTree,
            "mouse" if crate::terminal::is_linux_console() => {
                self.set_flash(ui_text(
                    "文本控制台不支持鼠标捕获",
                    "Mouse capture unavailable on this console",
                ));
                AppAction::None
            }
            "mouse" => {
                let next = match arg {
                    Some("on" | "true") => true,
                    Some("off" | "false") => false,
                    _ => !self.viewport.mouse_capture_enabled,
                };
                self.viewport.mouse_capture_enabled = next;
                AppAction::SetMouseCapture(next)
            }
            "trace" => {
                if !self.features.trajectory_view {
                    return AppAction::None;
                }
                AppAction::OpenTrajectoryScene(self.trajectory_scene.mode)
            }
            "panel" => self.toggle_side_panel(true),
            "theme" => match arg {
                None => {
                    self.overlay.open_theme_picker(self.theme_preset);
                    AppAction::None
                }
                Some(name) => {
                    if let Some(preset) = ThemePreset::parse(name) {
                        self.set_theme_preset(preset);
                        self.set_flash(ui_format!("✓ 主题已切换为 {}", "Theme: {}", preset.name()));
                    } else {
                        self.push_notice(
                            NoticeLevel::Warn,
                            ui_format!("未知主题 `{name}`，可选：auto / mist-dark / mist-light / sakura-dark / system / ansi16", "Unknown theme `{name}`. Use auto / mist-dark / mist-light / sakura-dark / system / ansi16"
                            ),
                        );
                    }
                    AppAction::None
                }
            },
            "approval" => {
                match arg {
                    None => {
                        self.push_notice(
                        NoticeLevel::Info,
                        ui_format!("当前工具审批模式：{}（可用 `/approval auto` 或 `/approval ask` 切换）", "Approval: {} (use `/approval auto` or `/approval ask`)",
                            self.approval_mode.as_str()
                        ),
                    );
                        AppAction::None
                    }
                    Some("auto" | "off") => {
                        self.approval_mode = ApprovalMode::Auto;
                        self.push_notice(
                            NoticeLevel::Info,
                            ui_text(
                                "工具审批模式已设为：auto（自动放行）",
                                "Approval: auto (allow tools)",
                            ),
                        );
                        AppAction::None
                    }
                    Some("ask" | "on") => {
                        self.approval_mode = ApprovalMode::Ask;
                        self.push_notice(
                            NoticeLevel::Info,
                            ui_text(
                                "工具审批模式已设为：ask（写文件与 Shell 将弹窗确认）",
                                "Approval: ask (confirm file writes and shell commands)",
                            ),
                        );
                        AppAction::None
                    }
                    Some(other) => {
                        self.push_notice(
                            NoticeLevel::Warn,
                            ui_format!(
                                "未知审批模式 `{other}`，可选：auto / ask",
                                "Unknown approval mode `{other}`. Use auto / ask"
                            ),
                        );
                        AppAction::None
                    }
                }
            }
            "clear" | "new" => {
                if self.is_running_activity() {
                    self.push_notice(
                        NoticeLevel::Warn,
                        ui_text(
                            "请先按 Esc 中断当前任务再开启新会话",
                            "Press Esc to stop the current task first",
                        ),
                    );
                    AppAction::None
                } else {
                    AppAction::NewSession
                }
            }
            "thinking" => {
                self.show_thinking = !self.show_thinking;
                self.item_cache.invalidate_layout();
                let state = if self.show_thinking {
                    ui_text("开启", "on")
                } else {
                    ui_text("隐藏", "off")
                };
                self.push_notice(
                    NoticeLevel::Info,
                    ui_format!("思考过程显示已{state}", "Show reasoning: {state}"),
                );
                AppAction::None
            }
            "model" => match arg {
                None => self.open_model_selector(),
                other => AppAction::ShowOrSwitchModel(other.map(ToString::to_string)),
            },
            "effort" => match arg {
                None => {
                    self.overlay.open_effort_picker(self.reasoning_effort);
                    AppAction::None
                }
                Some(raw_effort) => {
                    if let Some(parsed) = parse_effort(raw_effort) {
                        self.set_effort(parsed);
                    } else {
                        self.push_notice(
                            NoticeLevel::Warn,
                            ui_format!("未知推理强度 `{raw_effort}`，可选：off / low / medium / high / xhigh / max", "Unknown effort `{raw_effort}`. Use off / low / medium / high / xhigh / max"
                            ),
                        );
                    }
                    AppAction::None
                }
            },
            "stats" => AppAction::ShowStats,
            "session" => AppAction::ShowSessionInfo,
            "compact" => {
                if self.is_running_activity() {
                    self.push_notice(
                        NoticeLevel::Warn,
                        ui_text("当前已有任务或压缩正在运行，请先等待完成或按 Esc 取消后再执行 /compact", "Wait or press Esc before running /compact"),
                    );
                    AppAction::None
                } else {
                    AppAction::CompactSession(arg.map(ToString::to_string))
                }
            }
            "resume" => {
                if self.is_running_activity() {
                    self.push_notice(
                        NoticeLevel::Warn,
                        ui_text(
                            "当前已有任务正在运行，请等待完成或按 Esc 取消后再切换会话",
                            "Wait or press Esc before switching sessions",
                        ),
                    );
                    AppAction::None
                } else {
                    match arg.map(str::trim).filter(|s| !s.is_empty()) {
                        Some(session_id) => AppAction::ResumeSession(session_id.to_string()),
                        None => AppAction::OpenSessionPicker,
                    }
                }
            }
            "rename" => AppAction::RenameSession(
                arg.map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string),
            ),
            "export" => AppAction::ExportTrajectory(arg.map(PathBuf::from)),
            _ => AppAction::None,
        }
    }
}

fn is_builtin_slash_cmd(cmd: &str) -> bool {
    matches!(
        cmd,
        "exit"
            | "quit"
            | "q"
            | "jobs"
            | "agents"
            | "schedule"
            | "help"
            | "h"
            | "resume"
            | "rename"
            | "settings"
            | "config"
            | "reload"
            | "tools"
            | "mcp"
            | "skills"
            | "instructions"
            | "clear"
            | "new"
            | "thinking"
            | "model"
            | "effort"
            | "stats"
            | "session"
            | "compact"
            | "export"
            | "trace"
            | "tree"
            | "mouse"
            | "panel"
            | "theme"
            | "approval"
    )
}

pub(super) fn parse_effort(raw: &str) -> Option<ReasoningEffort> {
    ReasoningEffort::parse(raw)
}
