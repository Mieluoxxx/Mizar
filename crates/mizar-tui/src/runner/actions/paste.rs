//! 剪贴板读取、文件引用格式化与拖拽/多图异步粘贴准备。

use mizar_client_core::{ui_format, ui_text};
use std::path::{Path, PathBuf};

use crate::clipboard::ClipboardContent;
use mizar_client::images;
use mizar_tui_ui::app::{AppState, NoticeLevel};

use super::ActionCtx;
use crate::clipboard;

fn clipboard_disabled_flash() -> &'static str {
    ui_text(
        "剪贴板扩展已禁用（disabledPlugins 包含 tui-clipboard）",
        "Clipboard disabled (tui-clipboard in disabledPlugins)",
    )
}

fn format_clipboard_file_ref(workspace: &Path, path: &Path) -> String {
    let display = path
        .strip_prefix(workspace)
        .ok()
        .map(|rel| rel.display().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| path.display().to_string());
    if display.chars().any(char::is_whitespace) {
        format!("@\"{display}\"")
    } else {
        format!("@{display}")
    }
}

pub(crate) enum PastePart {
    Image(images::ProcessedImage),
    Text(String),
    FileRefs(String),
    Error(String),
}

type PreparedPaste = Result<Vec<PastePart>, clipboard::ClipboardError>;

enum PastedImageRead {
    Image(Vec<u8>),
    TooLarge,
    NotImage,
    OverLimit,
}

fn read_pasted_image(path: &Path, available: bool) -> PastedImageRead {
    use std::io::Read;
    const LIMIT: u64 = images::MAX_IMAGE_INPUT_BYTES as u64;
    // Check before open: clipboard paths can also name directories, FIFOs and devices.
    if !std::fs::metadata(path).ok().is_some_and(|m| m.is_file()) {
        return PastedImageRead::NotImage;
    }
    let Ok(mut file) = std::fs::File::open(path) else {
        return PastedImageRead::NotImage;
    };
    let Ok(meta) = file.metadata() else {
        return PastedImageRead::NotImage;
    };
    if !meta.is_file() {
        return PastedImageRead::NotImage;
    }
    let mut bytes = Vec::with_capacity(16);
    if (&mut file).take(16).read_to_end(&mut bytes).is_err()
        || images::sniff_image_format(&bytes).is_none()
    {
        return PastedImageRead::NotImage;
    }
    if !available {
        return PastedImageRead::OverLimit;
    }
    if meta.len() > LIMIT {
        return PastedImageRead::TooLarge;
    }
    if file
        .take(LIMIT + 1 - bytes.len() as u64)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return PastedImageRead::NotImage;
    }
    if bytes.len() as u64 > LIMIT {
        PastedImageRead::TooLarge
    } else {
        PastedImageRead::Image(bytes)
    }
}

#[derive(Clone, Copy)]
enum PasteTarget {
    Prompt,
    Bash,
    Literal,
}

impl PasteTarget {
    fn for_app(app: &AppState) -> Self {
        if app.bash_mode().is_some() {
            Self::Bash
        } else if app.accepts_image_paste() {
            Self::Prompt
        } else {
            Self::Literal
        }
    }
}

/// 原生文件列表允许混合图片和 @ 引用；自动识别的文本必须全部命中，否则原样插入。
fn prepare_paths(
    workspace: &Path,
    available: usize,
    paths: Vec<PathBuf>,
    raw: Option<String>,
) -> Vec<PastePart> {
    let mut refs = Vec::new();
    let mut parts = Vec::new();
    let mut images = 0;
    let mut warned_limit = false;
    for path in paths {
        match read_pasted_image(&path, images < available) {
            PastedImageRead::OverLimit => {
                if !warned_limit {
                    parts.push(PastePart::Error(ui_format!(
                        "单条消息最多附加 {} 张图片（已达上限，已跳过多余图片）",
                        "Image limit: {} per message. Skipped extras.",
                        mizar_llm::MAX_IMAGES_PER_MESSAGE
                    )));
                    warned_limit = true;
                }
            }
            PastedImageRead::Image(bytes) => match images::process_image_bytes(&bytes) {
                Ok(img) => {
                    parts.push(PastePart::Image(img));
                    images += 1;
                }
                Err(err) => parts.push(PastePart::Error(ui_format!(
                    "图片 `{}` 处理失败：{err}",
                    "Could not process image `{}`: {err}",
                    path.display()
                ))),
            },
            PastedImageRead::TooLarge => {
                parts.push(PastePart::Error(ui_format!(
                    "图片 `{}` 超过 32MB 大小限制，已跳过",
                    "Skipped image `{}` (over 32 MB)",
                    path.display()
                )));
            }
            PastedImageRead::NotImage => {
                if let Some(text) = raw {
                    return vec![PastePart::Text(text)];
                }
                refs.push(format_clipboard_file_ref(workspace, &path));
            }
        }
    }
    if !refs.is_empty() {
        parts.push(PastePart::FileRefs(refs.join(" ")));
    }
    parts
}

async fn prepare_paste(
    workspace: PathBuf,
    available: usize,
    target: PasteTarget,
    content: Result<ClipboardContent, clipboard::ClipboardError>,
) -> PreparedPaste {
    let content = content?;
    tokio::task::spawn_blocking(move || match (target, content) {
        (PasteTarget::Prompt, ClipboardContent::Text(text)) => {
            match clipboard::pasted_path_candidates(&text) {
                Some(paths) => prepare_paths(&workspace, available, paths, Some(text)),
                None => vec![PastePart::Text(text)],
            }
        }
        (PasteTarget::Prompt, ClipboardContent::Files(paths)) => {
            prepare_paths(&workspace, available, paths, None)
        }
        (
            PasteTarget::Prompt,
            ClipboardContent::Image {
                bytes,
                source_label,
            },
        ) => {
            vec![match images::process_image_bytes(&bytes) {
                Ok(image) => PastePart::Image(image),
                Err(err) => PastePart::Error(ui_format!(
                    "剪贴板图片处理失败（{source_label}）：{err}",
                    "Could not process clipboard image ({source_label}): {err}"
                )),
            }]
        }
        (_, ClipboardContent::Text(text)) => vec![PastePart::Text(text)],
        (_, ClipboardContent::Files(paths)) => {
            let args = paths
                .iter()
                .map(|path| {
                    let path = path.to_string_lossy();
                    if matches!(target, PasteTarget::Bash) {
                        crate::runner::shell_quote_arg(&path)
                    } else {
                        path.into_owned()
                    }
                })
                .collect::<Vec<_>>();
            vec![PastePart::Text(args.join(" "))]
        }
        (_, ClipboardContent::Image { .. }) => vec![PastePart::Error(
            ui_text(
                "命令参数或文件引用中不能粘贴图片附件",
                "Cannot paste images in commands or file references",
            )
            .into(),
        )],
    })
    .await
    .map_err(|e| clipboard::ClipboardError::CommandFailed(e.to_string()))
}

pub(in crate::runner) fn apply_prepared_paste(app: &mut AppState, result: PreparedPaste) {
    if !app.features.clipboard {
        app.set_flash(clipboard_disabled_flash());
        return;
    }
    match result {
        Err(clipboard::ClipboardError::Empty) => app.set_flash(ui_text(
            "剪贴板为空，或没有可粘贴的图片/文本",
            "No image or text on clipboard",
        )),
        Err(err) => {
            let msg = ui_format!("剪贴板读取失败：{err}", "Could not read clipboard: {err}");
            app.set_flash(msg.clone());
            app.push_notice(NoticeLevel::Warn, msg);
        }
        Ok(parts) => {
            for part in parts {
                match part {
                    PastePart::Image(img) => {
                        app.insert_pasted_image(img.marker_suffix().as_deref(), img.attachment);
                    }
                    PastePart::Text(text) => app.handle_paste(&text),
                    PastePart::FileRefs(refs) => {
                        if !app.input.is_empty() && !app.input.text().ends_with(char::is_whitespace)
                        {
                            app.input.insert_char(' ');
                        }
                        app.input.insert_paste(&refs);
                        app.input.insert_char(' ');
                        app.sync_input_completion_overlay();
                    }
                    PastePart::Error(msg) => {
                        app.set_flash(msg.clone());
                        app.push_notice(NoticeLevel::Error, msg);
                    }
                }
            }
        }
    }
}

pub(in crate::runner) type PasteJobs = tokio::task::JoinSet<(u64, PreparedPaste)>;

impl ActionCtx<'_> {
    pub(super) fn start_paste(&mut self, candidate: Option<String>) {
        if !self.app.features.clipboard {
            self.app.set_flash(clipboard_disabled_flash());
            return;
        }
        if candidate.is_none() && clipboard::native_unreachable() {
            self.terminal.session.pause();
        }
        let workspace = self.app.workspace.clone();
        let generation = self.app.revisions.session;
        let target = PasteTarget::for_app(self.app);
        let available =
            mizar_llm::MAX_IMAGES_PER_MESSAGE.saturating_sub(self.app.input.image_count());
        self.paste_jobs.spawn(async move {
            let content = match candidate {
                Some(text) => Ok(ClipboardContent::Text(text)),
                None => {
                    clipboard::read_clipboard_with_osc5522_hook(|| async {
                        tokio::task::spawn_blocking(clipboard::read_osc5522_from_tty)
                            .await
                            .map_err(|e| clipboard::ClipboardError::CommandFailed(e.to_string()))?
                    })
                    .await
                }
            };
            (
                generation,
                prepare_paste(workspace, available, target, content).await,
            )
        });
    }
}
