//! Synara's exact palette, extracted from upstream apps/web/src/index.css.
//! Dark-first. Colors use rune's hex constructor (sRGB in, linear out).

use rune::Color;

pub fn c(hex: &str) -> Color {
    rune::color::hex(hex).unwrap_or(Color::TRANSPARENT)
}

#[derive(Clone, Copy)]
pub struct Synara {
    pub background: Color,
    pub foreground: Color,
    pub card: Color,
    pub muted_foreground: Color,
    pub border: Color,
    pub input_border: Color,
    pub accent_blue: Color,
    pub accent_orange: Color,
    pub button_secondary_hover: Color,
    pub chip_fill: Color,
}

pub fn dark() -> Synara {
    static DARK: std::sync::OnceLock<Synara> = std::sync::OnceLock::new();
    *DARK.get_or_init(|| Synara {
        // Electron measured inner canvas: #111111
        background: c("#111111"),
        // neutral-100
        foreground: c("#f5f5f5"),
        // Electron measured composer & floating card surface: #171717
        card: c("#171717"),
        // Electron muted text: #8a8a8a
        muted_foreground: c("#8a8a8a"),
        // crisp subtle 1px card border (~#282828 on #171717)
        border: c("#ffffff14"),
        // input border
        input_border: c("#ffffff18"),
        // coral accent
        accent_blue: c("#f2612d"),
        accent_orange: c("#f2612d"),
        button_secondary_hover: c("#ffffff10"),
        chip_fill: c("#ffffff0a"),
    })
}

pub fn light() -> Synara {
    static LIGHT: std::sync::OnceLock<Synara> = std::sync::OnceLock::new();
    *LIGHT.get_or_init(|| Synara {
        // upstream light: near-white background, dark ink text
        background: c("#fafafa"),
        foreground: c("#171717"),
        card: c("#ffffff"),
        muted_foreground: c("#525252"),
        border: c("#00000014"),
        input_border: c("#0000001a"),
        accent_blue: c("#c74614"),
        accent_orange: c("#c74614"),
        button_secondary_hover: c("#0000000a"),
        chip_fill: c("#00000008"),
    })
}

pub fn of(dark_theme: bool) -> Synara {
    if dark_theme {
        dark()
    } else {
        light()
    }
}

impl Synara {
    /// upstream composer outer container: a near-white gray inset behind the input pill.
    pub fn composer_outer_fill(&self, dark: bool) -> Color {
        static FILLS: std::sync::OnceLock<(Color, Color)> = std::sync::OnceLock::new();
        let (d, l) = *FILLS.get_or_init(|| (c("#232323"), c("#f5f5f5")));
        if dark { d } else { l }
    }
}
