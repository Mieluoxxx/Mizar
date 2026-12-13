use image::{DynamicImage, GenericImageView, ImageBuffer, Pixel, Primitive, imageops::FilterType};

// Match image's Lanczos3 sample positions, clipped support, f32 normalization and pass order.
fn weights(source: u32, dest: u32, output: u32, weights: &mut Vec<f32>) -> usize {
    fn sinc(t: f32) -> f32 {
        if t == 0.0 {
            1.0
        } else {
            let a = t * std::f32::consts::PI;
            a.sin() / a
        }
    }
    let ratio = source as f32 / dest as f32;
    let scale = ratio.max(1.0);
    let center = (output as f32 + 0.5) * ratio;
    let left = ((center - 3.0 * scale).floor() as i64).clamp(0, i64::from(source) - 1);
    let right = ((center + 3.0 * scale).ceil() as i64).clamp(left + 1, i64::from(source));
    let origin = center - 0.5;
    weights.clear();
    let mut sum = 0.0;
    for i in left..right {
        let x = (i as f32 - origin) / scale;
        let weight = if x.abs() < 3.0 {
            sinc(x) * sinc(x / 3.0)
        } else {
            0.0
        };
        weights.push(weight);
        sum += weight;
    }
    for w in weights {
        *w /= sum;
    }
    left as usize
}

trait Sample: Primitive + Into<f32> {
    fn from_sum(v: f32) -> Self;
}
impl Sample for u8 {
    fn from_sum(v: f32) -> Self {
        v.round() as Self
    }
}
impl Sample for u16 {
    fn from_sum(v: f32) -> Self {
        v.round() as Self
    }
}
impl Sample for f32 {
    fn from_sum(v: f32) -> Self {
        v.clamp(0.0, 1.0)
    }
}

/// 预计算水平 Lanczos3 权重表的内存上限，避免极端宽高比图片分配过大临时表。
const MAX_HORIZONTAL_WEIGHT_BYTES: u64 = 4 * 1024 * 1024;

struct HorizontalTable {
    weights: Vec<f32>,
    /// 每个输出列 `x` 对应的 `(源行子像素起始偏移, 权重切片结束下标)`。
    columns: Vec<(usize, usize)>,
}

impl HorizontalTable {
    fn try_new(source: u32, dest: u32, channels: usize) -> Option<Self> {
        if source == 0 || dest == 0 {
            return None;
        }
        let ratio = f64::from(source) / f64::from(dest);
        let max_taps = (6.0 * ratio.max(1.0)).ceil() as u64 + 2;
        let est_floats = u64::from(dest).saturating_mul(max_taps);
        let est_bytes = est_floats
            .saturating_mul(std::mem::size_of::<f32>() as u64)
            .saturating_add(
                u64::from(dest).saturating_mul(std::mem::size_of::<(usize, usize)>() as u64),
            );
        if est_bytes > MAX_HORIZONTAL_WEIGHT_BYTES {
            return None;
        }
        let mut weights_buf = Vec::with_capacity(est_floats as usize);
        let mut columns = Vec::with_capacity(dest as usize);
        let mut scratch = Vec::new();
        for x in 0..dest {
            let start = weights(source, dest, x, &mut scratch) * channels;
            weights_buf.extend_from_slice(&scratch);
            columns.push((start, weights_buf.len()));
        }
        Some(Self {
            weights: weights_buf,
            columns,
        })
    }

    fn column(&self, x: usize) -> (usize, &[f32]) {
        let (start, end) = self.columns[x];
        let begin = if x == 0 { 0 } else { self.columns[x - 1].1 };
        (start, &self.weights[begin..end])
    }
}

fn resize<P: Pixel<Subpixel = S> + 'static, S: Sample>(
    image: &ImageBuffer<P, Vec<S>>,
    width: u32,
    height: u32,
) -> ImageBuffer<P, Vec<S>> {
    let mut out = image.buffer_with_dimensions(width, height);
    let channels = usize::from(P::CHANNEL_COUNT);
    let stride = image.width() as usize * channels;
    let mut strip = vec![0.0; stride * height.min(8) as usize];
    let mut vertical = Vec::new();
    let horizontal_table = (height > 8)
        .then(|| HorizontalTable::try_new(image.width(), width, channels))
        .flatten();
    let mut horizontal = Vec::new();
    for y in (0..height).step_by(8) {
        let rows = (height - y).min(8) as usize;
        for (row, scratch) in strip.chunks_exact_mut(stride).take(rows).enumerate() {
            let start = weights(image.height(), height, y + row as u32, &mut vertical);
            scratch.fill(0.0);
            for (dy, &weight) in vertical.iter().enumerate() {
                let pos = (start + dy) * stride;
                for (sum, &v) in scratch.iter_mut().zip(&image.as_raw()[pos..pos + stride]) {
                    *sum += v.into() * weight;
                }
            }
        }
        for x in 0..width {
            let (start, col_weights) = match &horizontal_table {
                Some(table) => table.column(x as usize),
                None => {
                    let start = weights(image.width(), width, x, &mut horizontal) * channels;
                    (start, horizontal.as_slice())
                }
            };
            for (row, scratch) in strip.chunks_exact(stride).take(rows).enumerate() {
                let mut sums = [0.0; 4];
                for (pixel, &weight) in scratch[start..].chunks_exact(channels).zip(col_weights) {
                    for (s, &v) in sums.iter_mut().zip(pixel) {
                        *s += v * weight;
                    }
                }
                let pixel = out.get_pixel_mut(x, y + row as u32);
                for (v, sum) in pixel.channels_mut().iter_mut().zip(sums) {
                    *v = S::from_sum(sum);
                }
            }
        }
    }
    out
}

pub(super) fn lanczos3(image: &DynamicImage, w: u32, h: u32) -> DynamicImage {
    // Small images already have a cheap intermediate. Keep image's fast path for these.
    if u64::from(image.width()) * u64::from(h) <= 256 * 1024 {
        return image.resize_exact(w, h, FilterType::Lanczos3);
    }
    use DynamicImage::*;
    match image {
        ImageLuma8(p) => ImageLuma8(resize(p, w, h)),
        ImageLumaA8(p) => ImageLumaA8(resize(p, w, h)),
        ImageRgb8(p) => ImageRgb8(resize(p, w, h)),
        ImageRgba8(p) => ImageRgba8(resize(p, w, h)),
        ImageLuma16(p) => ImageLuma16(resize(p, w, h)),
        ImageLumaA16(p) => ImageLumaA16(resize(p, w, h)),
        ImageRgb16(p) => ImageRgb16(resize(p, w, h)),
        ImageRgba16(p) => ImageRgba16(resize(p, w, h)),
        ImageRgb32F(p) => ImageRgb32F(resize(p, w, h)),
        ImageRgba32F(p) => ImageRgba32F(resize(p, w, h)),
        _ => image.resize_exact(w, h, FilterType::Lanczos3),
    }
}
