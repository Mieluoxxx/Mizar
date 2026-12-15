//! 请求进行中按模型估算，结束后用供应商用量校准。时间一律取事件时间戳，
//! 避免 UI 批量消费积压的增量时将整批记成同一毫秒。
//! 一轮内累加有效请求的输出量和生成时间，工具执行与重试退避不入账。

use std::collections::VecDeque;

use mizar_llm_types::TokenUsage;

/// ASCII 约 4 字符 / token。
const CHARS_PER_TOKEN_ASCII: f64 = 4.0;
/// CJK 汉字、假名、谚文、注音、彝文、CJK 标点与全角形式约 1.4 字符 / token。
const CHARS_PER_TOKEN_CJK: f64 = 1.4;
/// 其余文字（重音拉丁、西里尔、希腊、阿拉伯、希伯来、泰、天城文、emoji）按 2 字符 / token。
const CHARS_PER_TOKEN_OTHER: f64 = 2.0;

/// 短于该跨度的投递不是可靠的解码样本。
pub const MIN_TPS_DECODE_MS: u128 = 100;
const LIVE_MIN_MS: u128 = 2_000;
const MAX_TPS: f64 = 10_000.0;
const MIN_REPLIES: usize = 3;
const MAX_MODELS: usize = 256;
const MAX_MARKS: usize = 65_536;

/// 估算一段文本的 token 数，**保留小数**。
///
/// 浮点累加才可加：逐 delta 取整会把若干个 2-3 字符的碎片各自抬成 1 token
/// （ASCII 因此虚高 4 倍），而旧的 `chars / 4` 又把 CJK 低估约 3 倍。
/// 取整只在读取时做一次。
pub fn estimate_tokens_fraction(text: &str) -> f64 {
    if text.is_empty() {
        return 0.0;
    }
    if text.is_ascii() {
        return text.len() as f64 / CHARS_PER_TOKEN_ASCII;
    }
    let mut ascii = 0usize;
    let mut dense = 0usize;
    let mut other = 0usize;
    for ch in text.chars() {
        let cp = ch as u32;
        if cp < 0x80 {
            ascii += 1;
        } else if is_dense_script(cp) {
            dense += 1;
        } else {
            other += 1;
        }
    }
    ascii as f64 / CHARS_PER_TOKEN_ASCII
        + dense as f64 / CHARS_PER_TOKEN_CJK
        + other as f64 / CHARS_PER_TOKEN_OTHER
}

/// BPE 词表按每个码点一两个 token 打包的书写系统。emoji 刻意不算：
/// 它们不是东亚宽字符文本，而一个 ZWJ 组合是多个码点、可能被计多个 token。
fn is_dense_script(code_point: u32) -> bool {
    matches!(code_point,
        0x1100..=0x11ff      // Hangul Jamo
        | 0x2e80..=0x303f    // CJK 部首 … CJK 符号与标点
        | 0x3040..=0x33ff    // 假名、注音、谚文兼容字母、带圈/兼容 CJK
        | 0x3400..=0x4dbf    // CJK 统一汉字扩展 A
        | 0x4e00..=0x9fff    // CJK 统一汉字
        | 0xa000..=0xa4cf    // 彝文音节与部首
        | 0xa960..=0xa97f    // Hangul Jamo Extended-A
        | 0xac00..=0xd7af    // 谚文音节
        | 0xd7b0..=0xd7ff    // Hangul Jamo Extended-B
        | 0xf900..=0xfaff    // CJK 兼容汉字
        | 0xfe30..=0xfe4f    // CJK 兼容形式
        | 0xfe50..=0xfe6f    // 小写变体（CJK 标点变体）
        | 0xff00..=0xff60    // 全角形式
        | 0xff61..=0xffdc    // 半角假名、半角谚文、半角 CJK 标点
        | 0xffe0..=0xffe6    // 全角符号
        | 0x1f200..=0x1f2ff  // 带圈表意文字补充
        | 0x20000..=0x3fffd  // CJK 扩展 B–G
    )
}

/// 按供应商与模型隔离。只在请求结束时更新，流式增量使用步开始时的快照。
#[derive(Debug, Clone, Default)]
struct ModelRate {
    key: (String, String),
    bytes: u128,
    tokens: u128,
    replies: usize,
}

/// 记录有效内容的累计字节数。同毫秒的增量合并，超长响应放弃突发检测。
#[derive(Debug, Clone, Default)]
struct Flow {
    marks: Vec<(u128, usize)>,
    bytes: usize,
}

impl Flow {
    fn add(&mut self, ts: u128, bytes: usize) {
        self.bytes += bytes;
        if let Some((last, total)) = self.marks.last_mut()
            && *last == ts
        {
            *total = self.bytes;
        } else if self.marks.len() <= MAX_MARKS {
            self.marks.push((ts, self.bytes));
        }
    }

    // 中间 80% 字节的到达跨度折算到整段，若不到回答窗口的 1/4，
    // 很可能看到的是网关集中释放缓冲的速度。
    fn burst(&self, window: u128) -> bool {
        if self.marks.is_empty() || self.marks.len() > MAX_MARKS {
            return false;
        }
        let at = |threshold| self.marks[self.marks.partition_point(|&(_, n)| n < threshold)].0;
        let span = at(self.bytes - self.bytes / 10).saturating_sub(at(self.bytes.div_ceil(10)));
        (span * 10 / 8).max(1) * 4 < window
    }
}

#[derive(Debug, Clone, Default)]
struct OpenStep {
    first: Option<u128>,
    first_delta: Option<u128>,
    first_reasoning: Option<u128>,
    last_reasoning: Option<u128>,
    reasoning_bytes: usize,
    summary: bool,
    answer_start: Option<u128>,
    flow: Flow,
    bytes: usize,
    fallback: f64,
    ratio: Option<f64>,
}

impl OpenStep {
    fn estimate(&self) -> f64 {
        self.ratio
            .map_or(self.fallback, |rate| self.bytes as f64 * rate)
    }

    fn add(&mut self, text: &str, ts: u128, reasoning: bool) {
        self.first.get_or_insert(ts);
        self.first_delta.get_or_insert(ts);
        self.bytes += text.len();
        if self.ratio.is_none() {
            self.fallback += estimate_tokens_fraction(text);
        }
        if reasoning {
            self.first_reasoning.get_or_insert(ts);
            self.last_reasoning = Some(ts);
            self.reasoning_bytes += text.len();
            self.answer_start = None;
        } else if self.answer_start.is_none() {
            // 推理后重新计量回答段，避免长时间思考被误判为缓冲。
            self.answer_start = Some(ts);
            self.flow.marks.clear();
            self.flow.bytes = 0;
        }
        self.flow.add(ts, text.len());
    }

    fn decode(&self, start: Option<u128>, end: u128, usage: Option<TokenUsage>) -> Option<Sample> {
        let first = self.first?;
        let reasoning = usage.and_then(|u| u.reasoning_tokens).unwrap_or(0);
        let output = usage.map_or(0, |u| u.output_tokens);
        if reasoning > output || (output == 0 && self.bytes == 0) {
            return None;
        }
        // 推理未流出、仅有短摘要或一次性返回时，不能把全部推理量摊到正文上。
        let reasoning_ms = self
            .last_reasoning
            .zip(self.first_reasoning)
            .map_or(0, |(last, first)| last.saturating_sub(first));
        let hidden = self.summary
            || (reasoning > 0
                && ((self.reasoning_bytes as u64) < reasoning || reasoning_ms < MIN_TPS_DECODE_MS));
        let from = if hidden { start? } else { first };
        let elapsed = end.checked_sub(from)?;
        let wait = first.checked_sub(start.unwrap_or(first))?;
        if elapsed < MIN_TPS_DECODE_MS || (elapsed < 1000 && !hidden && wait > 4 * elapsed) {
            return None;
        }
        let answer = if reasoning > 0 || self.first_reasoning.is_some() {
            self.answer_start.unwrap_or(first)
        } else {
            first
        };
        let tail = end.checked_sub(answer)?;
        if self.flow.burst(tail)
            || (reasoning > 0
                && (output - reasoning) as u128 * answer.saturating_sub(first)
                    > 20 * reasoning as u128 * tail)
        {
            return None;
        }
        let tokens = if output > 0 {
            output as f64
        } else {
            self.estimate()
        };
        let sample = Sample {
            tokens,
            elapsed,
            measured: output > 0,
            hidden,
        };
        (tokens > 0.0 && sample.rate() <= MAX_TPS).then_some(sample)
    }
}

#[derive(Debug, Clone, Copy)]
struct Sample {
    tokens: f64,
    elapsed: u128,
    measured: bool,
    hidden: bool,
}

impl Sample {
    fn rate(self) -> f64 {
        self.tokens * 1000.0 / self.elapsed as f64
    }
}

#[derive(Debug, Clone, Default)]
pub struct TpsLedger {
    models: VecDeque<ModelRate>,
    model: Option<(String, String)>,
    open: Option<OpenStep>,
    live: Option<f64>,
    completed: Option<Sample>,
    previous: Option<Sample>,
}

impl TpsLedger {
    pub fn rate(&self) -> Option<f64> {
        // 新请求尚未积累足够内容时，不将上一轮的读数显示成当前速度。
        if self.open.is_some() {
            self.live
        } else {
            self.completed.or(self.previous).map(Sample::rate)
        }
    }

    pub fn is_estimated(&self) -> bool {
        if self.open.is_some() {
            self.live.is_some()
        } else {
            self.completed
                .or(self.previous)
                .is_some_and(|s| !s.measured)
        }
    }

    /// 会话切换只保留模型的累计字节和 token 比例。
    pub fn reset(&mut self) {
        *self = Self {
            models: std::mem::take(&mut self.models),
            ..Self::default()
        };
    }

    pub fn on_turn_start(&mut self) {
        self.previous = self.completed.take().or(self.previous);
        self.discard_step();
    }

    pub fn on_step_start(&mut self) {
        self.on_model_step_start(None);
    }

    pub fn on_model_step_start(&mut self, key: Option<(String, String)>) {
        self.model = key;
        let ratio = self
            .models
            .iter()
            .find(|s| Some(&s.key) == self.model.as_ref() && s.replies >= MIN_REPLIES)
            .map(|s| s.tokens as f64 / s.bytes as f64);
        self.open = Some(OpenStep {
            ratio,
            ..OpenStep::default()
        });
        self.live = None;
    }

    pub fn reset_open_step(&mut self, _ts_ms: u128) {
        if let Some(step) = &mut self.open {
            *step = OpenStep {
                ratio: step.ratio,
                ..OpenStep::default()
            };
        }
        self.live = None;
    }

    pub fn discard_step(&mut self) {
        self.open = None;
        self.live = None;
    }

    pub fn on_first_token(&mut self, ts_ms: u128) {
        if let Some(step) = &mut self.open {
            step.first.get_or_insert(ts_ms);
        }
    }

    pub fn on_token_delta(&mut self, text: &str, ts_ms: u128) {
        self.delta(text, ts_ms, false);
    }

    pub fn on_reasoning_delta(&mut self, text: &str, ts_ms: u128, summary: bool) {
        if let Some(step) = &mut self.open {
            step.summary |= summary;
        }
        self.delta(text, ts_ms, true);
    }

    fn delta(&mut self, text: &str, ts: u128, reasoning: bool) {
        let Some(step) = &mut self.open else { return };
        if text.is_empty() {
            return;
        }
        step.add(text, ts, reasoning);
        let elapsed = ts.saturating_sub(step.first_delta.unwrap_or(ts));
        if elapsed >= LIVE_MIN_MS {
            let rate = step.estimate() * 1000.0 / elapsed as f64;
            self.live = (rate > 0.0 && rate <= MAX_TPS).then_some(rate);
        }
    }

    pub fn on_step_end(&mut self, ts_ms: u128, usage: Option<TokenUsage>) {
        self.finish_step(None, ts_ms, usage);
    }

    /// 只返回可入历史的单步实测值。缺少 usage 的估算只用于显示。
    pub fn finish_step(
        &mut self,
        start: Option<u128>,
        end: u128,
        usage: Option<TokenUsage>,
    ) -> Option<f64> {
        self.live = None;
        let step = self.open.take()?;
        let sample = step.decode(start, end, usage)?;
        if !sample.measured {
            if self.completed.is_none_or(|s| !s.measured) {
                self.completed = Some(sample);
            }
            return None;
        }
        // 隐藏推理缺少对应字节，不参与可见内容的比例学习。
        if !sample.hidden
            && step.bytes > 0
            && let Some(output) = usage.map(|u| u.output_tokens)
            && let Some(key) = self.model.take()
        {
            let mut stats = self
                .models
                .iter()
                .position(|s| s.key == key)
                .and_then(|i| self.models.remove(i))
                .unwrap_or(ModelRate {
                    key,
                    ..ModelRate::default()
                });
            stats.bytes += step.bytes as u128;
            stats.tokens += u128::from(output);
            stats.replies += 1;
            self.models.push_front(stats);
            self.models.truncate(MAX_MODELS);
        }
        if let Some(total) = &mut self.completed
            && total.measured
        {
            total.tokens += sample.tokens;
            total.elapsed += sample.elapsed;
        } else {
            self.completed = Some(sample);
        }
        Some(sample.rate())
    }

    pub fn on_turn_end(&mut self) -> Option<f64> {
        self.discard_step();
        self.completed.filter(|s| s.measured).map(Sample::rate)
    }
}
