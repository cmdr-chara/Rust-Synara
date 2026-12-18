//! The worker keeps a scratch bitmap while animating. Dropping the last sender when the chat is
//! hidden or resized stops it, and each replacement has its own Pixels handle.
use super::{
    bayer, dot_coverage_lut, gradient_density, gradient_opacity, paper_row, GradientCell,
    HeroScene, CELL_PX,
};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::time::{Duration, Instant};

type Ink = (u8, u8, u8);

pub(super) enum Field {
    Temple {
        density: Vec<u8>,
        dots: Vec<u8>,
        ink: Ink,
        accent: Ink,
    },
    Gradient {
        base: Vec<f32>,
        active_rows: usize,
        cells: Vec<GradientCell>,
        density: Vec<u8>,
        ink: Ink,
    },
}

enum Input {
    Activity,
    Click(f64, f64),
}

pub(crate) struct Animation {
    input: SyncSender<Input>,
    gradient: bool,
}

impl Animation {
    pub(crate) fn start(
        mut scene: HeroScene,
        scale: usize,
        dark: bool,
        pixels: rune::Pixels,
    ) -> Option<Self> {
        let field = scene.field.take()?;
        let gradient = matches!(field, Field::Gradient { .. });
        let (input, rx) = sync_channel(8);
        std::thread::Builder::new()
            .name("chat-backdrop".into())
            .spawn(move || {
                let mut painter = Painter::new(scene, field, scale, dark);
                painter.run(rx, pixels);
            })
            .ok()?;
        Some(Self { input, gradient })
    }

    pub(crate) fn activity(&self) {
        if self.gradient {
            let _ = self.input.try_send(Input::Activity);
        }
    }

    pub(crate) fn click(&self, point: rune::PointerEvent) {
        let _ = self
            .input
            .try_send(Input::Click(point.x.into(), point.y.into()));
    }
}

const LIFETIME: f64 = 2.4;
struct Ripple {
    x: f64,
    y: f64,
    start: f64,
    phase_a: f64,
    phase_b: f64,
}

impl Ripple {
    fn sample(&self, x: f64, y: f64, now: f64) -> (f64, f64) {
        let age = now - self.start;
        let dx = x - self.x;
        let dy = y - self.y;
        let distance = (dx * dx + dy * dy).sqrt();
        let offset = distance - age * 500.;
        if offset.abs() > 117. || age >= LIFETIME {
            return (0., 0.);
        }
        let angle = dy.atan2(dx);
        let wobble = 22.
            * (0.6 * (angle * 3. + self.phase_a + age * 2.5).sin()
                + 0.4 * (angle * 5. + self.phase_b).sin());
        let band = (offset + wobble) / 26.;
        let fade = (1. - age / LIFETIME).powi(2);
        let ring = (-band * band).exp() * fade;
        let trough = (-(band + 30. / 26.).powi(2)).exp() * fade;
        (ring, 0.7 * ring - 0.6 * trough)
    }
}

fn interval(idle: f64, rippling: bool) -> Duration {
    let fps = if rippling {
        40.
    } else if idle >= 5. {
        6.
    } else {
        15.
    };
    Duration::from_secs_f64(1. / fps)
}

struct Painter {
    scene: HeroScene,
    field: Field,
    scale: usize,
    dark: bool,
    coverage: Vec<f32>,
    ripples: Vec<Ripple>,
    // A cell only needs stamping again when opacity or highlight changes.
    previous: Vec<(u8, u8)>,
}

impl Painter {
    fn new(scene: HeroScene, field: Field, scale: usize, dark: bool) -> Self {
        let radius = if dark { 1.6 } else { 2. };
        let count = (scene.width as usize / scale) * (scene.height as usize / scale);
        let mut previous = vec![(0, 0); count];
        match &field {
            Field::Temple { dots, .. } => {
                for (pixel, dot) in previous.iter_mut().zip(dots) {
                    pixel.0 = *dot * 255;
                }
            }
            Field::Gradient { cells, .. } => {
                for (pixel, cell) in previous.iter_mut().zip(cells) {
                    if cell.has_dot {
                        pixel.0 = (cell.opacity * 255.).round() as u8;
                    }
                }
            }
        }
        Self {
            scene,
            field,
            scale,
            dark,
            coverage: dot_coverage_lut(radius * scale as f64 / 4., scale),
            ripples: Vec::new(),
            previous,
        }
    }

    fn run(&mut self, rx: Receiver<Input>, pixels: rune::Pixels) {
        let start = Instant::now();
        let mut last_input = start;
        let mut next = start + interval(0., false);
        let gradient = matches!(self.field, Field::Gradient { .. });
        loop {
            let event = if !gradient && self.ripples.is_empty() {
                rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
            } else {
                rx.recv_timeout(next.saturating_duration_since(Instant::now()))
            };
            let now = Instant::now();
            let seconds = now.duration_since(start).as_secs_f64();
            match event {
                Err(RecvTimeoutError::Disconnected) => break,
                Ok(Input::Click(x, y)) => {
                    last_input = now;
                    if self.ripples.len() == 4 {
                        self.ripples.remove(0);
                    }
                    let seed = uuid::Uuid::new_v4().as_u128();
                    let phase = |n: u32| n as f64 * std::f64::consts::TAU / u32::MAX as f64;
                    self.ripples.push(Ripple {
                        x,
                        y,
                        start: seconds,
                        phase_a: phase(seed as u32),
                        phase_b: phase((seed >> 32) as u32),
                    });
                }
                Ok(Input::Activity) => {
                    last_input = now;
                    next = next.min(now + interval(0., false));
                    if now < next {
                        continue;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
            self.draw(seconds, &pixels);
            next = now
                + interval(
                    now.duration_since(last_input).as_secs_f64(),
                    !self.ripples.is_empty(),
                );
        }
    }

    fn draw(&mut self, seconds: f64, pixels: &rune::Pixels) {
        // Only keep a second full-size bitmap while the background is moving.
        // The temple can wait indefinitely between clicks, unlike the gradient.
        if self.scene.rgba.is_empty() {
            let Some((_, _, rgba)) = pixels.to_rgba() else {
                return;
            };
            self.scene.rgba = rgba;
        }
        let rect = self.paint(seconds);
        pixels.update_rects(
            self.scene.width,
            self.scene.height,
            &self.scene.rgba,
            &[rect],
        );
        if self.ripples.is_empty() && matches!(self.field, Field::Temple { .. }) {
            self.scene.rgba = Vec::new();
        }
    }

    fn paint(&mut self, seconds: f64) -> [u32; 4] {
        let scale = self.scale;
        let cols = self.scene.width as usize / scale;
        let rows = self.scene.height as usize / scale;
        let restore = !self.ripples.is_empty();
        self.ripples.retain(|r| seconds - r.start < LIFETIME);
        if let Field::Gradient {
            base,
            active_rows,
            density,
            ..
        } = &mut self.field
        {
            gradient_density(density, base, cols, *active_rows, seconds);
        }
        let (density, ink, active_rows) = match &self.field {
            Field::Temple { density, ink, .. } => (density, *ink, 0),
            Field::Gradient {
                density,
                ink,
                active_rows,
                ..
            } => (density, *ink, *active_rows),
        };
        let painted_rows = if restore { rows } else { active_rows };
        let mut top = painted_rows;
        let mut bottom = 0;
        for row in 0..painted_rows {
            for col in 0..cols {
                let index = row * cols + col;
                let value = density[index];
                let mut strength = 0.;
                let mut disturbance = 0.;
                let mut crest = 0.;
                for ripple in &self.ripples {
                    let (ring, delta) = ripple.sample(
                        (col as f64 + 0.5) * CELL_PX,
                        (row as f64 + 0.5) * CELL_PX,
                        seconds,
                    );
                    crest += ring;
                    strength += if self.dark { delta } else { -delta };
                    disturbance += delta.abs();
                }
                let settled = disturbance < 0.04;
                let lit = if self.dark { (crest * 1.4).min(1.) } else { 0. };
                let on = value as f64 + strength * 255. > bayer(col, row) as f64;
                let alpha = match &self.field {
                    Field::Temple { dots, .. } if settled => dots[index] * 255,
                    _ if !on => 0,
                    Field::Gradient { .. } if settled => {
                        (gradient_opacity(value) * 255.).round() as u8
                    }
                    _ => 255,
                };
                let highlight = if alpha == 0 {
                    0
                } else {
                    (lit * 255.).round() as u8
                };
                if self.previous[index] == (alpha, highlight) {
                    continue;
                }
                self.previous[index] = (alpha, highlight);
                top = top.min(row);
                bottom = row + 1;
                let base = [ink.0, ink.1, ink.2];
                let color = base
                    .map(|c| (c as f32 + ((255 - c) as f32 * 0.6).round() * lit as f32).round());
                for oy in 0..scale {
                    let py = row * scale + oy;
                    let mut opacity = alpha as f32 / 255.;
                    let bg = match &self.field {
                        Field::Gradient { cells, .. } => cells[index].bg,
                        Field::Temple { .. } if self.dark => [17; 3],
                        Field::Temple { accent, .. } => {
                            opacity *=
                                ((py as f64 / self.scene.height as f64) / 0.42).min(1.) as f32;
                            let [r, g, b, _] = paper_row(*accent, py, self.scene.height as usize);
                            [r, g, b]
                        }
                    };
                    for ox in 0..scale {
                        let a = self.coverage[oy * scale + ox] * opacity;
                        let start = (py * cols * scale + col * scale + ox) * 4;
                        for channel in 0..3 {
                            self.scene.rgba[start + channel] =
                                (color[channel] * a + bg[channel] as f32 * (1. - a)).round() as u8;
                        }
                    }
                }
            }
        }
        [
            0,
            (top * scale) as u32,
            self.scene.width,
            (bottom.saturating_sub(top) * scale) as u32,
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hero_scene::{build_gradient_scene_themed, build_hero_scene_themed};

    #[test]
    fn gradient_follows_electron_at_active_and_idle_frame_times() {
        let mut scene = build_gradient_scene_themed(241., 141., (242, 97, 45), &[], true, 4);
        let field = scene.field.take().unwrap();
        let mut painter = Painter::new(scene, field, 4, true);
        // FNV-1a of the 121 x 71 density bytes from EmptyChatBackdrop.writeGradientDensity.
        for (time, expected) in [
            (0., 3354371697),
            (0.25, 1531487034),
            (5., 1507470448),
            (27.125, 3885913875),
        ] {
            let dirty = painter.paint(time);
            let Field::Gradient { density, .. } = &painter.field else {
                unreachable!()
            };
            let hash = density.iter().fold(2166136261_u32, |h, b| {
                (h ^ *b as u32).wrapping_mul(16777619)
            });
            assert_eq!(hash, expected, "at {time}s");
            assert_eq!(dirty[3] > 0, time > 0.);
        }
        assert_eq!(interval(4.99, false), Duration::from_secs_f64(1. / 15.));
        assert_eq!(interval(5., false), Duration::from_secs_f64(1. / 6.));
        assert_eq!(interval(5., true), Duration::from_millis(25));
    }

    #[test]
    fn finishing_ripple_restores_temple_in_both_themes() {
        for dark in [true, false] {
            let mut scene = build_hero_scene_themed(400., 300., (199, 70, 20), &[], dark, 4);
            let original = std::mem::take(&mut scene.rgba);
            let pixels = rune::Pixels::from_rgba(scene.width, scene.height, original.clone());
            let field = scene.field.take().unwrap();
            let mut painter = Painter::new(scene, field, 4, dark);
            painter.ripples.push(Ripple {
                x: 200.,
                y: 150.,
                start: 0.,
                phase_a: 0.,
                phase_b: 0.,
            });
            painter.draw(0.2, &pixels);
            assert!(pixels.to_rgba().unwrap().2 != original);
            painter.draw(LIFETIME, &pixels);
            assert!(painter.ripples.is_empty());
            assert!(painter.scene.rgba.capacity() == 0);
            assert!(pixels.to_rgba().unwrap().2 == original);
        }
    }
}
