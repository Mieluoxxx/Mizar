use std::f32::consts::TAU;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Color;

use crate::theme::{Rgb8, Theme};

const DEFAULT_SEED: u64 = 0x4D49_5A41_5253_5441; // "MIZARSTA"
const BRAILLE_DOT_BITS: [[u8; 4]; 2] = [[0x01, 0x02, 0x04, 0x40], [0x08, 0x10, 0x20, 0x80]];
const MAX_STATIC_NEBULA: usize = 3_600;
const MAX_RIVER_DUST: usize = 520;
const MAX_RIVER_GEMS: usize = 64;
const MIN_NEBULA_LUMA: f32 = 24.0;
const BRAILLE_LUMA_STEP: u8 = 36;
const STAR_LUMA_STEP: u8 = 28;
const TONE_STEP: u8 = 128;
// 每个 TrueColor 增量格约占 31 字节，每帧上限 24 格可保证整帧严格低于 macOS PTY 1024B 拆分阈值，
// 避免终端在半帧星点坐标停顿导致中文 IME 候选窗漂移抽搐。
const MAX_WELCOME_FRAME_CELLS: usize = 24;

// 北斗七星（Big Dipper / Plough）坐落于左上深空暗区，避开斜向银河与居中输入安全区；
// 开阳 Mizar 为最亮主星，右上紧邻一格放置目视伴星 Alcor。
const BIG_DIPPER: [(f32, f32, StarTier); 7] = [
    (0.11, 0.25, StarTier::DipperMajor), // 摇光 Alkaid
    (0.18, 0.20, StarTier::DipperMizar), // 开阳 Mizar（+ 辅星 Alcor）
    (0.24, 0.22, StarTier::DipperMajor), // 玉衡 Alioth
    (0.30, 0.26, StarTier::L1),          // 天权 Megrez（最暗斗星）
    (0.31, 0.35, StarTier::L1),          // 天玑 Phecda
    (0.41, 0.34, StarTier::DipperMajor), // 天璇 Merak
    (0.43, 0.22, StarTier::DipperMajor), // 天枢 Dubhe
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StarTier {
    L0,
    L1,
    DipperMajor,
    DipperMizar,
    DipperAlcor,
}

#[derive(Debug, Clone, Copy)]
enum DensityTier {
    ExtremeNarrow,
    Compact,
    Standard,
    Wide,
}

impl DensityTier {
    const fn classify(cols: u16, rows: u16) -> Self {
        if cols < 40 || rows < 12 {
            Self::ExtremeNarrow
        } else if cols < 90 || rows < 28 {
            Self::Compact
        } else if cols >= 160 && rows >= 45 {
            Self::Wide
        } else {
            Self::Standard
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct SafeZone {
    pub center_x: f32,
    pub center_y: f32,
    pub radius_x: f32,
    pub radius_y: f32,
}

impl SafeZone {
    fn attenuation(&self, col: f32, row: f32) -> f32 {
        let rx = self.radius_x.max(1.0);
        let ry = self.radius_y.max(1.0);
        let dx = (col - self.center_x) / rx;
        let dy = (row - self.center_y) / ry;
        let dist = (dx * dx + dy * dy).sqrt();
        if dist <= 0.55 {
            0.0
        } else if dist >= 1.45 {
            1.0
        } else {
            smoothstep(0.55, 1.45, dist)
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct SafeRect {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
    pub feather_x: f32,
    pub feather_y: f32,
}

impl SafeRect {
    pub(crate) fn around(
        rect: Rect,
        pad_x: f32,
        pad_y: f32,
        feather_x: f32,
        feather_y: f32,
    ) -> Self {
        Self {
            left: f32::from(rect.x) - pad_x,
            top: f32::from(rect.y) - pad_y,
            right: f32::from(rect.right()) + pad_x,
            bottom: f32::from(rect.bottom()) + pad_y,
            feather_x: feather_x.max(1.0),
            feather_y: feather_y.max(1.0),
        }
    }

    fn attenuation(&self, col: f32, row: f32) -> f32 {
        let dx = if col < self.left {
            (self.left - col) / self.feather_x
        } else if col >= self.right {
            (col - self.right) / self.feather_x
        } else {
            0.0
        };
        let dy = if row < self.top {
            (self.top - row) / self.feather_y
        } else if row >= self.bottom {
            (row - self.bottom) / self.feather_y
        } else {
            0.0
        };
        let dist = (dx * dx + dy * dy).sqrt();
        if dist <= 0.0 {
            0.0
        } else if dist >= 1.0 {
            1.0
        } else {
            smoothstep(0.0, 1.0, dist)
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct StarfieldMask {
    pub zone: SafeZone,
    pub popup: Option<SafeRect>,
    pub badge: Option<SafeRect>,
}

impl StarfieldMask {
    fn attenuation(&self, col: f32, row: f32) -> f32 {
        let mut a = self.zone.attenuation(col, row);
        if let Some(rect) = self.popup {
            a *= rect.attenuation(col, row);
        }
        if let Some(rect) = self.badge {
            a *= rect.attenuation(col, row);
        }
        a
    }
}

#[derive(Debug, Clone, Copy)]
struct BgStar {
    col: u16,
    row: u16,
    base_luma: f32,
    phase: f32,
    twinkle_hz: f32,
    tone: f32,
}

#[derive(Debug, Clone, Copy)]
struct StaticNebulaDot {
    cell_idx: usize,
    col: u16,
    row: u16,
    dot_bit: u8,
    base_luma: f32,
    tone: f32,
}

#[derive(Debug, Clone, Copy)]
struct RiverDust {
    u0: f32,
    v_off: f32,
    depth: f32,
    speed: f32,
    base_luma: f32,
    tone: f32,
}

#[derive(Debug, Clone, Copy)]
struct RiverGem {
    u0: f32,
    v_off: f32,
    fixed: Option<(f32, f32)>,
    depth: f32,
    speed: f32,
    phase: f32,
    tier: StarTier,
    base_luma: f32,
    tone: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BrailleCell {
    col: u16,
    row: u16,
    mask: u8,
    luma: u8,
    tone: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SampledStar {
    col: u16,
    row: u16,
    tier: StarTier,
    luma: u8,
    tone: u8,
}

type CellPair = (Option<BrailleCell>, Option<SampledStar>);

#[derive(Debug, Clone)]
pub(crate) struct StarfieldState {
    seed: u64,
    cached_size: (u16, u16),
    frozen_elapsed: f32,
    bg_stars: Vec<BgStar>,
    static_nebula: Vec<StaticNebulaDot>,
    river_dust: Vec<RiverDust>,
    river_gems: Vec<RiverGem>,
    braille_masks: Vec<u8>,
    braille_lumas: Vec<f32>,
    braille_tones: Vec<f32>,
    touched_braille: Vec<usize>,
    star_slots: Vec<Option<SampledStar>>,
    touched_stars: Vec<usize>,
    target_cells: Vec<CellPair>,
    presented_cells: Vec<CellPair>,
    dirty_age: Vec<u16>,
    presented_area: Option<Rect>,
    out_braille: Vec<BrailleCell>,
    out_stars: Vec<SampledStar>,
}

impl Default for StarfieldState {
    fn default() -> Self {
        Self {
            seed: DEFAULT_SEED,
            cached_size: (0, 0),
            frozen_elapsed: 0.0,
            bg_stars: Vec::new(),
            static_nebula: Vec::new(),
            river_dust: Vec::new(),
            river_gems: Vec::new(),
            braille_masks: Vec::new(),
            braille_lumas: Vec::new(),
            braille_tones: Vec::new(),
            touched_braille: Vec::new(),
            star_slots: Vec::new(),
            touched_stars: Vec::new(),
            target_cells: Vec::new(),
            presented_cells: Vec::new(),
            dirty_age: Vec::new(),
            presented_area: None,
            out_braille: Vec::new(),
            out_stars: Vec::new(),
        }
    }
}

impl StarfieldState {
    pub(crate) fn render_welcome(
        &mut self,
        buf: &mut Buffer,
        area: Rect,
        elapsed_secs: Option<f32>,
        mask: StarfieldMask,
        theme: &Theme,
    ) {
        if !self.prepare(area) {
            return;
        }
        let is_animated = elapsed_secs.is_some();
        let t = match elapsed_secs {
            Some(s) => {
                self.frozen_elapsed = s;
                s
            }
            None => self.frozen_elapsed,
        };
        self.sample_static_nebula(area, mask);
        self.sample_river_dust(area, t, mask);
        self.sample_bg_stars(area, t, mask);
        self.sample_river_gems(area, t, mask);
        self.collect(area);
        self.commit_welcome_budget(area, is_animated);
        paint_starfield(buf, area, &self.out_braille, &self.out_stars, theme);
    }

    fn commit_welcome_budget(&mut self, area: Rect, is_animated: bool) {
        let width_cells = usize::from(area.width);
        let cell_count = width_cells * usize::from(area.height);
        self.target_cells.resize(cell_count, (None, None));
        self.target_cells.fill((None, None));

        for &cell in &self.out_braille {
            let col_off = usize::from(cell.col.saturating_sub(area.x));
            let row_off = usize::from(cell.row.saturating_sub(area.y));
            if let Some(slot) = self.target_cells.get_mut(row_off * width_cells + col_off) {
                slot.0 = Some(cell);
            }
        }
        for &star in &self.out_stars {
            let col_off = usize::from(star.col.saturating_sub(area.x));
            let row_off = usize::from(star.row.saturating_sub(area.y));
            if let Some(slot) = self.target_cells.get_mut(row_off * width_cells + col_off) {
                slot.1 = Some(star);
            }
        }

        let reset_full = self.presented_area != Some(area)
            || self.presented_cells.len() != cell_count
            || !is_animated;
        if reset_full {
            self.presented_cells.resize(cell_count, (None, None));
            self.presented_cells.clone_from_slice(&self.target_cells);
            self.dirty_age.resize(cell_count, 0);
            self.dirty_age.fill(0);
            self.presented_area = Some(area);
        } else {
            let mut dirty: Vec<(u16, bool, usize)> = Vec::new();
            for idx in 0..cell_count {
                let target = self.target_cells[idx];
                if target != self.presented_cells[idx] {
                    let age = self.dirty_age[idx].saturating_add(1);
                    self.dirty_age[idx] = age;
                    let is_clear = target.0.is_none() && target.1.is_none();
                    dirty.push((age, is_clear, idx));
                } else {
                    self.dirty_age[idx] = 0;
                }
            }
            if dirty.len() > MAX_WELCOME_FRAME_CELLS {
                dirty.sort_unstable_by(|a, b| {
                    b.0.cmp(&a.0)
                        .then_with(|| b.1.cmp(&a.1))
                        .then_with(|| a.2.cmp(&b.2))
                });
                dirty.truncate(MAX_WELCOME_FRAME_CELLS);
            }
            for (_, _, idx) in dirty {
                self.presented_cells[idx] = self.target_cells[idx];
                self.dirty_age[idx] = 0;
            }
        }

        self.out_braille.clear();
        self.out_stars.clear();
        for &(braille, star) in &self.presented_cells {
            if let Some(b) = braille {
                self.out_braille.push(b);
            }
            if let Some(s) = star {
                self.out_stars.push(s);
            }
        }
    }

    pub(crate) fn render_afterglow(
        &mut self,
        buf: &mut Buffer,
        area: Rect,
        safe_rects: &[SafeRect],
        theme: &Theme,
    ) {
        if area.width < 12 || area.height < 4 || !self.prepare(area) {
            return;
        }
        let width_cells = usize::from(area.width);
        for (idx, star) in self.bg_stars.iter().enumerate() {
            if idx % 2 == 1 {
                continue;
            }
            let abs_x = f32::from(area.x) + f32::from(star.col) + 0.5;
            let abs_y = f32::from(area.y) + f32::from(star.row) + 0.5;
            let att = combined_safe_rect_attenuation(safe_rects, abs_x, abs_y);
            if att < 0.78 {
                continue;
            }
            let luma = (star.base_luma * 0.38 * att).min(64.0);
            if luma < 22.0 {
                continue;
            }
            let cell_idx = usize::from(star.row) * width_cells + usize::from(star.col);
            let candidate = SampledStar {
                col: area.x.saturating_add(star.col),
                row: area.y.saturating_add(star.row),
                tier: StarTier::L0,
                luma: quantize_u8(luma, 8),
                tone: quantize_u8(star.tone * 255.0, 24),
            };
            insert_star_slot(
                &mut self.star_slots,
                cell_idx,
                candidate,
                &mut self.touched_stars,
            );
        }
        self.collect(area);
        paint_starfield(buf, area, &[], &self.out_stars, theme);
    }

    fn prepare(&mut self, area: Rect) -> bool {
        self.out_braille.clear();
        self.out_stars.clear();
        if area.width < 4 || area.height < 4 {
            return false;
        }
        for idx in self.touched_braille.drain(..) {
            self.braille_masks[idx] = 0;
            self.braille_lumas[idx] = 0.0;
            self.braille_tones[idx] = 0.0;
        }
        for idx in self.touched_stars.drain(..) {
            self.star_slots[idx] = None;
        }
        if self.cached_size != (area.width, area.height) {
            self.rebuild(area.width, area.height);
        }
        true
    }

    fn rebuild(&mut self, cols: u16, rows: u16) {
        self.cached_size = (cols, rows);
        let cell_count = usize::from(cols) * usize::from(rows);
        self.braille_masks.resize(cell_count, 0);
        self.braille_masks.fill(0);
        self.braille_lumas.resize(cell_count, 0.0);
        self.braille_lumas.fill(0.0);
        self.braille_tones.resize(cell_count, 0.0);
        self.braille_tones.fill(0.0);
        self.star_slots.resize(cell_count, None);
        self.star_slots.fill(None);
        self.touched_braille.clear();
        self.touched_stars.clear();

        let tier = DensityTier::classify(cols, rows);
        let mut rng = SplitMix64::new(self.seed ^ (u64::from(cols) << 16) ^ u64::from(rows));
        self.bg_stars = build_bg_stars(cols, rows, tier, &mut rng);
        self.static_nebula = build_static_nebula(cols, rows, tier, &mut rng);
        self.river_dust = build_river_dust(cols, rows, tier, &mut rng);
        self.river_gems = build_river_gems(cols, rows, tier, &mut rng);
    }

    fn sample_static_nebula(&mut self, area: Rect, mask: StarfieldMask) {
        for dot in &self.static_nebula {
            let abs_x = f32::from(area.x) + f32::from(dot.col) + 0.5;
            let abs_y = f32::from(area.y) + f32::from(dot.row) + 0.5;
            let att = mask.attenuation(abs_x, abs_y);
            if att <= 0.02 {
                continue;
            }
            let luma = dot.base_luma * att;
            if luma < MIN_NEBULA_LUMA {
                continue;
            }
            deposit_braille(
                &mut self.braille_masks,
                &mut self.braille_lumas,
                &mut self.braille_tones,
                &mut self.touched_braille,
                dot.cell_idx,
                dot.dot_bit,
                luma,
                dot.tone,
            );
        }
    }

    fn sample_river_dust(&mut self, area: Rect, elapsed_secs: f32, mask: StarfieldMask) {
        let width_cells = usize::from(area.width);
        let width_f = f32::from(area.width);
        let height_f = f32::from(area.height);
        let max_sub_x = area.width.saturating_mul(2).saturating_sub(1);
        let max_sub_y = area.height.saturating_mul(4).saturating_sub(1);

        for dust in &self.river_dust {
            let (u, v, river_atten) =
                evaluate_river_point(dust.u0, dust.v_off, dust.depth, dust.speed, elapsed_secs);
            if !(0.0..1.0).contains(&u) || !(0.0..1.0).contains(&v) || river_atten <= 0.02 {
                continue;
            }
            let ix = f32_to_u16_bounded((u * width_f * 2.0).floor(), max_sub_x);
            let iy = f32_to_u16_bounded((v * height_f * 4.0).floor(), max_sub_y);
            let col = ix / 2;
            let row = iy / 4;
            let abs_x = f32::from(area.x) + f32::from(col) + 0.5;
            let abs_y = f32::from(area.y) + f32::from(row) + 0.5;
            let att = mask.attenuation(abs_x, abs_y);
            if att <= 0.02 {
                continue;
            }
            let shimmer = 0.80 + 0.20 * (elapsed_secs * 0.45 + dust.depth * TAU).sin();
            let luma = dust.base_luma * river_atten * shimmer * att;
            if luma < MIN_NEBULA_LUMA {
                continue;
            }
            let cell_idx = usize::from(row) * width_cells + usize::from(col);
            let dot_bit = BRAILLE_DOT_BITS[usize::from(ix % 2)][usize::from(iy % 4)];
            deposit_braille(
                &mut self.braille_masks,
                &mut self.braille_lumas,
                &mut self.braille_tones,
                &mut self.touched_braille,
                cell_idx,
                dot_bit,
                luma,
                dust.tone,
            );
        }
    }

    fn sample_bg_stars(&mut self, area: Rect, elapsed_secs: f32, mask: StarfieldMask) {
        let width_cells = usize::from(area.width);
        for star in &self.bg_stars {
            let abs_x = f32::from(area.x) + f32::from(star.col) + 0.5;
            let abs_y = f32::from(area.y) + f32::from(star.row) + 0.5;
            let att = mask.attenuation(abs_x, abs_y);
            if att <= 0.04 {
                continue;
            }
            let twinkle = 0.72 + 0.28 * (elapsed_secs * star.twinkle_hz * TAU + star.phase).sin();
            let luma = star.base_luma * twinkle * att;
            if luma < 26.0 {
                continue;
            }
            let cell_idx = usize::from(star.row) * width_cells + usize::from(star.col);
            let candidate = SampledStar {
                col: area.x.saturating_add(star.col),
                row: area.y.saturating_add(star.row),
                tier: StarTier::L0,
                luma: quantize_u8(luma, STAR_LUMA_STEP),
                tone: quantize_u8(star.tone * 255.0, TONE_STEP),
            };
            insert_star_slot(
                &mut self.star_slots,
                cell_idx,
                candidate,
                &mut self.touched_stars,
            );
        }
    }

    fn sample_river_gems(&mut self, area: Rect, elapsed_secs: f32, mask: StarfieldMask) {
        let width_cells = usize::from(area.width);
        let width_f = f32::from(area.width);
        let height_f = f32::from(area.height);

        for gem in &self.river_gems {
            let (u, v, river_atten) = if let Some((fu, fv)) = gem.fixed {
                (fu, fv, 1.0)
            } else {
                evaluate_river_point(gem.u0, gem.v_off, gem.depth, gem.speed, elapsed_secs)
            };
            if !(0.0..1.0).contains(&u) || !(0.0..1.0).contains(&v) || river_atten <= 0.02 {
                continue;
            }
            let col = f32_to_u16_bounded((u * width_f).floor(), area.width.saturating_sub(1));
            let row = f32_to_u16_bounded((v * height_f).floor(), area.height.saturating_sub(1));
            let abs_x = f32::from(area.x) + f32::from(col) + 0.5;
            let abs_y = f32::from(area.y) + f32::from(row) + 0.5;
            let att = mask.attenuation(abs_x, abs_y);
            if att <= 0.04 {
                continue;
            }
            let freq = if gem.fixed.is_some() { 0.22 } else { 0.34 };
            let twinkle = if gem.fixed.is_some() {
                0.86 + 0.14 * (elapsed_secs * freq * TAU + gem.phase).sin()
            } else {
                0.80 + 0.20 * (elapsed_secs * freq * TAU + gem.phase).sin()
            };
            let luma = gem.base_luma * river_atten * twinkle * att;
            if luma < 32.0 {
                continue;
            }
            let cell_idx = usize::from(row) * width_cells + usize::from(col);
            let candidate = SampledStar {
                col: area.x.saturating_add(col),
                row: area.y.saturating_add(row),
                tier: gem.tier,
                luma: quantize_u8(luma, STAR_LUMA_STEP),
                tone: quantize_u8(gem.tone * 255.0, TONE_STEP),
            };
            insert_star_slot(
                &mut self.star_slots,
                cell_idx,
                candidate,
                &mut self.touched_stars,
            );
            // 开阳主星 Mizar 右上紧邻一格点亮目视伴星 Alcor。
            if gem.tier == StarTier::DipperMizar && col + 1 < area.width && row > 0 {
                let alcor_col = col + 1;
                let alcor_row = row - 1;
                let alcor_idx = usize::from(alcor_row) * width_cells + usize::from(alcor_col);
                let alcor = SampledStar {
                    col: area.x.saturating_add(alcor_col),
                    row: area.y.saturating_add(alcor_row),
                    tier: StarTier::DipperAlcor,
                    luma: quantize_u8((200.0 * twinkle * att).min(230.0), STAR_LUMA_STEP),
                    tone: 255,
                };
                insert_star_slot(
                    &mut self.star_slots,
                    alcor_idx,
                    alcor,
                    &mut self.touched_stars,
                );
            }
        }
    }

    fn collect(&mut self, area: Rect) {
        let width_cells = usize::from(area.width);
        for &idx in &self.touched_braille {
            let mask = self.braille_masks[idx];
            if mask == 0 {
                continue;
            }
            let col = u16::try_from(idx % width_cells).unwrap_or(0);
            let row = u16::try_from(idx / width_cells).unwrap_or(0);
            self.out_braille.push(BrailleCell {
                col: area.x.saturating_add(col),
                row: area.y.saturating_add(row),
                mask,
                luma: quantize_u8(self.braille_lumas[idx], BRAILLE_LUMA_STEP),
                tone: quantize_u8(self.braille_tones[idx] * 255.0, TONE_STEP),
            });
        }
        for &idx in &self.touched_stars {
            if let Some(star) = self.star_slots[idx] {
                self.out_stars.push(star);
            }
        }
    }
}

fn paint_starfield(
    buf: &mut Buffer,
    area: Rect,
    braille: &[BrailleCell],
    stars: &[SampledStar],
    theme: &Theme,
) {
    let clipped = area.intersection(buf.area);
    if clipped.width == 0 || clipped.height == 0 {
        return;
    }

    for &dust in braille {
        if !in_rect(dust.col, dust.row, clipped) {
            continue;
        }
        let Some(cell) = buf.cell_mut((dust.col, dust.row)) else {
            continue;
        };
        if cell.symbol() != " " {
            continue;
        }
        let Some(ch) = char::from_u32(0x2800 + u32::from(dust.mask)) else {
            continue;
        };
        cell.set_char(ch);
        cell.set_fg(star_color(theme, dust.luma, f32::from(dust.tone) / 255.0));
    }

    for &star in stars {
        if !in_rect(star.col, star.row, clipped) {
            continue;
        }
        let Some(cell) = buf.cell_mut((star.col, star.row)) else {
            continue;
        };
        let sym = cell.symbol();
        if sym != " " && !is_braille_symbol(sym) {
            continue;
        }
        let glyph = match star.tier {
            StarTier::L0 | StarTier::DipperAlcor => '·',
            StarTier::L1 => '∙',
            StarTier::DipperMajor => '✧',
            StarTier::DipperMizar => '✦',
        };
        cell.set_char(glyph);
        let fg = match star.tier {
            StarTier::DipperMizar => mizar_star_color(theme, star.luma),
            _ => star_color(theme, star.luma, f32::from(star.tone) / 255.0),
        };
        cell.set_fg(fg);
    }
}

fn mizar_star_color(theme: &Theme, luma: u8) -> Color {
    if !theme.truecolor {
        return theme.accent;
    }
    let accent = match theme.accent {
        Color::Rgb(r, g, b) => Rgb8::new(r, g, b),
        _ => Rgb8::new(138, 173, 244),
    };
    let t = (f32::from(luma) / 255.0).clamp(0.0, 1.0);
    if theme.is_light {
        accent.to_color()
    } else {
        lerp_rgb(accent, Rgb8::new(250, 252, 255), 0.45 + 0.45 * t).to_color()
    }
}

fn star_color(theme: &Theme, luma: u8, crest: f32) -> Color {
    if !theme.truecolor {
        return if luma >= 168 {
            theme.text_muted
        } else {
            theme.text_dim
        };
    }

    let bg = match theme.panel_bg {
        Color::Rgb(r, g, b) => Rgb8::new(r, g, b),
        _ if theme.is_light => Rgb8::new(245, 247, 251),
        _ => Rgb8::new(14, 17, 23),
    };
    let accent = match theme.accent {
        Color::Rgb(r, g, b) => Rgb8::new(r, g, b),
        _ => Rgb8::new(138, 173, 244),
    };

    let t = (f32::from(luma) / 255.0).clamp(0.0, 1.0);
    let crest = crest.clamp(0.0, 1.0);

    if theme.is_light {
        // 浅色主题转为极柔和的星图墨点，避免高对比刺眼。
        let target = lerp_rgb(accent, Rgb8::new(66, 78, 102), 1.0 - crest * 0.55);
        return lerp_rgb(bg, target, t * 0.62).to_color();
    }

    // 深色主题从背景色平滑过渡到冷银蓝 / 冰白，高光处轻微融进主题主色。
    let cool_silver = Rgb8::new(212, 224, 246);
    let ice_white = Rgb8::new(244, 248, 255);
    let tinted = lerp_rgb(accent, cool_silver, 0.55);
    let peak = lerp_rgb(tinted, ice_white, crest);
    lerp_rgb(bg, peak, t).to_color()
}

fn lerp_rgb(a: Rgb8, b: Rgb8, t: f32) -> Rgb8 {
    let t = t.clamp(0.0, 1.0);
    let mix = |x: u8, y: u8| -> u8 {
        let v = f32::from(x) + (f32::from(y) - f32::from(x)) * t;
        v.round().clamp(0.0, 255.0) as u8
    };
    Rgb8::new(mix(a.r, b.r), mix(a.g, b.g), mix(a.b, b.b))
}

#[allow(clippy::too_many_arguments)]
fn deposit_braille(
    masks: &mut [u8],
    lumas: &mut [f32],
    tones: &mut [f32],
    touched: &mut Vec<usize>,
    cell_idx: usize,
    dot_bit: u8,
    luma: f32,
    tone: f32,
) {
    if masks[cell_idx] == 0 {
        touched.push(cell_idx);
    }
    masks[cell_idx] |= dot_bit;
    if luma > lumas[cell_idx] {
        lumas[cell_idx] = luma;
        tones[cell_idx] = tone;
    }
}

fn insert_star_slot(
    slots: &mut [Option<SampledStar>],
    cell_idx: usize,
    candidate: SampledStar,
    touched: &mut Vec<usize>,
) {
    match slots[cell_idx] {
        None => {
            slots[cell_idx] = Some(candidate);
            touched.push(cell_idx);
        }
        Some(prev) if candidate.luma > prev.luma => {
            slots[cell_idx] = Some(candidate);
        }
        Some(_) => {}
    }
}

fn combined_safe_rect_attenuation(rects: &[SafeRect], col: f32, row: f32) -> f32 {
    rects
        .iter()
        .fold(1.0_f32, |acc, r| acc * r.attenuation(col, row))
}

fn build_bg_stars(cols: u16, rows: u16, tier: DensityTier, rng: &mut SplitMix64) -> Vec<BgStar> {
    let (gx_n, gy_n) = match tier {
        DensityTier::ExtremeNarrow => (5_u16, 3_u16),
        DensityTier::Compact => (12, 7),
        DensityTier::Standard => (19, 12),
        DensityTier::Wide => (24, 14),
    };
    let mut out = Vec::with_capacity(usize::from(gx_n) * usize::from(gy_n));
    for gy in 0..gy_n {
        for gx in 0..gx_n {
            let u = (f32::from(gx) + 0.2 + rng.next_f32() * 0.6) / f32::from(gx_n);
            let v = (f32::from(gy) + 0.2 + rng.next_f32() * 0.6) / f32::from(gy_n);
            let col = f32_to_u16_bounded((u * f32::from(cols)).floor(), cols.saturating_sub(1));
            let row = f32_to_u16_bounded((v * f32::from(rows)).floor(), rows.saturating_sub(1));
            let cluster = 0.72 + 0.28 * ((u * 8.1).sin() * (v * 6.7).cos() * 0.5 + 0.5);
            if rng.next_f32() > cluster {
                continue;
            }
            out.push(BgStar {
                col,
                row,
                base_luma: 72.0 + rng.next_f32() * 58.0,
                phase: rng.next_f32() * TAU,
                twinkle_hz: 0.025 + rng.next_f32() * 0.035,
                tone: 0.28 + rng.next_f32() * 0.52,
            });
        }
    }
    out
}

fn build_static_nebula(
    cols: u16,
    rows: u16,
    tier: DensityTier,
    rng: &mut SplitMix64,
) -> Vec<StaticNebulaDot> {
    let cells = usize::from(cols) * usize::from(rows);
    let count = match tier {
        DensityTier::ExtremeNarrow => (cells * 120 / 1000).min(64),
        DensityTier::Compact => cells * 280 / 1000,
        DensityTier::Standard | DensityTier::Wide => cells * 380 / 1000,
    }
    .min(MAX_STATIC_NEBULA);

    let mut out = Vec::with_capacity(count);
    let width_f = f32::from(cols);
    let height_f = f32::from(rows);
    let max_sub_x = cols.saturating_mul(2).saturating_sub(1);
    let max_sub_y = rows.saturating_mul(4).saturating_sub(1);

    for _ in 0..count {
        let spread = if rng.next_f32() < 0.58 { 0.095 } else { 0.25 };
        let v_off = (sample_gaussian(rng) * spread).clamp(-0.49, 0.49);
        let depth = rng.next_f32();
        let u0 = rng.next_f32();
        let raw_luma = 58.0 + rng.next_f32() * 54.0;
        let tone = 0.14 + rng.next_f32() * 0.42;

        let (u, v, river_atten) = evaluate_river_point(u0, v_off, depth, 0.0, 0.0);
        if !(0.0..1.0).contains(&u) || !(0.0..1.0).contains(&v) || river_atten <= 0.01 {
            continue;
        }
        let base_luma = raw_luma * river_atten;
        if base_luma < MIN_NEBULA_LUMA {
            continue;
        }
        let ix = f32_to_u16_bounded((u * width_f * 2.0).floor(), max_sub_x);
        let iy = f32_to_u16_bounded((v * height_f * 4.0).floor(), max_sub_y);
        let col = ix / 2;
        let row = iy / 4;
        out.push(StaticNebulaDot {
            cell_idx: usize::from(row) * usize::from(cols) + usize::from(col),
            col,
            row,
            dot_bit: BRAILLE_DOT_BITS[usize::from(ix % 2)][usize::from(iy % 4)],
            base_luma,
            tone,
        });
    }
    out
}

fn build_river_dust(
    cols: u16,
    rows: u16,
    tier: DensityTier,
    rng: &mut SplitMix64,
) -> Vec<RiverDust> {
    let cells = usize::from(cols) * usize::from(rows);
    let count = match tier {
        DensityTier::ExtremeNarrow => (cells * 45 / 1000).min(24),
        DensityTier::Compact | DensityTier::Standard | DensityTier::Wide => cells * 110 / 1000,
    }
    .min(MAX_RIVER_DUST);
    let parallax = if matches!(tier, DensityTier::Wide) {
        1.10
    } else {
        1.0
    };

    let mut out = Vec::with_capacity(count);
    for idx in 0..count {
        let spread = if rng.next_f32() < 0.68 { 0.072 } else { 0.20 };
        let v_off = (sample_gaussian(rng) * spread).clamp(-0.49, 0.49);
        let depth = rng.next_f32();
        let is_spark = idx % 4 == 0;
        let base_luma = if is_spark {
            164.0 + rng.next_f32() * 64.0
        } else {
            104.0 + rng.next_f32() * 54.0
        };
        let tone = if is_spark {
            0.70 + rng.next_f32() * 0.30
        } else {
            0.28 + rng.next_f32() * 0.44
        };
        out.push(RiverDust {
            u0: rng.next_f32(),
            v_off,
            depth,
            speed: (0.012 + depth * 0.007) * parallax,
            base_luma,
            tone,
        });
    }
    out
}

fn build_river_gems(
    cols: u16,
    rows: u16,
    tier: DensityTier,
    rng: &mut SplitMix64,
) -> Vec<RiverGem> {
    let cells = usize::from(cols) * usize::from(rows);
    let fixed_count = if matches!(tier, DensityTier::ExtremeNarrow) {
        0
    } else {
        BIG_DIPPER.len()
    };
    let count = match tier {
        DensityTier::ExtremeNarrow => (cells * 4 / 1000).min(4),
        DensityTier::Compact | DensityTier::Wide => cells * 9 / 1000,
        DensityTier::Standard => cells * 10 / 1000,
    }
    .min(MAX_RIVER_GEMS)
    .max(fixed_count);
    let parallax = if matches!(tier, DensityTier::Wide) {
        1.10
    } else {
        1.0
    };

    let mut out = Vec::with_capacity(count);
    for idx in 0..count {
        let sign = if idx % 2 == 0 { 1.0 } else { -1.0 };
        let v_off = sign * (0.035 + rng.next_f32().powf(1.2) * 0.21);
        let depth = rng.next_f32();
        let (star_tier, fixed) = if idx < fixed_count {
            BIG_DIPPER
                .get(idx)
                .map_or((StarTier::L0, None), |&(fu, fv, t)| (t, Some((fu, fv))))
        } else {
            (StarTier::L0, None)
        };
        let base_luma = match star_tier {
            StarTier::L0 => 140.0 + rng.next_f32() * 42.0,
            StarTier::L1 => 206.0 + rng.next_f32() * 34.0,
            StarTier::DipperMajor => 240.0 + rng.next_f32() * 15.0,
            StarTier::DipperMizar => 255.0,
            StarTier::DipperAlcor => 210.0,
        };
        let tone = match star_tier {
            StarTier::L0 => 0.54 + rng.next_f32() * 0.30,
            StarTier::L1 => 0.78 + rng.next_f32() * 0.20,
            StarTier::DipperMajor | StarTier::DipperMizar | StarTier::DipperAlcor => 1.0,
        };
        out.push(RiverGem {
            u0: rng.next_f32(),
            v_off,
            fixed,
            depth,
            speed: (0.015 + depth * 0.007) * parallax,
            phase: depth * 40.0 + rng.next_f32() * TAU,
            tier: star_tier,
            base_luma,
            tone,
        });
    }
    out
}

fn river_center_v(u: f32) -> f32 {
    let nx = u * 2.0 - 1.0;
    let bend = (nx * 2.1).sin() * 0.12;
    let y_ndc = nx * 0.62 - 0.10 + bend;
    0.5 - 0.5 * y_ndc
}

fn evaluate_river_point(
    u0: f32,
    v_off: f32,
    depth: f32,
    speed: f32,
    elapsed_secs: f32,
) -> (f32, f32, f32) {
    let drift = elapsed_secs * speed;
    let eddy = 0.004 * (elapsed_secs * 0.27 + depth * TAU).sin();
    let progress = (u0 + drift + eddy).rem_euclid(1.0);
    let u = progress * 1.18 - 0.09;
    let nx = u * 2.0 - 1.0;
    let width_mod = 1.0 + 0.30 * (nx * 3.0 + elapsed_secs * 0.035).sin();
    let flow_warp = 0.0045 * (nx * 5.2 + elapsed_secs * 0.18 + depth * TAU).sin()
        + 0.002 * (nx * 10.7 - elapsed_secs * 0.11 + v_off * 24.0).sin();
    let v = river_center_v(u) + v_off * width_mod + flow_warp;

    // 暗尘裂谷将银河中轴劈成双岸发光带，增强纵深层次。
    let lane = v_off - 0.011 * (nx * 9.0 + depth * 2.0).sin();
    let rift_fade = 0.14 + 0.86 * smoothstep(0.008, 0.042, lane.abs());
    let edge_fade = smoothstep(0.0, 0.06, progress) * (1.0 - smoothstep(0.94, 1.0, progress));

    (u, v, rift_fade * edge_fade)
}

fn sample_gaussian(rng: &mut SplitMix64) -> f32 {
    let u1 = rng.next_f32().max(1e-5);
    let u2 = rng.next_f32();
    (-2.0 * u1.ln()).sqrt() * (TAU * u2).cos()
}

fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let span = (edge1 - edge0).max(1e-6);
    let t = ((x - edge0) / span).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

const fn in_rect(col: u16, row: u16, rect: Rect) -> bool {
    col >= rect.x && col < rect.right() && row >= rect.y && row < rect.bottom()
}

fn is_braille_symbol(sym: &str) -> bool {
    let mut chars = sym.chars();
    matches!(chars.next(), Some('\u{2800}'..='\u{28FF}')) && chars.next().is_none()
}

fn f32_to_u16_bounded(value: f32, max: u16) -> u16 {
    value.clamp(0.0, f32::from(max)) as u16
}

fn quantize_u8(value: f32, step: u8) -> u8 {
    let raw = value.round().clamp(0.0, 255.0) as u8;
    let step = u16::from(step.max(1));
    let rounded = ((u16::from(raw) + step / 2) / step) * step;
    rounded.min(255) as u8
}

struct SplitMix64(u64);

impl SplitMix64 {
    const fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn next_f32(&mut self) -> f32 {
        ((self.next_u64() >> 40) as f32) * (1.0 / ((1_u32 << 24) as f32))
    }
}
