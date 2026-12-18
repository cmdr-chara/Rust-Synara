use super::*;
use rune::color::srgb_encode;
use rune_image::Pixels;
use std::cell::RefCell;
use std::collections::{HashSet, VecDeque};
use std::hash::{DefaultHasher, Hash, Hasher};
use tiny_skia::{BlendMode, ColorU8, Pixmap, PixmapPaint, Transform};

pub(super) const MODES: &[(&str, &str, BlendMode)] = &[
    ("normal", "Normal", BlendMode::SourceOver),
    ("darken", "Darken", BlendMode::Darken),
    ("multiply", "Multiply", BlendMode::Multiply),
    ("color-burn", "Color burn", BlendMode::ColorBurn),
    ("lighten", "Lighten", BlendMode::Lighten),
    ("screen", "Screen", BlendMode::Screen),
    ("plus-lighter", "Plus lighter", BlendMode::Plus),
    ("color-dodge", "Color dodge", BlendMode::ColorDodge),
    ("overlay", "Overlay", BlendMode::Overlay),
    ("soft-light", "Soft light", BlendMode::SoftLight),
    ("hard-light", "Hard light", BlendMode::HardLight),
    ("difference", "Difference", BlendMode::Difference),
    ("exclusion", "Exclusion", BlendMode::Exclusion),
    ("hue", "Hue", BlendMode::Hue),
    ("saturation", "Saturation", BlendMode::Saturation),
    ("color", "Color", BlendMode::Color),
    ("luminosity", "Luminosity", BlendMode::Luminosity),
];

pub(super) fn mode(value: &str) -> BlendMode {
    MODES
        .iter()
        .find(|(css, _, _)| css.eq_ignore_ascii_case(value))
        .map(|entry| entry.2)
        .unwrap_or_default()
}

// A pass paints consecutive nodes in document order. Their siblings still
// participate in Rune layout, so splitting a flex row never moves a child.
pub(super) type Pass = HashSet<String>;

enum Part {
    Paint(Pass),
    Group(PixmapPaint, Vec<Part>),
}

fn collect(frame: &DesignFrame, id: &str, parts: &mut Vec<Part>, depth: usize) {
    if depth > 24 || frame.layers.hidden.contains(id) {
        return;
    }
    let Some(node) = frame.layers.nodes.iter().find(|n| n.id() == id) else {
        return;
    };
    let mut group = Vec::new();
    let (paint, children) = match node {
        DesignLayer::Element {
            style, children, ..
        } => {
            let css = parse_inline_style(style);
            let paint = PixmapPaint {
                blend_mode: css.blend,
                opacity: css.opacity.unwrap_or(1.0),
                ..Default::default()
            };
            (paint, children.as_slice())
        }
        DesignLayer::Text { .. } => (PixmapPaint::default(), &[][..]),
    };
    let isolate = paint.blend_mode != BlendMode::SourceOver || paint.opacity < 1.0;
    let target = if isolate { &mut group } else { &mut *parts };
    if let Some(Part::Paint(pass)) = target.last_mut() {
        pass.insert(id.to_owned());
    } else {
        target.push(Part::Paint(HashSet::from([id.to_owned()])));
    }
    for child in children {
        collect(frame, child, target, depth + 1);
    }
    if isolate {
        parts.push(Part::Group(paint, group));
    }
}

struct Scene {
    frame: DesignFrame,
    foreground: Color,
    pass: Pass,
}

impl Scene {
    fn view(&self, _: &mut rune::Cx<Self>) -> El {
        let f = &self.frame;
        let mut css = parse_inline_style(&f.style);
        // Only the final composite is clipped at the frame's rounded edge.
        css.radius = None;
        frame_layers(
            f,
            &css,
            f.width as f32,
            f.height as f32,
            1.0,
            self.foreground,
            false,
            Some(&self.pass),
        )
        .key("blend-pass")
    }
}

fn paint_parts(
    runtime: &mut rune::Runtime<Scene>,
    parts: Vec<Part>,
    size: (u32, u32),
    background: Color,
) -> Option<Pixmap> {
    let mut result = Pixmap::new(size.0, size.1)?;
    let [r, g, b] = [background.r, background.g, background.b].map(srgb_encode);
    result.fill(tiny_skia::Color::from_rgba(r, g, b, background.a)?);
    for part in parts {
        let (source, paint) = match part {
            Part::Paint(pass) => {
                runtime.update(|scene, tx| {
                    tx.instant();
                    scene.pass = pass;
                });
                runtime.frame(0.0);
                let pixels = runtime.capture_subtree_pixels("blend-pass").ok()?;
                let (w, h, rgba) = pixels.to_rgba()?;
                let mut pixmap = Pixmap::new(w, h)?;
                for (pixel, c) in pixmap.pixels_mut().iter_mut().zip(rgba.chunks_exact(4)) {
                    *pixel = ColorU8::from_rgba(c[0], c[1], c[2], c[3]).premultiply();
                }
                (pixmap, PixmapPaint::default())
            }
            Part::Group(paint, children) => {
                let group = paint_parts(runtime, children, size, Color::TRANSPARENT)?;
                (group, paint)
            }
        };
        result.draw_pixmap(0, 0, source.as_ref(), &paint, Transform::identity(), None);
    }
    Some(result)
}

fn raster(frame: &DesignFrame, fill: Color, foreground: Color) -> Option<Pixels> {
    let mut parts = Vec::new();
    for id in &frame.layers.roots {
        collect(frame, id, &mut parts, 0);
    }
    let width = frame.width as f32;
    let height = frame.height as f32;
    // Bound the working set of nested isolated groups and many full-frame passes.
    let groups = frame.layers.nodes.iter().filter(|n| matches!(n,
        DesignLayer::Element {style, ..} if style.contains("opacity") || style.contains("mix-blend-mode")
    )).count().max(1);
    let budget = (8_000_000.0 / groups as f32).min(4_000_000.0);
    let scale = (budget / (width * height)).sqrt().min(2.0);
    let size = (
        (width * scale).ceil() as u32,
        (height * scale).ceil() as u32,
    );
    let scene = Scene {
        frame: frame.clone(),
        foreground,
        pass: Pass::new(),
    };
    let mut runtime = rune::Runtime::new(
        scene,
        Scene::view,
        (width, height),
        rune::Env::new(false, scale),
    );
    for font in crate::bundled_fonts() {
        runtime.add_font(*font);
    }
    runtime.set_font_families(".AppleSystemUIFont", "ui-monospace");
    let result = paint_parts(&mut runtime, parts, size, fill)?;
    let mut rgba = Vec::with_capacity(result.data().len());
    for pixel in result.pixels() {
        let c = pixel.demultiply();
        rgba.extend([c.red(), c.green(), c.blue(), c.alpha()]);
    }
    Some(Pixels::from_rgba(size.0, size.1, rgba))
}

// Reuse the rendered frame across pan, zoom, dragging and chat previews.
// The PNG worker owns its own cache. No layer trees or editor state are retained.
thread_local! {
    static CACHE: RefCell<VecDeque<(u64, Pixels)>> = const { RefCell::new(VecDeque::new()) };
}

pub(super) fn composite(frame: &DesignFrame, fill: Color, foreground: Color) -> Option<Pixels> {
    if !frame.layers.nodes.iter().any(|n| {
        matches!(n,
            DesignLayer::Element {style, ..} if style.contains("mix-blend-mode") &&
                parse_inline_style(style).blend != BlendMode::SourceOver
        )
    }) {
        return None;
    }
    let mut key = DefaultHasher::new();
    frame.style.hash(&mut key);
    frame.width.to_bits().hash(&mut key);
    frame.height.to_bits().hash(&mut key);
    for c in [fill, foreground] {
        [c.r, c.g, c.b, c.a].map(f32::to_bits).hash(&mut key);
    }
    frame.layers.nodes.hash(&mut key);
    frame.layers.roots.hash(&mut key);
    for node in &frame.layers.nodes {
        frame.layers.hidden.contains(node.id()).hash(&mut key);
        frame
            .layers
            .images
            .get(node.id())
            .map(|image| image.pixels.signature())
            .hash(&mut key);
    }
    let key = key.finish();
    if let Some(hit) = CACHE.with_borrow(|cache| cache.iter().find(|entry| entry.0 == key).cloned())
    {
        return Some(hit.1);
    }
    let pixels = raster(frame, fill, foreground)?;
    CACHE.with_borrow_mut(|cache| {
        cache.push_front((key, pixels.clone()));
        let mut area = 0;
        cache.retain(|(_, image)| {
            let (w, h) = image.size();
            area += w * h;
            area <= 12_000_000
        });
        cache.truncate(48);
    });
    Some(pixels)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample(frame: &DesignFrame, x: usize) -> [u8; 3] {
        let mut runtime = rune::Runtime::new(
            frame.clone(),
            |f: &DesignFrame, _: &mut rune::Cx<_>| {
                render_frame(f, 100., 100., 1., Color::BLACK, Color::BLACK, false).key("result")
            },
            (100., 100.),
            rune::Env::new(false, 1.0),
        );
        runtime.frame(0.);
        let pixels = runtime.capture_subtree_pixels("result").unwrap();
        let start = 4 * (50 * pixels.size().0 as usize + x);
        pixels.rgba()[start..start + 3].try_into().unwrap()
    }

    #[test]
    fn blend_modes_match_chromium_at_full_and_half_opacity() {
        // Chromium CSS mix-blend-mode, sRGB #A050C8 over #23B873.
        let references = [
            ("normal", [160, 80, 200], [98, 132, 157]),
            ("darken", [35, 80, 115], [35, 132, 115]),
            ("multiply", [22, 58, 90], [28, 121, 103]),
            ("color-burn", [0, 29, 77], [18, 106, 96]),
            ("lighten", [160, 184, 200], [98, 184, 157]),
            ("screen", [173, 206, 225], [104, 195, 170]),
            ("plus-lighter", [195, 255, 255], [115, 224, 215]),
            ("color-dodge", [94, 255, 255], [64, 219, 185]),
            ("overlay", [44, 158, 180], [39, 171, 148]),
            ("soft-light", [50, 165, 147], [42, 174, 131]),
            ("hard-light", [91, 115, 195], [63, 150, 155]),
            ("difference", [125, 104, 85], [80, 144, 100]),
            ("exclusion", [151, 149, 135], [93, 166, 125]),
            ("hue", [185, 86, 235], [110, 135, 175]),
            ("saturation", [54, 174, 118], [44, 179, 117]),
            ("color", [175, 95, 215], [105, 139, 165]),
            ("luminosity", [20, 169, 100], [28, 177, 108]),
        ];
        assert_eq!(references.len(), MODES.len());
        let mut differences = Vec::new();
        for (css, full, half) in references {
            for (opacity, expected) in [(1.0, full), (0.5, half)] {
                let style = format!("width:100px;height:100px;background:#a050c8;mix-blend-mode:{css};opacity:{opacity}");
                let frame = parse_frame(
                    &json!({
                        "width":100,"height":100,"style":"background:#23b873",
                        "layers":{"roots":["a"],"nodes":[
                            {"id":"a","type":"element","tag":"div","attributes":{"style":style}}
                        ]}
                    }),
                    "test".into(),
                );
                let actual = sample(&frame, 50);
                if actual.iter().zip(expected).any(|(a, b)| a.abs_diff(b) > 1) {
                    differences.push((css, opacity, expected, actual));
                }
            }
        }
        assert!(differences.is_empty(), "{differences:?}");
    }

    #[test]
    fn layers_blend_in_order_with_group_opacity_and_filters() {
        let mut frame = parse_frame(
            &json!({
                "width":100,"height":100,"style":"background:#202020",
                "layers":{"roots":["a","b","c"],"nodes":[
                    {"id":"a","type":"element","tag":"div","attributes":{"style":"position:absolute;width:100px;height:100px;background:#ff0000"}},
                    {"id":"b","type":"element","tag":"div","attributes":{"style":"position:absolute;left:20px;width:80px;height:100px;mix-blend-mode:multiply;opacity:0.5"},"children":["child"]},
                    {"id":"child","type":"element","tag":"div","attributes":{"style":"width:80px;height:100px;background:#ffff00;filter:invert(100%)"}},
                    {"id":"c","type":"element","tag":"div","attributes":{"style":"position:absolute;left:80px;width:20px;height:100px;background:#00ff00"}}
                ]}
            }),
            "test".into(),
        );
        assert_eq!(sample(&frame, 10), [255, 0, 0]);
        let red = sample(&frame, 50);
        assert!(
            (127..=128).contains(&red[0]) && red[1..] == [0, 0],
            "{red:?}"
        );
        assert_eq!(sample(&frame, 90), [0, 255, 0]);
        let DesignLayer::Element { style, .. } = &mut frame.layers.nodes[1] else {
            unreachable!()
        };
        *style = style
            .replace("multiply", "plus-lighter")
            .replace("0.5", "1");
        assert_eq!(sample(&frame, 50), [255, 0, 255]);
        frame.layers.hidden.insert("a".into());
        assert_eq!(sample(&frame, 50), [32, 32, 255]);
    }

    #[test]
    fn nested_blends_use_the_isolated_parent_as_backdrop() {
        let frame = parse_frame(
            &json!({
                "width":100,"height":100,"style":"background:#ffffff",
                "layers":{"roots":["outer"],"nodes":[
                    {"id":"outer","type":"element","tag":"div","attributes":{"style":"width:100px;height:100px;opacity:0.5;background:#00ffff"},"children":["inner"]},
                    {"id":"inner","type":"element","tag":"div","attributes":{"style":"width:100px;height:100px;mix-blend-mode:multiply;background:#ffff00"}}
                ]}
            }),
            "test".into(),
        );
        // Cyan multiplied by yellow produces green before the group is faded over white.
        let [r, g, b] = sample(&frame, 50);
        assert_eq!(g, 255);
        assert_eq!(r, b);
        assert!((127..=128).contains(&r));
    }

    #[test]
    fn image_blending_uses_filtered_pixels_and_refreshes_after_decode() {
        let mut frame = parse_frame(
            &json!({
                "width":100,"height":100,"style":"background:#808080",
                "layers":{"roots":["image"],"nodes":[
                    {"id":"image","type":"element","tag":"img","attributes":{"style":"width:100px;height:100px;filter:invert(100%);mix-blend-mode:multiply"}}
                ]}
            }),
            "test".into(),
        );
        let image = images::LayerImage::new("sample");
        image.pixels.set(1, 1, vec![255, 0, 0, 255]);
        frame.layers.images.insert("image".into(), image.clone());
        assert_eq!(sample(&frame, 50), [0, 128, 128]);
        image.pixels.set(1, 1, vec![0, 0, 255, 255]);
        assert_eq!(sample(&frame, 50), [128, 128, 0]);
    }
}
