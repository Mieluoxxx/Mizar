//! 输入区粘贴图片的终端内联缩略图缓存（基于 `ratatui-image` 自动适配 Kitty / iTerm2 / Sixel / Halfblocks）。

use std::collections::HashMap;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use image::Rgba;
use mizar_llm_types::ImageAttachment;
use ratatui::layout::Size;
use ratatui_image::picker::{Picker, ProtocolType};
use ratatui_image::protocol::Protocol;
use ratatui_image::{FilterType, FontSize, Resize};

use crate::terminal::TerminalGraphicsCaps;
use crate::theme::Rgb8;

/// 每个附件只保留当前尺寸的预览。绘制只登记需求，宿主负责在后台执行耗时工作。
pub struct ImagePreviewStore {
    picker: Picker,
    background_color: Option<Rgba<u8>>,
    entries: HashMap<u64, (Size, PreviewState)>,
    next_request: u64,
}

enum PreviewState {
    Queued(Arc<ImageAttachment>),
    Building(u64),
    // 缓存失败结果，避免损坏的图片在每帧重复解码。
    Ready(Option<Protocol>),
}

pub struct PreviewResult {
    id: u64,
    request: u64,
    protocol: Option<Protocol>,
}

impl Default for ImagePreviewStore {
    fn default() -> Self {
        Self {
            picker: Picker::halfblocks(),
            background_color: None,
            entries: HashMap::new(),
            next_request: 0,
        }
    }
}

impl ImagePreviewStore {
    /// 基于 `TerminalGuard` 单次原子探测得到的图形能力与字体像素尺寸构造适配器，避免重复读写 stdin。
    pub fn from_caps(caps: TerminalGraphicsCaps) -> Self {
        let picker = match caps.cell_size {
            Some((w, h)) => {
                // `from_fontsize` 负责保留 tmux 与 iTerm2 环境变量探测，再叠加实测的 Kitty/Sixel 能力；
                // 优先级保持 Kitty > Iterm2 > Sixel > Halfblocks，避免 iTerm2 被 DA1 的 Sixel 能力覆盖降级。
                #[allow(deprecated)]
                let mut picker = Picker::from_fontsize(FontSize::new(w, h));
                if caps.kitty {
                    picker.set_protocol_type(ProtocolType::Kitty);
                } else if caps.sixel && picker.protocol_type() != ProtocolType::Iterm2 {
                    picker.set_protocol_type(ProtocolType::Sixel);
                } else if picker.tmux_detected() && !caps.kitty && !caps.sixel {
                    // 未执行 tmux passthrough 探测时，屏蔽残余环境变量对 iTerm2 的盲猜以防乱码
                    picker.set_protocol_type(ProtocolType::Halfblocks);
                }
                picker
            }
            None => Picker::halfblocks(),
        };
        Self {
            picker,
            background_color: None,
            entries: HashMap::new(),
            next_request: 0,
        }
    }

    /// 同步透明 PNG 合成底色：Kitty 保持原生透明；iTerm2 仅在不透明主题面板下合成；Sixel / Halfblocks 优先用主题底色回退终端底色。
    pub fn set_background_rgb(&mut self, panel_bg: Option<Rgb8>, terminal_bg: Option<Rgb8>) {
        let next_rgb = match self.picker.protocol_type() {
            ProtocolType::Kitty => None,
            ProtocolType::Iterm2 => panel_bg,
            ProtocolType::Sixel | ProtocolType::Halfblocks => panel_bg.or(terminal_bg),
        };
        let next = next_rgb.map(|c| Rgba([c.r, c.g, c.b, 255]));
        if self.background_color == next {
            return;
        }
        self.background_color = next;
        self.picker.set_background_color(next);
        self.clear();
    }

    /// 按当前终端真实字体宽高比，计算与给定行高视觉呈正方形的缩略图内部列宽。
    pub fn square_inner_width(&self, inner_rows: u16) -> u16 {
        let font = self.picker.font_size();
        let cell_w = u32::from(font.width.max(1));
        let cell_h = u32::from(font.height.max(1));
        ((u32::from(inner_rows) * cell_h + cell_w / 2) / cell_w).clamp(4, 16) as u16
    }

    pub(crate) fn get_or_request(
        &mut self,
        id: u64,
        attachment: &Arc<ImageAttachment>,
        size: Size,
    ) -> Option<&Protocol> {
        let queue = || (size, PreviewState::Queued(Arc::clone(attachment)));
        let entry = self.entries.entry(id).or_insert_with(queue);
        if entry.0 != size {
            *entry = queue();
        }
        match &entry.1 {
            PreviewState::Ready(protocol) => protocol.as_ref(),
            _ => None,
        }
    }

    /// 返回独立的纯计算任务，不让 UI crate 依赖宿主运行时。
    pub fn next_job(&mut self) -> Option<impl FnOnce() -> PreviewResult + Send + 'static> {
        let (&id, (size, state)) = self
            .entries
            .iter_mut()
            .find(|(_, (_, state))| matches!(state, PreviewState::Queued(_)))?;
        let size = *size;
        self.next_request = self.next_request.wrapping_add(1);
        let request = self.next_request;
        let PreviewState::Queued(attachment) =
            std::mem::replace(state, PreviewState::Building(request))
        else {
            return None;
        };
        let picker = self.picker.clone();
        let background = self.background_color;
        Some(move || PreviewResult {
            id,
            request,
            protocol: build_protocol(&picker, background, &attachment, size),
        })
    }

    /// 删除、撤销、尺寸或协议变更后，即使附件 ID 相同也不能接收旧请求的结果。
    pub fn complete(&mut self, result: PreviewResult) -> bool {
        if let Some((_, state)) = self.entries.get_mut(&result.id)
            && matches!(state, PreviewState::Building(request) if *request == result.request)
        {
            *state = PreviewState::Ready(result.protocol);
            return true;
        }
        false
    }

    pub(crate) fn retain_ids(&mut self, active: impl Fn(u64) -> bool) {
        self.entries.retain(|id, _| active(*id));
    }

    /// 切换屏幕模式或外部编辑器恢复后清空缓存，确保 Kitty 虚拟图元重新传输。
    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

fn build_protocol(
    picker: &Picker,
    background_color: Option<Rgba<u8>>,
    attachment: &ImageAttachment,
    max_size: Size,
) -> Option<Protocol> {
    if max_size.width == 0 || max_size.height == 0 {
        return None;
    }
    let bytes = STANDARD.decode(attachment.data.as_bytes()).ok()?;
    let mut dyn_img = image::load_from_memory(&bytes).ok()?;
    // `ratatui-image` 仅在产生 letterbox padding 时叠加 background_color；
    // 先等比缩放到单元格像素盒内再对含 Alpha 图像预合成底色，避免无 padding 透明 PNG 变黑且大幅降低合成像素量。
    if let Some(bg) = background_color
        && dyn_img.color().has_alpha()
    {
        let font = picker.font_size();
        let max_w = (u32::from(max_size.width) * u32::from(font.width.max(1))).max(1);
        let max_h = (u32::from(max_size.height) * u32::from(font.height.max(1))).max(1);
        let resized = dyn_img
            .resize(max_w, max_h, FilterType::Triangle)
            .to_rgba8();
        let mut canvas = image::RgbaImage::from_pixel(resized.width(), resized.height(), bg);
        image::imageops::overlay(&mut canvas, &resized, 0, 0);
        dyn_img = image::DynamicImage::ImageRgba8(canvas);
    }
    picker
        .new_protocol(dyn_img, max_size, Resize::Scale(Some(FilterType::Triangle)))
        .ok()
}
