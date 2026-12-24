use mizar_client_core::{ui_format, ui_text};
use std::path::Path;

use cordis::Context;
use mizar_agent_spine::{
    HandoffContextExt, PluginManager, PluginOrigin, SpinePluginsContextExt, patch_settings_file,
    persist_plugin_toggle,
};
use mizar_client_core::{
    ApprovalMode, InteractionMode, NoticeLevel, SettingEntry, SettingItemKind, UiLogFilter,
};
use mizar_codemode::{CodemodeRuntime, SERVICE_CODEMODE};
use mizar_llm::ReasoningEffort;
use mizar_mcp::{McpConfigOrigin, McpConnectionState, McpManager};
use mizar_session_title::{SessionTitleContextExt, parse_model_ref};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillSettingItem {
    pub name: String,
    pub description: String,
    pub source: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsViewSnapshot {
    pub interaction_mode: InteractionMode,
    pub show_thinking: bool,
    pub verbose_expanded: bool,
    pub log_level: UiLogFilter,
    pub side_panel_open: bool,
    pub mouse_capture_enabled: bool,
    pub approval_mode: ApprovalMode,
    pub default_provider: Option<String>,
    pub default_model: Option<String>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub theme_preset_id: String,
    pub skills: Vec<SkillSettingItem>,
}

impl Default for SettingsViewSnapshot {
    fn default() -> Self {
        Self {
            interaction_mode: InteractionMode::default(),
            show_thinking: true,
            verbose_expanded: false,
            log_level: UiLogFilter::default(),
            side_panel_open: false,
            mouse_capture_enabled: true,
            approval_mode: ApprovalMode::Auto,
            default_provider: None,
            default_model: None,
            reasoning_effort: None,
            theme_preset_id: "auto".to_string(),
            skills: Vec::new(),
        }
    }
}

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

fn format_max_context_tokens_value(cap: Option<u64>) -> String {
    match cap {
        None | Some(0) => "off".to_owned(),
        Some(tokens) if tokens >= 1_000 && tokens.is_multiple_of(1_000) => {
            format!("{}k", tokens / 1_000)
        }
        Some(tokens) => tokens.to_string(),
    }
}

fn build_max_context_tokens_options(cap: Option<u64>) -> (Vec<String>, String) {
    let current = cap.unwrap_or(0);
    let mut presets = vec![0u64, 200_000, 400_000];
    if !presets.contains(&current) {
        presets.push(current);
        presets.sort_unstable();
    }
    let options = presets
        .into_iter()
        .map(|v| format_max_context_tokens_value((v > 0).then_some(v)))
        .collect();
    (
        options,
        format_max_context_tokens_value((current > 0).then_some(current)),
    )
}

fn parse_max_context_tokens_label(label: &str) -> Option<u64> {
    let normalized = label.trim().to_ascii_lowercase();
    if matches!(normalized.as_str(), "" | "off" | "0") {
        return None;
    }
    if let Some(m) = normalized.strip_suffix('m') {
        return m
            .parse::<f64>()
            .ok()
            .map(|v| (v * 1_000_000.0).round() as u64)
            .filter(|&v| v > 0);
    }
    if let Some(k) = normalized.strip_suffix('k') {
        return k
            .parse::<f64>()
            .ok()
            .map(|v| (v * 1_000.0).round() as u64)
            .filter(|&v| v > 0);
    }
    normalized.parse::<u64>().ok().filter(|&v| v > 0)
}

fn idle_seal_minutes_from_ms(idle_seal_ms: u128) -> u64 {
    if idle_seal_ms == 0 {
        0
    } else {
        (idle_seal_ms / 60_000).max(1) as u64
    }
}

fn format_idle_seal_minutes_value(mins: u64) -> String {
    if mins == 0 {
        "off".to_owned()
    } else {
        format!("{mins}m")
    }
}

fn build_idle_seal_minutes_options(idle_seal_ms: u128) -> (Vec<String>, String) {
    let current_mins = idle_seal_minutes_from_ms(idle_seal_ms);
    let mut presets = vec![0u64, 30, 60, 120];
    if !presets.contains(&current_mins) {
        presets.push(current_mins);
        presets.sort_unstable();
    }
    let options = presets
        .into_iter()
        .map(format_idle_seal_minutes_value)
        .collect();
    (options, format_idle_seal_minutes_value(current_mins))
}

fn format_token_threshold_label(tokens: u64) -> String {
    if tokens >= 1_000 && tokens.is_multiple_of(1_000) {
        format!("{}k", tokens / 1_000)
    } else if tokens >= 1_000 {
        format!("{:.1}k", (tokens as f64) / 1_000.0)
    } else {
        tokens.to_string()
    }
}

fn parse_idle_seal_minutes_label(label: &str) -> u64 {
    match label.trim().to_ascii_lowercase().as_str() {
        "off" | "0" => 0,
        "30m" | "30" => 30,
        "60m" | "60" => 60,
        "120m" | "120" => 120,
        other => other
            .strip_suffix('m')
            .unwrap_or(other)
            .parse::<u64>()
            .unwrap_or(60),
    }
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

pub fn build_settings_entries(ctx: &Context, snap: &SettingsViewSnapshot) -> Vec<SettingEntry> {
    let english = mizar_client_core::ui_language() == mizar_client_core::UiLanguage::English;
    const THEME_OPTS: &[&str] = &[
        "auto",
        "mist-dark",
        "mist-light",
        "sakura-dark",
        "system",
        "ansi16",
    ];
    const APPROVAL_OPTS: &[&str] = &["auto", "ask"];
    let efforts = ReasoningEffort::ALL.map(ReasoningEffort::as_str);
    let mut effort_options = vec!["default"];
    effort_options.extend(efforts);
    let current_effort = snap
        .reasoning_effort
        .map_or("default", ReasoningEffort::as_str);

    let mut items = vec![
        choice_entry(
            "ui.theme",
            ui_text("界面", "UI"),
            ui_text("主题配色", "Theme"),
            ui_text(
                "切换 Oklab / 自适应终端主题，切换后即时刷新",
                "Change the color theme immediately",
            ),
            THEME_OPTS,
            &snap.theme_preset_id,
        ),
        choice_entry(
            "ui.interactionMode",
            ui_text("界面", "UI"),
            ui_text("交互模式", "Interaction mode"),
            ui_text(
                "复制友好保留源码缩进与换行便于复制，常规模式显示对话左侧竖线",
                "Copy-friendly keeps code indentation easy to copy; normal shows a left border",
            ),
            &InteractionMode::ALL.map(InteractionMode::as_str),
            snap.interaction_mode.as_str(),
        ),
        toggle_entry(
            "ui.showThinking",
            ui_text("界面", "UI"),
            ui_text("显示思考过程", "Show reasoning"),
            ui_text(
                "在对话流中显示模型的推理思考块（快捷键 Ctrl+O）",
                "Show reasoning in the transcript (Ctrl+O)",
            ),
            snap.show_thinking,
        ),
        toggle_entry(
            "ui.verboseExpanded",
            ui_text("界面", "UI"),
            ui_text("展开工具详情", "Expand tools"),
            ui_text(
                "在对话流中展开工具参数、输出摘要与 diff 预览",
                "Show tool arguments, output and diffs",
            ),
            snap.verbose_expanded,
        ),
        choice_entry(
            "ui.logLevel",
            ui_text("界面", "UI"),
            ui_text("日志显示级别", "Log display level"),
            ui_text(
                "控制对话流中显示哪些后台日志与轨迹告警（侧栏和 /trace 不受影响）",
                "Control which runtime logs and trace alerts appear in chat",
            ),
            &UiLogFilter::ALL.map(UiLogFilter::as_str),
            snap.log_level.as_str(),
        ),
        toggle_entry(
            "ui.sidePanelOpen",
            ui_text("界面", "UI"),
            ui_text("右侧信息分栏", "Side panel"),
            ui_text(
                "展开或隐藏右侧上下文占用、文件变更与工具侧栏（快捷键 Ctrl+B）",
                "Show context, files and tools (Ctrl+B)",
            ),
            snap.side_panel_open,
        ),
        toggle_entry(
            "ui.mouseCapture",
            ui_text("界面", "UI"),
            ui_text("鼠标追踪与点击", "Mouse capture"),
            ui_text(
                "开启应用内鼠标滚动/点击；关闭后可直接使用终端原生划词复制（F2）",
                "Toggle app scrolling and clicks vs native selection (F2)",
            ),
            snap.mouse_capture_enabled,
        ),
        choice_entry(
            "ui.approvalMode",
            ui_text("运行", "Run"),
            ui_text("危险工具审批模式", "Tool approval"),
            ui_text(
                "auto 自动放行；ask 在写文件与执行 Shell 前弹窗确认",
                "auto: allow; ask: confirm file writes and shell commands",
            ),
            APPROVAL_OPTS,
            snap.approval_mode.as_str(),
        ),
        SettingEntry {
            key: "defaultModel".into(),
            category: ui_text("运行", "Run").into(),
            label: ui_text("默认模型", "Default model").into(),
            description: ui_text(
                "设置启动与新会话的默认模型，并同步切换当前会话（Enter 选择，Delete 重置）",
                "Default model for startup and new sessions; also switches current session (Enter: pick, Delete: reset)",
            )
            .into(),
            kind: SettingItemKind::Model {
                provider: snap.default_provider.clone(),
                model: snap.default_model.clone(),
            },
        },
        choice_entry(
            "reasoningEffort",
            ui_text("运行", "Run"),
            ui_text("默认思考强度", "Reasoning effort"),
            ui_text(
                "控制推理模型的思考预算（default 使用模型默认；也可用 Shift+Tab 快速循环）",
                "Use model default or cycle with Shift+Tab",
            ),
            &effort_options,
            current_effort,
        ),
    ];

    if let Some(cm) = ctx.get::<CodemodeRuntime>(SERVICE_CODEMODE) {
        items.push(toggle_entry(
            "codemode.onlyMode",
            ui_text("运行", "Run"),
            ui_text("Codemode Only 模式", "Codemode only mode"),
            ui_text(
                "仅向模型暴露 codemode 工具，其余工具经脚本按需调用",
                "Expose only the codemode tool; call other tools from scripts",
            ),
            cm.only_mode(),
        ));
    }

    if let Ok(hf) = ctx.handoff() {
        let cfg = hf.config();
        let (idle_seal_options, idle_seal_current) =
            build_idle_seal_minutes_options(cfg.idle_seal_ms);
        let idle_seal_selected = idle_seal_options
            .iter()
            .position(|opt| opt.eq_ignore_ascii_case(&idle_seal_current))
            .unwrap_or(0);
        let min_tokens_label = format_token_threshold_label(cfg.idle_seal_min_tokens);
        let (max_ctx_options, max_ctx_current) =
            build_max_context_tokens_options(cfg.max_context_tokens);
        let max_ctx_selected = max_ctx_options
            .iter()
            .position(|opt| opt.eq_ignore_ascii_case(&max_ctx_current))
            .unwrap_or(0);
        items.extend([
            toggle_entry(
                "handoff.enabled",
                ui_text("交接", "Context"),
                ui_text("启用上下文交接", "Enable handoff"),
                ui_text(
                    "控制自动交接与 /compact（关闭后仍保留写前读守卫）",
                    "Toggle automatic handoff and /compact (keeps read-before-write guard)",
                ),
                cfg.enabled,
            ),
            toggle_entry(
                "handoff.autoHandoff",
                ui_text("交接", "Context"),
                ui_text("自动水位交接", "Auto handoff"),
                ui_text(
                    "上下文达到 softTriggerRatio（默认 75%）时发起带外自动交接（子代理在 hardTriggerRatio 执行本地应急封段）",
                    "Run out-of-band handoff at softTriggerRatio (default 75%; subagents emergency-seal locally at hardTriggerRatio)",
                ),
                cfg.auto_handoff,
            ),
            SettingEntry {
                key: "handoff.maxContextTokens".to_string(),
                category: ui_text("交接", "Context").to_string(),
                label: ui_text("上下文软上限", "Context cap").to_string(),
                description: ui_text(
                    "为超大窗口模型设置可选上限（off 使用真实可用窗口，保留自定义值）",
                    "Optional limit for large contexts (off uses the model window)",
                )
                .to_string(),
                kind: SettingItemKind::Choice {
                    options: max_ctx_options,
                    selected: max_ctx_selected,
                },
            },
            SettingEntry {
                key: "handoff.idleSealMinutes".to_string(),
                category: ui_text("交接", "Context").to_string(),
                label: ui_text("闲置自动分段", "Idle auto-seal").to_string(),
                description: ui_format!(
                    "闲置超时且可封存旧历史 ≥ {min_tokens_label} tokens 时，下轮输入前 0-LLM 原地封段（off 关闭）",
                    "Deterministically seal idle history (>= {min_tokens_label} tokens) before the next turn (off to disable)"
                ),
                kind: SettingItemKind::Choice {
                    options: idle_seal_options,
                    selected: idle_seal_selected,
                },
            },
        ]);
    }

    if let Ok(st) = ctx.session_title() {
        let cfg = st.config();
        items.extend([
            toggle_entry(
                "sessionTitle.enabled",
                ui_text("标题", "Titles"),
                ui_text("自动生成会话标题", "Generate titles"),
                ui_text(
                    "首轮输入及周期性自动概括会话主题，人工改名后不自动覆盖",
                    "Summarize the session periodically unless renamed manually",
                ),
                cfg.enabled,
            ),
            SettingEntry {
                key: "sessionTitle.model".into(),
                category: ui_text("标题", "Titles").into(),
                label: ui_text("标题生成模型", "Title model").into(),
                description: ui_text(
                    "指定生成会话标题所用模型（Enter 选择，Delete 重置为跟随会话模型）",
                    "Enter: choose a model; Delete: follow session model",
                )
                .into(),
                kind: SettingItemKind::Model {
                    provider: cfg.provider,
                    model: cfg.model,
                },
            },
            choice_entry(
                "sessionTitle.thinkingLevel",
                ui_text("标题", "Titles"),
                ui_text("标题生成思考强度", "Title reasoning effort"),
                ui_text(
                    "控制后台生成标题时的推理强度（推荐 low；default 使用模型默认）",
                    "Reasoning effort for title generation (recommended: low; default uses model default)",
                ),
                &effort_options,
                cfg.reasoning_effort
                    .map_or("default", ReasoningEffort::as_str),
            ),
        ]);
    }

    if let Some(mcp) = ctx.get::<McpManager>("mcp") {
        let statuses = mcp.statuses();
        let status_map: std::collections::HashMap<&str, &mizar_mcp::McpServerStatus> =
            statuses.iter().map(|s| (s.name.as_str(), s)).collect();
        for entry in mcp.loaded_entries() {
            let scope = match entry.origin {
                McpConfigOrigin::Global => ui_text("全局", "global"),
                McpConfigOrigin::Project => ui_text("项目", "project"),
                McpConfigOrigin::Programmatic => ui_text("内置", "runtime"),
            };
            let transport = if entry.config.url.is_some() {
                "http"
            } else {
                "stdio"
            };
            let state_text = match status_map.get(entry.name.as_str()).map(|s| &s.state) {
                Some(McpConnectionState::Connected { tools_count, .. }) => {
                    ui_format!(
                        "已连接 {tools_count} tools",
                        "connected, {tools_count} tools"
                    )
                }
                Some(McpConnectionState::Connecting) => ui_text("连接中", "connecting").to_string(),
                Some(McpConnectionState::Failed(err)) => {
                    let brief = err.lines().next().unwrap_or(err.as_str());
                    ui_format!("失败: {brief}", "failed: {brief}")
                }
                Some(McpConnectionState::Disabled) | None => {
                    if entry.config.enabled {
                        ui_text("待连接", "idle").to_string()
                    } else {
                        ui_text("已禁用", "disabled").to_string()
                    }
                }
            };
            let mut meta = format!("{scope} · {transport} · {state_text}");
            if entry.override_source.is_some() {
                meta.push_str(ui_text(" · 项目覆盖", " · project override"));
            }
            let description = match entry.config.description.as_deref().map(str::trim) {
                Some(desc) if !desc.is_empty() => format!("[{meta}] {desc}"),
                _ => format!("[{meta}]"),
            };
            items.push(toggle_entry(
                format!("mcp.{}", entry.name),
                ui_text("MCP", "MCP"),
                entry.name,
                description,
                entry.config.enabled,
            ));
        }
    }

    for skill in &snap.skills {
        let description = if skill.description.trim().is_empty() {
            format!("[{}]", skill.source)
        } else {
            format!("[{}] {}", skill.source, skill.description.trim())
        };
        items.push(toggle_entry(
            format!("skill.{}", skill.name),
            ui_text("Skills", "Skills"),
            skill.name.clone(),
            description,
            skill.enabled,
        ));
    }

    if let Ok(plugins) = ctx.spine_plugins() {
        items.extend(plugins.optional_modules().into_iter().map(|module| {
            let (label, description) = if english {
                let description = match module.id.as_str() {
                    "jobs" => "Manage background shell jobs",
                    "tools-coding" => "Built-in file and shell tools",
                    "tool-search" => "Discover and activate tools on demand",
                    "mcp" => "Connect external MCP servers",
                    "skills" => "Discover global and project skills",
                    "instructions" => "Load AGENTS.md and CLAUDE.md",
                    "hooks" => "Run Agent Plugins lifecycle hooks",
                    "plugins" => "Discover and mount Agent Plugins",
                    "model-prompts" => "Inject per-model prompt overrides from ~/.mizar/prompt",
                    "trajectory" => "Collect model and tool traces",
                    "repeat-guard" => "Stop repeated failed calls",
                    _ => "Toggle this module",
                };
                (module.id.clone(), description.to_owned())
            } else {
                (
                    format!("{} ({})", module.label, module.id),
                    module.description,
                )
            };
            toggle_entry(
                format!("plugin.{}", module.id),
                ui_text("插件", "Plugins"),
                label,
                description,
                module.enabled,
            )
        }));
    }

    if let Some(mgr) = ctx.get::<PluginManager>("plugins") {
        let snap = mgr.snapshot();
        for p in snap.plugins {
            let base = p.display_name.as_deref().unwrap_or(p.id.as_str());
            let label = match p.version.as_deref().filter(|v| !v.trim().is_empty()) {
                Some(ver) => format!("{base}@{ver}"),
                None => base.to_string(),
            };
            let origin = match p.origin {
                PluginOrigin::Global => ui_text("全局", "global"),
                PluginOrigin::Project => ui_text("项目", "project"),
                PluginOrigin::Configured => ui_text("自定义", "custom"),
            };
            let mut comps = Vec::new();
            if !p.js_tools.is_empty() || !p.js_events.is_empty() {
                comps.push(format!("js({})", p.js_tools.len()));
            }
            if p.skills_mounted {
                comps.push("skills".to_string());
            }
            if !p.mcp_servers.is_empty() {
                comps.push("mcp".to_string());
            }
            if !p.hooks_events.is_empty() {
                comps.push("hooks".to_string());
            }
            let mut parts = vec![origin.to_string()];
            if !comps.is_empty() {
                parts.push(comps.join(", "));
            }
            if !p.trust.trim().is_empty() {
                parts.push(p.trust.clone());
            }
            let mut desc = format!("[{}]", parts.join(" · "));
            if let Some(first_err) = p.errors.first() {
                desc.push(' ');
                desc.push_str(first_err);
            } else if p.origin == PluginOrigin::Project && p.trust == "untrusted" {
                desc.push_str(ui_text(" 运行 `mizar trust` 信任", " Run `mizar trust`"));
            }
            items.push(toggle_entry(
                format!("agentPlugin.{}", p.id),
                ui_text("插件", "Plugins"),
                label,
                desc,
                p.enabled,
            ));
        }
    }

    items
}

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
                ui_text(
                    "spinePlugins 控制器服务不可用",
                    "Plugin controller unavailable",
                )
                .to_string(),
            )],
        };
    };

    let label = plugins
        .get(plugin_id)
        .filter(|_| mizar_client_core::ui_language() == mizar_client_core::UiLanguage::Chinese)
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
                        ui_format!(
                            "模块 `{plugin_id}` 已实时切换，但写入 settings.json 失败：{err}",
                            "Changed `{plugin_id}` but could not save settings.json: {err}"
                        ),
                    ));
                }
            } else {
                notices.push((
                    NoticeLevel::Warn,
                    ui_format!(
                        "模块 `{plugin_id}` 已实时切换，但未设置配置文件路径",
                        "Changed `{plugin_id}` but no settings path is set"
                    ),
                ));
            }
            let state_word = if enabled {
                ui_text("启用", "Enabled")
            } else {
                ui_text("禁用", "Disabled")
            };
            let msg = ui_format!("已{state_word}模块 {label}", "{state_word} plugin {label}");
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
            flash: Some(ui_format!(
                "切换模块 `{plugin_id}` 失败",
                "Could not change `{plugin_id}`"
            )),
            notices: vec![(
                NoticeLevel::Error,
                ui_format!(
                    "切换模块 `{plugin_id}` 失败：{err}",
                    "Could not change `{plugin_id}`: {err}"
                ),
            )],
        },
    }
}

pub fn apply_runtime_setting_change(ctx: &Context, key: &str, value: &str) {
    if key == "codemode.onlyMode"
        && let Some(cm) = ctx.get::<CodemodeRuntime>(SERVICE_CODEMODE)
    {
        cm.set_only_mode(value == "true");
    } else if key.starts_with("handoff.")
        && let Ok(hf) = ctx.handoff()
    {
        let flag = value == "true";
        hf.update_config(|cfg| match key {
            "handoff.enabled" => cfg.enabled = flag,
            "handoff.autoHandoff" => cfg.auto_handoff = flag,
            "handoff.maxContextTokens" => {
                cfg.max_context_tokens = parse_max_context_tokens_label(value)
            }
            "handoff.idleSealMinutes" => {
                let mins = parse_idle_seal_minutes_label(value);
                cfg.idle_seal_ms = u128::from(mins).saturating_mul(60_000);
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
                if value == "default" {
                    cfg.reasoning_effort = None;
                } else if let Some(effort) = ReasoningEffort::parse(value) {
                    cfg.reasoning_effort = Some(effort);
                }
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

pub fn persist_setting_change_to(path: &Path, key: &str, value: &str) -> Result<(), String> {
    use serde_json::Value;

    if matches!(key, "reasoningEffort" | "sessionTitle.thinkingLevel")
        && value != "default"
        && !ReasoningEffort::ALL.iter().any(|e| e.as_str() == value)
    {
        return Err(ui_format!(
            "未知推理强度 `{value}`",
            "Unknown effort `{value}`"
        ));
    }
    if key == "ui.logLevel" && UiLogFilter::parse(value).is_none() {
        return Err(ui_format!(
            "未知日志显示级别 `{value}`",
            "Unknown log level `{value}`"
        ));
    }
    patch_settings_file(path, |root| {
        match key {
            "defaultModel" => {
                if let Some((provider, model)) = parse_model_ref(value) {
                    match provider {
                        Some(p) => {
                            root.insert("defaultProvider".to_string(), Value::String(p));
                        }
                        None => {
                            root.remove("defaultProvider");
                        }
                    }
                    root.insert("defaultModel".to_string(), Value::String(model));
                } else {
                    root.remove("defaultProvider");
                    root.remove("defaultModel");
                }
            }
            "reasoningEffort" if value == "default" => {
                root.remove("reasoningEffort");
            }
            "reasoningEffort" => {
                root.insert(
                    "reasoningEffort".to_string(),
                    Value::String(value.to_string()),
                );
            }
            "ui.theme" | "ui.approvalMode" | "ui.interactionMode" | "ui.logLevel" => {
                upsert_nested_json(
                    root,
                    "ui",
                    &key["ui.".len()..],
                    Value::String(value.to_string()),
                );
            }
            "ui.showThinking" | "ui.verboseExpanded" | "ui.sidePanelOpen" | "ui.mouseCapture" => {
                upsert_nested_json(
                    root,
                    "ui",
                    &key["ui.".len()..],
                    Value::Bool(value == "true"),
                );
            }
            "codemode.onlyMode" => {
                upsert_nested_json(root, "codemode", "onlyMode", Value::Bool(value == "true"));
            }
            "handoff.maxContextTokens" => match parse_max_context_tokens_label(value) {
                Some(cap) => upsert_nested_json(root, "handoff", "maxContextTokens", cap.into()),
                None => upsert_nested_json(root, "handoff", "maxContextTokens", Value::Null),
            },
            "handoff.idleSealMinutes" => {
                let mins = parse_idle_seal_minutes_label(value);
                upsert_nested_json(root, "handoff", "idleSealMinutes", mins.into());
            }
            k if let Some(field) = k.strip_prefix("handoff.") => {
                upsert_nested_json(root, "handoff", field, Value::Bool(value == "true"));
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
            _ => return Err(ui_format!("未知设置：{key}", "Unknown setting: {key}")),
        }
        Ok(())
    })
}
