//! 前端无关设置条目构建、运行期配置热切换、原子落盘与内置模块启停控制器。

use std::path::Path;

use cordis::Context;
use mizar_agent_spine::{
    CompactionContextExt, SpinePluginsContextExt, normalize_session_title_thinking_level,
    patch_settings_file, persist_plugin_toggle,
};
use mizar_client_core::{ApprovalMode, NoticeLevel, SettingEntry, SettingItemKind};
use mizar_llm::ReasoningEffort;
use mizar_session_title::{SessionTitleContextExt, parse_model_ref};

/// 前端传递给设置列表构建器的纯视图状态快照（零终端/UI 结构依赖）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsViewSnapshot {
    pub show_thinking: bool,
    pub verbose_expanded: bool,
    pub show_diagnostics: bool,
    pub side_panel_open: bool,
    pub mouse_capture_enabled: bool,
    pub approval_mode: ApprovalMode,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub theme_preset_id: String,
    pub screen_mode_id: String,
}

impl Default for SettingsViewSnapshot {
    fn default() -> Self {
        Self {
            show_thinking: true,
            verbose_expanded: false,
            show_diagnostics: false,
            side_panel_open: false,
            mouse_capture_enabled: true,
            approval_mode: ApprovalMode::Auto,
            reasoning_effort: None,
            theme_preset_id: "auto".to_string(),
            screen_mode_id: "fullscreen".to_string(),
        }
    }
}

/// 内置 Cordis 模块热切换的结构化执行结果，供各端（TUI / Merak）同步各自界面与提示。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleToggleOutcome {
    pub ok: bool,
    pub plugin_id: String,
    pub enabled: bool,
    pub label: String,
    pub disabled_ids: Vec<String>,
    pub flash: Option<String>,
    pub notices: Vec<(NoticeLevel, String)>,
}

fn choice_index(options: &[&str], current: &str) -> usize {
    options
        .iter()
        .position(|opt| opt.eq_ignore_ascii_case(current))
        .unwrap_or(0)
}

fn format_max_context_tokens_label(cap: Option<u64>) -> &'static str {
    match cap {
        None | Some(0) => "off",
        Some(1..=260_000) => "200k",
        _ => "400k",
    }
}

fn parse_max_context_tokens_label(label: &str) -> Option<u64> {
    match label {
        "off" | "0" => None,
        "200k" => Some(200_000),
        "400k" => Some(400_000),
        _ => None,
    }
}

fn effort_label(effort: ReasoningEffort) -> String {
    format!("{effort:?}").to_lowercase()
}

fn toggle_entry(
    key: impl Into<String>,
    category: &str,
    label: impl Into<String>,
    description: impl Into<String>,
    value: bool,
) -> SettingEntry {
    SettingEntry {
        key: key.into(),
        category: category.to_string(),
        label: label.into(),
        description: description.into(),
        kind: SettingItemKind::Toggle { value },
    }
}

fn choice_entry(
    key: &str,
    category: &str,
    label: &str,
    description: &str,
    options: &[&str],
    current: &str,
) -> SettingEntry {
    SettingEntry {
        key: key.to_string(),
        category: category.to_string(),
        label: label.to_string(),
        description: description.to_string(),
        kind: SettingItemKind::Choice {
            options: options.iter().map(|s| (*s).to_string()).collect(),
            selected: choice_index(options, current),
        },
    }
}

/// 根据前端视图快照与 Cordis 运行时服务状态构建统一 `/settings` 条目列表。
pub fn build_settings_entries(ctx: &Context, snap: &SettingsViewSnapshot) -> Vec<SettingEntry> {
    const THEME_OPTS: &[&str] = &[
        "auto",
        "mist-dark",
        "mist-light",
        "sakura-dark",
        "system",
        "ansi16",
    ];
    const SCREEN_OPTS: &[&str] = &["fullscreen", "inline"];
    const APPROVAL_OPTS: &[&str] = &["auto", "ask"];
    const EFFORT_OPTS: &[&str] = &[
        "default", "off", "minimal", "low", "medium", "high", "xhigh", "max",
    ];
    let current_effort = snap
        .reasoning_effort
        .map(effort_label)
        .unwrap_or_else(|| "default".to_string());

    let mut items = vec![
        choice_entry(
            "ui.theme",
            "界面",
            "主题配色",
            "切换 Oklab / 自适应终端主题，切换后即时刷新",
            THEME_OPTS,
            &snap.theme_preset_id,
        ),
        choice_entry(
            "ui.screenMode",
            "界面",
            "终端视图模式",
            "fullscreen（全屏独立缓冲区）或 inline（内联保留终端滚屏历史）",
            SCREEN_OPTS,
            &snap.screen_mode_id,
        ),
        toggle_entry(
            "ui.showThinking",
            "界面",
            "显示思考过程",
            "在对话流中显示模型的推理思考块（快捷键 Ctrl+O）",
            snap.show_thinking,
        ),
        toggle_entry(
            "ui.verboseExpanded",
            "界面",
            "展开工具详情",
            "在对话流中展开工具参数、输出摘要与 diff 预览",
            snap.verbose_expanded,
        ),
        toggle_entry(
            "ui.showDiagnostics",
            "界面",
            "显示内部诊断日志",
            "在对话流中显示工具执行失败与回合错误的底层 trace 诊断日志（[tools] / [agent-loop]）",
            snap.show_diagnostics,
        ),
        toggle_entry(
            "ui.sidePanelOpen",
            "界面",
            "右侧信息分栏",
            "展开或隐藏右侧上下文占用、文件变更与工具侧栏（快捷键 Ctrl+B）",
            snap.side_panel_open,
        ),
        toggle_entry(
            "ui.mouseCapture",
            "界面",
            "鼠标追踪与点击",
            "开启应用内鼠标滚动/点击；关闭后可直接使用终端原生划词复制（F2）",
            snap.mouse_capture_enabled,
        ),
        choice_entry(
            "ui.approvalMode",
            "运行",
            "危险工具审批模式",
            "auto 自动放行；ask 在写文件与执行 Shell 前弹窗确认",
            APPROVAL_OPTS,
            snap.approval_mode.as_str(),
        ),
        choice_entry(
            "reasoningEffort",
            "运行",
            "默认思考强度",
            "控制推理模型的思考预算（default 使用模型默认；也可用 Tab 快速循环）",
            EFFORT_OPTS,
            &current_effort,
        ),
    ];

    if let Ok(comp) = ctx.compaction() {
        let cfg = comp.config();
        items.extend([
            toggle_entry(
                "compaction.enabled",
                "压缩",
                "启用上下文压缩",
                "总开关：关闭后不会执行自动压缩或 /compact",
                cfg.enabled,
            ),
            toggle_entry(
                "compaction.autoCompact",
                "压缩",
                "自动检查点摘要",
                "上下文达到有效窗口 80% 时自动生成结构化检查点摘要",
                cfg.auto_compact,
            ),
            choice_entry(
                "compaction.maxContextTokens",
                "压缩",
                "上下文软上限",
                "为超大窗口模型设置可选上限（默认 off，使用真实可用窗口）",
                &["off", "200k", "400k"],
                format_max_context_tokens_label(cfg.max_context_tokens),
            ),
        ]);
    }

    if let Ok(st) = ctx.session_title() {
        let cfg = st.config();
        let current_thinking = effort_label(cfg.reasoning_effort.unwrap_or(ReasoningEffort::Low));
        items.extend([
            toggle_entry(
                "sessionTitle.enabled",
                "会话标题",
                "自动生成会话标题",
                "首轮输入及周期性自动概括会话主题，人工改名后不自动覆盖",
                cfg.enabled,
            ),
            SettingEntry {
                key: "sessionTitle.model".into(),
                category: "会话标题".into(),
                label: "标题生成模型".into(),
                description: "指定生成会话标题所用模型（Enter 选择，← 恢复跟随会话模型）".into(),
                kind: SettingItemKind::Model {
                    provider: cfg.provider,
                    model: cfg.model,
                },
            },
            choice_entry(
                "sessionTitle.thinkingLevel",
                "会话标题",
                "标题生成思考强度",
                "控制后台生成标题时的推理强度，默认 low 兼顾速度与成本",
                &["off", "minimal", "low", "medium", "high", "xhigh", "max"],
                &current_thinking,
            ),
        ]);
    }

    if let Ok(plugins) = ctx.spine_plugins() {
        items.extend(plugins.optional_modules().into_iter().map(|module| {
            toggle_entry(
                format!("plugin.{}", module.id),
                "模块",
                format!("{} ({})", module.label, module.id),
                module.description,
                module.enabled,
            )
        }));
    }

    items
}

/// 运行期热更新内置 `SpinePlugins` 模块的启用状态，并可选原子写回 `disabledPlugins`。
pub async fn toggle_spine_module(
    ctx: &Context,
    settings_path: Option<&Path>,
    plugin_id: &str,
    enabled: bool,
) -> ModuleToggleOutcome {
    let Ok(plugins) = ctx.spine_plugins() else {
        return ModuleToggleOutcome {
            ok: false,
            plugin_id: plugin_id.to_string(),
            enabled,
            label: plugin_id.to_string(),
            disabled_ids: Vec::new(),
            flash: None,
            notices: vec![(
                NoticeLevel::Error,
                "spinePlugins 控制器服务不可用".to_string(),
            )],
        };
    };

    let label = plugins
        .get(plugin_id)
        .map(|m| format!("{} ({})", m.label, m.id))
        .unwrap_or_else(|| plugin_id.to_string());

    match plugins.set_enabled(plugin_id, enabled).await {
        Ok(_) => {
            let disabled = plugins.disabled_ids();
            let mut notices = Vec::new();
            if let Some(path) = settings_path {
                if let Err(err) = persist_plugin_toggle(path, plugin_id, enabled) {
                    notices.push((
                        NoticeLevel::Warn,
                        format!("模块 `{plugin_id}` 已实时切换，但写入 settings.json 失败：{err}"),
                    ));
                }
            } else {
                notices.push((
                    NoticeLevel::Warn,
                    format!("模块 `{plugin_id}` 已实时切换，但未设置配置文件路径"),
                ));
            }
            let state_word = if enabled { "启用" } else { "禁用" };
            let msg = format!("已{state_word}模块 {label}");
            let flash = Some(format!("✓ {msg}"));
            notices.push((NoticeLevel::Info, msg));
            ModuleToggleOutcome {
                ok: true,
                plugin_id: plugin_id.to_string(),
                enabled,
                label,
                disabled_ids: disabled,
                flash,
                notices,
            }
        }
        Err(err) => ModuleToggleOutcome {
            ok: false,
            plugin_id: plugin_id.to_string(),
            enabled,
            label,
            disabled_ids: plugins.disabled_ids(),
            flash: Some(format!("切换模块 `{plugin_id}` 失败")),
            notices: vec![(
                NoticeLevel::Error,
                format!("切换模块 `{plugin_id}` 失败：{err}"),
            )],
        },
    }
}

/// 运行期热更新与终端实例无关的模块配置（`compaction.*`、`sessionTitle.*`）。
pub fn apply_runtime_setting_change(ctx: &Context, key: &str, value: &str) {
    if key.starts_with("compaction.")
        && let Ok(comp) = ctx.compaction()
    {
        let flag = value == "true";
        comp.update_config(|cfg| match key {
            "compaction.enabled" => cfg.enabled = flag,
            "compaction.autoCompact" => cfg.auto_compact = flag,
            "compaction.maxContextTokens" => {
                cfg.max_context_tokens = parse_max_context_tokens_label(value)
            }
            _ => {}
        });
    } else if key.starts_with("sessionTitle.")
        && let Ok(st) = ctx.session_title()
    {
        st.update_config(|cfg| match key {
            "sessionTitle.enabled" => cfg.enabled = value == "true",
            "sessionTitle.model" => {
                if let Some((provider, model)) = parse_model_ref(value) {
                    cfg.provider = provider;
                    cfg.model = Some(model);
                } else {
                    cfg.provider = None;
                    cfg.model = None;
                }
            }
            "sessionTitle.thinkingLevel" => {
                cfg.reasoning_effort = Some(normalize_session_title_thinking_level(Some(value)));
            }
            _ => {}
        });
    }
}

fn upsert_nested_json(
    root: &mut serde_json::Map<String, serde_json::Value>,
    section: &str,
    field: &str,
    val: serde_json::Value,
) {
    let entry = root
        .entry(section.to_string())
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
    if !entry.is_object() {
        *entry = serde_json::Value::Object(serde_json::Map::new());
    }
    if let Some(obj) = entry.as_object_mut() {
        obj.insert(field.to_string(), val);
    }
}

fn remove_nested_json(
    root: &mut serde_json::Map<String, serde_json::Value>,
    section: &str,
    field: &str,
) {
    if let Some(obj) = root
        .get_mut(section)
        .and_then(serde_json::Value::as_object_mut)
    {
        obj.remove(field);
    }
}

/// 将单条设置原子写入指定的 `settings.json` 文件。
pub fn persist_setting_change_to(path: &Path, key: &str, value: &str) -> Result<(), String> {
    use serde_json::Value;

    patch_settings_file(path, |root| {
        match key {
            "reasoningEffort" if value == "default" => {
                root.remove("reasoningEffort");
            }
            "reasoningEffort" => {
                root.insert(
                    "reasoningEffort".to_string(),
                    Value::String(value.to_string()),
                );
            }
            "ui.theme" | "ui.screenMode" | "ui.approvalMode" => {
                upsert_nested_json(
                    root,
                    "ui",
                    &key["ui.".len()..],
                    Value::String(value.to_string()),
                );
            }
            "ui.showThinking" | "ui.verboseExpanded" | "ui.showDiagnostics"
            | "ui.sidePanelOpen" | "ui.mouseCapture" => {
                upsert_nested_json(
                    root,
                    "ui",
                    &key["ui.".len()..],
                    Value::Bool(value == "true"),
                );
            }
            "compaction.maxContextTokens" => match parse_max_context_tokens_label(value) {
                Some(cap) => upsert_nested_json(root, "compaction", "maxContextTokens", cap.into()),
                None => remove_nested_json(root, "compaction", "maxContextTokens"),
            },
            k if let Some(field) = k.strip_prefix("compaction.") => {
                upsert_nested_json(root, "compaction", field, Value::Bool(value == "true"));
            }
            "sessionTitle.enabled" => {
                upsert_nested_json(
                    root,
                    "sessionTitle",
                    "enabled",
                    Value::Bool(value == "true"),
                );
            }
            "sessionTitle.model" => {
                let trimmed = value.trim();
                if trimmed.is_empty() {
                    remove_nested_json(root, "sessionTitle", "model");
                } else {
                    upsert_nested_json(
                        root,
                        "sessionTitle",
                        "model",
                        Value::String(trimmed.to_string()),
                    );
                }
            }
            "sessionTitle.thinkingLevel" => upsert_nested_json(
                root,
                "sessionTitle",
                "thinkingLevel",
                Value::String(value.trim().to_ascii_lowercase()),
            ),
            _ => return Err(format!("未知设置：{key}")),
        }
        Ok(())
    })
}
