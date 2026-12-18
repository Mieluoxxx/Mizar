use std::sync::LazyLock;

use mizar_client_core::ui_text;
use ratatui::Frame;
use ratatui::layout::{Margin, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear};
use termina::event::{KeyCode, KeyEvent, Modifiers};

use super::render::centered_rect;
use super::{OverlayAction, OverlayGeometry, builtin_slash_entries};
use crate::editor::display_width;
use crate::markdown::wrap_styled_spans_rich;
use crate::theme::Theme;

enum Row {
    Section(&'static str),
    Action(&'static str, &'static str),
    Adaptive(&'static str, &'static str, &'static str),
}

struct Tab {
    title: &'static str,
    short: &'static str,
    rows: Vec<Row>,
}

static GUIDE: LazyLock<[Tab; 5]> = LazyLock::new(|| {
    use Row::{Action, Adaptive, Section};
    [
        Tab {
            title: ui_text("常用", "Basics"),
            short: ui_text("常用", "Main"),
            rows: vec![
                Section(ui_text("消息", "Messages")),
                Adaptive(
                    "Enter",
                    ui_text("发送消息，运行中排队", "Send or queue if busy"),
                    ui_text("发送，运行中排队", "Send or queue"),
                ),
                Adaptive(
                    "Ctrl+Enter",
                    ui_text("步间插话（不中断当前步骤）", "Steer after current step"),
                    ui_text("步间插话", "Steer step"),
                ),
                Adaptive(
                    "Shift+Enter / Ctrl+J",
                    ui_text("换行", "New line"),
                    ui_text("换行", "Break"),
                ),
                Action("Esc", ui_text("取消当前操作", "Cancel")),
                Section(ui_text("队列", "Queue")),
                Action("↑", ui_text("空草稿时打开队列", "Open with empty draft")),
                Action("Alt+↑", ui_text("撤回队尾消息", "Recall last message")),
                Action("Enter", ui_text("撤回并编辑选中消息", "Edit selection")),
                Action(
                    "Ctrl+Enter",
                    ui_text("以步间插话注入选中项", "Steer with selection"),
                ),
                Action("Del", ui_text("丢弃选中消息", "Discard selection")),
                Section(ui_text("控制", "Controls")),
                Adaptive(
                    "Ctrl+C",
                    ui_text("复制选区或中断，双按退出", "Copy or cancel, twice to quit"),
                    ui_text("复制选区或中断", "Copy or cancel"),
                ),
                Adaptive(
                    "Ctrl+D",
                    ui_text("空闲且草稿为空时退出", "Quit if idle with no draft"),
                    ui_text("空闲无草稿时退出", "Quit (idle, empty)"),
                ),
            ],
        },
        Tab {
            title: ui_text("编辑", "Edit"),
            short: ui_text("编辑", "Edit"),
            rows: vec![
                Section(ui_text("文本编辑", "Text")),
                Action("Alt+← / →", ui_text("按词移动光标", "Move by word")),
                Action("Home / End", ui_text("移到行首或行尾", "Start or end")),
                Action("Ctrl+W", ui_text("删除前一个词", "Delete prev. word")),
                Action("Ctrl+K", ui_text("删除至行尾", "Delete to line end")),
                Action("Ctrl+Z", ui_text("撤销", "Undo")),
                Action("Ctrl+Y", ui_text("粘回已删除的文本", "Yank deleted text")),
                Section(ui_text("输入", "Input")),
                Action("Ctrl+R", ui_text("搜索输入历史", "Search history")),
                Adaptive(
                    "Ctrl+V",
                    ui_text("粘贴图片、路径或文本", "Paste images, paths or text"),
                    ui_text("粘贴图片或文本", "Paste"),
                ),
                Action("Ctrl+E", ui_text("展开粘贴块", "Expand pastes")),
                Action("Ctrl+G", ui_text("使用外部编辑器", "External editor")),
                Action("@", ui_text("提及文件", "Mention a file")),
                Action("Tab", ui_text("填入选中的补全项", "Accept completion")),
            ],
        },
        Tab {
            title: ui_text("视图", "View"),
            short: ui_text("视图", "View"),
            rows: vec![
                Section(ui_text("工作台", "Workspace")),
                Action("Ctrl+L", ui_text("选择模型", "Choose model")),
                Action("Shift+Tab", ui_text("切换思考等级", "Cycle effort")),
                Action("Ctrl+B", ui_text("切换侧栏", "Toggle sidebar")),
                Action("Ctrl+O", ui_text("展开或折叠思考过程", "Toggle reasoning")),
                Action("Ctrl+T", ui_text("查看轨迹", "View trace")),
                Section(ui_text("对话", "Conversation")),
                Action("PgUp / PgDn", ui_text("对话翻页", "Page up/down")),
                Action("Ctrl+Home", ui_text("跳到开头", "Jump to start")),
                Action("Ctrl+End", ui_text("跳到末尾", "Jump to end")),
                Section(ui_text("Mermaid 图表", "Mermaid diagrams")),
                Action("F3", ui_text("切换源码与预览", "Toggle preview")),
                Action("F4", ui_text("复制图表源码", "Copy diagram source")),
            ],
        },
        Tab {
            title: ui_text("命令", "Commands"),
            short: ui_text("命令", "Cmd"),
            rows: commands(),
        },
        Tab {
            title: ui_text("鼠标", "Mouse"),
            short: ui_text("鼠标", "Mouse"),
            rows: vec![
                Section(ui_text("选区", "Selection")),
                Action(
                    ui_text("拖选后松开", "Drag and release"),
                    ui_text("复制选区", "Copy"),
                ),
                Action(
                    ui_text("双击", "Double-click"),
                    ui_text("选中一个词", "Select word"),
                ),
                Action(
                    ui_text("三击", "Triple-click"),
                    ui_text("选中一行", "Select line"),
                ),
                Action(
                    ui_text("Shift+单击", "Shift+click"),
                    ui_text("扩展选区", "Extend range"),
                ),
                Action(
                    ui_text("拖至窗口边缘", "Drag to edge"),
                    ui_text("跨屏拖选", "Auto-scroll"),
                ),
                Section(ui_text("导航", "Navigation")),
                Action(ui_text("滚轮", "Wheel"), ui_text("滚动内容", "Scroll")),
                Action(
                    ui_text("Ctrl+单击", "Ctrl+click"),
                    ui_text("打开链接", "Open link"),
                ),
                Action("F2", ui_text("切换鼠标捕获", "Toggle mouse capture")),
            ],
        },
    ]
});

fn commands() -> Vec<Row> {
    use Row::{Action, Adaptive, Section};
    let mut rows = vec![
        Section(ui_text("会话", "Sessions")),
        Action("/clear · /new", ui_text("新建会话", "New session")),
        Action("/resume", ui_text("恢复会话", "Resume session")),
        Action("/rename", ui_text("重命名会话", "Rename session")),
        Action("/tree", ui_text("查看会话分支", "Browse branches")),
        Action("/compact", ui_text("压缩上下文", "Compact context")),
        Action("/session", ui_text("查看会话详情", "Session details")),
        Action("/stats", ui_text("查看会话统计", "Session stats")),
        Action("/export", ui_text("导出会话轨迹", "Export trace")),
        Section(ui_text("工具与任务", "Tools and tasks")),
        Action("/jobs", ui_text("查看后台任务和日志", "View jobs and logs")),
        Action(
            "/agents",
            ui_text(
                "只读子代理 · N 新建 / M 追问 / K 停止",
                "Read-only agents · N New / M Message / K Stop",
            ),
        ),
        Action(
            "/schedule",
            ui_text(
                "定时提醒 · 5m 内容 / every 1h 内容",
                "Reminders · 5m prompt / every 1h prompt",
            ),
        ),
        Action("/tools", ui_text("查看可用工具", "List tools")),
        Action("/mcp", ui_text("查看 MCP 连接", "MCP connections")),
        Action("/skills", ui_text("选择技能", "Choose skill")),
        Adaptive(
            "/instructions",
            ui_text("查看已加载的指令", "Loaded instructions"),
            ui_text("已加载指令", "Directives"),
        ),
        Action("!cmd", ui_text("运行并加入上下文", "Run and add output")),
        Action("!!cmd", ui_text("仅在本地运行", "Run locally only")),
        Section(ui_text("模型与设置", "Model and settings")),
        Action("/model", ui_text("选择模型", "Choose model")),
        Action("/effort", ui_text("调整思考等级", "Set effort")),
        Adaptive(
            "/approval",
            ui_text("切换工具审批模式", "Set tool approval"),
            ui_text("切换工具审批", "Tool approval"),
        ),
        Action("/theme", ui_text("切换主题", "Change theme")),
        Action("/settings", ui_text("打开设置", "Settings")),
        Action(
            "/reload",
            ui_text("刷新配置与资源", "Reload config and resources"),
        ),
        Section(ui_text("工作台", "Workspace")),
        Action("/panel", ui_text("切换侧栏", "Toggle sidebar")),
        Adaptive(
            "/thinking",
            ui_text("展开或折叠思考过程", "Toggle reasoning"),
            ui_text("切换思考显示", "Show reasoning"),
        ),
        Action("/trace", ui_text("查看轨迹", "View trace")),
        Adaptive(
            "/mouse",
            ui_text("切换鼠标捕获", "Toggle mouse capture"),
            ui_text("切换鼠标捕获", "Mouse capture"),
        ),
        Action("/help", ui_text("打开快捷键速查", "Show shortcuts")),
        Action("/exit", ui_text("退出工作台", "Quit Mizar")),
    ];
    let entries = builtin_slash_entries(&[]);
    rows.retain(|row| match row {
        Action(key, _) | Adaptive(key, _, _) if key.starts_with('/') => {
            let name = key[1..].split(' ').next().unwrap_or_default();
            entries.iter().any(|entry| entry.command == name)
        }
        _ => true,
    });
    rows
}

#[derive(Default)]
pub(super) struct HelpView {
    tab: usize,
    page: usize,
    starts: Vec<usize>,
    layout_key: Option<(u16, [Color; 3])>,
    lines: Vec<Line<'static>>,
}

impl HelpView {
    fn max_scroll(&self) -> usize {
        self.lines.len().saturating_sub(self.page)
    }

    pub(super) fn scroll_by(&self, scroll: &mut usize, delta: isize) {
        *scroll = scroll.saturating_add_signed(delta).min(self.max_scroll());
    }

    pub(super) fn select_tab(&mut self, tab: usize, scroll: &mut usize) {
        if tab < GUIDE.len() && tab != self.tab {
            self.tab = tab;
            self.layout_key = None;
            self.starts.clear();
            self.lines.clear();
            *scroll = 0;
        }
    }

    pub(super) fn handle_key(&mut self, key: KeyEvent, scroll: &mut usize) -> OverlayAction {
        let count = GUIDE.len();
        match key.code {
            KeyCode::Escape | KeyCode::Char('q' | '?') => return OverlayAction::Close,
            KeyCode::Left | KeyCode::BackTab => {
                self.select_tab((self.tab + count - 1) % count, scroll)
            }
            KeyCode::Tab if key.modifiers.contains(Modifiers::SHIFT) => {
                self.select_tab((self.tab + count - 1) % count, scroll);
            }
            KeyCode::Right | KeyCode::Tab => self.select_tab((self.tab + 1) % count, scroll),
            KeyCode::Up | KeyCode::Char('k') => self.scroll_by(scroll, -1),
            KeyCode::Down | KeyCode::Char('j') => self.scroll_by(scroll, 1),
            KeyCode::PageUp => self.scroll_by(scroll, -(self.page as isize)),
            KeyCode::PageDown => self.scroll_by(scroll, self.page as isize),
            KeyCode::Home => *scroll = 0,
            KeyCode::End => *scroll = self.max_scroll(),
            _ => {}
        }
        OverlayAction::None
    }

    pub(super) fn render(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        scroll: &mut usize,
        theme: &Theme,
        geometry: &mut OverlayGeometry,
    ) {
        let rect = centered_rect(area, area.width.min(64), area.height.min(24));
        if rect.x > area.x {
            let buffer = frame.buffer_mut();
            for y in rect.top()..rect.bottom() {
                let cell = &mut buffer[(rect.x - 1, y)];
                if display_width(cell.symbol()) > 1 {
                    cell.set_char(' ');
                }
            }
        }
        frame.render_widget(Clear, rect);
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(theme.border))
            .style(Style::default().bg(theme.panel_bg));
        let inner = block.inner(rect);
        frame.render_widget(block, rect);
        geometry.last_box = Some(rect);
        let mut body = inner.inner(Margin {
            horizontal: match inner.width {
                56.. => 3,
                40.. => 2,
                28.. => 1,
                _ => 0,
            },
            vertical: u16::from(inner.height >= 22),
        });
        if body.width < 2 || body.height == 0 {
            return;
        }
        let gap = u16::from(body.height >= 12);
        self.render_tabs(frame, body, theme, geometry);
        body.y += 1 + gap;
        body.height -= 1 + gap;
        let footer =
            (body.height >= 2).then(|| Rect::new(body.x, body.bottom() - 1, body.width, 1));
        if footer.is_some() {
            body.height -= 1 + gap;
        }
        let at_end = *scroll > 0 && *scroll == self.max_scroll();
        let key = (body.width, [theme.accent, theme.text, theme.text_muted]);
        if self.layout_key != Some(key) {
            let anchor = self
                .starts
                .partition_point(|&start| start <= *scroll)
                .saturating_sub(1);
            let offset = scroll.saturating_sub(self.starts.get(anchor).copied().unwrap_or(0));
            self.layout(usize::from(body.width), theme);
            self.layout_key = Some(key);
            let end = self
                .starts
                .get(anchor + 1)
                .copied()
                .unwrap_or(self.lines.len());
            *scroll = (self.starts[anchor] + offset).min(end - 1);
        }
        self.page = usize::from(body.height);
        *scroll = if at_end {
            self.max_scroll()
        } else {
            (*scroll).min(self.max_scroll())
        };
        for (row, line) in body.rows().zip(&self.lines[*scroll..]) {
            frame.render_widget(line, row);
        }
        if let Some(footer) = footer {
            render_footer(frame, footer, theme, self.max_scroll() > 0);
        }
    }

    fn render_tabs(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        theme: &Theme,
        geometry: &mut OverlayGeometry,
    ) {
        let width = usize::from(area.width);
        let titles = GUIDE.each_ref().map(|tab| tab.title);
        let total = |labels: &[&str]| labels.iter().map(|s| display_width(s)).sum::<usize>();
        let labels = if total(&titles) + titles.len() - 1 <= width {
            titles
        } else {
            GUIDE.each_ref().map(|tab| tab.short)
        };
        let gap = (width.saturating_sub(total(&labels)) / (labels.len() - 1)).min(6);
        let mut x = area.x;
        for (index, label) in labels.iter().enumerate() {
            let current = index == self.tab;
            if gap == 0 && !current {
                continue;
            }
            let style = if current {
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
            } else {
                Style::default().fg(theme.text_muted)
            };
            let len = display_width(label).min(width) as u16;
            let hit = Rect::new(x, area.y, len, 1);
            frame.render_widget(Line::styled(*label, style), hit);
            geometry.item_rects.push((index, hit));
            x = hit.right().saturating_add(gap as u16);
        }
    }

    fn layout(&mut self, width: usize, theme: &Theme) {
        let heading = Style::default()
            .fg(theme.text_muted)
            .add_modifier(Modifier::BOLD);
        let text = Style::default().fg(theme.text);
        let accent = Style::default().fg(theme.accent);
        self.lines.clear();
        self.starts.clear();
        for row in &GUIDE[self.tab].rows {
            self.starts.push(self.lines.len());
            let (key, label) = match *row {
                Row::Section(title) => {
                    if !self.lines.is_empty() {
                        self.lines.push(Line::default());
                    }
                    self.push_text(title, heading, width, false);
                    continue;
                }
                Row::Adaptive(key, label, brief)
                    if display_width(label) + display_width(key) + 2 > width =>
                {
                    (key, brief)
                }
                Row::Action(key, label) | Row::Adaptive(key, label, _) => (key, label),
            };
            let used = display_width(label) + display_width(key);
            if used < width {
                self.lines.push(Line::from(vec![
                    Span::styled(label, text),
                    Span::raw(" ".repeat(width - used)),
                    Span::styled(key, accent),
                ]));
            } else {
                self.push_text(label, text, width, false);
                self.push_text(key, accent, width, true);
            }
        }
    }

    fn push_text(&mut self, value: &'static str, style: Style, width: usize, right: bool) {
        let align = |line: Line<'static>| if right { line.right_aligned() } else { line };
        if display_width(value) <= width {
            self.lines.push(align(Line::styled(value, style)));
        } else {
            self.lines.extend(
                wrap_styled_spans_rich(vec![Span::styled(value, style)], None, None, width)
                    .into_iter()
                    .map(|row| align(row.line)),
            );
        }
    }
}

fn render_footer(frame: &mut Frame<'_>, area: Rect, theme: &Theme, scrollable: bool) {
    let style = Style::default().fg(theme.text_muted);
    let wide = area.width >= 34;
    let tabs = if wide {
        ui_text("← → 切换分类", "← → Tabs")
    } else {
        "← →"
    };
    let close = if wide {
        ui_text("Esc 关闭", "Esc Close")
    } else {
        "Esc"
    };
    if area.width >= 8 {
        frame.render_widget(Line::styled(tabs, style), area);
    }
    if scrollable && area.width >= 14 {
        let scroll = if wide {
            ui_text("↑ ↓ 滚动", "↑ ↓ Scroll")
        } else {
            "↑ ↓"
        };
        frame.render_widget(Line::styled(scroll, style).centered(), area);
    }
    frame.render_widget(Line::styled(close, style).right_aligned(), area);
}
