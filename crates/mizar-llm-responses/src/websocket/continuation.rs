use mizar_llm::{FinishReason, StreamChunk};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::ResponsesRequest;

// This state is owned exclusively by a live socket. Never reconstruct it from
// a persisted response ID or retain the conversation in the idle pool.
pub(super) struct Continuation {
    id: String,
    parameters: [u8; 32],
    prefix_len: usize,
    prefix: [u8; 32],
}

fn parameters(body: &Value) -> [u8; 32] {
    Sha256::digest(serde_json::to_vec(body).expect("Responses parameters")).into()
}

impl Continuation {
    pub(super) fn capture(
        request: &ResponsesRequest,
        terminal: &Value,
        finish: &StreamChunk,
    ) -> Option<Self> {
        let StreamChunk::Finish {
            reason: FinishReason::Stop | FinishReason::ToolCalls,
            replay: Some(replay),
        } = finish
        else {
            return None;
        };
        if terminal["type"] != "response.completed" {
            return None;
        }
        let id = replay.response["id"].as_str().filter(|id| !id.is_empty())?;
        let output = replay.response["outputItems"]
            .as_array()
            .filter(|items| !items.is_empty())?;
        // Unknown, omitted or reordered server items cannot be proven to match
        // the history that the next request will replay.
        if let Some(items) = terminal["response"]["output"].as_array()
            && (items.len() != output.len()
                || items.iter().zip(output).any(|(actual, saved)| {
                    actual["type"] != saved["type"] || actual["id"] != saved["id"]
                }))
        {
            return None;
        }
        let input = request.input.contents();
        let bytes = serde_json::to_vec(output).expect("Responses output items");
        let items = &bytes[1..bytes.len() - 1];
        let mut hash = Sha256::new();
        hash.update(input);
        if !input.is_empty() {
            hash.update(b",");
        }
        hash.update(items);
        Some(Self {
            id: id.to_owned(),
            parameters: parameters(&request.body),
            prefix_len: input.len() + usize::from(!input.is_empty()) + items.len(),
            prefix: hash.finalize().into(),
        })
    }

    pub(super) fn delta(&self, request: &ResponsesRequest) -> Option<Vec<u8>> {
        let input = request.input.contents();
        if request.last_response_id.as_deref() != Some(self.id.as_str())
            || input.get(self.prefix_len) != Some(&b',')
            || parameters(&request.body) != self.parameters
            || <[u8; 32]>::from(Sha256::digest(&input[..self.prefix_len])) != self.prefix
        {
            return None;
        }

        let mut body = request.body.clone();
        body["previous_response_id"] = Value::String(self.id.clone());
        request
            .input
            .finish_after_prefix(body, "input", self.prefix_len)
    }
}

pub(super) fn previous_not_found(event: &Value) -> bool {
    matches!(event["type"].as_str(), Some("error" | "response.failed"))
        && [&event["error"], &event["response"]["error"], event]
            .iter()
            .any(|value| value["code"] == "previous_response_not_found")
}
