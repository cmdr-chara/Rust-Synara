//! Upstream Electron motion tokens ported 1:1 to Rune.
//!
//! Mirrors `apps/web/src/lib/disclosureMotion.ts` and `apps/web/src/index.css`:
//! - Disclosure open/close & chevron rotation: 220ms ease-out
//! - Seam / sidebar slide: 300ms cubic-bezier(0.32, 0.72, 0, 1)
//! - Chat pane swap: 140ms ease-out opacity-only
//! - Sidebar surface swap: 160ms ease-out opacity + 4px translateY
//! - Popover enter/exit: 160ms ease-out / 110ms ease-in scale(0.98) + opacity + 4px
//! - Floating card / dialog / toast pop: 280ms ease-out / 160ms ease-in scale(0.97) + 6px
//! - Composer model trigger label enter: 240ms cubic-bezier(0.22, 1, 0.36, 1) blur(4) + opacity
//! - Stepped status spinner: 1.3s at 20 fps (26 steps)
//! - Terminal running dot pulse: 640ms opacity 0.24..1.0

use rune::{Anim, Curve, Easing, El, LoopSpec, Transition};

/// 220ms ease-out — upstream `DISCLOSURE_TRANSITION_MS`.
pub const DISCLOSURE_MS: f32 = 0.22;

/// Upstream `cubic-bezier(0.32, 0.72, 0, 1)` used by sidebar seam & panel slides.
pub const SEAM_SLIDE_EASE: Easing = Easing::cubic(0.32, 0.72, 0.0, 1.0);

/// Upstream `cubic-bezier(0.22, 1, 0.36, 1)` used by `composer-trigger-label-enter`.
pub const COMPOSER_LABEL_EASE: Easing = Easing::cubic(0.22, 1.0, 0.36, 1.0);

pub fn disclosure_curve() -> Curve {
    Curve::tween(DISCLOSURE_MS, Easing::EASE_OUT)
}

pub fn seam_slide_curve() -> Curve {
    Curve::tween(0.30, SEAM_SLIDE_EASE)
}

pub fn hover_in() -> Curve {
    Curve::tween(0.10, Easing::EASE_OUT)
}

pub fn hover_out() -> Curve {
    Curve::tween(0.14, Easing::EASE_OUT)
}

pub fn press_in() -> Curve {
    Curve::tween(0.06, Easing::EASE_OUT)
}

pub fn press_out() -> Curve {
    Curve::tween(0.14, Easing::EASE_OUT)
}

/// Apply upstream `chat-pane-enter` (140ms ease-out opacity-only) to a swapped surface.
pub fn chat_pane_enter(el: El) -> El {
    el.transition(Transition::opacity()).transition_motion(
        Curve::tween(0.14, Easing::EASE_OUT),
        Anim::INSTANT,
    )
}

/// Apply upstream `sidebar-surface-enter` (160ms ease-out opacity + 4px translateY).
pub fn sidebar_surface_enter(el: El) -> El {
    el.transition(Transition::offset(0.0, 4.0).combined(Transition::opacity()))
        .transition_motion(Curve::tween(0.16, Easing::EASE_OUT), Anim::INSTANT)
}

/// Apply upstream `POPOVER_ENTER_MOTION_CLASS` (scale 0.98 + opacity + 4px, 160ms/110ms)
/// plus frosted-glass GPU backdrop blur over underlying content.
pub fn popover_motion(el: El) -> El {
    el.backdrop_blur(24.0)
        .transition(
            Transition::scale(0.98)
                .combined(Transition::offset(0.0, 4.0))
                .combined(Transition::opacity()),
        )
        .transition_motion(
        Curve::tween(0.16, Easing::EASE_OUT),
        Curve::tween(0.11, Easing::EASE_IN),
    )
    .enter_in_instant()
}

/// Apply upstream `DISCLOSURE_POP_MOTION_CLASS` (280ms open / 160ms close, scale 0.97 + 6px).
pub fn dialog_pop_motion(el: El) -> El {
    el.transition(
        Transition::scale(0.97)
            .combined(Transition::offset(0.0, 6.0))
            .combined(Transition::opacity()),
    )
    .transition_motion(
        Curve::tween(0.28, Easing::EASE_OUT),
        Curve::tween(0.16, Easing::EASE_IN),
    )
    .enter_in_instant()
}

/// Apply upstream toast entrance/exit (slide up 8px + scale 0.97 + opacity).
pub fn toast_motion(el: El) -> El {
    el.transition(
        Transition::scale(0.97)
            .combined(Transition::offset(0.0, 8.0))
            .combined(Transition::opacity()),
    )
    .transition_motion(
        Curve::tween(0.24, COMPOSER_LABEL_EASE),
        Curve::tween(0.15, Easing::EASE_IN),
    )
    .enter_in_instant()
}

/// Apply upstream `composer-trigger-label-enter` (240ms cubic-bezier(0.22, 1, 0.36, 1), blur 4 + opacity).
pub fn composer_label_enter(el: El) -> El {
    el.transition(Transition::blur(4.0).combined(Transition::opacity()))
        .transition_motion(Curve::tween(0.24, COMPOSER_LABEL_EASE), Anim::INSTANT)
}

/// Apply upstream `DISCLOSURE_CHEVRON_MOTION_CLASS` (220ms ease-out 90° rotation).
pub fn disclosure_chevron(el: El, open: bool) -> El {
    let rad = if open { std::f32::consts::FRAC_PI_2 } else { 0.0 };
    el.rotate(rad).rotate_motion(disclosure_curve())
}

/// Apply upstream `DISCLOSURE_WIDTH_MOTION_CLASS` (220ms ease-out width slide with landing-width hold).
pub fn panel_width_slide(el: El) -> El {
    el.frame_motion(disclosure_curve()).hold_landing_width()
}

/// Apply upstream `SEAM_SLIDE_EASE` (280ms cubic-bezier(0.32, 0.72, 0, 1)) for dock/env panes.
pub fn dock_width_slide(el: El) -> El {
    el.frame_motion(seam_slide_curve()).hold_landing_width()
}

/// Apply upstream `--animate-spin-stepped` (1.3s, 20 fps = 26 steps).
pub fn spin_stepped(el: El) -> El {
    el.looping(LoopSpec::rotation(1.3).fps(20.0))
}

/// Apply upstream `terminal-running-indicator-pulse` (640ms opacity 0.24..1.0).
pub fn terminal_pulse(el: El) -> El {
    el.looping(LoopSpec::opacity(0.64, 0.0, 0.24, 1.0))
}

/// Subtle thinking shimmer matching upstream `"Thinking"` indicator cadence.
pub fn thinking_shimmer(el: El) -> El {
    el.looping(LoopSpec::opacity(1.6, 0.0, 0.45, 1.0))
}

/// Subtle desktop button hover + press feedback matching upstream Tailwind `transition-colors` + active press.
pub fn interactive_button(el: El, hover_bg: rune::Color) -> El {
    el.hover_fill(hover_bg)
        .hover_motion(hover_in(), hover_out())
        .press_scale(0.97)
        .press_motion(press_in(), press_out())
}

/// Subtle interactive row hover matching upstream sidebar / menu / list items.
pub fn interactive_row(el: El, hover_bg: rune::Color) -> El {
    el.hover_fill(hover_bg).hover_motion(hover_in(), hover_out())
}

/// Animated attachment/tag chip enter/exit.
pub fn chip_motion(el: El) -> El {
    el.transition(Transition::scale(0.94).combined(Transition::opacity()))
        .transition_motion(
            Curve::tween(0.16, Easing::EASE_OUT),
            Curve::tween(0.11, Easing::EASE_IN),
        )
}

/// Sliding active indicator via Rune shared-element matched geometry.
pub fn sliding_indicator(el: El, id: impl Into<String>) -> El {
    el.matched(id)
        .matched_in_place()
        .matched_motion(Curve::tween(0.18, COMPOSER_LABEL_EASE))
}

pub(crate) fn text_button(key: String, label: &str, title: &str, k: &crate::Kit) -> El {
    use crate::{el, text, type_};
    interactive_button(
        el().key(key)
            .role("button")
            .label(label.to_owned())
            .px(6.)
            .py(4.)
            .radius(6.)
            .child(
                text(title.to_owned())
                    .font(type_::body())
                    .color(k.c.text_base),
            ),
        k.c.layer_02,
    )
}
