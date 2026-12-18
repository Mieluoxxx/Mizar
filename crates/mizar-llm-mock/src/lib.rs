use std::time::Duration;

use futures::channel::mpsc;
use mizar_llm::{
    BoxChunkStream, FinishReason, GenerateOptions, LlmAdapter, LlmError, Message, ModelInfo,
    ProviderInfo, StreamChunk, ToolCall, now_millis,
};

pub struct MockAdapter;

struct MockToolRule {
    name: &'static str,
    keywords: &'static [&'static str],
    arguments: &'static str,
    example: &'static str,
}

const MOCK_TOOL_RULES: &[MockToolRule] = &[
    MockToolRule {
        name: "read",
        keywords: &["读取 README", "读取README", "read README", "readme.md"],
        arguments: r#"{"path":"README.md","limit":2}"#,
        example: "读取 README",
    },
    MockToolRule {
        name: "bash",
        keywords: &["执行 pwd", "run pwd"],
        arguments: r#"{"command":"pwd"}"#,
        example: "执行 pwd",
    },
    MockToolRule {
        name: "find",
        keywords: &["文件", "目录", "项目"],
        arguments: r#"{"pattern":"*"}"#,
        example: "项目里有哪些文件",
    },
    MockToolRule {
        name: "bash",
        keywords: &["后台任务", "background job", "后台命令"],
        arguments: r#"{"command":"printf 'ready\n'; sleep 30","background":true}"#,
        example: "启动后台任务",
    },
    MockToolRule {
        name: "grep",
        keywords: &["搜索", "查找", "grep"],
        arguments: r#"{"pattern":"Cargo","literal":true}"#,
        example: "搜索 Cargo",
    },
];

impl LlmAdapter for MockAdapter {
    fn info(&self) -> Option<ProviderInfo> {
        Some(ProviderInfo {
            id: "mock".to_string(),
            name: "Offline Mock".to_string(),
            protocol: "mock".to_string(),
            models: vec![ModelInfo {
                id: "mock-v1".to_string(),
                name: "Mock V1".to_string(),
                context_window: Some(32_768),
                max_tokens: Some(4096),
                reasoning_efforts: Vec::new(),
                input: Vec::new(),
            }],
        })
    }

    fn stream(&self, options: GenerateOptions) -> BoxChunkStream {
        let (tx, rx) = mpsc::unbounded();
        tokio::spawn(async move {
            let rules = MOCK_TOOL_RULES
                .iter()
                .filter(|rule| options.tools.iter().any(|tool| tool.name == rule.name));
            if let Some(mizar_llm::ToolChoice::Named(tool_name)) = &options.tool_choice
                && tool_name == "handoff"
                && options.tools.iter().any(|tool| tool.name == "handoff")
            {
                let args = serde_json::json!({
                    "title": "阶段工作交接",
                    "tags": ["mock", "handoff"],
                    "summary": "已完成当前阶段调查与修改，上下文已整理交接。",
                    "next_step": "基于交接单继续处理下一阶段任务。"
                });
                let _ = tx.unbounded_send(Ok(StreamChunk::tool_call(
                    0,
                    ToolCall {
                        id: format!("call_{}", now_millis()),
                        name: "handoff".to_owned(),
                        arguments: args.to_string(),
                    },
                )));
                let _ = tx.unbounded_send(Ok(StreamChunk::Finish {
                    reason: FinishReason::ToolCalls,
                    replay: None,
                }));
                return;
            }
            let reply = match options.messages.last().map(AsRef::as_ref) {
                _ if options.tool_choice == Some(mizar_llm::ToolChoice::None) => {
                    "阶段性交接：已完成本轮工具调用，当前停在结果核对阶段；继续时请检查工具返回并完成剩余任务。".to_owned()
                }
                Some(Message::Tool { content, .. }) => format!(
                    "工具返回了结果：\n\n{content}\n\n（这是离线假模型的回答。设置环境变量 API_KEY 后会改用真实模型。）"
                ),
                Some(msg) => {
                    let image_count: usize = options
                        .messages
                        .iter()
                        .rev()
                        .take_while(|m| matches!(m.as_ref(), Message::User { .. }))
                        .map(|m| m.images().len())
                        .sum();
                    let content = options
                        .messages
                        .iter()
                        .rev()
                        .find_map(|m| match m.as_ref() {
                            Message::User { content, .. }
                                if !content.trim_start().starts_with("<system-reminder>")
                                    && !content.trim_start().starts_with("<skill_content")
                                    && !content.trim_start().starts_with("<attached-") =>
                            {
                                Some(content.clone())
                            }
                            _ => None,
                        })
                        .unwrap_or_else(|| msg.text_content());
                    // A completion notice contains the trigger phrase "background job".
                    // Matching it as an instruction would start another job on every wake.
                    if content.starts_with("[subagent ") {
                        "已收到子代理报告。".to_owned()
                    } else if content.starts_with("[background job] id=") {
                        "已收到后台任务完成通知。".to_owned()
                    } else if let Some(rule) = rules.clone().find(|rule| {
                        rule.keywords
                            .iter()
                            .any(|keyword| content.contains(keyword))
                    }) {
                        let _ = tx.unbounded_send(Ok(StreamChunk::tool_call(
                            0,
                            ToolCall {
                                id: format!("call_{}", now_millis()),
                                name: rule.name.to_string(),
                                arguments: rule.arguments.to_string(),
                            },
                        )));
                        let _ = tx.unbounded_send(Ok(StreamChunk::Finish {
                            reason: FinishReason::ToolCalls,
                            replay: None,
                        }));
                        return;
                    } else if image_count > 0 {
                        format!(
                            "已收到 {image_count} 张图片（当前为离线假模型，无法真实识图；设置环境变量 API_KEY 后会改用真实模型）。"
                        )
                    } else {
                        let mut reply = String::from("你好，我是离线假模型。");
                        let mut rules = rules.peekable();
                        if rules.peek().is_none() {
                            reply.push_str("当前没有可演示的工具。");
                        } else {
                            reply.push_str("可以试试：");
                            for rule in rules {
                                reply.push_str(&format!(
                                    "\n- 问我「{}」（触发 `{}`）",
                                    rule.example, rule.name
                                ));
                            }
                        }
                        reply
                    }
                }
                None => String::new(),
            };

            for ch in reply.chars() {
                if options.cancel.is_cancelled() {
                    let _ = tx.unbounded_send(Err(LlmError::cancelled()));
                    return;
                }
                if tx
                    .unbounded_send(Ok(StreamChunk::text(ch.to_string())))
                    .is_err()
                {
                    return;
                }
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(8)) => {}
                    _ = options.cancel.cancelled() => {
                        let _ = tx.unbounded_send(Err(LlmError::cancelled()));
                        return;
                    }
                }
            }
            let _ = tx.unbounded_send(Ok(StreamChunk::Finish {
                reason: FinishReason::Stop,
                replay: None,
            }));
        });
        Box::pin(rx)
    }
}
