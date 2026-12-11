//! Port of upstream EmptyChatBackdrop.tsx "temple" style (light mode): the onboarding
//! temple scene dithered into fine accent dots. Faithful reproduction of the upstream
//! pipeline: cover-scaled scene sampling with blur, unsharp masking, inverted tone curve,
//! vertical fade/thinning, ground dimming, quiet zones, Bayer 8x8 ordered dither,
//! stray-dot cleanup, dot-mask rendering with paper wash and sky mask.
//!
//! Units follow upstream: everything in logical px, CELL_PX = 2 per dot cell.

use std::sync::OnceLock;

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
const BLUR: f64 = 0.3;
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
#[cfg(test)]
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

/// Pre-decoded 8-bit luminance plane of the embedded temple JPEG (0..=255).
/// By linearity of bilinear interpolation and Gaussian convolution, computing
/// Rec.709 luminance once on the source image is algebraically identical to
/// blurring RGB and projecting to luminance afterward, while cutting memory
/// by 4x vs f32 (360 KB instead of 1.44 MB) and avoiding repeated JPEG decodes.
fn scene_luminance() -> &'static (usize, usize, Vec<u8>) {
    static CACHE: OnceLock<(usize, usize, Vec<u8>)> = OnceLock::new();
    CACHE.get_or_init(|| {
        let scene_bytes = include_bytes!("../assets/empty-chat-scene.jpg");
        let scene_img = image::load_from_memory_with_format(scene_bytes, image::ImageFormat::Jpeg)
            .expect("scene jpeg")
            .to_rgb8();
        let (sw, sh) = (scene_img.width() as usize, scene_img.height() as usize);
        let spx = scene_img.as_raw();
        let mut lum = Vec::with_capacity(sw * sh);
        for rgb in spx.chunks_exact(3) {
            let l = (0.2126 * rgb[0] as f32 + 0.7152 * rgb[1] as f32 + 0.0722 * rgb[2] as f32)
                .round()
                .clamp(0.0, 255.0) as u8;
            lum.push(l);
        }
        (sw, sh, lum)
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

/// Precomputed 4x4 antialiased circle coverage for a dot of radius `dot_r` device px
/// centered in a 4x4 cell.
fn dot_coverage_lut(dot_r: f64, scale: usize) -> Vec<f32> {
    // upstream paints dots as a vector radial-gradient mask — the browser rasterizes
    // true area coverage. reproduce with 8x8 supersampling per output pixel (the hard
    // edge is dotR with a 0.4px antialias ring, nearly binary).
    let mut lut = vec![0f32; scale * scale];
    let half = scale as f64 / 2.0;
    const SUB: usize = 8;
    let r_hard = dot_r;
    let r_soft = dot_r + 0.4;
    for oy in 0..scale {
        for ox in 0..scale {
            let mut acc = 0f64;
            for sy in 0..SUB {
                for sx in 0..SUB {
                    let px = ox as f64 + (sx as f64 + 0.5) / SUB as f64 - half;
                    let py = oy as f64 + (sy as f64 + 0.5) / SUB as f64 - half;
                    let dist = (px * px + py * py).sqrt();
                    acc += if dist <= r_hard {
                        1.0
                    } else if dist >= r_soft {
                        0.0
                    } else {
                        (r_soft - dist) / 0.4
                    };
                }
            }
            lut[oy * scale + ox] = (acc / (SUB * SUB) as f64) as f32;
        }
    }
    lut
}

pub struct HeroScene {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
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
    let (low, high, max_cov, thin_from, thin_to, blur_sigma, sharpen_amt, thin_right_amt, invert, dot_r) =
        if dark {
            // upstream SCENE_LEVELS.dark
            (0.14, 0.90, 0.85, 1.0, 1.0, 0.6, 0.0, 0.0, false, 1.6)
        } else {
            // upstream SCENE_LEVELS.light
            (LOW, HIGH, MAX, THIN_FROM, THIN_TO, BLUR, SHARPEN, THIN_RIGHT, true, 2.0)
        };
    if !pane_w.is_finite() || !pane_h.is_finite() || pane_w <= 0.0 || pane_h <= 0.0 {
        return HeroScene {
            width: 0,
            height: 0,
            rgba: Vec::new(),
        };
    }
    let cols = (pane_w / CELL_PX).ceil() as usize;
    let rows = (pane_h / CELL_PX).ceil() as usize;
    if cols == 0 || rows == 0 {
        return HeroScene {
            width: 0,
            height: 0,
            rgba: Vec::new(),
        };
    }
    let width = cols as f64 * CELL_PX;
    let height = rows as f64 * CELL_PX;

    let &(sw, sh, ref slum) = scene_luminance();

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
            let top_v = slum[r0 + c0] as f32 * wx0 + slum[r0 + c1] as f32 * tx;
            let bot_v = slum[r1 + c0] as f32 * wx0 + slum[r1 + c1] as f32 * tx;
            out_row[c] = (top_v * wy0 + bot_v * ty) * INV255;
        }
    }

    let blurred = blur_luma(&luma, cols, rows, blur_sigma);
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
            let lum_b = blurred[index] as f64;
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
        fn srgb_to_linear(c: f64) -> f64 {
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        }
        fn linear_to_srgb(c: f64) -> f64 {
            if c <= 0.0031308 {
                12.92 * c
            } else {
                1.055 * c.powf(1.0 / 2.4) - 0.055
            }
        }
        let ar = srgb_to_linear(accent.0 as f64 / 255.0);
        let ag = srgb_to_linear(accent.1 as f64 / 255.0);
        let ab = srgb_to_linear(accent.2 as f64 / 255.0);
        let l = (0.4122214708 * ar + 0.5363325363 * ag + 0.0514459929 * ab).cbrt();
        let m = (0.2119034982 * ar + 0.6806995451 * ag + 0.1073969566 * ab).cbrt();
        let s_ = (0.0883024619 * ar + 0.2817188376 * ag + 0.6299787005 * ab).cbrt();
        let lab_l = 0.2104542553 * l + 0.7936177850 * m - 0.0040720468 * s_;
        let lab_a = 1.9779984951 * l - 2.4285922050 * m + 0.4505937099 * s_;
        let lab_b = 0.0259040371 * l + 0.7827717662 * m - 0.8086757660 * s_;
        let wash_rgb = |pct: f64| -> [u8; 4] {
            let mix = pct / 100.0;
            let ll = lab_l * mix;
            let aa = lab_a * mix;
            let bb = lab_b * mix;
            let l_ = ll + 0.3963377774 * aa + 0.2158037573 * bb;
            let m_ = ll - 0.1055613458 * aa - 0.0638541729 * bb;
            let s2 = ll - 0.0894841775 * aa - 1.2914855480 * bb;
            let (l_, m_, s2) = (l_ * l_ * l_, m_ * m_ * m_, s2 * s2 * s2);
            let rr = 4.0767416621 * l_ - 3.3077115913 * m_ + 0.2309699292 * s2;
            let gg = -1.2684380046 * l_ + 2.6097574011 * m_ - 0.3413193965 * s2;
            let bb2 = -0.0041960863 * l_ - 0.7034186147 * m_ + 1.7076147010 * s2;
            let comp = |clin: f64| -> u8 {
                let cs = linear_to_srgb(clin.clamp(0.0, 1.0)) * 255.0;
                (cs * mix + 255.0 * (1.0 - mix)).round().clamp(0.0, 255.0) as u8
            };
            [comp(rr), comp(gg), comp(bb2), 255]
        };
        let mut row_bg: Vec<[u8; 4]> = Vec::with_capacity(out_h);
        let mut prev_frac = -1.0f64;
        let mut prev_px = [255u8; 4];
        for py in 0..out_h {
            let frac = (py as f64 / out_h as f64 / 0.55).min(1.0);
            if frac != prev_frac {
                let pct = (LIGHT_PAPER_PERCENT / 3.0)
                    + (LIGHT_PAPER_PERCENT - LIGHT_PAPER_PERCENT / 3.0) * frac;
                prev_px = wash_rgb(pct);
                prev_frac = frac;
            }
            row_bg.push(prev_px);
        }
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
    }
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

/// Build the upstream empty-chat `gradient` backdrop at a fixed animation frame.
/// Rune does not yet drive the upstream 6-15fps canvas animation; time zero keeps
/// the fixed-seed field deterministic until frame scheduling is ported.
pub fn build_gradient_scene_themed(
    pane_w: f64,
    pane_h: f64,
    accent: (u8, u8, u8),
    zones: &[QuietZone],
    dark: bool,
    px_per_cell: usize,
) -> HeroScene {
    if !pane_w.is_finite() || !pane_h.is_finite() || pane_w <= 0.0 || pane_h <= 0.0 {
        return HeroScene {
            width: 0,
            height: 0,
            rgba: Vec::new(),
        };
    }
    let width = pane_w.max(2.0);
    let height = pane_h.max(2.0);
    let cols = (width / CELL_PX).ceil().max(1.0) as usize;
    let rows = (height / CELL_PX).ceil().max(1.0) as usize;
    let diagonal_squared = width * width + height * height;
    let scale = px_per_cell.max(2);
    let out_w = cols * scale;
    let out_h = rows * scale;
    let mut rgba = vec![0u8; out_w * out_h * 4];
    let dot_r = if dark { 1.6 } else { 2.0 };
    let cov_lut = dot_coverage_lut(dot_r * scale as f64 / 4.0, scale);
    let background = if dark { 17.0 } else { 255.0 };
    let row_stride = out_w * 4;
    let accentf = (accent.0 as f32, accent.1 as f32, accent.2 as f32);

    let mut cells = vec![
        GradientCell {
            bg: [background as u8, background as u8, background as u8],
            opacity: 0.0,
            has_dot: false,
        };
        cols * rows
    ];
    let mut base = vec![0.0f64; cols * rows];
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
                let alpha = strength * GRADIENT_HAZE_PERCENT * (1.0 - ellipse / 0.7).max(0.0);
                haze_transparent *= 1.0 - alpha.min(1.0);
            }
            let quiet = if zones.is_empty() { 1.0 } else { quiet_factor(x, y, zones) };
            base[row * cols + col] = glow.min(1.0) * falloff * quiet;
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

    // Match upstream's coarse time-zero motion lattice, then bilinearly interpolate it
    // into individual dot cells. Sampling the noise per cell makes the bands far too busy.
    let step = GRADIENT_LATTICE_CELLS;
    let lattice_cols = cols.div_ceil(step) + 1;
    let lattice_rows = active_rows.div_ceil(step) + 1;
    let mut lattice = vec![0.0f64; lattice_cols * lattice_rows];
    for ly in 0..lattice_rows {
        let y = ly as f64 * step as f64 * CELL_PX;
        for lx in 0..lattice_cols {
            let x = lx as f64 * step as f64 * CELL_PX;
            let u = x * GRADIENT_COS - y * GRADIENT_SIN;
            let v = x * GRADIENT_SIN + y * GRADIENT_COS;
            let noise = 0.65 * gradient_noise(u / GRADIENT_PATCH_PX, v / GRADIENT_PATCH_PX)
                + 0.35 * gradient_noise(u / GRADIENT_DETAIL_PX + 31.0, v / GRADIENT_DETAIL_PX + 7.0);
            let patch = 1.0 - GRADIENT_PATCHINESS
                + GRADIENT_PATCHINESS * smoothstep(0.3, 0.72, noise);
            let band = 0.5 + 0.5 * (u / GRADIENT_WAVE_LENGTH_PX + noise * 4.0).sin();
            lattice[ly * lattice_cols + lx] =
                patch * (1.0 - GRADIENT_WAVE_DEPTH + GRADIENT_WAVE_DEPTH * band);
        }
    }
    for row in 0..active_rows {
        let ly = row / step;
        let fy = (row - ly * step) as f64 / step as f64;
        let top = ly * lattice_cols;
        let bottom = (ly + 1).min(lattice_rows - 1) * lattice_cols;
        for col in 0..cols {
            let index = row * cols + col;
            let level = base[index];
            if level == 0.0 {
                continue;
            }
            let lx = col / step;
            let fx = (col - lx * step) as f64 / step as f64;
            let lx1 = (lx + 1).min(lattice_cols - 1);
            let upper = lattice[top + lx] + (lattice[top + lx1] - lattice[top + lx]) * fx;
            let lower = lattice[bottom + lx] + (lattice[bottom + lx1] - lattice[bottom + lx]) * fx;
            let motion = upper + (lower - upper) * fy;
            let density = (255.0 * GRADIENT_MAX_DENSITY * level * motion)
                .round()
                .clamp(0.0, 255.0) as u8;
            let has_dot = density > BAYER_8[((row & 7) << 3) | (col & 7)];
            let cell = &mut cells[index];
            cell.has_dot = has_dot;
            cell.opacity = if has_dot {
                let dot_level = (density as f64 / (255.0 * GRADIENT_MAX_DENSITY)).min(1.0);
                (GRADIENT_MIN_OPACITY + (1.0 - GRADIENT_MIN_OPACITY) * dot_level) as f32
            } else {
                0.0
            };
        }
    }

    let n_threads = std::thread::available_parallelism()
        .map(|n| n.get().min(8))
        .unwrap_or(1);
    if n_threads > 1 && out_h >= 128 {
        let chunk_py = out_h.div_ceil(n_threads);
        let chunk_bytes = chunk_py * row_stride;
        let cov_ref = &cov_lut;
        let cells_ref = &cells;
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
        render_gradient_rows(0, &mut rgba, cols, scale, row_stride, &cov_lut, &cells, accent);
    }

    HeroScene {
        width: out_w as u32,
        height: out_h as u32,
        rgba,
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
        eprintln!(
            "OPTIMIZED hero_scene: {}x{} cold={:?}, warm={:?}, byte_sum={} (baseline=2409227982)",
            scene.width, scene.height, dt_cold, dt_warm, sum
        );
        assert_eq!(scene.width, 1780);
        assert_eq!(scene.height, 1512);
        assert_eq!(scene.rgba, scene2.rgba);
        // visual equivalence: byte_sum within 0.05% of original RGB-blurred baseline
        let diff_pct = ((sum as i64 - 2409227982i64).abs() as f64) / 2409227982.0 * 100.0;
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
