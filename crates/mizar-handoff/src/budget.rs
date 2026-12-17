//! 上下文预算公式、CJK/代码混合 token 估算与真实 `TokenUsage` 锚点校准。
//!
//! 统一基于模型真实可用窗口（`context_window - reserved_output`）与可选 `max_context_tokens`
//! 推导触发阈值，并以固定的 `keep_recent_tokens`（小窗自动钳位）切分保留尾部；
//! 实测校准锚点使用 `u.prompt_tokens()`（已含 `cache_read` 与 `cache_write`）。

use std::collections::HashMap;

use mizar_llm::{ContentBlock, ImageAttachment, Message};
use mizar_session::{Session, SessionEntry, SessionEvent};

use crate::HandoffConfig;

/// 根据模型窗口与配置推导出的单次上下文预算阈值表。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextBudget {
    pub context_window: u64,
    pub reserved_output: u64,
    pub usable_tokens: u64,
    pub effective_window: u64,
    /// 软提醒水位（默认 75%）。
    pub trigger_tokens: u64,
    /// 强制交接水位（默认 90%）。
    pub hard_trigger_tokens: u64,
}

pub fn compute_budget(
    context_window: u64,
    max_output: Option<u32>,
    config: &HandoffConfig,
) -> ContextBudget {
    let window = context_window.max(4_096);
    let declared_out = u64::from(max_output.unwrap_or(16_384));
    let reserved_output = declared_out.min(131_072).min(window / 2);
    let usable_tokens = window.saturating_sub(reserved_output).max(2_048);
    let effective_window = config
        .max_context_tokens
        .filter(|&cap| cap > 0)
        .map_or(usable_tokens, |cap| usable_tokens.min(cap).max(2_048));

    let soft_ratio = config.soft_trigger_ratio.clamp(0.20, 0.90);
    let hard_ratio = config
        .hard_trigger_ratio
        .clamp((soft_ratio + 0.05).min(0.95), 0.96);
    let trigger_tokens = (((effective_window as f64) * soft_ratio).floor() as u64).max(1_024);
    let hard_trigger_tokens = (((effective_window as f64) * hard_ratio).floor() as u64)
        .max(trigger_tokens.saturating_add(512));

    ContextBudget {
        context_window: window,
        reserved_output,
        usable_tokens,
        effective_window,
        trigger_tokens,
        hard_trigger_tokens,
    }
}

/// 兼顾中文/非 ASCII 字符与英文代码的轻量 token 估算：
/// - 每个非 ASCII 字符约计 1 token（中文单字在常见 tokenizer 中约 0.7~1.3 tok）
/// - ASCII 字节按 `bytes / 4` 估算。
pub fn estimate_text_tokens(text: &str) -> u64 {
    if text.is_empty() {
        return 0;
    }
    let mut non_ascii_chars = 0u64;
    let mut ascii_bytes = 0u64;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii_bytes += 1;
        } else {
            non_ascii_chars += 1;
        }
    }
    non_ascii_chars + ascii_bytes.div_ceil(4)
}

/// 估算单张图片占据的上下文 token（按像素面积近似，不直接将 base64 字符长度除以 4）。
pub fn estimate_image_tokens(image: &ImageAttachment) -> u64 {
    match (image.width, image.height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => {
            ((u64::from(w) * u64::from(h)).div_ceil(750)).max(85)
        }
        _ => (image.data.len() as u64 / 512).max(1_024),
    }
}

pub fn estimate_message_tokens(msg: &Message) -> u64 {
    let base = 8u64;
    match msg {
        Message::System { content } => base + estimate_text_tokens(content),
        Message::User { content, images } => {
            let img_tokens: u64 = images.iter().map(estimate_image_tokens).sum();
            base + estimate_text_tokens(content) + img_tokens
        }
        Message::Assistant { blocks, .. } => {
            let mut sum = base;
            for b in blocks {
                match b {
                    ContentBlock::Text { text } | ContentBlock::Reasoning { text } => {
                        sum += estimate_text_tokens(text);
                    }
                    ContentBlock::ToolCall {
                        name, arguments, ..
                    } => {
                        sum += 12 + estimate_text_tokens(name) + estimate_text_tokens(arguments);
                    }
                }
            }
            sum
        }
        Message::Tool {
            content, images, ..
        } => base + 8 + estimate_tool_output_tokens(content, images),
    }
}

pub fn estimate_entry_tokens(entry: &SessionEntry) -> u64 {
    let base = 8u64;
    match &entry.event {
        SessionEvent::User { text, images, .. }
        | SessionEvent::ContextNotice { text, images, .. } => {
            let img_tokens: u64 = images.iter().map(estimate_image_tokens).sum();
            base + estimate_text_tokens(text) + img_tokens
        }
        SessionEvent::Assistant { blocks, .. } => {
            let mut sum = base;
            for b in blocks {
                match b {
                    ContentBlock::Text { text } => sum += estimate_text_tokens(text),
                    // 推理块在多协议中通常不重放或仅占极小开销；保守按 1/4 计入避免低估
                    ContentBlock::Reasoning { text } => sum += estimate_text_tokens(text) / 4,
                    ContentBlock::ToolCall {
                        name, arguments, ..
                    } => {
                        sum += 12 + estimate_text_tokens(name) + estimate_text_tokens(arguments);
                    }
                }
            }
            sum
        }
        SessionEvent::ToolResult {
            content, images, ..
        } => base + 8 + estimate_tool_output_tokens(content, images),
        SessionEvent::Handoff {
            meta,
            summary,
            next_step,
            digest,
            ..
        } => {
            let rendered = mizar_session::render_handoff_message(
                meta,
                summary,
                next_step.as_deref(),
                digest,
                std::slice::from_ref(meta),
            );
            base + estimate_text_tokens(&rendered)
        }
        SessionEvent::BashExecution {
            command,
            output,
            exclude_from_context,
            ..
        } => {
            if *exclude_from_context {
                0
            } else {
                base + estimate_text_tokens(command) + estimate_text_tokens(output)
            }
        }
        SessionEvent::ToolResultPrune { .. }
        | SessionEvent::ActiveTools { .. }
        | SessionEvent::Selection { .. }
        | SessionEvent::Trace { .. } => 0,
    }
}

pub(crate) fn estimate_tool_output_tokens(content: &str, images: &[ImageAttachment]) -> u64 {
    estimate_text_tokens(content) + images.iter().map(estimate_image_tokens).sum::<u64>()
}

/// 剪枝后模型只收到替换文本，因此旧附件不再占用预算。
pub fn estimate_entry_tokens_with_pruned(
    entry: &SessionEntry,
    pruned_map: &HashMap<u64, String>,
) -> u64 {
    if let SessionEvent::ToolResult { .. } = &entry.event
        && let Some(notice) = pruned_map.get(&entry.seq)
    {
        return 8 + 8 + estimate_text_tokens(notice);
    }
    estimate_entry_tokens(entry)
}

/// 估算当前会话发往模型的总上下文 token 数：
/// 若最新一次边界变更之后存在有效的实测 `Assistant.usage.prompt_tokens()`，
/// 则以该实测值（含 `cache_read` + `cache_write`）作为锚点，加上锚点之后新增条目的增量估算；
/// 否则全量按估算值求和。
pub fn estimate_session_context_tokens(
    session: &Session,
    system_prompt_text: &str,
    tools_schema_chars: usize,
) -> u64 {
    estimate_with_overhead(session, || {
        estimate_text_tokens(system_prompt_text) + (tools_schema_chars as u64).div_ceil(4)
    })
}

pub(crate) fn estimate_with_overhead(session: &Session, overhead: impl FnOnce() -> u64) -> u64 {
    let history = || {
        session.with_visible_projection(|log, visible, pruned, mutation_seq, _| {
            let anchor = visible
                .iter()
                .enumerate()
                .rev()
                .map(|(i, &idx)| (i, &log[idx]))
                .take_while(|(_, entry)| entry.seq > mutation_seq)
                .find_map(|(i, entry)| match &entry.event {
                    SessionEvent::Assistant { usage: Some(u), .. } if u.prompt_tokens() > 0 => {
                        Some((i, u.prompt_tokens()))
                    }
                    _ => None,
                });
            let (start, base) = anchor.unwrap_or_default();
            let kept = visible[start..].iter().map(|&i| &log[i]);
            let tokens = estimate_projected_tokens(kept, pruned, base);
            (tokens, anchor.is_some(), log.last().map_or(0, |e| e.seq))
        })
    };
    let (tokens, anchored, seq) = history();
    if anchored {
        return tokens;
    }
    // Dynamic prompt and tool hooks may themselves consult or append to the session.
    let overhead = overhead();
    if session.last_seq() == seq {
        return tokens.saturating_add(overhead);
    }
    let (tokens, anchored, _) = history();
    if anchored {
        tokens
    } else {
        tokens.saturating_add(overhead)
    }
}

pub(crate) fn estimate_projected_tokens<'a>(
    entries: impl Iterator<Item = &'a SessionEntry>,
    pruned_map: &HashMap<u64, String>,
    base: u64,
) -> u64 {
    entries.fold(base, |total, entry| {
        total.saturating_add(estimate_entry_tokens_with_pruned(entry, pruned_map))
    })
}
