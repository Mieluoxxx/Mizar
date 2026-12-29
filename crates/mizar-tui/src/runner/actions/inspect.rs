use mizar_client_core::{ui_format, ui_text};
use std::collections::HashSet;

use mizar_client::session_view::resolve_model_switch;
use mizar_instructions::AgentInstructions;
use mizar_llm::LlmContextExt;
use mizar_mcp::{McpConnectionState, McpManager};
use mizar_skills::{SkillLookupOptions, SkillRegistry, SkillSummary};
use mizar_tools::{ToolExposure, ToolRuntime};
use mizar_trajectory::TrajectoryRuntime;
use mizar_tui_ui::app::{AppAction, NoticeLevel};
use mizar_tui_ui::overlay::SkillPickerItem;
use tokio_util::sync::CancellationToken;

use super::reload::ModelRefresh;
use super::{ActionCtx, populate_tools_and_mcps};
use crate::runner::build_session_info_report;

impl ActionCtx<'_> {
    async fn list_workspace_skills(&mut self) -> Option<Vec<SkillSummary>> {
        let Some(reg) = self.ctx.get::<SkillRegistry>("skills") else {
            self.app.push_notice(
                NoticeLevel::Warn,
                ui_text("skills 服务未启用", "Skills disabled"),
            );
            return None;
        };
        Some(
            reg.list(SkillLookupOptions {
                cwd: Some(self.app.workspace.clone()),
                cancel: CancellationToken::new(),
            })
            .await,
        )
    }

    pub(super) fn show_stats(&mut self) {
        let Some(traj) = self.ctx.get::<TrajectoryRuntime>("trajectory") else {
            self.app.push_notice(
                NoticeLevel::Warn,
                ui_text("trajectory 服务未启用", "Trace disabled"),
            );
            return;
        };
        let Some(summary) = traj.summary(&self.app.session_id) else {
            self.app.push_notice(
                NoticeLevel::Info,
                ui_text("当前会话暂无轨迹统计", "No trace statistics yet"),
            );
            return;
        };
        let s = &summary.stats;
        let interrupted = if s.interrupted_steps > 0 {
            format!(" | interrupted={}", s.interrupted_steps)
        } else {
            String::new()
        };
        self.app.push_notice(
            NoticeLevel::Info,
            ui_format!("会话统计：turns={} | steps={} | tools={} (err={}){} | tokens ↑{} ↓{} | avg TTFT={}ms | findings={}", "Session: turns={} / steps={} / tools={} (err={}){} / tokens in {} out {} / avg TTFT={}ms / findings={}",
                s.turns,
                s.steps,
                s.tool_calls,
                s.tool_errors,
                interrupted,
                s.input_tokens,
                s.output_tokens,
                s.ttft_ms.checked_div(s.ttft_steps).unwrap_or(0),
                summary.findings_count
            ),
        );
    }

    pub(super) fn show_session_info(&mut self) {
        let report =
            build_session_info_report(self.ctx, self.config, self.active_session, self.app);
        self.app.push_notice(NoticeLevel::Info, report);
    }

    pub(super) fn show_tools(&mut self) {
        let Some(rt) = self.ctx.get::<ToolRuntime>("tools") else {
            self.app.push_notice(
                NoticeLevel::Warn,
                ui_text("tools 服务未就绪", "Tools not ready"),
            );
            return;
        };
        let declared_infos = rt.declared_infos(Some(&self.app.session_id));
        let declared: HashSet<&str> = declared_infos.iter().map(|t| t.name.as_str()).collect();
        let (catalog, ids) = rt.matching_catalog(|_| true);
        let all = catalog.tools();
        let mut lines = vec![ui_format!(
            "工具列表（当前会话已声明 {} / 共 {} 个可用）：",
            "Tools ({} declared / {} available):",
            declared.len(),
            ids.len()
        )];
        for id in ids {
            let info = &all[id];
            let active_mark = if declared.contains(info.name.as_str()) {
                "●"
            } else {
                "○"
            };
            let exp = match info.exposure {
                ToolExposure::Direct => "direct",
                ToolExposure::ModelOnly => "model-only",
                ToolExposure::Codemode => "codemode",
                ToolExposure::Deferred => "deferred",
                ToolExposure::Hidden => "hidden",
            };
            lines.push(format!("  {active_mark} {} [{exp}]", info.name));
        }
        self.app.push_notice(NoticeLevel::Info, lines.join("\n"));
    }

    pub(super) fn show_mcp(&mut self) {
        let Some(mgr) = self.ctx.get::<McpManager>("mcp") else {
            self.app
                .push_notice(NoticeLevel::Warn, ui_text("MCP 服务未启用", "MCP disabled"));
            return;
        };
        let statuses = mgr.statuses();
        if statuses.is_empty() {
            self.app.push_notice(
                NoticeLevel::Info,
                ui_text("未配置任何 MCP Server（可在 ~/.mizar/mcp.json 或 <workspace>/.mizar/mcp.json 配置）", "No MCP servers. Configure ~/.mizar/mcp.json or <workspace>/.mizar/mcp.json."),
            );
            return;
        }
        let mut lines = vec![ui_format!(
            "MCP Server 状态（共 {} 个）：",
            "MCP servers ({}):",
            statuses.len()
        )];
        for s in statuses {
            let st_str = match s.state {
                McpConnectionState::Connecting => ui_text("连接中…", "Connecting...").to_string(),
                McpConnectionState::Connected {
                    tools_count,
                    has_resources,
                } => ui_format!(
                    "已连接（{tools_count} 工具{}）",
                    "Connected ({tools_count} tools{})",
                    if has_resources {
                        ui_text(" + 资源", " + resources")
                    } else {
                        ""
                    }
                ),
                McpConnectionState::Disabled => ui_text("已禁用", "Disabled").to_string(),
                McpConnectionState::Failed(err) => ui_format!("失败：{err}", "Failed: {err}"),
            };
            lines.push(format!("  - {} [{:?}]: {st_str}", s.name, s.exposure));
        }
        self.app.push_notice(NoticeLevel::Info, lines.join("\n"));
    }

    fn show_empty_skills(&mut self, message: &str) {
        let hint = if self.config.isolated {
            ui_text(
                "可在项目的 .mizar/skills 或 .agents/skills 下添加 <name>/SKILL.md。",
                "Add <name>/SKILL.md under .mizar/skills or .agents/skills in your project.",
            )
        } else {
            ui_text(
                "可在项目或用户目录的 .mizar/skills 或 .agents/skills 下添加 <name>/SKILL.md。",
                "Add <name>/SKILL.md under .mizar/skills or .agents/skills in your project or home directory.",
            )
        };
        self.app
            .push_notice(NoticeLevel::Info, format!("{message} {hint}"));
    }

    pub(super) async fn show_skills(&mut self) {
        let Some(list) = self.list_workspace_skills().await else {
            return;
        };
        self.app.user_skill_names = list
            .iter()
            .filter(|s| s.is_user_invocable())
            .map(|s| s.name.clone())
            .collect();
        if list.is_empty() {
            self.show_empty_skills(ui_text("未发现任何技能。", "No skills."));
            return;
        }
        let mut lines = vec![ui_format!(
            "已发现技能（共 {} 个）：",
            "Skills ({}):",
            list.len()
        )];
        for s in list {
            let scope_tag = match (s.is_model_invocable(), s.is_user_invocable()) {
                (true, true) => "model+user",
                (true, false) => "model-only",
                (false, true) => "user-only",
                (false, false) => "hidden",
            };
            let loc = s
                .path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| s.provider.clone());
            lines.push(format!(
                "  - /{} [{} | {}]: {} ({})",
                s.name,
                s.source.as_str(),
                scope_tag,
                s.description,
                loc
            ));
        }
        lines.push(
            ui_text(
                "提示：直接输入 /<技能名> 可显式加载技能全文",
                "Type /<skill> to load the full skill",
            )
            .to_string(),
        );
        self.app.push_notice(NoticeLevel::Info, lines.join("\n"));
    }

    pub(super) fn show_instructions(&mut self) {
        let Some(inst) = self.ctx.get::<AgentInstructions>("agentInstructions") else {
            self.app.push_notice(
                NoticeLevel::Warn,
                ui_text("agentInstructions 服务未启用", "Instructions disabled"),
            );
            return;
        };
        let report = inst.report();
        if !report.enabled {
            self.app.push_notice(
                NoticeLevel::Info,
                ui_text(
                    "工作区指令加载已禁用（--no-instructions 或 settings.json）",
                    "Workspace instructions disabled (--no-instructions or settings.json)",
                ),
            );
        } else if report.scopes.is_empty() {
            self.app.push_notice(
                NoticeLevel::Info,
                ui_text("未发现 AGENTS.md / CLAUDE.md 指令文件（可在 ~/.mizar/、~/.agents/ 或工作区/Git 祖先目录添加）", "No AGENTS.md or CLAUDE.md in ~/.mizar/, ~/.agents/ or workspace ancestry."),
            );
        } else {
            let mut lines = vec![ui_format!(
                "已探测指令文件（共 {} 个）：",
                "Instruction files ({}):",
                report.scopes.len()
            )];
            for s in report.scopes {
                let status = if s.omitted {
                    ui_text("已省略(超出预算)", "omitted (over budget)")
                } else if s.truncated {
                    ui_text("已截断", "truncated")
                } else {
                    ui_text("已注入", "loaded")
                };
                lines.push(ui_format!(
                    "  - {} [{} | {} | {} 字节]",
                    "  - {} [{} / {} / {} bytes]",
                    s.display_path,
                    s.scope_kind.as_str(),
                    status,
                    s.bytes
                ));
            }
            for w in report.warnings {
                lines.push(format!("  ! {w}"));
            }
            self.app.push_notice(NoticeLevel::Info, lines.join("\n"));
        }
    }

    pub(super) async fn export_trajectory(&mut self, custom_path: Option<std::path::PathBuf>) {
        let Some(traj) = self.ctx.get::<TrajectoryRuntime>("trajectory") else {
            self.app.push_notice(
                NoticeLevel::Warn,
                ui_text("trajectory 服务未启用", "Trace disabled"),
            );
            return;
        };
        let Some(jsonl) = traj.export_jsonl(&self.app.session_id) else {
            self.app.push_notice(
                NoticeLevel::Info,
                ui_text("当前会话暂无轨迹事件可导出", "No trace events to export"),
            );
            return;
        };
        let target = custom_path.unwrap_or_else(|| {
            self.app
                .workspace
                .join(format!("{}.trajectory.jsonl", self.app.session_id))
        });
        match tokio::fs::write(&target, jsonl).await {
            Ok(()) => self.app.push_notice(
                NoticeLevel::Info,
                ui_format!(
                    "轨迹已导出至：{}",
                    "Trace exported to: {}",
                    target.display()
                ),
            ),
            Err(err) => self.app.push_notice(
                NoticeLevel::Error,
                ui_format!("导出失败：{err}", "Export failed: {err}"),
            ),
        }
    }

    pub(super) fn show_or_switch_model(&mut self, target: Option<String>) {
        match self.refresh_model_routes() {
            Ok(ModelRefresh::Deferred) => {
                *self.pending_model_action = Some(AppAction::ShowOrSwitchModel(target));
                self.app.set_flash(ui_text(
                    "模型配置已变化，任务结束后刷新并继续",
                    "Models changed. Waiting for the active task to finish.",
                ));
                return;
            }
            Ok(ModelRefresh::Applied) => {}
            result => {
                if let Err(message) = result {
                    self.app.set_flash(format!("⚠ {message}"));
                    if !self.app.is_running_activity() {
                        self.app.push_notice(NoticeLevel::Warn, message);
                    }
                }
                if let Ok(llm) = self.ctx.llm() {
                    self.app.providers = llm.provider_infos();
                    self.app.revisions.bump_welcome();
                }
            }
        }
        match target {
            None if self.app.providers.iter().any(|p| !p.models.is_empty()) => {
                let _ = self.app.open_model_selector();
            }
            None => {
                let mut lines = vec![ui_format!(
                    "当前模型：{}",
                    "Current model: {}",
                    self.app.active_model_label()
                )];
                if !self.app.providers.is_empty() {
                    lines.push(ui_text("已注册提供方：", "Providers:").to_string());
                    for p in &self.app.providers {
                        let models = if p.models.is_empty() {
                            ui_text("（动态/默认模型）", "(dynamic/default model)").to_string()
                        } else {
                            p.models
                                .iter()
                                .map(|m| m.id.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        };
                        lines.push(format!("  - {} [{}]: {}", p.id, p.protocol, models));
                    }
                }
                lines.push(
                    ui_text(
                        "用法：/model <模型ID> 或 /model <provider>/<模型ID>",
                        "Usage: /model <model> or /model <provider>/<model>",
                    )
                    .to_string(),
                );
                self.app.push_notice(NoticeLevel::Info, lines.join("\n"));
            }
            Some(spec) => {
                let (next_provider, next_model) =
                    resolve_model_switch(&self.app.providers, self.app.provider.as_deref(), &spec);
                if let Some(p) = next_provider {
                    self.app.provider = Some(p);
                }
                self.app.model = Some(next_model);
                self.app.revisions.bump_welcome();
                self.app.push_notice(
                    NoticeLevel::Info,
                    ui_format!(
                        "已切换后续请求模型为：{}",
                        "Model for new requests: {}",
                        self.app.active_model_label()
                    ),
                );
            }
        }
    }

    pub(super) async fn refresh_side_panel_tools(&mut self) {
        if self.app.features.side_panel && self.app.side_panel.open {
            populate_tools_and_mcps(self.ctx, self.app);
        }
        if self.app.overlay.is_settings_open() || self.app.pending_settings_model_pick.is_some() {
            let items = crate::runner::build_settings_entries_async(
                self.ctx,
                self.app,
                &self.config.workspace,
            )
            .await;
            if let Some(pending) = self.app.pending_settings_model_pick.as_mut() {
                pending.refresh_settings(items);
            } else {
                self.app.overlay.refresh_settings(items);
            }
        }
    }

    pub(super) fn open_trajectory_scene(&mut self, mode: mizar_trajectory::TimelineMode) {
        if !self.app.features.trajectory_view {
            return;
        }
        let report = self
            .ctx
            .get::<TrajectoryRuntime>("trajectory")
            .and_then(|traj| traj.inspect(&self.app.session_id, mode));
        self.app.open_trajectory_with_report(report);
    }

    pub(super) async fn open_skill_picker(&mut self) {
        let Some(list) = self.list_workspace_skills().await else {
            return;
        };
        let mut items: Vec<SkillPickerItem> = list
            .into_iter()
            .filter(|s| s.is_user_invocable())
            .map(|s| SkillPickerItem {
                name: s.name,
                description: s.description,
                source: s.source.as_str().to_string(),
            })
            .collect();
        items.sort_by(|a, b| a.name.cmp(&b.name));
        if items.is_empty() {
            self.show_empty_skills(ui_text(
                "未发现可交互调用的技能。",
                "No interactive skills.",
            ));
        } else {
            self.app.overlay.open_skill_picker(items);
        }
    }
}
