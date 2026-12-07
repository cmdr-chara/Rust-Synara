//! Synara's exact palette, extracted from upstream apps/web/src/index.css.
//! Dark-first. Colors use rune's hex constructor (sRGB in, linear out).

use rune::Color;

pub fn c(hex: &str) -> Color {
    rune::color::hex(hex).unwrap_or(Color::TRANSPARENT)
}

pub struct Synara {
    pub background: Color,
    pub foreground: Color,
    pub card: Color,
    pub popover: Color,
    pub muted_foreground: Color,
    pub faint: Color,
    pub border: Color,
    pub input_border: Color,
    pub accent_blue: Color,
    pub accent_orange: Color,
    pub button_secondary_hover: Color,
    pub chip_fill: Color,
}

pub fn dark() -> Synara {
    Synara {
        // --background: #0e0e0e
        background: c("#0e0e0e"),
        // neutral-100
        foreground: c("#f5f5f5"),
        // card: background 99% + white 1% ≈ #131313
        card: c("#131313"),
        popover: c("#141414"),
        // neutral-500 90% + white ≈ #a8a8a8
        muted_foreground: c("#a8a8a8"),
        faint: c("#6b6b6b"),
        // white 4%
        border: c("#ffffff0a"),
        // white 5%
        input_border: c("#ffffff0d"),
        // info-foreground dark: #6073cc
        accent_blue: c("#f2612d"),
        accent_orange: c("#f2612d"),
        button_secondary_hover: c("#ffffff0e"),
        chip_fill: c("#ffffff08"),
    }
}

pub fn light() -> Synara {
    Synara {
        // upstream light: near-white background, dark ink text
        background: c("#fafafa"),
        foreground: c("#171717"),
        card: c("#ffffff"),
        popover: c("#ffffff"),
        muted_foreground: c("#525252"),
        faint: c("#a3a3a3"),
        border: c("#00000014"),
        input_border: c("#0000001a"),
        accent_blue: c("#c74614"),
        accent_orange: c("#c74614"),
        button_secondary_hover: c("#0000000a"),
        chip_fill: c("#00000008"),
    }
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
        c(if dark { "#232323" } else { "#f5f5f5" })
    }
}
