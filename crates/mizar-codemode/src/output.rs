use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, BufWriter, Seek, Write};
use std::path::PathBuf;
use std::sync::mpsc::{SyncSender, sync_channel};
use std::thread::JoinHandle;

use mizar_tools::truncate::{
    DEFAULT_MAX_LINES, create_temp_output_file_sync, slice_utf8_head, slice_utf8_tail,
};

const MAX_INLINE_BYTES: usize = 8 * 1024;
// An extra scalar distinguishes an exact fit from a line crossing the byte boundary.
const PREFIX_BYTES: usize = MAX_INLINE_BYTES + 4;

struct ScratchPath(PathBuf);
impl Drop for ScratchPath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

struct Spill {
    sender: SyncSender<String>,
    writer: Option<JoinHandle<io::Result<(File, ScratchPath)>>>,
}

impl Spill {
    fn new(prefix: String, mut has_lines: bool) -> Self {
        let (sender, receiver) = sync_channel::<String>(1);
        let writer = std::thread::Builder::new()
            .name("codemode-log".into())
            .spawn(move || {
                let (path, file) = create_temp_output_file_sync("mizar-codemode-log-")?;
                let path = ScratchPath(path);
                let mut out = BufWriter::with_capacity(128 * 1024, file);
                out.write_all(prefix.as_bytes())?;
                for line in receiver {
                    if has_lines {
                        out.write_all(b"\n")?;
                    }
                    out.write_all(line.as_bytes())?;
                    has_lines = true;
                }
                let mut file = out.into_inner()?;
                file.rewind()?;
                Ok((file, path))
            })
            .ok();
        Self { sender, writer }
    }
}

#[derive(Default)]
pub(super) struct ScriptLogs {
    prefix: String,
    has_lines: bool,
    spill: Option<Spill>,
    // Only needed once the prefix no longer contains the entire log.
    tail: VecDeque<u8>,
}

impl ScriptLogs {
    pub fn push(&mut self, line: String) {
        if self.spill.is_none() {
            let separator = usize::from(self.has_lines);
            if separator + line.len() > PREFIX_BYTES - self.prefix.len() {
                self.spill = Some(Spill::new(self.prefix.clone(), self.has_lines));
                self.tail.extend(self.prefix.as_bytes());
            }
            if self.has_lines && self.prefix.len() < PREFIX_BYTES {
                self.prefix.push('\n');
            }
            self.prefix
                .push_str(slice_utf8_head(&line, PREFIX_BYTES - self.prefix.len()));
        }
        if let Some(spill) = &self.spill {
            if self.has_lines {
                self.tail.push_back(b'\n');
            }
            let keep = MAX_INLINE_BYTES.saturating_sub(line.len());
            self.tail.drain(..self.tail.len().saturating_sub(keep));
            self.tail
                .extend(&line.as_bytes()[line.len().saturating_sub(MAX_INLINE_BYTES)..]);
            let _ = spill.sender.send(line);
        }
        self.has_lines = true;
    }

    pub async fn finish(
        mut self,
        mut before: String,
        failed: bool,
        suffix: Option<String>,
    ) -> ScriptOutput {
        if self.has_lines {
            before.push_str("\n\n");
            if failed {
                before.push_str("Script output:\n");
            }
        }
        let after = suffix.map(|s| format!("\n\n{s}")).unwrap_or_default();
        let mut head = String::new();
        for part in [&before, &self.prefix, &after] {
            let piece = slice_utf8_head(part, PREFIX_BYTES - head.len());
            head.push_str(piece);
            if piece.len() < part.len() {
                break;
            }
        }
        // The tool runtime prepends a one-line diagnostic to failed results.
        let max_lines = DEFAULT_MAX_LINES - usize::from(failed);
        let max_bytes = MAX_INLINE_BYTES - if failed { 96 } else { 0 };
        if head.len() <= max_bytes && head.matches('\n').count() < max_lines {
            return ScriptOutput {
                content: head,
                truncated: false,
                log_lines: if failed {
                    self.prefix.lines().count()
                } else {
                    0
                },
            };
        }
        let spill = self.spill.take();
        let prefix = if spill.is_none() {
            self.prefix.clone()
        } else {
            String::new()
        };
        let path = archive(before.clone(), prefix, spill, after).await;
        let saved = path
            .map(|p| format!(" Full output saved to: {}", p.display()))
            .unwrap_or_default();
        let footer = format!("\n\n[Truncated.{saved}]");
        let lines = max_lines - footer.matches('\n').count();
        if !failed {
            // Keep a useful preview even when the return value is one long line.
            let preview = slice_utf8_head(&head, max_bytes.saturating_sub(footer.len()));
            let preview = preview
                .match_indices('\n')
                .nth(lines - 1)
                .map_or(preview, |(end, _)| &preview[..end]);
            return ScriptOutput {
                content: format!("{preview}{footer}"),
                truncated: true,
                log_lines: 0,
            };
        }

        // A full, unbounded exception (after) belongs only in the archive on overflow.
        let bytes = max_bytes.saturating_sub(before.len() + footer.len());
        let lines = lines.saturating_sub(before.matches('\n').count());
        let logs = if self.has_lines {
            self.failure_logs(bytes, lines)
        } else {
            String::new()
        };
        ScriptOutput {
            content: format!("{before}{logs}{footer}"),
            truncated: true,
            log_lines: logs.lines().count(),
        }
    }

    fn failure_logs(&mut self, bytes: usize, lines: usize) -> String {
        if self.tail.is_empty()
            && self.prefix.len() <= bytes
            && self.prefix.split('\n').count() <= lines
        {
            return std::mem::take(&mut self.prefix);
        }
        const GAP: &str = "\n[... script output omitted ...]\n";
        if bytes < GAP.len() || lines < 3 {
            return String::new();
        }
        let tail = if self.tail.is_empty() {
            &self.prefix
        } else {
            // The ring may begin in the middle of a UTF-8 scalar, never end in one.
            let raw = self.tail.make_contiguous();
            let start = raw
                .iter()
                .position(|b| b & 0xc0 != 0x80)
                .unwrap_or(raw.len());
            std::str::from_utf8(&raw[start..]).expect("log bytes come from UTF-8 strings")
        };
        let bytes = bytes - GAP.len();
        let head_lines = ((lines - 1) / 3).max(1);
        let tail_lines = lines - 1 - head_lines;
        // Keep full lines when the line limit binds. A byte limit can split a long
        // line on either side of the explicit gap, including a line ending in `\n`.
        let head = slice_utf8_head(&self.prefix, bytes / 3);
        let head = head
            .match_indices('\n')
            .nth(head_lines - 1)
            .map_or(head, |(i, _)| &head[..i]);
        let tail = slice_utf8_tail(tail, bytes - head.len());
        let tail = tail
            .rmatch_indices('\n')
            .nth(tail_lines - 1)
            .map_or(tail, |(i, _)| &tail[i + 1..]);
        format!("{head}{GAP}{tail}")
    }
}

pub(super) struct ScriptOutput {
    pub content: String,
    pub truncated: bool,
    pub log_lines: usize,
}

async fn archive(
    before: String,
    prefix: String,
    spill: Option<Spill>,
    after: String,
) -> Option<PathBuf> {
    tokio::task::spawn_blocking(move || -> io::Result<PathBuf> {
        let (path, mut archive) = create_temp_output_file_sync("mizar-codemode-")?;
        let result = (|| {
            archive.write_all(before.as_bytes())?;
            if let Some(spill) = spill {
                drop(spill.sender);
                let writer = spill
                    .writer
                    .ok_or_else(|| io::Error::other("unable to start log writer"))?;
                let (mut file, _path) = writer
                    .join()
                    .map_err(|_| io::Error::other("log writer stopped"))??;
                io::copy(&mut file, &mut archive)?;
            } else {
                archive.write_all(prefix.as_bytes())?;
            }
            archive.write_all(after.as_bytes())?;
            archive.flush()
        })();
        if let Err(err) = result {
            drop(archive);
            let _ = std::fs::remove_file(path);
            return Err(err);
        }
        Ok(path)
    })
    .await
    .ok()
    .and_then(Result::ok)
}
