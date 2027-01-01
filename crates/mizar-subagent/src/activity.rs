use crate::{MAX_DETAIL_BYTES, truncate_tail_bytes};
use mizar_agent_loop::{AgentToolCallEvent, AgentToolResultEvent};
use serde::{Serialize, Serializer};
use std::collections::VecDeque;
use std::fmt::Write;
use std::time::Instant;

#[derive(Clone)]
pub struct Operation {
    pub name: String,
    pub args: String,
    pub duration_ms: Option<u64>,
    pub failed: bool,
}

#[derive(Clone)]
pub struct ToolActivity {
    id: String,
    started: Instant,
    pub operation: Operation,
    pub nested: Vec<Operation>,
    pub preview: String,
    pub error: String,
}

#[derive(Clone)]
pub enum Activity {
    Prompt(String),
    Progress(String),
    Tool(ToolActivity),
    Reply(String),
}

#[derive(Clone, Default)]
pub struct ActivityLog {
    pub step: usize,
    pub entries: VecDeque<Activity>,
    pub draft: String,
}

fn bounded(text: &str, max: usize) -> String {
    text[..text.floor_char_boundary(max)].to_owned()
}

impl ActivityLog {
    pub(super) fn push(&mut self, item: Activity) {
        self.entries.push_back(item);
        if self.entries.len() > 96 {
            self.entries.pop_front();
        }
    }

    pub(super) fn text(&mut self, delta: &str) {
        self.draft.push_str(delta);
        truncate_tail_bytes(&mut self.draft, MAX_DETAIL_BYTES);
    }

    pub(super) fn commit_text(&mut self) {
        if !self.draft.is_empty() {
            let text = std::mem::take(&mut self.draft);
            self.push(Activity::Progress(text));
        }
    }

    pub(super) fn start(&mut self, ev: &AgentToolCallEvent) {
        self.commit_text();
        self.push(Activity::Tool(ToolActivity {
            id: ev.call.id.clone(),
            started: Instant::now(),
            operation: Operation {
                name: ev.call.name.clone(),
                args: bounded(&ev.call.arguments, 1024),
                duration_ms: None,
                failed: false,
            },
            nested: Vec::new(),
            preview: String::new(),
            error: String::new(),
        }));
    }

    fn pending(&mut self, id: &str) -> Option<&mut ToolActivity> {
        self.entries.iter_mut().rev().find_map(|entry| match entry {
            Activity::Tool(tool) if tool.id == id && tool.operation.duration_ms.is_none() => {
                Some(tool)
            }
            _ => None,
        })
    }

    pub(super) fn preview(&mut self, id: &str, text: &str) {
        if let Some(tool) = self.pending(id) {
            tool.preview = bounded(text, 2048);
        }
    }

    pub(super) fn finish(&mut self, ev: &AgentToolResultEvent) {
        let Some(tool) = self.pending(&ev.tool_call_id) else {
            return;
        };
        tool.operation.duration_ms = Some(tool.started.elapsed().as_millis() as u64);
        tool.operation.failed = ev.is_error || ev.blocked;
        tool.preview = String::new();
        if tool.operation.failed {
            let message = ev
                .error
                .as_ref()
                .map_or(ev.content.as_str(), |e| e.message.as_str());
            let reason = if ev.name == "codemode" {
                ev.content
                    .split_once("Script error:\n")
                    .map_or(message, |(_, reason)| reason)
            } else {
                message
                    .strip_prefix(&format!("Tool '{}' failed: ", ev.name))
                    .unwrap_or(message)
            };
            tool.error = bounded(reason.trim(), 1024);
        }
        if ev.name == "codemode"
            && let Some(calls) = ev
                .details
                .as_ref()
                .and_then(|d| d["nested_calls"].as_array())
        {
            tool.nested = calls
                .iter()
                .take(32)
                .map(|call| Operation {
                    name: call["name"].as_str().unwrap_or_default().to_owned(),
                    args: call["args_preview"].as_str().unwrap_or_default().to_owned(),
                    duration_ms: matches!(call["status"].as_str(), Some("✓" | "✗"))
                        .then(|| call["duration_ms"].as_u64().unwrap_or_default()),
                    failed: call["status"] == "✗" || call["blocked"] == true,
                })
                .collect();
        }
    }

    pub(super) fn reply(&mut self, text: &str) {
        self.draft.clear();
        if !text.is_empty() {
            let reply = bounded(text, MAX_DETAIL_BYTES * 4);
            self.push(Activity::Reply(reply));
        }
    }
}

impl Serialize for ActivityLog {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut text = String::new();
        for item in &self.entries {
            let _ = match item {
                Activity::Prompt(prompt) => writeln!(text, "❯ {prompt}"),
                Activity::Progress(msg) | Activity::Reply(msg) => writeln!(text, "{msg}"),
                Activity::Tool(tool) => {
                    let op = &tool.operation;
                    let mark = if op.failed {
                        "✗"
                    } else if op.duration_ms.is_some() {
                        "✓"
                    } else {
                        "→"
                    };
                    writeln!(text, "{mark} {}", op.name)
                }
            };
        }
        text.push_str(&self.draft);
        truncate_tail_bytes(&mut text, MAX_DETAIL_BYTES);
        serializer.serialize_str(&text)
    }
}
