//! 只读会话投影、模型选择优先级解析与会话报告生成（零终端依赖）。

use mizar_client_core::{ui_format, ui_text};
use std::collections::{HashMap, HashSet};
use std::path::Path;

use chrono::{DateTime, Local};
use cordis::Context;
use mizar_agent_spine::{SettingsConfig, resolve_global_config_dir, resolve_project_config_dir};
use mizar_client_core::tool_format::truncate_display_chars;
use mizar_client_core::{
    ContextBreakdownSnapshot, NoticeLevel, SessionPickerItem, SessionReplayItem, SessionSelection,
    SessionTreeEntry, SessionViewData, abbreviate_home_path, format_tokens, short_id,
    truncate_display,
};
use mizar_llm::{ContentBlock, ModelInfo, ProviderInfo, TokenUsage, now_millis};
use mizar_session::{
    Session, SessionEvent, SessionListQuery, SessionPersistenceContextExt, SessionStore,
    SessionTraceEvent, TraceSeverity,
};

/// 选择解析的输入：各来源的值与「是否显式指定」标记。
///
/// 优先级链（高的先，逐字段独立判定）：
/// ```text
/// 1. 环境变量 MODEL            → 压过一切，包括会话记录
/// 2. 会话记录（仅 resume）     → 恢复语义：会话当时的模型优先于全局配置
/// 3. settings.json 的默认值
/// 4. 最近一个会话的记录（仅冷启动）  → 「沿用上次」
/// 5. 现有推导（models.json 字典序 + models[0]）
/// ```
#[derive(Debug, Clone, Default)]
pub struct SelectionSources {
    /// 环境变量是否指定了模型。
    pub model_from_env: bool,
    /// `settings.json` 是否写了 `defaultModel`。
    pub model_from_settings: bool,
    /// `settings.json` 是否写了 `reasoningEffort`。
    pub reasoning_effort_from_settings: bool,
    /// 启动时已解析出的默认选择（来自 `models.json` 推导或 settings）。
    pub startup: SessionSelection,
    /// resume 时该会话自己的记录。
    pub session: Option<SessionSelection>,
    /// 当前工作区最近一个会话的记录（冷启动用）。
    pub latest_workspace: Option<SessionSelection>,
}

fn pick_selection<T>(
    session: Option<&SessionSelection>,
    latest: Option<&SessionSelection>,
    from_settings: bool,
    startup: &SessionSelection,
    get: impl Fn(&SessionSelection) -> Option<T>,
) -> Option<T> {
    session
        .and_then(&get)
        .or_else(|| (!from_settings).then(|| latest.and_then(&get)).flatten())
        .or_else(|| get(startup))
}

/// 按文档化的优先级链算出应采用的模型与思考强度。
///
/// 返回 `None` 表示启动值已经是最优解，调用方无需覆盖。
/// 返回 `Some` 时三个字段各自可能为 `None` —— 表示该字段本次没有更高优先级的来源。
pub fn resolve_selection(sources: &SelectionSources, resumed: bool) -> Option<SessionSelection> {
    // 环境变量压过一切，直接不覆盖
    if sources.model_from_env {
        return None;
    }

    // resume：会话记录优先于 settings；冷启动：settings 优先于最近会话记录
    let session = resumed.then_some(sources.session.as_ref()).flatten();
    let latest = (!resumed)
        .then_some(sources.latest_workspace.as_ref())
        .flatten();

    // provider 与 model 同源优先级，避免 provider/model 交错
    let resolved = SessionSelection {
        provider: pick_selection(
            session,
            latest,
            sources.model_from_settings,
            &sources.startup,
            |s| s.provider.clone(),
        ),
        model: pick_selection(
            session,
            latest,
            sources.model_from_settings,
            &sources.startup,
            |s| s.model.clone(),
        ),
        reasoning_effort: pick_selection(
            session,
            latest,
            sources.reasoning_effort_from_settings,
            &sources.startup,
            |s| s.reasoning_effort,
        ),
    };
    (resolved != sources.startup).then_some(resolved)
}

/// 把会话层的选择投影为客户端契约形态（`mizar-client-core` 禁止依赖 `mizar-session`）。
pub fn to_ui_selection(sel: mizar_session::SessionSelection) -> SessionSelection {
    SessionSelection {
        provider: sel.provider,
        model: sel.model,
        reasoning_effort: sel.reasoning_effort,
    }
}

/// 当前宿主没有传入已加载的配置，只需检查两个 settings 来源，不必重新加载模型目录。
fn startup_selection_is_explicit(workspace: &Path) -> bool {
    if std::env::var("MODEL").is_ok_and(|model| !model.trim().is_empty()) {
        return true;
    }
    let mut model = false;
    let mut effort = false;
    for dir in
        std::iter::once(resolve_project_config_dir(workspace)).chain(resolve_global_config_dir())
    {
        if let Ok(raw) = std::fs::read_to_string(dir.join("settings.json"))
            && let Ok(settings) =
                serde_json::from_str::<SettingsConfig>(raw.strip_prefix('\u{feff}').unwrap_or(&raw))
        {
            model |= settings.default_model.is_some();
            effort |= settings.reasoning_effort.is_some();
            if model && effort {
                return true;
            }
        }
    }
    false
}

/// 仅在启动选择仍有字段待定时，取当前工作区最近一次会话的选择。
pub fn latest_workspace_selection(
    sessions: &SessionStore,
    workspace: &Path,
) -> Option<mizar_session::SessionSelection> {
    if startup_selection_is_explicit(workspace) {
        return None;
    }
    let latest = sessions
        .list_headers(&SessionListQuery {
            cwd: Some(workspace.display().to_string()),
            limit: Some(1),
        })
        .ok()?
        .into_iter()
        .next()?;
    sessions.peek_selection(&latest.id)
}

/// 在指定 Provider 下按 ID 精确匹配或按名称忽略大小写查找模型定义。
pub fn find_model_in_provider<'a>(provider: &'a ProviderInfo, spec: &str) -> Option<&'a ModelInfo> {
    provider.models.iter().find(|m| m.id == spec).or_else(|| {
        provider
            .models
            .iter()
            .find(|m| m.name.eq_ignore_ascii_case(spec))
    })
}

/// 解析 `/model <spec>`：优先识别带 `/` 的完整模型 ID（如 `mayoru-completions/gemini-4-hydrogen`），
/// 仅当 `/` 前缀匹配已注册 provider ID 时才拆分 `<provider>/<model>`。
pub fn resolve_model_switch(
    providers: &[ProviderInfo],
    current_provider: Option<&str>,
    spec: &str,
) -> (Option<String>, String) {
    if let Some(cur) = current_provider
        && let Some(prov) = providers.iter().find(|p| p.id == cur)
        && let Some(model) = find_model_in_provider(prov, spec)
    {
        return (None, model.id.clone());
    }

    if let Some((prov_prefix, rest)) = spec.split_once('/') {
        let prov_prefix = prov_prefix.trim();
        let rest = rest.trim();
        if !rest.is_empty()
            && let Some(prov) = providers.iter().find(|p| p.id == prov_prefix)
        {
            let matched = find_model_in_provider(prov, rest)
                .map(|m| m.id.clone())
                .unwrap_or_else(|| rest.to_string());
            return (Some(prov.id.clone()), matched);
        }
    }

    for prov in providers {
        if let Some(model) = find_model_in_provider(prov, spec) {
            return (Some(prov.id.clone()), model.id.clone());
        }
    }

    (None, spec.to_string())
}

fn non_empty_trimmed(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim).filter(|s| !s.is_empty())
}

fn format_local_ms(ts_ms: u128, fmt: &str, fallback: &str) -> String {
    i64::try_from(ts_ms)
        .ok()
        .filter(|&v| v > 0)
        .and_then(DateTime::from_timestamp_millis)
        .map_or_else(
            || fallback.to_string(),
            |utc| utc.with_timezone(&Local).format(fmt).to_string(),
        )
}

fn format_relative_activity(updated_at_ms: u128, now_ms: u128) -> String {
    if updated_at_ms == 0 {
        return ui_text("未知", "unknown").to_string();
    }
    let elapsed_secs = now_ms.saturating_sub(updated_at_ms) / 1_000;
    if elapsed_secs < 60 {
        ui_text("刚刚", "just now").to_string()
    } else if elapsed_secs < 3_600 {
        ui_format!("{} 分钟前", "{} min ago", elapsed_secs / 60)
    } else if elapsed_secs < 86_400 {
        ui_format!("{} 小时前", "{} h ago", elapsed_secs / 3_600)
    } else {
        ui_format!("{} 天前", "{} d ago", elapsed_secs / 86_400)
    }
}

fn format_context_window(window: u64) -> String {
    if window >= 1_000_000 && window.is_multiple_of(1_000_000) {
        format!("{}M", window / 1_000_000)
    } else if (1_000..1_000_000).contains(&window) && window.is_multiple_of(1_000) {
        format!("{}k", window / 1_000)
    } else {
        format_tokens(window)
    }
}

fn join_mid_dot(parts: &[String]) -> String {
    let mut out = String::new();
    for part in parts {
        if !out.is_empty() {
            if out.ends_with('）') {
                out.push_str("· ");
            } else {
                out.push_str(" · ");
            }
        }
        out.push_str(part);
    }
    out
}

/// 构造 `/session` 命令的只读会话身份与账目报告。
pub fn build_session_info_report(
    ctx: &Context,
    session: &Session,
    sessions_dir: Option<&Path>,
    context_window: u64,
    last_prompt_tokens: Option<u64>,
    context_breakdown: &ContextBreakdownSnapshot,
) -> String {
    build_session_info_report_at(
        session,
        ctx.session_persistence().is_some(),
        sessions_dir,
        context_window,
        last_prompt_tokens,
        context_breakdown,
        now_millis(),
    )
}

/// 以显式持久化标记、路径、上下文快照与当前时间戳构造 `/session` 报告（便于确定性测试）。
pub fn build_session_info_report_at(
    session: &Session,
    persisted: bool,
    sessions_dir: Option<&Path>,
    context_window: u64,
    last_prompt_tokens: Option<u64>,
    context_breakdown: &ContextBreakdownSnapshot,
    now_ms: u128,
) -> String {
    let header = session.header();

    let mut total_events = 0u64;
    let mut surface_events = 0u64;
    let mut user_count = 0u64;
    let mut assistant_count = 0u64;
    let mut tool_result_count = 0u64;
    let mut tool_error_count = 0u64;
    let mut bash_count = 0u64;
    let mut bash_local_count = 0u64;
    let mut pruned_seqs = HashSet::<u64>::new();
    let mut injection_counts = HashMap::<String, u64>::new();
    struct LatestHandoffSummary {
        segment_id: String,
        title: String,
        first_kept_seq: u64,
        tokens_before: Option<u64>,
        tokens_after: Option<u64>,
    }
    let mut handoff_count = 0u64;
    let mut latest_handoff: Option<LatestHandoffSummary> = None;
    let mut total_usage = TokenUsage::default();
    let mut latest_context_tokens: Option<u64> = None;
    let mut saw_prune_after_last_context = false;

    session.with_all_entries(|entries| {
        total_events = entries.len() as u64;
        for entry in entries {
            if entry.is_surface() {
                surface_events += 1;
            }
            match &entry.event {
                SessionEvent::User { .. } => user_count += 1,
                SessionEvent::ContextNotice { source, .. } => {
                    *injection_counts.entry(source.clone()).or_insert(0) += 1;
                }
                SessionEvent::Assistant { usage, .. } => {
                    assistant_count += 1;
                    if let Some(u) = usage {
                        total_usage.accumulate(u);
                        let prompt = u.prompt_tokens();
                        if prompt > 0 {
                            latest_context_tokens = Some(prompt);
                            saw_prune_after_last_context = false;
                        }
                    }
                }
                SessionEvent::ToolResult { is_error, .. } => {
                    tool_result_count += 1;
                    if *is_error {
                        tool_error_count += 1;
                    }
                }
                SessionEvent::Handoff {
                    meta,
                    first_kept_seq,
                    tokens_before,
                    tokens_after,
                    ..
                } => {
                    handoff_count += 1;
                    latest_handoff = Some(LatestHandoffSummary {
                        segment_id: meta.id.clone(),
                        title: meta.title.clone(),
                        first_kept_seq: *first_kept_seq,
                        tokens_before: *tokens_before,
                        tokens_after: *tokens_after,
                    });
                    if let Some(after) = tokens_after.filter(|&v| v > 0) {
                        latest_context_tokens = Some(after);
                        saw_prune_after_last_context = false;
                    }
                }
                SessionEvent::ToolResultPrune { pruned } => {
                    for item in pruned {
                        pruned_seqs.insert(item.target_seq);
                    }
                    saw_prune_after_last_context = true;
                }
                SessionEvent::BashExecution {
                    exclude_from_context,
                    ..
                } => {
                    bash_count += 1;
                    if *exclude_from_context {
                        bash_local_count += 1;
                    }
                }
                SessionEvent::Trace { .. }
                | SessionEvent::ActiveTools { .. }
                | SessionEvent::Selection { .. } => {}
            }
        }
    });

    let log_only_events = total_events.saturating_sub(surface_events);
    let title =
        non_empty_trimmed(header.title.as_deref()).unwrap_or(ui_text("（未命名）", "(untitled)"));
    let cwd =
        non_empty_trimmed(header.cwd.as_deref()).unwrap_or(ui_text("（未记录）", "(not recorded)"));
    let created_str = format_local_ms(
        header.created_at_ms,
        "%Y-%m-%d %H:%M",
        ui_text("未知", "unknown"),
    );
    let activity_str = format_relative_activity(header.updated_at_ms, now_ms);

    let mut lines = vec![
        ui_text("会话信息", "Session info").to_string(),
        String::new(),
        format!("ID       {}", header.id),
        ui_format!("标题     {title}", "Title    {title}"),
        ui_format!("工作区   {cwd}", "Project  {cwd}"),
        ui_format!(
            "创建     {created_str}  ·  最后活动 {activity_str}",
            "Created  {created_str}  ·  Last active {activity_str}"
        ),
    ];

    if let Some(parent_id) = header.parent_id.as_deref().filter(|s| !s.is_empty()) {
        let lineage = match header.fork_seq {
            Some(seq) => ui_format!(
                "分叉自 {} @ #{seq}",
                "forked from {} @ #{seq}",
                short_id(parent_id)
            ),
            None => ui_format!("分叉自 {}", "forked from {}", short_id(parent_id)),
        };
        lines.push(ui_format!("谱系     {lineage}", "Parent   {lineage}"));
    }

    lines.push(String::new());

    let storage = if persisted {
        match sessions_dir {
            Some(path) => {
                format!(
                    "JSONL · {}",
                    abbreviate_home_path(&path.display().to_string())
                )
            }
            None => ui_text("JSONL（已持久化）", "JSONL (saved)").to_string(),
        }
    } else {
        ui_text("仅内存（未持久化）", "in memory (not saved)").to_string()
    };
    lines.push(ui_format!("存储     {storage}", "Storage  {storage}"));
    lines.push(ui_format!(
        "事件     {total_events} 条（surface {surface_events} / log-only {log_only_events}）",
        "Events   {total_events} (surface {surface_events} / log-only {log_only_events})"
    ));
    lines.push(ui_format!(
        "对话     user {user_count}  ·  assistant {assistant_count}",
        "Chat     user {user_count}  ·  assistant {assistant_count}"
    ));

    let mut tool_parts = vec![if tool_error_count > 0 {
        format!("tool-result {tool_result_count}（err {tool_error_count}）")
    } else {
        format!("tool-result {tool_result_count}")
    }];
    if bash_count > 0 {
        tool_parts.push(if bash_local_count > 0 {
            ui_format!(
                "bash {bash_count}（本地 {bash_local_count}）",
                "bash {bash_count} (local {bash_local_count})"
            )
        } else {
            format!("bash {bash_count}")
        });
    }
    if !pruned_seqs.is_empty() {
        tool_parts.push(format!("prune {}", pruned_seqs.len()));
    }
    lines.push(ui_format!(
        "工具     {}",
        "Tools    {}",
        join_mid_dot(&tool_parts)
    ));

    const KNOWN_INJECTION_SOURCES: [(&str, &str); 5] = [
        ("agent-instructions", "instructions"),
        ("skill-catalog", "skill-catalog"),
        ("skill-invocation", "skill-invocation"),
        ("file-mentions", "file-mentions"),
        ("repeat-tool-reminder", "repeat-tool-reminder"),
    ];
    let mut inj_parts = Vec::new();
    for (raw_src, label) in KNOWN_INJECTION_SOURCES {
        if let Some(count) = injection_counts.remove(raw_src)
            && count > 0
        {
            inj_parts.push(format!("{label} {count}"));
        }
    }
    let mut extra_sources: Vec<(String, u64)> = injection_counts
        .into_iter()
        .filter(|&(_, c)| c > 0)
        .collect();
    extra_sources.sort_by(|a, b| a.0.cmp(&b.0));
    inj_parts.extend(
        extra_sources
            .into_iter()
            .map(|(src, count)| format!("{src} {count}")),
    );
    let inj_summary = if inj_parts.is_empty() {
        ui_text("无", "none").to_string()
    } else {
        inj_parts.join(" · ")
    };
    lines.push(ui_format!(
        "注入     {inj_summary}",
        "Injected {inj_summary}"
    ));

    if let Some(LatestHandoffSummary {
        segment_id: seg_id,
        title,
        first_kept_seq,
        tokens_before,
        tokens_after,
    }) = latest_handoff
    {
        let mut comp_parts = vec![
            ui_format!("{handoff_count} 段", "{handoff_count} segments"),
            format!("{seg_id} ({title})"),
            ui_format!(
                "最新保留自 #{first_kept_seq}",
                "kept since #{first_kept_seq}"
            ),
        ];
        match (tokens_before, tokens_after) {
            (Some(before), Some(after)) => comp_parts.push(ui_format!(
                "最近 {} → {}",
                "last {} -> {}",
                format_tokens(before),
                format_tokens(after)
            )),
            (Some(before), None) => {
                comp_parts.push(ui_format!("交接前 {}", "before {}", format_tokens(before)))
            }
            _ => {}
        }
        lines.push(ui_format!(
            "交接     {}",
            "Handoff  {}",
            comp_parts.join(" · ")
        ));
    }

    let prompt_total = total_usage.prompt_tokens();
    let cache_read = total_usage.cache_read_tokens.unwrap_or(0);
    let cache_write = total_usage.cache_write_tokens.unwrap_or(0);
    let cache_str = match (cache_read, cache_write) {
        (0, 0) => String::new(),
        (cr, 0) => format!("（cache {}）", format_tokens(cr)),
        (0, cw) => ui_format!("（cache {} 写）", " (cache {} written)", format_tokens(cw)),
        (cr, cw) => ui_format!(
            "（cache {} 读 / {} 写）",
            " (cache {} read / {} written)",
            format_tokens(cr),
            format_tokens(cw)
        ),
    };
    lines.push(ui_format!(
        "Token    累计 ↑{}{}↓{}",
        "Tokens   total in {}{} out {}",
        format_tokens(prompt_total),
        if cache_str.is_empty() {
            " "
        } else {
            &cache_str
        },
        format_tokens(total_usage.output_tokens),
    ));

    if let Some(rate) = total_usage.cache_hit_rate {
        let reuse = total_usage
            .history_reuse_rate
            .map_or_else(|| "—".to_owned(), |pct| format!("{pct}%"));
        lines.push(ui_format!(
            "缓存命中 {}% · 历史复用 {}",
            "Cache hit {}% · history reuse {}",
            rate,
            reuse
        ));
        if total_usage.cache_missed_tokens > 0 {
            lines.push(ui_format!(
                "预计重复计费 {} tokens（{} 次，模型变化 {} 次）",
                "Estimated re-billed {} tokens ({} misses, {} model changes)",
                total_usage.cache_missed_tokens,
                total_usage.cache_miss_count,
                total_usage.cache_model_switch_misses
            ));
        }
    }
    let window = context_window.max(1);
    let effective_measured = if saw_prune_after_last_context {
        last_prompt_tokens.or(latest_context_tokens)
    } else {
        latest_context_tokens.or(last_prompt_tokens)
    };
    let (prefix, tokens) = if let Some(measured) = effective_measured {
        ("", measured)
    } else if surface_events == 0 {
        ("", 0)
    } else {
        (
            "~",
            context_breakdown
                .system_tokens
                .saturating_add(context_breakdown.user_tokens)
                .saturating_add(context_breakdown.assistant_tokens)
                .saturating_add(context_breakdown.reasoning_tokens)
                .saturating_add(context_breakdown.tool_tokens),
        )
    };
    let pct = (tokens as f64 / window as f64) * 100.0;
    lines.push(ui_format!(
        "上下文   {prefix}{} / {}（{pct:.1}%）",
        "Context  {prefix}{} / {} ({pct:.1}%)",
        format_tokens(tokens),
        format_context_window(window)
    ));

    lines.join("\n")
}

/// 将持久化会话日志投影为纯前端可重放的 `SessionViewData`（含 `!` 与 `!!` 本地命令记录）。
pub fn project_session_view(
    session: &Session,
    finish_notice: impl Into<String>,
) -> SessionViewData {
    let header = session.header();
    let mut total_usage = TokenUsage::default();
    let mut saw_usage = false;
    let mut last_prompt_tokens: Option<u64> = None;
    let mut items = Vec::new();
    let selection = session.with_all_entries(|entries| {
        let mut selection_event = None;
        for entry in entries {
            match &entry.event {
                SessionEvent::User { text, images, .. } => {
                    let display = if !images.is_empty() && !text.contains("[Image #") {
                        if text.is_empty() {
                            ui_format!("[图片 {} 张]", "[Images: {}]", images.len())
                        } else {
                            ui_format!("[图片 {} 张]\n{text}", "[Images: {}]\n{text}", images.len())
                        }
                    } else {
                        text.clone()
                    };
                    items.push(SessionReplayItem::User { text: display });
                }
                SessionEvent::ContextNotice {
                    source,
                    text,
                    images,
                } => {
                    let display = if !images.is_empty() && text.is_empty() {
                        format!("<attached-image count=\"{}\" />", images.len())
                    } else {
                        text.clone()
                    };
                    items.push(SessionReplayItem::ContextNotice {
                        source: source.clone(),
                        text: display,
                    });
                }
                SessionEvent::Handoff {
                    meta,
                    summary,
                    first_kept_seq,
                    tokens_after,
                    ..
                } => {
                    if let Some(after) = tokens_after.filter(|&v| v > 0) {
                        last_prompt_tokens = Some(after);
                    }
                    items.push(SessionReplayItem::Handoff {
                        segment_id: meta.id.clone(),
                        title: meta.title.clone(),
                        tags: meta.tags.clone(),
                        summary: summary.clone(),
                        first_kept_seq: *first_kept_seq,
                    });
                }
                SessionEvent::Assistant { blocks, usage, .. } => {
                    if let Some(u) = usage {
                        saw_usage = true;
                        total_usage.accumulate(u);
                        let prompt = u.prompt_tokens();
                        if prompt > 0 {
                            last_prompt_tokens = Some(prompt);
                        }
                    }
                    items.push(SessionReplayItem::Assistant {
                        blocks: blocks.clone(),
                    });
                }
                SessionEvent::ToolResult {
                    tool_call_id,
                    content,
                    is_error,
                    ..
                } => items.push(SessionReplayItem::ToolResult {
                    tool_call_id: tool_call_id.clone(),
                    content: content.clone(),
                    is_error: *is_error,
                }),
                SessionEvent::BashExecution {
                    command,
                    output,
                    exit_code,
                    cancelled,
                    exclude_from_context,
                } => items.push(SessionReplayItem::BashExecution {
                    command: command.clone(),
                    output: output.clone(),
                    exit_code: *exit_code,
                    cancelled: *cancelled,
                    exclude_from_context: *exclude_from_context,
                }),
                SessionEvent::Trace { detail } => match detail {
                    SessionTraceEvent::TurnNotice { severity, text, .. } => {
                        let level = match severity {
                            TraceSeverity::Info => NoticeLevel::Info,
                            TraceSeverity::Warn => NoticeLevel::Warn,
                            TraceSeverity::Error => NoticeLevel::Error,
                        };
                        items.push(SessionReplayItem::Notice {
                            level,
                            text: text.clone(),
                        });
                    }
                    SessionTraceEvent::TurnEnd { reason, .. } if reason == "truncated" => {
                        items.push(SessionReplayItem::Notice {
                            level: NoticeLevel::Warn,
                            text: ui_text(
                                "输出因达到 max_tokens 上限被截断，回复可能不完整",
                                "Response truncated at max_tokens",
                            )
                            .to_string(),
                        });
                    }
                    _ => {}
                },
                SessionEvent::ActiveTools { .. } => (),
                event @ SessionEvent::Selection { .. } => selection_event = Some(event),
                SessionEvent::ToolResultPrune { .. } => {}
            }
        }
        selection_event
            .and_then(SessionEvent::as_selection)
            .map(to_ui_selection)
    });
    if saw_usage {
        total_usage.total_tokens = Some(total_usage.grand_total());
    }
    SessionViewData {
        session_id: session.id.clone(),
        session_title: header.title,
        items,
        finish_notice: finish_notice.into(),
        selection,
        total_usage,
        last_prompt_tokens,
    }
}

/// 生成恢复会话的重放视图。
pub fn project_resume_view(session: &Session) -> SessionViewData {
    let header = session.header();
    let title_suffix = header
        .title
        .as_deref()
        .map(|t| format!(" · {t}"))
        .unwrap_or_default();
    let finish_notice = ui_format!(
        "已恢复历史会话 `{}`{}（共 {} 条表面事件）",
        "Resumed session `{}`{} ({} visible events)",
        short_id(&session.id),
        title_suffix,
        header.surface_count,
    );
    project_session_view(session, finish_notice)
}

/// 生成分叉会话的重放视图。
pub fn project_fork_view(session: &Session, from_seq: u64) -> SessionViewData {
    let finish_notice = ui_format!(
        "🌿 已从事件 #{from_seq} 分叉至新会话 `{}`",
        "Forked event #{from_seq} into session `{}`",
        short_id(&session.id),
    );
    project_session_view(session, finish_notice)
}

fn tree_block_chars(block: &ContentBlock) -> Option<impl Iterator<Item = char> + '_> {
    let (text, call) = match block {
        ContentBlock::Text { text } => {
            let text = text.trim_start();
            if text.is_empty() {
                return None;
            }
            (text, false)
        }
        ContentBlock::ToolCall { name, .. } => (name.as_str(), true),
        ContentBlock::Reasoning { .. } => return None,
    };
    // Look ahead only when the display reaches whitespace. Preserve internal whitespace verbatim.
    let mut next_word = 0;
    let body = text
        .char_indices()
        .take_while(move |&(pos, ch)| {
            if call || !ch.is_whitespace() || pos < next_word {
                return true;
            }
            let rest = text[pos..].trim_start();
            next_word = text.len() - rest.len();
            !rest.is_empty()
        })
        .map(|(_, ch)| ch);
    Some(
        (if call { "[call:" } else { "" })
            .chars()
            .chain(body)
            .chain(call.then_some(']')),
    )
}

/// 将持久化会话日志投影为 `/tree` 覆盖层条目列表（保留 `!` 与 `!!` 归属标识）。
pub fn project_session_tree(session: &Session) -> Vec<SessionTreeEntry> {
    session.with_all_entries(|entries| {
        entries
            .iter()
            .filter_map(|entry| {
                let row = |kind_tag: &str, summary: String, depth: usize, can_fork: bool| {
                    SessionTreeEntry {
                        seq: entry.seq,
                        kind_tag: kind_tag.to_string(),
                        summary,
                        depth,
                        can_fork,
                    }
                };
                match &entry.event {
                    SessionEvent::User { text, images, .. } => {
                        let summary = if images.is_empty() {
                            truncate_display(text, 64)
                        } else {
                            ui_format!(
                                "[图×{}] {}",
                                "[Images: {}] {}",
                                images.len(),
                                truncate_display(text, 64)
                            )
                        };
                        Some(row("USER", summary, 0, true))
                    }
                    SessionEvent::ContextNotice { source, text, .. } => Some(row(
                        "CTX ",
                        format!("[{source}] {}", truncate_display(text, 60)),
                        1,
                        false,
                    )),
                    SessionEvent::Assistant { blocks, .. } => {
                        let chars = blocks
                            .iter()
                            .filter_map(tree_block_chars)
                            .enumerate()
                            .flat_map(|(i, body)| (i > 0).then_some(' ').into_iter().chain(body));
                        let summary = truncate_display_chars(chars, 72);
                        let summary = if summary.is_empty() {
                            "(empty assistant turn)".to_string()
                        } else {
                            summary
                        };
                        Some(row("ASST", summary, 1, true))
                    }
                    SessionEvent::ToolResult {
                        name,
                        content,
                        is_error,
                        ..
                    } => Some(row(
                        if *is_error { "ERR " } else { "TOOL" },
                        format!("{name}: {}", truncate_display(content, 60)),
                        1,
                        true,
                    )),
                    SessionEvent::Handoff { meta, summary, .. } => Some(row(
                        "SEAL",
                        format!(
                            "[{}] {} · {}",
                            meta.id,
                            meta.title,
                            truncate_display(summary, 48)
                        ),
                        0,
                        false,
                    )),
                    SessionEvent::BashExecution {
                        command,
                        exit_code,
                        cancelled,
                        exclude_from_context,
                        ..
                    } => {
                        let (kind_tag, prefix) = if *exclude_from_context {
                            ("BASH!!", "!!")
                        } else {
                            ("BASH! ", "!")
                        };
                        let status_hint = if *cancelled {
                            ui_text("[取消] ", "[cancelled] ")
                        } else if exit_code.is_some_and(|code| code != 0) {
                            ui_text("[失败] ", "[failed] ")
                        } else {
                            ""
                        };
                        Some(row(
                            kind_tag,
                            format!("{prefix} {status_hint}{}", truncate_display(command, 60)),
                            0,
                            true,
                        ))
                    }
                    SessionEvent::ToolResultPrune { .. }
                    | SessionEvent::ActiveTools { .. }
                    | SessionEvent::Selection { .. }
                    | SessionEvent::Trace { .. } => None,
                }
            })
            .collect()
    })
}

fn format_cwd_tail(raw: Option<&str>) -> String {
    let Some(cwd) = non_empty_trimmed(raw) else {
        return "-".to_string();
    };
    let segs: Vec<&str> = cwd.split(['/', '\\']).filter(|s| !s.is_empty()).collect();
    match segs.len() {
        0 => cwd.to_string(),
        1 => segs[0].to_string(),
        n => {
            let two = format!("{}/{}", segs[n - 2], segs[n - 1]);
            if two.chars().count() <= 20 {
                two
            } else {
                segs[n - 1].to_string()
            }
        }
    }
}

/// 仅通过 `list_headers` 轻量查询非空历史会话列表用于 `/resume` 选择器（不加载事件日志）。
pub fn collect_session_picker_items(sessions: &SessionStore) -> Vec<SessionPickerItem> {
    sessions
        .list_headers(&SessionListQuery {
            cwd: None,
            limit: Some(100),
        })
        .unwrap_or_default()
        .into_iter()
        .filter(|h| h.event_count > 0)
        .map(|h| {
            let title = non_empty_trimmed(h.title.as_deref())
                .map(ToString::to_string)
                .unwrap_or_else(|| ui_format!("(无标题 #{})", "(untitled #{})", short_id(&h.id)));
            SessionPickerItem {
                title,
                cwd_tail: format_cwd_tail(h.cwd.as_deref()),
                event_count: h.event_count,
                updated_at: format_local_ms(h.updated_at_ms, "%m-%d %H:%M", "-"),
                session_id: h.id,
            }
        })
        .collect()
}
