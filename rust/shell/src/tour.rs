//! App tour overlay, structured 1:1 with the upstream Electron reference
//! (`apps/web/src/featureTour/AppTour.tsx`, `logic.ts`, `AppTourPreview.tsx`):
//! the workspace dims under a black/50 backdrop, the control a step is about gets
//! a sky ring + halo spotlight, and a 340px card with a hero band, step copy, dots,
//! Back and Next/Done floats beside it. Card placement is a direct port of
//! `placeTourCard`; the anchor rects are computed from the shell's own deterministic
//! layout constants (the rail pitch, the sidebar header metrics), matching what the
//! DOM measurement yields upstream.

use rune::{Color, El, col, el, row};

use crate::state::ShellState;
use crate::theme;
use crate::type_scale::type_;
use rune_kit::Kit;

fn text(body: impl Into<String>) -> El {
    rune::text(body.into()).line_height_mode(rune::LineHeightMode::TopAligned)
}

// upstream AppTour.tsx constants
const CARD_WIDTH: f32 = 340.0;
const CARD_HEIGHT_ESTIMATE: f32 = 330.0;
const VIEWPORT_MARGIN: f32 = 12.0;
const SPOTLIGHT_PADDING: f32 = 5.0;
const CARET_SIZE: f32 = 10.0;
const CARET_INSET: f32 = 22.0;
const PLACE_GAP: f32 = 14.0;

fn sky500() -> Color { theme::c("#0ea5e9") }
fn sky400() -> Color { theme::c("#38bdf8") }
fn sky600() -> Color { theme::c("#0284c7") }

struct Rect {
    left: f32,
    top: f32,
    width: f32,
    height: f32,
}

struct Placement {
    left: f32,
    top: f32,
    side: &'static str,
    caret: Option<f32>,
}

fn clamp(v: f32, min: f32, max: f32) -> f32 {
    v.max(min).min(max.max(min))
}

/// Direct port of upstream `placeTourCard` (featureTour/logic.ts): prefers the right
/// of the anchor, then below, left, above; top aligns a little above the anchor.
fn place_tour_card(anchor: Option<&Rect>, card_w: f32, card_h: f32, vp_w: f32, vp_h: f32) -> Placement {
    let margin = VIEWPORT_MARGIN;
    let max_left = vp_w - margin - card_w;
    let max_top = vp_h - margin - card_h;
    let center = Placement {
        left: clamp((vp_w - card_w) / 2.0, margin, max_left),
        top: clamp((vp_h - card_h) / 2.0, margin, max_top),
        side: "center",
        caret: None,
    };
    let Some(anchor) = anchor else { return center };

    let anchor_cx = anchor.left + anchor.width / 2.0;
    let anchor_cy = anchor.top + anchor.height / 2.0;
    let beside_top = clamp(anchor.top - 20.0, margin, max_top);
    let stacked_left = clamp(anchor_cx - card_w / 2.0, margin, max_left);
    let vertical_caret = |top: f32| clamp(anchor_cy - top, CARET_INSET, card_h - CARET_INSET);
    let horizontal_caret = |left: f32| clamp(anchor_cx - left, CARET_INSET, card_w - CARET_INSET);

    let right = anchor.left + anchor.width + PLACE_GAP;
    if right + card_w <= vp_w - margin {
        return Placement { left: right, top: beside_top, side: "right", caret: Some(vertical_caret(beside_top)) };
    }
    let below = anchor.top + anchor.height + PLACE_GAP;
    if below + card_h <= vp_h - margin {
        return Placement { left: stacked_left, top: below, side: "bottom", caret: Some(horizontal_caret(stacked_left)) };
    }
    let left = anchor.left - PLACE_GAP - card_w;
    if left >= margin {
        return Placement { left, top: beside_top, side: "left", caret: Some(vertical_caret(beside_top)) };
    }
    let above = anchor.top - PLACE_GAP - card_h;
    if above >= margin {
        return Placement { left: stacked_left, top: above, side: "top", caret: Some(horizontal_caret(stacked_left)) };
    }
    center
}

/// Anchor rects in window coordinates, derived from the shell's own layout constants:
/// the tab bar is 44px tall, the rail is 50px wide with 36px buttons centered (x 7..43)
/// starting at y 44+9.5 with a 41.5px pitch; the sidebar spans x 50..306 with a 44px
/// header, then the New thread row (py 8 + lh 19).
fn anchor_rect(step: usize) -> Rect {
    let rail_y = |i: f32| 44.0 + 10.0 + i * 42.0;
    match step {
        // newThread: the sidebar row under the 44px header
        0 => Rect { left: 58.0, top: 91.0, width: 244.0, height: 28.0 },
        // activity: rail button 0 (chat/home)
        1 => Rect { left: 7.5, top: rail_y(0.0), width: 36.0, height: 36.0 },
        // Tasks and Code review are in More by default.
        2 => Rect { left: 7.5, top: rail_y(4.0), width: 36.0, height: 36.0 },
        // inbox: rail button 1
        3 => Rect { left: 7.5, top: rail_y(1.0), width: 36.0, height: 36.0 },
        // More
        _ => Rect { left: 7.5, top: rail_y(4.0), width: 36.0, height: 36.0 },
    }
}

fn skeleton_line(width: f32, k: &Kit) -> El {
    el().key(format!("skel-{width}"))
        .w(width)
        .h(6.0)
        .radius(9999.0)
        .fill(k.c.text_base.alpha(0.1))
        .into()
}

/// upstream NewThreadPreview: a mini composer whose agent pill shows the first agent
/// (static frame of the upstream cycle), with skeleton text lines and the send disc.
fn new_thread_preview(k: &Kit, dark: bool) -> El {
    let card_bg = k.c.layer_01;
    col().key("tour-scene-newthread")
        .w(248.0)
        .px(12.0)
        .py(12.0)
        .gap(12.0)
        .radius(12.0)
        .fill(card_bg)
        .border(1.0, k.c.border_base)
        .shadow(12.0, 32.0, theme::c("#000000").alpha(if dark { 0.7 } else { 0.25 }))
        .child(
            col().key("tour-scene-nt-lines")
                .gap(6.0)
                .pt(2.0)
                .child(skeleton_line(178.0, k))
                .child(skeleton_line(111.0, k)),
        )
        .child(
            row().key("tour-scene-nt-row")
                .w_full()
                .items_center()
                .gap(8.0)
                .child(
                    row().key("tour-scene-nt-pill")
                        .w(112.0)
                        .h(24.0)
                        .px(8.0)
                        .gap(6.0)
                        .radius(9999.0)
                        .fill(k.c.layer_02)
                        .items_center()
                        .child(rune::icon(crate::provider_icons::PI_CLAUDE, 14.0).color(k.c.text_base))
                        .child(text("Claude").font(rune::TextStyle::new(9.0, 500.0)).color(k.c.text_base)),
                )
                .child(el().key("tour-scene-nt-spacer").grow(1.0))
                .child(
                    el().key("tour-scene-nt-send")
                        .size(24.0, 24.0)
                        .center()
                        .radius(9999.0)
                        .fill(k.c.text_base)
                        .child(rune::icon(&rune_theme_opencode::icons::ARROW_UP, 14.0).color(k.c.layer_01)),
                ),
        )
        .into()
}

fn scene_row(key: &str, lead: El, label: &str, trailing: Option<El>, tinted: Option<Color>, k: &Kit) -> El {
    let mut r = row().key(key.to_string())
        .w_full()
        .px(8.0)
        .py(6.0)
        .gap(8.0)
        .radius(8.0)
        .items_center()
        .child(lead)
        .child(
            el().key(format!("{key}-label")).grow(1.0).child(
                text(label.to_string()).font(type_::ui_timestamp()).color(k.c.text_base),
            ),
        );
    if let Some(fill) = tinted {
        r = r.fill(fill);
    }
    if let Some(t) = trailing {
        r = r.child(t);
    }
    r.into()
}

/// upstream ActivityPreview: something waiting on you (warning dot with halo),
/// something running (sky loader), something done (success check, muted).
fn activity_preview(k: &Kit, dark: bool) -> El {
    let warning = theme::c(if dark { "#f5a623" } else { "#d97706" });
    let success = theme::c(if dark { "#3fb950" } else { "#16a34a" });
    col().key("tour-scene-activity")
        .w(248.0)
        .px(6.0)
        .py(6.0)
        .gap(2.0)
        .radius(12.0)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base)
        .shadow(12.0, 32.0, theme::c("#000000").alpha(if dark { 0.7 } else { 0.25 }))
        .child(scene_row(
            "tour-act-1",
            el().key("tour-act-1-dot")
                .size(14.0, 14.0)
                .center()
                .child(
                    el().key("tour-act-1-dotin")
                        .size(8.0, 8.0)
                        .radius(9999.0)
                        .fill(warning)
                        .border(1.0, warning.alpha(0.5)),
                )
                .into(),
            "Seed staging data",
            Some(rune::icon(crate::provider_icons::PI_OPENCODE, 12.0).color(k.c.text_muted).into()),
            Some(warning.alpha(0.08)),
            k,
        ))
        .child(scene_row(
            "tour-act-2",
            el().key("tour-act-2-lead")
                .size(14.0, 14.0)
                .center()
                .child(rune::icon(&crate::central_icons::CI_LOADER, 14.0).color(sky500()))
                .into(),
            "Add rate-limit retry",
            Some(rune::icon(crate::provider_icons::PI_CODEX, 12.0).color(k.c.text_muted).into()),
            None,
            k,
        ))
        .child(scene_row(
            "tour-act-3",
            el().key("tour-act-3-lead")
                .size(14.0, 14.0)
                .center()
                .child(rune::icon(&crate::central_icons::CI_CHECK_CIRCLE, 14.0).color(success))
                .into(),
            "Fix auth redirect loop",
            Some(rune::icon(crate::provider_icons::PI_CLAUDE, 12.0).color(k.c.text_muted).into()),
            None,
            k,
        ))
        .into()
}

/// upstream TasksPreview: a header line, one task settling to done, one handed to an
/// agent (sky tinted, haloed provider), one plain.
fn tasks_preview(k: &Kit, dark: bool) -> El {
    let success = theme::c(if dark { "#3fb950" } else { "#16a34a" });
    let checkbox = |key: &str, done: bool, k: &Kit| -> El {
        if done {
            el().key(key.to_string())
                .size(14.0, 14.0)
                .center()
                .radius(9999.0)
                .fill(success)
                .child(rune::icon(&crate::central_icons::CI_CHECK_CIRCLE, 10.0).color(theme::c("#ffffff")))
                .into()
        } else {
            el().key(key.to_string())
                .size(14.0, 14.0)
                .radius(9999.0)
                .border(1.0, k.c.text_faint)
                .into()
        }
    };
    col().key("tour-scene-tasks")
        .w(248.0)
        .px(6.0)
        .py(6.0)
        .gap(2.0)
        .radius(12.0)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base)
        .shadow(12.0, 32.0, theme::c("#000000").alpha(if dark { 0.7 } else { 0.25 }))
        .child(
            row().key("tour-tasks-head")
                .px(8.0)
                .pt(4.0)
                .pb(2.0)
                .gap(6.0)
                .items_center()
                .child(rune::icon(&crate::central_icons::CI_CHECK_CIRCLE, 14.0).color(k.c.text_muted))
                .child(text("Tasks").font(rune::TextStyle::new(9.0, 500.0)).color(k.c.text_muted)),
        )
        .child(scene_row("tour-tasks-1", checkbox("tour-tasks-1-box", true, k), "Fix auth redirect loop", None, None, k))
        .child(scene_row(
            "tour-tasks-2",
            checkbox("tour-tasks-2-box", false, k),
            "Add rate-limit retry",
            Some(
                el().key("tour-tasks-2-trail")
                    .size(16.0, 16.0)
                    .center()
                    .radius(9999.0)
                    .border(1.0, sky500().alpha(0.6))
                    .child(rune::icon(crate::provider_icons::PI_CODEX, 12.0).color(k.c.text_muted))
                    .into(),
            ),
            Some(sky500().alpha(0.08)),
            k,
        ))
        .child(scene_row("tour-tasks-3", checkbox("tour-tasks-3-box", false, k), "Seed staging data", None, None, k))
        .into()
}

/// upstream InboxPreview: the inbox tile plus three fanned mini cards (tasks/review/recap).
fn inbox_preview(k: &Kit, dark: bool) -> El {
    let success = theme::c(if dark { "#3fb950" } else { "#16a34a" });
    let warning = theme::c(if dark { "#f5a623" } else { "#d97706" });
    let mini_card = |key: &str, icon: &'static rune::Icon, tone: Color, tilt: f32, first_w: f32, k: &Kit| -> El {
        col().key(key.to_string())
            .w(64.0)
            .px(8.0)
            .py(8.0)
            .gap(8.0)
            .radius(12.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base)
            .rotate(tilt)
            .child(rune::icon(icon, 14.0).color(tone))
            .child(skeleton_line(first_w, k))
            .child(skeleton_line(48.0, k))
            .into()
    };
    row().key("tour-scene-inbox")
        .gap(8.0)
        .items_center()
        .child(
            el().key("tour-inbox-tile")
                .size(36.0, 36.0)
                .center()
                .radius(12.0)
                .fill(k.c.text_base)
                .child(rune::icon(&crate::central_icons::CI_NOTES, 18.0).color(k.c.layer_01)),
        )
        .child(mini_card("tour-inbox-c1", &crate::central_icons::CI_CHECK_CIRCLE, sky500(), -0.05, 36.0, k))
        .child(mini_card("tour-inbox-c2", &crate::central_icons::CI_BRANCH_SIMPLE, success, 0.0, 32.0, k))
        .child(mini_card("tour-inbox-c3", &crate::central_icons::CI_CLOCK, warning, 0.05, 24.0, k))
        .into()
}

/// upstream ReviewPreview: a PR row, the diff lines, and the agent review line.
fn review_preview(k: &Kit, dark: bool) -> El {
    let success = theme::c(if dark { "#3fb950" } else { "#16a34a" });
    let destructive = theme::c(if dark { "#f85149" } else { "#dc2626" });
    col().key("tour-scene-review")
        .w(248.0)
        .px(10.0)
        .py(10.0)
        .gap(6.0)
        .radius(12.0)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base)
        .shadow(12.0, 32.0, theme::c("#000000").alpha(if dark { 0.7 } else { 0.25 }))
        .child(
            row().key("tour-rev-head")
                .gap(6.0)
                .items_center()
                .child(rune::icon(&crate::central_icons::CI_BRANCH_SIMPLE, 14.0).color(success))
                .child(text("Dashboard polish").font(rune::TextStyle::new(9.0, 500.0)).color(k.c.text_base)),
        )
        .child(
            row().key("tour-rev-add")
                .px(6.0)
                .py(2.0)
                .radius(4.0)
                .fill(success.alpha(0.1))
                .child(text("+ Add the empty state").font(type_::ui_timestamp().mono()).color(success)),
        )
        .child(
            row().key("tour-rev-del")
                .px(6.0)
                .py(2.0)
                .radius(4.0)
                .fill(destructive.alpha(0.1))
                .child(text("− Remove the placeholder").font(type_::ui_timestamp().mono()).color(destructive)),
        )
        .child(
            row().key("tour-rev-agent")
                .pt(2.0)
                .gap(6.0)
                .items_center()
                .child(rune::icon(crate::provider_icons::PI_CLAUDE, 12.0).color(k.c.text_muted))
                .child(
                    el().key("tour-rev-agent-label").grow(1.0).child(
                        text("Ask an agent to review").font(type_::ui_timestamp()).color(k.c.text_muted),
                    ),
                )
                .child(rune::icon(&crate::central_icons::CI_CHECK_CIRCLE, 12.0).color(success)),
        )
        .into()
}

fn hero_band(step: usize, k: &Kit, dark: bool) -> El {
    // upstream DialogHeroBand: bg-muted/60 with a dot grid and a soft sky glow under the
    // scene. The band is min-h-36 (144px) py-5 on the tour card; the scene is a 248px
    // static frame of the upstream animated preview.
    let scene = match step {
        0 => new_thread_preview(k, dark),
        1 => activity_preview(k, dark),
        2 => tasks_preview(k, dark),
        3 => inbox_preview(k, dark),
        _ => review_preview(k, dark),
    };
    // dot grid: foreground 8% alpha 1px dots on a 14px pitch over the band
    let mut grid = col().key("tour-band-grid").w_full().h_full().gap(12.0).pt(7.0);
    for row_i in 0..9 {
        let mut dots = row().key(format!("tour-band-grid-row-{row_i}")).w_full().gap(12.0).pl(7.0);
        for col_i in 0..23 {
            dots = dots.child(
                el().key(format!("tour-band-dot-{row_i}-{col_i}"))
                    .size(2.0, 2.0)
                    .radius(1.0)
                    .fill(k.c.text_base.alpha(0.08)),
            );
        }
        grid = grid.child(dots);
    }
    el().key("tour-band")
        .w_full()
        .h(144.0)
        .fill(k.c.layer_02.alpha(0.6))
        .child(grid)
        .child(
            el().key("tour-band-scene")
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .center()
                .child(scene),
        )
        .into()
}

pub fn tour_overlay(s: &ShellState, k: &Kit, win_w: f32, win_h: f32) -> El {
    if s.tour_step < 0 || s.tour_step > 4 || (s.surface != "chat" && s.surface != "" && s.surface != "home") {
        return el().key("tour-none").w(0.0).h(0.0).into();
    }
    let steps: [(&str, &str, &str); 5] = [
        ("New thread", "Start a chat with any agent", "Pick the agent and model for each chat, and hand the work to another without leaving the thread."),
        ("Activity", "See what your agents are doing", "See running tasks, completed work, and anything that needs your attention."),
        ("Tasks", "Keep your to-dos in Tasks", "Keep your to-dos in one place and hand them to an agent when you\u{2019}re ready."),
        ("Inbox", "Start the day in Inbox", "Today\u{2019}s tasks, review requests, and a recap of what your agents did."),
        ("Code review", "Review pull requests and issues", "Browse pull requests and issues, discuss them in a side chat, and ask an agent to review."),
    ];
    let idx = s.tour_step as usize;
    let (place, title, desc) = steps[idx];
    let total = 5usize;
    let last = idx == total - 1;

    let anchor = anchor_rect(idx);
    let spotlight = Rect {
        left: anchor.left - SPOTLIGHT_PADDING,
        top: anchor.top - SPOTLIGHT_PADDING,
        width: anchor.width + SPOTLIGHT_PADDING * 2.0,
        height: anchor.height + SPOTLIGHT_PADDING * 2.0,
    };
    let card_w = CARD_WIDTH.min(win_w - VIEWPORT_MARGIN * 2.0);
    let placement = place_tour_card(Some(&spotlight), card_w, CARD_HEIGHT_ESTIMATE, win_w, win_h);

    let dismiss = |s: &mut ShellState| {
        s.tour_step = -1;
        crate::mark_tour_seen();
    };

    // backdrop: black/50 everywhere except the spotlight hole — four dimmed rects around
    // it, each a click-outside dismiss target like the upstream dialog backdrop.
    let dim = theme::c("#000000").alpha(0.5);
    let mut backdrop = el().key("tour-backdrop")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0));
    let sx0 = spotlight.left;
    let sy0 = spotlight.top;
    let sx1 = spotlight.left + spotlight.width;
    let sy1 = spotlight.top + spotlight.height;
    for (key, x, y, w, h) in [
        ("top", 0.0, 0.0, win_w, sy0.max(0.0)),
        ("bottom", 0.0, sy1, win_w, (win_h - sy1).max(0.0)),
        ("left", 0.0, sy0, sx0.max(0.0), spotlight.height),
        ("right", sx1, sy0, (win_w - sx1).max(0.0), spotlight.height),
    ] {
        if w > 0.0 && h > 0.0 {
            backdrop = backdrop.child(
                el().key(format!("tour-dim-{key}"))
                    .pin(Some(x), Some(y), None, None)
                    .w(w)
                    .h(h)
                    .fill(dim)
                    .on_press(dismiss),
            );
        }
    }
    // spotlight ring (rounded-12, sky-500) + halo (rounded-15, sky-400, inset -6px)
    backdrop = backdrop
        .child(
            el().key("tour-spotlight")
                .pin(Some(spotlight.left), Some(spotlight.top), None, None)
                .w(spotlight.width)
                .h(spotlight.height)
                .radius(12.0)
                .border(2.0, sky500()),
        )
        .child(
            el().key("tour-halo")
                .pin(Some(spotlight.left - 6.0), Some(spotlight.top - 6.0), None, None)
                .w(spotlight.width + 12.0)
                .h(spotlight.height + 12.0)
                .radius(15.0)
                .border(2.0, sky400()),
        );

    // dots nav: upstream hit area size-6, dot h-1.5 rounded-full, active w-4 bg-foreground,
    // inactive w-1.5 bg-muted-foreground/30
    let mut dots = row().key("tour-dots").items_center();
    for i in 0..total {
        let active = i == idx;
        dots = dots.child(
            el().key(format!("tour-dot-{i}"))
                .role("button")
                .label(format!("Go to step {}", i + 1))
                .size(24.0, 24.0)
                .center()
                .child(
                    el().key(format!("tour-dot-in-{i}"))
                        .w(if active { 16.0 } else { 6.0 })
                        .h(6.0)
                        .radius(9999.0)
                        .fill(if active { k.c.text_base } else { k.c.text_muted.alpha(0.3) }),
                )
                .on_press(move |s: &mut ShellState| {
                    s.tour_step = i as i32;
                }),
        );
    }

    let caption_color = if s.ui_dark_theme() { sky400() } else { sky600() };
    let next_bg = if s.ui_dark_theme() { theme::c("#f5f5f5") } else { theme::c("#0e0e0e") };
    let next_fg = if s.ui_dark_theme() { theme::c("#0e0e0e") } else { theme::c("#f5f5f5") };

    let mut footer = row().key("tour-foot")
        .w_full()
        .px(20.0)
        .pt(16.0)
        .pb(16.0)
        .gap(6.0)
        .items_center()
        .child(dots)
        .child(el().key("tour-foot-spacer").grow(1.0));
    if idx > 0 {
        footer = footer.child(
            row().key("tour-back")
                .role("button")
                .label("Back")
                .h(28.0)
                .px(9.0)
                .items_center()
                .radius(10.0)
                .fill(k.c.layer_02)
                .child(text("Back").font(type_::label_medium()).color(k.c.text_base))
                .on_press(|s: &mut ShellState| {
                    s.tour_step -= 1;
                }),
        );
    }
    footer = footer.child(
        row().key("tour-next")
            .role("button")
            .label(if last { "Done" } else { "Next" })
            .h(28.0)
            .px(9.0)
            .items_center()
            .radius(10.0)
            .fill(next_bg)
            .child(
                text(if last { "Done" } else { "Next" })
                    .font(type_::label_medium())
                    .color(next_fg),
            )
            .on_press(move |s: &mut ShellState| {
                if s.tour_step >= 4 {
                    s.tour_step = -1;
                    crate::mark_tour_seen();
                } else {
                    s.tour_step += 1;
                }
            }),
    );

    let card = col().key("tour-card")
        .w(card_w)
        .radius(20.0)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base)
        .shadow(28.0, 60.0, theme::c("#000000").alpha(if s.ui_dark_theme() { 0.8 } else { 0.45 }))
        .child(
            el().key("tour-band-wrap")
                .w_full()
                .child(hero_band(idx, k, s.ui_dark_theme()))
                .child(
                    // upstream close: absolute end-2.5 top-2.5, ghost icon button over the band
                    el().key("tour-close")
                        .role("button")
                        .label("Close tour")
                        .pin(None, Some(10.0), Some(10.0), None)
                        .size(28.0, 28.0)
                        .center()
                        .radius(8.0)
                        .fill(k.c.layer_01.alpha(0.8))
                        .child(
                            rune::icon(&rune_theme_opencode::icons::CLOSE, 12.0)
                                .color(k.c.text_muted),
                        )
                        .on_press(dismiss),
                ),
        )
        .child(
            col().key("tour-copy")
                .px(20.0)
                .pt(16.0)
                .gap(4.0)
                .child(
                    text(format!("{} of {} · {}", idx + 1, total, place))
                        .font(rune::TextStyle::new(11.0, 600.0).lh(16.5).features("'tnum' 1"))
                        .color(caption_color),
                )
                .child(
                    text(title)
                        .font(rune::TextStyle::new(17.0, 600.0).lh(23.4).tracking(-0.17))
                        .color(k.c.text_base),
                )
                .child(
                    text(desc)
                        .w(card_w - 40.0)
                        .wrap()
                        .font(type_::body())
                        .color(k.c.text_muted),
                ),
        )
        .child(footer);

    let mut overlay = el().key("tour-overlay")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .child(backdrop);

    // caret: the small notch on the card's facing edge, pointing at the anchor
    if let Some(offset) = placement.caret {
        let half = CARET_SIZE / 2.0;
        let (cx, cy) = match placement.side {
            "right" => (placement.left - half, placement.top + offset - half),
            "left" => (placement.left + card_w - half, placement.top + offset - half),
            "bottom" => (placement.left + offset - half, placement.top - half),
            "top" => (placement.left + offset - half, placement.top + CARD_HEIGHT_ESTIMATE - half),
            _ => (placement.left - half, placement.top + offset - half),
        };
        overlay = overlay.child(
            el().key("tour-caret")
                .pin(Some(cx), Some(cy), None, None)
                .size(CARET_SIZE, CARET_SIZE)
                .radius(2.0)
                .fill(k.c.layer_01)
                .border(1.0, k.c.border_base)
                .rotate(std::f32::consts::FRAC_PI_4),
        );
    }

    overlay = overlay.child(
        el().key("tour-card-pos")
            .pin(Some(placement.left), Some(placement.top), None, None)
            .child(card),
    );
    overlay.into()
}
