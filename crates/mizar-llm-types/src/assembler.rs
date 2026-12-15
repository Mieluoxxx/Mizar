use std::borrow::Borrow;
use std::collections::HashMap;

use serde_json::Value;

use crate::error::HttpErrorHints;
use crate::types::{
    ContentBlock, ContentBlockKind, FinishReason, Message, ReplayEnvelope, StreamChunk, TokenUsage,
    ToolCall,
};

enum PartialBlock {
    Open(ContentBlock),
    Closed(ContentBlock),
}

impl PartialBlock {
    fn block(&self) -> &ContentBlock {
        match self {
            Self::Open(block) | Self::Closed(block) => block,
        }
    }

    fn into_block(self) -> ContentBlock {
        match self {
            Self::Open(block) | Self::Closed(block) => block,
        }
    }
}

fn sorted_blocks<B>(blocks: impl Iterator<Item = (usize, B)>) -> Vec<(usize, B)> {
    let mut blocks: Vec<_> = blocks.collect();
    blocks.sort_unstable_by_key(|(index, _)| *index);
    blocks
}

// 稠密元数据按块的排序位置对齐，稀疏元数据按协议传来的原始索引对齐。
fn aligned_replay_blocks<B: Borrow<ContentBlock>>(
    blocks: &[(usize, B)],
    replay_len: usize,
    drop_tools: bool,
    mut get: impl FnMut(usize) -> Value,
) -> Option<Vec<Value>> {
    let dense = blocks.len() == replay_len;
    if !dense && blocks.last().is_none_or(|(index, _)| *index >= replay_len) {
        return None;
    }
    Some(
        blocks
            .iter()
            .enumerate()
            .filter(|(_, (_, block))| {
                !drop_tools || block.borrow().kind() != ContentBlockKind::ToolCall
            })
            .map(|(pos, (index, _))| get(if dense { pos } else { *index }))
            .collect(),
    )
}

/// 增量流块组装器：把乱序/分片的 `StreamChunk` 组装为有序的 `ContentBlock` 列表与回放状态。
#[derive(Default)]
pub struct BlockAssembler {
    partials: HashMap<usize, PartialBlock>,
    response_hints: HttpErrorHints,
    usage: Option<TokenUsage>,
    finish: Option<FinishReason>,
    replay: Option<ReplayEnvelope>,
}

impl BlockAssembler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, chunk: StreamChunk) {
        match chunk {
            StreamChunk::ResponseHints(hints) => self.response_hints = hints,
            StreamChunk::BlockStart { index, kind } => {
                self.ensure(index, kind);
            }
            StreamChunk::TextDelta { index, text } => {
                if let PartialBlock::Open(ContentBlock::Text { text: buf }) =
                    self.ensure(index, ContentBlockKind::Text)
                {
                    buf.push_str(&text);
                }
            }
            StreamChunk::ReasoningDelta { index, text }
            | StreamChunk::ReasoningSummaryDelta { index, text } => {
                if let PartialBlock::Open(ContentBlock::Reasoning { text: buf }) =
                    self.ensure(index, ContentBlockKind::Reasoning)
                {
                    buf.push_str(&text);
                }
            }
            StreamChunk::ToolCallDelta {
                index,
                id,
                name,
                arguments_delta,
            } => {
                if let PartialBlock::Open(ContentBlock::ToolCall {
                    id: cur_id,
                    name: cur_name,
                    arguments,
                }) = self.ensure(index, ContentBlockKind::ToolCall)
                {
                    if let Some(id) = id
                        && !id.is_empty()
                    {
                        *cur_id = id;
                    }
                    if let Some(name) = name
                        && !name.is_empty()
                    {
                        *cur_name = name;
                    }
                    arguments.push_str(&arguments_delta);
                }
            }
            StreamChunk::BlockEnd { index, block } => {
                let entry = self.ensure(index, block.kind());
                if matches!(entry, PartialBlock::Open(_)) {
                    *entry = PartialBlock::Closed(block);
                }
            }
            StreamChunk::Usage { usage } => {
                self.usage = Some(usage);
            }
            StreamChunk::Finish { reason, replay } => {
                self.finish = Some(reason);
                self.replay = replay;
            }
        }
    }

    fn ensure(&mut self, index: usize, kind: ContentBlockKind) -> &mut PartialBlock {
        self.partials.entry(index).or_insert_with(|| {
            PartialBlock::Open(match kind {
                ContentBlockKind::Text => ContentBlock::Text {
                    text: String::new(),
                },
                ContentBlockKind::Reasoning => ContentBlock::Reasoning {
                    text: String::new(),
                },
                ContentBlockKind::ToolCall => ContentBlock::ToolCall {
                    id: format!("call_{index}"),
                    name: String::new(),
                    arguments: String::new(),
                },
            })
        })
    }

    fn ordered(&self) -> Vec<(usize, &ContentBlock)> {
        sorted_blocks(self.partials.iter().map(|(&index, p)| (index, p.block())))
    }

    fn drop_tools(&self) -> bool {
        self.finish == Some(FinishReason::MaxTokens)
    }

    pub fn blocks(&self) -> Vec<ContentBlock> {
        self.ordered()
            .into_iter()
            .filter(|(_, block)| !self.drop_tools() || block.kind() != ContentBlockKind::ToolCall)
            .map(|(_, block)| block.clone())
            .collect()
    }

    /// 中断时仅保留已有非空白文本与思考内容，丢弃尚未派发的工具调用。
    pub fn interrupted_blocks(&self) -> Vec<ContentBlock> {
        self.ordered()
            .into_iter()
            .filter_map(|(_, block)| {
                let text = block.as_text().or_else(|| block.as_reasoning())?;
                (!text.trim().is_empty()).then(|| block.clone())
            })
            .collect()
    }

    pub fn text(&self) -> String {
        self.ordered()
            .into_iter()
            .filter_map(|(_, block)| block.as_text())
            .collect()
    }

    pub fn reasoning(&self) -> String {
        self.ordered()
            .into_iter()
            .filter_map(|(_, block)| block.as_reasoning())
            .collect()
    }

    pub fn tool_calls(&self) -> Vec<ToolCall> {
        if self.drop_tools() {
            return Vec::new();
        }
        self.ordered()
            .into_iter()
            .filter_map(|(_, block)| block.to_tool_call())
            .collect()
    }

    pub fn response_hints(&self) -> HttpErrorHints {
        self.response_hints
    }

    pub fn usage(&self) -> Option<TokenUsage> {
        self.usage
    }

    pub fn finish(&self) -> FinishReason {
        self.finish.clone().unwrap_or(FinishReason::Stop)
    }

    pub fn replay(&self) -> Option<ReplayEnvelope> {
        let env = self.replay.as_ref()?;
        if env.blocks.is_empty() {
            return Some(env.clone());
        }
        let blocks = aligned_replay_blocks(
            &self.ordered(),
            env.blocks.len(),
            self.drop_tools(),
            |index| env.blocks[index].clone(),
        )?;
        Some(ReplayEnvelope {
            protocol: env.protocol.clone(),
            provider: env.provider.clone(),
            model: env.model.clone(),
            response: env.response.clone(),
            blocks,
        })
    }

    /// 按数值索引移交最终内容和对齐后的回放元数据。
    pub fn into_parts(self) -> (Vec<ContentBlock>, Option<ReplayEnvelope>) {
        let drop_tools = self.drop_tools();
        let ordered = sorted_blocks(
            self.partials
                .into_iter()
                .map(|(index, p)| (index, p.into_block())),
        );
        let replay = self.replay.and_then(|mut env| {
            if env.blocks.is_empty() || (!drop_tools && env.blocks.len() == ordered.len()) {
                return Some(env);
            }
            env.blocks = aligned_replay_blocks(&ordered, env.blocks.len(), drop_tools, |index| {
                env.blocks[index].take()
            })?;
            Some(env)
        });
        let blocks = ordered
            .into_iter()
            .filter(|(_, block)| !drop_tools || block.kind() != ContentBlockKind::ToolCall)
            .map(|(_, block)| block)
            .collect();
        (blocks, replay)
    }

    pub fn into_assistant_message(self) -> Message {
        let (blocks, replay) = self.into_parts();
        Message::Assistant { blocks, replay }
    }
}
