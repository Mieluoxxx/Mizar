use std::collections::HashMap;

use mizar_llm::{ContentBlock, ContextFormat, ImageAttachment, Message};
use mizar_session::{SegmentMeta, Session, SessionEntry, SessionEvent};

use crate::HandoffConfig;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextBudget {
    pub context_window: u64,
    pub reserved_output: u64,
    pub usable_tokens: u64,
    pub effective_window: u64,
    pub trigger_tokens: u64,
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

pub fn estimate_image_tokens(image: &ImageAttachment) -> u64 {
    match (image.width, image.height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => {
            ((u64::from(w) * u64::from(h)).div_ceil(750)).max(85)
        }
        _ => (image.data.len() as u64 / 512).max(1_024),
    }
}

fn estimate_context_tokens(
    format: ContextFormat,
    source: &str,
    content: &str,
    images: &[ImageAttachment],
) -> u64 {
    estimate_text_tokens(&format.render(source, content))
        + images.iter().map(estimate_image_tokens).sum::<u64>()
}

pub fn estimate_message_tokens(msg: &Message) -> u64 {
    let base = 8u64;
    match msg {
        Message::System { content } => base + estimate_text_tokens(content),
        Message::Developer { content } => {
            base + estimate_text_tokens(&Message::tagged_instruction(content))
        }
        Message::Context {
            format,
            source,
            content,
            images,
        } => base + estimate_context_tokens(*format, source, content, images),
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
    estimate_entry_with_segments(entry, &[])
}

fn estimate_entry_with_segments(entry: &SessionEntry, segments: &[SegmentMeta]) -> u64 {
    let base = 8u64;
    match &entry.event {
        SessionEvent::ContextNotice {
            format,
            source,
            text,
            images,
        } => base + estimate_context_tokens(*format, source, text, images),
        SessionEvent::User { text, images, .. } => {
            let img_tokens: u64 = images.iter().map(estimate_image_tokens).sum();
            base + estimate_text_tokens(text) + img_tokens
        }
        SessionEvent::Assistant { blocks, .. } => {
            let mut sum = base;
            for b in blocks {
                match b {
                    ContentBlock::Text { text } => sum += estimate_text_tokens(text),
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
                segments,
            );
            base + estimate_context_tokens(ContextFormat::Notice, "handoff", &rendered, &[])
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
                base + estimate_context_tokens(ContextFormat::Notice, "bash-execution", output, &[])
                    + estimate_text_tokens(command)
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
        let segments = session.list_segments();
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
            let tokens = kept.fold(base, |total, entry| {
                let cost = match &entry.event {
                    SessionEvent::Handoff { meta, .. }
                        if segments.last().is_some_and(|last| last.id == meta.id) =>
                    {
                        estimate_entry_with_segments(entry, &segments)
                    }
                    _ => estimate_entry_tokens_with_pruned(entry, pruned),
                };
                total.saturating_add(cost)
            });
            (tokens, anchor.is_some(), log.last().map_or(0, |e| e.seq))
        })
    };
    let (tokens, anchored, seq) = history();
    if anchored {
        return tokens;
    }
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
