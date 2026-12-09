//! Port of the upstream first-run onboarding wizard (apps/web/src/onboarding):
//! welcome → agents → tasks → pocket → account → pair → ready over the character-built
//! ascii landscape. Full-window overlay: header with step counter and Skip intro, the
//! numbered two-tone hero in a 1200px border-x column, the stage below a full-width
//! hairline. Step inclusion mirrors logic.ts: pocket always (desktop can pair), account
//! only when signed out, pair only when signed in.

use rune::{Color, El, col, el, row, text};
use rune_kit::Kit;

use crate::theme;
use crate::type_scale::type_;
use crate::{ShellState, mark_onboarding_seen};

const LIVE: &str = "#317CFF";
const CANVAS: f32 = 560.0;
const RING_RADIUS: f32 = 190.0;
const TILE: f32 = 72.0;
const CORE: f32 = 168.0;

const PROVIDERS: [(&str, &str); 10] = [
    ("codex", "Codex"),
    ("claudeAgent", "Claude"),
    ("cursor", "Cursor"),
    ("antigravity", "Antigravity"),
    ("grok", "Grok"),
    ("droid", "Droid"),
    ("opencode", "OpenCode"),
    ("pi", "Pi"),
    ("devin", "Devin"),
    ("omp", "Oh My Pi"),
];

fn number_word(n: usize) -> &'static str {
    match n {
        1 => "one", 2 => "two", 3 => "three", 4 => "four", 5 => "five",
        6 => "six", 7 => "seven", 8 => "eight", 9 => "nine", _ => "ten",
    }
}

fn live_color() -> Color {
    theme::c(LIVE)
}

/// Step order upstream; import is omitted (no connected codex/claude scan on the rust
/// backend yet) — the reference drops it in exactly that case too.

/// millis since epoch for an ISO timestamp; 0 when unparseable.
pub fn parse_iso_ms(ts: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(ts)
        .map(|d| d.timestamp_millis())
        .unwrap_or(0)
}

fn steps_for(s: &ShellState) -> Vec<&'static str> {
    // upstream resolveOnboardingSteps: the account step is latched from when the tour
    // opened (signing in on it must not remove it), while pairing follows the live
    // sign-in state — a user who signs in on the account step gets both.
    let signed_in = !s.account_state.is_empty() && s.account_state != "signed-out";
    let offer_import = s.import_scan == "found" && !s.import_projects.is_empty();
    let mut steps: Vec<&'static str> = vec!["welcome", "agents"];
    if offer_import {
        steps.push("import");
    }
    steps.extend(["tasks", "pocket"]);
    if s.ob_offer_account {
        steps.push("account");
    }
    if signed_in {
        steps.push("pair");
    }
    steps.push("ready");
    steps
}

fn step_index(s: &ShellState) -> usize {
    let steps = steps_for(s);
    let cur = match s.onboarding_step {
        0 => "welcome",
        1 => "agents",
        2 => "tasks",
        3 => "pocket",
        4 => "account",
        5 => "pair",
        7 => "import",
        _ => "ready",
    };
    steps.iter().position(|x| *x == cur).unwrap_or(0)
}

fn go_next(s: &mut ShellState) {
    let steps = steps_for(s);
    let idx = step_index(s);
    let next = steps.get(idx + 1).copied().unwrap_or("ready");
    s.onboarding_step = step_id(next);
    if next == "ready" && s.onboarding_step == step_id("ready") && idx + 1 >= steps.len() {
        // already at ready — finish on the next advance
    }
}

fn go_back(s: &mut ShellState) {
    let steps = steps_for(s);
    let idx = step_index(s);
    if idx > 0 {
        s.onboarding_step = step_id(steps[idx - 1]);
    }
}

fn step_id(name: &str) -> i32 {
    match name {
        "welcome" => 0,
        "agents" => 1,
        "tasks" => 2,
        "pocket" => 3,
        "account" => 4,
        "pair" => 5,
        "import" => 7,
        _ => 6,
    }
}

/// Enter advances the primary action (upstream usePrimaryOnEnter).
pub fn primary_advance(s: &mut ShellState) {
    if s.onboarding_step < 0 {
        return;
    }
    let steps = steps_for(s);
    let cur = steps.get(step_index(s)).copied().unwrap_or("welcome");
    match cur {
        "ready" => finish(s),
        _ => go_next(s),
    }
}

fn finish(s: &mut ShellState) {
    s.onboarding_step = -1;
    mark_onboarding_seen();
    // upstream: the feature tour follows the first-run wizard.
    if s.tour_step < 0 && !crate::tour_seen() {
        s.tour_step = 0;
    }
}

// ---------------------------------------------------------------------------
// ascii backdrop: the four layered SVGs per theme composited over each other,
// rasterized once per theme at 2x for crispness.
// ---------------------------------------------------------------------------

fn composite_layers(dark: bool) -> Option<rune::Pixels> {
    // the four upstream ascii-art SVG layers per theme are text-in-SVG, which resvg/usvg
    // cannot rasterize (no monospace font resolution); they are pre-composited offline
    // into one transparent PNG per theme.
    let bytes: &[u8] = if dark {
        include_bytes!("../assets/onboarding/hero-ascii-dark-composite.png")
    } else {
        include_bytes!("../assets/onboarding/hero-ascii-light-composite.png")
    };
    let (w, h, rgba) = rune_image::png_rgba_bytes(bytes)?;
    Some(rune::Pixels::from_rgba(w, h, rgba))
}

/// Composite the aspect-video artwork into a full-window transparent bitmap:
/// width max(100%, 1600px), bottom-anchored, horizontally centered — the upstream
/// layout math done pixel-exactly, immune to any pinning quirks in the layout tree.
fn ascii_frame_pixels(dark: bool, win_w: f32, win_h: f32) -> Option<rune::Pixels> {
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<Vec<(bool, i32, i32, rune::Pixels)>>> = OnceLock::new();
    let key = (dark, win_w as i32, win_h as i32);
    let cache = CACHE.get_or_init(|| Mutex::new(Vec::new()));
    {
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, _, _, px)) = guard.iter().find(|(d, w, h, _)| (*d, *w, *h) == key) {
            return Some(px.clone());
        }
    }
    let src = ascii_backdrop_pixels(dark)?;
    let (sw, sh) = src.size();
    let (sw, sh) = (sw as usize, sh as usize);
    let src_px = src.rgba();
    let (fw, fh) = (win_w.max(1.0) as usize, win_h.max(1.0) as usize);
    // upstream: the artwork box is max(100%, 1600px) wide at 16:9
    let art_w = fw.max(1600);
    let art_h = art_w * 9 / 16;
    let x_off = (fw as i64 - art_w as i64) / 2;
    let y_off = fh as i64 - art_h as i64;
    let mut out = vec![0u8; fw * fh * 4];
    for dy in 0..fh {
        let ay = dy as i64 - y_off;
        if ay < 0 || ay >= art_h as i64 {
            continue;
        }
        let sy = (ay as usize).min(art_h - 1) * sh / art_h;
        for dx in 0..fw {
            let ax = dx as i64 - x_off;
            if ax < 0 || ax >= art_w as i64 {
                continue;
            }
            let sx = (ax as usize).min(art_w - 1) * sw / art_w;
            let si = (sy * sw + sx) * 4;
            let di = (dy * fw + dx) * 4;
            out[di..di + 4].copy_from_slice(&src_px[si..si + 4]);
        }
    }
    let px = rune::Pixels::from_rgba(fw as u32, fh as u32, out);
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    guard.push((key.0, key.1, key.2, px.clone()));
    Some(px)
}

fn ascii_backdrop_pixels(dark: bool) -> Option<rune::Pixels> {
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<(Option<rune::Pixels>, Option<rune::Pixels>)>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new((None, None)));
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    let slot = if dark { &mut guard.0 } else { &mut guard.1 };
    if slot.is_none() {
        *slot = composite_layers(dark);
    }
    slot.clone()
}

// ---------------------------------------------------------------------------
// frame
// ---------------------------------------------------------------------------

pub fn onboarding_overlay(s: &ShellState, k: &Kit, win_w: f32, win_h: f32) -> El {
    if s.onboarding_step < 0 {
        return el().key("onboarding-none");
    }
    let steps = steps_for(s);
    let idx = step_index(s);
    let mut number = format!("{:02}", idx + 1);
    if steps[idx] == "account" || steps[idx] == "pair" {
        number.push_str(" · optional");
    }
    let total = format!("{:02}", steps.len());
    let cur = steps[idx];

    let bg = k.c.bg_base;
    let frame = col().key("onboarding")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .size(win_w, win_h)
        .fill(bg)
        .child({
            // upstream OnboardingAsciiBackdrop: width max(100%, 1600px), aspect-video,
            // bottom-anchored, horizontally centered. The artwork is composited into a
            // bitmap sized exactly to the window — pinned pixel elements render 1:1 at
            // bitmap size (same pattern as the home hero backdrop), so scaling or flex
            // anchoring inside the layout tree is never involved.
            match ascii_frame_pixels(s.dark_theme, win_w, win_h) {
                Some(px) => {
                    let mut img = el().key("ob-ascii")
                        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                        .pixels_fit(&px, rune::SurfaceFit::Fill);
                    if s.dark_theme {
                        img = img.opacity(0.85);
                    }
                    img.into()
                }
                None => {
                    eprintln!("[onboarding] ascii backdrop composite failed");
                    el().key("ob-ascii").into()
                }
            }
        })
        // upstream legibility scrim: background 90% → 80% at 65% → transparent over the
        // top 400px so the hero copy reads over the landscape.
        .child(
            el().key("ob-scrim")
                .pin(Some(0.0), Some(0.0), Some(0.0), None)
                .size(win_w, 400.0)
                .linear_gradient(
                    std::f32::consts::PI,
                    [
                        (0.0, bg.alpha(0.9)),
                        (0.65, bg.alpha(0.8)),
                        (1.0, bg.alpha(0.0)),
                    ],
                ),
        )
        // header: h44 border-b, app icon + wordmark left, counter + skip right
        .child(
            row().key("ob-header")
                .w_full()
                .h(44.0)
                .pl(if cfg!(target_os = "macos") { 90.0 } else { 20.0 })
                .pr(20.0)
                .gap(10.0)
                .items_center()
                .border(1.0, k.c.border_base)
                .child({
                    let ic = el().key("ob-header-icon").size(26.0, 26.0);
                    match app_icon_pixels() {
                        Some(px) => ic.pixels_fit(&px, rune::SurfaceFit::Fill),
                        None => ic.child(rune::icon(&crate::logo::SYNARA_LOGO, 22.0).color(k.c.text_base)),
                    }
                })
                .child(
                    text("Synara")
                        .font(rune::TextStyle::new(14.0, 500.0).lh(21.0).tracking(-0.14))
                        .color(k.c.text_base),
                )
                .child(el().key("ob-header-spacer").grow(1.0))
                .child(
                    text(format!("{number} / {total}"))
                        .font(type_::UI_SM.features("'tnum' 1"))
                        .color(k.c.text_muted),
                )
                .child(el().key("ob-header-gap").w(16.0))
                .child(
                    el().key("ob-skip")
                        .role("button")
                        .label("Skip intro")
                        .child(
                            text("Skip intro")
                                .font(type_::BODY)
                                .color(k.c.text_base),
                        )
                        .on_press(|s: &mut ShellState| finish(s)),
                ),
        )
        .child(
            // body with ascii backdrop pinned at the bottom behind everything
            col().key("ob-body")
                .grow(1.0)
                .w_full()
                .min_h(0.0)

                .child(screen(s, k, cur, &number, win_w)),
        );
    frame.into()
}

/// one screen: hero section in the border-x column, hairline, stage filling the rest.
fn screen(s: &ShellState, k: &Kit, step: &str, number: &str, win_w: f32) -> El {
    let col_w = win_w.min(1200.0);
    let tertiary = k.c.text_faint;
    let (lead, statement, description) = copy_for(s, step);
    let title_size = (win_w * 0.034).clamp(36.0, 48.0);

    let show_number = step != "welcome" && step != "ready";

    let hero = col().key("ob-hero")
        .w(col_w)
        .px(32.0)
        .pt(28.0)
        .pb(32.0)
        .border_sides([0.0, 1.0, 0.0, 1.0], k.c.border_base);

    let inline_actions = step == "welcome" || step == "ready";

    let mut content = col().key("ob-hero-content").gap(16.0).grow(1.0).min_w(0.0).max_w(760.0);
    if show_number {
        content = content.child(
            text(number.to_string())
                .font(rune::TextStyle::new(20.0, 400.0).lh(28.0).features("'tnum' 1"))
                .color(tertiary),
        );
    }
    content = content
        .child(
            col().key("ob-title").gap(0.0)
                .child(
                    text(lead)
                        .font(rune::TextStyle::new(title_size, 400.0).lh(title_size * 1.08).tracking(title_size * -0.035))
                        .color(tertiary),
                )
                .child(
                    text(statement)
                        .font(rune::TextStyle::new(title_size, 400.0).lh(title_size * 1.08).tracking(title_size * -0.035))
                        .color(k.c.text_base),
                ),
        )
        .child(
            el().key("ob-desc-wrap").w_full().max_w(640.0).child(
                text(description)
                    .wrap()
                    .w_full()
                    .max_w(640.0)
                    .font(rune::TextStyle::new(14.0, 400.0).lh(22.75))
                    .color(k.c.text_muted),
            ),
        );
    if inline_actions {
        content = content.child(actions_row(s, k, step));
    }

    let hero = if step == "ready" {
        hero.child(
            row().key("ob-hero-split")
                .w_full()
                .justify_between()
                .items_end()
                .child(content)
                .child(receipt_card(s, k)),
        )
    } else if inline_actions {
        hero.child(content)
    } else {
        hero.child(
            row().key("ob-hero-split")
                .w_full()
                .gap(24.0)
                .justify_between()
                .items_end()
                .child(content)
                .child(actions_row(s, k, step)),
        )
    };

    let stage_content = stage(s, k, step);

    col().key("ob-screen")
        .grow(1.0)
        .w_full()
        .min_h(0.0)
        .items_center()
        .child(hero)
        .child(el().key("ob-hairline").w_full().h(1.0).fill(k.c.text_base.alpha(0.08)))
        .child({
            let illustration = step == "tasks" || step == "pocket" || step == "import";
            let mut st = col().key("ob-stage")
                .grow(1.0)
                .w(col_w)
                .min_h(0.0)
                .border_sides([0.0, 1.0, 0.0, 1.0], k.c.border_base)
                .center()
                .child(stage_content);
            if illustration {
                st = st.fill(k.c.bg_base.alpha(0.85));
            }
            st
        })
        .into()
}

fn agents_statement(s: &ShellState) -> String {
    let ready = PROVIDERS
        .iter()
        .filter(|(kind, _)| {
            s.provider_rows
                .iter()
                .any(|r| (r.provider == *kind || r.provider.starts_with(kind)) && r.installed)
        })
        .count();
    if ready == 1 {
        "One is ready on this Mac".to_string()
    } else if ready > 1 {
        let w = number_word(ready);
        let mut c = w.chars();
        let cap = c.next().map(|f| f.to_uppercase().collect::<String>()).unwrap_or_default();
        format!("{}{} are ready on this Mac", cap, c.as_str())
    } else {
        "Set up the ones you use".to_string()
    }
}

fn copy_for(s: &ShellState, step: &str) -> (String, String, String) {
    let names: Vec<&str> = PROVIDERS.iter().take(3).map(|p| p.1).collect();
    let more = PROVIDERS.len() - 3;
    let agent_list = format!(
        "{}, {}, {} and {} more",
        names[0], names[1], names[2], number_word(more)
    );
    match step {
        "welcome" => (
            "Meet Synara,".to_string(),
            "every agent in one workspace".to_string(),
            format!("{agent_list}, side by side on your Mac and on your phone."),
        ),
        "agents" => (
            "Bring your agents.".to_string(),
            agents_statement(s),
            "Synara runs the agents installed here, each with its own login, models and limits. Sign in to any that need it, or set up the rest later from Settings.".to_string(),
        ),
        "import" => {
            let count = s.import_projects.len();
            let searching = s.import_scan == "idle" || s.import_scan == "scanning";
            (
                "Bring your work.".to_string(),
                if searching {
                    "Looking for projects on this Mac…".to_string()
                } else if count == 1 {
                    "One project is already on this Mac.".to_string()
                } else {
                    format!("{} projects are already on this Mac.", {
                        let w = number_word(count);
                        let mut c = w.chars();
                        c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
                    })
                },
                "Synara found them in Claude Code and Codex. Folders stay where they are, and each conversation continues as an independent copy in the account it was found in.".to_string(),
            )
        }
        "tasks" => (
            "Run them all at once.".to_string(),
            "Every task gets its own worktree".to_string(),
            "Review the diff, run the tests and open the PR without leaving Synara.".to_string(),
        ),
        "pocket" => (
            "Your Mac, in your pocket.".to_string(),
            "Step away, keep going".to_string(),
            "Synara for iPhone picks up any task and answers approvals, wherever you are.".to_string(),
        ),
        "account" => (
            "Sign in to go remote.".to_string(),
            "Only needed for your iPhone".to_string(),
            "Everything else works without an account. You can sign in later from Settings.".to_string(),
        ),
        "pair" => (
            "Connect your iPhone.".to_string(),
            "One scan and you're paired".to_string(),
            "Follow tasks and answer approvals from your iPhone, on Wi-Fi or mobile data.".to_string(),
        ),
        _ => (
            "You're all set.".to_string(),
            "Open a project to start".to_string(),
            "Point Synara at a folder, or drop one anywhere on this window.".to_string(),
        ),
    }
}

fn capsule_button(key: &str, label_text: &str, primary: bool, enter_hint: bool, k: &Kit) -> El {
    let (bg, fg) = if primary {
        (k.c.text_base, k.c.bg_base)
    } else {
        (Color::TRANSPARENT, k.c.text_base)
    };
    let mut btn = row().key(key.to_string())
        .role("button")
        .label(label_text)
        .h(36.0)
        .px(16.0)
        .gap(8.0)
        .items_center()
        .radius(9999.0)
        .fill(bg);
    if !primary {
        btn = btn.border(1.0, k.c.border_base);
    }
    btn = btn.child(
        text(label_text.to_string())
            .font(type_::BODY)
            .color(fg),
    );
    if enter_hint {
        btn = btn.child(
            text("↵")
                .font(type_::UI_SM)
                .color(fg.alpha(0.5)),
        );
    }
    btn.into()
}

fn actions_row(s: &ShellState, k: &Kit, step: &str) -> El {
    let mut r = row().key("ob-actions").pt(6.0).gap(8.0).items_center();
    if step != "welcome" && step != "ready" {
        // upstream: Back is an outline capsule on the numbered steps, a ghost on ready.
        let back = capsule_button("ob-back", "Back", false, false, k);
        let back = if step == "ready" {
            // strip the outline: rebuild transparent without border
            row().key("ob-back")
                .role("button")
                .label("Back")
                .h(36.0)
                .px(16.0)
                .items_center()
                .radius(9999.0)
                .child(text("Back").font(type_::BODY).color(k.c.text_base))
                .into()
        } else {
            back
        };
        r = r.child(back.on_press(|s: &mut ShellState| go_back(s)));
    }
    let pair_joined = step == "pair" && s.pair_status == "joined";
    if step == "import" {
        let rec_count = s.import_projects.iter().filter(|p| p.4).count();
        let searching = s.import_scan == "idle" || s.import_scan == "scanning";
        let importable = rec_count > 0 && !searching && !s.import_done;
        let label = if importable {
            if rec_count == 1 { "Import 1 recent project".to_string() } else { format!("Import {rec_count} recent projects") }
        } else {
            "Continue".to_string()
        };
        r = r.child(
            capsule_button("ob-primary", &label, true, true, k)
                .on_press(move |s: &mut ShellState| {
                    if importable {
                        let keys: Vec<String> = s.import_projects.iter().filter(|p| p.4).map(|p| p.0.clone()).collect();
                        crate::commands::send(crate::commands::ShellCommand::ImportRun(keys));
                    }
                    go_next(s);
                }),
        );
        if !s.import_done {
            r = r.child(
                capsule_button("ob-import-notnow", "Not now", false, false, k)
                    .on_press(|s: &mut ShellState| go_next(s)),
            );
        }
        return r.into();
    }
    let (label, primary_action): (&str, fn(&mut ShellState)) = match step {
        "welcome" => ("Get started", |s| go_next(s)),
        "ready" => ("Open a project", |s| {
            crate::commands::send(crate::commands::ShellCommand::OpenProjectPicker);
            finish(s);
        }),
        "pair" if !pair_joined => ("Later", |s| go_next(s)),
        _ => ("Continue", |s| go_next(s)),
    };
    // upstream: "Later" is the quiet secondary action; every other advance is primary.
    let quiet = step == "pair" && !pair_joined;
    let show_hint = !quiet;
    r = r.child(
        capsule_button("ob-primary", label, !quiet, show_hint, k)
            .on_press(move |s: &mut ShellState| primary_action(s)),
    );
    if step == "ready" {
        r = r.child(
            capsule_button("ob-explore", "Explore first", false, false, k)
                .on_press(|s: &mut ShellState| finish(s)),
        );
        r = r.child(
            row().key("ob-back")
                .role("button")
                .label("Back")
                .h(36.0)
                .px(16.0)
                .items_center()
                .radius(9999.0)
                .child(text("Back").font(type_::BODY).color(k.c.text_base))
                .on_press(|s: &mut ShellState| go_back(s)),
        );
    }
    if step == "pair" && matches!(s.pair_status.as_str(), "ready" | "creating") {
        r = r.child(
            row().key("ob-pair-chip")
                .h(28.0)
                .px(12.0)
                .gap(6.0)
                .items_center()
                .radius(9999.0)
                .fill(live_color().alpha(0.08))
                .border(1.0, live_color().alpha(0.3))
                .child(el().key("ob-pair-chip-dot").size(6.0, 6.0).radius(9999.0).fill(live_color()).into())
                .child(text("Waiting for iPhone").font(type_::UI_SM).color(live_color())),
        );
    }
    if pair_joined {
        r = r.child(
            row().key("ob-pair-joined-chip")
                .h(28.0)
                .px(12.0)
                .gap(6.0)
                .items_center()
                .radius(9999.0)
                .fill(theme::c("#16a34a").alpha(0.08))
                .border(1.0, theme::c("#16a34a").alpha(0.3))
                .child(el().key("ob-pair-jdot").size(6.0, 6.0).radius(9999.0).fill(theme::c("#16a34a")).into())
                .child(text(format!("{} connected", s.pair_joined_names)).font(type_::UI_SM).color(theme::c("#16a34a"))),
        );
    }
    r.into()
}

// ---------------------------------------------------------------------------
// stages
// ---------------------------------------------------------------------------

fn stage(s: &ShellState, k: &Kit, step: &str) -> El {
    if step == "pair" && s.pair_status == "idle" {
        crate::commands::send(crate::commands::ShellCommand::PairBegin);
    }
    if s.import_scan == "idle" {
        crate::commands::send(crate::commands::ShellCommand::ImportScan);
    }
    match step {
        "welcome" => provider_ring(s, k),
        "agents" => agents_stage(s, k),
        "tasks" => tasks_stage(k),
        "pocket" => pocket_stage(k),
        "import" => import_stage(s, k),
        "account" => account_stage(s, k),
        "pair" => pair_stage(s, k),
        _ => ready_stage(s, k),
    }
}


/// upstream scene-rise: 560ms cubic-bezier(0.2,0.8,0.2,1) entrance from
/// opacity 0 + translateY(10px) + scale(0.94), held back by `delay_ms`.
fn rise(el: El, delay_ms: u32) -> El {
    el.transition(
        rune::Transition::offset(0.0, 10.0)
            .combined(rune::Transition::scale(0.94))
            .combined(rune::Transition::opacity()),
    )
    .transition_motion(
        rune::Curve::tween(0.56, rune::Easing::cubic(0.2, 0.8, 0.2, 1.0)),
        rune::Curve::tween(0.2, rune::Easing::EASE_IN),
    )
    .enter_delay(delay_ms as f32 / 1000.0)
}

/// absolute-positioned child inside a fixed canvas container.
fn positioned(key: &str, x: f32, y: f32, w: f32, child: El) -> El {
    el().key(key.to_string())
        .pin(Some(x), Some(y), None, None)
        .w(w)
        .child(child)
        .into()
}

/// fixed-size relative canvas children can be pinned into.
fn canvas(key: &str, w: f32, h: f32) -> El {
    el().key(key.to_string()).size(w, h).into()
}

fn line_el(key: &str, x1: f32, y1: f32, x2: f32, y2: f32, thick: f32, color: Color) -> El {
    let dx = x2 - x1;
    let dy = y2 - y1;
    let len = (dx * dx + dy * dy).sqrt();
    let angle = dy.atan2(dx);
    let mx = (x1 + x2) / 2.0;
    let my = (y1 + y2) / 2.0;
    el().key(key.to_string())
        .pin(Some(mx - len / 2.0), Some(my - thick / 2.0), None, None)
        .size(len, thick)
        .rotate(angle)
        .fill(color)
        .into()
}

fn ring_circle(key: &str, radius: f32, center: f32, color: Color, thick: f32) -> El {
    el().key(key.to_string())
        .pin(Some(center - radius), Some(center - radius), None, None)
        .size(radius * 2.0, radius * 2.0)
        .radius(radius)
        .border(thick, color)
        .into()
}

/// the dashed outer guide ring baked once per theme: strokeDasharray 2 7 at r250 plus the
/// solid r118/r190 guides — 175 tiny dashes are cheaper as pixels than elements.
fn ring_guides_pixels(dark: bool) -> rune::Pixels {
    use std::sync::OnceLock;
    static CACHE: OnceLock<(rune::Pixels, rune::Pixels)> = OnceLock::new();
    let pair = CACHE.get_or_init(|| (bake_ring_guides(true), bake_ring_guides(false)));
    let _ = dark;
    if dark { pair.0.clone() } else { pair.1.clone() }
}

fn bake_ring_guides(dark: bool) -> rune::Pixels {
    let sz = 560u32;
    let scale = 2u32;
    let img = sz * scale;
    let mut rgba = vec![0u8; (img * img * 4) as usize];
    let ink = if dark { 255u8 } else { 0u8 };
    let center = img as f32 / 2.0;
    let mut put = |x: f32, y: f32, a: u8, rgba: &mut Vec<u8>| {
        let xi = x.round() as i32;
        let yi = y.round() as i32;
        if xi >= 0 && yi >= 0 && (xi as u32) < img && (yi as u32) < img {
            let i = ((yi as u32 * img + xi as u32) * 4) as usize;
            if a > rgba[i + 3] {
                rgba[i] = ink;
                rgba[i + 1] = ink;
                rgba[i + 2] = ink;
                rgba[i + 3] = a;
            }
        }
    };
    // solid guides r118/r190 at 12% — draw as thin circumference strokes
    for r in [118.0f32, 190.0] {
        let rp = r * scale as f32;
        let steps = (rp * 6.5) as u32;
        for i in 0..steps {
            let t = (i as f32 / steps as f32) * std::f32::consts::TAU;
            let x = center + rp * t.cos();
            let y = center + rp * t.sin();
            put(x, y, 31, &mut rgba);
            put(x + 1.0, y, 31, &mut rgba);
            put(x, y + 1.0, 31, &mut rgba);
        }
    }
    rune::Pixels::from_rgba(img, img, rgba)
}

/// upstream scene-spin-slow: only the dashed outer ring turns (90s linear infinite);
/// it is baked separately so it can rotate on its own element.
fn bake_ring_outer(dark: bool) -> rune::Pixels {
    let sz = 560u32;
    let scale = 2u32;
    let img = sz * scale;
    let mut rgba = vec![0u8; (img * img * 4) as usize];
    let ink = if dark { 255u8 } else { 0u8 };
    let center = img as f32 / 2.0;
    let rp = 250.0 * scale as f32;
    let dash = 2.0 * scale as f32;
    let gap = 7.0 * scale as f32;
    let mut acc = 0.0f32;
    let circ = std::f32::consts::TAU * rp;
    while acc < circ {
        for sub in 0..(dash as u32) {
            let d = acc + sub as f32;
            if d >= circ { break; }
            let t = d / rp;
            let x = center + rp * t.cos();
            let y = center + rp * t.sin();
            let xi = x.round() as i32;
            let yi = y.round() as i32;
            for (ox, oy) in [(0i32, 0i32), (1, 0)] {
                let xx = xi + ox;
                let yy = yi + oy;
                if xx >= 0 && yy >= 0 && (xx as u32) < img && (yy as u32) < img {
                    let i = ((yy as u32 * img + xx as u32) * 4) as usize;
                    if 41 > rgba[i + 3] {
                        rgba[i] = ink; rgba[i + 1] = ink; rgba[i + 2] = ink; rgba[i + 3] = 41;
                    }
                }
            }
        }
        acc += dash + gap;
    }
    rune::Pixels::from_rgba(img, img, rgba)
}

fn ring_outer_pixels(dark: bool) -> rune::Pixels {
    use std::sync::OnceLock;
    static CACHE: OnceLock<(rune::Pixels, rune::Pixels)> = OnceLock::new();
    let pair = CACHE.get_or_init(|| (bake_ring_outer(true), bake_ring_outer(false)));
    if dark { pair.0.clone() } else { pair.1.clone() }
}

/// app icon pixels for the ring core, cached.
fn app_icon_pixels() -> Option<rune::Pixels> {
    use std::sync::OnceLock;
    static CACHE: OnceLock<Option<rune::Pixels>> = OnceLock::new();
    CACHE
        .get_or_init(|| {
            let (w, h, rgba) = rune_image::png_rgba_bytes(include_bytes!("../assets/app-icon-dark.png"))?;
            Some(rune::Pixels::from_rgba(w, h, rgba))
        })
        .clone()
}


/// upstream scene-packet keyframes, 2.8s loop: fade in by 15%, full travel at 70%,
/// faded out by 82%, rest until 100%. per-index stagger matches upstream
/// linksDelayMs+600+index*380 approximately (600ms base + 380ms steps).
fn packet_loop(dx: f32, dy: f32, index: usize) -> rune::LoopSpec {
    use rune::{Beat, Easing, Sequence};
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<Vec<(i32, i32, usize, rune::LoopSpec)>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(Vec::new()));
    let key = ((dx * 100.0) as i32, (dy * 100.0) as i32, index);
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, _, _, spec)) = guard.iter().find(|(x, y, i, _)| (*x, *y, *i) == key) {
        return *spec;
    }
    let ease = Easing::cubic(0.45, 0.0, 0.25, 1.0);
    let frames: &'static [Beat] = Box::leak(Box::new([
        Beat { at: 0.0, opacity: 0.0, scale: 1.0, translate: [0.0, 0.0], rotate: 0.0, easing: ease },
        Beat { at: 0.42, opacity: 1.0, scale: 1.0, translate: [dx * 0.1, dy * 0.1], rotate: 0.0, easing: ease },
        Beat { at: 1.96, opacity: 1.0, scale: 1.0, translate: [dx, dy], rotate: 0.0, easing: Easing::LINEAR },
        Beat { at: 2.296, opacity: 0.0, scale: 1.0, translate: [dx, dy], rotate: 0.0, easing: Easing::LINEAR },
        Beat { at: 2.8, opacity: 0.0, scale: 1.0, translate: [dx, dy], rotate: 0.0, easing: Easing::LINEAR },
    ]));
    let mut seq = Sequence::new(frames);
    seq = seq.delay(0.6 + index as f64 * 0.38);
    let spec = rune::LoopSpec::sequence(seq);
    guard.push((key.0, key.1, key.2, spec));
    spec
}

fn provider_ring(s: &ShellState, k: &Kit) -> El {
    let center = CANVAS / 2.0;
    let count = PROVIDERS.len() as f32;
    let dark = s.dark_theme;
    let mut c = canvas("ob-ring", CANVAS, CANVAS);
    // guide rings baked once per theme (solid r118/r190 + dashed turning r250)
    let guides = ring_guides_pixels(dark);
    c = c.child(
        el().key("ob-ring-guides")
            .pin(Some(0.0), Some(0.0), None, None)
            .size(CANVAS, CANVAS)
            .pixels_fit(&guides, rune::SurfaceFit::Fill),
    );
    // upstream scene-spin-slow: the dashed outer guide turns 90s linear infinite
    let outer = ring_outer_pixels(dark);
    c = c.child(
        el().key("ob-ring-outer")
            .pin(Some(0.0), Some(0.0), None, None)
            .size(CANVAS, CANVAS)
            .pixels_fit(&outer, rune::SurfaceFit::Fill)
            .looping(rune::LoopSpec::rotation(90.0)),
    );

    let live_of = |kind: &str| -> bool {
        s.provider_rows
            .iter()
            .any(|p| (p.provider == kind || p.provider.starts_with(kind)) && p.installed)
    };

    // links: solid live blue 1.5px for connected agents, dashed at 32% otherwise
    for (index, (kind, _name)) in PROVIDERS.iter().enumerate() {
        let angle = (-90.0f32 + (index as f32) * 360.0 / count).to_radians();
        let (cos, sin) = (angle.cos(), angle.sin());
        let x = center + RING_RADIUS * cos;
        let y = center + RING_RADIUS * sin;
        if live_of(kind) {
            c = c.child(line_el(
                &format!("ob-link-{kind}"),
                center,
                center,
                x,
                y,
                1.5,
                live_color(),
            ));
        } else {
            // dashes drawn inside a pinned container placed at the canvas origin
            let mut holder = el().key(format!("ob-link-{kind}"))
                .pin(Some(0.0), Some(0.0), None, None)
                .size(CANVAS, CANVAS);
            let dx = x - center;
            let dy = y - center;
            let len = (dx * dx + dy * dy).sqrt();
            let ux = dx / len;
            let uy = dy / len;
            let color = k.c.text_base.alpha(0.32);
            let mut d = 0.0f32;
            let mut i = 0;
            while d + 2.0 < len {
                let sx = center + ux * d;
                let sy = center + uy * d;
                let ex = center + ux * (d + 2.0).min(len);
                let ey = center + uy * (d + 2.0).min(len);
                let dxs = ex - sx;
                let dys = ey - sy;
                let slen = (dxs * dxs + dys * dys).sqrt().max(1.0);
                let ang = dys.atan2(dxs);
                holder = holder.child(
                    el().key(format!("ob-link-{kind}-d{i}"))
                        .pin(Some((sx + ex) / 2.0 - slen / 2.0), Some((sy + ey) / 2.0 - 0.5), None, None)
                        .size(slen, 1.0)
                        .rotate(ang)
                        .fill(color),
                );
                d += 7.0;
                i += 1;
            }
            c = c.child(holder);
        }
        // packet dot resting at the core edge (the settled frame of the upstream animation)
        let travel = 70.0f32;
        let pr = if live_of(kind) { 3.5 } else { 2.5 };
        let pstart = CORE / 2.0 + 4.0;
        let px = center + pstart * cos;
        let py = center + pstart * sin;
        let packet = el().key(format!("ob-packet-{kind}"))
            .pin(Some(px - pr), Some(py - pr), None, None)
            .size(pr * 2.0, pr * 2.0)
            .radius(9999.0)
            .fill(if live_of(kind) { live_color() } else { k.c.text_base.alpha(0.4) });
        // upstream scene-packet: live packets flow outward along the link, 2.8s loop
        // with opacity 0→1 by 15%, full travel at 70%, faded by 82%
        let packet = if live_of(kind) {
            packet.looping(packet_loop(travel * cos, travel * sin, index))
        } else {
            packet
        };
        c = c.child(packet);
    }

    // tiles: 72px rounded-18 popover cards with the provider glyph at 36px; live tiles get
    // the blue halo ring. upstream shows no labels.
    for (index, (kind, _name)) in PROVIDERS.iter().enumerate() {
        let angle = (-90.0f32 + (index as f32) * 360.0 / count).to_radians();
        let x = center + RING_RADIUS * angle.cos();
        let y = center + RING_RADIUS * angle.sin();
        let icon = crate::provider_icons::named(kind).unwrap_or(crate::provider_icons::PI_CODEX);
        let mut tile = el().key(format!("ob-tile-{kind}"))
            .size(TILE, TILE)
            .radius(18.0)
            .fill(k.c.layer_01)
            .shadow(16.0, 32.0, theme::c("#000000").alpha(0.35))
            .center()
            .child(rune::icon(icon, 36.0).color(k.c.text_base));
        if dark {
            tile = tile.border(1.0, k.c.border_base);
        }
        if live_of(kind) {
            tile = tile.child(
                el().key(format!("ob-halo-{kind}"))
                    .pin(Some(-16.0), Some(-16.0), None, None)
                    .size(TILE + 32.0, TILE + 32.0)
                    .radius(9999.0)
                    .border(1.0, live_color().alpha(0.5)),
            );
        }
        c = c.child(rise(positioned(&format!("ob-tile-pos-{kind}"), x - TILE / 2.0, y - TILE / 2.0, TILE, tile.into()), 200 + (index as u32) * 60));
        let _ = index;
    }
    // core: the Synara app icon itself, 168px
    if let Some(icon_px) = app_icon_pixels() {
        c = c.child(
            el().key("ob-core-pos")
                .pin(Some(center - CORE / 2.0), Some(center - CORE / 2.0), None, None)
                .size(CORE, CORE)
                .child(
                    el().key("ob-core")
                        .size(CORE, CORE)
                        .pixels_fit(&icon_px, rune::SurfaceFit::Fill),
                ),
        );
    }
    c.into()
}

/// agents stage, ported from upstream ProvidersStep: a summary hairline row with the
/// connected/needs-sign-in/not-installed counts, then one full-width row per provider
/// with the detection status chip.
fn agents_stage(s: &ShellState, k: &Kit) -> El {
    // upstream ProvidersStep: summary bar with Re-detect, then a 5-column grid of
    // 176px cells — icon + enable switch on top, name / status / setup link below.
    let state_of = |kind: &str| -> &'static str {
        let row = s.provider_rows.iter().find(|p| p.provider == kind || p.provider.starts_with(kind));
        match row {
            Some(r) if r.installed => "connected",
            _ => "not-installed",
        }
    };
    let mut connected = 0;
    let mut not_installed = 0;
    for (kind, _) in PROVIDERS.iter() {
        match state_of(kind) {
            "connected" => connected += 1,
            _ => not_installed += 1,
        }
    }
    let summary = format!("{connected} connected · 0 need sign-in · {not_installed} not installed");

    let mut wrap = col().key("ob-agents").w_full().grow(1.0).justify_start();
    wrap = wrap.child(
        row().key("ob-agents-summary")
            .w_full()
            .h(44.0)
            .px(32.0)
            .items_center()
            .justify_between()
            .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_base)
            .child(text(summary).font(type_::BODY).color(k.c.text_muted))
            .child(
                row().key("ob-redetect").gap(6.0).items_center()
                    .child(rune::icon(&ICON_REFRESH, 12.0).color(k.c.text_muted))
                    .child(text("Re-detect").font(type_::BODY).color(k.c.text_muted)),
            ),
    );

    // grid: 5 columns; rows chunk the provider list. cells are 176px tall with a 24px
    // padding, separated by hairlines (upstream overlaps 1px borders).
    let cols = 5usize;
    let cell_w = 240.0_f32; // (1200 - 2 borders) / 5 — the stage column is capped at 1200
    let mut rows_vec: Vec<El> = Vec::new();
    for (row_idx, chunk) in PROVIDERS.chunks(cols).enumerate() {
        let mut grid_row = row().key(format!("ob-ag-gridrow-{row_idx}")).w_full().h(176.0);
        for (col_idx, (kind, name)) in chunk.iter().enumerate() {
            let st = state_of(kind);
            let installed = st == "connected";
            let (state_label, dot) = if installed {
                ("Connected", live_color())
            } else {
                ("Not installed", k.c.text_muted.alpha(0.4))
            };
            let icon = crate::provider_icons::named(kind).unwrap_or(crate::provider_icons::PI_CODEX);
            let disabled = s.disabled_providers.iter().any(|p| p == kind);
            let enabled = installed && !disabled;
            let tint = |c: rune::Color| -> rune::Color {
                let mix = if s.dark_theme { 1.0f32 } else { 0.0 };
                rune::Color {
                    r: c.r * 0.97 + mix * 0.03,
                    g: c.g * 0.97 + mix * 0.03,
                    b: c.b * 0.97 + mix * 0.03,
                    a: 1.0,
                }
            };
            let cell_bg = if installed && !disabled { k.c.layer_01 } else { tint(k.c.bg_base) };
            let icon_opacity = if enabled { 1.0 } else { 0.55 };
            // upstream Switch: 36×20 pill, knob 16, accent track when enabled+installed.
            // interactive: installed providers toggle the local disabled list
            // (backend disabledProviders is a known capability gap; persisted in home).
            let (track, knob_x) = if enabled {
                (theme::of(s.dark_theme).accent_orange, 18.0)
            } else {
                (k.c.text_muted.alpha(0.25), 2.0)
            };
            let kind_owned = kind.to_string();
            let mut switch = el().key(format!("ob-sw-{kind}"))
                .size(36.0, 20.0)
                .radius(9999.0)
                .fill(track)
                .child(
                    el().key(format!("ob-sw-knob-{kind}"))
                        .pin(Some(knob_x), Some(2.0), None, None)
                        .size(16.0, 16.0)
                        .radius(9999.0)
                        .fill(theme::c("#ffffff")),
                );
            if installed {
                switch = switch
                    .role("switch")
                    .on_press(move |s: &mut ShellState| {
                        if let Some(pos) = s.disabled_providers.iter().position(|p| *p == kind_owned) {
                            s.disabled_providers.remove(pos);
                        } else {
                            s.disabled_providers.push(kind_owned.clone());
                        }
                        crate::save_disabled_providers(&s.disabled_providers);
                    });
            }
            let mut bottom = col().key(format!("ob-cell-bottom-{kind}")).gap(4.0)
                .child(
                    text(name.to_string())
                        .font(rune::TextStyle::new(14.0, 400.0).lh(21.0))
                        .color(if enabled { k.c.text_base } else { k.c.text_muted }),
                )
                .child(
                    row().key(format!("ob-cell-status-{kind}")).gap(6.0).items_center()
                        .child(el().key(format!("ob-cell-dot-{kind}")).size(6.0, 6.0).radius(9999.0).fill(dot).into())
                        .child(text(state_label).font(type_::UI_SM).color(k.c.text_muted)),
                );
            if !installed {
                bottom = bottom.child(
                    row().key(format!("ob-cell-setup-{kind}")).gap(2.0).items_center()
                        .child(text("Set up").font(type_::UI_SM).color(theme::c("#317CFF")))
                        .child(text("›").font(type_::UI_SM).color(theme::c("#317CFF"))),
                );
            }
            grid_row = grid_row.child(
                col().key(format!("ob-cell-{kind}"))
                    .w(cell_w)
                    .h(176.0)
                    .px(24.0).py(24.0)
                    .justify_between()
                    .fill(cell_bg)
                    .border_sides([0.0, if col_idx + 1 == chunk.len() && row_idx == 1 { 0.0 } else { 1.0 }, 1.0, 0.0], k.c.border_base)
                    .child(
                        row().key(format!("ob-cell-top-{kind}"))
                            .w_full()
                            .justify_between()
                            .items_start()
                            .child(
                                el().key(format!("ob-cell-icon-{kind}"))
                                    .size(28.0, 28.0)
                                    .opacity(icon_opacity)
                                    .child(rune::icon(icon, 28.0).color(k.c.text_base)),
                            )
                            .child(switch),
                    )
                    .child(bottom),
            );
        }
        rows_vec.push(grid_row.into());
    }
    let mut grid = col().key("ob-ag-grid").w_full().justify_start();
    for r in rows_vec {
        grid = grid.child(r);
    }
    wrap = wrap.child(grid);
    wrap.into()
}

/// tasks stage: task list card + diff card + browser-check card on a 1000×400 canvas.
fn tasks_stage(k: &Kit) -> El {
    // upstream TasksIllustration on its fixed 1000×400 canvas: the browser check behind
    // (x575 y0), the task list (x0 y45) and the finished diff in front (x310 y78).
    let card = |key: &str, inner: El| -> El {
        col().key(key.to_string())
            .radius(14.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base)
            .shadow(24.0, 48.0, theme::c("#000000").alpha(0.35))
            .child(inner)
            .into()
    };
    let dots = |key: &str| -> El {
        row().key(key.to_string())
            .gap(6.0)
            .child(el().key(format!("{key}-1")).size(10.0, 10.0).radius(9999.0).fill(theme::c("#ff5f57")).into())
            .child(el().key(format!("{key}-2")).size(10.0, 10.0).radius(9999.0).fill(theme::c("#febc2e")).into())
            .child(el().key(format!("{key}-3")).size(10.0, 10.0).radius(9999.0).fill(theme::c("#28c840")).into())
            .into()
    };
    let success = theme::c("#00a240");
    let warning = theme::c("#d97706");
    let destructive = theme::c("#dc2626");

    let mut c = canvas("ob-tasks", 1000.0, 400.0);

    // --- browser check, behind the diff ---
    let browser_inner = col().key("ob-browser-inner")
        .child(
            row().key("ob-browser-head")
                .w_full()
                .px(12.0)
                .py(8.0)
                .gap(12.0)
                .items_center()
                .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_base)
                .child(
                row().key("ob-browser-dots")
                    .gap(6.0)
                    .child(el().key("ob-bdot-1").size(10.0, 10.0).radius(9999.0).fill(k.c.text_muted.alpha(0.35)).into())
                    .child(el().key("ob-bdot-2").size(10.0, 10.0).radius(9999.0).fill(k.c.text_muted.alpha(0.35)).into())
                    .child(el().key("ob-bdot-3").size(10.0, 10.0).radius(9999.0).fill(k.c.text_muted.alpha(0.35)).into()),
            )
                .child(
                    el().key("ob-browser-url")
                        .grow(1.0)
                        .h(24.0)
                        .px(10.0)
                        .radius(6.0)
                        .fill(k.c.text_base.alpha(0.05))
                        .center()
                        .child(text("localhost:3000/login").font(type_::UI_XS.mono()).color(k.c.text_muted)),
                ),
        )
        .child(
            col().key("ob-browser-form")
                .w_full()
                .h(290.0 - 41.0)
                .center()
                .gap(10.0)
                .child(el().key("ob-browser-logo").size(28.0, 28.0).radius(8.0).fill(k.c.text_base).into())
                .child(el().key("ob-browser-in1").size(160.0, 28.0).radius(6.0).border(1.0, k.c.border_base).into())
                .child(el().key("ob-browser-in2").size(160.0, 28.0).radius(6.0).border(1.0, k.c.border_base).into())
                .child(el().key("ob-browser-btn").size(160.0, 28.0).radius(6.0).fill(k.c.text_base).into()),
        );
    let browser_card = card("ob-browser", browser_inner.into());
    c = c.child(rise(positioned("ob-browser-pos", 575.0, 0.0, 420.0, browser_card), 320));
    // floating check pill on the browser card
    c = c.child(
        el().key("ob-browser-pill")
            .pin(Some(575.0 + 420.0 - 16.0 - 85.0), Some(290.0 - 64.0 - 24.0), None, None)
            .h(24.0)
            .px(10.0)
            .radius(9999.0)
            .fill(live_color())
            .shadow(6.0, 16.0, live_color().alpha(0.8))
            .center()
            .child(
                row().key("ob-browser-pillrow").gap(5.0).items_center()
                    .child(text("✓").font(type_::UI_XS).color(theme::c("#ffffff")))
                    .child(text("Login works").font(type_::UI_XS).color(theme::c("#ffffff"))),
            ),
    );

    // --- task list ---
    let tasks: [(&str, &str, &str, &str); 4] = [
        ("Fix auth redirect loop", "Claude Code", "fix-auth", "ready"),
        ("Add rate-limit retry", "Codex", "rate-limit", "2m"),
        ("Migrate to Postgres 17", "Cursor", "pg17", "6m"),
        ("Seed staging data", "OpenCode", "seed", "ask"),
    ];
    let mut rows = col().key("ob-tasks-rows").w_full().px(12.0).py(12.0).gap(4.0);
    rows = rows.child(
        row().key("ob-tasks-head").w_full().px(4.0).pb(8.0).gap(12.0).items_center()
            .child(dots("ob-tasks-dots"))
            .child(text("synara-web · 4 running").font(type_::UI_SM).color(k.c.text_muted)),
    );
    for (i, (title, agent, branch, status)) in tasks.iter().enumerate() {
        let (mark, status_color) = match *status {
            "ready" => ("✓", success),
            "ask" => ("⚠", warning),
            _ => ("◌", k.c.text_muted),
        };
        let mark_color = match *status {
            "ready" => success,
            "ask" => warning,
            _ => live_color(),
        };
        let status_label = match *status {
            "ready" => "Ready",
            "ask" => "Ask",
            other => other,
        };
        rows = rows.child(
            row().key(format!("ob-task-{i}"))
                .w_full()
                .px(8.0)
                .py(8.0)
                .gap(10.0)
                .items_center()
                .radius(8.0)
                .fill(if i == 0 { k.c.text_base.alpha(0.05) } else { Color::TRANSPARENT })
                .child(text(mark).font(type_::BODY).color(mark_color))
                .child(
                    col().key(format!("ob-task-text-{i}")).grow(1.0).gap(2.0)
                        .child(text(title.to_string()).font(type_::BODY).color(k.c.text_base))
                        .child(
                            row().key(format!("ob-task-sub-{i}")).gap(4.0).items_center()
                                .child({
                                    let kind = PROVIDERS.iter().find(|(_, n)| n == agent).map(|(knd, _)| *knd).unwrap_or("codex");
                                    let ic = crate::provider_icons::named(kind).unwrap_or(crate::provider_icons::PI_CODEX);
                                    rune::icon(ic, 10.0).color(k.c.text_muted).into()
                                })
                                .child(text(format!("{agent} · {branch}")).font(type_::UI_XS.mono()).color(k.c.text_muted)),
                        ),
                )
                .child(text(status_label).font(type_::UI_XS.mono()).color(status_color)),
        );
    }
    let list_card = card("ob-tasks-list", rows.into());
    c = c.child(rise(positioned("ob-tasks-list-pos", 0.0, 45.0, 300.0, list_card), 80));

    // --- diff of the finished task ---
    let diff_lines: [(&str, &str); 6] = [
        ("ctx", "const params = new URL(req.url).searchParams"),
        ("del", "if (params.get(\"state\") !== session.state) {"),
        ("add", "const state = decodeURIComponent(params.get(\"state\"))"),
        ("add", "if (state !== session.state) {"),
        ("ctx", "  return redirect(\"/login?error=state\")"),
        ("ctx", "}"),
    ];
    let mut diff_body = col().key("ob-diff-lines").w_full().py(8.0);
    for (i, (kind, line)) in diff_lines.iter().enumerate() {
        let (prefix, fg, bg) = match *kind {
            "del" => ("- ", destructive, destructive.alpha(0.08)),
            "add" => ("+ ", success, success.alpha(0.08)),
            _ => ("  ", k.c.text_muted, Color::TRANSPARENT),
        };
        diff_body = diff_body.child(
            el().key(format!("ob-diff-line-{i}"))
                .w_full()
                .px(16.0)
                .py(2.0)
                .fill(bg)
                .child(text(format!("{prefix}{line}")).font(type_::UI_XS.mono()).color(fg)),
        );
    }
    let diff_inner = col().key("ob-diff-inner")
        .child(
            row().key("ob-diff-head")
                .w_full()
                .px(16.0)
                .py(12.0)
                .items_center()
                .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_base)
                .child(text("src/auth/callback.ts").font(type_::UI_SM.mono()).color(k.c.text_base))
                .child(el().key("ob-diff-sp").grow(1.0))
                .child(
                    row().key("ob-diff-counts").gap(4.0)
                        .child(text("+18").font(type_::UI_XS.mono()).color(success))
                        .child(text("−7").font(type_::UI_XS.mono()).color(destructive)),
                ),
        )
        .child(diff_body)
        .child(
            row().key("ob-diff-foot")
                .w_full()
                .px(16.0)
                .py(10.0)
                .items_center()
                .border_sides([1.0, 0.0, 0.0, 0.0], k.c.border_base)
                .child(text("24 tests passed").font(type_::UI_SM).color(k.c.text_muted))
                .child(el().key("ob-diff-foot-sp").grow(1.0))
                .child(
                    el().key("ob-diff-openpr")
                        .h(28.0)
                        .px(12.0)
                        .center()
                        .radius(8.0)
                        .fill(k.c.text_base)
                        .child(text("Open PR").font(type_::UI_SM).color(k.c.bg_base)),
                ),
        );
    let diff_card = card("ob-diff", diff_inner.into());
    c = c.child(rise(positioned("ob-diff-pos", 310.0, 78.0, 440.0, diff_card), 200));

    col().key("ob-tasks-wrap").center().child(c).into()
}

fn pocket_stage(k: &Kit) -> El {
    // upstream PocketIllustration on its 1000×480 canvas: the approval card as it appears
    // on this computer (x20 y150 w460), the dashed live link carrying it out, the "remote"
    // pill, and the iPhone with the notification banner.
    let warning = theme::c("#d97706");

    let mut c = canvas("ob-pocket", 1000.0, 480.0);

    // computer approval card
    let approval = col().key("ob-pocket-cardinner")
        .child(
            row().key("ob-pocket-head")
                .w_full()
                .px(16.0)
                .py(12.0)
                .gap(12.0)
                .items_center()
                .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_base)
                .child(
                    row().key("ob-pocket-dots").gap(6.0)
                        .child(el().key("ob-pocket-d1").size(10.0, 10.0).radius(9999.0).fill(theme::c("#ff5f57")).into())
                        .child(el().key("ob-pocket-d2").size(10.0, 10.0).radius(9999.0).fill(theme::c("#febc2e")).into())
                        .child(el().key("ob-pocket-d3").size(10.0, 10.0).radius(9999.0).fill(theme::c("#28c840")).into()),
                )
                .child(text("Seed staging data").font(type_::BODY).color(k.c.text_base))
                .child(
                    row().key("ob-pocket-prov").gap(4.0).items_center()
                        .child(rune::icon(crate::provider_icons::PI_OPENCODE, 12.0).color(k.c.text_muted))
                        .child(text("OpenCode").font(type_::UI_XS.mono()).color(k.c.text_muted)),
                ),
        )
        .child(
            col().key("ob-pocket-body")
                .w_full()
                .px(16.0).py(16.0)
                .gap(12.0)
                .child(
                    text("Schema is ready. I need to run the migration against staging before seeding.")
                        .font(type_::BODY)
                        .color(k.c.text_base)
                        .wrap(),
                )
                .child(
                    col().key("ob-pocket-approval")
                        .w_full()
                        .radius(12.0)
                        .border(1.0, warning.alpha(0.25))
                        .fill(warning.alpha(0.06))
                        .px(14.0)
                        .py(14.0)
                        .gap(10.0)
                        .child(text("Approval needed").font(type_::LABEL_MEDIUM).color(warning))
                        .child(text("$ bun run db:migrate --env staging").font(type_::UI_SM.mono()).color(k.c.text_base))
                        .child(
                            row().key("ob-pocket-actions").gap(8.0)
                                .child(
                                    el().key("ob-pocket-approve").h(28.0).px(12.0).center().radius(8.0).fill(k.c.text_base)
                                        .child(text("Approve").font(type_::UI_SM).color(k.c.bg_base)),
                                )
                                .child(
                                    el().key("ob-pocket-deny").h(28.0).px(12.0).center().radius(8.0).border(1.0, k.c.border_base)
                                        .child(text("Deny").font(type_::UI_SM).color(k.c.text_base)),
                                ),
                        ),
                ),
        );
    let card = col().key("ob-pocket-card")
        .radius(14.0)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base)
        .shadow(24.0, 48.0, theme::c("#000000").alpha(0.35))
        .child(approval);
    c = c.child(rise(positioned("ob-pocket-card-pos", 20.0, 150.0, 460.0, card.into()), 80));

    // dashed live link (x480 y280, 140px) + packet at rest
    {
        let mut holder = el().key("ob-pocket-link")
            .pin(Some(480.0), Some(280.0), None, None)
            .size(140.0, 2.0);
        let mut d = 0.0f32;
        let mut i = 0;
        while d + 3.0 < 140.0 {
            holder = holder.child(
                el().key(format!("ob-pocket-link-d{i}"))
                    .pin(Some(d), Some(0.5), None, None)
                    .size(3.0, 1.0)
                    .fill(live_color().alpha(0.5)),
            );
            d += 7.0;
            i += 1;
        }
        c = c.child(holder);
        c = c.child(
            el().key("ob-pocket-packet")
                .pin(Some(480.0), Some(278.0), None, None)
                .size(6.0, 6.0)
                .radius(9999.0)
                .fill(live_color())
                .looping(packet_loop(134.0, 0.0, 0)),
        );
    }

    // "remote" pill
    c = c.child(
        rise(el().key("ob-pocket-remote")
            .pin(Some(492.0), Some(268.0), None, None)
            .h(24.0)
            .px(10.0)
            .radius(9999.0)
            .fill(k.c.bg_base)
            .border(1.0, live_color().alpha(0.4))
            .center()
            .child(text("remote").font(type_::UI_XS.mono()).color(live_color())),
            560),
    );

    // iPhone at scale 0.8 with the iOS inbox look: dark screen, notification banner on top.
    let phone_w = 340.0f32;
    let phone_h = 700.0f32;
    let screen = col().key("ob-pocket-screen")
        .w(phone_w - 20.0)
        .h(phone_h - 20.0)
        .radius(40.0)
        .fill(theme::c("#121212"))
        .child(
            row().key("ob-pocket-statusbar")
                .w_full()
                .px(24.0)
                .pt(14.0)
                .child(text("9:41").font(rune::TextStyle::new(12.0, 600.0)).color(theme::c("#ffffff"))),
        )
        .child(
            col().key("ob-pocket-inbox")
                .w_full()
                .px(16.0)
                .pt(16.0)
                .gap(12.0)
                .child(
                    // notification banner: Seed staging data needs you / OpenCode wants to
                    // run a migration. Approve?
                    col().key("ob-pocket-banner")
                        .w_full()
                        .radius(20.0)
                        .fill(theme::c("#2c2c2e"))
                        .px(14.0)
                        .py(12.0)
                        .gap(4.0)
                        .child(
                            row().key("ob-pocket-bannerhead").gap(6.0).items_center()
                                .child(text("SYNARA").font(rune::TextStyle::new(9.0, 600.0).tracking(0.5)).color(theme::c("#ffffff").alpha(0.6))),
                        )
                        .child(text("Seed staging data needs you").font(rune::TextStyle::new(13.0, 600.0)).color(theme::c("#ffffff")))
                        .child(text("OpenCode wants to run a migration. Approve?").font(rune::TextStyle::new(11.0, 400.0)).color(theme::c("#ffffff").alpha(0.7)))
                        .child(
                            row().key("ob-pocket-banneractions").gap(8.0).pt(6.0)
                                .child(
                                    el().key("ob-pocket-bapprove").h(26.0).px(12.0).center().radius(9999.0).fill(live_color())
                                        .child(text("Approve").font(rune::TextStyle::new(10.0, 500.0)).color(theme::c("#ffffff"))),
                                )
                                .child(
                                    el().key("ob-pocket-bdeny").h(26.0).px(12.0).center().radius(9999.0).fill(theme::c("#ffffff").alpha(0.12))
                                        .child(text("Deny").font(rune::TextStyle::new(10.0, 500.0)).color(theme::c("#ffffff"))),
                                ),
                        ),
                ),
        );
    let phone = el().key("ob-pocket-phone")
        .pin(Some(640.0), Some(40.0), None, None)
        .size(phone_w, phone_h)
        .radius(52.0)
        .fill(theme::c("#1c1c1e"))
        .border(1.0, k.c.border_base)
        .shadow(24.0, 48.0, theme::c("#000000").alpha(0.35))
        .center()
        .child(screen);
    c = c.child(rise(phone, 380));

    col().key("ob-pocket-wrap").center().child(c).into()
}


/// upstream ImportStep stage: source tiles grid + recommended projects card +
/// the "you can also do this later" footnote, in a max-w-880 column.
fn import_stage(s: &ShellState, k: &Kit) -> El {
    let searching = s.import_scan == "idle" || s.import_scan == "scanning";
    let mut wrap = col().key("ob-import")
        .w(880.0)
        .gap(16.0)
        .px(32.0)
        .pt(40.0)
        .pb(40.0);
    if searching {
        // three skeleton tiles h104 rounded-14
        let mut tiles = row().key("ob-import-skel").w_full().gap(12.0);
        for i in 0..3 {
            tiles = tiles.child(
                el().key(format!("ob-import-skel-{i}"))
                    .grow(1.0)
                    .h(104.0)
                    .radius(14.0)
                    .fill(k.c.layer_01)
                    .border(1.0, k.c.border_base),
            );
        }
        return wrap.child(tiles).into();
    }

    // source tiles: auto-fit min 200px — the shell shows them in one row
    if !s.import_sources.is_empty() {
        let mut tiles = row().key("ob-import-sources").w_full().gap(12.0);
        for (i, (_id, provider, label, count, home)) in s.import_sources.iter().enumerate() {
            let conv = if *count == 1 { "1 conversation".to_string() } else { format!("{count} conversations") };
            let _ = home;
            tiles = tiles.child(
                col().key(format!("ob-import-src-{i}"))
                    .grow(1.0)
                    .min_w(0.0)
                    .gap(6.0)
                    .px(16.0)
                    .py(16.0)
                    .radius(14.0)
                    .fill(k.c.layer_01)
                    .border(1.0, k.c.border_base)
                    .child(
                        row().key(format!("ob-import-src-h-{i}"))
                            .gap(8.0)
                            .items_center()
                            .child(crate::provider_icons::named(provider).map(|ic| rune::icon(ic, 14.0).color(k.c.text_muted)).unwrap_or_else(|| el().key("x").into()))
                            .child(text(label.clone()).font(type_::UI_SM).color(k.c.text_muted).truncate()),
                    )
                    .child(text(conv).font(type_::LABEL_MEDIUM).color(k.c.text_base))
                    .child(text(home.clone()).font(type_::UI_SM).color(k.c.text_muted).truncate()),
            );
        }
        wrap = wrap.child(tiles);
    }

    // recommended projects card: checkbox glyph + title w176 + root + count
    let recommended: Vec<&(String, String, String, i64, bool)> = s.import_projects.iter().filter(|p| p.4).collect();
    let older = s.import_projects.iter().filter(|p| !p.4).count();
    if !recommended.is_empty() {
        let mut card = col().key("ob-import-recent")
            .w_full()
            .px(8.0)
            .py(8.0)
            .radius(14.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base);
        for (i, (_key, title, root, count, _rec)) in recommended.iter().take(4).enumerate() {
            card = card.child(
                row().key(format!("ob-import-p-{i}"))
                    .w_full()
                    .gap(12.0)
                    .px(12.0)
                    .py(10.0)
                    .items_center()
                    .child(
                        el().key(format!("ob-import-cb-{i}"))
                            .size(16.0, 16.0)
                            .radius(4.0)
                            .fill(k.c.text_base)
                            .center()
                            .child(rune::icon(&ICON_CHECK, 10.0).color(k.c.bg_base)),
                    )
                    .child(el().key(format!("ob-import-pt-{i}")).w(176.0).child(
                        text(title.clone()).font(type_::LABEL_MEDIUM).color(k.c.text_base).truncate(),
                    ))
                    .child(el().key(format!("ob-import-pr-{i}")).grow(1.0).min_w(0.0).child(
                        text(root.clone()).font(type_::UI_SM).color(k.c.text_muted).truncate(),
                    ))
                    .child(text(format!("{count}")).font(type_::UI_SM).color(k.c.text_muted)),
            );
        }
        // preview note: "N more active in the last 30 days · M older, not selected"
        let remaining = recommended.len().saturating_sub(4);
        let mut parts: Vec<String> = Vec::new();
        if remaining > 0 {
            parts.push(format!("{remaining} more active in the last 30 days"));
        }
        if older > 0 {
            parts.push(format!("{older} older, not selected"));
        }
        if !parts.is_empty() {
            card = card.child(
                el().key("ob-import-note").pl(40.0).pr(12.0).pt(4.0).pb(8.0).child(
                    text(parts.join(" · ")).font(type_::UI_SM).color(k.c.text_muted),
                ),
            );
        }
        wrap = wrap.child(card);
    } else {
        wrap = wrap.child(
            text(if s.import_projects.len() == 1 {
                "No project was active in the last 30 days. Choose whether to bring in the older one.".to_string()
            } else {
                format!("No project was active in the last 30 days. Choose which of the {} older ones to bring in.", s.import_projects.len())
            })
                .font(type_::BODY)
                .color(k.c.text_muted),
        );
    }

    wrap = wrap.child(
        text("You can also do this later: open the command palette and choose Import projects.")
            .font(type_::UI_SM)
            .color(k.c.text_muted),
    );
    wrap.into()
}

fn account_stage(s: &ShellState, k: &Kit) -> El {
    let signed_in = !s.account_state.is_empty() && s.account_state != "signed-out";
    let mut c = col().key("ob-account").w(420.0).gap(12.0).center();
    if signed_in {
        c = c.child(
            row().key("ob-acc-chip").h(36.0).px(16.0).gap(8.0).items_center().radius(9999.0)
                .fill(theme::c("#16a34a").alpha(0.08))
                .border(1.0, theme::c("#16a34a").alpha(0.3))
                .child(el().key("ob-acc-dot").size(6.0, 6.0).radius(9999.0).fill(theme::c("#16a34a")).into())
                .child(text("Signed in").font(type_::BODY).color(theme::c("#16a34a"))),
        );
        return c.into();
    }
    // upstream SignInPanel: one capsule per SSO provider, a waiting state while the
    // browser round-trip runs, and the attempt's error below.
    if s.sso_busy {
        c = c.child(
            row().key("ob-acc-wait").h(40.0).px(16.0).gap(8.0).items_center().radius(9999.0)
                .fill(live_color().alpha(0.08))
                .border(1.0, live_color().alpha(0.3))
                .child(el().key("ob-acc-wait-dot").size(6.0, 6.0).radius(9999.0).fill(live_color()).into())
                .child(text("Waiting for the browser…").font(type_::BODY).color(live_color())),
        );
        return c.into();
    }
    let mut providers = col().key("ob-acc-providers").w(280.0).gap(8.0).center();
    for (id, label) in [("google", "Continue with Google"), ("apple", "Continue with Apple"), ("github", "Continue with GitHub")] {
        let pid = id.to_string();
        providers = providers.child(
            el().key(format!("ob-sso-{id}"))
                .role("button")
                .label(label)
                .w_full()
                .h(40.0)
                .center()
                .radius(9999.0)
                .fill(if id == "google" { k.c.text_base } else { k.c.layer_02 })
                .border(1.0, k.c.border_base)
                .child(text(label).font(type_::LABEL_MEDIUM).color(if id == "google" { k.c.bg_base } else { k.c.text_base }))
                .on_press(move |_s: &mut ShellState| {
                    crate::commands::send(crate::commands::ShellCommand::SignInSso(pid.clone()));
                }),
        );
    }
    c = c.child(providers);
    if !s.sso_error.is_empty() {
        c = c.child(
            text(s.sso_error.clone())
                .wrap()
                .w(360.0)
                .font(type_::UI_SM)
                .color(theme::c("#dc2626")),
        );
    }
    c = c.child(
        text("Links this Mac to your iPhone — your agents, repositories and commands stay local.")
            .wrap()
            .w(380.0)
            .font(type_::UI_SM)
            .color(k.c.text_muted),
    );
    c.into()
}

/// Rasterize the pairing QR the way upstream PairingQrCode draws it: round ink dots
/// (#111111, 0.84 modules wide), rounded finder rings, and a cleared centre square the
/// Synara mark sits on. Transparent background — the white tile is layout's job.
pub fn qr_pixels(link: &str) -> Option<rune::Pixels> {
    use qrcode::{EcLevel, QrCode};
    let qr = QrCode::with_error_correction_level(link.as_bytes(), EcLevel::M).ok()?;
    let size = qr.width() as f32;
    let n = qr.width();
    // 172pt of QR content at 2x retina.
    let img = 344u32;
    let m = img as f32 / size; // pixels per module
    let logo_span = ((size * 0.2).round() as i32) | 1;
    let logo_start = (size - logo_span as f32) / 2.0;
    let in_logo = |x: f32, y: f32| {
        x >= logo_start && x < logo_start + logo_span as f32 && y >= logo_start && y < logo_start + logo_span as f32
    };
    let in_finder = |mx: f32, my: f32| {
        let far = size - 7.0;
        (mx < 7.0 && my < 7.0) || (mx >= far && my < 7.0) || (mx < 7.0 && my >= far)
    };
    // ink coverage test in module coordinates at point (mx, my)
    let ink_at = |mx: f32, my: f32| -> bool {
        // finder rings: rounded rect outline 1 module wide + 3x3 core
        for (fx, fy) in [(0.0f32, 0.0f32), (size - 7.0, 0.0), (0.0, size - 7.0)] {
            // ring: rounded rect x+0.5..x+6.5, rx 1.9, stroke 1 module
            let lx = mx - (fx + 3.5);
            let ly = my - (fy + 3.5);
            let ax = lx.abs() - (3.0 - 1.4); // half-size 3 minus corner r~1.4 (rx 1.9 minus half stroke)
            let ay = ly.abs() - (3.0 - 1.4);
            let qx = ax.max(0.0);
            let qy = ay.max(0.0);
            let d = (qx * qx + qy * qy).sqrt() + ax.max(ay).min(0.0) - 1.4;
            if d.abs() <= 0.5 {
                return true;
            }
            // core 3x3 at offset 2..5, rx 0.9
            if mx >= fx + 2.0 && mx < fx + 5.0 && my >= fy + 2.0 && my < fy + 5.0 {
                return true;
            }
        }
        let x = mx.floor();
        let y = my.floor();
        if x < 0.0 || y < 0.0 || x >= size || y >= size {
            return false;
        }
        if in_finder(x, y) || in_logo(x, y) {
            return false;
        }
        let dark = qr[(x as usize, y as usize)] == qrcode::Color::Dark;
        if !dark {
            return false;
        }
        let cx = x + 0.5;
        let cy = y + 0.5;
        let dx = mx - cx;
        let dy = my - cy;
        dx * dx + dy * dy <= 0.42 * 0.42
    };
    let mut rgba = vec![0u8; (img * img * 4) as usize];
    // supersample 2x2 per output pixel for smooth dots
    for py in 0..img {
        for px in 0..img {
            let mut hits = 0u32;
            for sy in 0..2 {
                for sx in 0..2 {
                    let fx = (px as f32 + 0.25 + sx as f32 * 0.5) / m;
                    let fy = (py as f32 + 0.25 + sy as f32 * 0.5) / m;
                    if ink_at(fx, fy) {
                        hits += 1;
                    }
                }
            }
            if hits > 0 {
                let a = (hits * 64).min(255) as u8;
                let i = ((py * img + px) * 4) as usize;
                rgba[i] = 0x11;
                rgba[i + 1] = 0x11;
                rgba[i + 2] = 0x11;
                rgba[i + 3] = a;
            }
        }
    }
    let _ = n;
    Some(rune::Pixels::from_rgba(img, img, rgba))
}

/// pair stage, ported from upstream PairStep: the faux Settings window card (480px,
/// traffic-light header) with the live single-use QR, the numbered scan steps and the
/// expiry footer, next to the iPhone scanner mock at scale 0.52.
fn pair_stage(s: &ShellState, k: &Kit) -> El {
    let qr_box: El = match s.pair_status.as_str() {
        "joined" => col().key("ob-pair-joined")
            .w_full()
            .py(30.0)
            .gap(8.0)
            .items_center()
            .child(text("✓").font(rune::TextStyle::new(28.0, 500.0)).color(theme::c("#16a34a")))
            .child(text(format!("{} connected", s.pair_joined_names)).font(type_::BODY).color(k.c.text_base))
            .child(text("It can now control this Mac.").font(type_::UI_SM).color(k.c.text_muted))
            .into(),
        "error" => col().key("ob-pair-err")
            .w_full()
            .py(24.0)
            .gap(10.0)
            .items_center()
            .child(text(if s.pair_error.is_empty() { "Could not create a pairing code.".to_string() } else { s.pair_error.clone() }).font(type_::BODY).color(theme::c("#dc2626")))
            .child(
                el().key("ob-pair-retry")
                    .role("button")
                    .label("Try again")
                    .h(28.0)
                    .px(14.0)
                    .center()
                    .radius(9999.0)
                    .border(1.0, k.c.border_base)
                    .child(text("Try again").font(type_::UI_SM).color(k.c.text_base))
                    .on_press(|_s: &mut ShellState| crate::commands::send(crate::commands::ShellCommand::PairNewCode)),
            )
            .into(),
        _ => {
            // QR tile: white rounded tile (radius 22, padding 14, hairline ring) holding
            // the dots, with the ink mark tile centred over the cleared square.
            let mut tile_inner = el().key("ob-pair-qrimg").size(172.0, 172.0);
            if let Some(px) = s.pair_qr.as_ref() {
                tile_inner = tile_inner.pixels_fit(px, rune::SurfaceFit::Fill);
            } else if s.pair_status == "ready" && !s.pair_code.is_empty() {
                // no QR without an account authority — upstream falls back to the short code
                return col().key("ob-pair-shortcode")
                    .w_full()
                    .py(20.0)
                    .items_center()
                    .child(text(s.pair_code.clone()).font(rune::TextStyle::new(30.0, 600.0).mono().tracking(2.0)).color(k.c.text_base))
                    .into();
            } else {
                return row().key("ob-pair-creating")
                    .w_full()
                    .py(24.0)
                    .gap(8.0)
                    .items_center()
                    .justify_center()
                    .child(text("Creating a code…").font(type_::BODY).color(k.c.text_muted))
                    .into();
            }
            let logo_side = 172.0 * 0.16;
            let tile = el().key("ob-pair-tile")
                .radius(22.0)
                .fill(theme::c("#ffffff"))
                .border(1.0, theme::c("#000000").alpha(0.08))
                .px(14.0).py(14.0)
                .child(tile_inner)
                .child(
                    el().key("ob-pair-mark")
                        .pin(Some((200.0 - logo_side) / 2.0 - 14.0), Some((200.0 - logo_side) / 2.0 - 14.0), None, None)
                        .size(logo_side, logo_side)
                        .radius(logo_side * 0.28)
                        .fill(theme::c("#111111"))
                        .center()
                        .child(rune::icon(&crate::logo::SYNARA_LOGO, logo_side * 0.5).color(theme::c("#ffffff"))),
                );
            tile.into()
        }
    };

    let expires_label = if s.pair_status == "ready" && s.pair_expires_ms > 0 {
        let remain = ((s.pair_expires_ms - chrono::Utc::now().timestamp_millis()) / 1000).max(0);
        if remain > 0 {
            format!("Single-use · expires in {}:{:02}", remain / 60, remain % 60)
        } else {
            "Single-use code".to_string()
        }
    } else {
        "Single-use code".to_string()
    };

    let steps = [
        "Open Synara on your iPhone",
        "Point the scanner at this code",
        "Approve it here if asked",
    ];
    let mut ol = col().key("ob-pair-steps").grow(1.0).gap(12.0).pt(8.0);
    for (i, step_text) in steps.iter().enumerate() {
        ol = ol.child(
            row().key(format!("ob-pair-step-{i}"))
                .gap(12.0)
                .child(
                    text(format!("{:02}", i + 1))
                        .font(type_::UI_SM.mono())
                        .color(k.c.text_muted),
                )
                .child(text(step_text.to_string()).font(type_::BODY).color(k.c.text_base).wrap()),
        );
    }
    if s.pair_status == "ready" && !s.pair_code.is_empty() {
        ol = ol.child(
            text(format!("Can't scan? Tap Pair with Code and enter {}", s.pair_code))
                .font(type_::UI_SM)
                .color(k.c.text_muted)
                .wrap()
                .pt(8.0),
        );
    }

    let card = col().key("ob-pair-card")
        .w(480.0)
        .radius(14.0)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base)
        .shadow(24.0, 48.0, theme::c("#000000").alpha(0.35))
        .child(
            row().key("ob-pair-cardhead")
                .w_full()
                .px(16.0)
                .py(12.0)
                .gap(12.0)
                .items_center()
                .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_base)
                .child(
                    row().key("ob-pair-dots").gap(6.0)
                        .child(el().key("ob-pair-d1").size(10.0, 10.0).radius(9999.0).fill(k.c.text_base.alpha(0.15)).into())
                        .child(el().key("ob-pair-d2").size(10.0, 10.0).radius(9999.0).fill(k.c.text_base.alpha(0.15)).into())
                        .child(el().key("ob-pair-d3").size(10.0, 10.0).radius(9999.0).fill(k.c.text_base.alpha(0.15)).into()),
                )
                .child(text("Settings › Connections › Connect a device").font(type_::UI_SM).color(k.c.text_muted)),
        )
        .child(
            if s.pair_status == "joined" {
                col().key("ob-pair-body")
                    .w_full()
                    .px(24.0).py(48.0)
                    .gap(8.0)
                    .items_center()
                    .child(text("✓").font(rune::TextStyle::new(32.0, 400.0)).color(theme::c("#00a240")))
                    .child(
                        text(format!("{} is connected", s.pair_joined_names))
                            .font(rune::TextStyle::new(14.0, 400.0).lh(21.0))
                            .color(k.c.text_base),
                    )
                    .child(text("It can now control this Mac.").font(type_::BODY).color(k.c.text_muted))
                    .into()
            } else {
                row().key("ob-pair-body")
                    .w_full()
                    .px(20.0).py(20.0)
                    .gap(20.0)
                    .child(
                        el().key("ob-pair-qrbox")
                            .size(200.0, 200.0)
                            .center()
                            .child(qr_box),
                    )
                    .child(ol)
                    .into()
            },
        )
        .child(
            row().key("ob-pair-foot")
                .w_full()
                .h(if s.pair_status == "joined" { 0.0 } else { 44.0 })
                .pl(20.0)
                .pr(12.0)
                .items_center()
                .border_sides([1.0, 0.0, 0.0, 0.0], k.c.border_base)
                .child(text(expires_label).font(type_::UI_SM.mono()).color(k.c.text_muted))
                .child(el().key("ob-pair-foot-sp").grow(1.0))
                .child(
                    el().key("ob-pair-refresh")
                        .role("button")
                        .label("New code")
                        .size(28.0, 28.0)
                        .center()
                        .radius(8.0)
                        .child(rune::icon(&ICON_REFRESH, 12.0).color(k.c.text_muted))
                        .on_press(|_s: &mut ShellState| crate::commands::send(crate::commands::ShellCommand::PairNewCode)),
                ),
        );

    // iPhone scanner mock at scale 0.52 (screen 402×874pt → 209×455), always dark like
    // the iOS scanner: radial dark backdrop, back chevron, 130pt viewfinder with the QR
    // inside, scan title/hint, Pair-with-Code pill.
    let phone_w = 209.0f32;
    let phone_h = 455.0f32;
    let mut finder = el().key("ob-scan-finder")
        .size(130.0, 130.0)
        .radius(10.0)
        .border(2.0, theme::c("#ffffff").alpha(0.6))
        .center();
    if let Some(px) = s.pair_qr.as_ref() {
        finder = finder.child(
            el().key("ob-scan-qrtile")
                .radius(10.0)
                .fill(theme::c("#ffffff"))
                .px(6.0)
                .py(6.0)
                .opacity(0.95)
                .child(
                    el().key("ob-scan-qr")
                        .size(88.0, 88.0)
                        .pixels_fit(px, rune::SurfaceFit::Fill),
                ),
        );
    }
    let scanner = col().key("ob-scan-screen")
        .w(phone_w - 12.0)
        .h(phone_h - 12.0)
        .radius(30.0)
        .fill(theme::c("#0a0a0a"))
        .child(
            row().key("ob-scan-statusbar")
                .w_full()
                .px(16.0)
                .pt(8.0)
                .child(text("9:41").font(rune::TextStyle::new(8.0, 600.0)).color(theme::c("#ffffff"))),
        )
        .child(
            row().key("ob-scan-backrow").w_full().px(10.0).pt(4.0).child(
                el().key("ob-scan-back")
                    .size(23.0, 23.0)
                    .radius(9999.0)
                    .fill(theme::c("#ffffff").alpha(0.12))
                    .border(1.0, theme::c("#ffffff").alpha(0.18))
                    .center()
                    .child(text("‹").font(rune::TextStyle::new(12.0, 500.0)).color(theme::c("#ffffff"))),
            ),
        )
        .child(
            col().key("ob-scan-mid")
                .w_full()
                .grow(1.0)
                .center()
                .gap(12.0)
                .pb(20.0)
                .child(finder)
                .child(
                    col().key("ob-scan-texts").center().gap(3.0)
                        .child(text("Scan the Synara QR code").font(rune::TextStyle::new(9.0, 500.0)).color(theme::c("#ffffff")))
                        .child(text("On your Mac: Synara → Settings → Connections").font(rune::TextStyle::new(7.5, 400.0)).color(theme::c("#ffffff").alpha(0.7))),
                ),
        )
        .child(
            row().key("ob-scan-bottomrow").w_full().justify_center().pb(22.0).child(
                row().key("ob-scan-pill")
                    .h(27.0)
                    .px(12.0)
                    .gap(4.0)
                    .items_center()
                    .radius(9999.0)
                    .fill(theme::c("#ffffff").alpha(0.14))
                    .child(text("⌨").font(rune::TextStyle::new(9.0, 400.0)).color(theme::c("#ffffff")))
                    .child(text("Pair with Code").font(rune::TextStyle::new(9.0, 400.0)).color(theme::c("#ffffff"))),
            ),
        );
    let phone = el().key("ob-pair-phone")
        .size(phone_w, phone_h)
        .radius(38.0)
        .fill(theme::c("#1c1c1e"))
        .border(1.0, k.c.border_base)
        .shadow(24.0, 48.0, theme::c("#000000").alpha(0.35))
        .center()
        .child(scanner);

    row().key("ob-pair")
        .center()
        .gap(64.0)
        .px(32.0)
        .py(8.0)
        .child(card)
        .child(phone)
        .into()
}


// tabler check/minus strokes (viewBox 24, stroke 2) used by the receipt rows,
// matching upstream CheckIcon/MinusIcon at size-3.5.
static ICON_CHECK: rune::Icon = rune::Icon {
    name: "check",
    view: 24.0,
    body: r##"<path fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" d="M5 12l5 5l10 -10" />"##,
};
static ICON_REFRESH: rune::Icon = rune::Icon {
    name: "refresh-cw",
    view: 24.0,
    body: r##"<path fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" d="M20 11a8.1 8.1 0 0 0 -15.5 -2m-.5 -4v4h4" /><path fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" d="M4 13a8.1 8.1 0 0 0 15.5 2m.5 4v-4h-4" />"##,
};
static ICON_MINUS: rune::Icon = rune::Icon {
    name: "minus",
    view: 24.0,
    body: r##"<path fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" d="M5 12h14" />"##,
};

fn receipt_card(s: &ShellState, k: &Kit) -> El {
    // upstream Receipt: w320 divide-y rows of h10 px-4 — check/minus, label, value.
    let ready_agents = s.provider_rows.iter().filter(|p| p.installed).count();
    let signed_in = !s.account_state.is_empty() && s.account_state != "signed-out";
    let paired = s.pair_status == "joined";

    let agents_value = if ready_agents > 0 {
        format!("{ready_agents} ready")
    } else {
        "None yet".to_string()
    };
    let rows_data: [(bool, String, String); 3] = [
        (ready_agents > 0, "Agents".to_string(), agents_value),
        (
            signed_in,
            "Account".to_string(),
            if signed_in { "Signed in".to_string() } else { "Not signed in".to_string() },
        ),
        (
            paired,
            "iPhone".to_string(),
            if paired { s.pair_joined_names.clone() } else { "Not connected".to_string() },
        ),
    ];
    let mut list = col().key("ob-receipt")
        .w(320.0)
        .radius(14.0)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base)
        .shadow(24.0, 48.0, theme::c("#000000").alpha(0.35));
    for (done, label, value) in rows_data {
        let icon_color = if done { theme::c("#00a240") } else { k.c.text_muted };
        list = list.child(
            row().key(format!("ob-receipt-{label}"))
                .w_full()
                .h(40.0)
                .px(16.0)
                .gap(12.0)
                .items_center()
                .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_base)
                .child(
                    rune::icon(if done { &ICON_CHECK } else { &ICON_MINUS }, 14.0).color(icon_color),
                )
                .child(text(label.clone()).font(type_::BODY).color(k.c.text_base))
                .child(el().key(format!("ob-receipt-sp-{label}")).grow(1.0))
                .child(text(value).font(type_::UI_SM).color(k.c.text_muted)),
        );
    }
    list.into()
}

fn ready_stage(s: &ShellState, k: &Kit) -> El {
    // upstream ReadyStep stage: only the provider ring, centered — the receipt card
    // lives in the hero aside, not here.
    row().key("ob-ready")
        .center()
        .child(provider_ring(s, k))
        .into()
}
