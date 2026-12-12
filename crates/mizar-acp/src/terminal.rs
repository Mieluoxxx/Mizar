//! Agent 自有只读终端展示流（`terminal_update` / `terminal_output_chunk`）。
//!
//! 跨 chunk 处理裸 `\n` → `\r\n` 归一化，避免 pipe 输出在终端模拟器中阶梯错位，
//! 且保证每个 chunk 独立做 RFC 4648 base64 编码。

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use agent_client_protocol::v2::schema;
use base64::Engine as _;

#[derive(Default)]
pub struct TerminalStreamState {
    ending_in_cr: HashSet<String>,
    streamed: HashSet<String>,
    known_cwds: HashMap<String, PathBuf>,
}

impl TerminalStreamState {
    pub fn start_terminal(
        &mut self,
        terminal_id: &str,
        command: String,
        cwd: PathBuf,
    ) -> schema::SessionUpdate {
        self.ending_in_cr.remove(terminal_id);
        self.streamed.remove(terminal_id);
        self.known_cwds.insert(terminal_id.to_owned(), cwd.clone());

        let mut update = schema::TerminalUpdate::new(terminal_id)
            .command(command)
            .capabilities(
                schema::TerminalCapabilities::new()
                    .cancel(schema::TerminalCancelCapabilities::new()),
            );
        if cwd.is_absolute() {
            update = update.cwd(schema::AbsolutePath::new(cwd));
        }
        schema::SessionUpdate::TerminalUpdate(update)
    }

    pub fn push_raw_bytes(
        &mut self,
        terminal_id: &str,
        raw_bytes: &[u8],
    ) -> Option<schema::SessionUpdate> {
        if raw_bytes.is_empty() {
            return None;
        }
        self.streamed.insert(terminal_id.to_owned());
        let normalized = self.normalize_crlf(terminal_id, raw_bytes);
        let data = base64::engine::general_purpose::STANDARD.encode(&normalized);
        Some(schema::SessionUpdate::TerminalOutputChunk(
            schema::TerminalOutputChunk::new(terminal_id, data),
        ))
    }

    pub fn finish_terminal(
        &mut self,
        terminal_id: &str,
        exit_code: Option<i64>,
        signal: Option<String>,
        fallback_output: Option<&str>,
    ) -> schema::SessionUpdate {
        self.ending_in_cr.remove(terminal_id);
        let had_stream = self.streamed.remove(terminal_id);
        self.known_cwds.remove(terminal_id);

        let mut exit_status = schema::TerminalExitStatus::new();
        if let Some(code) = exit_code {
            exit_status = exit_status.exit_code(code);
        }
        if let Some(sig) = signal {
            exit_status = exit_status.signal(sig);
        }

        let mut update = schema::TerminalUpdate::new(terminal_id)
            .exit_status(exit_status)
            .capabilities(Option::<schema::TerminalCapabilities>::None);

        if !had_stream
            && let Some(text) = fallback_output
            && !text.is_empty()
        {
            let normalized = normalize_crlf_oneshot(text.as_bytes());
            let data = base64::engine::general_purpose::STANDARD.encode(&normalized);
            update = update.output(schema::TerminalOutput::new(data));
        }

        schema::SessionUpdate::TerminalUpdate(update)
    }

    fn normalize_crlf(&mut self, terminal_id: &str, raw: &[u8]) -> Vec<u8> {
        let mut prev_cr = self.ending_in_cr.contains(terminal_id);
        let mut out = Vec::with_capacity(raw.len() + 16);
        for &byte in raw {
            if byte == b'\n' && !prev_cr {
                out.push(b'\r');
            }
            out.push(byte);
            prev_cr = byte == b'\r';
        }
        if prev_cr {
            self.ending_in_cr.insert(terminal_id.to_owned());
        } else {
            self.ending_in_cr.remove(terminal_id);
        }
        out
    }
}

fn normalize_crlf_oneshot(raw: &[u8]) -> Vec<u8> {
    let mut prev_cr = false;
    let mut out = Vec::with_capacity(raw.len() + 16);
    for &byte in raw {
        if byte == b'\n' && !prev_cr {
            out.push(b'\r');
        }
        out.push(byte);
        prev_cr = byte == b'\r';
    }
    out
}
