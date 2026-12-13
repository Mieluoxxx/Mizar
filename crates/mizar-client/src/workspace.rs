//! 工作区与运行期观测信息汇总（工具、MCP、指令文件、Git 变更、用户技能与轨迹异常）。

use mizar_client_core::{ui_format, ui_text};
use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

use cordis::Context;
use mizar_client_core::{
    FileTouchRow, InstructionSummaryRow, McpSummaryRow, SidePanelData, ToolSummaryRow,
};
use mizar_instructions::AgentInstructions;
use mizar_mcp::{McpConnectionState, McpManager};
use mizar_skills::{SkillLookupOptions, SkillRegistry};
use mizar_tools::{ToolExposure, ToolRuntime};
use mizar_trajectory::TrajectoryRuntime;
use tokio_util::sync::CancellationToken;

/// 工作区与后端服务观测数据的纯数据快照，供各端（TUI / Merak）渲染侧栏或仪表盘。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkspacePanelSnapshot {
    pub instructions: Vec<InstructionSummaryRow>,
    pub git_changes: Vec<FileTouchRow>,
    pub git_diff_stat: String,
    pub git_branch: Option<String>,
    pub tools: Vec<ToolSummaryRow>,
    pub mcps: Vec<McpSummaryRow>,
    pub findings: Vec<String>,
}

impl WorkspacePanelSnapshot {
    /// 一次性采集工作区及全部后端观测维度。
    pub async fn collect(ctx: &Context, workspace: &Path, session_id: Option<&str>) -> Self {
        collect_workspace_panel_snapshot(ctx, workspace, session_id).await
    }

    /// 将工作区观测数据合并进前端侧栏模型（保留前端自己维护的上下文用量与已触达文件列表）。
    pub fn apply_to_side_panel(&self, panel: &mut SidePanelData, runtime_anomalies: &[String]) {
        panel.instructions = self.instructions.clone();
        panel.git_changes = self.git_changes.clone();
        panel.git_diff_stat = self.git_diff_stat.clone();
        panel.git_branch = self.git_branch.clone();
        panel.tools = self.tools.clone();
        panel.mcps = self.mcps.clone();

        let mut seen: HashSet<&str> = runtime_anomalies.iter().map(String::as_str).collect();
        panel.findings = runtime_anomalies
            .iter()
            .chain(
                self.findings
                    .iter()
                    .filter(|line| seen.insert(line.as_str())),
            )
            .cloned()
            .collect();
    }
}

/// 收集完整工作区面板快照（同步聚合服务状态与异步采集 Git 摘要）。
pub async fn collect_workspace_panel_snapshot(
    ctx: &Context,
    workspace: &Path,
    session_id: Option<&str>,
) -> WorkspacePanelSnapshot {
    let instructions = collect_instructions_summary(ctx, session_id);
    let (git_branch, git_changes, git_diff_stat) = collect_git_summary(workspace).await;
    let tools = collect_tools_summary(ctx, session_id);
    let mcps = collect_mcps_summary(ctx);
    let findings = session_id
        .map(|sid| collect_trajectory_findings(ctx, sid))
        .unwrap_or_default();

    WorkspacePanelSnapshot {
        instructions,
        git_changes,
        git_diff_stat,
        git_branch,
        tools,
        mcps,
        findings,
    }
}

/// 汇总全局已注册工具及其在当前会话下的可见性（exposure 与声明状态）。
pub fn collect_tools_summary(ctx: &Context, session_id: Option<&str>) -> Vec<ToolSummaryRow> {
    let Some(rt) = ctx.get::<ToolRuntime>("tools") else {
        return Vec::new();
    };
    let declared_infos = rt.declared_infos(session_id);
    let declared: HashSet<&str> = declared_infos.iter().map(|t| t.name.as_str()).collect();
    let (catalog, ids) = rt.matching_catalog(|_| true);
    let all = catalog.tools();
    ids.into_iter()
        .map(|id| {
            let info = &all[id];
            let exposure = match info.exposure {
                ToolExposure::Direct => "direct",
                ToolExposure::ModelOnly => "model-only",
                ToolExposure::Codemode => "codemode",
                ToolExposure::Deferred => "deferred",
                ToolExposure::Hidden => "hidden",
            }
            .to_string();
            let is_decl = declared.contains(info.name.as_str());
            ToolSummaryRow {
                name: info.name.clone(),
                exposure,
                declared: is_decl,
            }
        })
        .collect()
}

/// 汇总所有已配置的 MCP Server 连接状态与可用能力。
pub fn collect_mcps_summary(ctx: &Context) -> Vec<McpSummaryRow> {
    let Some(mgr) = ctx.get::<McpManager>("mcp") else {
        return Vec::new();
    };
    mgr.statuses()
        .into_iter()
        .map(|s| {
            let (status, ok) = match s.state {
                McpConnectionState::Connecting => {
                    (ui_text("连接中…", "Connecting...").to_string(), false)
                }
                McpConnectionState::Connected {
                    tools_count,
                    has_resources,
                } => (
                    ui_format!(
                        "已连接 ({tools_count} 工具{})",
                        "Connected ({tools_count} tools{})",
                        if has_resources {
                            ui_text(" + 资源", " + resources")
                        } else {
                            ""
                        }
                    ),
                    true,
                ),
                McpConnectionState::Disabled => (ui_text("已禁用", "Disabled").to_string(), false),
                McpConnectionState::Failed(err) => {
                    (ui_format!("失败: {err}", "Failed: {err}"), false)
                }
            };
            McpSummaryRow {
                name: s.name,
                status,
                ok,
            }
        })
        .collect()
}

/// 探测并返回当前工作区/会话加载的 `AGENTS.md` / `CLAUDE.md` 指令作用域摘要。
pub fn collect_instructions_summary(
    ctx: &Context,
    _session_id: Option<&str>,
) -> Vec<InstructionSummaryRow> {
    let Some(inst) = ctx.get::<AgentInstructions>("agentInstructions") else {
        return Vec::new();
    };
    let report = inst.report();
    report
        .scopes
        .into_iter()
        .map(|s| InstructionSummaryRow {
            path: s.display_path,
            scope: s.scope_kind.as_str().to_string(),
            bytes: s.bytes,
            truncated: s.truncated,
            omitted: s.omitted,
        })
        .collect()
}

fn parse_git_branch_header(line: &str) -> Option<String> {
    let rest = line.strip_prefix("## ")?.trim();
    if rest.is_empty() {
        return None;
    }
    if rest == "HEAD (no branch)" {
        return Some("HEAD".to_string());
    }
    if let Some(branch) = rest
        .strip_prefix("No commits yet on ")
        .or_else(|| rest.strip_prefix("Initial commit on "))
    {
        let name = branch.trim();
        return (!name.is_empty()).then(|| name.to_string());
    }
    let head_part = rest.split("...").next().unwrap_or(rest).trim();
    let branch = head_part.split_whitespace().next().unwrap_or(head_part);
    (!branch.is_empty()).then(|| branch.to_string())
}

async fn git_output(workspace: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let mut cmd = tokio::process::Command::new("git");
    cmd.args(args)
        .current_dir(workspace)
        .stdin(std::process::Stdio::null())
        .env("GIT_TERMINAL_PROMPT", "0")
        .kill_on_drop(true);
    mizar_tools_coding::bash::detach_controlling_tty(&mut cmd);
    let out = tokio::time::timeout(Duration::from_millis(300), cmd.output())
        .await
        .ok()?
        .ok()?;
    out.status.success().then_some(out.stdout)
}

fn split_git_status_header(stdout: &str) -> (Option<String>, std::str::Lines<'_>) {
    let mut lines = stdout.lines();
    let branch = if stdout.starts_with("## ") {
        lines.next().and_then(parse_git_branch_header)
    } else {
        None
    };
    (branch, lines)
}

/// 带超时采集工作区的分支名、`git status --porcelain`（最多 24 条）与 `git diff --shortstat`。
pub async fn collect_git_summary(workspace: &Path) -> (Option<String>, Vec<FileTouchRow>, String) {
    let (status, diff) = tokio::join!(
        git_output(workspace, &["status", "--porcelain", "-b"]),
        git_output(workspace, &["diff", "--shortstat"])
    );
    let (branch, changes) = status.map_or_else(
        || (None, Vec::new()),
        |bytes| {
            let stdout = String::from_utf8_lossy(&bytes);
            let (branch, lines) = split_git_status_header(&stdout);
            let changes = lines
                .filter(|l| !l.is_empty())
                .take(24)
                .filter_map(|line| {
                    if line.len() < 4 {
                        return None;
                    }
                    let path = line[3..].trim();
                    if path.is_empty() {
                        return None;
                    }
                    let code = line[..2].trim();
                    Some(FileTouchRow {
                        path: path.to_string(),
                        op: if code.is_empty() { "?" } else { code }.to_string(),
                    })
                })
                .collect();
            (branch, changes)
        },
    );

    let stat = diff
        .map(|bytes| String::from_utf8_lossy(&bytes).trim().to_string())
        .unwrap_or_default();
    (branch, changes, stat)
}

/// 轻量采集工作区的当前 Git 分支名与工作区脏状态（供底栏常驻展示）。
pub async fn collect_git_branch_status(workspace: &Path) -> (Option<String>, bool) {
    let Some(bytes) = git_output(workspace, &["status", "--porcelain", "-b"]).await else {
        return (None, false);
    };
    let stdout = String::from_utf8_lossy(&bytes);
    let (branch, mut lines) = split_git_status_header(&stdout);
    (branch, lines.any(|l| !l.trim().is_empty()))
}

/// 列举当前工作区下可由用户通过 `/<skill>` 直接调用的技能名称列表。
pub async fn collect_user_skill_names(ctx: &Context, workspace: &Path) -> Vec<String> {
    let Some(reg) = ctx.get::<SkillRegistry>("skills") else {
        return Vec::new();
    };
    reg.list(SkillLookupOptions {
        cwd: Some(workspace.to_path_buf()),
        cancel: CancellationToken::new(),
    })
    .await
    .into_iter()
    .filter(|s| s.is_user_invocable())
    .map(|s| s.name)
    .collect()
}

/// 采集指定会话的轨迹异常发现（去重格式化为 `[Severity] title: summary`）。
pub fn collect_trajectory_findings(ctx: &Context, session_id: &str) -> Vec<String> {
    let Some(traj) = ctx.get::<TrajectoryRuntime>("trajectory") else {
        return Vec::new();
    };
    let findings = traj.findings_only(session_id);
    let mut seen = HashSet::new();
    findings
        .iter()
        .filter(|f| seen.insert((f.severity as u8, f.title.as_str(), f.summary.as_str())))
        .map(|f| format!("[{:?}] {}: {}", f.severity, f.title, f.summary))
        .collect()
}
