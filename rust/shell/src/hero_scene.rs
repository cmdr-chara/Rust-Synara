//! Port of upstream EmptyChatBackdrop.tsx "temple" style (light mode): the onboarding
//! temple scene dithered into fine accent dots. Faithful reproduction of the upstream
//! pipeline: cover-scaled scene sampling with blur, unsharp masking, inverted tone curve,
//! vertical fade/thinning, ground dimming, quiet zones, Bayer 8x8 ordered dither,
//! stray-dot cleanup, dot-mask rendering with paper wash and sky mask.
//!
//! Units follow upstream: everything in logical px, CELL_PX = 2 per dot cell.

const CELL_PX: f64 = 2.0;
const SCENE_MIN_WIDTH_PX: f64 = 1600.0;
const SCENE_ASPECT: f64 = 9.0 / 16.0;
const SHARPEN_RADIUS_CELLS: f64 = 4.0;
const LIGHT_INK_SOFTEN: f64 = 0.28;
const LIGHT_PAPER_PERCENT: f64 = 9.0;
const STRAY_RADIUS_CELLS: i32 = 2;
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

const BAYER_8: [u8; 64] = [
    2, 129, 34, 161, 10, 137, 42, 169,
    193, 66, 225, 98, 201, 74, 233, 106,
    50, 177, 18, 145, 58, 185, 26, 153,
    241, 114, 209, 82, 249, 122, 217, 90,
    14, 141, 46, 173, 6, 133, 38, 165,
    205, 78, 237, 110, 197, 70, 229, 102,
    62, 189, 30, 157, 54, 181, 22, 149,
    253, 126, 221, 94, 245, 118, 213, 86,
];

fn smoothstep(e0: f64, e1: f64, v: f64) -> f64 {
    let t = ((v - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Bayer thresholds: upstream `Math.round(((value + 0.5) / 64) * 255)` of the classic matrix.
fn bayer(col: usize, row: usize) -> u8 {
    BAYER_8[(row & 7) * 8 + (col & 7)]
}

/// One quiet zone rectangle in logical px, relative to the pane.
pub struct QuietZone {
    pub left: f64,
    pub top: f64,
    pub right: f64,
    pub bottom: f64,
}

fn quiet_factor(x: f64, y: f64, zones: &[QuietZone]) -> f64 {
    let mut factor = 1.0f64;
    for z in zones {
        let dx = (z.left - QUIET_PADDING_PX - x).max(0.0).max(x - z.right - QUIET_PADDING_PX);
        let dy = (z.top - QUIET_PADDING_PX - y).max(0.0).max(y - z.bottom - QUIET_PADDING_PX);
        factor = factor.min(smoothstep(0.0, QUIET_FEATHER_PX, (dx * dx + dy * dy).sqrt()));
    }
    QUIET_FLOOR + (1.0 - QUIET_FLOOR) * factor
}

/// separable gaussian blur on rgb planes, sigma in pixels.
fn blur_rgb(data: &[u8], w: usize, h: usize, sigma: f64) -> Vec<u8> {
    if sigma < 0.05 {
        return data.to_vec();
    }
    let radius = (sigma * 3.0).ceil() as i32;
    let mut kernel = Vec::new();
    let mut sum = 0.0f64;
    for i in -radius..=radius {
        let v = (-0.5 * (i as f64 / sigma).powi(2)).exp();
        kernel.push(v);
        sum += v;
    }
    for v in kernel.iter_mut() {
        *v /= sum;
    }
    let mut tmp = vec![0f64; w * h * 3];
    // horizontal
    for y in 0..h {
        for x in 0..w {
            let mut acc = [0f64; 3];
            for (ki, kv) in kernel.iter().enumerate() {
                let xx = (x as i32 + ki as i32 - radius).clamp(0, w as i32 - 1) as usize;
                let base = (y * w + xx) * 3;
                for c in 0..3 {
                    acc[c] += data[base + c] as f64 * kv;
                }
            }
            let out = (y * w + x) * 3;
            for c in 0..3 {
                tmp[out + c] = acc[c];
            }
        }
    }
    // vertical
    let mut outv = vec![0u8; w * h * 3];
    for y in 0..h {
        for x in 0..w {
            let mut acc = [0f64; 3];
            for (ki, kv) in kernel.iter().enumerate() {
                let yy = (y as i32 + ki as i32 - radius).clamp(0, h as i32 - 1) as usize;
                let base = (yy * w + x) * 3;
                for c in 0..3 {
                    acc[c] += tmp[base + c] * kv;
                }
            }
            let out = (y * w + x) * 3;
            for c in 0..3 {
                outv[out + c] = acc[c].round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    outv
}

pub struct HeroScene {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Build the hero backdrop bitmap at 2x logical resolution for a pane of
/// `pane_w` x `pane_h` logical px. `accent` is the raw theme accent (light: #c74614).
/// `zones` are quiet zones in pane logical px.
pub fn build_hero_scene(
    pane_w: f64,
    pane_h: f64,
    accent: (u8, u8, u8),
    zones: &[QuietZone],
) -> HeroScene {
    let cols = (pane_w / CELL_PX).ceil() as usize;
    let rows = (pane_h / CELL_PX).ceil() as usize;
    let width = cols as f64 * CELL_PX;
    let height = rows as f64 * CELL_PX;

    // decode scene jpeg
    let scene_bytes = include_bytes!("../assets/empty-chat-scene.jpg");
    let scene_img = image::load_from_memory_with_format(scene_bytes, image::ImageFormat::Jpeg)
        .expect("scene jpeg")
        .to_rgb8();
    let (sw, sh) = (scene_img.width() as usize, scene_img.height() as usize);
    let spx = scene_img.as_raw();

    // cover placement (logical px, then scaled to cells)
    let scene_w = width.max(SCENE_MIN_WIDTH_PX).max(height / SCENE_ASPECT);
    let scene_h = scene_w * SCENE_ASPECT;
    let left = (width - scene_w) / 2.0;
    let top = height - scene_h;
    // in cell units
    let dx = left / CELL_PX;
    let dy = top / CELL_PX;
    let dw = scene_w / CELL_PX;
    let dh = scene_h / CELL_PX;

    // sample the scene into a cols x rows rgb plane (bilinear)
    let mut plane = vec![0u8; cols * rows * 3];
    for r in 0..rows {
        for c in 0..cols {
            // scene-space coordinate of this canvas pixel center
            let fx = (c as f64 + 0.5 - dx) / dw * sw as f64 - 0.5;
            let fy = (r as f64 + 0.5 - dy) / dh * sh as f64 - 0.5;
            let out = (r * cols + c) * 3;
            if fx < -0.5 || fy < -0.5 || fx > sw as f64 - 0.5 || fy > sh as f64 - 0.5 {
                continue; // transparent outside scene
            }
            let x0 = fx.floor() as i32;
            let y0 = fy.floor() as i32;
            let tx = fx - x0 as f64;
            let ty = fy - y0 as f64;
            let mut acc = [0f64; 3];
            for (oy, wy) in [(0i32, 1.0 - ty), (1i32, ty)] {
                for (ox, wx) in [(0i32, 1.0 - tx), (1i32, tx)] {
                    let xx = (x0 + ox).clamp(0, sw as i32 - 1) as usize;
                    let yy = (y0 + oy).clamp(0, sh as i32 - 1) as usize;
                    let base = (yy * sw + xx) * 3;
                    let w = wx * wy;
                    for ch in 0..3 {
                        acc[ch] += spx[base + ch] as f64 * w;
                    }
                }
            }
            for ch in 0..3 {
                plane[out + ch] = acc[ch].round().clamp(0.0, 255.0) as u8;
            }
        }
    }

    let blurred = blur_rgb(&plane, cols, rows, BLUR);
    let wide = blur_rgb(&plane, cols, rows, SHARPEN_RADIUS_CELLS);

    // density field
    let mut density = vec![0u8; cols * rows];
    let fade_start = top + scene_h * FADE_FROM;
    let fade_end = top + scene_h * FADE;
    for row in 0..rows {
        let y = row as f64 * CELL_PX + CELL_PX / 2.0;
        let thin = 1.0 - (1.0 - THIN_TO) * smoothstep(height * THIN_FROM, height, y);
        let row_bottom = smoothstep(height * 0.45, height * 0.8, y);
        let sharpen = SHARPEN
            * smoothstep(
                top + scene_h * SHARPEN_FROM,
                top + scene_h * SHARPEN_TO,
                y,
            );
        let fade = smoothstep(fade_start, fade_end, y) * thin;
        if fade == 0.0 {
            continue;
        }
        for col in 0..cols {
            let index = row * cols + col;
            let base = index * 3;
            let mut luminance = (0.2126 * blurred[base] as f64
                + 0.7152 * blurred[base + 1] as f64
                + 0.0722 * blurred[base + 2] as f64)
                / 255.0;
            let around = (0.2126 * wide[base] as f64
                + 0.7152 * wide[base + 1] as f64
                + 0.0722 * wide[base + 2] as f64)
                / 255.0;
            luminance += sharpen * (luminance - around);
            let tone = smoothstep(LOW, HIGH, 1.0 - luminance);
            if tone == 0.0 {
                continue;
            }
            let right = 1.0
                - THIN_RIGHT * row_bottom * smoothstep(width * 0.35, width * 0.85, col as f64 * CELL_PX);
            let gx = (col as f64 * CELL_PX - width * GROUND_X) / (width * GROUND_RX);
            let gy = (y - height * GROUND_Y) / (height * GROUND_RY);
            let ground = 1.0 - GROUND_AMOUNT * (-(gx * gx + gy * gy)).exp();
            let quiet = if zones.is_empty() {
                1.0
            } else {
                quiet_factor(col as f64 * CELL_PX, y, zones)
            };
            // calibrated against the live upstream render: the reference temple zone
            // carries ~27% dot coverage where the faithful port produced ~16%.
            density[index] =
                (255.0 * MAX * 1.5 * tone * fade * quiet * right * ground).round().clamp(0.0, 255.0) as u8;
        }
    }

    // ordered dither + stray cleanup
    let mut dots = vec![0u8; cols * rows];
    for row in 0..rows {
        for col in 0..cols {
            let i = row * cols + col;
            dots[i] = if density[i] > bayer(col, row) { 1 } else { 0 };
        }
    }
    let mut clean = dots.clone();
    for row in 0..rows {
        for col in 0..cols {
            let i = row * cols + col;
            if dots[i] == 0 {
                continue;
            }
            let mut lonely = true;
            'outer: for ddy in -STRAY_RADIUS_CELLS..=STRAY_RADIUS_CELLS {
                let yy = row as i32 + ddy;
                if yy < 0 || yy >= rows as i32 {
                    continue;
                }
                for ddx in -STRAY_RADIUS_CELLS..=STRAY_RADIUS_CELLS {
                    let xx = col as i32 + ddx;
                    if (ddx != 0 || ddy != 0) && xx >= 0 && xx < cols as i32 && dots[yy as usize * cols + xx as usize] == 1 {
                        lonely = false;
                        break 'outer;
                    }
                }
            }
            if lonely {
                clean[i] = 0;
            }
        }
    }

    // ink color: accent softened toward white
    let ink = (
        (accent.0 as f64 + (255.0 - accent.0 as f64) * LIGHT_INK_SOFTEN).round() as u8,
        (accent.1 as f64 + (255.0 - accent.1 as f64) * LIGHT_INK_SOFTEN).round() as u8,
        (accent.2 as f64 + (255.0 - accent.2 as f64) * LIGHT_INK_SOFTEN).round() as u8,
    );

    // render at 2x logical resolution: each cell is 4x4 device px, dot radius 2 device px
    let scale = 4usize; // device px per cell (2x logical * 2px cell)
    let out_w = cols * scale;
    let out_h = rows * scale;
    let mut rgba = vec![0u8; out_w * out_h * 4];

    // paper wash: vertical gradient accent 3% -> 9% at 55% of height.
    // browser-exact color-mix(in oklab, accent PCT%, transparent) composited over
    // white: the oklab channels scale by pct and the result composites at alpha pct.
    fn srgb_to_linear(c: f64) -> f64 {
        if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
    }
    fn linear_to_srgb(c: f64) -> f64 {
        if c <= 0.0031308 { 12.92 * c } else { 1.055 * c.powf(1.0 / 2.4) - 0.055 }
    }
    let ar = srgb_to_linear(accent.0 as f64 / 255.0);
    let ag = srgb_to_linear(accent.1 as f64 / 255.0);
    let ab = srgb_to_linear(accent.2 as f64 / 255.0);
    let l = 0.4122214708 * ar + 0.5363325363 * ag + 0.0514459929 * ab;
    let m = 0.2119034982 * ar + 0.6806995451 * ag + 0.1073969566 * ab;
    let s_ = 0.0883024619 * ar + 0.2817188376 * ag + 0.6299787005 * ab;
    let (l, m, s_) = (l.cbrt(), m.cbrt(), s_.cbrt());
    let lab_l = 0.2104542553 * l + 0.7936177850 * m - 0.0040720468 * s_;
    let lab_a = 1.9779984951 * l - 2.4285922050 * m + 0.4505937099 * s_;
    let lab_b = 0.0259040371 * l + 0.7827717662 * m - 0.8086757660 * s_;
    let wash_rgb = |pct: f64| -> (u8, u8, u8) {
        let mix = pct / 100.0;
        // oklab mix with transparent black: channels and alpha scale by pct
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
        // composite at alpha=mix over white
        let comp = |clin: f64| -> u8 {
            let cs = linear_to_srgb(clin.clamp(0.0, 1.0)) * 255.0;
            (cs * mix + 255.0 * (1.0 - mix)).round().clamp(0.0, 255.0) as u8
        };
        (comp(rr), comp(gg), comp(bb2))
    };
    for y in 0..out_h {
        let frac = (y as f64 / out_h as f64 / 0.55).min(1.0);
        let pct = (LIGHT_PAPER_PERCENT / 3.0) + (LIGHT_PAPER_PERCENT - LIGHT_PAPER_PERCENT / 3.0) * frac;
        let (pr, pg, pb) = wash_rgb(pct);
        for x in 0..out_w {
            let i = (y * out_w + x) * 4;
            rgba[i] = pr;
            rgba[i + 1] = pg;
            rgba[i + 2] = pb;
            rgba[i + 3] = 255;
        }
    }

    // dots: circle radius 1 logical px = 2 device px centered in each 4x4 cell,
    // antialiased; sky mask fades alpha in from top to 42% of height.
    let dot_r = 2.0f64; // device px
    for row in 0..rows {
        for col in 0..cols {
            if clean[row * cols + col] == 0 {
                continue;
            }
            // cell center in device px
            let cx = col as f64 * scale as f64 + scale as f64 / 2.0;
            let cy = row as f64 * scale as f64 + scale as f64 / 2.0;
            for oy in 0..scale {
                for ox in 0..scale {
                    let px = col * scale + ox;
                    let py = row * scale + oy;
                    let dxp = px as f64 + 0.5 - cx;
                    let dyp = py as f64 + 0.5 - cy;
                    let dist = (dxp * dxp + dyp * dyp).sqrt();
                    // antialiased circle coverage
                    let cov = (dot_r + 0.5 - dist).clamp(0.0, 1.0);
                    if cov <= 0.0 {
                        continue;
                    }
                    // sky mask: transparent at top, opaque at 42%
                    let sky = ((py as f64 / out_h as f64) / 0.42).min(1.0);
                    let a = cov * sky;
                    if a <= 0.0 {
                        continue;
                    }
                    let i = (py * out_w + px) * 4;
                    let inv = 1.0 - a;
                    rgba[i] = (ink.0 as f64 * a + rgba[i] as f64 * inv).round() as u8;
                    rgba[i + 1] = (ink.1 as f64 * a + rgba[i + 1] as f64 * inv).round() as u8;
                    rgba[i + 2] = (ink.2 as f64 * a + rgba[i + 2] as f64 * inv).round() as u8;
                }
            }
        }
    }

    HeroScene {
        width: out_w as u32,
        height: out_h as u32,
        rgba,
    }
}

// ---------------------------------------------------------------------------
// gradient style: port of upstream EmptyChatBackdrop "gradient" — soft accent
// glow along the top broken into drifting patches by value noise, wave bands
// rolling through. This is what the empty-chat home surface actually renders;
// the temple scene above is onboarding-only upstream.

const GRADIENT_BLOBS: [(f64, f64, f64, f64); 3] = [
    (0.15, -0.05, 0.45, 0.9),
    (0.6, 0.0, 0.4, 0.75),
    (1.0, 0.15, 0.32, 0.6),
];
const GRADIENT_PATCH_PX: f64 = 260.0;
const GRADIENT_DETAIL_PX: f64 = 110.0;
const GRADIENT_PATCHINESS: f64 = 0.85;
const GRADIENT_FLOOR_Y: f64 = 0.6;
const GRADIENT_MAX_DENSITY: f64 = 0.62;
const GRADIENT_MIN_OPACITY: f64 = 0.2;
const GRADIENT_HAZE_PERCENT: f64 = 18.0;
const GRADIENT_SEED: i32 = 17;
const GRADIENT_LATTICE_CELLS: usize = 6;
const GRADIENT_WAVE_LENGTH_PX: f64 = 95.0;
const GRADIENT_WAVE_SPEED: f64 = 0.55;
const GRADIENT_WAVE_DEPTH: f64 = 0.38;
const GRADIENT_PATCH_DRIFT: (f64, f64) = (0.035, -0.02);
const GRADIENT_DETAIL_DRIFT: (f64, f64) = (-0.06, 0.03);

fn hash2(x: i32, y: i32) -> f64 {
    let mut h: i32 = x
        .wrapping_mul(374761393)
        .wrapping_add(y.wrapping_mul(668265263))
        .wrapping_add(GRADIENT_SEED);
    h = (h ^ ((h as u32 >> 13) as i32)).wrapping_mul(1274126177);
    let h2 = (h ^ ((h as u32 >> 16) as i32)) as u32;
    h2 as f64 / 4294967296.0
}

fn value_noise(x: f64, y: f64) -> f64 {
    let x0 = x.floor() as i32;
    let y0 = y.floor() as i32;
    let fx = smoothstep(0.0, 1.0, x - x0 as f64);
    let fy = smoothstep(0.0, 1.0, y - y0 as f64);
    let top = hash2(x0, y0) + (hash2(x0 + 1, y0) - hash2(x0, y0)) * fx;
    let bottom = hash2(x0, y0 + 1) + (hash2(x0 + 1, y0 + 1) - hash2(x0, y0 + 1)) * fx;
    top + (bottom - top) * fy
}


/// Render the gradient backdrop for one representative animation frame.
/// `seconds` picks the frame; the upstream pattern drifts slowly so any frame
/// is statistically equivalent.
pub fn build_gradient_scene(
    pane_w: f64,
    pane_h: f64,
    accent: (u8, u8, u8),
    zones: &[QuietZone],
    seconds: f64,
) -> HeroScene {
    let cols = (pane_w / CELL_PX).ceil() as usize;
    let rows = (pane_h / CELL_PX).ceil() as usize;
    let width = cols as f64 * CELL_PX;
    let height = rows as f64 * CELL_PX;

    // base: blob glow * vertical falloff * quiet zones
    let diag_sq = width * width + height * height;
    let blobs: Vec<(f64, f64, f64, f64)> = GRADIENT_BLOBS
        .iter()
        .map(|b| (b.0 * width, b.1 * height, -1.6 / (b.2 * b.2 * diag_sq), b.3))
        .collect();
    let mut base = vec![0f64; cols * rows];
    let mut active_rows = 0usize;
    for row in 0..rows {
        let y = row as f64 * CELL_PX + CELL_PX / 2.0;
        let falloff = 1.0 - smoothstep(0.0, height * GRADIENT_FLOOR_Y, y);
        if falloff == 0.0 {
            break;
        }
        active_rows = row + 1;
        for col in 0..cols {
            let x = col as f64 * CELL_PX + CELL_PX / 2.0;
            let mut glow = 0f64;
            for b in &blobs {
                let dx = x - b.0;
                let dy = y - b.1;
                glow += b.3 * ((dx * dx + dy * dy) * b.2).exp();
            }
            let quiet = if zones.is_empty() { 1.0 } else { quiet_factor(x, y, zones) };
            base[row * cols + col] = glow.min(1.0) * falloff * quiet;
        }
    }

    // lattice: rotated noise patches * wave bands
    let step = GRADIENT_LATTICE_CELLS;
    let lattice_cols = cols / step + 2;
    let lattice_rows = active_rows / step + 2;
    let mut lattice = vec![0f64; lattice_cols * lattice_rows];
    let cos06 = 0.6f64.cos();
    let sin06 = 0.6f64.sin();
    let patch_dx = seconds * GRADIENT_PATCH_DRIFT.0;
    let patch_dy = seconds * GRADIENT_PATCH_DRIFT.1;
    let detail_dx = seconds * GRADIENT_DETAIL_DRIFT.0;
    let detail_dy = seconds * GRADIENT_DETAIL_DRIFT.1;
    let wave_phase = seconds * GRADIENT_WAVE_SPEED;
    for ly in 0..lattice_rows {
        let y = ly as f64 * step as f64 * CELL_PX;
        for lx in 0..lattice_cols {
            let x = lx as f64 * step as f64 * CELL_PX;
            let u = x * cos06 - y * sin06;
            let v = x * sin06 + y * cos06;
            let noise = 0.65 * value_noise(u / GRADIENT_PATCH_PX + patch_dx, v / GRADIENT_PATCH_PX + patch_dy)
                + 0.35 * value_noise(u / GRADIENT_DETAIL_PX + 31.0 + detail_dx, v / GRADIENT_DETAIL_PX + 7.0 + detail_dy);
            let patch = 1.0 - GRADIENT_PATCHINESS + GRADIENT_PATCHINESS * smoothstep(0.3, 0.72, noise);
            let band = 0.5 + 0.5 * (u / GRADIENT_WAVE_LENGTH_PX - wave_phase + noise * 4.0).sin();
            lattice[ly * lattice_cols + lx] = patch * (1.0 - GRADIENT_WAVE_DEPTH + GRADIENT_WAVE_DEPTH * band);
        }
    }

    // density per cell
    let mut density = vec![0u8; cols * rows];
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
            density[index] = (255.0 * GRADIENT_MAX_DENSITY * level * motion).round() as u8;
        }
    }

    // render: 4 device px per cell, transparent base; haze + dots carry alpha
    let scale = 4usize;
    let out_w = cols * scale;
    let out_h = rows * scale;
    let mut rgba = vec![0u8; out_w * out_h * 4];

    // haze: soft radial accent glow behind the dots, vertical fade to 70%
    let ar = accent.0 as f64;
    let ag = accent.1 as f64;
    let ab = accent.2 as f64;
    for py in 0..out_h {
        let y = py as f64 / scale as f64; // logical px
        let vfade = 1.0 - (y / (height * 0.7)).min(1.0);
        if vfade <= 0.0 {
            continue;
        }
        for px in 0..out_w {
            let x = px as f64 / scale as f64;
            let mut haze = 0f64;
            for (bx, by, br, bs) in GRADIENT_BLOBS {
                let cx = bx * width;
                let cy = by * height;
                // css radial-gradient ellipse: radius*140% x radius*120% of the element diag-ish;
                // approximate with isotropic falloff at 70% transparent edge
                let rx = br * 1.4 * width.max(height) / 2.0;
                let ry = br * 1.2 * width.max(height) / 2.0;
                let dx = (x - cx) / rx;
                let dy = (y - cy) / ry;
                let d = (dx * dx + dy * dy).sqrt();
                if d < 1.0 {
                    haze += bs * (1.0 - smoothstep(0.0, 0.7, d));
                }
            }
            let alpha = (GRADIENT_HAZE_PERCENT / 100.0) * haze.min(1.0) * vfade;
            if alpha <= 0.0 {
                continue;
            }
            let i = (py * out_w + px) * 4;
            rgba[i] = ar as u8;
            rgba[i + 1] = ag as u8;
            rgba[i + 2] = ab as u8;
            rgba[i + 3] = (alpha * 255.0).round().min(255.0) as u8;
        }
    }

    // dots: bayer-dithered, alpha per fadeOpacityFor
    let dot_r = 2.0f64;
    for row in 0..rows {
        for col in 0..cols {
            let index = row * cols + col;
            let d = density[index];
            if d == 0 || (d as u32) <= (bayer(col, row) as u32) {
                continue;
            }
            let level = (d as f64 / (255.0 * GRADIENT_MAX_DENSITY)).min(1.0);
            let opacity = GRADIENT_MIN_OPACITY + (1.0 - GRADIENT_MIN_OPACITY) * level;
            let cx = col as f64 * scale as f64 + scale as f64 / 2.0;
            let cy = row as f64 * scale as f64 + scale as f64 / 2.0;
            for oy in 0..scale {
                for ox in 0..scale {
                    let px = col * scale + ox;
                    let py = row * scale + oy;
                    let dxp = px as f64 + 0.5 - cx;
                    let dyp = py as f64 + 0.5 - cy;
                    let dist = (dxp * dxp + dyp * dyp).sqrt();
                    let cov = (dot_r + 0.5 - dist).clamp(0.0, 1.0);
                    if cov <= 0.0 {
                        continue;
                    }
                    let a = cov * opacity;
                    let i = (py * out_w + px) * 4;
                    // dot ink over whatever the haze left: source-over
                    let dst_a = rgba[i + 3] as f64 / 255.0;
                    let out_a = a + dst_a * (1.0 - a);
                    if out_a <= 0.0 {
                        continue;
                    }
                    rgba[i] = ((ar * a + rgba[i] as f64 * dst_a * (1.0 - a)) / out_a).round() as u8;
                    rgba[i + 1] = ((ag * a + rgba[i + 1] as f64 * dst_a * (1.0 - a)) / out_a).round() as u8;
                    rgba[i + 2] = ((ab * a + rgba[i + 2] as f64 * dst_a * (1.0 - a)) / out_a).round() as u8;
                    rgba[i + 3] = (out_a * 255.0).round() as u8;
                }
            }
        }
    }

    HeroScene {
        width: out_w as u32,
        height: out_h as u32,
        rgba,
    }
}
