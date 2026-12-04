use std::fs::File;
use std::io::{self, BufWriter, Seek, Write};
use std::path::PathBuf;
use std::sync::mpsc::{SyncSender, sync_channel};
use std::thread::JoinHandle;

use mizar_tools::truncate::{
    DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES, create_temp_output_file_sync, format_size,
    slice_utf8_head, truncate_head,
};

// An extra scalar distinguishes an exact fit from a line crossing the byte boundary.
const PREFIX_BYTES: usize = DEFAULT_MAX_BYTES + 4;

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
}

impl ScriptLogs {
    pub fn push(&mut self, line: String) {
        if self.spill.is_none() {
            let separator = usize::from(self.has_lines);
            if separator + line.len() > PREFIX_BYTES - self.prefix.len() {
                self.spill = Some(Spill::new(self.prefix.clone(), self.has_lines));
            }
            if self.has_lines && self.prefix.len() < PREFIX_BYTES {
                self.prefix.push('\n');
            }
            self.prefix
                .push_str(slice_utf8_head(&line, PREFIX_BYTES - self.prefix.len()));
        }
        if let Some(spill) = &self.spill {
            let _ = spill.sender.send(line);
        }
        self.has_lines = true;
    }

    pub async fn finish(
        self,
        mut before: String,
        failed: bool,
        suffix: Option<String>,
    ) -> (String, bool) {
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
        let trunc = truncate_head(&head, DEFAULT_MAX_LINES, DEFAULT_MAX_BYTES);
        if !trunc.truncated {
            return (trunc.content, false);
        }
        let path = tokio::task::spawn_blocking(move || -> io::Result<PathBuf> {
            let (path, mut archive) = create_temp_output_file_sync("mizar-codemode-")?;
            let result = (|| {
                archive.write_all(before.as_bytes())?;
                if let Some(spill) = self.spill {
                    drop(spill.sender);
                    let writer = spill
                        .writer
                        .ok_or_else(|| io::Error::other("unable to start log writer"))?;
                    let (mut file, _path) = writer
                        .join()
                        .map_err(|_| io::Error::other("log writer stopped"))??;
                    io::copy(&mut file, &mut archive)?;
                } else {
                    archive.write_all(self.prefix.as_bytes())?;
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
        .and_then(Result::ok);
        let saved = path
            .map(|p| format!(" Full output saved to: {}", p.display()))
            .unwrap_or_default();
        (
            format!(
                "{}\n\n[Truncated to {} lines / {}.{}]",
                trunc.content,
                trunc.output_lines,
                format_size(DEFAULT_MAX_BYTES),
                saved
            ),
            true,
        )
    }
}
