//! 提交时 `@` 文件/目录/图片引用展开、`agent/pre-step` 钩子与 `FileMentionsPlugin`。
//!
//! 保留用户输入原文在 `SessionEvent::User` 中（气泡只渲染用户所写），
//! 同时把解析得到的 `<attached-file ...>`、`<attached-directory ...>` 与图片附件
//! 以 `SessionEvent::ContextNotice { source: "file-mentions", .. }` 注入本轮模型上下文。

use std::collections::{BinaryHeap, HashMap};
use std::fmt;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use cordis::{
    BoxError, BoxFuture, Cleanup, Context, CordisError, DisposableHandle, Inject, Plugin,
};
use mizar_agent_loop::{AgentPreStepEvent, EVENT_AGENT_PRE_STEP};
use mizar_client_core::{
    ClientEvent, FILE_MENTIONS_SOURCE, MentionToken, NoticeLevel, PLUGIN_FILE_MENTIONS,
    extract_mentions, ui_format, ui_text,
};
use mizar_llm::{ImageAttachment, LlmContextExt, MAX_IMAGES_PER_MESSAGE};
use mizar_session::SessionEvent;
use mizar_tools_coding::path_utils::resolve_read_path_with_extra;
use tokio::io::AsyncReadExt;
use tokio::sync::{Semaphore, mpsc};
use tokio_util::sync::CancellationToken;

/// 单文件最大附着字符数（防止误 `@` 大文件挤爆上下文）。
pub const MENTION_MAX_FILE_CHARS: usize = 50_000;
/// 单条消息所有 `@` 附件共享的总字符预算。
pub const MENTION_MAX_TOTAL_CHARS: usize = 200_000;
/// 目录列举最大条目数。
pub const MENTION_MAX_DIR_ENTRIES: usize = 200;
/// 单文本文件读取上限（16 MiB），避免超大二进制文件引发内存膨胀。
const MENTION_MAX_READ_BYTES: u64 = 16 * 1024 * 1024;
// Bound concurrent file reads and image decoders across sessions.
static FILE_READERS: Semaphore = Semaphore::const_new(4);

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MentionExpansionResult {
    pub blocks: Vec<String>,
    pub images: Vec<ImageAttachment>,
    pub image_paths: Vec<String>,
    pub attached: Vec<String>,
    pub missing: Vec<String>,
    pub errors: Vec<String>,
}

/// `FileMentionsPlugin` 插件配置：绑定工作区边界与客户端事件投递通道。
#[derive(Clone)]
pub struct FileMentionsConfig {
    pub workspace: PathBuf,
    pub restrict_to_workspace: bool,
    pub emit: Arc<dyn Fn(ClientEvent) + Send + Sync>,
}

impl fmt::Debug for FileMentionsConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileMentionsConfig")
            .field("workspace", &self.workspace)
            .field("restrict_to_workspace", &self.restrict_to_workspace)
            .finish_non_exhaustive()
    }
}

impl FileMentionsConfig {
    pub fn new(
        workspace: impl Into<PathBuf>,
        restrict_to_workspace: bool,
        tx: mpsc::UnboundedSender<ClientEvent>,
    ) -> Self {
        Self::with_callback(workspace, restrict_to_workspace, move |ev| {
            let _ = tx.send(ev);
        })
    }

    pub fn with_callback<F>(
        workspace: impl Into<PathBuf>,
        restrict_to_workspace: bool,
        emit: F,
    ) -> Self
    where
        F: Fn(ClientEvent) + Send + Sync + 'static,
    {
        Self {
            workspace: workspace.into(),
            restrict_to_workspace,
            emit: Arc::new(emit),
        }
    }
}

/// 官方客户端文件/目录/图片 `@` 引用展开 Cordis 插件（依赖 `llm` 探测视觉能力）。
#[derive(Default, Clone, Copy)]
pub struct FileMentionsPlugin;

impl Plugin for FileMentionsPlugin {
    type Config = FileMentionsConfig;

    fn name(&self) -> Option<&str> {
        Some(PLUGIN_FILE_MENTIONS)
    }

    fn inject(&self) -> Inject {
        Inject::from(["llm"])
    }

    fn apply(
        &self,
        ctx: Context,
        config: Self::Config,
    ) -> BoxFuture<'static, Result<Option<Cleanup>, BoxError>> {
        Box::pin(async move {
            let _ = ctx.llm()?;
            let c = ctx.clone();
            ctx.effect("mizar-client-file-mentions", move || {
                let emit = Arc::clone(&config.emit);
                let handle = register_mention_hook_with(
                    &c,
                    config.workspace,
                    config.restrict_to_workspace,
                    move |ev| emit(ev),
                )?;
                Ok::<_, CordisError>(Some(Cleanup::async_fn(move || async move {
                    handle.dispose().await;
                })))
            })?;
            Ok(None)
        })
    }
}

fn escape_xml_attr(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn truncate_chars(text: &str, max_chars: usize) -> (&str, bool) {
    if let Some((byte_idx, _)) = text.char_indices().nth(max_chars) {
        (&text[..byte_idx], true)
    } else {
        (text, false)
    }
}

#[derive(Default)]
struct TextPrefix {
    text: String,
    chars: usize,
    truncated: bool,
}

impl TextPrefix {
    fn push_str(&mut self, text: &str, cap: usize) {
        let (prefix, truncated) = truncate_chars(text, cap - self.chars);
        self.text.push_str(prefix);
        self.chars += prefix.chars().count();
        self.truncated |= truncated;
    }

    fn push(&mut self, ch: char, cap: usize) {
        if self.chars < cap {
            self.text.push(ch);
            self.chars += 1;
        } else {
            self.truncated = true;
        }
    }
}

enum FileAttachment {
    Text {
        attributes: String,
        body: TextPrefix,
    },
    Image(ImageAttachment),
    ImageError(String),
}

fn read_text_attachment(
    mut reader: impl Read,
    range: Option<(usize, usize)>,
    cap: usize,
    cancel: &CancellationToken,
) -> Option<FileAttachment> {
    let mut whole = TextPrefix::default();
    let mut selected = TextPrefix::default();
    let mut line = 1;
    let mut pending_cr = false;
    let mut buf = [0; 8192];
    let mut carry = 0;
    let mut total = 0;
    let mut first = true;
    loop {
        if cancel.is_cancelled() {
            return None;
        }
        let n = match reader.read(&mut buf[carry..]) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        };
        total += n as u64;
        if total > MENTION_MAX_READ_BYTES {
            return None;
        }
        let len = carry + n;
        let mut chunk = match std::str::from_utf8(&buf[..len]) {
            Ok(text) => text,
            Err(err) if err.error_len().is_none() => {
                std::str::from_utf8(&buf[..err.valid_up_to()]).ok()?
            }
            Err(_) => return None,
        };
        let valid = chunk.len();
        if first && valid > 0 {
            chunk = chunk.strip_prefix('\u{feff}').unwrap_or(chunk);
            first = false;
        }
        if range.is_none_or(|(start, _)| line < start) {
            whole.push_str(chunk, cap);
        }
        if let Some((start, end)) = range {
            for ch in chunk.chars() {
                if line > end {
                    break;
                }
                if ch == '\n' {
                    if (start..end).contains(&line) {
                        selected.push('\n', cap);
                    }
                    pending_cr = false;
                    line += 1;
                } else if line >= start {
                    // split('\n') strips one trailing CR, including at EOF or a chunk boundary.
                    if pending_cr {
                        selected.push('\r', cap);
                    }
                    pending_cr = ch == '\r';
                    if !pending_cr {
                        selected.push(ch, cap);
                    }
                }
            }
        }
        buf.copy_within(valid..len, 0);
        carry = len - valid;
    }
    if carry != 0 {
        return None;
    }
    let (attributes, body) = match range {
        Some((start, end)) if start > line => {
            let plural = if line == 1 { "" } else { "s" };
            (
                format!(
                    " lines=\"{start}-{end}\" note=\"requested lines beyond EOF (file has {line} line{plural}); whole file attached\""
                ),
                whole,
            )
        }
        Some((start, end)) => {
            let end = end.min(line);
            let label = if start == end {
                start.to_string()
            } else {
                format!("{start}-{end}")
            };
            (format!(" lines=\"{label}\""), selected)
        }
        None => (String::new(), whole),
    };
    Some(FileAttachment::Text { attributes, body })
}

fn read_file_attachment(
    path: &Path,
    range: Option<(usize, usize)>,
    cap: usize,
    cancel: &CancellationToken,
) -> Option<FileAttachment> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut head = Vec::with_capacity(16);
    Read::by_ref(&mut file)
        .take(16)
        .read_to_end(&mut head)
        .ok()?;
    let len = file.metadata().ok()?.len();
    if crate::images::sniff_image_format(&head).is_some() {
        let limit = mizar_image::MAX_IMAGE_INPUT_BYTES;
        let too_large = || {
            Some(FileAttachment::ImageError(
                ui_text("图片文件超过 32 MiB 读取上限", "Image exceeds 32 MiB").to_string(),
            ))
        };
        if len > limit as u64 {
            return too_large();
        }
        file.take((limit + 1 - head.len()) as u64)
            .read_to_end(&mut head)
            .ok()?;
        if head.len() > limit {
            return too_large();
        }
        if cancel.is_cancelled() {
            return None;
        }
        return Some(match crate::images::process_image_bytes(&head) {
            Ok(image) => FileAttachment::Image(image.attachment),
            Err(err) => FileAttachment::ImageError(err.to_string()),
        });
    }
    if len > MENTION_MAX_READ_BYTES {
        return None;
    }
    read_text_attachment(
        Read::chain(io::Cursor::new(head), file).take(MENTION_MAX_READ_BYTES + 1),
        range,
        cap,
        cancel,
    )
}

async fn try_resolve_mention(
    workspace: &Path,
    raw: &str,
    restrict_to_workspace: bool,
) -> Option<(PathBuf, std::fs::Metadata)> {
    let path = resolve_read_path_with_extra(workspace, raw, restrict_to_workspace, &[])
        .await
        .ok()?;
    let meta = tokio::fs::metadata(&path).await.ok()?;
    Some((path, meta))
}

async fn resolve_mention_with_fallback(
    workspace: &Path,
    mention: &MentionToken,
    restrict_to_workspace: bool,
) -> Option<(PathBuf, std::fs::Metadata, bool)> {
    // strip-first + literal-fallback（兼容文件名本身含 `#L...` 的文件）
    if let Some((path, meta)) =
        try_resolve_mention(workspace, &mention.path, restrict_to_workspace).await
    {
        return Some((path, meta, false));
    }
    let lit = mention.literal.as_deref()?;
    let (path, meta) = try_resolve_mention(workspace, lit, restrict_to_workspace).await?;
    Some((path, meta, true))
}

async fn read_directory_listing(target: &Path) -> Option<String> {
    let mut rd = tokio::fs::read_dir(target).await.ok()?;
    let mut entries = BinaryHeap::with_capacity(MENTION_MAX_DIR_ENTRIES);
    let mut total = 0;
    while let Ok(Some(entry)) = rd.next_entry().await {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == ".git" || name == ".DS_Store" {
            continue;
        }
        let is_dir = entry.file_type().await.is_ok_and(|ft| ft.is_dir());
        let name = if is_dir { format!("{name}/") } else { name };
        total += 1;
        if entries.len() < MENTION_MAX_DIR_ENTRIES {
            entries.push(name);
        } else if let Some(mut largest) = entries.peek_mut()
            && name < *largest
        {
            *largest = name;
        }
    }
    let mut listing = entries.into_sorted_vec();
    if total > MENTION_MAX_DIR_ENTRIES {
        listing.push(format!("… ({} more)", total - MENTION_MAX_DIR_ENTRIES));
    }
    Some(listing.join("\n"))
}

/// 快速探测文本中的 `@` 引用是否包含受支持的魔数图片文件（用于在不支持视觉的模型上预检拦截）。
pub async fn mentions_resolve_any_image(
    workspace: &Path,
    restrict_to_workspace: bool,
    text: &str,
) -> bool {
    for mention in extract_mentions(text) {
        let Some((target, meta, _)) =
            resolve_mention_with_fallback(workspace, &mention, restrict_to_workspace).await
        else {
            continue;
        };
        if meta.is_file() {
            let Ok(file) = tokio::fs::File::open(&target).await else {
                continue;
            };
            let mut head = Vec::with_capacity(16);
            if file.take(16).read_to_end(&mut head).await.is_ok()
                && crate::images::sniff_image_format(&head).is_some()
            {
                return true;
            }
        }
    }
    false
}

/// 解析用户文本中的所有 `@` 引用，按出现顺序生成 `<attached-file>` / `<attached-directory>` 块及图片附件。
pub async fn expand_text_mentions(
    workspace: &Path,
    restrict_to_workspace: bool,
    text: &str,
    cancel: &CancellationToken,
) -> MentionExpansionResult {
    let mentions = extract_mentions(text);
    let mut out = MentionExpansionResult::default();
    if mentions.is_empty() {
        return out;
    }

    let mut budget = MENTION_MAX_TOTAL_CHARS;

    for mention in mentions {
        if cancel.is_cancelled() || budget == 0 {
            break;
        }
        let display = mention
            .literal
            .as_deref()
            .unwrap_or(&mention.path)
            .to_string();

        let Some((target, meta, literal_fallback)) =
            resolve_mention_with_fallback(workspace, &mention, restrict_to_workspace).await
        else {
            out.missing.push(display);
            continue;
        };

        let shown_path = if literal_fallback {
            display.clone()
        } else if mention.path.starts_with('~') {
            target.display().to_string()
        } else {
            mention.path.clone()
        };
        let shown_attr = escape_xml_attr(&shown_path);

        if meta.is_file() {
            let cap = MENTION_MAX_FILE_CHARS.min(budget);
            let range = mention
                .start_line
                .zip(mention.end_line)
                .filter(|_| !literal_fallback);
            let permit = tokio::select! {
                _ = cancel.cancelled() => break,
                permit = FILE_READERS.acquire() => permit.unwrap(),
            };
            let token = cancel.clone();
            let attachment = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                read_file_attachment(&target, range, cap, &token)
            })
            .await;
            if cancel.is_cancelled() {
                break;
            }
            match attachment {
                Ok(Some(FileAttachment::Text { attributes, body })) => {
                    budget -= body.chars;
                    let suffix = if body.truncated {
                        "\n[… truncated]"
                    } else {
                        ""
                    };
                    out.blocks.push(format!(
                        "<attached-file path=\"{shown_attr}\"{attributes}>\n{}{suffix}\n</attached-file>",
                        body.text
                    ));
                    out.attached.push(display);
                }
                Ok(Some(FileAttachment::Image(image))) => {
                    out.images.push(image);
                    out.image_paths.push(shown_path);
                    out.attached.push(display);
                }
                Ok(Some(FileAttachment::ImageError(err))) => {
                    out.errors.push(format!("{display}（{err}）"))
                }
                Ok(None) => out.missing.push(display),
                Err(err) => out.errors.push(format!("{display}（{err}）")),
            }
            continue;
        }

        if meta.is_dir() {
            let Some(raw_listing) = read_directory_listing(&target).await else {
                out.missing.push(display);
                continue;
            };
            let (clipped, truncated) = truncate_chars(&raw_listing, budget);
            budget = budget.saturating_sub(clipped.chars().count());
            let suffix = if truncated { "\n[… truncated]" } else { "" };
            out.blocks.push(format!(
                "<attached-directory path=\"{shown_attr}\">\n{clipped}{suffix}\n</attached-directory>"
            ));
            out.attached.push(display);
            continue;
        }

        out.missing.push(display);
    }

    out
}

fn model_supports_images(ctx: &Context, provider: Option<&str>, model: Option<&str>) -> bool {
    let Ok(llm) = ctx.llm() else {
        return true;
    };
    llm.provider_infos()
        .into_iter()
        .filter(|prov| provider.is_none_or(|pid| pid == prov.id))
        .flat_map(|prov| prov.models)
        .find(|info| model.is_none_or(|id| id == info.id))
        .is_none_or(|info| info.supports_images())
}

/// 挂载 `agent/pre-step` 监听器：在每轮首次请求模型前，自动展开最新用户消息中的 `@` 引用。
pub fn register_mention_hook(
    ctx: &Context,
    workspace: PathBuf,
    restrict_to_workspace: bool,
    tx: mpsc::UnboundedSender<ClientEvent>,
) -> Result<DisposableHandle, CordisError> {
    register_mention_hook_with(ctx, workspace, restrict_to_workspace, move |ev| {
        let _ = tx.send(ev);
    })
}

/// 挂载 `agent/pre-step` 监听器并通过自定义闭包投递 `ClientEvent`（便于上层包装成 `LoopClientMsg`）。
pub fn register_mention_hook_with<F>(
    ctx: &Context,
    workspace: PathBuf,
    restrict_to_workspace: bool,
    emit: F,
) -> Result<DisposableHandle, CordisError>
where
    F: Fn(ClientEvent) + Clone + Send + Sync + 'static,
{
    let processed_seq_by_session: Arc<Mutex<HashMap<String, u64>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let ctx_hook = ctx.clone();
    let cleanup = Arc::clone(&processed_seq_by_session);
    ctx.on(
        mizar_session::EVENT_SESSION_UNLOADED,
        move |ev: &mizar_session::SessionUnloadedPayload| {
            let sid = &ev.session_id;
            cleanup.lock().unwrap().remove(sid);
        },
    )?;

    ctx.on_serial::<AgentPreStepEvent, (), _, _>(
        EVENT_AGENT_PRE_STEP,
        move |ev: AgentPreStepEvent| {
            let ws = workspace.clone();
            let emit = emit.clone();
            let processed = Arc::clone(&processed_seq_by_session);
            let ctx_hook = ctx_hook.clone();
            async move {
                if ev.cancel.is_cancelled() {
                    return None;
                }

                let sid = ev.session.id.clone();
                let last_done_seq = processed.lock().unwrap().get(&sid).copied().unwrap_or(0);

                let trailing_users: Vec<(u64, String, usize)> =
                    ev.session.with_visible_entries(|entries| {
                        let mut collected = Vec::new();
                        for entry in entries.iter().rev() {
                            if entry.seq <= last_done_seq {
                                break;
                            }
                            match &entry.event {
                                SessionEvent::User { text, images, .. } => {
                                    collected.push((entry.seq, text.clone(), images.len()))
                                }
                                SessionEvent::ContextNotice { source, .. }
                                    if source != FILE_MENTIONS_SOURCE => {}
                                SessionEvent::ContextNotice { .. }
                                | SessionEvent::Assistant { .. }
                                | SessionEvent::ToolResult { .. }
                                | SessionEvent::Compaction { .. }
                                | SessionEvent::ToolResultPrune { .. }
                                | SessionEvent::BashExecution { .. }
                                | SessionEvent::ActiveTools { .. } | SessionEvent::Selection { .. }
                                | SessionEvent::Trace { .. } => break,
                            }
                        }
                        collected.reverse();
                        collected
                    });

                if trailing_users.is_empty() {
                    return None;
                }

                let max_seq = trailing_users.iter().map(|(s, _, _)| *s).max().unwrap_or(0);
                let existing_images: usize = trailing_users.iter().map(|(_, _, n)| *n).sum();
                let combined_text = trailing_users
                    .iter()
                    .map(|(_, t, _)| t.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");

                let mut result =
                    expand_text_mentions(&ws, restrict_to_workspace, &combined_text, &ev.cancel)
                        .await;

                if ev.cancel.is_cancelled() {
                    return None;
                }

                if !result.images.is_empty()
                    && !model_supports_images(
                        &ctx_hook,
                        ev.provider.as_deref(),
                        ev.model.as_deref(),
                    )
                {
                    let model_name = ev.model.as_deref().unwrap_or(ui_text("当前模型", "current model"));
                    emit(ClientEvent::Notice {
                        level: NoticeLevel::Error,
                        text: ui_format!(
                            "当前模型 {model_name} 不支持图片输入，已取消 `@` 图片发送（{}）", "{model_name} cannot accept images. Cancelled @ attachment: {}",
                            result.image_paths.join(", ")
                        ),
                    });
                    ev.cancel.cancel();
                    return None;
                }

                processed.lock().unwrap().insert(sid, max_seq);

                if existing_images + result.images.len() > MAX_IMAGES_PER_MESSAGE {
                    let allowed = MAX_IMAGES_PER_MESSAGE.saturating_sub(existing_images);
                    let skipped = result.images.len() - allowed;
                    result.images.truncate(allowed);
                    result.image_paths.truncate(allowed);
                    emit(ClientEvent::Notice {
                        level: NoticeLevel::Warn,
                        text: ui_format!(
                            "单条消息最多附加 {MAX_IMAGES_PER_MESSAGE} 张图片，已跳过超出上限的 {skipped} 张 `@` 图片", "Image limit: {MAX_IMAGES_PER_MESSAGE}. Skipped {skipped} @ images."
                        ),
                    });
                }

                let mut notice_sections = result.blocks;
                for path in &result.image_paths {
                    notice_sections.push(format!(
                        "<attached-image path=\"{}\" />",
                        escape_xml_attr(path)
                    ));
                }

                if !notice_sections.is_empty() || !result.images.is_empty() {
                    ev.session.append(SessionEvent::ContextNotice {
                        source: FILE_MENTIONS_SOURCE.to_string(),
                        text: notice_sections.join("\n\n"),
                        images: result.images,
                    });
                }

                if !result.attached.is_empty() {
                    emit(ClientEvent::Flash(ui_format!(
                        "✓ 已附加 {} 个 @ 引用", "Attached {} @ references",
                        result.attached.len()
                    )));
                }
                if !result.errors.is_empty() {
                    emit(ClientEvent::Notice {
                        level: NoticeLevel::Error,
                        text: ui_format!("@ 图片处理失败：{}", "Image attachment failed: {}", result.errors.join("; ")),
                    });
                }
                if !result.missing.is_empty() {
                    emit(ClientEvent::Notice {
                        level: NoticeLevel::Warn,
                        text: ui_format!("未找到或无法读取 @ 引用：{}", "Missing or unreadable @ references: {}", result.missing.join(", ")),
                    });
                }

                None
            }
        },
    )
}
