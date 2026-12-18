//! Port of upstream EmptyChatBackdrop.tsx temple and gradient styles: the onboarding
//! temple scene dithered into fine accent dots. Faithful reproduction of the upstream
//! pipeline: cover-scaled scene sampling with blur, unsharp masking, inverted tone curve,
//! vertical fade/thinning, ground dimming, quiet zones, Bayer 8x8 ordered dither,
//! stray-dot cleanup, dot-mask rendering with paper wash and sky mask.
//!
//! Units follow upstream: everything in logical px, CELL_PX = 2 per dot cell.

use std::sync::OnceLock;

mod motion;
pub(super) use motion::Animation;

const CELL_PX: f64 = 2.0;
const SCENE_MIN_WIDTH_PX: f64 = 1600.0;
const SCENE_ASPECT: f64 = 9.0 / 16.0;
const SHARPEN_RADIUS_CELLS: f64 = 4.0;
const LIGHT_INK_SOFTEN: f64 = 0.28;
const LIGHT_PAPER_PERCENT: f64 = 9.0;
const STRAY_RADIUS_CELLS: usize = 2;
const QUIET_PADDING_PX: f64 = 12.0;
const QUIET_FEATHER_PX: f64 = 72.0;

// light theme levels
const LOW: f64 = 0.6;
const HIGH: f64 = 0.8;
const MAX: f64 = 1.0;
const FADE_FROM: f64 = 0.0;
const FADE: f64 = 0.12;
const THIN_FROM: f64 = 0.7;
const THIN_TO: f64 = 0.7;
const SHARPEN: f64 = 1.6;
const SHARPEN_FROM: f64 = 0.24;
const SHARPEN_TO: f64 = 0.36;
const THIN_RIGHT: f64 = 0.45;
const QUIET_FLOOR: f64 = 0.6;

const GROUND_X: f64 = 0.55;
const GROUND_Y: f64 = 0.6;
const GROUND_RX: f64 = 0.16;
const GROUND_RY: f64 = 0.07;
const GROUND_AMOUNT: f64 = 0.18;

pub(crate) const BAYER_8: [u8; 64] = [
    2, 129, 34, 161, 10, 137, 42, 169,
    193, 66, 225, 98, 201, 74, 233, 106,
    50, 177, 18, 145, 58, 185, 26, 153,
    241, 114, 209, 82, 249, 122, 217, 90,
    14, 141, 46, 173, 6, 133, 38, 165,
    205, 78, 237, 110, 197, 70, 229, 102,
    62, 189, 30, 157, 54, 181, 22, 149,
    253, 126, 221, 94, 245, 118, 213, 86,
];

#[inline]
fn smoothstep(e0: f64, e1: f64, v: f64) -> f64 {
    let denom = e1 - e0;
    if denom == 0.0 {
        return if v < e0 { 0.0 } else { 1.0 };
    }
    let t = ((v - e0) / denom).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Bayer thresholds: upstream `Math.round(((value + 0.5) / 64) * 255)` of the classic matrix.
#[inline]
pub(crate) fn bayer(col: usize, row: usize) -> u8 {
    BAYER_8[((row & 7) << 3) | (col & 7)]
}

/// One quiet zone rectangle in logical px, relative to the pane.
pub struct QuietZone {
    pub left: f64,
    pub top: f64,
    pub right: f64,
    pub bottom: f64,
}

#[inline]
fn quiet_factor(x: f64, y: f64, zones: &[QuietZone]) -> f64 {
    let mut factor = 1.0f64;
    for z in zones {
        let dx = (z.left - QUIET_PADDING_PX - x)
            .max(0.0)
            .max(x - z.right - QUIET_PADDING_PX);
        let dy = (z.top - QUIET_PADDING_PX - y)
            .max(0.0)
            .max(y - z.bottom - QUIET_PADDING_PX);
        let d2 = dx * dx + dy * dy;
        if d2 == 0.0 {
            return QUIET_FLOOR;
        }
        if d2 < QUIET_FEATHER_PX * QUIET_FEATHER_PX {
            factor = factor.min(smoothstep(0.0, QUIET_FEATHER_PX, d2.sqrt()));
        }
    }
    QUIET_FLOOR + (1.0 - QUIET_FLOOR) * factor
}

/// Keep RGB until after resampling. Canvas rounds each channel to an 8-bit
/// sample before computing luminance, which affects the dither threshold.
fn scene_rgb() -> &'static image::RgbImage {
    static CACHE: OnceLock<image::RgbImage> = OnceLock::new();
    CACHE.get_or_init(|| {
        let bytes = include_bytes!("../assets/empty-chat-scene.jpg");
        image::load_from_memory_with_format(bytes, image::ImageFormat::Jpeg)
            .expect("scene jpeg")
            .into_rgb8()
    })
}

/// Separable Gaussian blur on a single-channel f32 luminance plane.
/// Uses symmetric kernel taps and a branchless interior pass.
pub(crate) fn blur_luma(data: &[f32], w: usize, h: usize, sigma: f64) -> Vec<f32> {
    if w == 0 || h == 0 || sigma < 0.05 {
        return data.to_vec();
    }
    let radius = (sigma * 3.0).ceil() as usize;
    let mut half_k = Vec::with_capacity(radius + 1);
    let mut sum = 1.0f64;
    half_k.push(1.0f64);
    for i in 1..=radius {
        let v = (-0.5 * (i as f64 / sigma).powi(2)).exp();
        half_k.push(v);
        sum += 2.0 * v;
    }
    let k: Vec<f32> = half_k.into_iter().map(|v| (v / sum) as f32).collect();
    let k0 = k[0];

    let mut tmp = vec![0f32; w * h];
    let last_x = w - 1;
    // horizontal pass
    for y in 0..h {
        let src = &data[y * w..(y + 1) * w];
        let dst = &mut tmp[y * w..(y + 1) * w];
        let inner_start = radius.min(w);
        let inner_end = w.saturating_sub(radius);
        // left edge
        for x in 0..inner_start {
            let mut acc = src[x] * k0;
            for r in 1..=radius {
                let xl = x.saturating_sub(r);
                let xr = (x + r).min(last_x);
                acc += (src[xl] + src[xr]) * k[r];
            }
            dst[x] = acc;
        }
        // interior (zero clamping)
        for x in inner_start..inner_end {
            let mut acc = src[x] * k0;
            for r in 1..=radius {
                acc += (src[x - r] + src[x + r]) * k[r];
            }
            dst[x] = acc;
        }
        // right edge
        for x in inner_end.max(inner_start)..w {
            let mut acc = src[x] * k0;
            for r in 1..=radius {
                let xl = x.saturating_sub(r);
                let xr = (x + r).min(last_x);
                acc += (src[xl] + src[xr]) * k[r];
            }
            dst[x] = acc;
        }
    }

    // vertical pass (row-major accumulation for L1 cache locality)
    let mut out = vec![0f32; w * h];
    let last_y = h - 1;
    for y in 0..h {
        let dst = &mut out[y * w..(y + 1) * w];
        let center = &tmp[y * w..(y + 1) * w];
        for x in 0..w {
            dst[x] = center[x] * k0;
        }
        for r in 1..=radius {
            let wt = k[r];
            let yt = y.saturating_sub(r);
            let yb = (y + r).min(last_y);
            let row_t = &tmp[yt * w..(yt + 1) * w];
            let row_b = &tmp[yb * w..(yb + 1) * w];
            for x in 0..w {
                dst[x] += (row_t[x] + row_b[x]) * wt;
            }
        }
    }
    out
}

// CSS radial-gradient is evaluated at pixel centers. The 0.4 CSS px fade
// scales with the device ratio, just like the 2 CSS px cell.
fn dot_coverage_lut(dot_r: f64, scale: usize) -> Vec<f32> {
    let half = scale as f64 / 2.0;
    let fade = 0.4 * half;
    let mut lut = Vec::with_capacity(scale * scale);
    for y in 0..scale {
        for x in 0..scale {
            let dx = x as f64 + 0.5 - half;
            let dy = y as f64 + 0.5 - half;
            let coverage = (dot_r + fade - dx.hypot(dy)) / fade;
            lut.push(coverage.clamp(0.0, 1.0) as f32);
        }
    }
    lut
}

#[derive(Default)]
pub struct HeroScene {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    field: Option<motion::Field>,
}

/// Build the light-mode hero backdrop bitmap at 2x logical resolution.
#[allow(dead_code)]
pub fn build_hero_scene(
    pane_w: f64,
    pane_h: f64,
    accent: (u8, u8, u8),
    zones: &[QuietZone],
) -> HeroScene {
    build_hero_scene_themed(pane_w, pane_h, accent, zones, false, 4)
}

/// Build the hero backdrop bitmap at 2x logical resolution for either dark or light mode,
/// porting upstream `EmptyChatBackdrop.tsx` `SCENE_LEVELS.dark` / `SCENE_LEVELS.light` 1:1.
pub fn build_hero_scene_themed(
    pane_w: f64,
    pane_h: f64,
    accent: (u8, u8, u8),
    zones: &[QuietZone],
    dark: bool,
    px_per_cell: usize,
) -> HeroScene {
    let (low, high, max_cov, thin_from, thin_to, sharpen_amt, thin_right_amt, invert, dot_r) =
        if dark {
            // upstream SCENE_LEVELS.dark
            (0.14, 0.90, 0.85, 1.0, 1.0, 0.0, 0.0, false, 1.6)
        } else {
            // upstream SCENE_LEVELS.light
            (LOW, HIGH, MAX, THIN_FROM, THIN_TO, SHARPEN, THIN_RIGHT, true, 2.0)
        };
    if !pane_w.is_finite() || !pane_h.is_finite() || pane_w <= 0.0 || pane_h <= 0.0 {
        return HeroScene::default();
    }
    let cols = (pane_w / CELL_PX).ceil() as usize;
    let rows = (pane_h / CELL_PX).ceil() as usize;
    if cols == 0 || rows == 0 {
        return HeroScene::default();
    }
    let width = cols as f64 * CELL_PX;
    let height = rows as f64 * CELL_PX;

    let scene = scene_rgb();
    let (sw, sh) = (scene.width() as usize, scene.height() as usize);
    let rgb = scene.as_raw();

    // cover placement (logical px, then scaled to cells)
    let scene_w = width.max(SCENE_MIN_WIDTH_PX).max(height / SCENE_ASPECT);
    let scene_h = scene_w * SCENE_ASPECT;
    let left = (width - scene_w) / 2.0;
    let top = height - scene_h;
    // in cell units
    let dx = left / CELL_PX;
    let dy = top / CELL_PX;
    let inv_dw_sw = sw as f64 / (scene_w / CELL_PX);
    let inv_dh_sh = sh as f64 / (scene_h / CELL_PX);

    // precompute horizontal sampling coordinates once per column
    let sw_max = sw as i32 - 1;
    let sh_max = sh as i32 - 1;
    let mut x_samples: Vec<(usize, usize, f32, bool)> = Vec::with_capacity(cols);
    for c in 0..cols {
        let fx = (c as f64 + 0.5 - dx) * inv_dw_sw - 0.5;
        if fx < -0.5 || fx > sw as f64 - 0.5 {
            x_samples.push((0, 0, 0.0, false));
        } else {
            let x0 = fx.floor() as i32;
            let tx = (fx - x0 as f64) as f32;
            let c0 = x0.clamp(0, sw_max) as usize;
            let c1 = (x0 + 1).clamp(0, sw_max) as usize;
            x_samples.push((c0, c1, tx, true));
        }
    }

    // sample the scene directly into a cols x rows f32 luminance plane (bilinear)
    const INV255: f32 = 1.0 / 255.0;
    let mut luma = vec![0f32; cols * rows];
    for r in 0..rows {
        let fy = (r as f64 + 0.5 - dy) * inv_dh_sh - 0.5;
        if fy < -0.5 || fy > sh as f64 - 0.5 {
            continue;
        }
        let y0 = fy.floor() as i32;
        let ty = (fy - y0 as f64) as f32;
        let wy0 = 1.0 - ty;
        let r0 = y0.clamp(0, sh_max) as usize * sw;
        let r1 = (y0 + 1).clamp(0, sh_max) as usize * sw;
        let out_row = &mut luma[r * cols..(r + 1) * cols];
        for (c, &(c0, c1, tx, valid)) in x_samples.iter().enumerate() {
            if !valid {
                continue;
            }
            let wx0 = 1.0 - tx;
            let channel = |offset: usize| {
                let sample = |i: usize| rgb[3 * i + offset] as f32;
                let top = sample(r0 + c0) * wx0 + sample(r0 + c1) * tx;
                let bottom = sample(r1 + c0) * wx0 + sample(r1 + c1) * tx;
                (top * wy0 + bottom * ty).floor()
            };
            out_row[c] = (0.2126 * channel(0) + 0.7152 * channel(1) + 0.0722 * channel(2)) * INV255;
        }
    }

    // Chrome's software canvas yields identical samples for blur(0),
    // blur(0.3px) and blur(0.6px). Only the wide unsharp mask is blurred.
    let wide = if sharpen_amt > 0.0 {
        blur_luma(&luma, cols, rows, SHARPEN_RADIUS_CELLS)
    } else {
        Vec::new()
    };

    // precompute column-dependent horizontal terms (separable Gaussian exp(-(gx^2 + gy^2)) = exp(-gx^2) * exp(-gy^2))
    let mut col_right_step = Vec::with_capacity(cols);
    let mut col_exp_gx = Vec::with_capacity(cols);
    let inv_ground_rx = 1.0 / (width * GROUND_RX);
    let ground_cx = width * GROUND_X;
    for col in 0..cols {
        let x = col as f64 * CELL_PX;
        col_right_step.push(smoothstep(width * 0.35, width * 0.85, x));
        let gx = (x - ground_cx) * inv_ground_rx;
        col_exp_gx.push((-gx * gx).exp());
    }

    // density field + ordered dither in one pass
    let mut dots = vec![0u8; cols * rows];
    let mut density = vec![0u8; cols * rows];
    let fade_start = top + scene_h * FADE_FROM;
    let fade_end = top + scene_h * FADE;
    let inv_ground_ry = 1.0 / (height * GROUND_RY);
    let ground_cy = height * GROUND_Y;
    for row in 0..rows {
        let y = row as f64 * CELL_PX + CELL_PX / 2.0;
        let thin = 1.0 - (1.0 - thin_to) * smoothstep(height * thin_from, height, y);
        let row_bottom = smoothstep(height * 0.45, height * 0.8, y);
        let sharpen = if sharpen_amt > 0.0 {
            sharpen_amt
                * smoothstep(
                    top + scene_h * SHARPEN_FROM,
                    top + scene_h * SHARPEN_TO,
                    y,
                )
        } else {
            0.0
        };
        let fade = smoothstep(fade_start, fade_end, y) * thin;
        if fade == 0.0 {
            continue;
        }
        let gy = (y - ground_cy) * inv_ground_ry;
        let row_exp_gy = (-gy * gy).exp();
        let right_scale = thin_right_amt * row_bottom;
        // upstream: density = 255 * levels.max * tone * fade * quiet * right * ground
        // — no per-theme intensity multiplier.
        let base_scale = 255.0 * max_cov * fade;
        let row_off = row * cols;
        let bayer_row = (row & 7) << 3;
        for col in 0..cols {
            let index = row_off + col;
            let lum_b = luma[index] as f64;
            let luminance = if sharpen > 0.0 {
                lum_b + sharpen * (lum_b - wide[index] as f64)
            } else {
                lum_b
            };
            let level_in = if invert { 1.0 - luminance } else { luminance };
            let tone = smoothstep(low, high, level_in);
            if tone == 0.0 {
                continue;
            }
            let right = 1.0 - right_scale * col_right_step[col];
            let ground = 1.0 - GROUND_AMOUNT * (col_exp_gx[col] * row_exp_gy);
            let quiet = if zones.is_empty() {
                1.0
            } else {
                quiet_factor(col as f64 * CELL_PX, y, zones)
            };
            let d = (base_scale * tone * quiet * right * ground)
                .round()
                .clamp(0.0, 255.0) as u8;
            density[index] = d;
            if d > BAYER_8[bayer_row | (col & 7)] {
                dots[index] = 1;
            }
        }
    }

    // stray-dot cleanup in O(1) per cell via 2D summed-area table
    let sat_w = cols + 1;
    let mut sat = vec![0u32; (rows + 1) * sat_w];
    for r in 0..rows {
        let mut row_acc = 0u32;
        let src_row = &dots[r * cols..(r + 1) * cols];
        let prev_sat = r * sat_w;
        let cur_sat = (r + 1) * sat_w;
        for c in 0..cols {
            row_acc += src_row[c] as u32;
            sat[cur_sat + c + 1] = sat[prev_sat + c + 1] + row_acc;
        }
    }
    let mut clean = dots;
    for row in 0..rows {
        let y0 = row.saturating_sub(STRAY_RADIUS_CELLS);
        let y1 = (row + STRAY_RADIUS_CELLS).min(rows - 1) + 1;
        let r0 = y0 * sat_w;
        let r1 = y1 * sat_w;
        let clean_row = &mut clean[row * cols..(row + 1) * cols];
        for col in 0..cols {
            if clean_row[col] == 0 {
                continue;
            }
            let x0 = col.saturating_sub(STRAY_RADIUS_CELLS);
            let x1 = (col + STRAY_RADIUS_CELLS).min(cols - 1) + 1;
            let count = sat[r1 + x1] + sat[r0 + x0] - sat[r0 + x1] - sat[r1 + x0];
            if count <= 1 {
                clean_row[col] = 0;
            }
        }
    }

    // ink color: raw accent in dark mode, softened toward white in light mode
    let ink = if dark {
        accent
    } else {
        (
            (accent.0 as f64 + (255.0 - accent.0 as f64) * LIGHT_INK_SOFTEN).round() as u8,
            (accent.1 as f64 + (255.0 - accent.1 as f64) * LIGHT_INK_SOFTEN).round() as u8,
            (accent.2 as f64 + (255.0 - accent.2 as f64) * LIGHT_INK_SOFTEN).round() as u8,
        )
    };

    // output resolution matches the display scale exactly: the bitmap must map
    // 1:1 onto device pixels. any resampling (down OR up) of the binary dither
    // destroys dot contrast — downscale muddies, upscale smears the solid cores.
    let scale = px_per_cell.max(2);
    let out_w = cols * scale;
    let out_h = rows * scale;
    let mut rgba = vec![0u8; out_w * out_h * 4];
    let cov_lut = dot_coverage_lut(dot_r * scale as f64 / 4.0, scale);
    let ink_r = ink.0 as f32;
    let ink_g = ink.1 as f32;
    let ink_b = ink.2 as f32;

    if dark {
        // Electron dark inner canvas: #111111 + pre-blended dot RGBA LUT (zero float per dot!)
        let mut dot_lut = vec![0u8; scale * scale * 4];
        for idx in 0..scale * scale {
            let a = cov_lut[idx];
            let inv = 1.0 - a;
            let o = idx * 4;
            dot_lut[o] = (ink_r * a + 17.0 * inv).round() as u8;
            dot_lut[o + 1] = (ink_g * a + 17.0 * inv).round() as u8;
            dot_lut[o + 2] = (ink_b * a + 17.0 * inv).round() as u8;
            dot_lut[o + 3] = 255;
        }
        // Fill background using a single template row + fast memcpy per scanline
        let mut bg_row = vec![0u8; out_w * 4];
        for px in bg_row.chunks_exact_mut(4) {
            px.copy_from_slice(&[17, 17, 17, 255]);
        }
        let row_stride = out_w * 4;
        let dot_row_bytes = scale * 4;
        let band_bytes = scale * row_stride;
        let n_threads = std::thread::available_parallelism()
            .map(|n| n.get().min(8))
            .unwrap_or(1);
        if n_threads > 1 && rows >= 32 {
            let chunk_rows = rows.div_ceil(n_threads);
            let chunk_bytes = chunk_rows * band_bytes;
            let bg_row_ref = &bg_row;
            let dot_lut_ref = &dot_lut;
            let clean_ref = &clean;
            std::thread::scope(|s| {
                for (t_idx, chunk) in rgba.chunks_mut(chunk_bytes).enumerate() {
                    let row_start = t_idx * chunk_rows;
                    s.spawn(move || {
                        for (local_r, band) in chunk.chunks_exact_mut(band_bytes).enumerate() {
                            let row = row_start + local_r;
                            for oy in 0..scale {
                                band[oy * row_stride..(oy + 1) * row_stride]
                                    .copy_from_slice(bg_row_ref);
                            }
                            let clean_row = &clean_ref[row * cols..(row + 1) * cols];
                            for (col, &has_dot) in clean_row.iter().enumerate() {
                                if has_dot == 0 {
                                    continue;
                                }
                                let x_off = col * dot_row_bytes;
                                for oy in 0..scale {
                                    let dst = oy * row_stride + x_off;
                                    let src = oy * dot_row_bytes;
                                    band[dst..dst + dot_row_bytes]
                                        .copy_from_slice(&dot_lut_ref[src..src + dot_row_bytes]);
                                }
                            }
                        }
                    });
                }
            });
        } else {
            for (row, band) in rgba.chunks_exact_mut(band_bytes).enumerate() {
                for oy in 0..scale {
                    band[oy * row_stride..(oy + 1) * row_stride].copy_from_slice(&bg_row);
                }
                let clean_row = &clean[row * cols..(row + 1) * cols];
                for (col, &has_dot) in clean_row.iter().enumerate() {
                    if has_dot == 0 {
                        continue;
                    }
                    let x_off = col * dot_row_bytes;
                    for oy in 0..scale {
                        let dst = oy * row_stride + x_off;
                        let src = oy * dot_row_bytes;
                        band[dst..dst + dot_row_bytes]
                            .copy_from_slice(&dot_lut[src..src + dot_row_bytes]);
                    }
                }
            }
        }
    } else {
        // paper wash: vertical gradient accent 3% -> 9% at 55% of height, fused with dot stamping
        // color-mix with transparent preserves the accent's chroma and
        // changes its alpha. Composite that wash once onto the white paper.
        let row_bg: Vec<[u8; 4]> = (0..out_h)
            .map(|py| paper_row(accent, py, out_h))
            .collect();
        let row_stride = out_w * 4;
        let dot_row_bytes = scale * 4;
        let n_threads = std::thread::available_parallelism()
            .map(|n| n.get().min(8))
            .unwrap_or(1);
        let render_light_band = |py_start: usize, chunk: &mut [u8], cov_lut: &[f32], clean: &[u8], row_bg: &[[u8; 4]]| {
            let mut flat_row = vec![0u8; row_stride];
            let mut last_px = [0u8; 4];
            let mut has_flat = false;
            let mut dot_scan = vec![0u8; dot_row_bytes];
            for (local_py, dst_row) in chunk.chunks_exact_mut(row_stride).enumerate() {
                let py = py_start + local_py;
                let bg_px = row_bg[py];
                if !has_flat || bg_px != last_px {
                    last_px = bg_px;
                    has_flat = true;
                    for slot in flat_row.chunks_exact_mut(4) {
                        slot.copy_from_slice(&bg_px);
                    }
                }
                dst_row.copy_from_slice(&flat_row);
                let sky = ((py as f64 / out_h as f64) / 0.42).min(1.0) as f32;
                if sky <= 0.0 {
                    continue;
                }
                let row = py / scale;
                let oy = py - row * scale;
                let lut_row = oy * scale;
                let bg_r = bg_px[0] as f32;
                let bg_g = bg_px[1] as f32;
                let bg_b = bg_px[2] as f32;
                for ox in 0..scale {
                    let a = cov_lut[lut_row + ox] * sky;
                    let inv = 1.0 - a;
                    let o = ox * 4;
                    dot_scan[o] = (ink_r * a + bg_r * inv).round() as u8;
                    dot_scan[o + 1] = (ink_g * a + bg_g * inv).round() as u8;
                    dot_scan[o + 2] = (ink_b * a + bg_b * inv).round() as u8;
                    dot_scan[o + 3] = 255;
                }
                let clean_row = &clean[row * cols..(row + 1) * cols];
                for (col, &has_dot) in clean_row.iter().enumerate() {
                    if has_dot == 0 {
                        continue;
                    }
                    let x_off = col * dot_row_bytes;
                    dst_row[x_off..x_off + dot_row_bytes].copy_from_slice(&dot_scan);
                }
            }
        };
        if n_threads > 1 && out_h >= 128 {
            let chunk_py = out_h.div_ceil(n_threads);
            let chunk_bytes = chunk_py * row_stride;
            let cov_ref = &cov_lut;
            let clean_ref = &clean;
            let bg_ref = &row_bg;
            std::thread::scope(|s| {
                for (t_idx, chunk) in rgba.chunks_mut(chunk_bytes).enumerate() {
                    let py_start = t_idx * chunk_py;
                    s.spawn(move || {
                        render_light_band(py_start, chunk, cov_ref, clean_ref, bg_ref);
                    });
                }
            });
        } else {
            render_light_band(0, &mut rgba, &cov_lut, &clean, &row_bg);
        }
    }

    HeroScene {
        width: out_w as u32,
        height: out_h as u32,
        rgba,
        field: Some(motion::Field::Temple { density, dots: clean, ink, accent }),
    }
}

fn paper_row(accent: (u8,u8,u8), py: usize, height: usize) -> [u8;4] {
    let fraction = ((py as f64 + 0.5) / height as f64 / 0.55).min(1.0);
    let alpha = LIGHT_PAPER_PERCENT / 300.0 * (1.0 + 2.0 * fraction);
    let blend = |c: u8| (255.0 - (255 - c) as f64 * alpha).round() as u8;
    [blend(accent.0), blend(accent.1), blend(accent.2), 255]
}

#[derive(Clone, Copy)]
struct GradientCell {
    bg: [u8; 3],
    opacity: f32,
    has_dot: bool,
}

#[allow(clippy::too_many_arguments)]
fn render_gradient_rows(
    py_start: usize,
    chunk: &mut [u8],
    cols: usize,
    scale: usize,
    row_stride: usize,
    cov_lut: &[f32],
    cells: &[GradientCell],
    accent: (u8, u8, u8),
) {
    let cell_bytes = scale * 4;
    let accentf = (accent.0 as f32, accent.1 as f32, accent.2 as f32);
    for (local_py, dst_row) in chunk.chunks_exact_mut(row_stride).enumerate() {
        let py = py_start + local_py;
        let row = py / scale;
        let oy = py - row * scale;
        for col in 0..cols {
            let cell = cells[row * cols + col];
            let x_off = col * cell_bytes;
            for ox in 0..scale {
                let coverage = if cell.has_dot { cov_lut[oy * scale + ox] * cell.opacity } else { 0.0 };
                let inv = 1.0 - coverage;
                let o = x_off + ox * 4;
                dst_row[o] = (accentf.0 * coverage + cell.bg[0] as f32 * inv).round() as u8;
                dst_row[o + 1] = (accentf.1 * coverage + cell.bg[1] as f32 * inv).round() as u8;
                dst_row[o + 2] = (accentf.2 * coverage + cell.bg[2] as f32 * inv).round() as u8;
                dst_row[o + 3] = 255;
            }
        }
    }
}

const GRADIENT_PATCH_PX: f64 = 260.0;
const GRADIENT_DETAIL_PX: f64 = 110.0;
const GRADIENT_PATCHINESS: f64 = 0.85;
const GRADIENT_FLOOR_Y: f64 = 0.6;
const GRADIENT_MAX_DENSITY: f64 = 0.62;
const GRADIENT_MIN_OPACITY: f64 = 0.2;
const GRADIENT_HAZE_PERCENT: f64 = 0.18;
const GRADIENT_SEED: i32 = 17;
const GRADIENT_COS: f64 = 0.8253356149096783;
const GRADIENT_SIN: f64 = 0.5646424733950354;
const GRADIENT_WAVE_LENGTH_PX: f64 = 95.0;
const GRADIENT_WAVE_DEPTH: f64 = 0.38;
const GRADIENT_LATTICE_CELLS: usize = 6;
const GRADIENT_BLOBS: [(f64, f64, f64, f64); 3] = [
    (0.15, -0.05, 0.45, 0.9),
    (0.6, 0.0, 0.4, 0.75),
    (1.0, 0.15, 0.32, 0.6),
];

fn gradient_hash2(x: i32, y: i32) -> f64 {
    let mut h = x
        .wrapping_mul(374761393)
        .wrapping_add(y.wrapping_mul(668265263))
        .wrapping_add(GRADIENT_SEED);
    h = (h ^ (((h as u32) >> 13) as i32)).wrapping_mul(1274126177);
    (((h ^ (((h as u32) >> 16) as i32)) as u32) as f64) / 4294967296.0
}

fn gradient_noise(x: f64, y: f64) -> f64 {
    let x0 = x.floor();
    let y0 = y.floor();
    let fx = smoothstep(0.0, 1.0, x - x0);
    let fy = smoothstep(0.0, 1.0, y - y0);
    let xi = x0 as i32;
    let yi = y0 as i32;
    let top = gradient_hash2(xi, yi)
        + (gradient_hash2(xi + 1, yi) - gradient_hash2(xi, yi)) * fx;
    let bottom = gradient_hash2(xi, yi + 1)
        + (gradient_hash2(xi + 1, yi + 1) - gradient_hash2(xi, yi + 1)) * fx;
    top + (bottom - top) * fy
}

/// Build the first gradient frame. Haze, quiet zones and falloff stay fixed
/// while the worker advances the noise lattice.
pub fn build_gradient_scene_themed(
    pane_w: f64,
    pane_h: f64,
    accent: (u8, u8, u8),
    zones: &[QuietZone],
    dark: bool,
    px_per_cell: usize,
) -> HeroScene {
    if !pane_w.is_finite() || !pane_h.is_finite() || pane_w <= 0.0 || pane_h <= 0.0 {
        return HeroScene::default();
    }
    let cols = (pane_w / CELL_PX).ceil().max(1.0) as usize;
    let rows = (pane_h / CELL_PX).ceil().max(1.0) as usize;
    let width = cols as f64 * CELL_PX;
    let height = rows as f64 * CELL_PX;
    let diagonal_squared = width * width + height * height;
    let scale = px_per_cell.max(2);
    let out_w = cols * scale;
    let out_h = rows * scale;
    let mut rgba = vec![0u8; out_w * out_h * 4];
    let dot_r = if dark { 1.6 } else { 2.0 };
    let cov_lut = dot_coverage_lut(dot_r * scale as f64 / 4.0, scale);
    let background = if dark { 17.0 } else { 255.0 };
    let accentf = (accent.0 as f32, accent.1 as f32, accent.2 as f32);

    let mut cells = vec![
        GradientCell {
            bg: [background as u8, background as u8, background as u8],
            opacity: 0.0,
            has_dot: false,
        };
        cols * rows
    ];
    let mut base = vec![0.0f32; cols * rows];
    let mut active_rows = 0usize;
    for row in 0..rows {
        let y = row as f64 * CELL_PX + CELL_PX / 2.0;
        let falloff = 1.0 - smoothstep(0.0, height * GRADIENT_FLOOR_Y, y);
        if falloff > 0.0 {
            active_rows = row + 1;
        }
        let haze_mask = (1.0 - y / (height * 0.7)).clamp(0.0, 1.0);
        for col in 0..cols {
            let x = col as f64 * CELL_PX + CELL_PX / 2.0;
            let mut glow = 0.0f64;
            let mut haze_transparent = 1.0f64;
            for &(bx, by, radius, strength) in &GRADIENT_BLOBS {
                let cx = bx * width;
                let cy = by * height;
                let decay = -1.6 / (radius * radius * diagonal_squared);
                let dx = x - cx;
                let dy = y - cy;
                glow += strength * ((dx * dx + dy * dy) * decay).exp();
                let nx = dx / (width * radius * 1.4);
                let ny = dy / (height * radius * 1.2);
                let ellipse = (nx * nx + ny * ny).sqrt();
                let haze = (strength * GRADIENT_HAZE_PERCENT * 100.).round() / 100.;
                let alpha = haze * (1.0 - ellipse / 0.7).max(0.0);
                haze_transparent *= 1.0 - alpha.min(1.0);
            }
            let quiet = if zones.is_empty() { 1.0 } else { quiet_factor(x, y, zones) };
            base[row * cols + col] = (glow.min(1.0) * falloff * quiet) as f32;
            let haze_a = ((1.0 - haze_transparent) * haze_mask).clamp(0.0, 1.0) as f32;
            cells[row * cols + col] = GradientCell {
                bg: [
                    (accentf.0 * haze_a + background as f32 * (1.0 - haze_a)).round() as u8,
                    (accentf.1 * haze_a + background as f32 * (1.0 - haze_a)).round() as u8,
                    (accentf.2 * haze_a + background as f32 * (1.0 - haze_a)).round() as u8,
                ],
                opacity: 0.0,
                has_dot: false,
            };
        }
    }

    let mut density = vec![0; cols * rows];
    gradient_density(&mut density, &base, cols, active_rows, 0.);
    for (index, cell) in cells.iter_mut().enumerate().take(active_rows * cols) {
        cell.has_dot = density[index] > bayer(index % cols, index / cols);
        cell.opacity = gradient_opacity(density[index]);
    }
    render_gradient(&mut rgba, cols, scale, &cov_lut, &cells, accent);
    HeroScene {
        width: out_w as u32,
        height: out_h as u32,
        rgba,
        field: Some(motion::Field::Gradient { base, active_rows, cells, density, ink: accent }),
    }
}

fn gradient_opacity(density: u8) -> f32 {
    let level = (density as f64 / (255.0 * GRADIENT_MAX_DENSITY)).min(1.0);
    (255. * (GRADIENT_MIN_OPACITY + (1.0 - GRADIENT_MIN_OPACITY) * level)).round() as f32 / 255.
}

fn gradient_density(density: &mut [u8], base: &[f32], cols: usize, active_rows: usize, seconds: f64) {
    // Match upstream's coarse motion lattice, then bilinearly interpolate it
    // into individual dot cells. Sampling the noise per cell makes the bands far too busy.
    let step = GRADIENT_LATTICE_CELLS;
    let lattice_cols = cols.div_ceil(step) + 1;
    let lattice_rows = active_rows.div_ceil(step) + 1;
    // Electron stores both arrays in Float32Array, then interpolates in f64.
    let mut lattice = vec![0.0f32; lattice_cols * lattice_rows];
    for ly in 0..lattice_rows {
        let y = ly as f64 * step as f64 * CELL_PX;
        for lx in 0..lattice_cols {
            let x = lx as f64 * step as f64 * CELL_PX;
            let u = x * GRADIENT_COS - y * GRADIENT_SIN;
            let v = x * GRADIENT_SIN + y * GRADIENT_COS;
            let noise = 0.65 * gradient_noise(u / GRADIENT_PATCH_PX + seconds * 0.035, v / GRADIENT_PATCH_PX - seconds * 0.02)
                + 0.35 * gradient_noise(u / GRADIENT_DETAIL_PX + 31.0 - seconds * 0.06, v / GRADIENT_DETAIL_PX + 7.0 + seconds * 0.03);
            let patch = 1.0 - GRADIENT_PATCHINESS
                + GRADIENT_PATCHINESS * smoothstep(0.3, 0.72, noise);
            let band = 0.5 + 0.5 * (u / GRADIENT_WAVE_LENGTH_PX - seconds * 0.55 + noise * 4.0).sin();
            lattice[ly * lattice_cols + lx] =
                (patch * (1.0 - GRADIENT_WAVE_DEPTH + GRADIENT_WAVE_DEPTH * band)) as f32;
        }
    }
    for row in 0..active_rows {
        let ly = row / step;
        let fy = (row - ly * step) as f64 / step as f64;
        let top = ly * lattice_cols;
        let bottom = (ly + 1).min(lattice_rows - 1) * lattice_cols;
        for col in 0..cols {
            let index = row * cols + col;
            let level = base[index] as f64;
            if level == 0.0 {
                continue;
            }
            let lx = col / step;
            let fx = (col - lx * step) as f64 / step as f64;
            let lx1 = (lx + 1).min(lattice_cols - 1);
            let interpolate = |offset: usize| {
                let left = lattice[offset + lx] as f64;
                left + (lattice[offset + lx1] as f64 - left) * fx
            };
            let upper = interpolate(top);
            let lower = interpolate(bottom);
            let motion = upper + (lower - upper) * fy;
            density[index] = (255.0 * GRADIENT_MAX_DENSITY * level * motion)
                .round()
                .clamp(0.0, 255.0) as u8;
        }
    }
}

fn render_gradient(rgba: &mut [u8], cols: usize, scale: usize, cov_lut: &[f32], cells: &[GradientCell], accent: (u8,u8,u8)) {
    let row_stride = cols * scale * 4;
    let out_h = rgba.len() / row_stride;
    let n_threads = std::thread::available_parallelism()
        .map(|n| n.get().min(8))
        .unwrap_or(1);
    if n_threads > 1 && out_h >= 128 {
        let chunk_py = out_h.div_ceil(n_threads);
        let chunk_bytes = chunk_py * row_stride;
        let cov_ref = cov_lut;
        let cells_ref = cells;
        std::thread::scope(|scope| {
            for (t_idx, chunk) in rgba.chunks_mut(chunk_bytes).enumerate() {
                let py_start = t_idx * chunk_py;
                scope.spawn(move || {
                    render_gradient_rows(
                        py_start,
                        chunk,
                        cols,
                        scale,
                        row_stride,
                        cov_ref,
                        cells_ref,
                        accent,
                    );
                });
            }
        });
    } else {
        render_gradient_rows(0, rgba, cols, scale, row_stride, cov_lut, cells, accent);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bench_hero_scene_optimized() {
        let pane_w = 890.0f64;
        let pane_h = 756.0f64;
        let zones = vec![
            QuietZone { left: pane_w / 2.0 - 180.0, top: 10.0, right: pane_w / 2.0 + 180.0, bottom: 62.0 },
            QuietZone { left: pane_w / 2.0 - 368.0, top: 300.0, right: pane_w / 2.0 + 368.0, bottom: 430.0 },
            QuietZone { left: 76.0, top: 570.0, right: 812.0, bottom: 660.0 },
        ];
        // warm JPEG cache once, then measure both cold and warm
        let t_cold = std::time::Instant::now();
        let scene = build_hero_scene(pane_w, pane_h, (0xc7, 0x46, 0x14), &zones);
        let dt_cold = t_cold.elapsed();
        let t_warm = std::time::Instant::now();
        let scene2 = build_hero_scene(pane_w, pane_h, (0xc7, 0x46, 0x14), &zones);
        let dt_warm = t_warm.elapsed();
        let sum: u64 = scene.rgba.iter().map(|&b| b as u64).sum();
        // Calibrated against the channel-rounded Canvas sampling and 2px
        // light dots. Keep the original 0.05% tolerance across JPEG decoders.
        const EXPECTED_SUM: u64 = 2_432_023_524;
        eprintln!(
            "OPTIMIZED hero_scene: {}x{} cold={:?}, warm={:?}, byte_sum={} (baseline={EXPECTED_SUM})",
            scene.width, scene.height, dt_cold, dt_warm, sum
        );
        assert_eq!(scene.width, 1780);
        assert_eq!(scene.height, 1512);
        assert_eq!(scene.rgba, scene2.rgba);
        let diff_pct = sum.abs_diff(EXPECTED_SUM) as f64 / EXPECTED_SUM as f64 * 100.0;
        assert!(diff_pct < 0.05, "byte_sum drifted by {diff_pct:.4}%");
    }

    #[test]
    fn gradient_scene_is_deterministic_and_draws_accent() {
        let first = build_gradient_scene_themed(240.0, 140.0, (0xf2, 0x61, 0x2d), &[], true, 4);
        let second = build_gradient_scene_themed(240.0, 140.0, (0xf2, 0x61, 0x2d), &[], true, 4);
        assert_eq!(first.width, second.width);
        assert_eq!(first.height, second.height);
        assert_eq!(first.rgba, second.rgba);
        assert!(first.rgba.chunks_exact(4).any(|px| px[3] == 255));
        assert!(first.rgba.chunks_exact(4).any(|px| px[0] > 100 && px[0] > px[2]));
    }

    #[test]
    fn hero_scene_handles_degenerate_dimensions_without_panic() {
        for (w, h) in [
            (0.0, 0.0),
            (0.0, 100.0),
            (100.0, 0.0),
            (-10.0, 100.0),
            (f64::NAN, 100.0),
            (f64::INFINITY, 100.0),
            (1.0, 1.0),
            (2.0, 2.0),
        ] {
            let s = build_hero_scene(w, h, (0xc7, 0x46, 0x14), &[]);
            assert_eq!(s.rgba.len(), s.width as usize * s.height as usize * 4);
            let g = build_gradient_scene_themed(w, h, (0xc7, 0x46, 0x14), &[], true, 4);
            assert_eq!(g.rgba.len(), g.width as usize * g.height as usize * 4);
        }
    }
}
