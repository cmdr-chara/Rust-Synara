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

const PROVIDERS: [(&str, &str); 7] = [
    ("codex", "Codex"),
    ("claudeAgent", "Claude Code"),
    ("cursor", "Cursor"),
    ("antigravity", "Antigravity"),
    ("grok", "Grok"),
    ("droid", "Droid"),
    ("opencode", "OpenCode"),
];

fn live_color() -> Color {
    theme::c(LIVE)
}

/// Step order upstream; import is omitted (no connected codex/claude scan on the rust
/// backend yet) — the reference drops it in exactly that case too.
fn steps_for(s: &ShellState) -> Vec<&'static str> {
    let signed_in = !s.account_state.is_empty() && s.account_state != "signed-out";
    let mut steps = vec!["welcome", "agents", "tasks", "pocket"];
    if !signed_in {
        steps.push("account");
    } else {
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
    let number = format!("{:02}", idx + 1);
    let total = format!("{:02}", steps.len());
    let cur = steps[idx];

    let bg = k.c.bg_base;
    let frame = col().key("onboarding")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .size(win_w, win_h)
        .fill(bg)
        .child({
            match ascii_backdrop_pixels(s.dark_theme) {
                Some(px) => {
                    // upstream OnboardingAsciiBackdrop: width max(100%, 1600px), aspect-video,
                    // bottom-anchored, horizontally centered.
                    let w = win_w.max(1600.0);
                    let h = w * 9.0 / 16.0;
                    let x = (win_w - w) / 2.0;
                    el().key("ob-ascii")
                        .pin(Some(x), None, None, Some(0.0))
                        .size(w, h)
                        .pixels_fit(&px, rune::SurfaceFit::Fill)
                        .opacity(if s.dark_theme { 0.85 } else { 1.0 })
                        .into()
                }
                None => {
                    eprintln!("[onboarding] ascii backdrop composite failed");
                    el().key("ob-ascii").into()
                }
            }
        })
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
                .child(rune::icon(&crate::logo::SYNARA_LOGO, 22.0).color(k.c.text_base))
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
        .gap(16.0)
        .border_sides([0.0, 1.0, 0.0, 1.0], k.c.border_base);
    let hero = if show_number {
        hero.child(
            text(number.to_string())
                .font(rune::TextStyle::new(20.0, 400.0).lh(28.0).features("'tnum' 1"))
                .color(tertiary),
        )
    } else {
        hero
    };
    let hero = hero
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
            el().key("ob-desc-wrap").w(640.0_f32.min(col_w - 64.0)).child(
                text(description)
                    .wrap()
                    .font(rune::TextStyle::new(14.0, 400.0).lh(22.75))
                    .color(k.c.text_muted),
            ),
        )
        .child(actions_row(s, k, step));

    let stage_content = stage(s, k, step);

    col().key("ob-screen")
        .grow(1.0)
        .w_full()
        .min_h(0.0)
        .items_center()
        .child(hero)
        .child(el().key("ob-hairline").w_full().h(1.0).fill(k.c.text_base.alpha(0.08)))
        .child(
            col().key("ob-stage")
                .grow(1.0)
                .w(col_w)
                .min_h(0.0)
                .border_sides([0.0, 1.0, 0.0, 1.0], k.c.border_base)
                .center()
                .child(stage_content),
        )
        .into()
}

fn copy_for(s: &ShellState, step: &str) -> (String, String, String) {
    let names: Vec<&str> = PROVIDERS.iter().take(3).map(|p| p.1).collect();
    let more = PROVIDERS.len() - 3;
    let agent_list = format!("{}, {} and {} more", names[0], names[1], more + 1);
    let _ = s;
    match step {
        "welcome" => (
            "Meet Synara,".to_string(),
            "every agent in one workspace".to_string(),
            format!("{agent_list}, side by side on your Mac and on your phone."),
        ),
        "agents" => (
            "Bring your agents.".to_string(),
            "Set up the ones you use".to_string(),
            "Synara runs the agents installed here, each with its own login, models and limits. Sign in to any that need it, or set up the rest later from Settings.".to_string(),
        ),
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
        .h(40.0)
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
            .font(type_::LABEL_MEDIUM)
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
    let _ = s;
    let mut r = row().key("ob-actions").pt(6.0).gap(8.0).items_center();
    if step != "welcome" {
        r = r.child(
            capsule_button("ob-back", "Back", false, false, k)
                .on_press(|s: &mut ShellState| go_back(s)),
        );
    }
    let (label, primary_action): (&str, fn(&mut ShellState)) = match step {
        "welcome" => ("Get started", |s| go_next(s)),
        "ready" => ("Explore first", |s| finish(s)),
        "account" => ("Continue", |s| go_next(s)),
        "pair" => ("Later", |s| go_next(s)),
        _ => ("Continue", |s| go_next(s)),
    };
    let show_hint = true;
    r = r.child(
        capsule_button("ob-primary", label, true, show_hint, k)
            .on_press(move |s: &mut ShellState| primary_action(s)),
    );
    r.into()
}

// ---------------------------------------------------------------------------
// stages
// ---------------------------------------------------------------------------

fn stage(s: &ShellState, k: &Kit, step: &str) -> El {
    match step {
        "welcome" => provider_ring(s, k),
        "agents" => agents_stage(s, k),
        "tasks" => tasks_stage(k),
        "pocket" => pocket_stage(k),
        "account" => account_stage(s, k),
        "pair" => pair_stage(s, k),
        _ => ready_stage(s, k),
    }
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

fn provider_ring(s: &ShellState, k: &Kit) -> El {
    let center = CANVAS / 2.0;
    let count = PROVIDERS.len() as f32;
    let mut c = canvas("ob-ring", CANVAS, CANVAS);
    // guide circles: r118, r190 at 12% opacity, outer dashed r250 at 16%
    for (i, r) in [118.0_f32, RING_RADIUS].iter().enumerate() {
        c = c.child(ring_circle(&format!("ob-ring-guide-{i}"), *r, center, k.c.text_base.alpha(0.12), 1.0));
    }
    c = c.child(ring_circle("ob-ring-outer", 250.0, center, k.c.text_base.alpha(0.16), 1.0));

    let signed_in = !s.account_state.is_empty() && s.account_state != "signed-out";
    let _ = signed_in;

    for (index, (kind, _name)) in PROVIDERS.iter().enumerate() {
        let angle = (-90.0f32 + (index as f32) * 360.0 / count).to_radians();
        let (cos, sin) = (angle.cos(), angle.sin());
        let x = center + RING_RADIUS * cos;
        let y = center + RING_RADIUS * sin;
        // dashed link for every provider (static frame: none live until detection runs)
        c = c.child(line_el(
            &format!("ob-link-{kind}"),
            center,
            center,
            x,
            y,
            1.5,
            k.c.text_base.alpha(0.18),
        ));
    }
    // tiles
    for (index, (kind, name)) in PROVIDERS.iter().enumerate() {
        let angle = (-90.0f32 + (index as f32) * 360.0 / count).to_radians();
        let x = center + RING_RADIUS * angle.cos();
        let y = center + RING_RADIUS * angle.sin();
        let icon = crate::provider_icons::named(kind).unwrap_or(crate::provider_icons::PI_CODEX);
        let tile = el().key(format!("ob-tile-{kind}"))
            .size(TILE, TILE)
            .radius(18.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base)
            .center()
            .child(
                col().key(format!("ob-tile-col-{kind}"))
                    .gap(4.0)
                    .center()
                    .child(rune::icon(icon, 26.0).color(k.c.text_base))
                    .child(text(name.to_string()).font(rune::TextStyle::new(9.0, 500.0)).color(k.c.text_muted)),
            );
        c = c.child(positioned(&format!("ob-tile-pos-{kind}"), x - TILE / 2.0, y - TILE / 2.0, TILE, tile.into()));
        let _ = index;
    }
    // core: app icon in a large rounded card
    let core = el().key("ob-core")
        .size(CORE, CORE)
        .radius(42.0)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base)
        .center()
        .child(rune::icon(&crate::logo::SYNARA_LOGO, 72.0).color(k.c.text_base));
    c = c.child(positioned("ob-core-pos", center - CORE / 2.0, center - CORE / 2.0, CORE, core.into()));
    c.into()
}

/// agents stage, ported from upstream ProvidersStep: a summary hairline row with the
/// connected/needs-sign-in/not-installed counts, then one full-width row per provider
/// with the detection status chip.
fn agents_stage(s: &ShellState, k: &Kit) -> El {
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

    let mut wrap = col().key("ob-agents").w_full().grow(1.0);
    wrap = wrap.child(
        row().key("ob-agents-summary")
            .w_full()
            .h(44.0)
            .px(32.0)
            .items_center()
            .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_base)
            .child(text(summary).font(type_::BODY).color(k.c.text_muted)),
    );
    for (kind, name) in PROVIDERS.iter() {
        let st = state_of(kind);
        let (state_label, dot) = if st == "connected" {
            ("Connected", live_color())
        } else {
            ("Not installed", k.c.text_muted.alpha(0.4))
        };
        let icon = crate::provider_icons::named(kind).unwrap_or(crate::provider_icons::PI_CODEX);
        wrap = wrap.child(
            row().key(format!("ob-agent-{kind}"))
                .w_full()
                .px(32.0)
                .py(10.0)
                .gap(14.0)
                .items_center()
                .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_base)
                .child(
                    el().key(format!("ob-agent-icbox-{kind}"))
                        .size(32.0, 32.0)
                        .radius(8.0)
                        .fill(k.c.layer_01)
                        .border(1.0, k.c.border_base)
                        .center()
                        .child(rune::icon(icon, 17.0).color(k.c.text_base)),
                )
                .child(
                    col().key(format!("ob-agent-text-{kind}")).grow(1.0).gap(2.0)
                        .child(text(name.to_string()).font(type_::LABEL_MEDIUM).color(k.c.text_base))
                        .child(text("Sign in and limits live in the provider's own CLI").font(type_::UI_XS).color(k.c.text_faint)),
                )
                .child(
                    row().key(format!("ob-agent-status-{kind}")).gap(6.0).items_center()
                        .child(el().key(format!("ob-agent-dot-{kind}")).size(6.0, 6.0).radius(9999.0).fill(dot).into())
                        .child(text(state_label).font(type_::UI_SM).color(k.c.text_muted)),
                ),
        );
    }
    wrap.into()
}

/// tasks stage: task list card + diff card + browser-check card on a 1000×400 canvas.
fn tasks_stage(k: &Kit) -> El {
    let dark_card = |key: &str, inner: El| -> El {
        col().key(key.to_string())
            .radius(14.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base)
            .shadow(24.0, 48.0, theme::c("#000000").alpha(0.35))
            .child(inner)
            .into()
    };
    let success = theme::c("#16a34a");
    let warning = theme::c("#d97706");

    // task list card (x0 y45 w300)
    let tasks: [(&str, &str, &str, &str); 4] = [
        ("Fix auth redirect loop", "Claude Code", "fix-auth", "ready"),
        ("Add rate-limit retry", "Codex", "rate-limit", "2m"),
        ("Postgres 17 upgrade", "Cursor", "pg17", "6m"),
        ("Seed staging data", "OpenCode", "seed", "ask"),
    ];
    let mut rows = col().key("ob-tasks-rows").px(12.0).py(12.0).gap(4.0);
    rows = rows.child(
        text("synara-web · 4 running")
            .font(type_::UI_SM)
            .color(k.c.text_muted),
    );
    for (i, (title, agent, branch, status)) in tasks.iter().enumerate() {
        let (icon_color, status_color) = match *status {
            "ready" => (success, success),
            "ask" => (warning, warning),
            _ => (live_color(), k.c.text_muted),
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
                .child(el().key(format!("ob-task-ic-{i}")).size(14.0, 14.0).radius(9999.0).fill(icon_color).into())
                .child(
                    col().key(format!("ob-task-t-{i}")).grow(1.0).gap(2.0)
                        .child(text(title.to_string()).font(type_::BODY).color(k.c.text_base))
                        .child(text(format!("{agent} · {branch}")).font(rune::TextStyle::new(11.0, 400.0).mono()).color(k.c.text_muted)),
                )
                .child(text(status.to_string()).font(rune::TextStyle::new(11.0, 400.0).mono()).color(status_color)),
        );
    }
    let task_list = dark_card("ob-tasklist", rows.into());

    // diff card (x310 y78 w440)
    let diff_lines: [(u8, &str); 6] = [
        (0, "  const params = new URL(req.url).searchParams"),
        (1, "- if (params.get(\"state\") !== session.state) {"),
        (2, "+ const state = decodeURIComponent(params.get(\"state\"))"),
        (2, "+ if (state !== session.state) {"),
        (0, "    return redirect(\"/login?error=state\")"),
        (0, "  }"),
    ];
    let mut diff_body = col().key("ob-diff-lines").py(8.0);
    for (i, (kind, line)) in diff_lines.iter().enumerate() {
        let (bg, fg) = match kind {
            1 => (theme::c("#dc2626").alpha(0.08), theme::c("#dc2626")),
            2 => (success.alpha(0.08), success),
            _ => (Color::TRANSPARENT, k.c.text_muted),
        };
        diff_body = diff_body.child(
            el().key(format!("ob-dl-{i}"))
                .w_full()
                .px(16.0)
                .py(2.0)
                .fill(bg)
                .child(text(line.to_string()).font(rune::TextStyle::new(11.0, 400.0).mono()).color(fg)),
        );
    }
    let diff_inner = col().key("ob-diff-inner")
        .child(
            row().key("ob-diff-head").w_full().px(16.0).py(12.0).items_center()
                .child(text("src/auth/callback.ts").font(rune::TextStyle::new(12.0, 400.0).mono()).color(k.c.text_base))
                .child(el().key("ob-diff-sp").grow(1.0))
                .child(text("+18").font(rune::TextStyle::new(11.0, 400.0).mono()).color(success))
                .child(el().key("ob-diff-gap").w(6.0))
                .child(text("−7").font(rune::TextStyle::new(11.0, 400.0).mono()).color(theme::c("#dc2626"))),
        )
        .child(el().key("ob-diff-sep").w_full().h(1.0).fill(k.c.border_base))
        .child(diff_body)
        .child(el().key("ob-diff-sep2").w_full().h(1.0).fill(k.c.border_base))
        .child(
            row().key("ob-diff-foot").w_full().px(16.0).py(10.0).items_center()
                .child(text("24 tests passed").font(type_::UI_SM).color(k.c.text_muted))
                .child(el().key("ob-diff-fsp").grow(1.0))
                .child(
                    el().key("ob-diff-openpr").px(12.0).py(6.0).radius(8.0).fill(k.c.text_base)
                        .child(text("Open PR").font(type_::UI_SM).color(k.c.bg_base)),
                ),
        );
    let diff = dark_card("ob-diff", diff_inner.into());

    let mut c = canvas("ob-tasks-canvas", 780.0, 420.0);
    c = c.child(positioned("ob-tasks-pos", 0.0, 45.0, 300.0, task_list));
    c = c.child(positioned("ob-diff-pos", 320.0, 30.0, 440.0, diff));
    c.into()
}

/// pocket stage: simplified iPhone mock with an approval notification.
fn pocket_stage(k: &Kit) -> El {
    let phone_w = 220.0f32;
    let phone_h = 440.0f32;
    let phone = col().key("ob-phone")
        .w(phone_w)
        .h(phone_h)
        .radius(36.0)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base)
        .shadow(24.0, 48.0, theme::c("#000000").alpha(0.35))
        .center()
        .child(
            col().key("ob-phone-screen")
                .w(phone_w - 16.0)
                .h(phone_h - 16.0)
                .radius(28.0)
                .fill(k.c.bg_base)
                .center()
                .gap(10.0)
                .child(
                    col().key("ob-notif")
                        .w(phone_w - 40.0)
                        .radius(16.0)
                        .fill(k.c.layer_02)
                        .border(1.0, k.c.border_base)
                        .px(12.0)
                        .py(10.0)
                        .gap(4.0)
                        .child(text("SYNARA").font(rune::TextStyle::new(9.0, 600.0).tracking(0.5)).color(k.c.text_muted))
                        .child(text("Approval needed").font(rune::TextStyle::new(12.0, 600.0)).color(k.c.text_base))
                        .child(text("$ bun run db:migrate --env staging").font(rune::TextStyle::new(10.0, 400.0).mono()).color(k.c.text_muted)),
                )
                .child(
                    row().key("ob-notif-actions").gap(8.0)
                        .child(
                            el().key("ob-notif-approve").px(14.0).py(7.0).radius(9999.0).fill(live_color())
                                .child(text("Approve").font(rune::TextStyle::new(11.0, 500.0)).color(theme::c("#ffffff"))),
                        )
                        .child(
                            el().key("ob-notif-deny").px(14.0).py(7.0).radius(9999.0).fill(k.c.layer_02)
                                .child(text("Deny").font(rune::TextStyle::new(11.0, 500.0)).color(k.c.text_base)),
                        ),
                ),
        );
    col().key("ob-pocket").center().child(phone).into()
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

fn pair_stage(s: &ShellState, k: &Kit) -> El {
    let _ = s;
    col().key("ob-pair").w(420.0).gap(12.0).center()
        .child(
            el().key("ob-pair-qr")
                .size(180.0, 180.0)
                .radius(16.0)
                .fill(k.c.layer_01)
                .border(1.0, k.c.border_base)
                .center()
                .child(text("QR").font(type_::TITLE).color(k.c.text_faint)),
        )
        .child(
            text("Open Synara on your iPhone and point the scanner at this code.")
                .wrap()
                .w(360.0)
                .font(type_::UI_SM)
                .color(k.c.text_muted),
        )
        .into()
}

fn ready_stage(s: &ShellState, k: &Kit) -> El {
    // upstream receipt: one row per setup item with done/skipped state.
    let signed_in = !s.account_state.is_empty() && s.account_state != "signed-out";
    let rows_data: [(&str, &str); 3] = [
        ("Agents", "Detection finished"),
        ("Account", if signed_in { "Done" } else { "Skipped" }),
        ("iPhone", if signed_in { "Skipped" } else { "Skipped" }),
    ];
    let mut list = col().key("ob-receipt").w(420.0).gap(2.0);
    for (label, state) in rows_data {
        list = list.child(
            row().key(format!("ob-receipt-{label}"))
                .w_full()
                .py(10.0)
                .items_center()
                .child(text(label).font(type_::LABEL_MEDIUM).color(k.c.text_base))
                .child(el().key(format!("ob-receipt-sp-{label}")).grow(1.0))
                .child(text(state).font(type_::UI_SM).color(k.c.text_muted)),
        );
    }
    list.into()
}
