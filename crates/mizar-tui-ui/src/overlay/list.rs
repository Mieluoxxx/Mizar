use mizar_client_core::ui_text;
use mizar_client_core::{ModelPickerItem, SessionPickerItem, SettingEntry, SkillPickerItem};
use mizar_llm_types::ReasoningEffort;
use termina::event::{KeyCode, KeyEvent, Modifiers};

#[derive(Debug, Clone)]
pub struct SlashEntry {
    pub command: String,
    pub description: String,
    pub takes_arg: bool,
}

static BUILTIN_SLASH_COMMANDS: std::sync::LazyLock<[(&str, &str, bool); 27]> =
    std::sync::LazyLock::new(|| {
        [
            (
                "help",
                ui_text("打开快捷键与命令帮助面板", "Show shortcuts and commands"),
                false,
            ),
            (
                "agents",
                ui_text(
                    "查看子代理或输入任务启动",
                    "View agents or enter a task to start",
                ),
                false,
            ),
            (
                "schedule",
                ui_text(
                    "定时提醒 · 5m 内容 / every 1h 内容",
                    "Reminders · 5m prompt / every 1h prompt",
                ),
                false,
            ),
            (
                "jobs",
                ui_text("查看后台任务和日志", "View background jobs and logs"),
                false,
            ),
            (
                "resume",
                ui_text(
                    "恢复历史会话（打开会话选择器或指定 ID）",
                    "Resume a session by ID or choose from history",
                ),
                true,
            ),
            (
                "rename",
                ui_text(
                    "重命名当前会话标题（留空由模型重新生成）",
                    "Rename session (leave blank to regenerate)",
                ),
                true,
            ),
            (
                "settings",
                ui_text(
                    "打开交互式配置面板（实时生效并自动保存）",
                    "Change settings and save automatically",
                ),
                false,
            ),
            (
                "reload",
                ui_text(
                    "重新加载配置、模型、MCP、技能、指令与提示词",
                    "Reload config, models, MCP, skills, instructions and prompts",
                ),
                false,
            ),
            (
                "model",
                ui_text(
                    "交互切换模型 / Provider (Ctrl+L)",
                    "Switch model or provider (Ctrl+L)",
                ),
                true,
            ),
            (
                "effort",
                ui_text(
                    "调整思考强度 (Shift+Tab 切换 / off..max)",
                    "Set reasoning effort (Shift+Tab cycles off..max)",
                ),
                true,
            ),
            (
                "compact",
                ui_text(
                    "手动压缩当前会话上下文（可附聚焦说明）",
                    "Compact context with optional focus",
                ),
                true,
            ),
            (
                "session",
                ui_text(
                    "查看当前会话 ID、存储、事件构成与压缩边界",
                    "Inspect session ID, storage and events",
                ),
                false,
            ),
            (
                "theme",
                ui_text("切换 Oklab / 自适应主题", "Change theme"),
                true,
            ),
            (
                "trace",
                ui_text(
                    "打开全屏三泳道轨迹分析 (Ctrl+T)",
                    "Open trace profiler (Ctrl+T)",
                ),
                false,
            ),
            (
                "panel",
                ui_text(
                    "展开/折叠右侧分栏面板 (Ctrl+B)",
                    "Toggle side panel (Ctrl+B)",
                ),
                false,
            ),
            (
                "approval",
                ui_text(
                    "切换危险工具交互审批模式 (auto / ask)",
                    "Set tool approval (auto / ask)",
                ),
                true,
            ),
            (
                "thinking",
                ui_text("显示/隐藏推理过程 (Ctrl+O)", "Toggle reasoning (Ctrl+O)"),
                false,
            ),
            (
                "tools",
                ui_text("查看已声明工具", "List declared tools"),
                false,
            ),
            (
                "mcp",
                ui_text("查看 MCP 服务连接状态", "Check MCP connections"),
                false,
            ),
            (
                "skills",
                ui_text("打开交互式技能选择器 / 列表", "Choose or list skills"),
                false,
            ),
            (
                "instructions",
                ui_text(
                    "查看已加载的 AGENTS.md / CLAUDE.md 指令",
                    "Show loaded AGENTS.md / CLAUDE.md instructions",
                ),
                false,
            ),
            (
                "tree",
                ui_text(
                    "查看会话时间线与分叉回溯树",
                    "Browse session history and forks",
                ),
                false,
            ),
            (
                "mouse",
                ui_text(
                    "切换鼠标追踪 / 放行原生划词 (F2)",
                    "Toggle mouse capture (F2)",
                ),
                false,
            ),
            (
                "stats",
                ui_text("查看会话统计摘要", "Show session statistics"),
                false,
            ),
            (
                "export",
                ui_text("导出会话轨迹 JSONL", "Export trace as JSONL"),
                true,
            ),
            (
                "clear",
                ui_text("开启全新会话 (/new)", "Start a new session (/new)"),
                false,
            ),
            ("exit", ui_text("退出终端界面", "Exit Mizar"), false),
        ]
    });

pub fn builtin_slash_entries(skill_names: &[String]) -> Vec<SlashEntry> {
    BUILTIN_SLASH_COMMANDS
        .iter()
        .filter(|(cmd, _, _)| *cmd != "mouse" || !crate::terminal::is_linux_console())
        .map(|&(cmd, desc, takes_arg)| SlashEntry {
            command: cmd.into(),
            description: desc.into(),
            takes_arg,
        })
        .chain(skill_names.iter().map(|sk| SlashEntry {
            command: sk.clone(),
            description: ui_text("用户技能", "User skill").into(),
            takes_arg: true,
        }))
        .collect()
}

pub struct SessionMatches {
    pub(super) indices: Vec<usize>,
    pub(super) cwd_width: usize,
}

impl SessionMatches {
    pub(super) fn new(items: &[SessionPickerItem], query: &str) -> Self {
        let indices = filter_session_picker_indices(items, query);
        let cwd_width = indices
            .iter()
            .map(|&i| crate::editor::display_width(&items[i].cwd_tail))
            .max()
            .unwrap_or(6)
            .clamp(6, 20);
        Self { indices, cwd_width }
    }
}

pub struct HistoryMatches {
    history: std::sync::Arc<[std::sync::Arc<str>]>,
    filtered: Option<Vec<usize>>,
}
impl HistoryMatches {
    pub(super) fn new(history: std::sync::Arc<[std::sync::Arc<str>]>) -> Self {
        Self {
            history,
            filtered: None,
        }
    }

    pub(super) fn len(&self) -> usize {
        self.filtered.as_ref().map_or(self.history.len(), Vec::len)
    }
    pub(super) fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub(super) fn get(&self, row: usize) -> Option<&str> {
        let i = match &self.filtered {
            Some(hits) => *hits.get(row)?,
            None => self.history.len().checked_sub(row + 1)?,
        };
        self.history.get(i).map(AsRef::as_ref)
    }
    pub(super) fn filter(&mut self, query: &str) {
        let q = query.trim().to_ascii_lowercase();
        self.filtered = Some(
            self.history
                .iter()
                .enumerate()
                .rev()
                .filter(|(_, h)| q.is_empty() || h.to_ascii_lowercase().contains(&q))
                .take(10)
                .map(|(i, _)| i)
                .collect(),
        );
    }
}

pub(super) enum ListNavOutcome {
    Close,
    Moved,
    Submit,
    QueryChanged,
    ClearedQuery,
    Unhandled,
}

pub(super) fn handle_searchable_list_key(
    key: KeyEvent,
    query: &mut String,
    selected: &mut usize,
    item_count: usize,
    esc_clears_query: bool,
) -> ListNavOutcome {
    match key.code {
        KeyCode::Escape if esc_clears_query && !query.is_empty() => {
            query.clear();
            *selected = 0;
            ListNavOutcome::ClearedQuery
        }
        KeyCode::Escape => ListNavOutcome::Close,
        KeyCode::Up => {
            *selected = selected.saturating_sub(1);
            ListNavOutcome::Moved
        }
        KeyCode::Down => {
            move_sel_down(selected, item_count);
            ListNavOutcome::Moved
        }
        KeyCode::Enter => ListNavOutcome::Submit,
        _ => {
            if edit_query_key(key, query, selected) {
                ListNavOutcome::QueryChanged
            } else {
                ListNavOutcome::Unhandled
            }
        }
    }
}

pub(super) fn move_sel_down(selected: &mut usize, len: usize) {
    if len > 0 {
        *selected = (*selected + 1).min(len - 1);
    }
}

pub(super) fn edit_query_key(key: KeyEvent, query: &mut String, selected: &mut usize) -> bool {
    match key.code {
        KeyCode::Backspace => {
            query.pop();
            *selected = 0;
            true
        }
        KeyCode::Char(c) if !key.modifiers.contains(Modifiers::CONTROL) => {
            query.push(c);
            *selected = 0;
            true
        }
        _ => false,
    }
}

pub(super) fn filter_models<'a>(
    items: &'a [ModelPickerItem],
    query: &str,
) -> Vec<&'a ModelPickerItem> {
    let q = query.to_ascii_lowercase();
    items
        .iter()
        .filter(|it| query.is_empty() || it.label.to_ascii_lowercase().contains(&q))
        .collect()
}

pub(super) fn filter_skills<'a>(
    items: &'a [SkillPickerItem],
    query: &str,
) -> Vec<&'a SkillPickerItem> {
    let q = query.to_ascii_lowercase();
    items
        .iter()
        .filter(|s| {
            query.is_empty()
                || s.name.to_ascii_lowercase().contains(&q)
                || s.description.to_ascii_lowercase().contains(&q)
        })
        .collect()
}

pub fn all_efforts() -> [ReasoningEffort; 6] {
    ReasoningEffort::ALL
}

pub(super) fn filter_slash(skill_names: &[String], query: &str) -> Vec<SlashEntry> {
    let q = query.trim().to_ascii_lowercase();
    builtin_slash_entries(skill_names)
        .into_iter()
        .filter(|e| q.is_empty() || e.command.to_ascii_lowercase().contains(&q))
        .take(10)
        .collect()
}

pub(super) const SETTINGS_TAB_HIT_BASE: usize = 1 << 20;

pub(super) fn collect_setting_tabs(items: &[SettingEntry]) -> Vec<&str> {
    let mut tabs = Vec::new();
    for item in items {
        if !tabs.contains(&item.category.as_str()) {
            tabs.push(item.category.as_str());
        }
    }
    tabs
}

pub(super) fn visible_setting_indices(
    items: &[SettingEntry],
    active_tab: usize,
    query: &str,
) -> Vec<usize> {
    let q = query.trim().to_ascii_lowercase();
    if !q.is_empty() {
        return filter_setting_indices(items, query);
    }
    let tabs = collect_setting_tabs(items);
    let Some(&tab_name) = tabs.get(active_tab.min(tabs.len().saturating_sub(1))) else {
        return Vec::new();
    };
    items
        .iter()
        .enumerate()
        .filter(|(_, item)| item.category == tab_name)
        .map(|(i, _)| i)
        .collect()
}

pub(super) fn filter_setting_indices(items: &[SettingEntry], query: &str) -> Vec<usize> {
    let q = query.trim().to_ascii_lowercase();
    items
        .iter()
        .enumerate()
        .filter(|(_, item)| {
            q.is_empty()
                || item.key.to_ascii_lowercase().contains(&q)
                || item.category.to_ascii_lowercase().contains(&q)
                || item.label.to_ascii_lowercase().contains(&q)
                || item.description.to_ascii_lowercase().contains(&q)
        })
        .map(|(i, _)| i)
        .collect()
}

pub fn filter_session_picker_indices(items: &[SessionPickerItem], query: &str) -> Vec<usize> {
    let q = query.trim().to_ascii_lowercase();
    items
        .iter()
        .enumerate()
        .filter(|(_, item)| {
            q.is_empty()
                || item.title.to_ascii_lowercase().contains(&q)
                || item.cwd_tail.to_ascii_lowercase().contains(&q)
                || item.session_id.to_ascii_lowercase().contains(&q)
                || item.updated_at.to_ascii_lowercase().contains(&q)
        })
        .map(|(i, _)| i)
        .collect()
}
