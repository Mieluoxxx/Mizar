use std::collections::HashMap;
use std::sync::Arc;

use image::Rgba;
use mizar_llm_types::ImageAttachment;
use ratatui::layout::Size;
use ratatui::style::Color;
use ratatui_image::picker::{Picker, ProtocolType};
use ratatui_image::protocol::Protocol;
use ratatui_image::{FilterType, FontSize, Resize};

use crate::terminal::TerminalGraphicsCaps;
use crate::theme::Rgb8;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum PreviewId {
    Attachment(u64),
    Inline {
        source: Arc<str>,
        ink: Color,
    },
    Math {
        generation: u64,
        thinking: bool,
        offset: usize,
        source: Arc<str>,
        ink: Color,
    },
}

pub struct ImagePreviewStore {
    picker: Picker,
    background_color: Option<Rgba<u8>>,
    entries: HashMap<PreviewId, PreviewEntry>,
    next_request: u64,
}

struct PreviewEntry {
    size: Size,
    state: PreviewState,
    visible: bool,
}

enum PreviewState {
    Queued(Option<Arc<ImageAttachment>>),
    Building(u64),
    Ready(Option<Protocol>),
}

pub struct PreviewResult {
    id: PreviewId,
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
    pub fn from_caps(caps: TerminalGraphicsCaps) -> Self {
        let picker = match caps.cell_size {
            Some((w, h)) => {
                #[allow(deprecated)]
                let mut picker = Picker::from_fontsize(FontSize::new(w, h));
                if caps.kitty {
                    picker.set_protocol_type(ProtocolType::Kitty);
                } else if caps.sixel && picker.protocol_type() != ProtocolType::Iterm2 {
                    picker.set_protocol_type(ProtocolType::Sixel);
                } else if picker.tmux_detected() && !caps.kitty && !caps.sixel {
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
        self.request(PreviewId::Attachment(id), Some(attachment), size)
    }

    pub(crate) fn supports_math(&self) -> bool {
        self.picker.protocol_type() != ProtocolType::Halfblocks
    }

    pub(crate) fn inline_formula(
        &mut self,
        formula: &crate::markdown::math::InlineFormula,
        ink: Color,
    ) -> Option<&Protocol> {
        let id = PreviewId::Inline {
            source: formula.source.clone(),
            ink,
        };
        self.request(id, None, Size::new(formula.width, 1))
    }

    pub(crate) fn formula(
        &mut self,
        generation: u64,
        header: &crate::markdown::DiagramHeader,
        source: &str,
        ink: Color,
        size: Size,
    ) -> Option<&Protocol> {
        let id = PreviewId::Math {
            generation,
            thinking: header.thinking,
            offset: header.source.start,
            source: Arc::from(source),
            ink,
        };
        self.request(id, None, size)
    }

    fn request(
        &mut self,
        id: PreviewId,
        attachment: Option<&Arc<ImageAttachment>>,
        size: Size,
    ) -> Option<&Protocol> {
        let queue = || PreviewEntry {
            size,
            state: PreviewState::Queued(attachment.cloned()),
            visible: true,
        };
        let entry = self.entries.entry(id).or_insert_with(queue);
        if entry.size != size {
            *entry = queue();
        }
        entry.visible = true;
        match &entry.state {
            PreviewState::Ready(protocol) => protocol.as_ref(),
            _ => None,
        }
    }

    pub fn next_job(&mut self) -> Option<impl FnOnce() -> PreviewResult + Send + 'static> {
        let (id, entry) = self
            .entries
            .iter_mut()
            .find(|(_, entry)| matches!(entry.state, PreviewState::Queued(_)))?;
        let size = entry.size;
        let id = id.clone();
        self.next_request = self.next_request.wrapping_add(1);
        let request = self.next_request;
        let PreviewState::Queued(attachment) =
            std::mem::replace(&mut entry.state, PreviewState::Building(request))
        else {
            return None;
        };
        let picker = self.picker.clone();
        let background = self.background_color;
        Some(move || PreviewResult {
            protocol: match &id {
                PreviewId::Attachment(_) => {
                    attachment.and_then(|a| build_protocol(&picker, background, &a, size))
                }
                PreviewId::Math { source, ink, .. } | PreviewId::Inline { source, ink } => {
                    std::panic::catch_unwind(|| {
                        formula_protocol(
                            &picker,
                            size,
                            source,
                            *ink,
                            matches!(id, PreviewId::Inline { .. }),
                        )
                    })
                    .ok()
                    .flatten()
                }
            },
            id,
            request,
        })
    }

    pub fn complete(&mut self, result: PreviewResult) -> bool {
        if let Some(PreviewEntry { state, .. }) = self.entries.get_mut(&result.id)
            && matches!(state, PreviewState::Building(request) if *request == result.request)
        {
            *state = PreviewState::Ready(result.protocol);
            return true;
        }
        false
    }

    pub(crate) fn retain_ids(&mut self, active: impl Fn(u64) -> bool) {
        self.entries.retain(|id, _| match id {
            PreviewId::Attachment(id) => active(*id),
            PreviewId::Math { .. } | PreviewId::Inline { .. } => true,
        });
    }

    pub(crate) fn finish_formula_frame(&mut self) {
        self.entries.retain(|id, entry| {
            matches!(id, PreviewId::Attachment(_)) || std::mem::take(&mut entry.visible)
        });
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

fn formula_protocol(
    picker: &Picker,
    size: Size,
    source: &str,
    ink: Color,
    inline: bool,
) -> Option<Protocol> {
    let Color::Rgb(r, g, b) = ink else {
        return None;
    };
    let color = format!("#{r:02x}{g:02x}{b:02x}");
    let font = picker.font_size();
    let image = if inline {
        crate::markdown::math::inline_raster(
            source,
            color,
            u32::from(size.width) * u32::from(font.width),
            u32::from(font.height),
        )?
    } else {
        let dpi = (f32::from(font.height) * 8.0).clamp(96.0, 240.0);
        crate::markdown::math::raster(source, color, dpi, true)?
    };
    picker
        .new_protocol(image, size, Resize::Fit(Some(FilterType::Triangle)))
        .ok()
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
    let bytes = mizar_image::decode_image_base64(attachment.data.as_bytes()).ok()?;
    let mut dyn_img = image::load_from_memory(&bytes).ok()?;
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
