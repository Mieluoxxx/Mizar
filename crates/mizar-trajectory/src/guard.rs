//! 步级重复工具调用与空转守卫。
//!
//! 挂载在 `agent/post-tools` 串行钩子上（`priority = 20`，位于 `mizar-handoff` 默认 `0` 之后）：
//! - 在单步所有工具批次落盘完毕后再统一判定，避免把 `ContextNotice` 插在并行 `ToolResult` 中间
//! - 按优先级检测三类确定性空转信号：同类报错连击（`SameErrorFamily`）> 精确重复调用（`ExactActionRepeat`）> 步级 `A -> B -> A -> B` 振荡循环（`AbabActionCycle`）
//! - 支持 `*` 通配符 `include` / `exclude`（被排除的工具及 `skip_repeat_count` 标记对空转状态透明）
//! - 单步内若已发生 `handoff` 封段换窗，自动清空旧连击状态并跳过提醒
//! - 新一轮用户输入（`agent/turn-start`）自动清零本轮状态与提醒配额

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use cordis::{
    BoxError, BoxFuture, Cleanup, Context, EventOptions, Plugin, ValidationError, ValidationIssue,
};
use mizar_agent_loop::{
    AgentPostToolsEvent, AgentTurnStartEvent, EVENT_AGENT_POST_TOOLS, EVENT_AGENT_TURN_START,
    StepToolOutcome,
};
use mizar_session::SessionEvent;
use mizar_trajectory_core::{canonicalize_args_str, preview_chars, wildcard_matches};

pub const EVENT_GUARD_REPEAT: &str = "guard/repeat-tool";
pub const REPEAT_REMINDER_SOURCE: &str = "repeat-tool-reminder";

const GUARD_POST_TOOLS_PRIORITY: i32 = 20;
const ABAB_WINDOW_LEN: usize = 4;
const ERROR_FAMILY_MAX_CHARS: usize = 120;

const REMINDER_GUARDRAILS: &str = "Repetition or repeated errors alone do not establish that the task is complete or impossible. \
This is a temporary runtime reminder for the current turn only, not a user preference or durable rule; \
do not save or generalize it into memory, skills, or persistent instruction files.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardSignalKind {
    /// 同一工具连续触发同类归一化错误。
    SameErrorFamily,
    /// 同一工具以规范化相同参数连续重复调用。
    ExactActionRepeat,
    /// 最近 4 步整步工具动作批呈现 `A -> B -> A -> B`（`A != B`）振荡循环。
    AbabActionCycle,
}

#[derive(Debug, Clone)]
pub struct GuardRepeatEvent {
    pub session_id: String,
    pub turn: u64,
    pub step: usize,
    pub kind: GuardSignalKind,
    pub tool_name: String,
    pub count: usize,
    pub detail: String,
    pub reminded: bool,
}

#[derive(Debug, Clone)]
pub struct RepeatGuardConfig {
    /// 精确重复与同类报错的触发阈值（默认 `3`，必须 >= 2）。
    pub repeat_threshold: usize,
    /// 触发提醒后进入的步数冷却（默认 `4`；0 表示不冷却）。
    pub cooldown_steps: usize,
    /// 单个 Turn 内最多向模型注入提醒的次数（默认 `2`）。
    pub max_reminders_per_turn: usize,
    /// 仅跟踪匹配这些通配符的工具；为空表示跟踪全部工具。
    pub include: Vec<String>,
    /// 排除这些工具（对空转检测透明：既不计数也不打断）。
    pub exclude: Vec<String>,
    /// 提醒与事件中参数/详情预览的最大字符数（默认 `500`）。
    pub arguments_preview_chars: usize,
    /// 达到阈值时是否向会话追加 `<system-reminder>`（默认 `true`）。
    pub inject_reminder: bool,
}

impl Default for RepeatGuardConfig {
    fn default() -> Self {
        Self {
            repeat_threshold: 3,
            cooldown_steps: 4,
            max_reminders_per_turn: 2,
            include: Vec::new(),
            exclude: Vec::new(),
            arguments_preview_chars: 500,
            inject_reminder: true,
        }
    }
}

#[derive(Default)]
struct TurnGuardState {
    action_streaks: HashMap<(String, String), usize>,
    error_streaks: HashMap<(String, String), usize>,
    recent_batches: VecDeque<BatchEntry>,
    reminders_in_turn: usize,
    last_reminded_step: Option<usize>,
    last_emitted_step: Option<usize>,
}

struct BatchEntry {
    key: String,
    label: String,
}

struct SignalCandidate {
    kind: GuardSignalKind,
    tool_name: String,
    count: usize,
    detail: String,
}

fn normalize_error_family(summary: Option<&str>) -> String {
    let raw_line = summary
        .and_then(|text| text.lines().map(str::trim).find(|line| !line.is_empty()))
        .unwrap_or("error");

    let mut out = String::with_capacity(raw_line.len().min(ERROR_FAMILY_MAX_CHARS));
    let mut in_digits = false;
    let mut prev_space = false;
    let mut chars_written = 0usize;

    for ch in raw_line.chars() {
        if chars_written >= ERROR_FAMILY_MAX_CHARS {
            break;
        }
        if ch.is_ascii_digit() {
            if !in_digits {
                out.push('#');
                chars_written += 1;
                in_digits = true;
                prev_space = false;
            }
            continue;
        }
        in_digits = false;
        if ch.is_whitespace() {
            if !prev_space && !out.is_empty() {
                out.push(' ');
                chars_written += 1;
                prev_space = true;
            }
            continue;
        }
        prev_space = false;
        out.push(ch);
        chars_written += 1;
    }

    let trimmed = out.trim();
    if trimmed.is_empty() {
        "error".to_string()
    } else {
        trimmed.to_string()
    }
}

fn render_reminder(candidate: &SignalCandidate, preview_cap: usize) -> String {
    let detail = preview_chars(&candidate.detail, preview_cap);
    let body = match candidate.kind {
        GuardSignalKind::SameErrorFamily => format!(
            "[runaway guard] Tool `{}` has failed with the same error family {} times in a row:\n- error: {}\n\
             Do not retry the same route unchanged. Diagnose the root cause, change one controlled variable or switch strategy, or report the concrete blocker.",
            candidate.tool_name, candidate.count, detail
        ),
        GuardSignalKind::ExactActionRepeat => format!(
            "[runaway guard] Tool `{}` has been called {} times consecutively with identical arguments:\n- arguments: {}\n\
             Do not repeat this call unchanged. Inspect the latest result already in context and choose a different action, different arguments, or report the concrete blocker.",
            candidate.tool_name, candidate.count, detail
        ),
        GuardSignalKind::AbabActionCycle => format!(
            "[runaway guard] Detected an alternating A -> B -> A -> B tool loop across the last {} steps:\n- cycle: {}\n\
             Stop alternating between the same two actions without new evidence. Inspect what you already gathered, change strategy with a concrete expected state change, or report the blocker.",
            candidate.count, detail
        ),
    };
    format!("<system-reminder>\n{body}\n{REMINDER_GUARDRAILS}\n</system-reminder>")
}

fn observe_step(
    state: &mut TurnGuardState,
    outcomes: &[StepToolOutcome],
    include: &[String],
    exclude: &[String],
    repeat_threshold: usize,
) -> Option<SignalCandidate> {
    let mut tracked_calls: Vec<(&StepToolOutcome, String)> = Vec::new();
    for outcome in outcomes {
        if outcome.skip_repeat_count {
            continue;
        }
        let tracked = (include.is_empty()
            || include.iter().any(|p| wildcard_matches(p, &outcome.name)))
            && !exclude.iter().any(|p| wildcard_matches(p, &outcome.name));
        if tracked {
            let canonical_args = canonicalize_args_str(&outcome.arguments);
            tracked_calls.push((outcome, canonical_args));
        }
    }

    if tracked_calls.is_empty() {
        return None;
    }

    // 1. 同类报错连击：若同一步内同一工具既有成功又有报错，不把该工具计入持续报错连击。
    let succeeded_tools: HashSet<&str> = tracked_calls
        .iter()
        .filter(|(o, _)| !o.is_error)
        .map(|(o, _)| o.name.as_str())
        .collect();
    let mut step_error_counts: HashMap<(String, String), usize> = HashMap::new();
    for (outcome, _) in &tracked_calls {
        if outcome.is_error && !succeeded_tools.contains(outcome.name.as_str()) {
            let family = normalize_error_family(outcome.error_summary.as_deref());
            *step_error_counts
                .entry((outcome.name.clone(), family))
                .or_insert(0) += 1;
        }
    }
    let mut next_error_streaks = HashMap::with_capacity(step_error_counts.len());
    let mut best_error: Option<SignalCandidate> = None;
    for (key, step_count) in step_error_counts {
        let total = state.error_streaks.get(&key).copied().unwrap_or(0) + step_count;
        next_error_streaks.insert(key.clone(), total);
        if total >= repeat_threshold && best_error.as_ref().is_none_or(|best| total > best.count) {
            best_error = Some(SignalCandidate {
                kind: GuardSignalKind::SameErrorFamily,
                tool_name: key.0,
                count: total,
                detail: key.1,
            });
        }
    }
    state.error_streaks = next_error_streaks;

    // 2. 精确重复调用：按 `(tool_name, canonical_args)` 跨步与同步内累计，本步未出现的链自然清零。
    let mut step_action_counts: HashMap<(String, String), usize> = HashMap::new();
    for (outcome, canonical_args) in &tracked_calls {
        *step_action_counts
            .entry((outcome.name.clone(), canonical_args.clone()))
            .or_insert(0) += 1;
    }
    let mut next_action_streaks = HashMap::with_capacity(step_action_counts.len());
    let mut best_action: Option<SignalCandidate> = None;
    for (key, step_count) in step_action_counts {
        let total = state.action_streaks.get(&key).copied().unwrap_or(0) + step_count;
        next_action_streaks.insert(key.clone(), total);
        if total >= repeat_threshold && best_action.as_ref().is_none_or(|best| total > best.count) {
            best_action = Some(SignalCandidate {
                kind: GuardSignalKind::ExactActionRepeat,
                tool_name: key.0,
                count: total,
                detail: key.1,
            });
        }
    }
    state.action_streaks = next_action_streaks;

    // 3. 步级 A -> B -> A -> B 振荡循环：按排序后的整步动作批指纹判定。
    let mut batch_parts: Vec<String> = tracked_calls
        .iter()
        .map(|(o, args)| format!("{}:{args}", o.name))
        .collect();
    batch_parts.sort_unstable();
    let batch_key = batch_parts.join("\u{1f}");
    let mut batch_labels: Vec<String> = tracked_calls
        .iter()
        .map(|(o, args)| format!("{}({})", o.name, preview_chars(args, 80)))
        .collect();
    batch_labels.sort_unstable();
    let batch_label = batch_labels.join(" + ");

    state.recent_batches.push_back(BatchEntry {
        key: batch_key,
        label: batch_label,
    });
    while state.recent_batches.len() > ABAB_WINDOW_LEN {
        state.recent_batches.pop_front();
    }

    let abab = if state.recent_batches.len() == ABAB_WINDOW_LEN {
        let a = &state.recent_batches[0];
        let b = &state.recent_batches[1];
        let c = &state.recent_batches[2];
        let d = &state.recent_batches[3];
        if a.key != b.key && a.key == c.key && b.key == d.key {
            let tool_name = tracked_calls[0].0.name.clone();
            Some(SignalCandidate {
                kind: GuardSignalKind::AbabActionCycle,
                tool_name,
                count: ABAB_WINDOW_LEN,
                detail: format!("{} <-> {}", a.label, b.label),
            })
        } else {
            None
        }
    } else {
        None
    };

    best_error.or(best_action).or(abab)
}

#[derive(Default, Clone, Copy)]
pub struct RepeatToolGuardPlugin;

impl Plugin for RepeatToolGuardPlugin {
    type Config = RepeatGuardConfig;

    fn name(&self) -> Option<&str> {
        Some("repeat-tool-guard")
    }

    fn validate(&self, config: &Self::Config) -> Result<(), ValidationError> {
        let mut issues = Vec::new();
        if config.repeat_threshold < 2 {
            issues.push(
                ValidationIssue::new(format!(
                    "repeat-tool-guard: invalid repeat_threshold {} — must be >= 2",
                    config.repeat_threshold
                ))
                .at(["repeatThreshold"]),
            );
        }
        if config.arguments_preview_chars < 1 {
            issues.push(
                ValidationIssue::new("repeat-tool-guard: `arguments_preview_chars` must be >= 1")
                    .at(["argumentsPreviewChars"]),
            );
        }
        if issues.is_empty() {
            Ok(())
        } else {
            Err(ValidationError::new(issues))
        }
    }

    fn apply(
        &self,
        ctx: Context,
        config: Self::Config,
    ) -> BoxFuture<'static, Result<Option<Cleanup>, BoxError>> {
        Box::pin(async move {
            let repeat_threshold = config.repeat_threshold;
            let cooldown_steps = config.cooldown_steps;
            let max_reminders_per_turn = config.max_reminders_per_turn;
            let include: Arc<[String]> = config.include.into();
            let exclude: Arc<[String]> = config.exclude.into();
            let preview_cap = config.arguments_preview_chars;
            let inject_reminder = config.inject_reminder;

            let states: Arc<Mutex<HashMap<String, TurnGuardState>>> =
                Arc::new(Mutex::new(HashMap::new()));

            let states_post = Arc::clone(&states);
            let ctx_post = ctx.clone();
            ctx.on_serial_with::<AgentPostToolsEvent, (), _, _>(
                EVENT_AGENT_POST_TOOLS,
                move |ev: AgentPostToolsEvent| {
                    let states = Arc::clone(&states_post);
                    let ctx = ctx_post.clone();
                    let include = Arc::clone(&include);
                    let exclude = Arc::clone(&exclude);

                    async move {
                        if ev.outcomes.is_empty() {
                            return None;
                        }

                        // 本步刚完成 handoff 封段换窗时清空旧连击，不把旧窗口提醒漏到新窗口。
                        let sealed_by_handoff = ev.session.with_visible_entries(|entries| {
                            matches!(
                                entries.last().map(|e| &e.event),
                                Some(SessionEvent::Handoff { .. })
                            )
                        });
                        if sealed_by_handoff {
                            states.lock().unwrap().remove(&ev.session.id);
                            return None;
                        }

                        let decision = {
                            let mut map = states.lock().unwrap();
                            let state = map.entry(ev.session.id.clone()).or_default();
                            let candidate = observe_step(
                                state,
                                &ev.outcomes,
                                &include,
                                &exclude,
                                repeat_threshold,
                            )?;

                            let can_remind = inject_reminder
                                && state.reminders_in_turn < max_reminders_per_turn
                                && state.last_reminded_step.is_none_or(|prev| {
                                    ev.step.saturating_sub(prev) >= cooldown_steps
                                });

                            if can_remind {
                                state.reminders_in_turn += 1;
                                state.last_reminded_step = Some(ev.step);
                                state.last_emitted_step = Some(ev.step);
                                Some((candidate, true))
                            } else {
                                let emit_gap = cooldown_steps.max(1);
                                let can_emit = state
                                    .last_emitted_step
                                    .is_none_or(|prev| ev.step.saturating_sub(prev) >= emit_gap);
                                if can_emit {
                                    state.last_emitted_step = Some(ev.step);
                                    Some((candidate, false))
                                } else {
                                    None
                                }
                            }
                        };

                        if let Some((candidate, reminded)) = decision {
                            if reminded {
                                let text = render_reminder(&candidate, preview_cap);
                                ev.session.append(SessionEvent::context_notice(
                                    REPEAT_REMINDER_SOURCE,
                                    text,
                                ));
                            }
                            ctx.emit(
                                EVENT_GUARD_REPEAT,
                                GuardRepeatEvent {
                                    session_id: ev.session.id.clone(),
                                    turn: ev.turn,
                                    step: ev.step,
                                    kind: candidate.kind,
                                    tool_name: candidate.tool_name,
                                    count: candidate.count,
                                    detail: candidate.detail,
                                    reminded,
                                },
                            );
                        }

                        None
                    }
                },
                EventOptions {
                    priority: GUARD_POST_TOOLS_PRIORITY,
                    ..Default::default()
                },
            )?;

            let states_unload = Arc::clone(&states);
            ctx.on(
                mizar_session::EVENT_SESSION_UNLOADED,
                move |ev: &mizar_session::SessionUnloadedPayload| {
                    states_unload.lock().unwrap().remove(&ev.session_id);
                },
            )?;

            // 用户新一轮提问开始时重置状态，跨轮次的合理复查不当作空转。
            let states_reset = states;
            ctx.on(EVENT_AGENT_TURN_START, move |ev: &AgentTurnStartEvent| {
                states_reset.lock().unwrap().remove(&ev.session.id);
            })?;

            Ok(None)
        })
    }
}
