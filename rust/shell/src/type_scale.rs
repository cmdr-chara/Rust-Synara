//! Typography scale mirroring the upstream Electron reference.
//!
//! Upstream (`apps/web/src/lib/appTypography.ts` + `useAppTypography.ts`) derives every UI font
//! size multiplicatively from one user preference, `chatFontSizePx` (default
//! `DEFAULT_CHAT_FONT_SIZE_PX = 13`): ui 1.0x, ui-lg 1.08x, ui-sm 0.92x, ui-xs/meta 0.84x,
//! ui-2xs 0.76x, ui-timestamp/chat-meta 0.72x, chat-tiny 0.66x, chat-code 0.95x, each rounded
//! like `clampTypographyPx`. Measured UI line height is 1.5x the size (13px -> 19.5px,
//! 12px -> 18px).

use std::cell::Cell;

pub const DEFAULT_SIZE: u8 = 13;

pub fn normalize_size(size: i32) -> u8 {
    size.clamp(11, 18) as u8
}

// Rune builds the whole view synchronously. Scope the tokens to that render so
// windows and headless runtimes on the same thread can use different scales.
thread_local! {
    static BASE: Cell<u8> = const { Cell::new(DEFAULT_SIZE) };
}

pub fn with_size<T>(size: u8, render: impl FnOnce() -> T) -> T {
    struct Restore(u8);
    impl Drop for Restore {
        fn drop(&mut self) {
            BASE.set(self.0);
        }
    }
    let _restore = Restore(BASE.replace(size));
    render()
}

/// Upstream `DENSITY_SCALE_BY_MODE`: compact 0.85, comfortable 1.0, spacious 1.15.
pub fn ui_density_scale(mode: usize) -> f32 {
    match mode {
        0 => 0.85,
        2 => 1.15,
        _ => 1.0,
    }
}

pub mod type_ {
    use rune::TextStyle;

    fn style(factor: f32, min: f32, weight: f32) -> TextStyle {
        let size = (f32::from(super::BASE.get()) * factor).round().clamp(min, 20.0);
        TextStyle::new(size, weight).lh(size * 1.5)
    }

    pub fn body() -> TextStyle {
        style(1.0, 11.0, 400.0)
    }

    pub fn label_medium() -> TextStyle {
        style(1.0, 11.0, 500.0)
    }

    pub fn section() -> TextStyle {
        style(0.84, 10.0, 600.0)
    }

    pub fn title() -> TextStyle {
        style(1.0, 11.0, 600.0)
    }

    pub fn mono_caption() -> TextStyle {
        style(0.92, 10.0, 500.0)
    }

    pub fn ui_lg() -> TextStyle {
        style(1.08, 11.0, 500.0)
    }

    pub fn ui_lg_regular() -> TextStyle {
        style(1.08, 11.0, 400.0)
    }

    pub fn ui_lg_semibold() -> TextStyle {
        style(1.08, 11.0, 600.0)
    }

    pub fn ui_sm() -> TextStyle {
        style(0.92, 10.0, 400.0)
    }

    pub fn ui_xs() -> TextStyle {
        style(0.84, 10.0, 400.0)
    }

    pub fn ui_timestamp() -> TextStyle {
        style(0.72, 8.0, 400.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typography_rounds_and_restores_the_render_scale() {
        with_size(normalize_size(30), || {
            assert_eq!(type_::body().size, 18.0);
            assert_eq!(type_::ui_lg().size, 19.0);
            assert_eq!(type_::ui_sm().size, 17.0);
            with_size(normalize_size(-1), || {
                assert_eq!(type_::ui_xs().size, 10.0);
                assert_eq!(type_::ui_timestamp().size, 8.0);
            });
            assert_eq!(type_::body().line_height, 27.0);
        });
        assert_eq!(type_::body().size, 13.0);
    }

    #[test]
    fn density_scale_matches_upstream_modes() {
        assert_eq!(ui_density_scale(0), 0.85);
        assert_eq!(ui_density_scale(1), 1.0);
        assert_eq!(ui_density_scale(2), 1.15);
        assert_eq!(ui_density_scale(99), 1.0);
    }
}
