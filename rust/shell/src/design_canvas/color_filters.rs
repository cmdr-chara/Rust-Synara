use super::*;
use rune::color::{srgb_decode, srgb_encode};

// CSS filter functions operate on straight sRGB. Keep the ordered transforms
// separate so an over-saturated channel is clamped before the next filter.
#[derive(Clone, Copy, PartialEq)]
pub(super) struct Filter {
    pub label: &'static str,
    pub amount: f32,
    rows: [[f32; 4]; 3],
}

const FUNCTIONS: [(&str, &str); 7] = [
    ("Brightness", "brightness"),
    ("Contrast", "contrast"),
    ("Saturate", "saturate"),
    ("Grayscale", "grayscale"),
    ("Invert", "invert"),
    ("Sepia", "sepia"),
    ("Hue rotate", "hue-rotate"),
];

pub(super) fn function(label: &str) -> Option<&'static str> {
    FUNCTIONS
        .iter()
        .find(|(field, _)| *field == label)
        .map(|(_, name)| *name)
}

pub(super) fn initial(label: &str) -> f32 {
    match label {
        "Brightness" | "Contrast" | "Saturate" => 100.0,
        _ => 0.0,
    }
}

pub(super) fn limit(label: &str, value: f32) -> f32 {
    match label {
        "Brightness" | "Contrast" | "Saturate" => value.clamp(0.0, 1000.0),
        "Hue rotate" => value % 360.0,
        _ => value.clamp(0.0, 100.0),
    }
}

impl Filter {
    pub(super) fn parse(name: &str, arg: &str) -> Option<Self> {
        let &(label, _) = FUNCTIONS.iter().find(|(_, key)| *key == name)?;
        let arg = arg.trim();
        let amount = if name == "hue-rotate" {
            if let Some(turns) = arg.strip_suffix("turn") {
                parse_px(turns)? * 360.0
            } else if let Some(rad) = arg.strip_suffix("rad") {
                parse_px(rad)?.to_degrees()
            } else {
                parse_px(arg.trim_end_matches("deg"))?
            }
        } else if let Some(percent) = arg.strip_suffix('%') {
            parse_px(percent)?
        } else {
            parse_px(arg)? * 100.0
        };
        if !amount.is_finite() {
            return None;
        }
        let amount = limit(label, amount);
        let v = amount * 0.01;
        let identity = [[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., 0.]];
        let mut rows = identity;
        match name {
            "brightness" | "contrast" | "invert" => {
                let (factor, bias) = match name {
                    "invert" => (1.0 - 2.0 * v, v),
                    "contrast" => (v, 0.5 * (1.0 - v)),
                    _ => (v, 0.0),
                };
                for (i, row) in rows.iter_mut().enumerate() {
                    row[i] = factor;
                    row[3] = bias;
                }
            }
            "sepia" => {
                let sepia = [
                    [0.393, 0.769, 0.189],
                    [0.349, 0.686, 0.168],
                    [0.272, 0.534, 0.131],
                ];
                for i in 0..3 {
                    for j in 0..3 {
                        rows[i][j] += v * (sepia[i][j] - identity[i][j]);
                    }
                }
            }
            _ => {
                let luma = if name == "grayscale" {
                    [0.2126, 0.7152, 0.0722]
                } else {
                    [0.213, 0.715, 0.072]
                };
                let (sin, cos) = match name {
                    "hue-rotate" => amount.to_radians().sin_cos(),
                    "grayscale" => (0.0, 1.0 - v),
                    _ => (0.0, v),
                };
                let rotate = [
                    [-0.213, -0.715, 0.928],
                    [0.143, 0.140, -0.283],
                    [-0.787, 0.715, 0.072],
                ];
                for i in 0..3 {
                    for j in 0..3 {
                        rows[i][j] =
                            luma[j] + (identity[i][j] - luma[j]) * cos + rotate[i][j] * sin;
                    }
                }
            }
        }
        Some(Self {
            label,
            amount,
            rows,
        })
    }
}

pub(super) fn rgb(mut input: [f32; 3], filters: &[Filter]) -> [f32; 3] {
    for filter in filters {
        let [r, g, b] = input;
        input = filter
            .rows
            .map(|[x, y, z, bias]| (x * r + y * g + z * b + bias).clamp(0., 1.));
    }
    input
}

pub(super) fn color(input: Color, filters: &[Filter]) -> Color {
    if filters.is_empty() {
        return input;
    }
    let [r, g, b] = rgb([input.r, input.g, input.b].map(srgb_encode), filters).map(srgb_decode);
    Color {
        r,
        g,
        b,
        a: input.a,
    }
}

#[test]
fn css_color_functions_preserve_order_and_alpha() {
    let apply = |value: &str| {
        let css = parse_inline_style(&format!("filter:{value}"));
        let c = color(
            Color {
                r: 1.,
                g: 0.,
                b: 0.,
                a: 0.4,
            },
            &css.filters,
        );
        assert_eq!(c.a, 0.4);
        [c.r, c.g, c.b].map(|v| (srgb_encode(v) * 255.).round() as u8)
    };
    assert_eq!(apply("grayscale(100%)"), [54, 54, 54]);
    assert_eq!(apply("saturate(0)"), [54, 54, 54]);
    assert_eq!(apply("contrast(0%)"), [128, 128, 128]);
    assert_eq!(apply("invert(1)"), [0, 255, 255]);
    assert_eq!(apply("sepia(100%)"), [100, 89, 69]);
    assert_eq!(apply("hue-rotate(180deg)"), [0, 109, 109]);
    assert_eq!(apply("brightness(0.6) invert(1)"), [102, 255, 255]);
    assert_eq!(apply("invert(1) brightness(60%)"), [0, 153, 153]);
}
