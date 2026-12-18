//! Property tests for historical Rune bugs + implicit invariant proofs &
//! counterexample regressions.
//!
//! Uses a deterministic xorshift64* PRNG so every property check is reproducible,
//! fast, and adds zero extra crate dependencies.

use crate::bridge::trim_terminal_scrollback;
use crate::composer::display_name;
use crate::hero_scene::{bayer, blur_luma, build_hero_scene, QuietZone};
use crate::visuals::{path_links, render_block};
use crate::automations::truncate_chars;
use crate::transcript_view::parse_iso;
use serde_json::json;

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed | 1)
    }
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545F4914F6CDD1D)
    }
    fn range(&mut self, max: usize) -> usize {
        if max == 0 {
            return 0;
        }
        (self.next_u64() as usize) % max
    }
    fn gen_utf8_string(&mut self, max_chars: usize) -> String {
        const ALPHABET: &[char] = &[
            'a', 'Z', '0', '/', '.', '-', '_', ' ', '\n', '\r', '\t', '\x1b', '[', ']', ';', 'm',
            'K', 'C', '\x07', '\x08', 'é', 'ü', '─', '│', '┌', '✿', '🚀', '中', '日',
        ];
        let n = self.range(max_chars + 1);
        let mut s = String::with_capacity(n * 2);
        for _ in 0..n {
            s.push(ALPHABET[self.range(ALPHABET.len())]);
        }
        s
    }
}


fn starred_test_preset(provider: &str, slug: &str) -> crate::state::StarredModelPreset {
    crate::state::StarredModelPreset {
        provider: provider.into(),
        instance_id: provider.into(),
        slug: slug.into(),
        effort: Some("medium".to_string()),
        fast_mode: Some(false),
                    service_tier: None,
                    thinking: None,
    }
}

// ---------------------------------------------------------------------------
// Pillar 3: Property tests for every historical bug fixed on branch Rune
// ---------------------------------------------------------------------------

#[test]
fn system_theme_resolves_runtime_appearance_and_explicit_overrides() {
    let mut state = crate::state::ShellState::default();
    state.theme_mode = "system".to_string();
    state.dark_theme = true;

    crate::sync_runtime_system_dark(false);
    assert!(!state.ui_dark_theme());
    crate::sync_runtime_system_dark(true);
    assert!(state.ui_dark_theme());

    state.theme_mode = "light".to_string();
    state.dark_theme = false;
    crate::sync_runtime_system_dark(true);
    assert!(!state.ui_dark_theme());

    state.theme_mode = "dark".to_string();
    state.dark_theme = true;
    crate::sync_runtime_system_dark(false);
    assert!(state.ui_dark_theme());
}

#[test]
fn settings_restore_reports_only_supported_dirty_settings_in_upstream_order() {
    let mut state = crate::state::ShellState::default();
    state.disabled_providers.clear();
    assert!(crate::settings_restore_changed_labels(&state).is_empty());

    state.theme_mode = "dark".into();
    state.appearance_bg_style = 1;
    state.appearance_bg_intensity = 55;
    state.appearance_density = 0;
    state.appearance_chat_width = 2;
    state.terminal_font_size_px = crate::terminal_emulator::TERMINAL_DEFAULT_FONT_SIZE + 2;
    state.terminal_font_family_input = rune::TextEdit::new("Cascadia Mono");
    state.disabled_providers.push("claude".into());

    assert_eq!(
        crate::settings_restore_changed_labels(&state),
        vec![
            "Theme",
            "Empty chat background",
            "Backdrop intensity",
            "UI density",
            "Chat width",
            "Terminal font size",
            "Terminal font",
            "Provider activity",
        ],
    );
}

#[test]
fn settings_restore_state_reset_returns_supported_values_to_defaults() {
    let mut state = crate::state::ShellState::default();
    state.theme_mode = "light".into();
    state.appearance_bg_style = 2;
    state.appearance_bg_intensity = 20;
    state.appearance_density = 2;
    state.appearance_chat_width = 1;
    state.terminal_font_size_px = crate::terminal_emulator::TERMINAL_DEFAULT_FONT_SIZE + 4;
    state.terminal_font_family_input = rune::TextEdit::new("Cascadia Mono");
    state.disabled_providers = vec!["codex".into(), "claude".into()];
    state.keybindings_file_error = "editor failed".into();
    state.settings_restore_confirm = true;
    state.settings_restore_focus_pending = true;

    crate::apply_default_settings_state(&mut state);

    assert_eq!(state.theme_mode, "system");
    assert_eq!(state.appearance_bg_style, 0);
    assert_eq!(state.appearance_bg_intensity, 100);
    assert_eq!(state.appearance_density, 1);
    assert_eq!(state.appearance_chat_width, 0);
    assert_eq!(state.terminal_font_size_px, crate::terminal_emulator::TERMINAL_DEFAULT_FONT_SIZE);
    assert!(state.terminal_font_family_input.text.is_empty());
    assert!(state.disabled_providers.is_empty());
    assert!(state.keybindings_file_error.is_empty());
    assert!(!state.settings_restore_confirm);
    assert!(!state.settings_restore_focus_pending);
    assert!(crate::settings_restore_changed_labels(&state).is_empty());
}

#[test]
fn settings_restore_confirmation_overlay_renders_changed_setting_names() {
    let mut state = crate::state::ShellState::default();
    state.dark_theme = true;
    state.tour_step = -1;
    state.onboarding_step = -1;
    state.surface = "settings".into();
    state.settings_section = "appearance".into();
    state.appearance_density = 2;
    state.settings_restore_confirm = true;
    state.disabled_providers.clear();

    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    assert!(rt.presented("settings-restore-overlay").is_some());
    assert!(rt.presented("settings-restore-card").is_some());
    assert!(rt.presented("settings-restore-cancel").is_some());
    assert!(rt.presented("settings-restore-confirm").is_some());
}

#[test]
fn shortcut_reset_confirmation_overlay_renders_upstream_actions() {
    let mut state = crate::state::ShellState::default();
    state.dark_theme = true;
    state.tour_step = -1;
    state.onboarding_step = -1;
    state.surface = "settings".into();
    state.settings_section = "shortcuts".into();
    state.shortcut_reset_all_confirm = true;
    state.shortcut_reset_focus_pending = true;

    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    assert!(rt.presented("shortcut-reset-overlay").is_some());
    let card = rt.presented("shortcut-reset-card").expect("reset card").0;
    assert!(card[3] > 123.0, "long upstream confirmation copy must wrap inside the card");
    assert!(rt.presented("shortcut-reset-cancel").is_some());
    assert!(rt.presented("shortcut-reset-confirm").is_some());
}

#[test]
fn shortcuts_render_keybindings_file_section_with_open_action() {
    let mut state = crate::state::ShellState::default();
    state.dark_theme = true;
    state.tour_step = -1;
    state.onboarding_step = -1;
    state.surface = "settings".into();
    state.settings_section = "shortcuts".into();
    state.keybindings_config_path = r"C:\Users\test\userdata\keybindings.json".into();

    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    assert!(rt.presented("sb-kb-file").is_some());
    assert!(rt.presented("setting-keybindings").is_some());
    assert!(rt.presented("keybindings-open-file").is_some());
    assert_eq!(
        crate::display_fs_path(r"\\?\C:\Users\test\userdata\keybindings.json"),
        r"C:\Users\test\userdata\keybindings.json",
    );
}

#[test]
fn settings_menu_accelerator_matches_command_comma_without_extra_shift_or_alt() {
    let mods = rune::Mods { cmd: true, ctrl: true, ..Default::default() };
    assert!(crate::is_settings_menu_accelerator(&rune::KeyEvent { key: rune::Key::Command(','), mods }));
    assert!(!crate::is_settings_menu_accelerator(&rune::KeyEvent {
        key: rune::Key::Command(','),
        mods: rune::Mods { shift: true, ..mods },
    }));
    assert!(!crate::is_settings_menu_accelerator(&rune::KeyEvent {
        key: rune::Key::Command(','),
        mods: rune::Mods { alt: true, ..mods },
    }));
    assert!(!crate::is_settings_menu_accelerator(&rune::KeyEvent {
        key: rune::Key::Text(",".into()),
        mods: Default::default(),
    }));
}

#[test]
fn open_settings_surface_matches_upstream_default_section() {
    let mut state = crate::state::ShellState::default();
    state.surface = "chat".into();
    state.settings_section = "shortcuts".into();
    state.settings_search_input = rune::TextEdit::new("keybindings");
    state.account_popover_open = true;

    crate::open_settings_surface(&mut state);
    assert_eq!(state.surface, "settings");
    assert_eq!(state.settings_section, "general");
    assert!(state.settings_search_input.text.is_empty());
    assert!(!state.account_popover_open);

    state.settings_search_input = rune::TextEdit::new("theme");
    crate::open_settings_surface(&mut state);
    assert_eq!(state.settings_section, "general");
    assert_eq!(state.settings_search_input.text, "theme");
}

#[test]
fn settings_keybindings_search_selection_scrolls_to_upstream_anchor() {
    let mut baseline_state = crate::state::ShellState::default();
    baseline_state.dark_theme = true;
    baseline_state.tour_step = -1;
    baseline_state.onboarding_step = -1;
    baseline_state.surface = "settings".into();
    baseline_state.settings_section = "shortcuts".into();
    let mut baseline = rune::Runtime::new(baseline_state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    baseline.frame(0.0);
    let baseline_viewport = baseline.presented("settings-content-scroll").expect("settings viewport").0;
    let baseline_target = baseline.presented("setting-keybindings").expect("keybindings row").0;
    assert!(
        baseline_target[1] > baseline_viewport[1] + baseline_viewport[3],
        "baseline must begin below the viewport: target {:?}, viewport {:?}",
        baseline_target,
        baseline_viewport,
    );

    let mut state = crate::state::ShellState::default();
    state.dark_theme = true;
    state.tour_step = -1;
    state.onboarding_step = -1;
    state.surface = "settings".into();
    state.settings_section = "general".into();

    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    rt.update(|s, tx| {
        let entry = crate::settings_search_entries()
            .iter()
            .find(|entry| entry.title == "Keybindings")
            .expect("keybindings search entry");
        crate::select_settings_search_result(s, tx, entry);
    });
    rt.frame(0.0);

    let viewport = rt.presented("settings-content-scroll").expect("settings viewport").0;
    let target = rt.presented("setting-keybindings").expect("keybindings row").0;
    let viewport_bottom = viewport[1] + viewport[3];
    let target_bottom = target[1] + target[3];
    assert!(
        target[1] >= viewport[1] && target_bottom <= viewport_bottom,
        "target must be revealed inside the viewport after the section switch: target {:?}, viewport {:?}",
        target,
        viewport,
    );
}

#[test]
fn setting_row_anchor_ids_match_upstream_slug_rules() {
    assert_eq!(
        crate::setting_row_anchor_id("Empty chat background"),
        "setting-empty-chat-background",
    );
    assert_eq!(
        crate::setting_row_anchor_id("Show effort slider in the composer"),
        "setting-show-effort-slider-in-the-composer",
    );
    assert_eq!(
        crate::setting_row_anchor_id("  Font smoothing!!  "),
        "setting-font-smoothing",
    );
}

#[test]
fn settings_terminal_font_search_selection_scrolls_to_generated_anchor() {
    let mut baseline_state = crate::state::ShellState::default();
    baseline_state.dark_theme = true;
    baseline_state.tour_step = -1;
    baseline_state.onboarding_step = -1;
    baseline_state.surface = "settings".into();
    baseline_state.settings_section = "appearance".into();
    let mut baseline = rune::Runtime::new(baseline_state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    baseline.frame(0.0);
    let baseline_viewport = baseline.presented("settings-content-scroll").expect("settings viewport").0;
    let baseline_target = baseline.presented("setting-terminal-font").expect("terminal font row").0;
    assert!(
        baseline_target[1] > baseline_viewport[1] + baseline_viewport[3],
        "baseline terminal font row must begin below the viewport: target {:?}, viewport {:?}",
        baseline_target,
        baseline_viewport,
    );

    let mut state = crate::state::ShellState::default();
    state.dark_theme = true;
    state.tour_step = -1;
    state.onboarding_step = -1;
    state.surface = "settings".into();
    state.settings_section = "general".into();

    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    rt.update(|s, tx| {
        let entry = crate::settings_search_entries()
            .iter()
            .find(|entry| entry.title == "Terminal font")
            .expect("terminal font search entry");
        crate::select_settings_search_result(s, tx, entry);
    });
    rt.frame(0.0);

    let viewport = rt.presented("settings-content-scroll").expect("settings viewport").0;
    let target = rt.presented("setting-terminal-font").expect("terminal font row").0;
    let viewport_bottom = viewport[1] + viewport[3];
    let target_bottom = target[1] + target[3];
    assert!(
        target[1] >= viewport[1] && target_bottom <= viewport_bottom,
        "terminal font target must be revealed by its generated anchor: target {:?}, viewport {:?}",
        target,
        viewport,
    );
}

#[test]
fn palette_settings_activation_reveals_deep_link_target() {
    let mut state = crate::state::ShellState::default();
    state.dark_theme = true;
    state.tour_step = -1;
    state.onboarding_step = -1;
    state.surface = "chat".into();
    state.sidebar_palette_open = true;

    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    rt.update(|s, tx| {
        let entry = crate::settings_search_entries()
            .iter()
            .find(|entry| entry.title == "Keybindings")
            .expect("keybindings search entry");
        crate::activate_sidebar_palette_target_tx(
            s,
            tx,
            crate::SidebarPaletteTarget::Settings(entry),
        );
    });
    rt.frame(0.0);

    let rt_state = &rt.state;
    assert_eq!(rt_state.surface, "settings");
    assert_eq!(rt_state.settings_section, "shortcuts");
    assert!(!rt_state.sidebar_palette_open);
    let viewport = rt.presented("settings-content-scroll").expect("settings viewport").0;
    let target = rt.presented("setting-keybindings").expect("keybindings row").0;
    let viewport_bottom = viewport[1] + viewport[3];
    let target_bottom = target[1] + target[3];
    assert!(
        target[1] >= viewport[1] && target_bottom <= viewport_bottom,
        "palette activation must reveal the keybindings target: target {:?}, viewport {:?}",
        target,
        viewport,
    );
}

/// Regression for commit 5f44a84fe (Bayer threshold normalized to 0..255).
/// Proves periodicity mod 8, bijection onto 64 distinct thresholds, and exact
/// mean 127.5 across every 8x8 tile.
#[test]
fn prop_bayer_periodicity_and_uniform_distribution() {
    let mut seen = [false; 256];
    let mut tile_sum: u32 = 0;
    for r in 0..8 {
        for c in 0..8 {
            let v = bayer(c, r);
            assert!(!seen[v as usize], "duplicate Bayer threshold {v} at ({c},{r})");
            seen[v as usize] = true;
            tile_sum += v as u32;
        }
    }
    // 64 distinct values distributed uniformly across 0..=255 -> sum == 64 * 127.5 == 8160
    assert_eq!(tile_sum, 8160);
    let mut rng = Rng::new(0x5f44_a84f);
    for _ in 0..1000 {
        let c = rng.range(10_000);
        let r = rng.range(10_000);
        assert_eq!(bayer(c, r), bayer(c % 8, r % 8));
    }
}

/// Regression for commit 44f8b64c0 (Gaussian blur sigma semantics).
/// Proves: (a) constant field is an exact fixed point for all sigma >= 0,
/// (b) sigma == 0 is exact identity, (c) output always stays in [0.0, 1.0].
#[test]
fn prop_blur_luma_invariants() {
    let mut rng = Rng::new(0x44f8_b64c);
    for _ in 0..40 {
        let w = 1 + rng.range(24);
        let h = 1 + rng.range(24);
        let val = (rng.range(1001) as f32) / 1000.0;
        let sigma = (rng.range(80) as f64) / 10.0;
        let constant = vec![val; w * h];
        let out = blur_luma(&constant, w, h, sigma);
        assert_eq!(out.len(), w * h);
        for &p in &out {
            assert!(
                (p - val).abs() < 1e-4,
                "constant field drifted: {p} vs {val} (w={w}, h={h}, sigma={sigma})"
            );
        }
        // Random field stays bounded in [0.0, 1.0] and sigma=0 is identity
        let rand_img: Vec<f32> = (0..w * h).map(|_| (rng.range(1001) as f32) / 1000.0).collect();
        assert_eq!(blur_luma(&rand_img, w, h, 0.0), rand_img);
        let blurred = blur_luma(&rand_img, w, h, sigma);
        for &p in &blurred {
            assert!(p.is_finite() && (-1e-5..=1.0 + 1e-5).contains(&p));
        }
    }
}

/// Regression for commit 8d3e90f98 (model picker strips `provider/` prefix).
#[test]
fn prop_picker_display_name_strips_provider_prefix() {
    let mut rng = Rng::new(0x8d3e_90f9);
    let providers = ["deepseek", "anthropic", "openai", "commandcode", "org/sub"];
    let models = ["deepseek-v4.1-flash", "claude-opus-4-6", "gpt-5.4", "swe-2"];
    for _ in 0..200 {
        let p = providers[rng.range(providers.len())];
        let m = models[rng.range(models.len())];
        let slug = format!("{p}/{m}");
        let disp = display_name(&slug);
        assert_eq!(disp, m);
        assert!(!disp.contains('/'));
        // Idempotent
        assert_eq!(display_name(&disp), disp);
    }
    assert_eq!(display_name(""), "");
    assert_eq!(display_name("plain-model"), "plain-model");
}

/// Regression for commits 755aa2127 & df207baa3 (ISO timestamp parsing with Z and ±HH:MM offsets).
#[test]
fn prop_parse_iso_rfc3339_offsets_and_fuzz_safety() {
    let mut rng = Rng::new(0x755a_a212);
    for _ in 0..200 {
        let epoch: i64 = 1_577_836_800 + (rng.next_u64() % 300_000_000) as i64;
        let dt_utc = chrono::DateTime::from_timestamp(epoch, 0).unwrap();
        let z_str = dt_utc.format("%Y-%m-%dT%H:%M:%SZ").to_string();
        assert_eq!(parse_iso(&z_str), epoch);

        // Positive & negative half-hour/hour timezone offsets must resolve to identical UTC epoch
        let offset_mins = ((rng.range(25) as i32) - 12) * 30;
        let offset = chrono::FixedOffset::east_opt(offset_mins * 60).unwrap();
        let dt_off = dt_utc.with_timezone(&offset);
        let off_str = dt_off.to_rfc3339();
        assert_eq!(
            parse_iso(&off_str),
            epoch,
            "offset mismatch for {off_str} (expected {epoch})"
        );
    }
    // Arbitrary fuzz strings must never panic
    for _ in 0..300 {
        let s = rng.gen_utf8_string(40);
        let _ = parse_iso(&s);
    }
}

/// Regression for commit 09a930e50 (every shell text_input must wire `.on_edit`).
#[test]
fn regression_shell_text_inputs_wire_on_edit() {
    let composer_src = include_str!("composer.rs");
    assert!(
        composer_src.contains(".on_edit("),
        "composer.rs text_input must wire .on_edit()"
    );
    let (_, terminal_input) = include_str!("terminal_workspace.rs")
        .split_once("el().key(input_key)")
        .expect("terminal input custom surface");
    let (window, _) = terminal_input
        .split_once("terminal_el.child(terminal_shell)")
        .expect("terminal surface assembly");
    assert!(
        window.contains(".on_key("),
        "terminal-input custom surface must wire .on_key()"
    );
}

// ---------------------------------------------------------------------------
// Pillar 4: Implicit invariants — formal proofs & counterexample fixes
// ---------------------------------------------------------------------------

/// Counterexample 1 (FIXED in bridge.rs):
/// Previously `s.terminal_output.drain(..s.terminal_output.len() - 200_000)` panicked
/// whenever the byte cut landed inside a multi-byte UTF-8 character (e.g. `─`, `✿`, `🚀`).
/// Property proof: for all random UTF-8 buffers & cut limits, `trim_terminal_scrollback`:
///   1. Never panics,
///   2. Leaves `buf.len() <= max_bytes`,
///   3. Preserves an exact suffix of the original string.
#[test]
fn prop_trim_terminal_scrollback_utf8_safe_and_suffix_preserving() {
    let mut rng = Rng::new(0xdead_beef);
    // Explicit counterexample that previously panicked:
    let mut cex = "─".repeat(100_000); // 300,000 bytes; 300_000 - 200_000 = 100_000 (100_000 % 3 == 1, mid-char!)
    trim_terminal_scrollback(&mut cex, 200_000);
    assert!(cex.len() <= 200_000);
    assert!(cex.chars().all(|c| c == '─'));

    for _ in 0..300 {
        let orig = rng.gen_utf8_string(250);
        let max_bytes = rng.range(orig.len() + 16);
        let mut buf = orig.clone();
        trim_terminal_scrollback(&mut buf, max_bytes);
        assert!(buf.len() <= max_bytes);
        assert!(orig.ends_with(&buf), "trimmed buffer is not a suffix of original");
    }
}

/// Counterexample 2 (FIXED by terminal_emulator.rs):
/// Previously `\x1b[999999999C x` caused the line-oriented ANSI renderer to allocate
/// an unbounded vector. vt100 grid emulation keeps every write inside the fixed
/// terminal grid and accepts arbitrary UTF-8/control input without panicking.
#[test]
fn prop_terminal_emulator_bounded_and_utf8_safe() {
    let mut terminal = crate::terminal_emulator::TerminalEmulator::new(24, 80);
    terminal.process("\x1b[999999999Chello\x1b[2147483647Cworld");
    terminal.process("\x1b🚀\x1b[38;2;255;0;128mhi\x1b]0;title\x07\r\x08ok");
    assert_eq!(terminal.size(), (24, 80));

    let mut rng = Rng::new(0x1337_c0de);
    for _ in 0..250 {
        terminal.process(&rng.gen_utf8_string(300));
        assert_eq!(terminal.size(), (24, 80));
        let (rows, cols) = terminal.screen().size();
        assert_eq!((rows.get(), cols.get()), (24, 80));
    }
}

/// Counterexample 3 (FIXED in hero_scene.rs):
/// Previously degenerate dimensions (0, negative, NaN, Inf) caused divide-by-zero / panics.
/// Property proof: for all dimensions & quiet zones, `build_hero_scene` returns a valid
/// RGBA buffer of exact length `width * height * 4`, opaque alpha = 255, and is deterministic.
#[test]
fn prop_hero_scene_invariants() {
    let mut rng = Rng::new(0x00c7_4614);
    for _ in 0..20 {
        let w = (rng.range(60) as f64) + 1.0;
        let h = (rng.range(60) as f64) + 1.0;
        let zones = [QuietZone {
            left: rng.range(60) as f64,
            top: rng.range(60) as f64,
            right: rng.range(60) as f64,
            bottom: rng.range(60) as f64,
        }];
        let s1 = build_hero_scene(w, h, (0xc7, 0x46, 0x14), &zones);
        let s2 = build_hero_scene(w, h, (0xc7, 0x46, 0x14), &zones);
        assert_eq!(s1.width, s2.width);
        assert_eq!(s1.height, s2.height);
        assert_eq!(s1.rgba, s2.rgba);
        assert_eq!(s1.rgba.len(), s1.width as usize * s1.height as usize * 4);
        assert!(s1.rgba.chunks_exact(4).all(|px| px[3] == 255));
    }
}

/// Counterexample 4 (FIXED in visuals.rs):
/// Previously:
///   (a) `render_tabs` -> `render_block` had unbounded recursion (stack overflow on deep JSON).
///   (b) `render_compare` produced negative widths when `options.len() >= 8`.
#[test]
fn prop_visuals_deep_tabs_and_many_compare_options_safe() {
    let state = crate::state::ShellState::default();
    let kit = rune_kit::Kit::neutral(true);

    // Build 64-level nested tabs JSON (would stack overflow without depth cap)
    let mut nested = json!({"type": "markdown", "text": "leaf"});
    for i in 0..64 {
        nested = json!({
            "type": "tabs",
            "tabs": [{"label": format!("T{i}"), "blocks": [nested]}]
        });
    }
    let _ = render_block(&nested, "deep-tabs", &state, &kit);

    // Build compare block with 100 options (previously produced negative card & label widths)
    let opts: Vec<serde_json::Value> = (0..100)
        .map(|i| {
            json!({
                "title": format!("Opt {i}"),
                "points": [{"label": "Speed", "value": "fast"}]
            })
        })
        .collect();
    let cmp = json!({"type": "compare", "options": opts});
    let _ = render_block(&cmp, "wide-cmp", &state, &kit);
}

/// Proven Invariant 5: `visuals::path_links` is UTF-8 boundary-safe for ALL strings.
/// (All `is_path_byte` bytes are ASCII < 0x80, so slicing `run[start..e]` can never split
/// a multi-byte UTF-8 sequence even when emoji/CJK/box-drawing chars are adjacent to `/`.)
#[test]
fn prop_path_links_utf8_boundaries_and_slice_exactness() {
    assert_eq!(path_links("see /Users/devin/file.rs.").len(), 1);
    assert_eq!(path_links("🚀/Users/a.rs🔥 and 中文/tmp/x.txt").len(), 2);
    let mut rng = Rng::new(0xabcd_1234);
    for _ in 0..400 {
        let s = rng.gen_utf8_string(120);
        let links = path_links(&s);
        assert!(links.len() <= s.len() / 3);
    }
}

/// Proven Invariant 6: `truncate_chars` never panics on UTF-8 and bounds char length.
#[test]
fn prop_truncate_chars_utf8_safe_and_bounded() {
    let mut rng = Rng::new(0x9988_7766);
    for _ in 0..400 {
        let s = rng.gen_utf8_string(80);
        let max = rng.range(100);
        let out = truncate_chars(&s, max);
        let orig_chars = s.chars().count();
        if orig_chars <= max {
            assert_eq!(out, s);
        } else {
            assert_eq!(out.chars().count(), max + 1);
            assert!(out.ends_with('\u{2026}'));
        }
    }
}

/// Smoke benchmark for feeding a realistic 200 KB terminal log through vt100.
#[test]
fn bench_terminal_emulator_process_200kb() {
    let line = "\x1b[32mPASS\x1b[0m \x1b[1msrc/worker.rs\x1b[22m — 128 tests in 0.42s \x1b[38;5;244m(cached)\x1b[0m\n";
    let mut buf = String::with_capacity(200_000);
    while buf.len() < 200_000 {
        buf.push_str(line);
    }
    let mut terminal = crate::terminal_emulator::TerminalEmulator::new(30, 100);
    let started = std::time::Instant::now();
    terminal.process(std::hint::black_box(&buf));
    eprintln!("BENCH vt100 terminal process 200KB: {:?}", started.elapsed());
    assert_eq!(terminal.size(), (30, 100));
    assert!(terminal.screen().scrollback_len() > 0);
}

#[test]
fn prop_picker_tabs_and_visible_models_invariants() {
    let mut s = crate::state::ShellState::default();
    s.models = vec![
        crate::state::ModelOption { provider: "codex".into(), slug: "codex/gpt-5.3-codex".into(), name: "codex/GPT-5.3 Codex".into() },
        crate::state::ModelOption { provider: "claude".into(), slug: "claude/sonnet-4.6".into(), name: "Claude Sonnet 4.6".into() },
        crate::state::ModelOption { provider: "codex".into(), slug: "codex/gpt-5.3-mini".into(), name: "GPT-5.3 Mini".into() },
    ];
    s.starred = vec![starred_test_preset("claude", "claude/sonnet-4.6")];

    let tabs = crate::picker::provider_tabs(&s);
    assert_eq!(tabs, vec!["starred", "codex", "claude"]);

    s.picker_tab = "starred".into();
    let vis_starred = crate::picker::visible_models(&s);
    assert_eq!(vis_starred.len(), 1);
    assert_eq!(vis_starred[0].provider, "claude");
    assert_eq!(vis_starred[0].slug, "claude/sonnet-4.6");
    assert_eq!(vis_starred[0].display, "Claude Sonnet 4.6");

    s.picker_tab = "codex".into();
    let vis_codex = crate::picker::visible_models(&s);
    assert_eq!(vis_codex.len(), 2);
    assert_eq!(vis_codex[0].display, "GPT-5.3 Codex");

    s.picker_search = rune::TextEdit::new("mini");
    let vis_filtered = crate::picker::visible_models(&s);
    assert_eq!(vis_filtered.len(), 1);
    assert_eq!(vis_filtered[0].provider, "codex");
    assert_eq!(vis_filtered[0].slug, "codex/gpt-5.3-mini");
    assert_eq!(vis_filtered[0].display, "GPT-5.3 Mini");
}

#[test]
fn server_provider_settings_define_disabled_providers() {
    let settings = serde_json::json!({
        "providers": {
            "codex": {"enabled": false},
            "claudeAgent": {"enabled": true},
            "opencode": {},
            "acp": {"enabled": false},
            "grok": {"enabled": false}
        }
    });
    assert_eq!(
        crate::bridge::disabled_providers_from_settings(&settings),
        vec!["codex".to_string(), "grok".to_string()]
    );
    assert!(crate::bridge::disabled_providers_from_settings(&serde_json::json!({})).is_empty());
}

#[test]
fn picker_hides_disabled_provider_tabs_and_starred_models() {
    let mut s = crate::state::ShellState::default();
    s.models = vec![
        crate::state::ModelOption { provider: "codex".into(), slug: "codex/gpt-5.3-codex".into(), name: "GPT-5.3 Codex".into() },
        crate::state::ModelOption { provider: "claudeAgent".into(), slug: "claude/sonnet-4.6".into(), name: "Claude Sonnet 4.6".into() },
    ];
    s.starred = vec![
        starred_test_preset("codex", "codex/gpt-5.3-codex"),
        starred_test_preset("claudeAgent", "claude/sonnet-4.6"),
    ];
    s.model_slug = "codex/gpt-5.3-codex".into();
    s.disabled_providers = vec!["codex".into()];

    assert_eq!(crate::picker::provider_tabs(&s), vec!["starred", "claudeAgent"]);
    s.picker_tab = "starred".into();
    let visible = crate::picker::visible_models(&s);
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].provider, "claudeAgent");
    assert_eq!(visible[0].slug, "claude/sonnet-4.6");

    s.picker_search = rune::TextEdit::new("stale query");
    crate::picker::prepare_open(&mut s);
    assert_eq!(s.picker_tab, "starred");
    assert!(s.picker_search.text.is_empty());

    s.starred.clear();
    crate::picker::prepare_open(&mut s);
    assert_eq!(s.picker_tab, "claudeAgent");
}

#[test]
fn model_selection_falls_back_to_first_enabled_provider() {
    let models = vec![
        crate::state::ModelOption { provider: "codex".into(), slug: "codex/gpt-5.3-codex".into(), name: "GPT-5.3 Codex".into() },
        crate::state::ModelOption { provider: "claudeAgent".into(), slug: "claude/sonnet-4.6".into(), name: "Claude Sonnet 4.6".into() },
    ];
    let disabled = vec!["codex".to_string()];
    assert_eq!(
        crate::commands::choose_enabled_model_index(&models, &disabled, "codex/gpt-5.3-codex"),
        Some(1)
    );
    assert_eq!(
        crate::commands::choose_enabled_model_index(&models, &disabled, "claude/sonnet-4.6"),
        Some(1)
    );
    assert_eq!(
        crate::commands::choose_enabled_model_index(&models, &["codex".into(), "claudeAgent".into()], "claude/sonnet-4.6"),
        None
    );
}

#[test]
fn locked_thread_on_disabled_provider_keeps_blocking_selection() {
    let mut s = crate::state::ShellState::default();
    s.selected_thread = Some("t1".into());
    s.disabled_providers = vec!["codex".into()];
    s.models = vec![
        crate::state::ModelOption { provider: "codex".into(), slug: "codex/gpt-5.3-codex".into(), name: "GPT-5.3 Codex".into() },
        crate::state::ModelOption { provider: "claudeAgent".into(), slug: "claude/sonnet-4.6".into(), name: "Claude Sonnet 4.6".into() },
    ];
    s.threads = vec![crate::state::ThreadRow {
        id: "t1".into(),
        provider: "codex".into(),
        session_status: "running".into(),
        model_selection: serde_json::json!({"provider":"codex","instanceId":"codex","model":"codex/gpt-5.3-codex"}),
        ..Default::default()
    }];

    let selection = crate::commands::locked_disabled_thread_model_selection(&s).unwrap();
    assert_eq!(selection.get("provider").and_then(serde_json::Value::as_str), Some("codex"));
    assert_eq!(selection.get("instanceId").and_then(serde_json::Value::as_str), Some("codex"));

    s.threads[0].session_status.clear();
    s.threads[0].turn_status.clear();
    s.threads[0].provider.clear();
    assert!(crate::commands::locked_disabled_thread_model_selection(&s).is_none());
}

#[test]
fn disabled_providers_do_not_cycle_or_start_provider_threads() {
    let mut s = crate::state::ShellState::default();
    s.models = vec![
        crate::state::ModelOption { provider: "codex".into(), slug: "codex/gpt-5.3-codex".into(), name: "GPT-5.3 Codex".into() },
        crate::state::ModelOption { provider: "claudeAgent".into(), slug: "claude/sonnet-4.6".into(), name: "Claude Sonnet 4.6".into() },
    ];
    s.model_slug = "codex/gpt-5.3-codex".into();
    s.disabled_providers = vec!["codex".into()];

    assert!(!crate::cycle_model(&mut s, 1));
    assert_eq!(s.model_slug, "codex/gpt-5.3-codex");
    assert!(!crate::new_chat_with_provider(&mut s, "codex"));
    assert!(crate::new_chat_with_provider(&mut s, "claudeAgent"));
    assert_eq!(s.model_slug, "claude/sonnet-4.6");
}

#[test]
fn prop_motion_builders_and_headless_frame_layout() {
    let mut s = crate::state::ShellState::default();
    s.dark_theme = true;
    s.tour_step = -1;
    s.onboarding_step = -1;
    s.picker_open = true;
    s.working = true;
    s.selected_thread = Some("t1".into());
    s.projects = vec![crate::state::ProjectRow {
        id: "p1".into(),
        name: "Rust-Synara".into(),
        root: "/tmp".into(),
        kind: "project".into(),
        ..Default::default()
    }];
    s.threads = vec![crate::state::ThreadRow {
        id: "t1".into(),
        title: "A very long thread title that must truncate inside sidebar".into(),
        project_id: "p1".into(),
        preview: String::new(),
        needs_you: false,
        needs_reason: String::new(),
        turn_status: "running".into(),
        time_display: "1m".into(),
        provider: "opencode".into(),
        pinned: false,
        has_worktree: true,
        has_fork: false,
        has_handoff: false,
        has_pr: true,
        ..Default::default()
    }];
    let mut rt = rune::Runtime::new(s, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    rt.frame(0.35);

    // Compare with the actual sidebar bounds, including the rail offset.
    let sidebar = rt.presented("sidebar").expect("sidebar presented").0;
    let status = rt.presented("tstatus-t1").expect("tstatus-t1 presented").0;
    assert!(
        status[0] >= sidebar[0] && status[0] + status[2] <= sidebar[0] + sidebar[2] + 0.5,
        "sidebar status slot clipped past sidebar right edge: {:?}",
        status
    );
}

#[test]
fn billing_status_parser_and_price_formatter() {
    let raw = serde_json::json!({
        "provider": "polar",
        "environment": "production",
        "available": true,
        "access": "none",
        "subscriptionStatus": null,
        "validUntil": null,
        "cancelAtPeriodEnd": false,
        "checkedAt": "2026-12-07T22:00:00Z",
        "canCheckout": true,
        "canManage": false,
        "plans": [
            { "interval": "month", "amountMinor": 2000, "currency": "USD" },
            { "interval": "year", "amountMinor": 19200, "currency": "USD" }
        ]
    });
    let (avail, access, can_co, can_mgr, cancel, until, plans) = crate::commands::parse_billing_status(&raw);
    assert!(avail);
    assert_eq!(access, "none");
    assert!(can_co);
    assert!(!can_mgr);
    assert!(!cancel);
    assert!(until.is_empty());
    assert_eq!(plans.len(), 2);
    assert_eq!(plans[0].interval, "month");
    assert_eq!(plans[0].amount_minor, 2000);
    assert_eq!(crate::format_minor_price(2000, "USD"), "$20");
    assert_eq!(crate::format_minor_price(1999, "USD"), "$19.99");
    assert_eq!(crate::format_minor_price(1500, "EUR"), "€15");
    assert_eq!(crate::format_minor_price(500, "JPY"), "5 JPY");

    // Malformed payload must never panic.
    let (avail2, access2, _, _, _, _, plans2) = crate::commands::parse_billing_status(&serde_json::json!({}));
    assert!(!avail2);
    assert_eq!(access2, "none");
    assert!(plans2.is_empty());
}

#[test]
fn surface_menu_sidebar_search_and_alto_paywall_render_and_filter() {
    let mut s = crate::state::ShellState::default();
    s.dark_theme = true;
    s.tour_step = -1;
    s.onboarding_step = -1;
    s.sidebar_surface_menu_open = true;
    s.sidebar_search_open = true;
    s.sidebar_search_input = rune::TextEdit::new("ansi");
    s.projects = vec![crate::state::ProjectRow {
        id: "p1".into(),
        name: "Rust-Synara".into(),
        root: "/tmp/repo".into(),
        kind: "project".into(),
        ..Default::default()
    }];
    s.threads = vec![
        crate::state::ThreadRow {
            id: "t1".into(),
            title: "Frontend 1:1 parity".into(),
            project_id: "p1".into(),
            preview: "layout".into(),
            needs_you: false,
            needs_reason: String::new(),
            turn_status: "completed".into(),
            time_display: "1m".into(),
            provider: "claude".into(),
            pinned: false,
            has_worktree: false,
            has_fork: false,
            has_handoff: false,
            has_pr: false,
            ..Default::default()
        },
        crate::state::ThreadRow {
            id: "t2".into(),
            title: "Benchmark ANSI cache".into(),
            project_id: "p1".into(),
            preview: "166 ns".into(),
            needs_you: false,
            needs_reason: String::new(),
            turn_status: "completed".into(),
            time_display: "2m".into(),
            provider: "claude".into(),
            pinned: false,
            has_worktree: false,
            has_fork: false,
            has_handoff: false,
            has_pr: false,
            ..Default::default()
        },
    ];
    let mut rt = rune::Runtime::new(s, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    rt.frame(0.35);

    assert!(rt.presented("sidebar-surface-menu").is_some(), "Synara v popover must render");
    assert!(rt.presented("ssm-synara").is_some());
    assert!(rt.presented("ssm-hubs").is_some());
    assert!(rt.presented("ssm-alto").is_some());
    assert!(rt.presented("sidebar-search-bar").is_some(), "sidebar search bar must render");
    assert!(rt.presented("pnest-t1").is_none(), "non-matching thread must be filtered out");
    assert!(rt.presented("pnest-t2").is_some(), "matching thread must stay visible");

    // Now verify Settings › Synara Alto (Pro) with live Polar plans renders Subscribe buttons.
    let mut s2 = crate::state::ShellState::default();
    s2.dark_theme = true;
    s2.tour_step = -1;
    s2.onboarding_step = -1;
    s2.surface = "settings".into();
    s2.settings_section = "alto".into();
    s2.billing_status = "loaded".into();
    s2.billing_available = true;
    s2.billing_can_checkout = true;
    s2.billing_plans = vec![
        crate::state::BillingPlan { interval: "month".into(), amount_minor: 2000, currency: "USD".into() },
        crate::state::BillingPlan { interval: "year".into(), amount_minor: 19200, currency: "USD".into() },
    ];
    let mut rt2 = rune::Runtime::new(s2, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt2.frame(0.0);
    rt2.frame(0.35);
    assert!(rt2.presented("sb-alto").is_some());
    assert!(rt2.presented("sb-alto-sub-month").is_some());
    assert!(rt2.presented("sb-alto-sub-year").is_some());
}

#[test]
fn archived_canvas_stops_edits_and_large_pages_only_patch_the_changed_frame() {
    use crate::design_canvas::{CanvasEditorState, apply_frame_drag};
    let frames: Vec<_> = (0..50).map(|i| serde_json::json!({"id": format!("f{i}")})).collect();
    let mut document = serde_json::json!({
        "work": {"id": "large", "pages": [{"id": "p1", "frames": frames}]}
    });
    let mut editor = CanvasEditorState::default();
    assert!(editor.load_document(&document));
    let patch = editor.frame_patch("f49").unwrap();
    assert_eq!(patch["frames"].as_array().unwrap().len(), 1);
    assert_eq!(patch["frames"][0]["id"], "f49");
    apply_frame_drag(&mut editor, "f49", rune::Phase::Down, 0.0, 0.0);
    document["work"]["readOnly"] = serde_json::json!(true);
    assert!(editor.load_document(&document));
    assert!(editor.read_only);
    assert!(editor.drag_frame_origin.is_none());
    apply_frame_drag(&mut editor, "f49", rune::Phase::Move, 100.0, 100.0);
    assert_eq!(editor.frame_patch("f49").unwrap(), patch);
}

#[test]
fn design_canvas_camera_parser_and_headless_editor_render() {
    use crate::design_canvas::{
        DesignViewport, fit_design_canvas, parse_canvas_list, parse_canvas_work, zoom_design_canvas,
    };

    // Camera zoom invariants: anchor point stays invariant in world space & zoom stays clamped.
    let vp = DesignViewport { x: 40.0, y: 50.0, zoom: 1.0 };
    let z2 = zoom_design_canvas(&vp, 140.0, 150.0, 2.0);
    assert!((z2.zoom - 2.0).abs() < 1e-6);
    assert!((z2.x - (-60.0)).abs() < 1e-6);
    assert!((z2.y - (-50.0)).abs() < 1e-6);
    let clamped = zoom_design_canvas(&vp, 0.0, 0.0, 999.0);
    assert_eq!(clamped.zoom, 8.0);
    let clamped_min = zoom_design_canvas(&vp, 0.0, 0.0, -5.0);
    assert_eq!(clamped_min.zoom, 0.05);

    // Parser round-trip against upstream canvas.list / canvas.get shapes.
    let works = parse_canvas_list(&serde_json::json!({
        "works": [{
            "id": "w1", "title": "Landing", "pageCount": 2, "frameCount": 3,
            "folderId": "folder", "preview": {"width": 340, "height": 240}
        }]
    }));
    assert_eq!(works.len(), 1);
    assert_eq!(works[0].title, "Landing");
    assert_eq!(works[0].folder_id.as_deref(), Some("folder"));
    assert_eq!(works[0].preview.as_ref().unwrap().width, 340.0);
    let (title, pages) = parse_canvas_work(&serde_json::json!({
        "work": {
            "title": "Landing",
            "pages": [{
                "id": "p1",
                "title": "Home",
                "viewport": { "x": 10.0, "y": 20.0, "zoom": 0.75 },
                "frames": [{
                    "id": "f1",
                    "title": "Hero",
                    "x": 0.0,
                    "y": 0.0,
                    "width": 400.0,
                    "height": 300.0,
                    "revision": 1,
                    "style": "background:#161616;",
                    "layers": { "roots": [], "nodes": [] }
                }]
            }]
        }
    })).expect("valid work parses");
    assert_eq!(title, "Landing");
    assert_eq!(pages.len(), 1);
    let fit = fit_design_canvas(&pages[0].frames, 800.0, 600.0, 48.0);
    assert!(fit.zoom >= 0.05 && fit.zoom <= 1.5);

    // Headless render of the full Synara Design editor surface.
    let mut s = crate::state::ShellState::default();
    s.dark_theme = true;
    s.tour_step = -1;
    s.onboarding_step = -1;
    s.surface = "design".into();
    s.canvas.unlocked_local = true;
    let mut rt = rune::Runtime::new(s, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    rt.frame(0.35);
    assert!(rt.presented("design-editor").is_some());
    assert!(rt.presented("dc-frame-frame-hero").is_some());
    assert!(rt.presented("dc-frame-frame-card").is_some());
    assert!(rt.presented("dc-inspector").is_some());
    assert!(rt.presented("dc-floating-toolbar").is_some());
    assert!(rt.presented("dc-export-png").is_some());

    // Drag frame, pan stage, wheel zoom, layout payload, and real PNG export on disk.
    let mut cs = crate::design_canvas::CanvasEditorState::starter_workspace();
    crate::design_canvas::apply_frame_drag(&mut cs, "frame-hero", rune::Phase::Down, 0.0, 0.0);
    crate::design_canvas::apply_frame_drag(&mut cs, "frame-hero", rune::Phase::Move, 85.0, 42.5);
    crate::design_canvas::apply_frame_drag(&mut cs, "frame-hero", rune::Phase::Up, 85.0, 42.5);
    let hero = &cs.pages[0].frames[0];
    assert!((hero.x - 100.0).abs() < 1e-4);
    assert!((hero.y - 50.0).abs() < 1e-4);

    // Stage pan & wheel zoom.
    let orig_vx = cs.pages[0].viewport.x;
    let orig_vy = cs.pages[0].viewport.y;
    crate::design_canvas::apply_stage_pan(&mut cs, rune::Phase::Down, 0.0, 0.0);
    crate::design_canvas::apply_stage_pan(&mut cs, rune::Phase::Move, 20.0, -15.0);
    crate::design_canvas::apply_stage_pan(&mut cs, rune::Phase::Up, 20.0, -15.0);
    assert!((cs.pages[0].viewport.x - (orig_vx + 20.0)).abs() < 1e-4);
    assert!((cs.pages[0].viewport.y - (orig_vy - 15.0)).abs() < 1e-4);
    let before_z = cs.pages[0].viewport.zoom;
    assert!(crate::design_canvas::apply_stage_wheel(&mut cs, 0.0, -50.0, 200.0, 150.0, true));
    assert!(cs.pages[0].viewport.zoom > before_z);

    cs.active_work_id = "work-123".into();
    let payload = cs.frame_patch("frame-hero").unwrap();
    assert!(payload.get("viewport").is_none());
    assert_eq!(payload["frames"][0]["id"], "frame-hero");
    assert_eq!(payload["workId"], "work-123");
    assert!(payload["frames"][0]["width"].is_i64());
    assert!(payload["frames"][0]["height"].is_i64());
    assert_eq!(payload["frames"].as_array().unwrap().len(), 1);

    // Page PNG uses the visible union with 32px padding on each side.
    let out_png = std::env::temp_dir().join("synara-design-export-test.png");
    let _ = std::fs::remove_file(&out_png);
    let (w, h) = crate::design_canvas::export_page_png(&cs.pages[0], &out_png)
        .expect("export_page_png succeeds");
    assert_eq!((w, h), (704, 354));
    let bytes = std::fs::read(&out_png).expect("png file exists");
    assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
    let png = image::load_from_memory(&bytes).unwrap().to_rgba8();
    assert_eq!(png.get_pixel(0, 0).0, [245, 245, 244, 255]);
    cs.pages[0].frames[1].x = 12_000.0;
    let (width, _) = crate::design_canvas::export_page_png(&cs.pages[0], &out_png).unwrap();
    assert_eq!(width, 8192);
    let wide = image::open(&out_png).unwrap().to_rgba8();
    assert_eq!(wide.get_pixel(width - 60, 80).0, [24, 24, 24, 255]);
    let _ = std::fs::remove_file(&out_png);
}

#[test]
fn rich_composer_mentions_browser_dock_and_provider_quota() {
    // 1. Composer @ mention extraction & completion
    assert_eq!(crate::composer::active_mention_query("fix @src/ma"), Some((4, "src/ma")));
    assert_eq!(crate::composer::active_mention_query("@Cargo"), Some((0, "Cargo")));
    assert_eq!(crate::composer::active_mention_query("email@example.com"), None);
    assert_eq!(crate::composer::active_mention_query("hello @done now"), None);
    assert_eq!(
        crate::composer::apply_mention_completion("check @ma", 6, "src/main.rs"),
        "check @src/main.rs "
    );

    // 2. HTML title/text extractor for Browser dock pane
    let (title, body) = crate::commands::extract_html_title_and_text(
        "<html><head><title>Synara App</title></head><body><h1>Hello</h1><p>World</p></body></html>",
    );
    assert_eq!(title, "Synara App");
    assert!(body.contains("Hello") && body.contains("World"));

    // 3. Provider quota parser ("Left on Devin, weekly")
    let q = crate::commands::parse_provider_quota_tile(&serde_json::json!([
        {
            "provider": "devin",
            "limits": [{ "label": "weekly", "remainingPercent": 72.4, "resetsAt": "2026-12-20T00:00:00Z" }]
        }
    ]))
    .expect("parses devin quota");
    assert_eq!(q.0, "Left on Devin, weekly");
    assert_eq!(q.1, "72%");
    assert!(q.2.starts_with("Resets "));

    let q_used = crate::commands::parse_provider_quota_tile(&serde_json::json!([
        {
            "provider": "claudeAgent",
            "limits": [{ "label": "5h", "usedPercent": 35.0 }]
        }
    ]))
    .expect("falls back to 100 - usedPercent");
    assert_eq!(q_used.0, "Left on Claude, 5h");
    assert_eq!(q_used.1, "65%");
    assert!(crate::commands::parse_provider_quota_tile(&serde_json::json!({})).is_none());

    // 4. Headless render: @ mention popover in composer & Browser dock pane
    let mut s = crate::state::ShellState::default();
    s.dark_theme = true;
    s.tour_step = -1;
    s.onboarding_step = -1;
    s.surface = "chat".into();
    s.projects = vec![crate::state::ProjectRow {
        id: "p1".into(),
        name: "Rust-Synara".into(),
        root: env!("CARGO_MANIFEST_DIR").into(),
        kind: "git".into(),
        ..Default::default()
    }];
    s.prompt = rune::TextEdit::new("inspect @Cargo");
    s.dock_panes = vec!["browser".into()];
    s.dock_active = "browser".into();
    let mut rt = rune::Runtime::new(s, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    rt.frame(0.35);
    assert!(rt.presented("composer-mentions-popover").is_some());
    assert!(rt.presented("dock-browser").is_some());
    assert!(rt.presented("dock-browser-url-input").is_some());
    assert!(rt.presented("dock-browser-open-ext").is_some());
}

#[test]
fn sent_message_reserve_survives_settle_and_releases_to_normal_follow() {
    use crate::state::{MessageId, MessageRow, ShellState};
    let mut s = ShellState::default();
    s.tour_step = -1;
    s.onboarding_step = -1;
    s.surface = "chat".into();
    s.selected_thread = Some("conversation".into());
    for n in 0..15 {
        s.messages.push(MessageRow {
            id: MessageId::Saved(n.to_string()), role: "user".into(),
            body: format!("Previous {n}"), created_at: n.to_string(),
        });
    }
    let mut rt = rune::Runtime::new(s, crate::view, (1200., 800.), rune::Env::new(true, 1.));
    rt.frame(0.);
    rt.update(|s, tx| {
        s.messages.push(MessageRow {
            id: MessageId::Pending("new".into()), role: "user".into(),
            body: "New question".into(), created_at: "t".into(),
        });
        crate::transcript_view::sent(s, "new".into(), tx);
    });
    rt.frame(0.1);
    let top = rt.presented("transcript").unwrap().0[1];
    let anchor = rt.presented("msg-15").unwrap().0[1];
    assert!((anchor - top - 16.).abs() < 1., "anchor {anchor}, top {top}");
    rt.update(|s, _| {
        s.messages[15].id = MessageId::Saved("new".into());
        s.messages.push(MessageRow {
            id: MessageId::Saved("reply".into()), role: "assistant".into(),
            body: "Reply".into(), created_at: "u".into(),
        });
    });
    rt.frame(0.2);
    assert_eq!(rt.presented("msg-15").unwrap().0[1], anchor);
    rt.update(|s, _| s.messages[16].body = "Long response. ".repeat(900));
    rt.frame(0.3);
    assert_eq!(rt.scroll_at_bottom("transcript"), Some(true));
    rt.update(|_, tx| {
        tx.release_stick_bottom("transcript");
        tx.scroll_key_to("msg-10", 16.);
    });
    rt.frame(0.4);
    let reading = rt.presented("msg-10").unwrap().0[1];
    rt.update(|s, _| s.messages[16].body.push_str(&"More. ".repeat(1000)));
    rt.frame(0.5);
    assert_eq!(rt.presented("msg-10").unwrap().0[1], reading);
    assert_eq!(rt.scroll_pinned("transcript"), Some(false));
}

#[test]
fn transcript_tail_window_bounds_2000_messages() {
    let mut s = crate::state::ShellState::default();
    s.dark_theme = true;
    s.tour_step = -1;
    s.onboarding_step = -1;
    s.surface = "chat".into();
    s.selected_thread = Some("long-2k".into());
    for i in 0..2000 {
        s.messages.push(crate::state::MessageRow {
            id: Default::default(),
            role: if i % 2 == 0 { "user" } else { "assistant" }.into(),
            body: format!("Message #{i}: Reviewing Rust diff.\nfn step_{i}(x: usize) -> usize {{ x + {i} }}"),
            created_at: "2026-12-08T00:00:00Z".into(),
        });
    }
    let mut rt = rune::Runtime::new(s, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    assert!(rt.presented("transcript-load-earlier").is_some());
    assert!(rt.presented("msg-1999").is_some());
    assert!(rt.presented("msg-0").is_none());
}

#[test]
fn translucent_sidebar_material_and_appearance_toggle() {
    let mut s = crate::state::ShellState::default();
    assert!(crate::translucent_sidebar_on(&s));
    s.dark_theme = true;
    s.tour_step = -1;
    s.onboarding_step = -1;
    s.surface = "chat".into();
    let mut rt = rune::Runtime::new(s, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    assert!(rt.presented("sidebar").is_some());
    assert!(
        !rt.system_materials().is_empty(),
        "translucent sidebar must register SystemMaterial::Sidebar rects"
    );

    let mut s_set = crate::state::ShellState::default();
    s_set.dark_theme = true;
    s_set.tour_step = -1;
    s_set.onboarding_step = -1;
    s_set.surface = "settings".into();
    s_set.settings_section = "appearance".into();
    let mut rt_set = rune::Runtime::new(s_set, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt_set.frame(0.0);
    assert!(rt_set.presented("setting-translucent-sidebar").is_some());
    assert!(!rt_set.system_materials().is_empty());

    let mut s_off = crate::state::ShellState::default();
    s_off.dark_theme = true;
    s_off.tour_step = -1;
    s_off.onboarding_step = -1;
    s_off.settings_toggles.insert("translucent-sidebar".into(), false);
    assert!(!crate::translucent_sidebar_on(&s_off));
    let mut rt_off = rune::Runtime::new(s_off, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt_off.frame(0.0);
    assert!(
        rt_off.system_materials().is_empty(),
        "opaque sidebar mode must not register system materials"
    );
}

#[test]
fn obscura_ego_lite_plugins_and_composer_chips_render() {
    let mut s = crate::state::ShellState::default();
    s.dark_theme = true;
    s.tour_step = -1;
    s.onboarding_step = -1;
    s.surface = "chat".into();
    s.dock_panes = vec!["browser".into()];
    s.dock_active = "browser".into();
    s.projects.push(crate::state::ProjectRow {
        id: "p1".into(),
        name: "synara".into(),
        root: "/tmp/synara".into(),
        kind: "project".into(),
        ..Default::default()
    });
    let mut rt = rune::Runtime::new(s, crate::view, (1320.0, 820.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    assert!(rt.presented("dock-br-ego-lite").is_some(), "Ego Lite dock badge must render");
    assert!(rt.presented("dock-br-eng-obscura").is_none(), "No manual engine switcher pills");
    assert!(rt.presented("dock-br-eng-webview").is_none(), "WKWebView is automatic fallback only");
    assert!(rt.presented("projchip-host").is_some(), "This computer chip must render");
    assert!(rt.presented("projchip-branch").is_some(), "Git branch chip must render");
    assert!(rt.presented("projchip-mode").is_some(), "Worktree/Local/Temporary chip must render");
    assert!(rt.presented("proj-pin-p1").is_some(), "Sidebar project pin button must render");
    assert!(rt.presented("proj-cr-p1").is_some(), "Sidebar project code review button must render");
    assert!(rt.presented("proj-term-p1").is_some(), "Sidebar project terminal button must render");
    assert!(rt.presented("proj-new-p1").is_some(), "Sidebar project new thread button must render");

    let mut sp = crate::state::ShellState::default();
    sp.dark_theme = true;
    sp.tour_step = -1;
    sp.onboarding_step = -1;
    sp.surface = "plugins".into();
    sp.plugin_capabilities = vec![crate::state::ProviderCapabilityRow {
        provider: "codex".into(),
        plugins: true,
        skills: false,
        resolved: true,
    }];
    sp.plugin_rows = vec![
        crate::state::PluginCatalogRow {
            id: "devin-review".into(),
            name: "devin-review".into(),
            display_name: "Devin Review".into(),
            installed: true,
            ..Default::default()
        },
        crate::state::PluginCatalogRow {
            id: "browser-obscura".into(),
            name: "browser-obscura".into(),
            display_name: "Obscura Browser".into(),
            installed: true,
            ..Default::default()
        },
    ];
    let mut rtp = rune::Runtime::new(sp, crate::view, (1320.0, 820.0), rune::Env::new(true, 1.0));
    rtp.frame(0.0);
    assert!(rtp.presented("plugins-surface").is_some(), "Plugins surface must render");
    assert!(rtp.presented("plugin-row-devin-review").is_some(), "Featured plugin row must render");
    assert!(rtp.presented("plugin-row-browser-obscura").is_some(), "Obscura/Ego Lite plugin row must render");

    let mut sc = crate::state::ShellState::default();
    sc.dark_theme = true;
    sc.tour_step = -1;
    sc.onboarding_step = -1;
    sc.surface = "settings".into();
    sc.settings_section = "computer".into();
    let mut rtc = rune::Runtime::new(sc, crate::view, (1320.0, 820.0), rune::Env::new(true, 1.0));
    rtc.frame(0.0);
    assert!(rtc.presented("sb-computer-browser").is_some(), "Settings > Computer use browser runtime card must render");
    assert!(rtc.presented("sb-comp-eng-obscura").is_none(), "No manual switcher in Settings");
}

#[test]
fn synara_mods_composer_band_dock_and_catalog_render() {
    // Default fresh state has zero enabled mods so Home matches Electron 1:1.
    let mut s_default = crate::state::ShellState::default();
    s_default.tour_step = -1;
    s_default.onboarding_step = -1;
    let mut rt_def = rune::Runtime::new(s_default, crate::view, (1320.0, 820.0), rune::Env::new(true, 1.0));
    rt_def.frame(0.0);
    assert!(rt_def.presented("mod-band-token-weather-0").is_none(), "No mod bands should render by default");

    // When mods are enabled, composer.band and dock.pane render natively.
    let mut s = crate::state::ShellState::default();
    s.dark_theme = true;
    s.tour_step = -1;
    s.onboarding_step = -1;
    s.mod_slots = crate::mods_ui::builtin_preview_slots(0);
    s.dock_panes = vec!["mods".into()];
    s.dock_active = "mods".into();
    let mut rt = rune::Runtime::new(s, crate::view, (1320.0, 820.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    assert!(rt.presented("mod-band-token-weather-0").is_some(), "Token Weather composer.band must render");
    assert!(rt.presented("dock-mods-pane").is_some(), "Mods dock pane must render");
    assert!(rt.presented("dock-mod-card-token-weather-0").is_some(), "Token Weather dock card must render");
    assert!(rt.presented("dock-mod-card-blast-radius-1").is_some(), "Blast Radius dock card must render");

    let mut sm = crate::state::ShellState::default();
    sm.dark_theme = true;
    sm.tour_step = -1;
    sm.onboarding_step = -1;
    sm.surface = "plugins".into();
    sm.plugins_tab = "mods".into();
    let mut rtm = rune::Runtime::new(sm, crate::view, (1320.0, 820.0), rune::Env::new(true, 1.0));
    rtm.frame(0.0);
    assert!(rtm.presented("plugins-tab-mods").is_some(), "Mods tab must render in Plugins & Skills");
    assert!(rtm.presented("mod-card-token-weather").is_some(), "Token Weather mod card must render");
    assert!(rtm.presented("mod-card-blast-radius").is_some(), "Blast Radius mod card must render");
    assert!(rtm.presented("mod-toggle-blast-radius").is_some(), "Mod capability approval toggle must render");
}

// =============================================================================
// Historical Bug Regression Properties (git log -> executable property tests)
// & Implicit Invariant Proofs / Counterexample Guards
// =============================================================================

#[test]
fn prop_hist_838ed4245_no_backend_unreachable_status_bar() {
    // Regression for commit 838ed4245: backend-unreachable status bar must never mount
    // regardless of s.status text or active surface.
    let statuses = [
        "backend unreachable — retrying…",
        "reconnecting",
        "offline",
        "",
        "error: connection refused",
    ];
    let surfaces = ["home", "chat", "settings", "inbox", "plugins"];
    for status in statuses {
        for surface in surfaces {
            let mut s = crate::state::ShellState::default();
            s.onboarding_step = -1;
            s.tour_step = -1;
            s.surface = surface.into();
            s.status = status.into();
            let mut rt = rune::Runtime::new(s, crate::view, (1280.0, 800.0), rune::Env::new(true, 1.0));
            rt.frame(0.0);
            assert!(
                rt.presented("backend-unreachable").is_none()
                    && rt.presented("status-bar").is_none(),
                "status bar must never mount for status={status:?} surface={surface:?}"
            );
        }
    }
}

#[test]
fn prop_hist_0a4b4cf76_5cd77f7cc_hero_exact_scale_terracotta_and_determinism() {
    // Regression for commits 0a4b4cf76, 6db4733f5, 5cd77f7cc:
    // 1. Exact display scale dimensions (w*scale, h*scale), no implicit downscale.
    // 2. Every pixel has alpha == 255 (fully opaque).
    // 3. Deterministic bit-exact output across repeated calls.
    // 4. Terracotta hue (R > B on colored dots, never blue #3b82f6).
    for &(w, h, scale, dark) in &[
        (120u32, 80u32, 1usize, true),
        (120, 80, 2, true),
        (120, 80, 2, false),
        (240, 160, 1, false),
    ] {
        let accent = if dark { (242, 97, 45) } else { (199, 70, 20) };
        let s1 = crate::hero_scene::build_hero_scene_themed(w as f64, h as f64, accent, &[], dark, scale);
        let s2 = crate::hero_scene::build_hero_scene_themed(w as f64, h as f64, accent, &[], dark, scale);
        let exp_w = ((w as usize / scale).max(1) * scale) as u32;
        let exp_h = ((h as usize / scale).max(1) * scale) as u32;
        assert_eq!((s1.width, s1.height), (exp_w, exp_h));
        assert_eq!(s1.rgba.len(), (s1.width * s1.height * 4) as usize);
        assert_eq!(s1.rgba, s2.rgba, "hero_scene must be bit-exact deterministic");
        assert!(s1.rgba.chunks_exact(4).all(|px| px[3] == 255), "all hero pixels must be opaque");
        // Verify terracotta tint: pixels significantly brighter than dark bg have R > B
        if dark {
            let colored: Vec<&[u8]> = s1
                .rgba
                .chunks_exact(4)
                .filter(|px| px[0] > 40 || px[2] > 40)
                .collect();
            assert!(!colored.is_empty(), "dark hero must render visible dots");
            assert!(
                colored.iter().all(|px| px[0] > px[2]),
                "dark hero dots must be terracotta (R > B), never blue"
            );
        }
    }
}

#[test]
fn prop_invariant_hero_sat_stray_dot_cleanup_matches_naive_exhaustively() {
    // Formal bounded equivalence proof: O(1) Summed-Area Table stray-dot cleanup
    // produces BIT-EXACT identical output to the original O(r^2) neighborhood loop
    // across all edge geometries (1x1, 1xN, Nx1, 2x2, rectangular, sparse & dense).
    const R: usize = 3;
    let mut rng = Rng(0x5A7_BEEF_1234);
    let shapes = [
        (1, 1),
        (1, 10),
        (10, 1),
        (2, 2),
        (3, 3),
        (4, 5),
        (7, 7),
        (17, 13),
        (32, 24),
    ];
    for &(cols, rows) in &shapes {
        for density in [0u32, 5, 20, 50, 95, 100] {
            let mut bits = vec![0u8; cols * rows];
            for b in &mut bits {
                *b = u8::from((rng.next_u64() % 100) < density as u64);
            }
            // Reference naive quadratic algorithm
            let mut naive = bits.clone();
            for row in 0..rows {
                let r0 = row.saturating_sub(R);
                let r1 = (row + R).min(rows - 1);
                for col in 0..cols {
                    if bits[row * cols + col] == 0 {
                        continue;
                    }
                    let c0 = col.saturating_sub(R);
                    let c1 = (col + R).min(cols - 1);
                    let mut neighbors = 0u32;
                    for nr in r0..=r1 {
                        for nc in c0..=c1 {
                            if (nr != row || nc != col) && bits[nr * cols + nc] != 0 {
                                neighbors += 1;
                            }
                        }
                    }
                    if neighbors == 0 {
                        naive[row * cols + col] = 0;
                    }
                }
            }
            // SAT algorithm used in hero_scene.rs
            let sat_w = cols + 1;
            let mut sat = vec![0u32; (rows + 1) * sat_w];
            for row in 0..rows {
                let mut row_acc = 0u32;
                let src = &bits[row * cols..(row + 1) * cols];
                let prev_off = row * sat_w;
                let cur_off = (row + 1) * sat_w;
                for col in 0..cols {
                    row_acc += src[col] as u32;
                    sat[cur_off + col + 1] = sat[prev_off + col + 1] + row_acc;
                }
            }
            let mut clean = bits.clone();
            for row in 0..rows {
                let r0 = row.saturating_sub(R) * sat_w;
                let r1 = ((row + R + 1).min(rows)) * sat_w;
                let clean_row = &mut clean[row * cols..(row + 1) * cols];
                let bits_row = &bits[row * cols..(row + 1) * cols];
                for col in 0..cols {
                    if bits_row[col] == 0 {
                        continue;
                    }
                    let x0 = col.saturating_sub(R);
                    let x1 = (col + R + 1).min(cols);
                    let count = sat[r1 + x1] + sat[r0 + x0] - sat[r0 + x1] - sat[r1 + x0];
                    if count <= 1 {
                        clean_row[col] = 0;
                    }
                }
            }
            assert_eq!(
                clean, naive,
                "SAT stray-dot cleanup diverged from naive at shape=({cols},{rows}) density={density}"
            );
        }
    }
}

#[test]
fn prop_hist_253f698d5_terminal_sgr_state_survives_scrollback() {
    // SGR state is part of terminal emulation, not of a discarded line prefix: colors
    // and bold started hundreds of lines ago must still apply to visible scrollback.
    let mut long_red = String::from("\x1b[1;31m");
    for i in 0..260 {
        long_red.push_str(&format!("line {i}\n"));
    }
    let mut terminal = crate::terminal_emulator::TerminalEmulator::new(24, 80);
    terminal.process(&long_red);
    let screen = terminal.screen();
    let (rows, cols) = screen.size();
    let mut saw_text = false;
    for row in 0..rows.get() {
        for col in 0..cols.get() {
            if screen.cell(row, col).is_some_and(|cell| cell.has_contents()) {
                let cell = screen.cell(row, col).unwrap();
                assert!(cell.bold(), "inherited bold must survive scrollback");
                assert_eq!(cell.fgcolor(), vt100::Color::Idx(1), "inherited red fg must survive scrollback");
                saw_text = true;
                break;
            }
        }
        if saw_text {
            break;
        }
    }
    assert!(saw_text);
}

#[test]
fn prop_hist_c3b349db4_phase_summary_total_and_capitalization() {
    // Regression for commits c3b349db4, 42493426b, 848b37c2e:
    // phase_summary never panics, capitalizes first char when non-empty, and handles arbitrary tool mixes.
    let kinds = ["shell", "bash", "read", "edit", "search", "grep", "web", "custom"];
    let mut rng = Rng(0xF4A5_E001);
    for n in 0..=20usize {
        let mut s = crate::state::ShellState::default();
        for i in 0..n {
            s.tools.push(crate::state::ToolRow {
                activity_kind: "command_execution".into(),
                turn_id: String::new(),
                sequence: None,
                tool_call_id: format!("t-{i}"),
                tool_name: kinds[rng.range(kinds.len())].into(),
                label: format!("op {i}"),
                command: String::new(),
                output: String::new(),
                status: "done".into(),
                created_at: String::new(),
            });
        }
        let idxs: Vec<usize> = (0..n).collect();
        let summary = crate::phase_summary(&s, &idxs);
        if n > 0 {
            assert!(!summary.is_empty());
            let first = summary.chars().next().unwrap();
            assert!(
                first.is_uppercase() || first.is_ascii_digit(),
                "phase_summary must start capitalized: {summary:?}"
            );
        }
    }
}

#[test]
fn prop_invariant_onboarding_exclusive_view_isolation() {
    // Invariant: onboarding_step >= 0 renders ONLY onboarding-underlay (never mounts sidebar/hero);
    // onboarding_step == -1 renders app shell with sidebar (never mounts onboarding-underlay).
    for step in 0..=6 {
        let mut s = crate::state::ShellState::default();
        s.onboarding_step = step;
        s.tour_step = -1;
        let mut rt = rune::Runtime::new(s, crate::view, (1280.0, 800.0), rune::Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(
            rt.presented("onboarding-underlay").is_some(),
            "step={step} must present onboarding-underlay"
        );
        assert!(
            rt.presented("sidebar").is_none(),
            "step={step} must not mount main sidebar under opaque onboarding"
        );
    }
    let mut s = crate::state::ShellState::default();
    s.onboarding_step = -1;
    s.tour_step = -1;
    let mut rt = rune::Runtime::new(s, crate::view, (1280.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    assert!(rt.presented("onboarding-underlay").is_none());
    assert!(rt.presented("sidebar").is_some());
}

#[test]
fn prop_invariant_same_url_origin_security_and_equivalence() {
    // Security invariant for cookie forwarding in ws_client::same_url_origin:
    // reflexive on valid http(s), symmetric, case-insensitive host, rejects spoofing & schemes.
    let valid = [
        "http://127.0.0.1:8080/api/x",
        "http://LOCALHOST:3000/ws",
        "https://example.com:443/a",
        "https://example.com/b",
    ];
    for a in valid {
        assert!(crate::ws_client::same_url_origin(a, a), "must be reflexive: {a}");
        for b in valid {
            assert_eq!(
                crate::ws_client::same_url_origin(a, b),
                crate::ws_client::same_url_origin(b, a),
                "must be symmetric: {a} vs {b}"
            );
        }
    }
    assert!(crate::ws_client::same_url_origin("https://EXAMPLE.COM:443/a", "https://example.com/b"));
    assert!(crate::ws_client::same_url_origin("http://localhost:80/a", "http://localhost/b"));
    // Spoofing & cross-origin rejections
    let spoof_pairs = [
        ("http://127.0.0.1:8080/a", "https://127.0.0.1:8080/a"),
        ("http://127.0.0.1:8080/a", "http://127.0.0.1:8081/a"),
        ("http://localhost:8080/a", "http://localhost.evil.com:8080/a"),
        ("http://localhost:8080/a", "http://localhost@evil.com:8080/a"),
        ("javascript:alert(1)", "http://localhost:8080"),
        ("not-a-url", "http://localhost:8080"),
    ];
    for (a, b) in spoof_pairs {
        assert!(
            !crate::ws_client::same_url_origin(a, b),
            "must reject spoof/cross-origin: {a} vs {b}"
        );
    }
}

#[test]
fn prop_invariant_composer_mention_utf8_and_roundtrip() {
    // Invariant: active_mention_query never panics on arbitrary UTF-8, always returns a valid
    // char boundary pointing to '@', and apply_mention_completion produces a string ending with "@{ins} ".
    let mut rng = Rng(0xC049_05E2);
    let pieces = ["hello", " ", "\t", "\n", "@", "foo", "café", "🦀", "a@b", "Cargo.toml"];
    for _ in 0..300 {
        let mut s = String::new();
        for _ in 0..rng.range(8) + 1 {
            s.push_str(pieces[rng.range(pieces.len())]);
        }
        if let Some((at, q)) = crate::composer::active_mention_query(&s) {
            assert!(s.is_char_boundary(at));
            assert_eq!(&s[at..at + 1], "@");
            assert!(!q.chars().any(char::is_whitespace));
            assert_eq!(&s[at + 1..], q);
            let completed = crate::composer::apply_mention_completion(&s, at, "main.rs");
            assert!(completed.ends_with("@main.rs "));
            assert!(crate::composer::active_mention_query(&completed).is_none());
        }
    }
}

#[test]
fn prop_automation_overlays_track_window_size() {
    let mut s = crate::state::ShellState::default();
    s.tour_step = -1;
    s.onboarding_step = -1;
    s.surface = "automations".into();
    s.automation_dialog_open = true;
    let mut rt = rune::Runtime::new(s, crate::view, (1600.0, 1200.0), rune::Env::new(false, 1.0));
    rt.frame(0.0);
    rt.frame(0.35);
    assert_eq!(rt.presented("automation-dialog-overlay").expect("dialog overlay").0, [0.0, 0.0, 1600.0, 1200.0]);
    let card = rt.presented("automation-dialog-card").expect("dialog card").0;
    assert_eq!(card[0], 416.0);
    // Each review warning adds a row. Center the measured card.
    assert_eq!(card[1], (1200.0 - card[3]) / 2.0);
    let create = rt.presented("automation-dialog-create").expect("create button").0;
    assert!(create[1] + create[3] <= card[1] + card[3], "create button below the dialog card");
    assert!(create[0] + create[2] <= card[0] + card[2], "create button overflows the dialog card");

    let mut s = crate::state::ShellState::default();
    s.tour_step = -1;
    s.onboarding_step = -1;
    s.surface = "automations".into();
    s.automation_delete_confirm = Some("a1".into());
    let mut rt = rune::Runtime::new(s, crate::view, (1600.0, 1200.0), rune::Env::new(false, 1.0));
    rt.frame(0.0);
    rt.frame(0.35);
    assert_eq!(rt.presented("automation-delete-overlay").expect("delete overlay").0, [0.0, 0.0, 1600.0, 1200.0]);
    assert_eq!(rt.presented("automation-delete-card").expect("delete card").0[0], 600.0);
    assert_eq!(rt.presented("automation-delete-card").expect("delete card").0[1], 520.0);
}
#[test]
fn prop_mates_intro_overlay_is_centered() {
    let mut s = crate::state::ShellState::default();
    s.tour_step = -1;
    s.onboarding_step = -1;
    s.mates_intro_open = true;
    let mut rt = rune::Runtime::new(s, crate::view, (1600.0, 1200.0), rune::Env::new(false, 1.0));
    rt.frame(0.0);
    assert_eq!(rt.presented("mates-intro-overlay").expect("mates intro overlay").0, [0.0, 0.0, 1600.0, 1200.0]);
    let card = rt.presented("mates-intro-card").expect("mates intro card").0;
    assert_eq!(card[0], 560.0);
    assert_eq!(card[1], 371.0);
    assert!(rt.presented("mates-intro-main").is_some());
}
#[test]
fn prop_account_menu_offers_upgrade_only_for_known_non_alto_plan() {
    let mut s = crate::state::ShellState::default();
    s.tour_step = -1;
    s.onboarding_step = -1;
    s.account_popover_open = true;
    s.account_state = "signed-in".into();
    s.billing_status = "loaded".into();
    s.billing_available = true;
    s.billing_access = "none".into();
    let mut rt = rune::Runtime::new(s, crate::view, (1200.0, 800.0), rune::Env::new(false, 1.0));
    rt.frame(0.0);
    assert!(rt.presented("account-upgrade-row").is_some());

    let mut s = crate::state::ShellState::default();
    s.tour_step = -1;
    s.onboarding_step = -1;
    s.account_popover_open = true;
    s.account_state = "signed-in".into();
    s.billing_status = "loaded".into();
    s.billing_available = true;
    s.billing_access = "granted".into();
    let mut rt = rune::Runtime::new(s, crate::view, (1200.0, 800.0), rune::Env::new(false, 1.0));
    rt.frame(0.0);
    assert!(rt.presented("account-usage-row").is_some());
}

#[test]
fn plugin_library_project_default_provider_fallback() {
    let mut s = crate::state::ShellState::default();
    s.projects = vec![crate::state::ProjectRow {
        id: "p1".into(),
        default_model_selection: serde_json::json!({"provider": "droid"}),
        ..Default::default()
    }];
    assert_eq!(crate::plugin_library_preferred_provider(&s), "droid");

    s.threads = vec![crate::state::ThreadRow {
        id: "t1".into(),
        project_id: "p1".into(),
        model_selection: serde_json::json!({"provider": "claudeAgent"}),
        ..Default::default()
    }];
    s.selected_thread = Some("t1".into());
    assert_eq!(crate::plugin_library_preferred_provider(&s), "claudeAgent");

    s.threads[0].model_selection = serde_json::json!({});
    assert_eq!(crate::plugin_library_preferred_provider(&s), "droid");
}

#[test]
fn provider_account_options_match_upstream_derivation_and_disablement() {
    let settings = json!({
        "providers": {
            "codex": {
                "accounts": [{"id": "work", "label": "Work"}],
                "selectedAccountId": "work"
            }
        },
        "providerInstances": {
            "claude_work": {"driver": "claudeAgent", "displayName": "Work", "enabled": true},
            "claude_off": {"driver": "claudeAgent", "displayName": "Off", "enabled": false},
            "codex_team": {"driver": "codex", "displayName": "Team", "enabled": true}
        }
    });
    let options = crate::derive_provider_account_options(&settings, &[]);
    let codex = options
        .iter()
        .filter(|option| option.provider == "codex")
        .collect::<Vec<_>>();
    assert!(codex.iter().any(|option| option.instance_id == "codex" && option.is_default));
    assert!(codex.iter().any(|option| option.instance_id == "codex_work" && option.label == "Work"));
    assert!(codex.iter().any(|option| option.instance_id == "codex_team" && option.label == "Team"));
    let claude_off = options
        .iter()
        .find(|option| option.instance_id == "claude_off")
        .expect("explicit Claude account");
    assert!(!claude_off.enabled);

    let disabled = vec!["claudeAgent".to_string()];
    let options = crate::derive_provider_account_options(&settings, &disabled);
    assert!(options
        .iter()
        .filter(|option| option.provider == "claudeAgent")
        .all(|option| !option.enabled));
    assert!(options
        .iter()
        .filter(|option| option.provider == "codex")
        .all(|option| option.enabled));
}

#[test]
fn new_chat_default_resolution_matches_upstream_account_rules() {
    let settings = json!({
        "providers": {
            "codex": {
                "accounts": [{"id": "work", "label": "Work"}],
                "selectedAccountId": "work"
            }
        },
        "providerInstances": {
            "claude_work": {"driver": "claudeAgent", "displayName": "Work", "enabled": true},
            "claude_off": {"driver": "claudeAgent", "displayName": "Off", "enabled": false}
        }
    });
    let mut s = crate::state::ShellState::default();
    s.provider_account_options = crate::derive_provider_account_options(&settings, &[]);
    s.default_provider = "claudeAgent".into();
    s.default_provider_instance_id = "claude_work".into();
    assert_eq!(crate::resolve_new_chat_default_instance_id(&s).as_deref(), Some("claude_work"));
    let selected = crate::selected_new_chat_account(&s).expect("selected Claude work account");
    assert_eq!(selected.instance_id, "claude_work");

    s.default_provider_instance_id = "claude_off".into();
    assert_eq!(crate::resolve_new_chat_default_instance_id(&s), None);
    assert!(crate::selected_new_chat_account(&s).is_none());

    s.default_provider_instance_id.clear();
    let selected = crate::selected_new_chat_account(&s).expect("provider default account");
    assert_eq!(selected.instance_id, "claudeAgent");

    s.default_provider = "codex".into();
    s.codex_selected_account_id = "work".into();
    assert_eq!(crate::resolve_new_chat_default_instance_id(&s).as_deref(), Some("codex_work"));
    assert_eq!(crate::model_selection_instance_id_for_provider(&s, "codex"), "codex_work");
    assert_eq!(crate::model_selection_instance_id_for_provider(&s, "claudeAgent"), "claudeAgent");

    assert_eq!(crate::resolve_selected_codex_account_id(&settings), "work");
    let invalid_selection = json!({
        "providers": {
            "codex": {
                "accounts": [{"id": "work", "label": "Work"}],
                "selectedAccountId": "missing"
            }
        }
    });
    assert_eq!(crate::resolve_selected_codex_account_id(&invalid_selection), "default");

    let disabled = vec!["codex".to_string()];
    s.provider_account_options = crate::derive_provider_account_options(&settings, &disabled);
    assert_eq!(crate::resolve_new_chat_default_instance_id(&s), None);
    assert!(crate::selected_new_chat_account(&s).is_none());
}

#[test]
fn new_chat_default_settings_persist_upstream_keys_without_clobbering() {
    let mut object = serde_json::Map::new();
    object.insert("uiDensity".into(), json!("compact"));
    object.insert("defaultProvider".into(), json!("claudeAgent"));
    object.insert("defaultProviderInstanceId".into(), json!(" claude_work "));
    assert_eq!(
        crate::read_new_chat_default_from_object(&object),
        ("claudeAgent".to_string(), "claude_work".to_string())
    );

    crate::insert_new_chat_default_into_object(&mut object, "codex", "");
    assert_eq!(object.get("defaultProvider").and_then(serde_json::Value::as_str), Some("codex"));
    assert_eq!(object.get("defaultProviderInstanceId").and_then(serde_json::Value::as_str), Some(""));
    assert_eq!(object.get("uiDensity").and_then(serde_json::Value::as_str), Some("compact"));
}

#[test]
fn model_selection_options_use_provider_transport_keys() {
    assert_eq!(
        crate::commands::model_selection_options("codex", "gpt-5.5", Some("medium"), false, false, None),
        None
    );
    assert_eq!(
        crate::commands::model_selection_options("codex", "gpt-5.5", Some("xhigh"), true, false, None),
        Some(json!({"reasoningEffort":"xhigh","fastMode":true}))
    );
    assert_eq!(
        crate::commands::model_selection_options("claudeAgent", "claude-opus-4-8", Some("max"), true, false, None),
        Some(json!({"effort":"max","fastMode":true}))
    );
    assert_eq!(
        crate::commands::model_selection_options("pi", "pi-model", Some("minimal"), true, false, None),
        Some(json!({"thinkingLevel":"minimal"}))
    );
    assert_eq!(
        crate::commands::model_selection_options("grok", "grok-4.6", Some("low"), false, false, None),
        Some(json!({"reasoningEffort":"low"}))
    );
    assert_eq!(
        crate::commands::model_selection_options("grok", "grok-4.6", Some("none"), false, false, None),
        None
    );
    assert_eq!(
        crate::commands::model_selection_options("opencode", "openai/gpt-5", Some("xhigh"), true, false, None),
        Some(json!({"variant":"xhigh"}))
    );
    assert_eq!(
        crate::commands::model_selection_options("commandcode", "deepseek/deepseek-v4.1-flash", Some("low"), true, false, None),
        None
    );
}

#[test]
fn runtime_model_capabilities_drive_exact_transport_options() {
    let descriptor = json!({
        "slug":"zz-model",
        "supportedReasoningEfforts":[
            {"value":"low","label":"Low"},
            {"value":"high","label":"High"}
        ],
        "defaultReasoningEffort":"high",
        "supportsFastMode":false
    });
    assert_eq!(
        crate::commands::model_selection_options(
            "cursor",
            "zz-model",
            Some("high"),
            true,
            false,
            Some(&descriptor),
        ),
        Some(json!({"reasoningEffort":"high"}))
    );
    assert_eq!(
        crate::commands::model_selection_options(
            "cursor",
            "zz-model",
            Some("low"),
            true,
            false,
            Some(&descriptor),
        ),
        Some(json!({"reasoningEffort":"low"}))
    );

    let fast_descriptor = json!({
        "slug":"zz-model",
        "supportedReasoningEfforts":[
            {"value":"low","label":"Low"},
            {"value":"high","label":"High"}
        ],
        "defaultReasoningEffort":"high",
        "supportsFastMode":true
    });
    assert_eq!(
        crate::commands::model_selection_options(
            "cursor",
            "zz-model",
            Some("low"),
            true,
            false,
            Some(&fast_descriptor),
        ),
        Some(json!({"reasoningEffort":"low","fastMode":true}))
    );
    assert_eq!(
        crate::commands::model_selection_options(
            "cursor",
            "zz-model",
            Some("low"),
            false,
            false,
            Some(&fast_descriptor),
        ),
        Some(json!({"reasoningEffort":"low"})),
        "an untouched Cursor draft keeps the fast lane implicit"
    );

    assert_eq!(
        crate::commands::model_selection_options(
            "cursor",
            "zz-model",
            Some("low"),
            false,
            true,
            Some(&fast_descriptor),
        ),
        Some(json!({"reasoningEffort":"low","fastMode":false})),
        "an explicit fast-mode off choice is preserved for Cursor"
    );

    assert_eq!(
        crate::commands::model_selection_options(
            "cursor",
            "zz-model",
            Some("xhigh"),
            true,
            false,
            Some(&fast_descriptor),
        ),
        Some(json!({"reasoningEffort":"high","fastMode":true})),
        "unsupported efforts fall back to Cursor's effective default"
    );
}

#[test]
fn runtime_option_descriptors_override_legacy_effort_rows() {
    let descriptor = json!({
        "supportedReasoningEfforts": [
            {"value":"low","label":"Low"},
            {"value":"high","label":"High"}
        ],
        "defaultReasoningEffort": "high",
        "optionDescriptors": [{
            "id":"variant",
            "label":"Variant",
            "type":"select",
            "currentValue":"balanced",
            "options":[
                {"id":"balanced","label":"Balanced"},
                {"id":"thorough","label":"Thorough","isDefault":true}
            ]
        }]
    });
    let levels = crate::model_traits::descriptor_effort_levels("opencode", "openai/gpt-5", &descriptor)
        .expect("runtime option descriptor should produce a ladder");
    assert_eq!(
        levels.iter().map(|level| level.value.as_str()).collect::<Vec<_>>(),
        vec!["balanced", "thorough"]
    );
    assert_eq!(
        crate::model_traits::runtime_primary_select_key(Some(&descriptor)).as_deref(),
        Some("variant")
    );
    assert_eq!(crate::model_traits::default_effort_index(&levels), 1);
    assert_eq!(
        crate::model_traits::descriptor_current_effort(&descriptor).as_deref(),
        Some("balanced")
    );
    assert_eq!(
        crate::commands::model_selection_options(
            "opencode",
            "openai/gpt-5",
            Some("balanced"),
            false,
            false,
            Some(&descriptor),
        ),
        Some(json!({"variant":"balanced"}))
    );
}

#[test]
fn runtime_descriptor_lookup_stays_exact_per_instance() {
    let mut descriptors = std::collections::BTreeMap::new();
    descriptors.insert(
        ("cursor".to_string(), "cursor".to_string(), "zz-model".to_string()),
        json!({"slug":"zz-model","defaultReasoningEffort":"low"}),
    );
    descriptors.insert(
        ("cursor_work".to_string(), "cursor".to_string(), "zz-model".to_string()),
        json!({"slug":"zz-model","defaultReasoningEffort":"high"}),
    );
    assert_eq!(
        crate::model_traits::runtime_descriptor_for_model(
            &descriptors,
            "cursor_work",
            "cursor",
            "zz-model",
        )
        .expect("descriptor")["defaultReasoningEffort"],
        json!("high")
    );
    assert!(
        crate::model_traits::runtime_descriptor_for_model(
            &descriptors,
            "cursor_other",
            "cursor",
            "zz-model",
        )
        .is_none()
    );
    assert_eq!(
        crate::model_traits::runtime_descriptor_for_model(
            &descriptors,
            "cursor",
            "cursor",
            "zz-model-high",
        )
        .expect("collapsed descriptor")["defaultReasoningEffort"],
        json!("low"),
        "Cursor variant selections resolve to their collapsed base descriptor"
    );
}

#[test]
fn sticky_model_selection_settings_persist_upstream_keys_without_clobbering() {
    let mut object = serde_json::Map::new();
    object.insert("uiDensity".into(), json!("compact"));
    let mut selections = std::collections::BTreeMap::new();
    selections.insert(
        "codex_work".to_string(),
        crate::state::StickyModelSelection {
            provider: "codex".into(),
            instance_id: "codex_work".into(),
            slug: "gpt-5.3-codex".into(),
            options: None,
        },
    );
    crate::insert_sticky_model_selections_into_object(&mut object, &selections, "codex_work");
    assert_eq!(object.get("uiDensity").and_then(serde_json::Value::as_str), Some("compact"));
    assert_eq!(object.get("stickyActiveProvider").and_then(serde_json::Value::as_str), Some("codex_work"));
    let persisted = object
        .get("stickyModelSelectionByProvider")
        .and_then(serde_json::Value::as_object)
        .expect("sticky map persisted");
    assert_eq!(
        persisted["codex_work"],
        json!({"provider":"codex","instanceId":"codex_work","model":"gpt-5.3-codex"})
    );

    let (loaded, active) = crate::read_sticky_model_selections_from_object(&object);
    assert_eq!(active, "codex_work");
    assert_eq!(loaded["codex_work"].slug, "gpt-5.3-codex");

    let mut legacy = serde_json::Map::new();
    legacy.insert(
        "stickyModelSelectionByProvider".into(),
        json!({
            "antigravity": {"provider":"gemini","model":"gemini-3-pro"},
            "wrong_key": {"provider":"codex","instanceId":"codex_work","model":"gpt"}
        }),
    );
    let (loaded, _) = crate::read_sticky_model_selections_from_object(&legacy);
    assert_eq!(loaded["antigravity"].provider, "antigravity");
    assert!(!loaded.contains_key("wrong_key"));

    crate::insert_sticky_model_selections_into_object(&mut object, &std::collections::BTreeMap::new(), "");
    assert!(!object.contains_key("stickyModelSelectionByProvider"));
    assert!(!object.contains_key("stickyActiveProvider"));
    assert_eq!(object.get("uiDensity").and_then(serde_json::Value::as_str), Some("compact"));
}

#[test]
fn sticky_model_selection_drives_new_chat_instance_and_availability() {
    let settings = json!({
        "providers": {
            "codex": {
                "accounts": [{"id":"work","label":"Work"}],
                "selectedAccountId": "work"
            }
        }
    });
    let mut s = crate::state::ShellState::default();
    s.default_provider = "codex".into();
    s.codex_selected_account_id = "work".into();
    s.provider_account_options = crate::derive_provider_account_options(&settings, &[]);
    s.models = vec![
        crate::state::ModelOption { provider: "codex".into(), slug: "gpt-5.3-codex".into(), name: "GPT-5.3 Codex".into() },
        crate::state::ModelOption { provider: "claudeAgent".into(), slug: "claude-sonnet".into(), name: "Claude Sonnet".into() },
    ];
    s.sticky_model_selections.insert(
        "codex_work".into(),
        crate::state::StickyModelSelection {
            provider: "codex".into(),
            instance_id: "codex_work".into(),
            slug: "gpt-5.3-codex".into(),
            options: None,
        },
    );
    s.sticky_active_instance_id = "codex_work".into();

    assert!(crate::apply_sticky_model_selection(&mut s));
    assert!(s.model_explicit);
    assert_eq!(s.model_slug, "gpt-5.3-codex");
    assert_eq!(s.model_name, "GPT-5.3 Codex");
    assert_eq!(
        crate::model_selection_instance_id_for_model(&s, "codex", "gpt-5.3-codex"),
        "codex_work"
    );

    s.disabled_providers = vec!["codex".into()];
    assert!(crate::sticky_model_selection_for_new_chat(&s).is_none());
    assert!(!crate::apply_sticky_model_selection(&mut s));
    assert!(!s.model_explicit);
    s.disabled_providers.clear();
    s.selected_thread = Some("thread".into());
    assert!(crate::sticky_model_selection_for_new_chat(&s).is_none());
    s.model_explicit = true;
    assert!(!crate::apply_sticky_model_selection(&mut s));
    assert!(s.model_explicit);
}

#[test]
fn runtime_context_uses_sticky_instance_when_slugs_collide() {
    let settings = json!({
        "providers": {
            "codex": {"accounts": [{"id":"work","label":"Work"}], "selectedAccountId": "work"}
        }
    });
    let mut s = crate::state::ShellState::default();
    s.provider_account_options = crate::derive_provider_account_options(&settings, &[]);
    s.models = vec![
        crate::state::ModelOption { provider: "cursor".into(), slug: "shared-model".into(), name: "Wrong sibling".into() },
        crate::state::ModelOption { provider: "codex".into(), slug: "shared-model".into(), name: "Sticky model".into() },
    ];
    s.model_slug = "shared-model".into();
    s.sticky_model_selections.insert(
        "codex_work".into(),
        crate::state::StickyModelSelection {
            provider: "codex".into(),
            instance_id: "codex_work".into(),
            slug: "shared-model".into(),
            options: None,
        },
    );
    s.sticky_active_instance_id = "codex_work".into();
    s.model_runtime_descriptors.insert(
        ("cursor".into(), "cursor".into(), "shared-model".into()),
        json!({"supportedReasoningEfforts":[{"value":"low","label":"Low"}]}),
    );
    s.model_runtime_descriptors.insert(
        ("codex_work".into(), "codex".into(), "shared-model".into()),
        json!({"supportedReasoningEfforts":[{"value":"high","label":"High"}]}),
    );

    let (provider, instance_id, slug, descriptor) =
        crate::selected_model_runtime_context(&s).expect("sticky runtime context");
    assert_eq!(provider, "codex");
    assert_eq!(instance_id, "codex_work");
    assert_eq!(slug, "shared-model");
    assert_eq!(
        descriptor
            .and_then(|descriptor| descriptor.get("supportedReasoningEfforts"))
            .and_then(|rows| rows.get(0))
            .and_then(|row| row.get("value"))
            .and_then(serde_json::Value::as_str),
        Some("high")
    );
}

#[test]
fn runtime_context_uses_selected_thread_instance() {
    let mut s = crate::state::ShellState::default();
    s.selected_thread = Some("thread-1".into());
    s.model_slug = "shared-model".into();
    s.threads.push(crate::state::ThreadRow {
        id: "thread-1".into(),
        provider: "cursor".into(),
        model_selection: json!({
            "provider":"cursor",
            "instanceId":"cursor_project",
            "model":"shared-model"
        }),
        ..Default::default()
    });
    s.model_runtime_descriptors.insert(
        ("cursor_project".into(), "cursor".into(), "shared-model".into()),
        json!({"supportedReasoningEfforts":[{"value":"xhigh","label":"Extra High"}]}),
    );

    let (provider, instance_id, _, descriptor) =
        crate::selected_model_runtime_context(&s).expect("thread runtime context");
    assert_eq!(provider, "cursor");
    assert_eq!(instance_id, "cursor_project");
    assert_eq!(
        descriptor
            .and_then(|descriptor| descriptor.get("supportedReasoningEfforts"))
            .and_then(|rows| rows.get(0))
            .and_then(|row| row.get("value"))
            .and_then(serde_json::Value::as_str),
        Some("xhigh")
    );
}

#[test]
fn new_chat_landing_seeds_sticky_model_selection() {
    let settings = json!({
        "providers": {
            "codex": {
                "accounts": [{"id":"work","label":"Work"}],
                "selectedAccountId": "work"
            }
        }
    });
    let mut s = crate::state::ShellState::default();
    s.provider_account_options = crate::derive_provider_account_options(&settings, &[]);
    s.models = vec![crate::state::ModelOption {
        provider: "codex".into(),
        slug: "gpt-5.3-codex".into(),
        name: "GPT-5.3 Codex".into(),
    }];
    s.sticky_model_selections.insert(
        "codex_work".into(),
        crate::state::StickyModelSelection {
            provider: "codex".into(),
            instance_id: "codex_work".into(),
            slug: "gpt-5.3-codex".into(),
            options: None,
        },
    );
    s.sticky_active_instance_id = "codex_work".into();
    s.selected_thread = Some("thread".into());
    s.messages.push(crate::state::MessageRow {
        id: Default::default(),
        role: "user".into(),
        body: "existing".into(),
        created_at: String::new(),
    });

    crate::open_new_chat_landing(&mut s);

    assert_eq!(s.selected_thread, None);
    assert!(s.messages.is_empty());
    assert!(s.model_explicit);
    assert_eq!(s.model_slug, "gpt-5.3-codex");
    assert_eq!(s.model_name, "GPT-5.3 Codex");
}

#[test]
fn starred_model_settings_persist_presets_without_clobbering() {
    let mut object = serde_json::Map::new();
    object.insert("uiDensity".into(), json!("compact"));
    let presets = vec![
        crate::state::StarredModelPreset {
            provider: "codex".into(),
            instance_id: "codex_work".into(),
            slug: "gpt-5.3-codex".into(),
            effort: Some("high".to_string()),
            fast_mode: Some(true),
                    service_tier: None,
                    thinking: None,
        },
        crate::state::StarredModelPreset {
            provider: "claudeAgent".into(),
            instance_id: "claudeAgent".into(),
            slug: "claude-sonnet".into(),
            effort: None,
            fast_mode: None,
                    service_tier: None,
                    thinking: None,
        },
    ];

    crate::insert_starred_models_into_object(&mut object, &presets);
    assert_eq!(object.get("uiDensity").and_then(serde_json::Value::as_str), Some("compact"));
    let rows = object
        .get("starredModels")
        .and_then(serde_json::Value::as_array)
        .expect("starred rows persisted");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["instanceId"], json!("codex_work"));
    assert_eq!(rows[0]["effort"], json!("high"));
    assert_eq!(rows[0]["fastMode"], json!(true));
    assert!(rows[1].get("instanceId").is_none());
    assert_eq!(rows[1]["effort"], serde_json::Value::Null);

    let loaded = crate::read_starred_models_from_object(&object);
    assert_eq!(loaded, presets);

    let mut legacy = serde_json::Map::new();
    legacy.insert(
        "starredModels".into(),
        json!([
            {"provider":"gemini","model":"gemini-3-pro","effort":"xhigh","fastMode":false},
            {"provider":"gemini","model":"gemini-3-pro","effort":"max","fastMode":false},
            {"provider":"unknown","model":"ignored"}
        ]),
    );
    let loaded = crate::read_starred_models_from_object(&legacy);
    assert_eq!(loaded.len(), 2);
    assert_eq!(loaded[0].provider, "antigravity");
    assert_eq!(loaded[0].effort, Some("xhigh".to_string()));
    assert_eq!(loaded[1].effort, Some("max".to_string()));

    crate::insert_starred_models_into_object(&mut object, &[]);
    assert!(!object.contains_key("starredModels"));
    assert_eq!(object.get("uiDensity").and_then(serde_json::Value::as_str), Some("compact"));
}

#[test]
fn starred_toggle_pins_account_and_traits_then_removes_whole_slot() {
    let settings = json!({
        "providers": {
            "codex": {
                "accounts": [{"id":"work","label":"Work"}],
                "selectedAccountId": "work"
            }
        }
    });
    let mut s = crate::state::ShellState::default();
    s.default_provider = "codex".into();
    s.default_provider_instance_id = "codex_work".into();
    s.provider_account_options = crate::derive_provider_account_options(&settings, &[]);
    s.models = vec![crate::state::ModelOption {
        provider: "codex".into(),
        slug: "gpt-5.3-codex".into(),
        name: "GPT-5.3 Codex".into(),
    }];
    s.model_slug = "gpt-5.3-codex".into();
    s.sticky_model_selections.insert(
        "codex_work".into(),
        crate::state::StickyModelSelection {
            provider: "codex".into(),
            instance_id: "codex_work".into(),
            slug: "gpt-5.3-codex".into(),
            options: Some(json!({"reasoningEffort":"high","fastMode":true})),
        },
    );
    s.sticky_active_instance_id = "codex_work".into();

    crate::toggle_starred_model(&mut s, "codex", "gpt-5.3-codex");
    assert_eq!(s.starred.len(), 1);
    assert_eq!(s.starred[0].instance_id, "codex_work");
    assert_eq!(s.starred[0].effort, Some("high".to_string()));
    assert_eq!(s.starred[0].fast_mode, Some(true));

    s.starred.push(crate::state::StarredModelPreset {
        effort: Some("low".to_string()),
        fast_mode: Some(false),
                    service_tier: None,
                    thinking: None,
        ..s.starred[0].clone()
    });
    crate::toggle_starred_model(&mut s, "codex", "gpt-5.3-codex");
    assert!(s.starred.is_empty());
}

#[test]
fn composer_model_options_are_scoped_by_provider_instance() {
    let settings = json!({
        "providers": {
            "codex": {
                "accounts": [{"id":"work","label":"Work"}],
                "selectedAccountId": "work"
            }
        }
    });
    let mut s = crate::state::ShellState::default();
    s.default_provider = "codex".into();
    s.default_provider_instance_id = "codex".into();
    s.provider_account_options = crate::derive_provider_account_options(&settings, &[]);
    s.models = vec![crate::state::ModelOption {
        provider: "codex".into(),
        slug: "gpt-5.3-codex".into(),
        name: "GPT-5.3 Codex".into(),
    }];

    crate::commit_model_selection_for_instance(
        &mut s,
        "codex",
        "codex",
        "gpt-5.3-codex",
        "GPT-5.3 Codex",
    );
    assert!(crate::commit_model_options_patch(
        &mut s,
        vec![
            ("reasoningEffort".into(), Some(json!("high"))),
            ("fastMode".into(), Some(json!(true))),
        ],
    ));
    assert_eq!(crate::model_options::current_effort(&s).as_deref(), Some("high"));
    assert_eq!(crate::model_options::current_fast_mode(&s), Some(true));

    crate::commit_model_selection_for_instance(
        &mut s,
        "codex",
        "codex_work",
        "gpt-5.3-codex",
        "GPT-5.3 Codex",
    );
    assert_eq!(crate::model_options::current_effort(&s), None);
    assert_eq!(crate::model_options::current_fast_mode(&s), None);
    assert!(crate::commit_model_options_patch(
        &mut s,
        vec![("reasoningEffort".into(), Some(json!("low")))],
    ));

    assert_eq!(
        s.sticky_model_selections["codex"].options.as_ref().unwrap()["reasoningEffort"].as_str(),
        Some("high")
    );
    assert_eq!(
        s.sticky_model_selections["codex_work"].options.as_ref().unwrap()["reasoningEffort"].as_str(),
        Some("low")
    );
}

#[test]
fn thread_model_options_override_thread_selection_and_persist_sticky() {
    let mut s = crate::state::ShellState::default();
    s.models = vec![crate::state::ModelOption {
        provider: "codex".into(),
        slug: "gpt-5.3-codex".into(),
        name: "GPT-5.3 Codex".into(),
    }];
    s.model_slug = "gpt-5.3-codex".into();
    s.selected_thread = Some("thread-1".into());
    s.threads = vec![crate::state::ThreadRow {
        id: "thread-1".into(),
        provider: "codex".into(),
        model_selection: json!({
            "provider":"codex",
            "instanceId":"codex",
            "model":"gpt-5.3-codex",
            "options":{"reasoningEffort":"low","fastMode":true}
        }),
        ..Default::default()
    }];

    assert_eq!(crate::model_options::current_effort(&s).as_deref(), Some("low"));
    assert_eq!(crate::model_options::current_fast_mode(&s), Some(true));

    s.thread_model_options
        .entry("thread-1".into())
        .or_default()
        .insert("codex".into(), json!({"reasoningEffort":"high","fastMode":false}));
    assert_eq!(crate::model_options::current_effort(&s).as_deref(), Some("high"));
    assert_eq!(crate::model_options::current_fast_mode(&s), Some(false));

    assert!(crate::commit_model_options_patch(
        &mut s,
        vec![
            ("reasoningEffort".into(), Some(json!("xhigh"))),
            ("fastMode".into(), Some(json!(true))),
        ],
    ));
    assert_eq!(
        s.thread_model_options["thread-1"]["codex"]["reasoningEffort"].as_str(),
        Some("xhigh")
    );
    assert_eq!(
        s.sticky_model_selections["codex"].options.as_ref().unwrap()["fastMode"].as_bool(),
        Some(true)
    );
}

#[test]
fn model_option_settings_roundtrip_and_strip_claude_context_from_sticky() {
    let mut object = serde_json::Map::new();
    let mut selections = std::collections::BTreeMap::new();
    selections.insert(
        "claudeAgent".to_string(),
        crate::state::StickyModelSelection {
            provider: "claudeAgent".into(),
            instance_id: "claudeAgent".into(),
            slug: "claude-opus-5".into(),
            options: Some(json!({
                "effort":"high",
                "thinking":false,
                "contextWindow":"1m",
                "autoCompactWindow":"400k"
            })),
        },
    );
    crate::insert_sticky_model_selections_into_object(&mut object, &selections, "claudeAgent");
    let sticky_options = object["stickyModelSelectionByProvider"]["claudeAgent"]["options"]
        .as_object()
        .expect("sticky options persisted");
    assert_eq!(sticky_options["effort"].as_str(), Some("high"));
    assert_eq!(sticky_options["thinking"].as_bool(), Some(false));
    assert!(!sticky_options.contains_key("contextWindow"));
    assert!(!sticky_options.contains_key("autoCompactWindow"));

    let mut thread_options = std::collections::BTreeMap::new();
    thread_options.insert(
        "thread-1".to_string(),
        std::collections::BTreeMap::from([(
            "claudeAgent".to_string(),
            json!({"effort":"max","autoCompactWindow":"400k"}),
        )]),
    );
    crate::insert_thread_model_options_into_object(&mut object, &thread_options);
    let loaded_threads = crate::read_thread_model_options_from_object(&object);
    assert_eq!(
        loaded_threads["thread-1"]["claudeAgent"]["autoCompactWindow"].as_str(),
        Some("400k")
    );
    let (loaded_sticky, active) = crate::read_sticky_model_selections_from_object(&object);
    assert_eq!(active, "claudeAgent");
    assert_eq!(
        loaded_sticky["claudeAgent"].options.as_ref().unwrap()["effort"].as_str(),
        Some("high")
    );
}

#[test]
fn model_picker_tabs_scroll_horizontally_to_reveal_active_tab() {
    let mut state = crate::state::ShellState::default();
    state.dark_theme = true;
    state.tour_step = -1;
    state.onboarding_step = -1;
    state.surface = "chat".into();
    state.picker_open = true;
    state.models = crate::USER_PROVIDER_KINDS
        .iter()
        .map(|provider| crate::state::ModelOption {
            provider: (*provider).into(),
            slug: format!("{provider}-model"),
            name: format!("{provider} model"),
        })
        .collect();
    state.picker_tab = "omp".into();

    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    let viewport = rt.presented("picker-tabs-scroll").expect("picker tab viewport").0;
    let before = rt.presented("tab-omp").expect("omp tab before reveal").0;
    assert!(
        before[0] + before[2] > viewport[0] + viewport[2],
        "last tab must begin outside the strip: tab {:?}, viewport {:?}",
        before,
        viewport,
    );

    rt.wheel_xy(
        viewport[0] + viewport[2] - 24.0,
        viewport[1] + viewport[3] * 0.5,
        0.0,
        -240.0,
    );
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    let scrolled_right = rt.state.picker_tabs_scroll_x.get();
    assert!(
        scrolled_right > 30.0,
        "vertical wheel must scroll the horizontal strip: {scrolled_right}",
    );
    rt.wheel_xy(
        viewport[0] + viewport[2] - 24.0,
        viewport[1] + viewport[3] * 0.5,
        0.0,
        240.0,
    );
    for _ in 0..60 {
        rt.frame(1.0 / 60.0);
    }
    assert!(
        rt.state.picker_tabs_scroll_x.get() < scrolled_right,
        "reverse wheel must scroll back left: {} vs {scrolled_right}",
        rt.state.picker_tabs_scroll_x.get(),
    );

    rt.update(|s, tx| crate::picker::reveal_active_tab(s, tx));
    rt.frame(0.016);

    let viewport = rt.presented("picker-tabs-scroll").expect("picker tab viewport").0;
    let after = rt.presented("tab-omp").expect("omp tab after reveal").0;
    assert!(
        after[0] >= viewport[0] && after[0] + after[2] <= viewport[0] + viewport[2],
        "active tab must be revealed inside the horizontal strip: tab {:?}, viewport {:?}",
        after,
        viewport,
    );
}

#[test]
fn starred_tab_rows_restore_traits_and_stay_scoped_to_starred_search() {
    let settings = json!({
        "providers": {
            "codex": {
                "accounts": [{"id":"work","label":"Work"}],
                "selectedAccountId": "work"
            }
        }
    });
    let mut s = crate::state::ShellState::default();
    s.provider_account_options = crate::derive_provider_account_options(&settings, &[]);
    s.models = vec![
        crate::state::ModelOption { provider: "codex".into(), slug: "gpt-5.3-codex".into(), name: "GPT-5.3 Codex".into() },
        crate::state::ModelOption { provider: "codex".into(), slug: "gpt-5.3-mini".into(), name: "GPT-5.3 Mini".into() },
    ];
    s.starred = vec![crate::state::StarredModelPreset {
        provider: "codex".into(),
        instance_id: "codex_work".into(),
        slug: "gpt-5.3-codex".into(),
        effort: Some("low".to_string()),
        fast_mode: Some(true),
                    service_tier: None,
                    thinking: None,
    }];
    s.picker_tab = "starred".into();
    s.picker_open = true;

    s.picker_search = rune::TextEdit::new("mini");
    assert!(crate::picker::visible_models(&s).is_empty());
    s.picker_search = rune::TextEdit::default();
    let rows = crate::picker::visible_models(&s);
    assert_eq!(rows.len(), 1);
    assert!(rows[0].selectable);
    assert_eq!(rows[0].detail, "Work · Low · Fast");

    crate::picker::select_row(&mut s, &rows[0]);
    assert!(!s.picker_open);
    let options = s.sticky_model_selections["codex_work"]
        .options
        .as_ref()
        .expect("starred traits persist in sticky options");
    assert_eq!(options["reasoningEffort"].as_str(), Some("low"));
    assert_eq!(options["fastMode"].as_bool(), Some(true));
    assert_eq!(s.model_slug, "gpt-5.3-codex");
    assert_eq!(s.sticky_active_instance_id, "codex_work");
    assert_eq!(s.sticky_model_selections["codex_work"].slug, "gpt-5.3-codex");
}

#[test]
fn effort_slider_wheel_accumulates_trackpad_travel_into_single_steps() {
    let mut state = crate::state::ShellState::default();
    state.tour_step = -1;
    state.onboarding_step = -1;
    state.surface = "chat".into();
    state.picker_open = true;
    state.picker_tab = "codex".into();
    state.default_provider = "codex".into();
    state.default_provider_instance_id = "codex".into();
    state.model_slug = "zz-speed".into();
    state.models = vec![crate::state::ModelOption {
        provider: "codex".into(),
        slug: "zz-speed".into(),
        name: "Speed Test".into(),
    }];
    state.model_runtime_descriptors.insert(
        ("codex".into(), "codex".into(), "zz-speed".into()),
        json!({
            "supportedReasoningEfforts":[
                {"value":"low","label":"Low"},
                {"value":"medium","label":"Medium","isDefault":true},
                {"value":"high","label":"High"}
            ],
            "defaultReasoningEffort":"medium"
        }),
    );

    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    let slider = rt.presented("effort-slider").expect("effort slider").0;
    let x = slider[0] + slider[2] * 0.5;
    let y = slider[1] + slider[3] * 0.5;
    let effort = |rt: &rune::Runtime<crate::state::ShellState>| {
        rt.state.sticky_model_selections
            .get("codex")
            .and_then(|selection| selection.options.as_ref())
            .and_then(|options| options.get("reasoningEffort"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    };
    fn wheel_now(
        rt: &mut rune::Runtime<crate::state::ShellState>,
        x: f32,
        y: f32,
        dy: f32,
    ) {
        rt.update(|s, _| {
            if s.effort_wheel_last_at.is_some() {
                s.effort_wheel_last_at = Some(std::time::Instant::now());
            }
        });
        rt.wheel_xy(x, y, 0.0, dy);
        rt.frame(0.016);
    }

    wheel_now(&mut rt, x, y, 20.0);
    rt.frame(0.016);
    assert_eq!(effort(&rt), None, "sub-threshold trackpad travel must not step");
    wheel_now(&mut rt, x, y, 20.0);
    assert_eq!(effort(&rt).as_deref(), Some("high"), "wheel up raises one step");

    wheel_now(&mut rt, x, y, -100.0);
    assert_eq!(effort(&rt).as_deref(), Some("medium"), "wheel down lowers one step");

    wheel_now(&mut rt, x, y, 30.0);
    wheel_now(&mut rt, x, y, -10.0);
    wheel_now(&mut rt, x, y, -20.0);
    assert_eq!(effort(&rt).as_deref(), Some("medium"), "reversal drops stale travel");
    wheel_now(&mut rt, x, y, -20.0);
    assert_eq!(effort(&rt).as_deref(), Some("low"), "fresh reverse travel completes one step");

    wheel_now(&mut rt, x, y, 30.0);
    assert_eq!(effort(&rt).as_deref(), Some("low"), "partial travel waits below the threshold");
    rt.update(|s, _| {
        s.effort_wheel_last_at = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_millis(300));
    });
    rt.wheel_xy(x, y, 0.0, 30.0);
    rt.frame(0.016);
    assert_eq!(effort(&rt).as_deref(), Some("low"), "a paused gesture drops stale travel");
}

#[test]
fn effort_slider_keyboard_steps_and_limits_follow_the_ladder() {
    let mut state = crate::state::ShellState::default();
    state.tour_step = -1;
    state.onboarding_step = -1;
    state.surface = "chat".into();
    state.picker_open = true;
    state.picker_tab = "codex".into();
    state.default_provider = "codex".into();
    state.default_provider_instance_id = "codex".into();
    state.model_slug = "zz-speed".into();
    state.models = vec![crate::state::ModelOption {
        provider: "codex".into(),
        slug: "zz-speed".into(),
        name: "Speed Test".into(),
    }];
    state.model_runtime_descriptors.insert(
        ("codex".into(), "codex".into(), "zz-speed".into()),
        json!({
            "supportedReasoningEfforts":[
                {"value":"low","label":"Low"},
                {"value":"medium","label":"Medium","isDefault":true},
                {"value":"high","label":"High"}
            ],
            "defaultReasoningEffort":"medium"
        }),
    );

    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    rt.update(|_s, tx| tx.focus("effort-slider", false));
    rt.frame(0.016);

    let effort = |rt: &rune::Runtime<crate::state::ShellState>| {
        rt.state.sticky_model_selections
            .get("codex")
            .and_then(|selection| selection.options.as_ref())
            .and_then(|options| options.get("reasoningEffort"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    };
    fn key(
        rt: &mut rune::Runtime<crate::state::ShellState>,
        key: rune::Key,
    ) {
        rt.key(rune::KeyEvent { key, mods: rune::Mods::default() });
        rt.frame(0.016);
    }

    key(&mut rt, rune::Key::Right);
    assert_eq!(effort(&rt).as_deref(), Some("high"), "ArrowRight raises one step");
    key(&mut rt, rune::Key::Left);
    assert_eq!(effort(&rt).as_deref(), Some("medium"), "ArrowLeft lowers one step");
    key(&mut rt, rune::Key::Home);
    assert_eq!(effort(&rt).as_deref(), Some("low"), "Home jumps to the lowest effort");
    key(&mut rt, rune::Key::End);
    assert_eq!(effort(&rt).as_deref(), Some("high"), "End jumps to the highest effort");
    key(&mut rt, rune::Key::Up);
    assert_eq!(effort(&rt).as_deref(), Some("high"), "ArrowUp clamps at the top");
    key(&mut rt, rune::Key::Home);
    key(&mut rt, rune::Key::Down);
    assert_eq!(effort(&rt).as_deref(), Some("low"), "ArrowDown clamps at the bottom");
}

#[test]
fn model_picker_tabs_are_instance_aware() {
    let settings = json!({
        "providerInstances": {
            "codex": {"driver":"codex","displayName":"Codex"},
            "codex_work": {"driver":"codex","displayName":"Work","accentColor":"#22c55e"}
        }
    });
    let mut s = crate::state::ShellState::default();
    s.provider_account_options = crate::derive_provider_account_options(&settings, &[]);
    s.models = vec![
        crate::state::ModelOption { provider: "codex".into(), slug: "gpt-5.3-codex".into(), name: "GPT-5.3 Codex".into() },
        crate::state::ModelOption { provider: "codex".into(), slug: "gpt-5.3-mini".into(), name: "GPT-5.3 Mini".into() },
    ];
    s.default_provider = "codex".into();
    s.default_provider_instance_id = "codex_work".into();
    s.model_slug = "gpt-5.3-mini".into();

    let tabs = crate::picker::account_tabs(&s);
    assert_eq!(tabs.len(), 2);
    assert_eq!(tabs[0].instance_id, "codex");
    assert_eq!(tabs[0].label, "Codex");
    assert!(!tabs[0].dotted);
    assert_eq!(tabs[1].instance_id, "codex_work");
    assert_eq!(tabs[1].label, "Codex · Work");
    assert_eq!(tabs[1].name, "Work");
    assert!(tabs[1].dotted);
    assert_eq!(tabs[1].accent_color, "#22c55e");
    assert_eq!(crate::picker::provider_tabs(&s), vec!["starred", "codex", "codex_work"]);

    crate::picker::prepare_open(&mut s);
    assert_eq!(s.picker_tab, "codex_work");
    let rows = crate::picker::visible_models(&s);
    assert!(!rows.is_empty());
    assert!(rows.iter().all(|row| row.instance_id == "codex_work"));

    crate::picker::select_row(&mut s, &rows[0]);
    assert_eq!(s.sticky_active_instance_id, "codex_work");
    assert_eq!(s.sticky_model_selections["codex_work"].slug, rows[0].slug);
}

#[test]
fn picker_star_state_and_fallback_are_account_scoped() {
    let settings = json!({
        "providerInstances": {
            "codex": {"driver":"codex","displayName":"Codex"},
            "codex_work": {"driver":"codex","displayName":"Work"}
        }
    });
    let mut s = crate::state::ShellState::default();
    s.provider_account_options = crate::derive_provider_account_options(&settings, &[]);
    s.models = vec![crate::state::ModelOption {
        provider: "codex".into(),
        slug: "gpt-5.3-mini".into(),
        name: "GPT-5.3 Mini".into(),
    }];
    s.starred = vec![crate::state::StarredModelPreset {
        provider: "codex".into(),
        instance_id: "codex".into(),
        slug: "gpt-5.3-mini".into(),
        effort: Some("medium".to_string()),
        fast_mode: Some(false),
                    service_tier: None,
                    thinking: None,
    }];

    s.picker_tab = "codex".into();
    let rows = crate::picker::visible_models(&s);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].instance_id, "codex");
    assert!(crate::starred_model_is_starred(&s, &rows[0].provider, &rows[0].instance_id, &rows[0].slug));

    s.picker_tab = "codex_work".into();
    let rows = crate::picker::visible_models(&s);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].instance_id, "codex_work");
    assert!(!crate::starred_model_is_starred(&s, &rows[0].provider, &rows[0].instance_id, &rows[0].slug));

    crate::toggle_starred_model_for_instance(&mut s, "codex", "codex_work", "gpt-5.3-mini");
    assert_eq!(s.starred.len(), 2);
    crate::toggle_starred_model_for_instance(&mut s, "codex", "codex", "gpt-5.3-mini");
    assert_eq!(s.starred.len(), 1);
    assert_eq!(s.starred[0].instance_id, "codex_work");

    s.picker_tab = "codex_removed".into();
    let rows = crate::picker::visible_models(&s);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].instance_id, "codex");
}

#[test]
fn starred_tab_hides_removed_accounts_but_keeps_missing_models_unavailable() {
    let settings = json!({
        "providers": {
            "codex": {
                "accounts": [{"id":"work","label":"Work"}],
                "selectedAccountId": "work"
            }
        }
    });
    let mut s = crate::state::ShellState::default();
    s.provider_account_options = crate::derive_provider_account_options(&settings, &[]);
    s.starred = vec![
        crate::state::StarredModelPreset {
            provider: "codex".into(),
            instance_id: "codex_removed".into(),
            slug: "gpt-5.3-codex".into(),
            effort: None,
            fast_mode: None,
                    service_tier: None,
                    thinking: None,
        },
        crate::state::StarredModelPreset {
            provider: "codex".into(),
            instance_id: "codex".into(),
            slug: "gpt-5.3-missing".into(),
            effort: None,
            fast_mode: None,
                    service_tier: None,
                    thinking: None,
        },
    ];
    s.picker_tab = "starred".into();

    let rows = crate::picker::visible_models(&s);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].instance_id, "codex");
    assert_eq!(rows[0].slug, "gpt-5.3-missing");
    assert!(!rows[0].selectable);
    assert_eq!(rows[0].detail, "Unavailable");

    crate::picker::prepare_open(&mut s);
    assert_eq!(s.picker_tab, "starred");
}

#[test]
fn model_catalog_targets_cover_enabled_user_provider_instances() {
    let settings = json!({
        "providers": {
            "codex": {
                "enabled": true,
                "accounts": [{"id":"work","label":"Work"}]
            },
            "cursor": {"enabled": false}
        },
        "providerInstances": {
            "codex": {"driver":"codex","displayName":"Codex"},
            "codex_work": {"driver":"codex","displayName":"Work"},
            "opencode_project": {"driver":"opencode","displayName":"Project"}
        }
    });
    let targets = crate::bridge::model_catalog_targets(Some(&settings), &["cursor".to_string()]);

    assert!(targets.contains(&("codex".to_string(), "codex".to_string())));
    assert!(targets.contains(&("codex_work".to_string(), "codex".to_string())));
    assert!(targets.contains(&("opencode".to_string(), "opencode".to_string())));
    assert!(targets.contains(&("opencode_project".to_string(), "opencode".to_string())));
    assert!(targets.contains(&("omp".to_string(), "omp".to_string())));
    assert!(!targets.iter().any(|(_, provider)| provider == "cursor"));

    let fallback = crate::bridge::model_catalog_targets(None, &[]);
    assert_eq!(fallback.len(), crate::USER_PROVIDER_KINDS.len());
    assert!(fallback.iter().all(|(instance, provider)| instance == provider));
}

#[test]
fn model_catalog_merge_dedupes_models_but_keeps_instance_availability() {
    let crate::bridge::MergedModelCatalog {
        options,
        instances,
        failed_providers: failed,
        attempted,
        failed_attempts,
        ..
    } = crate::bridge::merge_model_catalog_results(vec![
            (
                ("codex".to_string(), "codex".to_string()),
                Some(json!({"models":[
                    {"slug":"gpt-a","name":"GPT A"},
                    {"slug":"gpt-b","name":"GPT B"}
                ]})),
            ),
            (
                ("codex_work".to_string(), "codex".to_string()),
                Some(json!({"models":[
                    {"slug":"gpt-a","name":"GPT A"},
                    {"slug":"gpt-c","name":"GPT C"}
                ]})),
            ),
            (("codex_removed".to_string(), "codex".to_string()), None),
            (("cursor".to_string(), "cursor".to_string()), None),
        ]);

    assert_eq!(attempted, 4);
    assert_eq!(failed_attempts, 2);
    assert_eq!(failed, vec!["cursor"]);
    let slugs = options.iter().map(|model| model.slug.as_str()).collect::<Vec<_>>();
    assert_eq!(&slugs[..3], ["gpt-a", "gpt-b", "gpt-c"]);
    assert!(slugs.contains(&"gpt-6-astra"));
    assert!(slugs.contains(&"auto"));
    assert_eq!(
        options
            .iter()
            .find(|model| model.provider == "codex" && model.slug == "gpt-6-astra")
            .map(|model| model.name.as_str()),
        Some("GPT-6 Astra")
    );
    assert_eq!(
        instances[&("codex".to_string(), "gpt-6-astra".to_string())],
        vec!["codex_removed".to_string()]
    );
    assert_eq!(
        instances[&("cursor".to_string(), "auto".to_string())],
        vec!["cursor".to_string()]
    );
    assert_eq!(
        instances[&("codex".to_string(), "gpt-a".to_string())],
        vec!["codex".to_string(), "codex_work".to_string()]
    );
    assert_eq!(
        instances[&("codex".to_string(), "gpt-b".to_string())],
        vec!["codex".to_string()]
    );
    assert_eq!(
        instances[&("codex".to_string(), "gpt-c".to_string())],
        vec!["codex_work".to_string()]
    );
}

#[test]
fn static_model_fallback_respects_authoritative_dynamic_catalogs() {
    assert!(crate::model_metadata::is_built_in_model_slug(
        "droid",
        "deepseek-v4-flash-0731"
    ));
    let crate::bridge::MergedModelCatalog {
        options, instances, ..
    } = crate::bridge::merge_model_catalog_results(vec![
        (
            ("codex".to_string(), "codex".to_string()),
            Some(json!({"models":[], "source":"app-server", "cached":false})),
        ),
        (
            ("codex_sparse".to_string(), "codex".to_string()),
            Some(json!({"models":[{"slug":"gpt-runtime","name":"Runtime"}]})),
        ),
        (
            ("claudeAgent".to_string(), "claudeAgent".to_string()),
            Some(json!({"models":[{"slug":"opus","resolvedModel":"claude-opus-5","name":"Opus"}]})),
        ),
    ]);

    assert!(!options
        .iter()
        .any(|model| model.provider == "codex" && model.slug == "gpt-6-astra"));
    assert!(!instances.contains_key(&("codex".to_string(), "gpt-6-astra".to_string())));
    assert_eq!(
        instances[&("codex".to_string(), "gpt-runtime".to_string())],
        vec!["codex_sparse".to_string()]
    );
    assert_eq!(
        instances[&("claudeAgent".to_string(), "claude-opus-5".to_string())],
        vec!["claudeAgent".to_string()]
    );
    assert!(instances.contains_key(&(
        "claudeAgent".to_string(),
        "claude-fable-5-2".to_string()
    )));
    assert!(!instances.contains_key(&(
        "claudeAgent".to_string(),
        "opus".to_string()
    )));
}



#[test]
fn cursor_dynamic_variants_normalize_to_catalog_base_rows() {
    assert_eq!(
        crate::model_metadata::normalize_cursor_model_variant_base_id(" claude-4.8-opus-high "),
        Some("claude-opus-4-8".to_string())
    );
    assert_eq!(
        crate::model_metadata::normalize_cursor_model_variant_base_id(
            "claude-4.8-opus-high-thinking"
        ),
        Some("claude-opus-4-8".to_string())
    );
    assert_eq!(
        crate::model_metadata::normalize_cursor_model_variant_base_id("gpt-5.5-fast-high[1m]"),
        Some("gpt-5.5".to_string())
    );
    assert_eq!(
        crate::model_metadata::normalize_cursor_model_variant_base_id("claude-4.6-sonnet-preview"),
        Some("claude-sonnet-4-6".to_string())
    );
    assert_eq!(
        crate::model_metadata::normalize_cursor_model_variant_base_id("gpt-5.3-codex-max"),
        Some("gpt-5.3-codex-max".to_string())
    );

    let merged = crate::bridge::merge_model_catalog_results(vec![(
        ("cursor".to_string(), "cursor".to_string()),
        Some(json!({"models":[
            {"slug":"claude-4.8-opus-high","name":"Claude Opus 4.8 High"},
            {"slug":"claude-4.8-opus-low","name":"Claude Opus 4.8 Low"}
        ]})),
    )]);
    let rows = merged
        .options
        .iter()
        .filter(|model| model.provider == "cursor" && model.slug == "claude-opus-4-8")
        .collect::<Vec<_>>();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].name, "Claude Opus 4.8");
    assert_eq!(
        merged.instances[&("cursor".to_string(), "claude-opus-4-8".to_string())],
        vec!["cursor".to_string()]
    );
    assert!(!merged
        .options
        .iter()
        .any(|model| model.slug == "claude-4.8-opus-high"));

    let mut options = merged.options;
    let mut instances = merged.instances;
    let mut instance_order = merged.instance_order;
    crate::bridge::append_custom_model_options(
        &mut options,
        &mut instances,
        &mut instance_order,
        &merged.scoped_dynamic_id_counts,
        &merged.dynamic_slugs_by_instance,
        vec![(
            "cursor".to_string(),
            "cursor".to_string(),
            vec!["claude-4.8-opus-high".to_string()],
        )],
    );
    assert!(!instances.contains_key(&(
        "cursor".to_string(),
        "claude-4.8-opus-high".to_string()
    )));
}

#[test]
fn model_catalog_merge_preserves_native_command_names() {
    let merged = crate::bridge::merge_model_catalog_results(vec![(
        ("claudeAgent".to_string(), "claudeAgent".to_string()),
        Some(json!({
            "models": [],
            "commands": [
                {"name":"compact"},
                {"name":"/compact"},
                "model"
            ]
        })),
    )]);
    assert_eq!(
        merged.native_commands_by_instance[&("claudeAgent".to_string(), "claudeAgent".to_string())],
        vec!["compact".to_string(), "model".to_string()]
    );
}

#[test]
fn cursor_variant_collapse_unions_runtime_capabilities() {
    let collapsed = crate::bridge::collapse_cursor_model_variants(&[
        json!({
            "slug":"gpt-5.5-medium",
            "name":"GPT-5.5 1M",
            "upstreamProviderId":"openai",
            "upstreamProviderName":"OpenAI",
            "supportedReasoningEfforts":[{"value":"medium","label":"Medium"}],
            "defaultReasoningEffort":"medium",
            "contextWindowOptions":[{"value":"1m","label":"1M","isDefault":true}],
            "defaultContextWindow":"1m"
        }),
        json!({
            "slug":"gpt-5.5-extra-high",
            "name":"GPT-5.5 1M Extra High",
            "upstreamProviderId":"openai",
            "upstreamProviderName":"OpenAI",
            "supportedReasoningEfforts":[{"value":"xhigh","label":"Extra High"}],
            "defaultReasoningEffort":"xhigh",
            "contextWindowOptions":[{"value":"1m","label":"1M","isDefault":true}],
            "defaultContextWindow":"1m"
        }),
    ]);
    assert_eq!(
        collapsed,
        vec![json!({
            "slug":"gpt-5.5",
            "name":"GPT-5.5",
            "upstreamProviderId":"openai",
            "upstreamProviderName":"OpenAI",
            "supportedReasoningEfforts":[
                {"value":"medium","label":"Medium","isDefault":true},
                {"value":"xhigh","label":"Extra High"}
            ],
            "defaultReasoningEffort":"medium",
            "contextWindowOptions":[
                {"value":"272k","label":"272K","isDefault":true},
                {"value":"1m","label":"1M"}
            ],
            "defaultContextWindow":"272k"
        })]
    );

    let grok = crate::bridge::collapse_cursor_model_variants(&[
        json!({"slug":"grok-4.6-low","name":"Cursor Grok 4.6 Low","supportedReasoningEfforts":[{"value":"low","label":"Low"}],"defaultReasoningEffort":"low"}),
        json!({"slug":"grok-4.6-high","name":"Cursor Grok 4.6 High","supportedReasoningEfforts":[{"value":"high","label":"High"}],"defaultReasoningEffort":"high"}),
        json!({"slug":"grok-4.6-low-fast","name":"Cursor Grok 4.6 Low Fast","supportedReasoningEfforts":[{"value":"low","label":"Low"}],"defaultReasoningEffort":"low","supportsFastMode":true}),
    ]);
    assert_eq!(
        grok,
        vec![json!({
            "slug":"grok-4.6",
            "name":"Cursor Grok 4.6",
            "supportedReasoningEfforts":[
                {"value":"low","label":"Low"},
                {"value":"high","label":"High","isDefault":true}
            ],
            "defaultReasoningEffort":"high",
            "supportsFastMode":true
        })]
    );
}

#[test]
fn merge_catalog_preserves_runtime_descriptors_by_instance() {
    let merged = crate::bridge::merge_model_catalog_results(vec![
        (
            ("cursor".to_string(), "cursor".to_string()),
            Some(json!({"models":[
                {"slug":"grok-4.6-low","name":"Cursor Grok 4.6 Low","supportedReasoningEfforts":[{"value":"low","label":"Low"}]},
                {"slug":"grok-4.6-low-fast","name":"Cursor Grok 4.6 Low Fast","supportsFastMode":true}
            ]})),
        ),
        (
            ("codex_work".to_string(), "codex".to_string()),
            Some(json!({"models":[
                {"slug":"gpt-5.5","name":"GPT-5.5","supportedReasoningEfforts":[{"value":"high","label":"High"}]}
            ]})),
        ),
    ]);
    let cursor_descriptor = &merged.runtime_descriptors[&(
        "cursor".to_string(),
        "cursor".to_string(),
        "grok-4.6".to_string(),
    )];
    assert_eq!(cursor_descriptor["supportsFastMode"], json!(true));
    assert_eq!(
        cursor_descriptor["supportedReasoningEfforts"][0]["value"],
        json!("low")
    );
    assert!(!merged.runtime_descriptors.contains_key(&(
        "cursor".to_string(),
        "cursor".to_string(),
        "grok-4.6-low-fast".to_string()
    )));
    assert_eq!(
        merged.runtime_descriptors[&(
            "codex_work".to_string(),
            "codex".to_string(),
            "gpt-5.5".to_string()
        )]["supportedReasoningEfforts"][0]["value"],
        json!("high")
    );
}

#[test]
fn claude_new_family_resolution_and_catalog_order_follow_upstream() {
    assert_eq!(
        crate::model_metadata::resolve_newest_known_claude_family_model("claude-opus-6[1m]"),
        Some("claude-opus-5-5")
    );
    assert_eq!(
        crate::model_metadata::resolve_newest_known_claude_family_model("claude-opus-5-5"),
        None
    );
    assert_eq!(
        crate::model_metadata::resolve_newest_known_claude_family_model("claude-opus-4"),
        None
    );
    assert_eq!(
        crate::model_metadata::resolve_newest_known_claude_family_model("claude-unknown-7"),
        None
    );

    let merged = crate::bridge::merge_model_catalog_results(vec![(
        ("claudeAgent".to_string(), "claudeAgent".to_string()),
        Some(json!({"models":[
            {"slug":"future-opus","resolvedModel":"claude-opus-6","name":"Future Opus"},
            {"slug":"legacy-alias","resolvedModel":"claude-opus-4","name":"Legacy Alias"},
            {"slug":"known-alias","resolvedModel":"claude-opus-5","name":"Known Alias"}
        ]})),
    )]);
    assert!(merged
        .options
        .iter()
        .any(|model| model.slug == "claude-opus-6"));
    assert!(!merged
        .options
        .iter()
        .any(|model| model.slug == "claude-opus-4"));
    assert!(merged
        .options
        .iter()
        .any(|model| model.slug == "legacy-alias"));
    assert!(!merged
        .options
        .iter()
        .any(|model| model.slug == "known-alias"));

    let position = |slug: &str| {
        merged
            .options
            .iter()
            .position(|model| model.provider == "claudeAgent" && model.slug == slug)
            .unwrap_or_else(|| panic!("missing {slug}"))
    };
    assert!(position("legacy-alias") < position("claude-fable-5-2"));
    assert!(position("claude-fable-5-2") < position("claude-opus-6"));
    assert!(position("claude-opus-6") < position("claude-opus-5-5"));
}

#[test]
fn picker_rows_follow_instance_specific_catalog_order() {
    let crate::bridge::MergedModelCatalog {
        options,
        instances,
        instance_order,
        ..
    } = crate::bridge::merge_model_catalog_results(
        vec![
            (("codex".to_string(), "codex".to_string()), None),
            (
                ("codex_work".to_string(), "codex".to_string()),
                Some(json!({"models":[{"slug":"gpt-runtime","name":"Runtime"}]})),
            ),
        ],
    );
    assert!(
        options
            .iter()
            .position(|model| model.slug == "gpt-6-astra")
            .unwrap()
            < options
                .iter()
                .position(|model| model.slug == "gpt-runtime")
                .unwrap(),
        "the flattened union intentionally does not encode per-instance order"
    );

    let settings = json!({
        "providerInstances": {
            "codex": {"driver":"codex","displayName":"Codex"},
            "codex_work": {"driver":"codex","displayName":"Work"}
        }
    });
    let mut s = crate::state::ShellState::default();
    s.provider_account_options = crate::derive_provider_account_options(&settings, &[]);
    s.models = options;
    s.model_instances = instances;
    s.model_instance_order = instance_order;

    s.picker_tab = "codex_work".into();
    let rows = crate::picker::visible_models(&s);
    assert_eq!(rows.first().map(|row| row.slug.as_str()), Some("gpt-runtime"));

    s.picker_tab = "codex".into();
    let rows = crate::picker::visible_models(&s);
    assert_eq!(rows.first().map(|row| row.slug.as_str()), Some("gpt-6-astra"));
    assert!(!rows.iter().any(|row| row.slug == "gpt-runtime"));
}

#[test]
fn custom_models_follow_instance_inheritance_and_merge_into_exact_catalogs() {
    let settings = json!({
        "providers": {
            "codex": {
                "enabled": true,
                "customModels": [" shared-codex ", "shared-codex", "", "luna"],
                "accounts": [{"id":"work","label":"Work"}]
            },
            "opencode": {
                "enabled": true,
                "customModels": ["openai/custom-opencode"]
            }
        },
        "providerInstances": {
            "codex": {"driver":"codex","displayName":"Codex"},
            "codex_work": {"driver":"codex","displayName":"Work","config":{"customModels":["work-only"]}},
            "opencode_project": {"driver":"opencode","displayName":"Project"}
        }
    });
    let accounts = crate::derive_provider_account_options(&settings, &[]);
    let account = |instance_id: &str| {
        accounts
            .iter()
            .find(|account| account.instance_id == instance_id)
            .expect("account option")
    };

    assert_eq!(
        crate::bridge::custom_models_for_account(&settings, account("codex")),
        vec!["shared-codex"]
    );
    assert_eq!(
        crate::bridge::custom_models_for_account(&settings, account("codex_work")),
        vec!["work-only"]
    );
    assert_eq!(
        crate::bridge::custom_models_for_account(&settings, account("opencode")),
        vec!["openai/custom-opencode"]
    );
    assert!(crate::bridge::custom_models_for_account(&settings, account("opencode_project")).is_empty());

    let inherited_settings = json!({
        "providers": {
            "codex": {
                "enabled": true,
                "customModels": ["shared-codex"],
                "accounts": [{"id":"work","label":"Work"}]
            }
        }
    });
    let inherited_accounts = crate::derive_provider_account_options(&inherited_settings, &[]);
    let work = inherited_accounts
        .iter()
        .find(|account| account.instance_id == "codex_work")
        .expect("derived codex work account");
    assert_eq!(
        crate::bridge::custom_models_for_account(&inherited_settings, work),
        vec!["shared-codex"]
    );

    let mut options = vec![crate::state::ModelOption {
        provider: "codex".into(),
        slug: "shared-codex".into(),
        name: "Shared Codex".into(),
    }];
    let mut instances = std::collections::BTreeMap::new();
    instances.insert(
        ("codex".to_string(), "shared-codex".to_string()),
        vec!["codex".to_string()],
    );
    let mut instance_order = std::collections::BTreeMap::new();
    let scoped_dynamic_id_counts = std::collections::BTreeMap::new();
    let dynamic_slugs_by_instance = std::collections::BTreeMap::new();
    crate::bridge::append_custom_model_options(
        &mut options,
        &mut instances,
        &mut instance_order,
        &scoped_dynamic_id_counts,
        &dynamic_slugs_by_instance,
        vec![
            ("codex".to_string(), "codex".to_string(), vec!["shared-codex".to_string()]),
            ("codex_work".to_string(), "codex".to_string(), vec!["shared-codex".to_string(), "work-only".to_string()]),
        ],
    );

    assert_eq!(options.len(), 2);
    assert_eq!(
        instances[&("codex".to_string(), "shared-codex".to_string())],
        vec!["codex".to_string(), "codex_work".to_string()]
    );
    assert_eq!(
        instances[&("codex".to_string(), "work-only".to_string())],
        vec!["codex_work".to_string()]
    );
}


#[test]
fn scoped_custom_models_dedupe_only_unambiguous_dynamic_ids() {
    let unambiguous = crate::bridge::merge_model_catalog_results(vec![(
        ("opencode".to_string(), "opencode".to_string()),
        Some(json!({"models":[{"slug":"openai/gpt-5","name":"OpenAI GPT-5"}]})),
    )]);
    let mut options = unambiguous.options;
    let mut instances = unambiguous.instances;
    let mut instance_order = unambiguous.instance_order;
    crate::bridge::append_custom_model_options(
        &mut options,
        &mut instances,
        &mut instance_order,
        &unambiguous.scoped_dynamic_id_counts,
        &unambiguous.dynamic_slugs_by_instance,
        vec![(
            "opencode".to_string(),
            "opencode".to_string(),
            vec!["gpt-5".to_string(), "custom-alone".to_string()],
        )],
    );
    assert!(!instances.contains_key(&("opencode".to_string(), "gpt-5".to_string())));
    assert!(instances.contains_key(&(
        "opencode".to_string(),
        "custom-alone".to_string()
    )));

    let ambiguous = crate::bridge::merge_model_catalog_results(vec![(
        ("opencode".to_string(), "opencode".to_string()),
        Some(json!({"models":[
            {"slug":"openai/gpt-5","name":"OpenAI GPT-5"},
            {"slug":"azure/gpt-5","name":"Azure GPT-5"}
        ]})),
    )]);
    let mut options = ambiguous.options;
    let mut instances = ambiguous.instances;
    let mut instance_order = ambiguous.instance_order;
    crate::bridge::append_custom_model_options(
        &mut options,
        &mut instances,
        &mut instance_order,
        &ambiguous.scoped_dynamic_id_counts,
        &ambiguous.dynamic_slugs_by_instance,
        vec![(
            "opencode".to_string(),
            "opencode".to_string(),
            vec!["gpt-5".to_string()],
        )],
    );
    assert!(instances.contains_key(&("opencode".to_string(), "gpt-5".to_string())));
}

#[test]
fn custom_model_editor_validates_normalizes_and_updates_provider_lists() {
    assert_eq!(
        crate::model_metadata::normalize_model_slug(" luna ", "codex"),
        "gpt-6-luna"
    );
    assert_eq!(
        crate::model_metadata::normalize_model_slug("claude-opus-5[1m]", "claudeAgent"),
        "claude-opus-5[1m]"
    );
    assert_eq!(
        crate::model_metadata::normalize_model_slug("swe-1.6-medium", "devin"),
        "swe-1-6"
    );
    assert_eq!(
        crate::custom_model_key_fragment("opencode-openai/custom-ui"),
        "opencode-openai_2Fcustom-ui"
    );
    assert_ne!(
        crate::custom_model_key_fragment("opencode-openai/custom-ui"),
        crate::custom_model_key_fragment("opencode-openai-custom-ui")
    );

    let mut s = crate::state::ShellState::default();
    assert_eq!(
        crate::validate_custom_model_input(&s, "codex", ""),
        Err("Enter a model slug.".to_string())
    );
    assert_eq!(
        crate::validate_custom_model_input(&s, "codex", "luna"),
        Err("That model is already built in.".to_string())
    );
    assert_eq!(
        crate::validate_custom_model_input(&s, "codex", &"x".repeat(257)),
        Err("Model slugs must be 256 characters or less.".to_string())
    );
    assert!(crate::validate_custom_model_input(&s, "codex", &"🚀".repeat(128)).is_ok());
    assert_eq!(
        crate::validate_custom_model_input(&s, "codex", &"🚀".repeat(129)),
        Err("Model slugs must be 256 characters or less.".to_string())
    );

    crate::custom_model_input_mut(&mut s, "codex").amend_text(" custom-runtime ".to_string());
    crate::add_custom_model(&mut s, "codex");
    assert_eq!(
        s.custom_models_by_provider.get("codex"),
        Some(&vec!["custom-runtime".to_string()])
    );
    assert_eq!(
        crate::validate_custom_model_input(&s, "codex", "custom-runtime"),
        Err("That custom model is already saved.".to_string())
    );
    assert!(s.custom_model_inputs["codex"].text.is_empty());

    crate::remove_custom_model(&mut s, "codex", "custom-runtime");
    assert!(s
        .custom_models_by_provider
        .get("codex")
        .is_some_and(Vec::is_empty));

    s.disabled_providers = vec!["cursor".to_string(), "droid".to_string()];
    let providers = crate::custom_model_editor_providers(&s);
    assert!(!providers.contains(&"cursor"));
    assert!(!providers.contains(&"droid"));
    assert_eq!(providers.first(), Some(&"codex"));
}

#[test]
fn picker_rows_and_starred_availability_are_exact_to_instance_catalogs() {
    let settings = json!({
        "providerInstances": {
            "codex": {"driver":"codex","displayName":"Codex"},
            "codex_work": {"driver":"codex","displayName":"Work"}
        }
    });
    let mut s = crate::state::ShellState::default();
    s.provider_account_options = crate::derive_provider_account_options(&settings, &[]);
    s.models = vec![
        crate::state::ModelOption { provider: "codex".into(), slug: "gpt-a".into(), name: "GPT A".into() },
        crate::state::ModelOption { provider: "codex".into(), slug: "gpt-b".into(), name: "GPT B".into() },
        crate::state::ModelOption { provider: "codex".into(), slug: "gpt-c".into(), name: "GPT C".into() },
    ];
    s.model_instances.insert(
        ("codex".to_string(), "gpt-a".to_string()),
        vec!["codex".to_string(), "codex_work".to_string()],
    );
    s.model_instances.insert(
        ("codex".to_string(), "gpt-b".to_string()),
        vec!["codex".to_string()],
    );
    s.model_instances.insert(
        ("codex".to_string(), "gpt-c".to_string()),
        vec!["codex_work".to_string()],
    );

    s.picker_tab = "codex".into();
    let rows = crate::picker::visible_models(&s);
    assert_eq!(rows.iter().map(|row| row.slug.as_str()).collect::<Vec<_>>(), vec!["gpt-a", "gpt-b"]);

    s.picker_tab = "codex_work".into();
    let rows = crate::picker::visible_models(&s);
    assert_eq!(rows.iter().map(|row| row.slug.as_str()).collect::<Vec<_>>(), vec!["gpt-a", "gpt-c"]);

    s.starred = vec![crate::state::StarredModelPreset {
        provider: "codex".into(),
        instance_id: "codex_work".into(),
        slug: "gpt-b".into(),
        effort: None,
        fast_mode: None,
                    service_tier: None,
                    thinking: None,
    }];
    s.picker_tab = "starred".into();
    let rows = crate::picker::visible_models(&s);
    assert_eq!(rows.len(), 1);
    assert!(!rows[0].selectable);
    assert_eq!(rows[0].detail, "Unavailable");
}

#[test]
fn commit_model_selection_tracks_provider_instance_keys() {
    let settings = json!({
        "providers": {
            "codex": {
                "accounts": [{"id":"work","label":"Work"}],
                "selectedAccountId": "work"
            }
        }
    });
    let mut s = crate::state::ShellState::default();
    s.default_provider = "codex".into();
    s.codex_selected_account_id = "work".into();
    s.provider_account_options = crate::derive_provider_account_options(&settings, &[]);

    crate::commit_model_selection(&mut s, "codex", "gpt-5.3-codex", "GPT-5.3 Codex");
    assert_eq!(s.sticky_active_instance_id, "codex_work");
    assert_eq!(s.sticky_model_selections["codex_work"].slug, "gpt-5.3-codex");

    s.codex_selected_account_id = "default".into();
    crate::commit_model_selection(&mut s, "codex", "gpt-5.3-mini", "GPT-5.3 Mini");
    assert_eq!(s.sticky_active_instance_id, "codex_work");
    assert_eq!(s.sticky_model_selections["codex_work"].slug, "gpt-5.3-mini");

    crate::commit_model_selection(&mut s, "claudeAgent", "claude-sonnet", "Claude Sonnet");
    assert_eq!(s.sticky_active_instance_id, "claudeAgent");
    assert_eq!(s.sticky_model_selections["claudeAgent"].provider, "claudeAgent");
    assert_eq!(s.model_slug, "claude-sonnet");
}

#[test]
fn default_account_menu_filters_disabled_providers() {
    let disabled = vec!["codex".to_string()];
    let mut s = crate::state::ShellState::default();
    s.tour_step = -1;
    s.onboarding_step = -1;
    s.surface = "settings".into();
    s.settings_section = "general".into();
    s.disabled_providers = disabled.clone();
    s.provider_account_options = crate::derive_provider_account_options(&json!({}), &disabled);
    s.default_account_menu_open = true;
    let mut rt = rune::Runtime::new(s, crate::view, (1400.0, 900.0), rune::Env::new(false, 1.0));
    rt.frame(0.0);
    rt.frame(0.1);
    assert!(rt.presented("default-account-select").is_some());
    assert!(rt.presented("default-account-menu").is_some());
    assert!(rt.presented("default-account-option-commandcode").is_some());
    assert!(rt.presented("default-account-option-codex").is_none());
}


#[test]
fn static_model_capabilities_cover_builtin_and_future_family_fallbacks() {
    let codex = crate::model_metadata::static_model_capabilities("codex", "gpt-6-sol");
    assert_eq!(
        codex.efforts.iter().map(|level| (level.value, level.is_default)).collect::<Vec<_>>(),
        vec![
            ("low", false),
            ("medium", true),
            ("high", false),
            ("xhigh", false),
            ("max", false),
            ("ultra", false),
        ]
    );
    assert!(codex.supports_fast_mode);

    let future_opus = crate::model_metadata::static_model_capabilities("claudeAgent", "claude-opus-6");
    assert_eq!(
        future_opus.efforts.iter().map(|level| level.value).collect::<Vec<_>>(),
        vec!["low", "medium", "high", "xhigh", "max", "ultracode"]
    );
    assert!(future_opus.supports_fast_mode);
    assert_eq!(future_opus.auto_compact_window_options.len(), 4);
    assert_eq!(future_opus.context_window_tokens, Some(1_000_000));
    assert_eq!(
        future_opus.efforts.iter().find(|level| level.value == "ultracode").and_then(|level| level.description),
        Some("xhigh + workflows")
    );
    let opus48 = crate::model_metadata::static_model_capabilities("claudeAgent", "claude-opus-4-8");
    assert!(opus48.prompt_injected_efforts.contains(&"ultrathink"));

    let haiku = crate::model_metadata::static_model_capabilities("claudeAgent", "claude-haiku-4-5");
    assert!(haiku.efforts.is_empty());
    assert!(haiku.supports_thinking_toggle);
    assert_eq!(haiku.context_window_tokens, Some(200_000));
    assert!(!haiku.supports_fast_mode);

    let grok47 = crate::model_metadata::static_model_capabilities("grok", "grok-4.7-code-fast");
    assert_eq!(
        grok47.efforts.iter().map(|level| level.value).collect::<Vec<_>>(),
        vec!["low", "medium", "high", "xhigh"]
    );
    assert_eq!(
        grok47.efforts.iter().find(|level| level.value == "xhigh").and_then(|level| level.description),
        Some("Highest effort and reasoning level")
    );
    let grok_build = crate::model_metadata::static_model_capabilities("grok", "grok-build-next");
    assert_eq!(
        grok_build.efforts.iter().map(|level| (level.value, level.is_default)).collect::<Vec<_>>(),
        vec![("none", false), ("low", true), ("medium", false), ("high", false)]
    );

    let cursor_composer = crate::model_metadata::static_model_capabilities("cursor", "composer-2.5");
    assert!(cursor_composer.efforts.is_empty());
    assert!(cursor_composer.supports_fast_mode);
}

#[test]
fn static_model_capabilities_drive_fallback_ladders_fast_mode_and_transport() {
    let levels = crate::model_traits::effort_levels_for_model("codex", "gpt-5.5", None);
    assert_eq!(
        levels.iter().map(|level| (level.value.as_str(), level.is_default)).collect::<Vec<_>>(),
        vec![("low", false), ("medium", true), ("high", false), ("xhigh", false)]
    );
    assert!(crate::model_traits::supports_fast_mode("codex", "gpt-5.5", None));
    assert!(!crate::model_traits::supports_fast_mode("claudeAgent", "claude-fable-5", None));
    assert!(crate::model_traits::supports_fast_mode("claudeAgent", "claude-fable-5-2", None));
    assert!(!crate::model_traits::supports_fast_mode("grok", "grok-4.6", None));

    assert_eq!(
        crate::commands::model_selection_options("codex", "gpt-5.5", Some("medium"), false, false, None),
        None
    );
    assert_eq!(
        crate::commands::model_selection_options("codex", "gpt-5.5", Some("xhigh"), false, false, None),
        Some(json!({"reasoningEffort":"xhigh"}))
    );
    assert_eq!(
        crate::commands::model_selection_options("claudeAgent", "claude-opus-4-8", Some("ultrathink"), false, false, None),
        None
    );
    assert_eq!(
        crate::commands::model_selection_options("claudeAgent", "claude-opus-4-8", Some("ultracode"), false, false, None),
        Some(json!({"effort":"ultracode"}))
    );
    assert_eq!(
        crate::commands::model_selection_options("cursor", "gpt-5.5", None, false, false, None),
        Some(json!({"reasoningEffort":"medium"}))
    );

    let no_default = json!({"supportedReasoningEfforts":[{"value":"low","label":"Low"},{"value":"high","label":"High"}]});
    assert_eq!(
        crate::commands::model_selection_options(
            "cursor",
            "zz-no-default",
            None,
            false,
            false,
            Some(&no_default),
        ),
        None
    );
}

#[test]
fn runtime_empty_ladders_and_defaults_merge_with_static_capabilities_upstream() {
    let empty_runtime = json!({"supportedReasoningEfforts":[]});
    let cursor_levels = crate::model_traits::effort_levels_for_model(
        "cursor",
        "gpt-5.5",
        Some(&empty_runtime),
    );
    assert_eq!(
        cursor_levels.iter().map(|level| level.value.as_str()).collect::<Vec<_>>(),
        vec!["none", "low", "medium", "high", "xhigh"]
    );
    let claude_levels = crate::model_traits::effort_levels_for_model(
        "claudeAgent",
        "claude-opus-4-8",
        Some(&empty_runtime),
    );
    assert!(claude_levels.is_empty());
    let empty_rich = json!({"optionDescriptors":[]});
    assert!(crate::model_traits::effort_levels_for_model(
        "cursor",
        "gpt-5.5",
        Some(&empty_rich),
    ).is_empty());

    let no_default_runtime = json!({
        "supportedReasoningEfforts":[
            {"value":"low","label":"Low"},
            {"value":"high","label":"High"}
        ]
    });
    let levels = crate::model_traits::effort_levels_for_model(
        "codex",
        "gpt-5.4",
        Some(&no_default_runtime),
    );
    assert_eq!(crate::model_traits::default_effort_index(&levels), 1);

    let no_fast_runtime = json!({"supportedReasoningEfforts":[{"value":"high","label":"High"}]});
    assert!(!crate::model_traits::supports_fast_mode("cursor", "gpt-5.5", Some(&no_fast_runtime)));
    assert!(crate::model_traits::supports_fast_mode(
        "claudeAgent",
        "claude-fable-5-2",
        Some(&json!({"supportedReasoningEfforts":[{"value":"high","label":"High"}]})),
    ));

    let prompt_runtime = json!({
        "supportedReasoningEfforts":[
            {"value":"max","label":"Max"},
            {"value":"ultrathink","label":"Ultrathink"},
            {"value":"ultracode","label":"Ultracode"}
        ]
    });
    let prompt_levels = crate::model_traits::effort_levels_for_model(
        "claudeAgent",
        "claude-opus-4-8",
        Some(&prompt_runtime),
    );
    assert_eq!(
        prompt_levels.iter().find(|level| level.value == "ultrathink").map(|level| level.control),
        Some(crate::model_metadata::StaticEffortControl::PromptPrefix)
    );
    assert_eq!(
        prompt_levels.iter().find(|level| level.value == "ultracode").and_then(|level| level.api_effort_value.as_deref()),
        Some("xhigh")
    );

    let rich_without_default = json!({
        "optionDescriptors":[{
            "id":"reasoningEffort",
            "type":"select",
            "options":[{"id":"low","label":"Low"},{"id":"high","label":"High"}]
        }],
        "defaultReasoningEffort":"high"
    });
    let rich_levels = crate::model_traits::effort_levels_for_model(
        "cursor",
        "gpt-5.5",
        Some(&rich_without_default),
    );
    assert!(!rich_levels.iter().any(|level| level.is_default));
    assert_eq!(crate::model_traits::default_effort_index(&rich_levels), 0);

    let claude_rich_without_default = json!({
        "optionDescriptors":[{
            "id":"effort",
            "type":"select",
            "options":[{"id":"low","label":"Low"},{"id":"high","label":"High"}]
        }],
        "defaultReasoningEffort":"high",
        "supportedReasoningEfforts":[{"value":"low"},{"value":"high"}]
    });
    let claude_rich_levels = crate::model_traits::effort_levels_for_model(
        "claudeAgent",
        "claude-opus-4-8",
        Some(&claude_rich_without_default),
    );
    assert!(claude_rich_levels.iter().any(|level| level.value == "high" && level.is_default));

    let claude_rich_without_legacy_field = json!({
        "optionDescriptors":[{
            "id":"effort",
            "type":"select",
            "options":[{"id":"low","label":"Low"},{"id":"high","label":"High"}]
        }],
        "defaultReasoningEffort":"high"
    });
    let without_legacy_levels = crate::model_traits::effort_levels_for_model(
        "claudeAgent",
        "claude-opus-4-8",
        Some(&claude_rich_without_legacy_field),
    );
    assert!(!without_legacy_levels.iter().any(|level| level.is_default));

    let claude_rich_empty_legacy = json!({
        "optionDescriptors":[{
            "id":"effort",
            "type":"select",
            "options":[{"id":"low","label":"Low"},{"id":"high","label":"High"}]
        }],
        "supportedReasoningEfforts":[]
    });
    let empty_legacy_levels = crate::model_traits::effort_levels_for_model(
        "claudeAgent",
        "claude-opus-4-8",
        Some(&claude_rich_empty_legacy),
    );
    assert!(!empty_legacy_levels.iter().any(|level| level.is_default));
    assert_eq!(
        crate::commands::model_selection_options(
            "claudeAgent",
            "claude-opus-4-8",
            Some("ultrathink"),
            false,
            false,
            Some(&prompt_runtime),
        ),
        None
    );

    let descriptor_prompt_runtime = json!({
        "optionDescriptors":[{
            "id":"effort",
            "type":"select",
            "promptInjectedValues":["deepthink"],
            "options":[
                {"id":"high","label":"High"},
                {"id":"deepthink","label":"Deep Think","description":"Prompt-only deep mode"}
            ]
        }]
    });
    let levels = crate::model_traits::effort_levels_for_model(
        "claudeAgent",
        "claude-opus-4-8",
        Some(&descriptor_prompt_runtime),
    );
    let deepthink = levels.iter().find(|level| level.value == "deepthink").expect("deepthink level");
    assert_eq!(deepthink.control, crate::model_metadata::StaticEffortControl::PromptPrefix);
    assert_eq!(deepthink.description.as_deref(), Some("Prompt-only deep mode"));
    assert_eq!(
        crate::commands::model_selection_options(
            "claudeAgent",
            "claude-opus-4-8",
            Some("deepthink"),
            false,
            false,
            Some(&descriptor_prompt_runtime),
        ),
        None
    );
}


#[test]
fn composer_context_traits_resolve_static_runtime_and_rich_descriptors() {
    let static_trait = crate::model_traits::context_window_trait_for_model(
        "claudeAgent",
        "claude-opus-4-8",
        None,
    )
    .expect("static Claude auto-compact trait");
    assert_eq!(static_trait.id, "autoCompactWindow");
    assert_eq!(static_trait.label, "Auto-compact");
    assert_eq!(
        static_trait.options.iter().map(|choice| choice.value.as_str()).collect::<Vec<_>>(),
        vec!["auto", "200k", "400k", "1m"]
    );
    assert_eq!(
        crate::model_traits::select_trait_default(&static_trait).as_deref(),
        Some("auto")
    );
    assert_eq!(
        crate::model_traits::select_trait_value(&static_trait, Some("1m")).as_deref(),
        Some("1m")
    );

    let rich = json!({
        "optionDescriptors":[{
            "id":"contextWindow",
            "label":"Context Window",
            "type":"select",
            "currentValue":"extended",
            "options":[
                {"id":"standard","label":"Standard","isDefault":true},
                {"id":"extended","label":"Extended"}
            ]
        }]
    });
    let rich_trait = crate::model_traits::context_window_trait_for_model(
        "claudeAgent",
        "claude-opus-4-8",
        Some(&rich),
    )
    .expect("rich context trait");
    assert_eq!(rich_trait.id, "contextWindow");
    assert_eq!(rich_trait.runtime_current.as_deref(), Some("extended"));
    assert_eq!(
        crate::model_traits::select_trait_value(&rich_trait, Some("invalid")).as_deref(),
        Some("extended")
    );

    let legacy = json!({
        "contextWindowOptions":[
            {"value":"256k","label":"256k","isDefault":true},
            {"value":"1m","label":"1M"}
        ],
        "defaultContextWindow":"256k"
    });
    let legacy_trait = crate::model_traits::context_window_trait_for_model(
        "cursor",
        "gpt-5.5",
        Some(&legacy),
    )
    .expect("legacy runtime context trait");
    assert_eq!(legacy_trait.id, "contextWindow");
    assert_eq!(
        crate::model_traits::select_trait_value(&legacy_trait, None).as_deref(),
        Some("256k")
    );
}

#[test]
fn thinking_context_and_ultrafast_transport_follow_provider_contracts() {
    let claude_context = json!({"contextWindow":"1m"});
    assert_eq!(
        crate::commands::model_selection_options_from_draft(
            "claudeAgent",
            "claude-opus-4-8",
            Some(&claude_context),
            None,
        ),
        Some(json!({"autoCompactWindow":"1m"}))
    );
    let claude_default_context = json!({"autoCompactWindow":"auto"});
    assert_eq!(
        crate::commands::model_selection_options_from_draft(
            "claudeAgent",
            "claude-opus-4-8",
            Some(&claude_default_context),
            None,
        ),
        None
    );

    let thinking_off = json!({"thinking":false});
    assert_eq!(
        crate::commands::model_selection_options_from_draft(
            "claudeAgent",
            "claude-haiku-4-5",
            Some(&thinking_off),
            None,
        ),
        Some(json!({"thinking":false}))
    );
    let thinking_on = json!({"thinking":true});
    assert_eq!(
        crate::commands::model_selection_options_from_draft(
            "claudeAgent",
            "claude-haiku-4-5",
            Some(&thinking_on),
            None,
        ),
        None
    );

    let cursor_runtime = json!({
        "supportsThinkingToggle":true,
        "supportsFastMode":true,
        "contextWindowOptions":[
            {"value":"256k","label":"256k","isDefault":true},
            {"value":"1m","label":"1M"}
        ]
    });
    let cursor_options = json!({
        "thinking":false,
        "contextWindow":"1m",
        "fastMode":false
    });
    assert_eq!(
        crate::commands::model_selection_options_from_draft(
            "cursor",
            "claude-opus-4-8",
            Some(&cursor_options),
            Some(&cursor_runtime),
        ),
        Some(json!({
            "reasoningEffort":"high",
            "thinking":false,
            "contextWindow":"1m",
            "fastMode":false
        }))
    );
    let untouched_cursor = json!({"thinking":false,"contextWindow":"1m"});
    assert_eq!(
        crate::commands::model_selection_options_from_draft(
            "cursor",
            "claude-opus-4-8",
            Some(&untouched_cursor),
            Some(&cursor_runtime),
        ),
        Some(json!({
            "reasoningEffort":"high",
            "thinking":false,
            "contextWindow":"1m"
        }))
    );

    let rich_without_thinking = json!({
        "supportsThinkingToggle":true,
        "optionDescriptors":[{"id":"effort","label":"Reasoning","type":"select","options":[
            {"id":"low","label":"Low"},{"id":"high","label":"High","isDefault":true}
        ]}]
    });
    assert!(
        !crate::model_traits::supports_thinking_control(
            "cursor",
            "claude-opus-4-8",
            Some(&rich_without_thinking),
        ),
        "rich runtime descriptors own the visible Thinking row as a set"
    );

    let ultrafast_runtime = json!({"supportsUltrafastMode":true});
    let ultrafast_options = json!({"serviceTier":"ultrafast"});
    assert_eq!(
        crate::commands::model_selection_options_from_draft(
            "codex",
            "zz-no-efforts",
            Some(&ultrafast_options),
            Some(&ultrafast_runtime),
        ),
        Some(json!({"serviceTier":"ultrafast"}))
    );
    assert_eq!(
        crate::commands::model_selection_options_from_draft(
            "codex",
            "zz-no-efforts",
            Some(&ultrafast_options),
            None,
        ),
        Some(json!({"fastMode":false}))
    );
}

#[test]
fn codex_speed_option_conflicts_match_upstream_merge_rules() {
    let mut s = crate::state::ShellState::default();
    s.models = vec![crate::state::ModelOption {
        provider: "codex".into(),
        slug: "zz-speed".into(),
        name: "Speed test".into(),
    }];
    s.model_slug = "zz-speed".into();

    assert!(crate::commit_model_options_patch(
        &mut s,
        vec![(
            "serviceTier".into(),
            Some(json!("ultrafast")),
        )],
    ));
    let options = s.sticky_model_selections["codex"].options.as_ref().expect("ultrafast options");
    assert_eq!(options.get("serviceTier").and_then(serde_json::Value::as_str), Some("ultrafast"));
    assert!(options.get("fastMode").is_none());

    assert!(crate::commit_model_options_patch(
        &mut s,
        vec![("fastMode".into(), Some(json!(true)))],
    ));
    let options = s.sticky_model_selections["codex"].options.as_ref().expect("fast options");
    assert_eq!(options.get("fastMode").and_then(serde_json::Value::as_bool), Some(true));
    assert!(options.get("serviceTier").is_none());
}

#[test]
fn effective_trait_state_reads_scoped_options_and_runtime_current_values() {
    let mut s = crate::state::ShellState::default();
    s.models = vec![crate::state::ModelOption {
        provider: "cursor".into(),
        slug: "claude-opus-4-8".into(),
        name: "Claude Opus 4.8".into(),
    }];
    s.model_slug = "claude-opus-4-8".into();
    s.model_runtime_descriptors.insert(
        ("cursor".into(), "cursor".into(), "claude-opus-4-8".into()),
        json!({
            "supportsThinkingToggle":true,
            "optionDescriptors":[
                {"id":"thinking","label":"Thinking","type":"boolean","currentValue":false},
                {"id":"fastMode","label":"Fast Mode","type":"boolean","currentValue":true}
            ]
        }),
    );
    assert_eq!(crate::model_options::current_thinking_enabled(&s), Some(false));
    assert!(crate::model_options::effective_fast_mode_enabled(&s));

    assert!(crate::commit_model_options_patch(
        &mut s,
        vec![
            ("thinking".into(), Some(json!(true))),
            ("fastMode".into(), Some(json!(false))),
        ],
    ));
    assert_eq!(crate::model_options::current_thinking_enabled(&s), Some(true));
    assert!(!crate::model_options::effective_fast_mode_enabled(&s));
}


#[test]
fn starred_presets_roundtrip_and_apply_thinking_and_ultrafast() {
    let preset = crate::state::StarredModelPreset {
        provider: "codex".into(),
        instance_id: "codex".into(),
        slug: "zz-speed".into(),
        effort: None,
        fast_mode: Some(false),
        service_tier: Some("ultrafast".into()),
        thinking: Some(false),
    };
    let mut object = serde_json::Map::new();
    crate::insert_starred_models_into_object(&mut object, std::slice::from_ref(&preset));
    let row = object["starredModels"][0].as_object().expect("starred row");
    assert_eq!(row.get("serviceTier").and_then(serde_json::Value::as_str), Some("ultrafast"));
    assert_eq!(row.get("thinking").and_then(serde_json::Value::as_bool), Some(false));
    assert_eq!(crate::read_starred_models_from_object(&object), vec![preset.clone()]);

    let mut s = crate::state::ShellState::default();
    s.models = vec![crate::state::ModelOption {
        provider: "codex".into(),
        slug: "zz-speed".into(),
        name: "Speed test".into(),
    }];
    s.starred = vec![preset.clone()];
    s.model_runtime_descriptors.insert(
        ("codex".into(), "codex".into(), "zz-speed".into()),
        json!({"supportsUltrafastMode":true}),
    );
    crate::picker::select_row(
        &mut s,
        &crate::picker::PickerModelRow {
            key: "row-starred-0".into(),
            provider: "codex".into(),
            instance_id: "codex".into(),
            slug: "zz-speed".into(),
            display: "Speed test".into(),
            detail: String::new(),
            selectable: true,
            preset_index: Some(0),
        },
    );
    let options = s.sticky_model_selections["codex"].options.as_ref().expect("applied starred options");
    assert_eq!(options.get("serviceTier").and_then(serde_json::Value::as_str), Some("ultrafast"));

    s.model_runtime_descriptors.insert(
        ("codex".into(), "codex".into(), "zz-speed".into()),
        json!({}),
    );
    crate::picker::select_row(
        &mut s,
        &crate::picker::PickerModelRow {
            key: "row-starred-0".into(),
            provider: "codex".into(),
            instance_id: "codex".into(),
            slug: "zz-speed".into(),
            display: "Speed test".into(),
            detail: String::new(),
            selectable: true,
            preset_index: Some(0),
        },
    );
    let options = s.sticky_model_selections["codex"].options.as_ref().expect("fallback starred options");
    assert_eq!(options.get("fastMode").and_then(serde_json::Value::as_bool), Some(false));
    assert!(options.get("serviceTier").is_none());
}


#[test]
fn claude_context_stays_in_landing_draft_but_not_sticky_persistence() {
    let mut s = crate::state::ShellState::default();
    s.models = vec![crate::state::ModelOption {
        provider: "claudeAgent".into(),
        slug: "claude-opus-4-8".into(),
        name: "Claude Opus 4.8".into(),
    }];
    s.model_slug = "claude-opus-4-8".into();
    assert!(crate::commit_model_options_patch(
        &mut s,
        vec![(
            "autoCompactWindow".into(),
            Some(json!("1m")),
        )],
    ));
    let landing = s.landing_model_options.get("claudeAgent").expect("landing Claude options");
    assert_eq!(landing.get("autoCompactWindow").and_then(serde_json::Value::as_str), Some("1m"));
    assert!(s.sticky_model_selections["claudeAgent"].options.is_none());
    let effective = crate::model_options::current_model_options(&s);
    assert_eq!(
        crate::commands::model_selection_options_from_draft(
            "claudeAgent",
            "claude-opus-4-8",
            effective,
            None,
        ),
        Some(json!({"autoCompactWindow":"1m"}))
    );
}


#[test]
fn devin_transport_resolves_runtime_and_static_model_variants() {
    let fast = json!({"fastMode":true});
    assert_eq!(
        crate::commands::model_selection_options_from_draft(
            "devin",
            "swe-1-6",
            Some(&fast),
            None,
        ),
        Some(json!({"fastMode":true,"modelVariant":"swe-1-6-fast"}))
    );
    assert_eq!(
        crate::commands::model_selection_options_from_draft(
            "devin",
            "swe-1-7",
            Some(&fast),
            None,
        ),
        Some(json!({"fastMode":true,"modelVariant":"swe-1-7-lightning"}))
    );

    let runtime = json!({
        "defaultReasoningEffort":"medium",
        "supportedReasoningEfforts":[
            {"value":"low","label":"Low"},
            {"value":"medium","label":"Medium","isDefault":true},
            {"value":"high","label":"High"}
        ],
        "modelVariants":[
            {"model":"gpt-5-6-sol-low","reasoningEffort":"low","fastMode":false},
            {"model":"gpt-5-6-sol-high","reasoningEffort":"high","fastMode":false}
        ]
    });
    let low = json!({"reasoningEffort":"low","modelVariant":"gpt-5-6-sol-high"});
    assert_eq!(
        crate::commands::model_selection_options_from_draft(
            "devin",
            "gpt-5.6-sol",
            Some(&low),
            Some(&runtime),
        ),
        Some(json!({"reasoningEffort":"low","modelVariant":"gpt-5-6-sol-low"}))
    );

    let unmapped = json!({
        "supportsThinkingToggle":true,
        "modelVariants":[{"model":"custom-concrete-model"}]
    });
    let thinking_off = json!({"thinking":false,"modelVariant":"custom-concrete-model"});
    assert_eq!(
        crate::commands::model_selection_options_from_draft(
            "devin",
            "custom-family",
            Some(&thinking_off),
            Some(&unmapped),
        ),
        Some(json!({"thinking":false,"modelVariant":"custom-concrete-model"}))
    );

    let empty_runtime = json!({"supportsFastMode":true,"modelVariants":[]});
    assert_eq!(
        crate::commands::model_selection_options_from_draft(
            "devin",
            "swe-1-6",
            Some(&fast),
            Some(&empty_runtime),
        ),
        Some(json!({"fastMode":true}))
    );

    let all_fast = json!({
        "supportsFastMode":true,
        "modelVariants":[
            {"model":"devin-fast-1","reasoningEffort":"medium","fastMode":true},
            {"model":"devin-fast-2","reasoningEffort":"high","fastMode":true}
        ]
    });
    let standard = json!({"fastMode":false});
    assert_eq!(
        crate::commands::model_selection_options_from_draft(
            "devin",
            "devin",
            Some(&standard),
            Some(&all_fast),
        ),
        None
    );
}


#[test]
fn opencode_transport_passes_agent_and_unvalidated_variant_without_runtime_ladder() {
    let stored = json!({"variant":"freeform-high","agent":"build"});
    assert_eq!(
        crate::commands::model_selection_options_from_draft(
            "opencode",
            "openai/gpt-5",
            Some(&stored),
            None,
        ),
        Some(json!({"variant":"freeform-high","agent":"build"}))
    );
    let runtime = json!({"optionDescriptors":[{
        "id":"variant",
        "type":"select",
        "options":[{"id":"low","label":"Low"},{"id":"high","label":"High"}]
    }]});
    assert_eq!(
        crate::commands::model_selection_options_from_draft(
            "opencode",
            "openai/gpt-5",
            Some(&stored),
            Some(&runtime),
        ),
        Some(json!({"agent":"build"}))
    );
}


#[test]
fn pi_omp_and_antigravity_transport_follow_provider_specific_normalization() {
    assert_eq!(
        crate::commands::model_selection_options("omp", "openai/gpt-5", Some("auto"), false, false, None),
        Some(json!({"thinkingLevel":"auto"}))
    );
    assert_eq!(
        crate::commands::model_selection_options("pi", "pi-model", Some("invalid"), false, false, None),
        None
    );
    assert_eq!(
        crate::commands::model_selection_options(
            "antigravity",
            "orchestrator",
            Some("planner-alpha"),
            false,
            false,
            Some(&json!({"supportedReasoningEfforts":[{"value":"low","label":"Low"}]})),
        ),
        Some(json!({"reasoningEffort":"planner-alpha"}))
    );
    assert_eq!(
        crate::commands::model_selection_options(
            "antigravity",
            "unknown-model",
            Some("raw-before-discovery"),
            false,
            false,
            None,
        ),
        Some(json!({"reasoningEffort":"raw-before-discovery"}))
    );
    assert_eq!(
        crate::commands::model_selection_options(
            "antigravity",
            "unknown-model",
            Some("invalid-after-discovery"),
            false,
            false,
            Some(&json!({"supportedReasoningEfforts":[{"value":"low","label":"Low"}]})),
        ),
        None
    );
}


#[test]
fn codex_unknown_model_preserves_forward_compatible_effort_before_discovery() {
    assert_eq!(
        crate::commands::model_selection_options(
            "codex",
            "future-runtime-only-model",
            Some("future-effort"),
            false,
            false,
            None,
        ),
        Some(json!({"reasoningEffort":"future-effort"}))
    );
    assert_eq!(
        crate::commands::model_selection_options(
            "codex",
            "gpt-5.3-codex",
            Some("future-invalid"),
            false,
            false,
            None,
        ),
        None
    );
    assert_eq!(
        crate::commands::model_selection_options(
            "codex",
            "future-runtime-only-model",
            Some("future-invalid"),
            false,
            false,
            Some(&json!({"supportedReasoningEfforts":[{"value":"low","label":"Low"}]})),
        ),
        None
    );
}


#[test]
fn opencode_agent_trait_defaults_commits_and_transports_upstream_values() {
    let mut s = crate::state::ShellState::default();
    s.models = vec![crate::state::ModelOption {
        provider: "opencode".into(),
        slug: "openai/gpt-5".into(),
        name: "GPT-5".into(),
    }];
    s.model_slug = "openai/gpt-5".into();
    assert!(!crate::picker::has_agent_trait_control(&s));

    s.provider_agents.insert(
        ("opencode".into(), "opencode".into(), String::new()),
        vec![
            crate::state::ProviderAgentOption {
                name: "build".into(),
                display_name: "Build".into(),
                description: "Default coding agent".into(),
            },
            crate::state::ProviderAgentOption {
                name: "plan".into(),
                display_name: "Plan".into(),
                description: "Plan before editing".into(),
            },
        ],
    );
    assert!(crate::picker::has_agent_trait_control(&s));
    assert_eq!(crate::picker::selected_agent_value(&s).as_deref(), Some("build"));

    let options = crate::picker::trait_menu_options(&s, "agent");
    assert_eq!(options.len(), 2);
    assert_eq!(options[0].label, "Build (default)");
    assert!(options[0].selected);
    assert_eq!(options[1].label, "Plan");
    assert_eq!(options[1].description, "");
    assert!(!options[1].selected);

    crate::picker::commit_trait_menu_value(&mut s, "agent", "plan");
    let effective = crate::model_options::current_model_options(&s).expect("agent options");
    assert_eq!(effective.get("agent").and_then(serde_json::Value::as_str), Some("plan"));
    assert_eq!(crate::picker::selected_agent_value(&s).as_deref(), Some("plan"));
    assert_eq!(
        crate::commands::model_selection_options_from_draft(
            "opencode",
            "openai/gpt-5",
            Some(effective),
            None,
        ),
        Some(json!({"agent":"plan"}))
    );

    crate::picker::commit_trait_menu_value(&mut s, "agent", "build");
    assert!(crate::model_options::current_model_options(&s).is_none());
    assert_eq!(crate::picker::selected_agent_value(&s).as_deref(), Some("build"));
}


fn fast_mode_activity(kind: &str, payload: serde_json::Value) -> serde_json::Value {
    json!({"kind": kind, "payload": payload})
}

#[test]
fn fast_mode_notice_derivation_matches_upstream_activity_rules() {
    assert_eq!(crate::state::fast_mode_notice_from_activities(&[]), None);
    assert_eq!(
        crate::state::fast_mode_notice_from_activities(&[fast_mode_activity(
            "fast-mode.state",
            json!({"state":"on"}),
        )]),
        None
    );
    for reason in ["sdk_opt_in_required", "preference", "pending"] {
        assert_eq!(
            crate::state::fast_mode_notice_from_activities(&[fast_mode_activity(
                "fast-mode.state",
                json!({"state":"off","disabledReason":reason}),
            )]),
            None
        );
    }

    let blocked = crate::state::fast_mode_notice_from_activities(&[fast_mode_activity(
        "fast-mode.state",
        json!({"state":"off","disabledReason":"free"}),
    )])
    .expect("blocked notice");
    assert_eq!(blocked.kind, "blocked");
    assert_eq!(blocked.label, "Fast unavailable");
    assert_eq!(
        blocked.detail,
        "Fast mode is not active: this Claude plan does not include it. Requests run at standard speed."
    );

    let cooldown = crate::state::fast_mode_notice_from_activities(&[
        fast_mode_activity("fast-mode.state", json!({"state":"off","disabledReason":"free"})),
        fast_mode_activity("fast-mode.state", json!({"state":"cooldown"})),
    ])
    .expect("cooldown notice");
    assert_eq!(cooldown.kind, "cooldown");
    assert_eq!(cooldown.label, "Fast paused");
    assert_eq!(
        cooldown.detail,
        "Fast mode is paused after a rate limit. Requests run at standard speed for now."
    );

    assert_eq!(
        crate::state::fast_mode_notice_from_activities(&[
            fast_mode_activity("fast-mode.state", json!({"state":"off","disabledReason":"free"})),
            fast_mode_activity("provider.handoff", json!({})),
        ]),
        None
    );
    assert!(
        crate::state::fast_mode_notice_from_activities(&[
            fast_mode_activity("fast-mode.state", json!({"state":"off","disabledReason":"free"})),
            fast_mode_activity("provider.handoff.failed", json!({})),
        ])
        .is_some()
    );
}

#[test]
fn fast_mode_notice_is_claude_only_and_requires_requested_supported_fast_mode() {
    let mut s = crate::state::ShellState::default();
    s.models = vec![
        crate::state::ModelOption {
            provider: "claudeAgent".into(),
            slug: "claude-opus-5".into(),
            name: "Claude Opus 5".into(),
        },
        crate::state::ModelOption {
            provider: "codex".into(),
            slug: "gpt-5.3-codex".into(),
            name: "GPT-5.3 Codex".into(),
        },
    ];
    s.fast_mode_notice = Some(crate::state::FastModeNotice {
        kind: "blocked".into(),
        label: "Fast unavailable".into(),
        detail: "detail".into(),
    });
    s.fast_mode_notice_thread_id = "thread-1".into();
    s.selected_thread = Some("thread-1".into());

    crate::commit_model_selection_for_instance(
        &mut s,
        "claudeAgent",
        "claudeAgent",
        "claude-opus-5",
        "Claude Opus 5",
    );
    assert!(crate::picker::composer_fast_mode_notice(&s).is_none());
    assert!(crate::commit_model_options_patch(
        &mut s,
        vec![("fastMode".into(), Some(json!(true)))],
    ));
    let notice = crate::picker::composer_fast_mode_notice(&s).expect("claude notice");
    assert_eq!(notice.label, "Fast unavailable");

    crate::commit_model_selection_for_instance(
        &mut s,
        "codex",
        "codex",
        "gpt-5.3-codex",
        "GPT-5.3 Codex",
    );
    assert!(crate::commit_model_options_patch(
        &mut s,
        vec![("fastMode".into(), Some(json!(true)))],
    ));
    assert!(crate::picker::composer_fast_mode_notice(&s).is_none());
}


#[test]
fn composer_chip_display_names_strip_only_upstream_family_prefixes() {
    assert_eq!(
        crate::composer::composer_model_display_name("claudeAgent", "Claude Opus 5"),
        "Opus 5"
    );
    assert_eq!(
        crate::composer::composer_model_display_name("claudeAgent", "claude\tsonnet 5"),
        "sonnet 5"
    );
    assert_eq!(
        crate::composer::composer_model_display_name("claudeAgent", "Claude"),
        "Claude"
    );
    assert_eq!(
        crate::composer::composer_model_display_name("codex", "GPT-5.3 Codex"),
        "5.3 Codex"
    );
    assert_eq!(
        crate::composer::composer_model_display_name("cursor", "GPT-5.3 Codex"),
        "GPT-5.3 Codex"
    );
    assert_eq!(
        crate::composer::composer_model_display_name("opencode", "OpenAI GPT-5"),
        "OpenAI GPT-5"
    );
}

#[test]
fn composer_chip_summary_includes_account_status_and_speed_badges() {
    let settings = json!({
        "providers": {
            "codex": {
                "accounts": [{"id":"work","label":"Work","accentColor":"#ff3366"}]
            }
        }
    });
    let mut s = crate::state::ShellState::default();
    s.provider_account_options = crate::derive_provider_account_options(&settings, &[]);
    s.models = vec![crate::state::ModelOption {
        provider: "codex".into(),
        slug: "gpt-5.3-codex".into(),
        name: "GPT-5.3 Codex".into(),
    }];
    s.model_runtime_descriptors.insert(
        ("codex_work".into(), "codex".into(), "gpt-5.3-codex".into()),
        json!({
            "supportsFastMode":true,
            "supportsUltrafastMode":true,
            "optionDescriptors":[{
                "id":"reasoningEffort",
                "type":"select",
                "currentValue":"low",
                "options":[
                    {"id":"low","label":"Low"},
                    {"id":"medium","label":"Medium","isDefault":true},
                    {"id":"high","label":"High"}
                ]
            }]
        }),
    );
    crate::commit_model_selection_for_instance(
        &mut s,
        "codex",
        "codex_work",
        "gpt-5.3-codex",
        "GPT-5.3 Codex",
    );

    let descriptor_key = ("codex_work".into(), "codex".into(), "gpt-5.3-codex".into());
    let descriptor = s.model_runtime_descriptors.get(&descriptor_key).expect("runtime descriptor");
    let levels = crate::model_traits::effort_levels_for_model("codex", "gpt-5.3-codex", Some(descriptor));
    assert_eq!(levels.iter().map(|level| level.value.as_str()).collect::<Vec<_>>(), vec!["low", "medium", "high"]);
    assert_eq!(crate::model_traits::descriptor_current_effort(descriptor).as_deref(), Some("low"));
    let summary = crate::composer::composer_model_chip_summary(&s);
    assert_eq!(summary.model_label, "5.3 Codex");
    assert_eq!(summary.account_name.as_deref(), Some("Work"));
    assert_eq!(summary.account_accent_color.as_deref(), Some("#ff3366"));
    assert_eq!(summary.status_label.as_deref(), Some("Low"));
    assert!(!summary.shows_fast_badge);
    assert!(!summary.shows_ultrafast_badge);

    assert!(crate::commit_model_options_patch(
        &mut s,
        vec![("fastMode".into(), Some(json!(true)))],
    ));
    let summary = crate::composer::composer_model_chip_summary(&s);
    assert!(summary.shows_fast_badge);
    assert!(!summary.shows_ultrafast_badge);

    assert!(crate::commit_model_options_patch(
        &mut s,
        vec![("serviceTier".into(), Some(json!("ultrafast")))],
    ));
    let summary = crate::composer::composer_model_chip_summary(&s);
    assert!(!summary.shows_fast_badge);
    assert!(summary.shows_ultrafast_badge);
}

#[test]
fn composer_chip_summary_matches_claude_status_and_context_rules() {
    let mut s = crate::state::ShellState::default();
    s.models = vec![crate::state::ModelOption {
        provider: "claudeAgent".into(),
        slug: "claude-opus-5".into(),
        name: "Claude Opus 5".into(),
    }];
    s.model_runtime_descriptors.insert(
        ("claudeAgent".into(), "claudeAgent".into(), "claude-opus-5".into()),
        json!({
            "supportsFastMode":true,
            "supportsThinkingToggle":true,
            "optionDescriptors":[
                {
                    "id":"effort",
                    "type":"select",
                    "currentValue":"medium",
                    "promptInjectedValues":["ultrathink"],
                    "options":[
                        {"id":"low","label":"Low"},
                        {"id":"medium","label":"Medium","isDefault":true},
                        {"id":"high","label":"High"},
                        {"id":"ultrathink","label":"Ultrathink"}
                    ]
                },
                {"id":"thinking","type":"boolean","currentValue":true},
                {"id":"fastMode","type":"boolean","currentValue":false},
                {
                    "id":"autoCompactWindow",
                    "type":"select",
                    "options":[
                        {"id":"auto","label":"Auto","isDefault":true},
                        {"id":"200k","label":"200k"},
                        {"id":"1m","label":"1M"}
                    ]
                }
            ]
        }),
    );
    crate::commit_model_selection_for_instance(
        &mut s,
        "claudeAgent",
        "claudeAgent",
        "claude-opus-5",
        "Claude Opus 5",
    );

    let summary = crate::composer::composer_model_chip_summary(&s);
    assert_eq!(summary.model_label, "Opus 5");
    assert_eq!(summary.status_label.as_deref(), Some("Medium"));
    assert_eq!(summary.context_window_label, None);

    s.sticky_model_selections
        .get_mut("claudeAgent")
        .expect("sticky claude selection")
        .options = Some(json!({"effort":"ultrathink"}));
    let summary = crate::composer::composer_model_chip_summary(&s);
    assert_eq!(summary.status_label.as_deref(), Some("Medium"));

    s.sticky_model_selections
        .get_mut("claudeAgent")
        .expect("sticky claude selection")
        .options = Some(json!({"effort":"provider-custom"}));
    let summary = crate::composer::composer_model_chip_summary(&s);
    assert_eq!(summary.status_label.as_deref(), Some("provider-custom"));

    s.prompt = rune::TextEdit::new("ultrathink fix the chip");
    let summary = crate::composer::composer_model_chip_summary(&s);
    assert_eq!(summary.status_label.as_deref(), Some("Ultrathink"));
    s.prompt = rune::TextEdit::new("");

    s.selected_thread = Some("thread-1".into());
    s.thread_model_options
        .entry("thread-1".into())
        .or_default()
        .insert("claudeAgent".into(), json!({"autoCompactWindow":"1m"}));
    let summary = crate::composer::composer_model_chip_summary(&s);
    assert_eq!(summary.context_window_label.as_deref(), Some("(1M next)"));
}

#[test]
fn composer_chip_freezes_effort_label_while_slider_picker_is_open() {
    let mut s = crate::state::ShellState::default();
    s.tour_step = -1;
    s.onboarding_step = -1;
    s.surface = "chat".into();
    s.models = vec![crate::state::ModelOption {
        provider: "codex".into(),
        slug: "gpt-5.3-codex".into(),
        name: "GPT-5.3 Codex".into(),
    }];
    s.model_runtime_descriptors.insert(
        ("codex".into(), "codex".into(), "gpt-5.3-codex".into()),
        json!({
            "supportedReasoningEfforts":[
                {"value":"low","label":"Low"},
                {"value":"medium","label":"Medium","isDefault":true},
                {"value":"high","label":"High"},
                {"value":"xhigh","label":"Extra high"}
            ],
            "defaultReasoningEffort":"medium"
        }),
    );
    crate::commit_model_selection_for_instance(
        &mut s,
        "codex",
        "codex",
        "gpt-5.3-codex",
        "GPT-5.3 Codex",
    );
    assert!(crate::commit_model_options_patch(
        &mut s,
        vec![("reasoningEffort".into(), Some(json!("low")))],
    ));

    let mut rt = rune::Runtime::new(s, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    let closed_chip = rt.presented("model-chip").expect("model chip").0;

    rt.update(|s, _| {
        s.picker_open = true;
        crate::picker::prepare_open(s);
    });
    let frozen = rt
        .state
        .model_chip_frozen_label
        .as_ref()
        .expect("slider picker opening freezes the trigger label");
    assert_eq!(frozen.model_label, "5.3 Codex");
    assert_eq!(frozen.status_label.as_deref(), Some("Low"));

    rt.frame(1.0 / 60.0);
    let initial_chip = rt.presented("model-chip").expect("model chip").0;
    assert!(
        (initial_chip[2] - closed_chip[2]).abs() < 0.5,
        "opening the slider picker must not resize the trigger: closed {closed_chip:?}, open {initial_chip:?}",
    );
    assert!(rt.presented("model-chip-open-placeholder").is_some());

    rt.update(|s, _| {
        assert!(crate::commit_model_options_patch(
            s,
            vec![("reasoningEffort".into(), Some(json!("xhigh")))],
        ));
    });
    rt.frame(1.0 / 60.0);
    let frozen_chip = rt.presented("model-chip").expect("model chip").0;
    assert!(
        (frozen_chip[2] - initial_chip[2]).abs() < 0.5,
        "open slider picker must keep the trigger width frozen: {initial_chip:?} vs {frozen_chip:?}",
    );
    assert_eq!(
        rt.state
            .model_chip_frozen_label
            .as_ref()
            .and_then(|label| label.status_label.as_deref()),
        Some("Low"),
    );

    rt.update(|s, _| crate::picker::close_picker(s));
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("model-chip-open-placeholder").is_none());
    assert!(rt.state.model_chip_frozen_label.is_none());
    let live_chip = rt.presented("model-chip").expect("model chip").0;
    assert!(
        live_chip[2] > frozen_chip[2] + 1.0,
        "closing must restore the live wider effort label: frozen {frozen_chip:?}, live {live_chip:?}",
    );
}

#[test]
fn composer_chip_does_not_freeze_in_menu_mode() {
    let mut s = crate::state::ShellState::default();
    s.settings_toggles
        .insert("chats-effort-slider".to_string(), false);
    s.models = vec![crate::state::ModelOption {
        provider: "codex".into(),
        slug: "gpt-5.3-codex".into(),
        name: "GPT-5.3 Codex".into(),
    }];
    s.model_runtime_descriptors.insert(
        ("codex".into(), "codex".into(), "gpt-5.3-codex".into()),
        json!({
            "supportedReasoningEfforts":[
                {"value":"low","label":"Low"},
                {"value":"medium","label":"Medium","isDefault":true}
            ]
        }),
    );
    crate::commit_model_selection_for_instance(
        &mut s,
        "codex",
        "codex",
        "gpt-5.3-codex",
        "GPT-5.3 Codex",
    );

    s.picker_open = true;
    crate::picker::prepare_open(&mut s);
    assert!(s.model_chip_frozen_label.is_none());
    crate::picker::close_picker(&mut s);
    assert!(!s.picker_open);
}

#[test]
fn context_window_composer_label_matches_upstream_matrix() {
    let model = "claude-fable-5-1";
    let cases: [(
        Option<&str>,
        Option<&str>,
        Option<f64>,
        Option<&str>,
        Option<&str>,
    ); 12] = [
        (Some("auto"), Some("auto"), Some(967_000.0), Some(model), Some("(1M)")),
        (Some("auto"), Some("auto"), Some(367_000.0), Some(model), Some("(400k)")),
        (Some("400k"), Some("400k"), Some(367_000.0), Some(model), Some("(400k)")),
        (Some("400k"), Some("1m"), Some(367_000.0), Some(model), Some("(400k · 1M next)")),
        (Some("1m"), Some("1m"), Some(967_000.0), Some("claude-fable-5-1[1m]"), Some("(1M)")),
        (Some("1m"), Some("1m"), Some(167_000.0), Some(model), Some("(200k)")),
        (Some("200k"), Some("1m"), Some(167_000.0), Some(model), Some("(200k · 1M next)")),
        (Some("1m"), Some("auto"), Some(967_000.0), Some(model), Some("(1M · Auto next)")),
        (None, Some("1m"), None, None, Some("(1M next)")),
        (None, Some("auto"), None, None, None),
        (Some("1m"), Some("1m"), Some(967_000.0), Some("claude-opus-4-7"), Some("(1M next)")),
        (Some("1m"), Some("1m"), Some(50_000.0), Some(model), Some("(1M target)")),
    ];

    for (applied, selected, max_tokens, observed_model, expected) in cases {
        let runtime = crate::context_window::ContextWindowRuntime {
            applied_value: applied.map(str::to_string),
            observed_model: observed_model.map(str::to_string),
            observed_max_tokens: max_tokens,
            ..Default::default()
        };
        let label = crate::context_window::composer_label(
            "claudeAgent",
            model,
            Some(&runtime),
            selected,
        );
        assert_eq!(
            label.as_deref(),
            expected,
            "applied {applied:?}, selected {selected:?}, max {max_tokens:?}, observed {observed_model:?}",
        );
        assert_eq!(
            crate::context_window::composer_label("codex", model, Some(&runtime), selected),
            None,
        );
    }
}

fn context_activity(kind: &str, payload: serde_json::Value) -> serde_json::Value {
    json!({"kind":kind,"payload":payload})
}

fn context_cache(model: &str) -> serde_json::Value {
    json!({
        "model":model,
        "observedAt":"2026-09-17T00:00:00.000Z",
        "state":"unknown",
        "source":"request-usage"
    })
}

#[test]
fn context_window_runtime_keeps_stable_observed_budget() {
    let model = "claude-fable-5-1";
    let activities = vec![
        context_activity("context-window.configured", json!({"cleared":true})),
        context_activity("context-window.updated", json!({
            "usedTokens":1000,
            "maxTokens":200_000,
            "claudeCache":context_cache(model)
        })),
        context_activity("context-window.updated", json!({
            "usedTokens":2000,
            "maxTokens":1_000_000,
            "claudeCache":context_cache(model)
        })),
        context_activity("context-window.updated", json!({
            "usedTokens":3000,
            "maxTokens":200_000,
            "claudeCache":context_cache(model)
        })),
    ];

    let runtime = crate::context_window::runtime_from_activities(&activities);
    assert_eq!(runtime.applied_value.as_deref(), Some("auto"));
    assert_eq!(runtime.observed_model.as_deref(), Some(model));
    assert_eq!(runtime.observed_max_tokens, Some(1_000_000.0));
    assert_eq!(
        crate::context_window::composer_label(
            "claudeAgent",
            model,
            Some(&runtime),
            Some("auto"),
        )
        .as_deref(),
        Some("(1M)"),
    );
}

#[test]
fn context_window_runtime_resets_across_handoff_and_configuration() {
    let model = "claude-fable-5-1";
    let base = vec![
        context_activity("context-window.configured", json!({"cleared":true})),
        context_activity("context-window.updated", json!({
            "usedTokens":2000,
            "maxTokens":1_000_000,
            "claudeCache":context_cache(model)
        })),
    ];
    let mut handoff = base.clone();
    handoff.push(context_activity("provider.handoff", json!({})));
    assert!(crate::context_window::runtime_from_activities(&handoff)
        .observed_model
        .is_none());

    let mut reconfigured = base.clone();
    reconfigured.push(context_activity(
        "context-window.configured",
        json!({"maxTokens":200_000}),
    ));
    let reconfigured = crate::context_window::runtime_from_activities(&reconfigured);
    assert!(reconfigured.observed_model.is_none());
    assert_eq!(reconfigured.applied_value.as_deref(), Some("200k"));

    let mut same_configuration_restart = base.clone();
    same_configuration_restart.push(context_activity(
        "context-compaction",
        json!({"state":"compacted"}),
    ));
    same_configuration_restart.push(context_activity(
        "context-window.configured",
        json!({"cleared":true}),
    ));
    same_configuration_restart.push(context_activity(
        "context-window.updated",
        json!({"usedTokens":1000,"maxTokens":200_000,"claudeCache":context_cache(model)}),
    ));
    let restarted = crate::context_window::runtime_from_activities(&same_configuration_restart);
    assert_eq!(restarted.observed_max_tokens, Some(1_000_000.0));
}

#[test]
fn context_window_usage_derives_meter_display_and_epoch_reset() {
    let model = "claude-fable-5-1";
    let activities = vec![
        context_activity("context-window.configured", json!({"maxTokens":1_000_000})),
        context_activity("context-window.updated", json!({
            "usedTokens":20_000,
            "maxTokens":1_000_000,
            "claudeCache":context_cache(model)
        })),
    ];
    let runtime = crate::context_window::runtime_from_activities(&activities);
    let usage = runtime.usage.as_ref().expect("latest usage snapshot");
    assert_eq!(usage.used_tokens, 20_000.0);
    assert_eq!(usage.used_percentage, Some(2.0));
    assert_eq!(usage.remaining_tokens, Some(980_000.0));
    assert!(usage.has_reliable_token_ratio());
    assert_eq!(
        crate::context_window::meter_display(usage),
        (
            Some("2%".to_string()),
            "20k".to_string(),
            2.0,
            "Context window 2% used".to_string(),
        ),
    );

    let mut reconfigured = activities.clone();
    reconfigured.push(context_activity(
        "context-window.configured",
        json!({"maxTokens":200_000}),
    ));
    assert!(crate::context_window::runtime_from_activities(&reconfigured)
        .usage
        .is_none());

    let mut compacted = activities;
    compacted.push(context_activity(
        "context-compaction",
        json!({"state":"compacted"}),
    ));
    assert!(crate::context_window::runtime_from_activities(&compacted)
        .usage
        .is_none());
}

#[test]
fn context_window_meter_formats_upstream_token_and_percentage_labels() {
    assert_eq!(crate::context_window::format_tokens(Some(999.0)), "999");
    assert_eq!(crate::context_window::format_tokens(Some(9_900.0)), "9.9k");
    assert_eq!(crate::context_window::format_tokens(Some(20_000.0)), "20k");
    assert_eq!(crate::context_window::format_tokens(Some(1_000_000.0)), "1m");
    assert_eq!(crate::context_window::format_percentage(Some(9.94)).as_deref(), Some("9.9%"));
    assert_eq!(crate::context_window::format_percentage(Some(10.4)).as_deref(), Some("10%"));
}

#[test]
fn context_window_cache_model_is_optional_but_nonempty_when_present() {
    let valid_without_model = vec![context_activity("context-window.updated", json!({
        "usedTokens":1,
        "claudeCache":{
            "observedAt":"2026-09-17T00:00:00.000Z",
            "state":"unknown",
            "source":"request-usage"
        }
    }))];
    let cache = crate::context_window::runtime_from_activities(&valid_without_model)
        .claude_cache
        .expect("cache observations do not require a model");
    assert_eq!(cache.model, None);

    let whitespace_model = vec![context_activity("context-window.updated", json!({
        "usedTokens":1,
        "claudeCache":{
            "model":"   ",
            "observedAt":"2026-09-17T00:00:00.000Z",
            "state":"unknown",
            "source":"request-usage"
        }
    }))];
    assert!(crate::context_window::runtime_from_activities(&whitespace_model)
        .claude_cache
        .is_none());
}

#[test]
fn context_window_selection_status_exposes_current_and_next_labels() {
    let activities = vec![
        context_activity("context-window.configured", json!({"maxTokens":1_000_000})),
        context_activity("context-window.updated", json!({
            "usedTokens":20_000,
            "maxTokens":1_000_000,
        })),
    ];
    let runtime = crate::context_window::runtime_from_activities(&activities);
    let status = crate::context_window::selection_status(Some(&runtime), Some("200k"));
    assert_eq!(status.active_label.as_deref(), Some("1M"));
    assert_eq!(status.selected_label.as_deref(), Some("200k"));
    assert_eq!(status.pending_selected_label.as_deref(), Some("200k"));
    let settled = crate::context_window::selection_status(Some(&runtime), Some("1m"));
    assert!(settled.pending_selected_label.is_none());
}

#[test]
fn context_window_cache_observation_is_parsed_and_reassessed() {
    let cache = json!({
        "nativeSessionId":"native-session-1",
        "lifecycleGeneration":"generation-1",
        "model":"claude-opus-5",
        "observedAt":"2026-09-17T00:00:00.000Z",
        "state":"likely-warm",
        "source":"request-usage",
        "contextTokens":120_000,
        "ttlSeconds":3_600,
        "partialTtlSeconds":600,
        "lastResponseAt":"2026-09-17T00:00:00.000Z",
        "cacheReferenceAt":"2026-09-17T00:00:00.000Z",
        "processId":"process-1",
        "estimatedCacheWriteUsd":0.0123,
        "lastRequest":{
            "messageId":"message-1",
            "inputTokens":1_000,
            "cacheReadInputTokens":80_000,
            "cacheCreationInputTokens":20_000
        }
    });
    let activities = vec![context_activity("context-window.updated", json!({
        "usedTokens":20_000,
        "maxTokens":1_000_000,
        "totalProcessedTokens":50_000,
        "tokenAccountingVersion":1,
        "compactsAutomatically":true,
        "claudeCache":cache,
    }))];
    let runtime = crate::context_window::runtime_from_activities(&activities);
    let cache = runtime.claude_cache.as_ref().expect("valid cache observation");
    assert_eq!(cache.context_tokens, Some(120_000.0));
    assert_eq!(cache.ttl_seconds, Some(3_600.0));
    assert_eq!(cache.partial_ttl_seconds, Some(600.0));
    assert_eq!(cache.native_session_id.as_deref(), Some("native-session-1"));
    assert_eq!(cache.lifecycle_generation.as_deref(), Some("generation-1"));
    assert_eq!(cache.process_id.as_deref(), Some("process-1"));
    assert_eq!(cache.estimated_cache_write_usd, Some(0.0123));
    let request = cache.last_request.as_ref().expect("last request");
    assert_eq!(request.message_id, "message-1");
    assert_eq!(request.cache_read_input_tokens, Some(80_000.0));
    let usage = runtime.usage.as_ref().expect("usage snapshot");
    assert!(usage.compacts_automatically);
    assert_eq!(usage.total_processed_tokens, Some(50_000.0));
    assert_eq!(usage.token_accounting_version, Some(1));

    let observed_ms = chrono::DateTime::parse_from_rfc3339("2026-09-17T00:00:00.000Z")
        .expect("fixture timestamp")
        .timestamp_millis() as u64;
    let warm = crate::context_window::assess_claude_cache(Some(cache), observed_ms + 300_000);
    assert_eq!(warm.state, "likely-warm");
    assert_eq!(warm.idle_seconds, Some(300));
    let partial = crate::context_window::assess_claude_cache(Some(cache), observed_ms + 600_000);
    assert_eq!(partial.state, "unknown");
    let expired = crate::context_window::assess_claude_cache(Some(cache), observed_ms + 3_600_000);
    assert_eq!(expired.state, "likely-expired");
    assert_eq!(crate::context_window::format_cache_duration(30), "less than a minute");
    assert_eq!(crate::context_window::format_cache_duration(60), "1 minute");
    assert_eq!(crate::context_window::format_cache_duration(3_900), "1 hour 5 min");
}

#[test]
fn cumulative_cost_matches_upstream_turn_completed_derivation() {
    let activity = |payload: serde_json::Value| json!({"kind":"turn.completed","payload":payload});
    let deltas = vec![
        activity(json!({"totalCostUsd":0.01})),
        json!({"kind":"context-window.updated","payload":{"totalCostUsd":99}}),
        activity(json!({"totalCostUsd":0.02})),
    ];
    assert_eq!(crate::context_window::cumulative_cost_usd(&deltas), Some(0.03));
    let mixed = vec![
        activity(json!({"totalCostUsd":0.1})),
        activity(json!({"cumulativeCostUsd":0.5})),
        activity(json!({"totalCostUsd":0.2})),
    ];
    assert_eq!(crate::context_window::cumulative_cost_usd(&mixed), Some(0.8));
    assert_eq!(
        crate::context_window::cumulative_cost_usd(&[activity(json!({"totalCostUsd":"0.2"}))]),
        None,
    );
}

#[test]
fn cost_formatting_matches_upstream_precision_ladder() {
    assert_eq!(crate::context_window::format_cost_usd(0.00001), "$0.000010");
    assert_eq!(crate::context_window::format_cost_usd(0.0002), "$0.00020");
    assert_eq!(crate::context_window::format_cost_usd(0.002), "$0.0020");
    assert_eq!(crate::context_window::format_cost_usd(0.02), "$0.020");
    assert_eq!(crate::context_window::format_cost_usd(0.2), "$0.20");
}

#[test]
fn context_meter_tooltip_includes_session_cost_when_reported() {
    let mut state = composer_footer_test_state();
    state.cumulative_cost_usd = Some(0.01234);
    state.context_meter_tooltip_open = true;
    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    assert!(rt.presented("context-meter-session-cost").is_some());
}

#[test]
fn composer_compact_action_matches_claude_thread_state() {
    let mut state = composer_footer_test_state();
    let action = crate::composer::composer_compact_action(&state).expect("compact action");
    assert_eq!(action.thread_id, "thread-fast");
    assert_eq!(action.disabled_reason, None);
    assert!(!action.submitting);
    state.threads[0].session_status = "waiting".into();
    assert_eq!(
        crate::composer::composer_compact_action(&state).and_then(|action| action.disabled_reason),
        Some("Wait for Claude to finish before compacting."),
    );
    state.threads[0].session_status.clear();
    state.working = true;
    assert_eq!(
        crate::composer::composer_compact_action(&state).and_then(|action| action.disabled_reason),
        Some("Wait for Claude to finish before compacting."),
    );
    state.working = false;
    state.threads[0].has_pending_user_input = true;
    assert_eq!(
        crate::composer::composer_compact_action(&state).and_then(|action| action.disabled_reason),
        Some("Resolve the pending request before compacting."),
    );
    state.threads[0].has_pending_user_input = false;
    state.threads[0].has_claude_cache_review = true;
    assert_eq!(
        crate::composer::composer_compact_action(&state).and_then(|action| action.disabled_reason),
        Some("Choose how to resume the held message above."),
    );
    state.threads[0].has_claude_cache_review = false;
    state.model_native_commands.remove(&("claude_work".into(), "claudeAgent".into()));
    assert_eq!(
        crate::composer::composer_compact_action(&state).and_then(|action| action.disabled_reason),
        Some("Checking Claude's available commands..."),
    );
    state.model_native_commands.insert(("claude_work".into(), "claudeAgent".into()), Vec::new());
    assert_eq!(
        crate::composer::composer_compact_action(&state).and_then(|action| action.disabled_reason),
        Some("Compaction is unavailable for this Claude session."),
    );
    state.threads[0].provider = "codex".into();
    assert!(crate::composer::composer_compact_action(&state).is_none());
}

#[test]
fn claude_compact_command_matches_upstream_durable_user_turn_shape() {
    let command = crate::commands::new_claude_compact_command("thread-1", "full-access", "plan");
    assert_eq!(command.get("type").and_then(serde_json::Value::as_str), Some("thread.turn.start"));
    assert_eq!(command.get("threadId").and_then(serde_json::Value::as_str), Some("thread-1"));
    assert_eq!(command.get("dispatchMode").and_then(serde_json::Value::as_str), Some("queue"));
    assert_eq!(command.get("runtimeMode").and_then(serde_json::Value::as_str), Some("full-access"));
    assert_eq!(command.get("interactionMode").and_then(serde_json::Value::as_str), Some("plan"));
    assert!(command.get("modelSelection").is_none());
    assert!(command.get("commandId").and_then(serde_json::Value::as_str).is_some_and(|id| !id.is_empty()));
    assert!(command.get("createdAt").and_then(serde_json::Value::as_str).is_some_and(|id| !id.is_empty()));
    let message = command.get("message").expect("message");
    assert_eq!(message.get("role").and_then(serde_json::Value::as_str), Some("user"));
    assert_eq!(message.get("text").and_then(serde_json::Value::as_str), Some("/compact"));
    assert_eq!(message.get("attachments").and_then(serde_json::Value::as_array).map(Vec::len), Some(0));
    assert!(message.get("messageId").and_then(serde_json::Value::as_str).is_some_and(|id| !id.is_empty()));
}

#[test]
fn thread_detail_snapshot_refreshes_compact_action_state() {
    let mut state = composer_footer_test_state();
    state.threads[0].turn_status = "running".into();
    state.threads[0].session_status = "waiting".into();
    state.threads[0].has_pending_user_input = true;
    assert_eq!(
        crate::composer::composer_compact_action(&state).and_then(|action| action.disabled_reason),
        Some("Wait for Claude to finish before compacting."),
    );

    crate::state::apply_thread_detail(
        &mut state,
        &json!({
            "thread":{
                "id":"thread-fast",
                "messages":[],
                "activities":[],
                "latestTurn":{"state":"completed"},
                "session":{"status":"ready","providerName":"claudeAgent"},
                "hasPendingApprovals":false,
                "hasPendingUserInput":true,
                "claudeCacheReview":null
            }
        }),
    );
    assert_eq!(state.threads[0].turn_status, "completed");
    assert_eq!(state.threads[0].session_status, "ready");
    assert_eq!(
        crate::composer::composer_compact_action(&state).and_then(|action| action.disabled_reason),
        Some("Resolve the pending request before compacting."),
    );

    crate::state::apply_thread_detail(
        &mut state,
        &json!({
            "thread":{
                "id":"thread-fast",
                "messages":[],
                "activities":[],
                "latestTurn":{"state":"completed"},
                "session":{"status":"ready","providerName":"claudeAgent"},
                "hasPendingApprovals":false,
                "hasPendingUserInput":false,
                "claudeCacheReview":null
            }
        }),
    );
    assert_eq!(
        crate::composer::composer_compact_action(&state).and_then(|action| action.disabled_reason),
        None,
    );
}

#[test]
fn context_meter_compact_button_renders_and_starts_submission() {
    let mut state = composer_footer_test_state();
    state.context_meter_tooltip_open = true;
    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    assert!(rt.presented("context-meter-compact-section").is_some());
    assert!(rt.presented("context-meter-compact-button").is_some());
    rt.update(|_s, tx| tx.focus("context-meter-compact-button", true));
    rt.frame(0.016);
    assert_eq!(rt.presented_focus_key(), Some("context-meter-compact-button"));
    rt.key(rune::KeyEvent { key: rune::Key::Enter, mods: rune::Mods::default() });
    rt.frame(0.016);
    assert_eq!(rt.state.claude_compact_submitting_thread_id, "thread-fast");
}

#[test]
fn context_meter_tooltip_includes_cache_rows_when_observed() {
    let mut state = composer_footer_test_state();
    let cache = crate::context_window::ClaudeCacheObservation {
        model: Some("claude-opus-5".into()),
        observed_at: "2026-09-17T00:00:00.000Z".into(),
        state: "likely-warm".into(),
        source: "request-usage".into(),
        context_tokens: Some(120_000.0),
        ttl_seconds: Some(3_600.0),
        partial_ttl_seconds: Some(600.0),
        last_response_at: Some("2026-09-17T00:00:00.000Z".into()),
        cache_reference_at: Some("2026-09-17T00:00:00.000Z".into()),
        last_request: Some(crate::context_window::ClaudeCacheRequest {
            message_id: "message-1".into(),
            input_tokens: Some(1_000.0),
            cache_read_input_tokens: Some(80_000.0),
            cache_creation_input_tokens: Some(20_000.0),
        }),
        ..Default::default()
    };
    state
        .context_window_runtime
        .as_mut()
        .expect("fixture runtime")
        .claude_cache = Some(cache);
    state.context_meter_tooltip_open = true;
    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    assert!(rt.presented("context-meter-cache-divider").is_some());
    assert!(rt.presented("context-meter-cache-read").is_some());
    assert!(rt.presented("context-meter-cache-written").is_some());
    assert!(rt.presented("context-meter-cache-outside").is_some());
}

#[test]
fn context_meter_cache_details_follow_any_valid_cache_observation() {
    let mut state = composer_footer_test_state();
    state
        .context_window_runtime
        .as_mut()
        .expect("fixture runtime")
        .claude_cache = Some(crate::context_window::ClaudeCacheObservation {
            model: Some("claude-opus-5".into()),
            observed_at: "2026-09-17T00:00:00.000Z".into(),
            state: "likely-warm".into(),
            source: "request-usage".into(),
            ..Default::default()
        });
    state.context_meter_tooltip_open = true;
    if let Some(thread) = state.threads.iter_mut().find(|thread| thread.id == "thread-fast") {
        thread.provider = "codex".into();
    }
    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    assert!(rt.presented("context-meter-tooltip").is_some());
    assert!(rt.presented("context-meter-cache-divider").is_some());
}

#[test]
fn context_meter_requires_an_actual_usage_snapshot() {
    let mut state = composer_footer_test_state();
    assert!(crate::composer::composer_has_context_meter(&state));
    state
        .context_window_runtime
        .as_mut()
        .expect("fixture runtime")
        .usage = None;
    assert!(!crate::composer::composer_has_context_meter(&state));
}

#[test]
fn context_meter_tooltip_renders_above_usage_ring() {
    let mut state = composer_footer_test_state();
    state.context_meter_tooltip_open = true;
    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    assert!(rt.presented("context-meter").is_some());
    assert!(rt.presented("context-meter-tooltip").is_some());
}

#[test]
fn context_meter_keyboard_press_toggles_tooltip() {
    let state = composer_footer_test_state();
    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);

    rt.update(|_s, tx| tx.focus("context-meter", true));
    rt.frame(0.016);
    assert_eq!(rt.presented_focus_key(), Some("context-meter"));
    assert!(!rt.state.context_meter_tooltip_open);

    rt.key(rune::KeyEvent { key: rune::Key::Enter, mods: rune::Mods::default() });
    rt.frame(0.016);
    assert!(rt.state.context_meter_tooltip_open, "Enter opens the meter popover");
    assert!(rt.presented("context-meter-tooltip").is_some());

    rt.key(rune::KeyEvent { key: rune::Key::Enter, mods: rune::Mods::default() });
    rt.frame(0.016);
    assert!(!rt.state.context_meter_tooltip_open, "pressing Enter again closes it");
}

fn a11y_item_by_key<'a>(items: &'a [serde_json::Value], key: &str) -> Option<&'a serde_json::Value> {
    items.iter().find(|item| {
        item.get("p")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|path| path == key || path.ends_with(&format!("/{key}")))
    })
}

#[test]
fn composer_popover_escape_dismisses_and_exposes_expanded_state() {
    let state = composer_footer_test_state();
    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);

    let items: Vec<serde_json::Value> =
        serde_json::from_str(&rt.a11y_json()).expect("a11y item list");
    let chip = a11y_item_by_key(&items, "model-chip").expect("model chip a11y node");
    assert_eq!(chip.get("x"), Some(&json!(false)), "closed model menu is not expanded");
    assert_eq!(chip.get("hp"), Some(&json!("menu")), "model trigger declares a menu popup");
    let bars = a11y_item_by_key(&items, "composer-effort-bars").expect("effort slider a11y node");
    assert_eq!(bars.get("or"), Some(&json!("horizontal")), "effort slider is horizontal");
    let meter = a11y_item_by_key(&items, "context-meter").expect("context meter a11y node");
    assert_eq!(meter.get("x"), Some(&json!(false)));
    assert_eq!(meter.get("hp"), Some(&json!("dialog")), "meter trigger declares a dialog popup");

    rt.update(|_s, tx| tx.focus("context-meter", true));
    rt.frame(0.016);
    rt.key(rune::KeyEvent { key: rune::Key::Enter, mods: rune::Mods::default() });
    rt.frame(0.016);
    assert!(rt.state.context_meter_tooltip_open);
    assert!(rt.presented("context-meter-tooltip").is_some());
    let items: Vec<serde_json::Value> =
        serde_json::from_str(&rt.a11y_json()).expect("a11y item list");
    let meter = a11y_item_by_key(&items, "context-meter").expect("context meter a11y node");
    assert_eq!(meter.get("x"), Some(&json!(true)), "open meter reports expanded");

    rt.key(rune::KeyEvent { key: rune::Key::Escape, mods: rune::Mods::default() });
    for _ in 0..30 {
        rt.frame(0.016);
    }
    assert!(!rt.state.context_meter_tooltip_open, "Escape light-dismisses the meter popover");
    assert!(rt.presented("context-meter-tooltip").is_none());
    assert_eq!(rt.presented_focus_key(), Some("context-meter"), "focus stays on the trigger");
}

#[test]
fn thread_detail_context_activities_drive_composer_chip_label() {
    let mut s = crate::state::ShellState::default();
    s.models = vec![crate::state::ModelOption {
        provider: "claudeAgent".into(),
        slug: "claude-opus-5".into(),
        name: "Claude Opus 5".into(),
    }];
    s.model_runtime_descriptors.insert(
        ("claudeAgent".into(), "claudeAgent".into(), "claude-opus-5".into()),
        json!({
            "optionDescriptors":[{
                "id":"autoCompactWindow",
                "type":"select",
                "options":[
                    {"id":"auto","label":"Auto","isDefault":true},
                    {"id":"200k","label":"200k"},
                    {"id":"1m","label":"1M"}
                ]
            }]
        }),
    );
    crate::commit_model_selection_for_instance(
        &mut s,
        "claudeAgent",
        "claudeAgent",
        "claude-opus-5",
        "Claude Opus 5",
    );
    s.selected_thread = Some("thread-1".into());
    s.thread_model_options
        .entry("thread-1".into())
        .or_default()
        .insert("claudeAgent".into(), json!({"autoCompactWindow":"1m"}));

    crate::state::apply_thread_detail(
        &mut s,
        &json!({
            "thread":{
                "id":"thread-1",
                "messages":[],
                "activities":[
                    {"kind":"context-window.configured","payload":{"maxTokens":1_000_000}},
                    {"kind":"context-window.updated","payload":{
                        "usedTokens":20_000,
                        "maxTokens":1_000_000,
                        "claudeCache":{
                            "model":"claude-opus-5",
                            "observedAt":"2026-09-17T00:00:00.000Z",
                            "state":"unknown",
                            "source":"request-usage"
                        }
                    }}
                ]
            }
        }),
    );

    let summary = crate::composer::composer_model_chip_summary(&s);
    assert_eq!(summary.context_window_label.as_deref(), Some("(1M)"));

    s.thread_model_options
        .entry("thread-2".into())
        .or_default()
        .insert("claudeAgent".into(), json!({"autoCompactWindow":"1m"}));
    s.selected_thread = Some("thread-2".into());
    let summary = crate::composer::composer_model_chip_summary(&s);
    assert_eq!(summary.context_window_label.as_deref(), Some("(1M next)"));
}

#[test]
fn context_window_compaction_invalidates_latest_usage_but_not_observed_budget() {
    let model = "claude-fable-5-1";
    let activities = vec![
        context_activity("context-window.configured", json!({"cleared":true})),
        context_activity("context-window.updated", json!({
            "usedTokens":2000,
            "maxTokens":1_000_000,
            "claudeCache":context_cache(model)
        })),
        context_activity("context-compaction", json!({"state":"compacted"})),
    ];
    let runtime = crate::context_window::runtime_from_activities(&activities);
    assert_eq!(runtime.latest_max_tokens, None);
    assert_eq!(runtime.observed_model.as_deref(), Some(model));
    assert_eq!(runtime.observed_max_tokens, Some(1_000_000.0));

    let mut invalid_cache = activities.clone();
    invalid_cache[1] = context_activity("context-window.updated", json!({
        "usedTokens":2000,
        "maxTokens":1_000_000,
        "claudeCache":{
            "model":model,
            "observedAt":"not-a-date",
            "state":"unknown",
            "source":"request-usage"
        }
    }));
    let invalid_runtime = crate::context_window::runtime_from_activities(&invalid_cache);
    assert_eq!(invalid_runtime.observed_model.as_deref(), Some(model));
    let invalid_cache_runtime = crate::context_window::runtime_from_activities(&[invalid_cache[1].clone()]);
    let invalid_cache = invalid_cache_runtime.claude_cache.as_ref().expect("opaque upstream timestamp");
    assert_eq!(
        crate::context_window::assess_claude_cache(Some(invalid_cache), crate::context_window::now_ms()).state,
        "unknown",
    );
}

#[test]
fn context_window_observed_budget_follows_new_epoch_and_newest_model() {
    let model = "claude-fable-5-1";
    let base = vec![
        context_activity("context-window.configured", json!({"cleared":true})),
        context_activity("context-window.updated", json!({
            "usedTokens":2000,
            "maxTokens":1_000_000,
            "claudeCache":context_cache(model)
        })),
    ];

    let mut reconfigured = base.clone();
    reconfigured.push(context_activity(
        "context-window.configured",
        json!({"maxTokens":200_000}),
    ));
    reconfigured.push(context_activity("context-window.updated", json!({
        "usedTokens":1000,
        "maxTokens":167_000,
        "claudeCache":context_cache(model)
    })));
    let runtime = crate::context_window::runtime_from_activities(&reconfigured);
    assert_eq!(runtime.observed_max_tokens, Some(167_000.0));

    let mut newest_model = base.clone();
    newest_model.push(context_activity("context-window.updated", json!({
        "usedTokens":1000,
        "maxTokens":200_000,
        "claudeCache":context_cache("claude-sonnet-5")
    })));
    let runtime = crate::context_window::runtime_from_activities(&newest_model);
    assert_eq!(runtime.observed_model.as_deref(), Some("claude-sonnet-5"));
    assert_eq!(runtime.observed_max_tokens, Some(200_000.0));
}

fn effort_bars_test_state() -> crate::state::ShellState {
    let mut s = crate::state::ShellState::default();
    s.models = vec![crate::state::ModelOption {
        provider: "codex".into(),
        slug: "gpt-5.3-codex".into(),
        name: "GPT-5.3 Codex".into(),
    }];
    s.model_runtime_descriptors.insert(
        ("codex".into(), "codex".into(), "gpt-5.3-codex".into()),
        json!({
            "optionDescriptors":[{
                "id":"reasoningEffort",
                "type":"select",
                "currentValue":"low",
                "options":[
                    {"id":"low","label":"Low"},
                    {"id":"medium","label":"Medium","isDefault":true},
                    {"id":"high","label":"High"}
                ]
            }]
        }),
    );
    crate::commit_model_selection_for_instance(
        &mut s,
        "codex",
        "codex",
        "gpt-5.3-codex",
        "GPT-5.3 Codex",
    );
    s
}

#[test]
fn effort_display_modes_control_bars_and_chip_label() {
    let mut s = effort_bars_test_state();
    let bars = crate::composer::composer_effort_bars_summary(&s).expect("default bars");
    assert_eq!(bars.values, vec!["low", "medium", "high"]);
    assert_eq!(bars.active_index, 0);
    assert_eq!(
        crate::composer::composer_model_chip_summary(&s).status_label.as_deref(),
        Some("Low"),
    );

    s.settings_toggles.insert("chats-effort-label".into(), false);
    assert!(crate::composer::composer_effort_bars_summary(&s).is_some());
    assert_eq!(crate::composer::composer_model_chip_summary(&s).status_label, None);

    s.settings_toggles.insert("chats-effort-bars".into(), false);
    assert!(crate::composer::composer_effort_bars_summary(&s).is_none());
    assert_eq!(
        crate::composer::composer_model_chip_summary(&s).status_label.as_deref(),
        Some("Low"),
    );
}

#[test]
fn ordered_effort_ladder_rejects_unordered_and_nonreasoning_selects() {
    let mut s = effort_bars_test_state();
    assert!(crate::picker::ordered_effort_ladder(&s).is_some());

    s.model_runtime_descriptors.insert(
        ("codex".into(), "codex".into(), "gpt-5.3-codex".into()),
        json!({
            "optionDescriptors":[{
                "id":"variant",
                "type":"select",
                "currentValue":"low",
                "options":[
                    {"id":"low","label":"Low"},
                    {"id":"medium","label":"Medium"}
                ]
            }]
        }),
    );
    assert!(crate::picker::ordered_effort_ladder(&s).is_none());

    s.model_runtime_descriptors.insert(
        ("codex".into(), "codex".into(), "gpt-5.3-codex".into()),
        json!({
            "optionDescriptors":[{
                "id":"reasoningEffort",
                "type":"select",
                "currentValue":"low",
                "options":[
                    {"id":"low","label":"Low"},
                    {"id":"custom","label":"Custom"}
                ]
            }]
        }),
    );
    assert!(crate::picker::ordered_effort_ladder(&s).is_none());
}

#[test]
fn effort_shortcut_wraps_and_traits_shortcut_hides_the_model_list() {
    let mut s = effort_bars_test_state();
    s.tour_step = -1;
    s.onboarding_step = -1;
    s.surface = "chat".into();
    for expected in ["medium", "high", "low"] {
        assert!(crate::picker::cycle_effort(&mut s));
        assert_eq!(crate::model_options::current_effort(&s).as_deref(), Some(expected));
    }
    let mut rt = rune::Runtime::new(s, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.);
    rt.update(|s, tx| {
        tx.instant();
        assert!(crate::dispatch_keybinding_command(s, "traitsPicker.toggle", tx));
    });
    rt.frame(0.016);
    assert!(rt.state.picker_open && rt.state.picker_traits_only);
    assert!(rt.presented("model-chip").is_some());
    assert!(rt.presented("picker-panel").is_some());
    assert!(rt.presented("picker-trait-footer").is_some());
    assert!(rt.presented("picker-search-input").is_none());
    rt.update(|s, tx| {
        assert!(crate::dispatch_keybinding_command(s, "traitsPicker.toggle", tx));
    });
    assert!(!rt.state.picker_open);
}

#[test]
fn ordered_effort_ladder_commits_only_ordered_values() {
    let mut s = effort_bars_test_state();
    assert!(crate::picker::commit_ordered_effort_ladder_index(&mut s, 2));
    assert_eq!(
        crate::model_options::current_effort(&s).as_deref(),
        Some("high"),
    );
    assert!(!crate::picker::commit_ordered_effort_ladder_index(&mut s, 2));
    assert!(!crate::picker::commit_ordered_effort_ladder_index(&mut s, 99));
}

#[test]
fn effort_ladder_rows_are_reversed_with_active_and_preview_state() {
    let mut s = effort_bars_test_state();
    s.effort_bars_preview_index = Some(2);
    let rows = crate::composer::composer_effort_ladder_rows(&s).expect("ladder rows");
    assert_eq!(
        rows.iter().map(|row| row.value.as_str()).collect::<Vec<_>>(),
        vec!["high", "medium", "low"],
    );
    assert!(rows[0].highlighted, "hovered highest bar lights the top row");
    assert!(!rows[0].active);
    assert!(rows[2].active, "committed lowest effort keeps the check row");
    assert!(!rows[2].highlighted);
}

#[test]
fn effort_ladder_tooltip_opens_after_hover_delay_and_closes_on_leave() {
    let mut state = effort_bars_test_state();
    state.dark_theme = true;
    state.tour_step = -1;
    state.onboarding_step = -1;
    state.surface = "chat".into();
    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    let bars = rt.presented("composer-effort-bars").expect("compact bars").0;
    assert!(rt.presented("composer-effort-ladder").is_none());

    let x = bars[0] + 5.0;
    let y = bars[1] + bars[3] * 0.5;
    rt.pointer_move(x, y);
    rt.frame(0.01);
    assert!(rt.state.effort_bars_hover_due_clock > 0.0, "hover arms the upstream 150ms delay");
    assert!(!rt.state.effort_bars_ladder_open);
    rt.update(|s, tx| {
        crate::effort_bars_ladder_poll(s, 0.10, tx);
    });
    assert!(!rt.state.effort_bars_ladder_open, "tooltip stays closed before 150ms");
    rt.update(|s, tx| {
        crate::effort_bars_ladder_poll(s, 0.16, tx);
    });
    assert!(rt.state.effort_bars_ladder_open, "tooltip opens after 150ms");
    rt.pointer_move(bars[0] + 17.0, y);
    rt.frame(0.016);
    assert_eq!(rt.state.effort_bars_preview_index, Some(2), "hovering the highest bar previews it");
    let high = rt.presented("composer-effort-ladder-row-2").expect("high row").0;
    let low = rt.presented("composer-effort-ladder-row-0").expect("low row").0;
    assert!(high[1] < low[1], "highest effort must be visually on top");

    rt.pointer_move(8.0, 8.0);
    rt.frame(0.016);
    assert!(!rt.state.effort_bars_ladder_open, "pointer leave closes the tooltip");
    assert_eq!(rt.state.effort_bars_preview_index, None);
}

#[test]
fn effort_ladder_wheel_opens_immediately_and_clears_preview() {
    let mut state = effort_bars_test_state();
    state.dark_theme = true;
    state.tour_step = -1;
    state.onboarding_step = -1;
    state.surface = "chat".into();
    state.effort_bars_preview_index = Some(0);
    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    let bars = rt.presented("composer-effort-bars").expect("compact bars").0;
    rt.wheel_xy(bars[0] + bars[2] * 0.5, bars[1] + bars[3] * 0.5, 0.0, 120.0);
    rt.frame(0.016);
    assert!(rt.state.effort_bars_ladder_open, "wheel stepping opens the ladder without the hover delay");
    assert_eq!(rt.state.effort_bars_preview_index, None);
}

#[test]
fn effort_bars_keyboard_focus_opens_and_blur_closes_ladder() {
    let mut state = effort_bars_test_state();
    state.dark_theme = true;
    state.tour_step = -1;
    state.onboarding_step = -1;
    state.surface = "chat".into();
    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    assert!(rt.presented("composer-effort-bars").is_some());
    assert!(!rt.state.effort_bars_ladder_open);
    assert!(rt.presented("composer-effort-ladder").is_none());

    rt.update(|_s, tx| tx.focus("composer-effort-bars", true));
    rt.frame(0.016);
    assert_eq!(rt.presented_focus_key(), Some("composer-effort-bars"));
    assert!(rt.state.effort_bars_ladder_open, "keyboard focus opens the ladder");
    assert!(rt.presented("composer-effort-ladder").is_some());

    rt.update(|_s, tx| tx.focus("prompt", true));
    for _ in 0..30 {
        rt.frame(0.016);
    }
    assert!(!rt.state.effort_bars_ladder_open, "focus leaving the bars closes the ladder");
    assert!(rt.presented("composer-effort-ladder").is_none());
}

#[test]
fn composer_effort_ladder_escape_dismisses_and_clears_preview() {
    let mut state = effort_bars_test_state();
    state.dark_theme = true;
    state.tour_step = -1;
    state.onboarding_step = -1;
    state.surface = "chat".into();
    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    rt.update(|_s, tx| tx.focus("composer-effort-bars", true));
    rt.frame(0.016);
    assert!(rt.state.effort_bars_ladder_open);
    rt.state.effort_bars_preview_index = Some(1);

    rt.key(rune::KeyEvent { key: rune::Key::Escape, mods: rune::Mods::default() });
    for _ in 0..30 {
        rt.frame(0.016);
    }
    assert!(!rt.state.effort_bars_ladder_open, "Escape closes the effort ladder");
    assert_eq!(rt.state.effort_bars_preview_index, None);
    assert_eq!(rt.state.effort_bars_hover_due_clock, 0.0);
    assert!(rt.presented("composer-effort-ladder").is_none());
}

#[test]
fn effort_display_radio_group_uses_roving_focus_and_wrapping_arrows() {
    let mut state = crate::state::ShellState::default();
    state.dark_theme = true;
    state.tour_step = -1;
    state.onboarding_step = -1;
    state.surface = "settings".into();
    state.settings_section = "chats".into();
    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 1200.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    assert!(rt.presented("effort-display-both").is_some());
    assert!(rt.presented("effort-display-bars").is_some());
    assert!(rt.presented("effort-display-name").is_some());

    rt.update(|_s, tx| tx.focus("effort-display-both", true));
    rt.frame(0.016);
    assert_eq!(rt.presented_focus_key(), Some("effort-display-both"));

    rt.key(rune::KeyEvent { key: rune::Key::Right, mods: rune::Mods::default() });
    rt.frame(0.016);
    assert_eq!(rt.state.settings_toggles.get("chats-effort-bars"), Some(&true));
    assert_eq!(rt.state.settings_toggles.get("chats-effort-label"), Some(&false));
    assert_eq!(rt.presented_focus_key(), Some("effort-display-bars"), "arrow selection moves focus");

    rt.key(rune::KeyEvent { key: rune::Key::Left, mods: rune::Mods::default() });
    rt.frame(0.016);
    assert_eq!(rt.state.settings_toggles.get("chats-effort-label"), Some(&true));
    assert_eq!(rt.presented_focus_key(), Some("effort-display-both"));

    rt.key(rune::KeyEvent { key: rune::Key::Left, mods: rune::Mods::default() });
    rt.frame(0.016);
    assert_eq!(rt.state.settings_toggles.get("chats-effort-bars"), Some(&false));
    assert_eq!(rt.state.settings_toggles.get("chats-effort-label"), Some(&true));
    assert_eq!(rt.presented_focus_key(), Some("effort-display-name"), "left from the first option wraps to the last");

    rt.key(rune::KeyEvent { key: rune::Key::Down, mods: rune::Mods::default() });
    rt.frame(0.016);
    assert_eq!(rt.state.settings_toggles.get("chats-effort-bars"), Some(&true));
    assert_eq!(rt.state.settings_toggles.get("chats-effort-label"), Some(&true));
    assert_eq!(rt.presented_focus_key(), Some("effort-display-both"), "down from the last option wraps to the first");

    rt.update(|_s, tx| tx.focus("effort-display-bars", false));
    rt.frame(0.016);
    assert_eq!(rt.presented_focus_key(), Some("effort-display-bars"), "inactive radios remain programmatically focusable");
    rt.key(rune::KeyEvent { key: rune::Key::Enter, mods: rune::Mods::default() });
    rt.frame(0.016);
    assert_eq!(rt.state.settings_toggles.get("chats-effort-label"), Some(&false), "Enter activates the focused radio");
    assert_eq!(rt.presented_focus_key(), Some("effort-display-bars"), "button activation keeps focus in place");

    rt.key(rune::KeyEvent { key: rune::Key::Left, mods: rune::Mods::default() });
    rt.frame(0.016);
    rt.update(|_s, tx| tx.focus("effort-display-name", false));
    rt.frame(0.016);
    rt.key(rune::KeyEvent { key: rune::Key::Text(" ".into()), mods: rune::Mods::default() });
    rt.frame(0.016);
    assert_eq!(rt.state.settings_toggles.get("chats-effort-bars"), Some(&false), "Space activates the focused radio");
    assert_eq!(rt.state.settings_toggles.get("chats-effort-label"), Some(&true));

    rt.key(rune::KeyEvent { key: rune::Key::Down, mods: rune::Mods::default() });
    rt.frame(0.016);
    assert_eq!(rt.state.settings_toggles.get("chats-effort-bars"), Some(&true));
    assert_eq!(rt.state.settings_toggles.get("chats-effort-label"), Some(&true));
}

fn fast_badge_tooltip_test_state() -> crate::state::ShellState {
    let mut s = crate::state::ShellState::default();
    s.dark_theme = true;
    s.tour_step = -1;
    s.onboarding_step = -1;
    s.surface = "chat".into();
    s.models = vec![crate::state::ModelOption {
        provider: "claudeAgent".into(),
        slug: "claude-opus-5".into(),
        name: "Claude Opus 5".into(),
    }];
    crate::commit_model_selection_for_instance(
        &mut s,
        "claudeAgent",
        "claudeAgent",
        "claude-opus-5",
        "Claude Opus 5",
    );
    assert!(crate::commit_model_options_patch(
        &mut s,
        vec![("fastMode".into(), Some(json!(true)))],
    ));
    s.selected_thread = Some("thread-fast".into());
    s.fast_mode_notice_thread_id = "thread-fast".into();
    s.fast_mode_notice = Some(crate::state::FastModeNotice {
        kind: "blocked".into(),
        label: "Fast unavailable".into(),
        detail: "Fast mode is not active: this Claude plan does not include it. Requests run at standard speed.".into(),
    });
    s
}

#[test]
fn fast_badge_detail_tooltip_follows_hover_delay_and_leave() {
    let state = fast_badge_tooltip_test_state();
    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    let icon = rt.presented("model-chip-fast-icon").expect("fast badge").0;
    let x = icon[0] + icon[2] * 0.5;
    let y = icon[1] + icon[3] * 0.5;
    rt.pointer_move(x, y);
    rt.frame(0.016);
    assert!(rt.state.fast_badge_hover_due_clock > 0.0);
    assert!(!rt.state.fast_badge_tooltip_open);

    let due = rt.state.fast_badge_hover_due_clock;
    rt.update(|s, tx| {
        crate::fast_badge_tooltip_poll(s, due - 0.01, tx);
    });
    assert!(!rt.state.fast_badge_tooltip_open, "detail stays closed before 600ms");
    rt.update(|s, tx| {
        crate::fast_badge_tooltip_poll(s, due + 0.01, tx);
    });
    assert!(rt.state.fast_badge_tooltip_open, "detail opens after 600ms");
    rt.frame(0.016);
    let tooltip = rt.presented("model-chip-fast-tooltip").expect("fast detail tooltip").0;
    assert_eq!(tooltip[2], 320.0, "detail uses a fixed readable tooltip width");
    assert!(tooltip[3] > 30.0, "detail wraps instead of overflowing its surface");

    rt.pointer_move(8.0, 8.0);
    rt.frame(0.016);
    assert!(!rt.state.fast_badge_tooltip_open, "pointer leave closes the detail");
    assert_eq!(rt.state.fast_badge_hover_due_clock, 0.0);
}

#[test]
fn fast_badge_without_notice_still_has_accessible_name_but_no_detail_tooltip() {
    let mut state = fast_badge_tooltip_test_state();
    state.fast_mode_notice = None;
    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    let icon = rt.presented("model-chip-fast-icon").expect("fast badge").0;
    rt.pointer_move(icon[0] + icon[2] * 0.5, icon[1] + icon[3] * 0.5);
    rt.frame(0.016);
    assert_eq!(rt.state.fast_badge_hover_due_clock, 0.0);
    rt.update(|s, tx| {
        crate::fast_badge_tooltip_poll(s, 1.0, tx);
    });
    assert!(!rt.state.fast_badge_tooltip_open);
}

fn model_chip_tooltip_test_state() -> crate::state::ShellState {
    let mut s = fast_badge_tooltip_test_state();
    s.fast_mode_notice = None;
    s.keybindings = vec![json!({
        "command": "modelPicker.toggle",
        "shortcut": {
            "key": "p",
            "ctrlKey": true,
            "altKey": true,
            "shiftKey": false,
            "metaKey": false,
            "modKey": false,
        }
    })];
    s
}

#[test]
fn model_chip_shortcut_label_uses_custom_binding_and_upstream_fallback() {
    let state = model_chip_tooltip_test_state();
    let custom = if cfg!(target_os = "macos") { "⌃⌥P" } else { "Ctrl+Alt+P" };
    assert_eq!(crate::composer::model_picker_shortcut_label(&state), custom);

    let empty = crate::state::ShellState::default();
    let expected = if cfg!(target_os = "macos") { "⇧⌘M" } else { "Ctrl+Shift+M" };
    assert_eq!(crate::composer::model_picker_shortcut_label(&empty), expected);
}

#[test]
fn model_chip_shortcut_tooltip_follows_hover_delay_and_leave() {
    let state = model_chip_tooltip_test_state();
    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    let chip = rt.presented("model-chip").expect("model chip").0;
    let x = chip[0] + chip[2] * 0.5;
    let y = chip[1] + chip[3] * 0.5;
    rt.pointer_move(x, y);
    rt.frame(0.016);
    assert!(rt.state.model_chip_tooltip_due_clock > 0.0);
    assert!(!rt.state.model_chip_tooltip_open);
    let first_due = rt.state.model_chip_tooltip_due_clock;

    rt.pointer_move(x + 12.0, y);
    rt.frame(0.016);
    let rearmed_due = rt.state.model_chip_tooltip_due_clock;
    assert!(rearmed_due > first_due, "significant movement re-arms the rest timer");
    rt.pointer_move(x + 12.5, y);
    rt.frame(0.016);
    assert_eq!(rt.state.model_chip_tooltip_due_clock, rearmed_due, "sub-pixel jitter does not re-arm the rest timer");

    let due = rt.state.model_chip_tooltip_due_clock;
    rt.update(|s, tx| {
        crate::model_chip_tooltip_poll(s, due - 0.01, tx);
    });
    assert!(!rt.state.model_chip_tooltip_open, "shortcut tooltip stays closed before 600ms");
    rt.update(|s, tx| {
        crate::model_chip_tooltip_poll(s, due + 0.01, tx);
    });
    assert!(rt.state.model_chip_tooltip_open, "shortcut tooltip opens after 600ms");
    rt.frame(0.016);

    let tooltip = rt.presented("model-chip-shortcut-tooltip").expect("shortcut tooltip").0;
    assert!(tooltip[3] >= 28.0 && tooltip[3] <= 32.0, "tooltip uses upstream compact single-line height");
    assert!(tooltip[2] > 100.0, "tooltip fits Change model plus the shortcut capsule");
    let chip = rt.presented("model-chip").expect("model chip").0;
    assert!(tooltip[1] + tooltip[3] <= chip[1] - 4.0, "tooltip sits above the chip with upstream offset");
    let center_delta = (tooltip[0] + tooltip[2] * 0.5 - (chip[0] + chip[2] * 0.5)).abs();
    assert!(center_delta <= 2.0, "tooltip centers on the chip, delta {center_delta}");
    assert!(rt.presented("model-chip-shortcut-kbd").is_some());

    rt.pointer_move(8.0, 8.0);
    rt.frame(0.016);
    assert!(!rt.state.model_chip_tooltip_open, "pointer leave closes the shortcut tooltip");
    assert_eq!(rt.state.model_chip_tooltip_due_clock, 0.0);
}

#[test]
fn fast_badge_detail_tooltip_escape_dismisses() {
    let mut state = fast_badge_tooltip_test_state();
    state.fast_badge_tooltip_open = true;
    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    assert!(rt.presented("model-chip-fast-tooltip").is_some());
    rt.key(rune::KeyEvent { key: rune::Key::Escape, mods: rune::Mods::default() });
    for _ in 0..30 {
        rt.frame(0.016);
    }
    assert!(!rt.state.fast_badge_tooltip_open);
    assert!(rt.presented("model-chip-fast-tooltip").is_none());
}

#[test]
fn model_chip_keyboard_focus_opens_tooltip_and_enter_suppresses_it_while_picker_open() {
    let state = model_chip_tooltip_test_state();
    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);

    rt.update(|_s, tx| tx.focus("model-chip", true));
    rt.frame(0.016);
    assert_eq!(rt.presented_focus_key(), Some("model-chip"));
    assert!(rt.state.model_chip_tooltip_open, "keyboard focus opens immediately");
    assert!(rt.presented("model-chip-shortcut-tooltip").is_some());

    rt.key(rune::KeyEvent { key: rune::Key::Enter, mods: rune::Mods::default() });
    rt.frame(0.016);
    assert!(rt.state.picker_open, "Enter activates the model chip");
    assert!(!rt.state.model_chip_tooltip_open, "opening the picker suppresses the shortcut tooltip");
    assert_eq!(rt.presented_focus_key(), Some("model-chip"), "button activation keeps focus in place");

    rt.update(|s, tx| {
        crate::picker::close_picker(s);
        tx.focus("prompt", true);
    });
    rt.frame(0.016);
    assert!(!rt.state.model_chip_tooltip_open, "focus leaving the chip keeps the tooltip closed");
}

#[test]
fn model_chip_shortcut_tooltip_escape_dismisses_and_reports_menu_state() {
    let state = model_chip_tooltip_test_state();
    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    rt.update(|_s, tx| tx.focus("model-chip", true));
    rt.frame(0.016);
    assert!(rt.state.model_chip_tooltip_open);
    assert!(rt.presented("model-chip-shortcut-tooltip").is_some());

    rt.key(rune::KeyEvent { key: rune::Key::Escape, mods: rune::Mods::default() });
    for _ in 0..30 {
        rt.frame(0.016);
    }
    assert!(!rt.state.model_chip_tooltip_open, "Escape closes the shortcut tooltip");
    assert_eq!(rt.state.model_chip_tooltip_due_clock, 0.0);
    assert!(rt.presented("model-chip-shortcut-tooltip").is_none());

    rt.key(rune::KeyEvent { key: rune::Key::Enter, mods: rune::Mods::default() });
    rt.frame(0.016);
    assert!(rt.state.picker_open);
    let items: Vec<serde_json::Value> =
        serde_json::from_str(&rt.a11y_json()).expect("a11y item list");
    let chip = a11y_item_by_key(&items, "model-chip").expect("model chip a11y node");
    assert_eq!(chip.get("x"), Some(&json!(true)), "open model picker expands the trigger");
}

#[test]
fn model_chip_hover_does_not_schedule_tooltip_while_picker_is_open() {
    let mut state = model_chip_tooltip_test_state();
    state.picker_open = true;
    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    let chip = rt.presented("model-chip").expect("model chip").0;
    rt.pointer_move(chip[0] + chip[2] * 0.5, chip[1] + chip[3] * 0.5);
    rt.frame(0.016);
    assert_eq!(rt.state.model_chip_tooltip_due_clock, 0.0);
    assert!(!rt.state.model_chip_tooltip_open);
}

fn composer_footer_test_state() -> crate::state::ShellState {
    let mut s = fast_badge_tooltip_test_state();
    s.fast_mode_notice = None;
    s.provider_account_options = vec![
        crate::state::ProviderAccountOption {
            instance_id: "claudeAgent".into(),
            provider: "claudeAgent".into(),
            label: "Personal".into(),
            enabled: true,
            is_default: true,
            accent_color: String::new(),
        },
        crate::state::ProviderAccountOption {
            instance_id: "claude_work".into(),
            provider: "claudeAgent".into(),
            label: "Work".into(),
            enabled: true,
            is_default: false,
            accent_color: "#e07b42".into(),
        },
    ];
    s.model_runtime_descriptors.insert(
        ("claude_work".into(), "claudeAgent".into(), "claude-opus-5".into()),
        json!({}),
    );
    s.model_native_commands.insert(
        ("claude_work".into(), "claudeAgent".into()),
        vec!["compact".into()],
    );
    crate::commit_model_selection_for_instance(
        &mut s,
        "claudeAgent",
        "claude_work",
        "claude-opus-5",
        "Claude Opus 5",
    );
    s.threads = vec![crate::state::ThreadRow {
        id: "thread-fast".into(),
        provider: "claudeAgent".into(),
        model_selection: json!({
            "provider": "claudeAgent",
            "instanceId": "claude_work",
            "model": "claude-opus-5"
        }),
        ..Default::default()
    }];
    s.context_window_runtime_thread_id = "thread-fast".into();
    s.context_window_runtime = Some(crate::context_window::ContextWindowRuntime {
        usage: Some(crate::context_window::ContextWindowUsage {
            used_tokens: 4_000.0,
            used_percent: None,
            max_tokens: Some(200_000.0),
            remaining_tokens: Some(196_000.0),
            used_percentage: Some(2.0),
            total_processed_tokens: None,
            token_accounting_version: None,
            compacts_automatically: false,
        }),
        observed_model: Some("claude-opus-5".into()),
        observed_max_tokens: Some(200_000.0),
        ..Default::default()
    });
    s
}

fn pin_composer_footer_tier(s: &mut crate::state::ShellState, tier: usize) {
    s.composer_footer_inputs_key = crate::composer::composer_footer_inputs_key(s);
    s.composer_footer_tier = tier;
    s.composer_footer_demotion_widths = [Some(2_000.0); crate::composer::COMPOSER_FOOTER_MAX_TIER];
}

#[test]
fn composer_footer_plan_matches_upstream_tier_order() {
    for (tier, meter, account, context, bars, relocate) in [
        (0, true, true, true, true, false),
        (1, false, true, true, true, false),
        (2, false, false, true, true, false),
        (3, false, false, false, false, false),
        (4, false, false, false, false, true),
    ] {
        let plan = crate::composer::composer_footer_plan_for_tier(tier, true);
        assert_eq!(plan.show_context_meter, meter, "tier {tier} meter");
        assert_eq!(plan.show_account_name, account, "tier {tier} account");
        assert_eq!(plan.show_context_window_label, context, "tier {tier} context");
        assert_eq!(plan.show_effort_bars, bars, "tier {tier} bars");
        assert_eq!(plan.relocate_leading_controls, relocate, "tier {tier} relocate");
    }
    assert!(!crate::composer::composer_footer_plan_for_tier(0, false).show_context_meter);
}

#[test]
fn composer_footer_tier_resolver_demotes_and_promotes_with_hysteresis() {
    let (tier, widths) = crate::composer::resolve_next_composer_footer_tier(0, 400.0, true, [None; 4]);
    assert_eq!(tier, 1);
    assert_eq!(widths[0], Some(400.0));

    let narrow = crate::composer::resolve_next_composer_footer_tier(1, 431.0, false, widths);
    assert_eq!(narrow.0, 1, "one point below width+32 does not promote");
    let wide = crate::composer::resolve_next_composer_footer_tier(1, 432.0, false, widths);
    assert_eq!(wide.0, 0, "width+32 promotes");

    let multi = crate::composer::resolve_next_composer_footer_tier(
        4,
        900.0,
        false,
        [Some(400.0), Some(360.0), Some(320.0), Some(300.0)],
    );
    assert_eq!(multi.0, 0, "sufficient width can promote multiple tiers in one pass");

    assert!(crate::composer::composer_footer_model_label_needs_space(2, Some(10.0), true));
    assert!(crate::composer::composer_footer_model_label_needs_space(3, Some(51.9), true));
    assert!(!crate::composer::composer_footer_model_label_needs_space(3, Some(52.0), true));
    assert!(!crate::composer::composer_footer_model_label_needs_space(3, Some(40.0), false));
    assert!(!crate::composer::composer_footer_model_label_needs_space(3, None, true));
}

#[test]
fn composer_footer_compact_breakpoints_match_upstream() {
    use crate::composer::should_use_compact_composer_footer;
    assert!(!should_use_compact_composer_footer(None, false));
    assert!(should_use_compact_composer_footer(Some(619.9), false));
    assert!(!should_use_compact_composer_footer(Some(620.0), false));
    assert!(should_use_compact_composer_footer(Some(719.9), true));
    assert!(!should_use_compact_composer_footer(Some(720.0), true));
    assert!(!should_use_compact_composer_footer(Some(700.0), false));
}

#[test]
fn composer_footer_compact_leading_clip_demotes_without_content_overflow() {
    let mut state = composer_footer_test_state();
    state.selected_thread = None;
    state.composer_footer_inputs_key = crate::composer::composer_footer_inputs_key(&state);
    state.composer_footer_form_width = Some(619.0);
    state.composer_footer_row_client_width = Some(500.0);
    state.composer_footer_row_right = Some(500.0);
    state.composer_footer_content_right = Some(100.0);
    state.composer_footer_leading_width = Some(100.0);
    state.composer_footer_model_label_width = Some(120.0);
    state.composer_footer_model_label_truncated = false;

    assert!(crate::composer::composer_footer_compact(&state));
    assert!(
        crate::composer::composer_home_leading_intrinsic_width(&state) > 101.0,
        "fixture must model a clipped leading cluster"
    );
    assert!(crate::composer::composer_footer_sync(&mut state));
    // Home has no context meter, so tier 1 is visually inert and is skipped
    // immediately, matching upstream's re-render measurement loop.
    assert_eq!(state.composer_footer_tier, 2);
    assert_eq!(state.composer_footer_demotion_widths[0], Some(500.0));
    assert_eq!(state.composer_footer_demotion_widths[1], Some(500.0));
}

#[test]
fn composer_footer_status_row_wraps_right_cluster_like_upstream_flex_wrap() {
    let mut narrow_state = composer_footer_test_state();
    pin_composer_footer_tier(&mut narrow_state, 3);
    assert!(crate::composer::composer_status_row_needs_wrap(&narrow_state, 122.0));
    assert!(!crate::composer::composer_status_row_needs_wrap(&narrow_state, 260.0));

    let state = composer_footer_test_state();
    let mut rt = rune::Runtime::new(state, crate::view, (500.0, 800.0), rune::Env::new(true, 1.0));
    rt.poll = Some(crate::shell_poll);
    for index in 0..10 {
        rt.frame(index as f64 * 0.016);
    }
    assert!(rt.state.composer_footer_status_wrap);
    let strip = rt.presented("composer-strip").expect("started status strip");
    let right_line = rt.presented("composer-strip-right-line").expect("wrapped right cluster line");
    let model_chip = rt.presented("model-chip").expect("wrapped model chip");
    assert!(right_line.0[1] > strip.0[1] + 20.0, "right cluster is on the second flex line");
    assert!(model_chip.0[2] >= 100.0, "wrapping keeps the model chip legible: {:?}", model_chip);
}

#[test]
fn composer_footer_measured_overflow_demotes_and_hides_controls() {
    let state = composer_footer_test_state();
    let mut rt = rune::Runtime::new(state, crate::view, (300.0, 800.0), rune::Env::new(true, 1.0));
    rt.poll = Some(crate::shell_poll);
    for index in 0..10 {
        rt.frame(index as f64 * 0.016);
    }
    assert_eq!(rt.state.composer_footer_tier, crate::composer::COMPOSER_FOOTER_MAX_TIER);
    assert!(rt.presented("context-meter").is_none(), "tier 1+ hides the context meter");
    assert!(rt.presented("composer-effort-bars").is_none(), "tier 3+ hides compact effort bars");
    assert!(rt.presented("model-chip-context").is_none(), "tier 3+ hides the context label");
    assert!(rt.presented("model-chip").is_some(), "the model chip itself never disappears");
    assert!(rt.presented("model-label-Opus 5").is_some(), "the ellipsized model label remains in the tree");

    let wide_state = composer_footer_test_state();
    let mut wide = rune::Runtime::new(wide_state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    wide.poll = Some(crate::shell_poll);
    for index in 0..6 {
        wide.frame(index as f64 * 0.016);
    }
    assert_eq!(wide.state.composer_footer_tier, 0);
    assert!(!wide.state.composer_footer_status_wrap);
    assert!(wide.presented("composer-strip-right-line").is_none());
    assert!(wide.presented("context-meter").is_some());
    assert!(wide.presented("composer-effort-bars").is_some());
    assert!(wide.presented("model-chip-account-name").is_some());
    assert!(wide.presented("model-chip-context").is_some());
}

#[test]
fn composer_footer_measured_overflow_relocates_home_leading_controls() {
    let mut state = composer_footer_test_state();
    state.selected_thread = None;
    let mut rt = rune::Runtime::new(state, crate::view, (300.0, 800.0), rune::Env::new(true, 1.0));
    rt.poll = Some(crate::shell_poll);
    for index in 0..10 {
        rt.frame(index as f64 * 0.016);
    }
    assert_eq!(
        rt.state.composer_footer_tier,
        crate::composer::COMPOSER_FOOTER_MAX_TIER,
        "measurements: row={:?}/{:?} content={:?}",
        rt.state.composer_footer_row_client_width,
        rt.state.composer_footer_row_right,
        rt.state.composer_footer_content_right,
    );
    assert!(rt.presented("composer-relocated-leading").is_some());
}

#[test]
fn composer_footer_tiers_hide_the_upstream_control_groups() {
    for (tier, meter, account, context, bars) in [
        (1, false, true, true, true),
        (2, false, false, true, true),
        (3, false, false, false, false),
    ] {
        let mut state = composer_footer_test_state();
        pin_composer_footer_tier(&mut state, tier);
        let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
        rt.frame(0.0);
        assert_eq!(rt.presented("context-meter").is_some(), meter, "tier {tier} meter");
        assert_eq!(rt.presented("model-chip-account-name").is_some(), account, "tier {tier} account");
        assert_eq!(rt.presented("model-chip-context").is_some(), context, "tier {tier} context");
        assert_eq!(rt.presented("composer-effort-bars").is_some(), bars, "tier {tier} bars");
    }
}

#[test]
fn model_chip_keeps_collapsed_account_and_context_labels_in_assistive_description() {
    let expected_title = |tier: usize| match tier {
        0 | 2 => "Claude · Work",
        _ => "Claude · Work · (200k)",
    };
    for tier in [0, 2, 3] {
        let mut state = composer_footer_test_state();
        pin_composer_footer_tier(&mut state, tier);
        let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
        rt.frame(0.0);
        let items: Vec<serde_json::Value> =
            serde_json::from_str(&rt.a11y_json()).expect("a11y item list");
        let chip = a11y_item_by_key(&items, "model-chip").expect("model chip a11y node");
        assert_eq!(
            chip.get("t"),
            Some(&json!("Change model and reasoning")),
            "tier {tier} keeps the trigger's accessible name",
        );
        assert_eq!(
            chip.get("d"),
            Some(&json!(expected_title(tier))),
            "tier {tier} exposes the upstream trigger title to assistive tech",
        );
    }

    let mut single = composer_footer_test_state();
    single.provider_account_options.retain(|account| account.instance_id == "claudeAgent");
    pin_composer_footer_tier(&mut single, 3);
    let mut rt = rune::Runtime::new(single, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    let items: Vec<serde_json::Value> =
        serde_json::from_str(&rt.a11y_json()).expect("a11y item list");
    let chip = a11y_item_by_key(&items, "model-chip").expect("model chip a11y node");
    assert_eq!(
        chip.get("d"),
        Some(&json!("(200k)")),
        "without sibling accounts only the collapsed context label is exposed",
    );
}

#[test]
fn composer_footer_max_tier_relocates_home_leading_controls_icon_only() {
    let mut state = composer_footer_test_state();
    state.selected_thread = None;
    pin_composer_footer_tier(&mut state, 4);
    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    let relocated = rt.presented("composer-relocated-leading").expect("relocated leading row");
    let footer = rt.presented("composer-footer").expect("home composer footer");
    let runtime_chip = rt.presented("runtime-mode-chip").expect("relocated runtime chip");
    assert!(relocated.0[1] >= footer.0[1] + footer.0[3], "relocated row is outside/below the composer footer");
    assert!(runtime_chip.0[1] >= relocated.0[1], "runtime chip is in the relocated row");
    assert!(runtime_chip.0[2] < 40.0, "icon-only runtime chip sheds label and chevron: {:?}", runtime_chip.0);
}

#[test]
fn context_compaction_activities_collapse_progress_into_terminal() {
    let mut s = crate::state::ShellState::default();
    crate::state::apply_thread_detail(
        &mut s,
        &json!({
            "thread":{
                "id":"thread-compact",
                "messages":[{"role":"user","text":"/compact","createdAt":"2026-12-14T00:00:00.000Z"}],
                "activities":[
                    {
                        "id":"compact-progress",
                        "kind":"context-compaction",
                        "summary":"Compacting context",
                        "createdAt":"2026-12-14T00:00:01.000Z",
                        "payload":{"itemType":"context_compaction","status":"inProgress"}
                    },
                    {
                        "id":"compact-terminal",
                        "kind":"context-compaction",
                        "summary":"Context compacted manually",
                        "createdAt":"2026-12-14T00:00:02.000Z",
                        "payload":{"state":"compacted"}
                    }
                ]
            }
        }),
    );

    assert_eq!(s.tools.len(), 1);
    let row = &s.tools[0];
    assert_eq!(row.tool_call_id, "compact-progress");
    assert_eq!(row.created_at, "2026-12-14T00:00:01.000Z");
    assert_eq!(row.activity_kind, "context-compaction");
    assert_eq!(row.label, "Context compacted manually");
    assert_eq!(row.status, "completed");
}

#[test]
fn context_compaction_failure_uses_failed_status_and_later_progress_stays_separate() {
    let mut s = crate::state::ShellState::default();
    crate::state::apply_thread_detail(
        &mut s,
        &json!({
            "thread":{
                "id":"thread-compact",
                "messages":[{"role":"user","text":"/compact","createdAt":"2026-12-14T00:00:00.000Z"}],
                "activities":[
                    {
                        "id":"first-progress",
                        "kind":"context-compaction",
                        "summary":"Compacting context",
                        "createdAt":"2026-12-14T00:00:01.000Z",
                        "payload":{"status":"inProgress"}
                    },
                    {
                        "id":"first-failure",
                        "kind":"context-compaction",
                        "summary":"Context compaction failed",
                        "tone":"error",
                        "createdAt":"2026-12-14T00:00:02.000Z",
                        "payload":{"status":"failed"}
                    },
                    {
                        "id":"second-progress",
                        "kind":"context-compaction",
                        "summary":"Compacting context",
                        "createdAt":"2026-12-14T00:00:03.000Z",
                        "payload":{"status":"inProgress"}
                    }
                ]
            }
        }),
    );

    assert_eq!(s.tools.len(), 2);
    assert_eq!(s.tools[0].label, "Context compaction failed");
    assert_eq!(s.tools[0].status, "failed");
    assert_eq!(s.tools[0].tool_call_id, "first-progress");
    assert_eq!(s.tools[1].label, "Compacting context");
    assert_eq!(s.tools[1].status, "inProgress");
    assert_eq!(s.tools[1].tool_call_id, "second-progress");
}

#[test]
fn context_compaction_renders_as_standalone_transcript_row() {
    let mut s = crate::state::ShellState::default();
    s.dark_theme = true;
    s.tour_step = -1;
    s.onboarding_step = -1;
    s.surface = "chat".into();
    s.selected_thread = Some("thread-compact".into());
    s.messages.push(crate::state::MessageRow {
        id: Default::default(),
        role: "user".into(),
        body: "/compact".into(),
        created_at: "2026-12-14T00:00:00.000Z".into(),
    });
    s.tools.push(crate::state::ToolRow {
        activity_kind: "context-compaction".into(),
        turn_id: String::new(),
        sequence: None,
        tool_call_id: "compact-1".into(),
        tool_name: "context-compaction".into(),
        command: String::new(),
        label: "Context compacted manually".into(),
        output: String::new(),
        status: "completed".into(),
        created_at: "2026-12-14T00:00:01.000Z".into(),
    });

    let mut rt = rune::Runtime::new(s, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    assert!(rt.presented("context-compaction-row-1000").is_some());
    assert!(rt.presented("tg-0-row").is_none(), "notices must not collapse into command phase rows");
}

#[test]
fn finished_turn_folds_all_intermediate_messages_and_search_reveals_them() {
    let mut s = crate::state::ShellState::default();
    s.tour_step = -1;
    s.onboarding_step = -1;
    s.surface = "chat".into();
    s.selected_thread = Some("thread".into());
    crate::state::apply_thread_detail(&mut s, &json!({"thread": {
        "id":"thread", "messages":[
            {"role":"user","text":"question","createdAt":"1"},
            {"role":"assistant","text":"looking","createdAt":"2"},
            {"role":"assistant","text":"checking","createdAt":"3"},
            {"role":"assistant","text":"answer","createdAt":"4"}
        ]
    }}));
    let mut rt = rune::Runtime::new(s, crate::view, (1200.,800.), rune::Env::new(true,1.));
    rt.frame(0.);
    assert!(rt.presented("msg-1-inter").is_none());
    assert!(rt.presented("msg-3").is_some());
    rt.update(|s, tx| crate::thread_find::reveal(s, 2, tx));
    rt.frame(0.);
    assert!(rt.presented("msg-1-inter").is_some());
    assert!(rt.presented("msg-2-inter").is_some());
    rt.update(|s, _| {
        s.expanded_turns.clear();
        s.settings_toggles.insert("chats-fold".into(), false);
    });
    rt.frame(0.);
    assert!(rt.presented("msg-2-inter").is_some());
    rt.update(|s, _| {
        s.settings_toggles.insert("chats-fold".into(), true);
        s.working = true;
    });
    rt.frame(0.);
    assert!(rt.presented("msg-2-inter").is_some());
}

#[test]
fn context_compaction_interleaves_with_tool_rows_in_timestamp_order() {
    let mut s = crate::state::ShellState::default();
    s.dark_theme = true;
    s.tour_step = -1;
    s.onboarding_step = -1;
    s.surface = "chat".into();
    s.selected_thread = Some("thread-compact".into());
    s.messages.push(crate::state::MessageRow {
        id: Default::default(),
        role: "user".into(),
        body: "inspect".into(),
        created_at: "2026-12-14T00:00:00.000Z".into(),
    });
    s.messages.push(crate::state::MessageRow {
        id: Default::default(),
        role: "assistant".into(),
        body: "done".into(),
        created_at: "2026-12-14T00:00:04.000Z".into(),
    });
    fn push_tool(tools: &mut Vec<crate::state::ToolRow>, id: &str, created_at: &str) {
        tools.push(crate::state::ToolRow {
            activity_kind: "command_execution".into(),
            turn_id: String::new(),
            sequence: None,
            tool_call_id: id.into(),
            tool_name: "shell".into(),
            command: format!("echo {id}"),
            label: String::new(),
            output: String::new(),
            status: "completed".into(),
            created_at: created_at.into(),
        });
    }
    push_tool(&mut s.tools, "tool-before", "2026-12-14T00:00:01.000Z");
    s.tools.push(crate::state::ToolRow {
        activity_kind: "context-compaction".into(),
        turn_id: String::new(),
        sequence: None,
        tool_call_id: "compact-1".into(),
        tool_name: "context-compaction".into(),
        command: String::new(),
        label: "Context compacted manually".into(),
        output: String::new(),
        status: "completed".into(),
        created_at: "2026-12-14T00:00:02.000Z".into(),
    });
    push_tool(&mut s.tools, "tool-after", "2026-12-14T00:00:03.000Z");
    s.expanded_turns.insert("turn-2026-12-14T00:00:04.000Z".into());

    let mut rt = rune::Runtime::new(s, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    let before = rt.presented("tg-0-row").expect("first command phase").0[1];
    let compaction = rt
        .presented("context-compaction-row-1001")
        .expect("standalone compaction row")
        .0[1];
    let after = rt.presented("tg-2-row").expect("second command phase").0[1];
    assert!(before < compaction, "before={before} compaction={compaction}");
    assert!(compaction < after, "compaction={compaction} after={after}");
}

#[test]
fn context_compaction_collapse_is_scoped_to_the_same_turn() {
    let mut s = crate::state::ShellState::default();
    crate::state::apply_thread_detail(
        &mut s,
        &json!({
            "thread":{
                "id":"thread-compact",
                "messages":[{"role":"user","text":"/compact","createdAt":"2026-12-14T00:00:00.000Z"}],
                "activities":[
                    {
                        "id":"progress-turn-a",
                        "turnId":"turn-a",
                        "kind":"context-compaction",
                        "summary":"Compacting context",
                        "createdAt":"2026-12-14T00:00:01.000Z",
                        "payload":{"status":"inProgress"}
                    },
                    {
                        "id":"terminal-turn-b",
                        "turnId":"turn-b",
                        "kind":"context-compaction",
                        "summary":"Context compacted manually",
                        "createdAt":"2026-12-14T00:00:02.000Z",
                        "payload":{"state":"compacted"}
                    }
                ]
            }
        }),
    );

    assert_eq!(s.tools.len(), 2);
    assert_eq!(s.tools[0].label, "Compacting context");
    assert_eq!(s.tools[0].status, "inProgress");
    assert_eq!(s.tools[1].label, "Context compacted manually");
    assert_eq!(s.tools[1].status, "completed");
}

#[test]
fn context_compaction_same_timestamp_rows_collapse_regardless_of_id_order() {
    let mut s = crate::state::ShellState::default();
    crate::state::apply_thread_detail(
        &mut s,
        &json!({
            "thread":{
                "id":"thread-compact",
                "messages":[{"role":"user","text":"/compact","createdAt":"2026-12-14T00:00:00.000Z"}],
                "activities":[
                    {
                        "id":"a-compaction-completed",
                        "turnId":"turn-a",
                        "kind":"context-compaction",
                        "summary":"Context compacted",
                        "createdAt":"2026-12-14T00:00:01.000Z",
                        "payload":{"state":"compacted"}
                    },
                    {
                        "id":"b-compaction-progress",
                        "turnId":"turn-a",
                        "kind":"context-compaction",
                        "summary":"Compacting context",
                        "createdAt":"2026-12-14T00:00:01.000Z",
                        "payload":{"status":"inProgress"}
                    }
                ]
            }
        }),
    );

    assert_eq!(s.tools.len(), 1);
    assert_eq!(s.tools[0].tool_call_id, "b-compaction-progress");
    assert_eq!(s.tools[0].label, "Context compacted");
    assert_eq!(s.tools[0].status, "completed");
}


#[test]
fn claude_cache_review_panel_compact_reason_excludes_the_hold_it_resolves() {
    let mut state = composer_footer_test_state();
    state.threads[0].has_claude_cache_review = true;
    assert_eq!(crate::cache_review::compact_disabled_reason(&state), None);
    state.threads[0].has_pending_user_input = true;
    assert_eq!(
        crate::cache_review::compact_disabled_reason(&state),
        Some("Resolve the pending request before compacting."),
    );
    state.threads[0].has_pending_user_input = false;
    state.threads[0].session_status = "waiting".into();
    assert_eq!(
        crate::cache_review::compact_disabled_reason(&state),
        Some("Wait for Claude and its background tasks to finish."),
    );
}

#[test]
fn claude_cache_review_duration_labels_match_upstream_plural_forms() {
    assert_eq!(crate::cache_review::duration_label_for_test(30), "less than a minute");
    assert_eq!(crate::cache_review::duration_label_for_test(60), "1 minute");
    assert_eq!(crate::cache_review::duration_label_for_test(70 * 60), "1 hour 10 min");
    assert_eq!(crate::cache_review::duration_label_for_test(2 * 3600), "2 hours");
}

#[test]
fn claude_cache_review_panel_renders_pending_choices_and_hides_responding() {
    let mut state = composer_footer_test_state();
    state.threads[0].has_claude_cache_review = true;
    state.threads[0].claude_cache_review = json!({
        "reviewId": "review-1",
        "messageId": "message-1",
        "status": "pending",
        "createdAt": "2026-12-14T12:10:00.000Z",
        "assessment": {
            "contextTokens": 120000.0,
            "lastResponseAt": "2026-12-14T11:00:00.000Z"
        }
    });
    let panel_height = crate::cache_review::estimated_panel_height(&state);
    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    assert!(rt.presented("claude-cache-review-panel").is_some());
    assert!(rt.presented("claude-cache-choice-compact").is_some());
    assert!(rt.presented("claude-cache-choice-continue").is_some());
    assert!(rt.presented("claude-cache-choice-never").is_some());
    assert!(rt.presented("claude-cache-choice-cancel").is_some());
    assert!(panel_height > 250.0);

    let mut state = composer_footer_test_state();
    state.threads[0].has_claude_cache_review = true;
    state.threads[0].claude_cache_review = json!({
        "reviewId": "review-1",
        "messageId": "message-1",
        "status": "responding",
        "createdAt": "2026-12-14T12:10:00.000Z",
        "assessment": {"contextTokens": 120000.0, "lastResponseAt": "2026-12-14T11:00:00.000Z"}
    });
    let hidden_panel_height = crate::cache_review::estimated_panel_height(&state);
    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    assert!(rt.presented("claude-cache-review-panel").is_none());
    assert_eq!(hidden_panel_height, 0.0);
}

#[test]
fn composer_extras_panel_outside_press_dismisses_without_blocking_inner_presses() {
    let mut state = crate::state::ShellState::default();
    state.tour_step = -1;
    state.onboarding_step = -1;
    state.surface = "chat".into();
    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);

    let plus = rt.presented("composer-plus").expect("composer plus").0;
    rt.pointer_down(plus[0] + plus[2] * 0.5, plus[1] + plus[3] * 0.5);
    rt.pointer_up(plus[0] + plus[2] * 0.5, plus[1] + plus[3] * 0.5);
    rt.frame(0.016);
    assert!(rt.state.extras_menu_open, "pressing the composer plus opens the extras panel");
    assert!(rt.presented("extras-menu").is_some());

    // A press outside the panel dismisses it.
    rt.pointer_down(600.0, 100.0);
    rt.pointer_up(600.0, 100.0);
    rt.frame(0.032);
    assert!(!rt.state.extras_menu_open, "an outside press dismisses the extras panel");

    // Reopen through the footer trigger for the inner-press checks.
    let plus = rt.presented("composer-plus").expect("composer plus").0;
    rt.pointer_down(plus[0] + plus[2] * 0.5, plus[1] + plus[3] * 0.5);
    rt.pointer_up(plus[0] + plus[2] * 0.5, plus[1] + plus[3] * 0.5);
    rt.frame(0.040);
    let panel = rt.presented("extras-menu").expect("extras panel").0;

    // A press inside the panel's padding is not an outside press.
    let inside_x = panel[0] + panel[2] * 0.5;
    let inside_y = panel[1] + 2.0;
    rt.pointer_down(inside_x, inside_y);
    rt.pointer_up(inside_x, inside_y);
    rt.frame(0.048);
    assert!(
        rt.state.extras_menu_open,
        "a press on the panel itself keeps the extras panel open",
    );

    // Inner row presses still win over the panel background.
    let plan = rt.presented("extras-plan").expect("plan mode row").0;
    rt.pointer_down(plan[0] + plan[2] * 0.5, plan[1] + plan[3] * 0.5);
    rt.pointer_up(plan[0] + plan[2] * 0.5, plan[1] + plan[3] * 0.5);
    rt.frame(0.056);
    assert_eq!(rt.state.interaction_mode, "plan");
    assert!(!rt.state.extras_menu_open);

    // The windows subview also dismisses from outside and returns to the root view on reopen.
    rt.update(|s, _| {
        s.extras_menu_open = true;
        s.extras_view = "windows".into();
    });
    rt.frame(0.064);
    assert!(rt.presented("extras-win-caption").is_some());
    rt.frame(0.072);
    rt.pointer_down(600.0, 100.0);
    rt.pointer_up(600.0, 100.0);
    rt.frame(0.080);
    assert!(!rt.state.extras_menu_open, "outside press dismisses the window subview");
    assert_eq!(rt.state.extras_view, "main");
}

#[test]
fn thread_detail_offers_composer_resume_matches_upstream_targets() {
    let offers = |value: serde_json::Value| {
        crate::composer::thread_detail_offers_composer_resume(&value)
    };
    assert!(offers(json!({
        "messages":[{"role":"user","turnId":"turn-1"}],
        "latestTurn":{"state":"interrupted"},
    })));
    assert!(offers(json!({
        "messages":[{"role":"user","turnId":null}],
        "latestTurn":{"state":"completed"},
    })));
    assert!(offers(json!({
        "messages":[{"role":"user"}],
        "latestTurn":{"state":"completed"},
    })));
    assert!(!offers(json!({
        "messages":[{"role":"user","turnId":"turn-1"}],
        "latestTurn":{"state":"error"},
    })));
    assert!(!offers(json!({
        "messages":[{"role":"user","turnId":"turn-1"}],
        "latestTurn":{"state":"completed"},
    })));
    assert!(!offers(json!({
        "messages":[{"role":"user","turnId":null}],
        "latestTurn":{"state":"running"},
    })));
    assert!(!offers(json!({
        "messages":[],
        "latestTurn":{"state":"interrupted"},
    })));
    assert!(!offers(json!({
        "messages":[{"role":"user","turnId":null,"startsNewTurn":false}],
        "latestTurn":{"state":"completed"},
    })));
    assert!(!offers(json!({
        "messages":[
            {"role":"user","turnId":null},
            {"role":"assistant","text":"answered"},
        ],
        "latestTurn":{"state":"completed"},
    })));
}

#[test]
fn composer_resume_command_matches_upstream_resume_shape() {
    let command = crate::commands::new_turn_resume_command("thread-1");
    assert_eq!(
        command.get("type").and_then(serde_json::Value::as_str),
        Some("thread.turn.resume"),
    );
    assert_eq!(
        command.get("threadId").and_then(serde_json::Value::as_str),
        Some("thread-1"),
    );
    assert_eq!(
        command
            .get("computerControlGeneration")
            .and_then(serde_json::Value::as_u64),
        Some(0),
    );
    assert!(command
        .get("commandId")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|id| !id.is_empty()));
    assert!(command
        .get("createdAt")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|stamp| !stamp.is_empty()));
}

#[test]
fn composer_resume_state_respects_upstream_guards() {
    let mut state = composer_footer_test_state();
    crate::state::apply_thread_detail(
        &mut state,
        &json!({
            "thread":{
                "id":"thread-fast",
                "messages":[{"role":"user","turnId":"turn-1","text":"work"}],
                "activities":[],
                "latestTurn":{"state":"interrupted"},
                "session":{"status":"ready","providerName":"claudeAgent"},
                "hasPendingApprovals":false,
                "hasPendingUserInput":false,
                "claudeCacheReview":null
            }
        }),
    );
    assert!(crate::composer::composer_show_resume(&state));

    state.prompt = rune::TextEdit::new("follow up");
    assert!(
        !crate::composer::composer_show_resume(&state),
        "draft text keeps Send instead of Resume",
    );
    state.prompt = rune::TextEdit::new("");
    state.attachments.push("file.ts".into());
    assert!(
        !crate::composer::composer_show_resume(&state),
        "attachment content keeps Send instead of Resume",
    );
    state.attachments.clear();

    state.working = true;
    assert!(!crate::composer::composer_resume_available(&state));
    state.working = false;

    let blocked_cases: [fn(&mut crate::state::ShellState); 5] = [
        |s| s.threads[0].has_pending_approval = true,
        |s| s.threads[0].has_pending_user_input = true,
        |s| s.threads[0].has_claude_cache_review = true,
        |s| s.threads[0].has_usage_limit_recovery = true,
        |s| s.threads[0].has_actionable_proposed_plan = true,
    ];
    for clear in blocked_cases {
        clear_for_resume_test(&mut state);
        clear(&mut state);
        assert!(!crate::composer::composer_resume_available(&state));
    }
    clear_for_resume_test(&mut state);
    state.threads[0].sidechat_expired_at = "2026-12-16T00:00:00.000Z".into();
    assert!(crate::composer::composer_show_resume(&state));
    assert!(crate::composer::composer_resume_disabled(&state));
}

fn clear_for_resume_test(state: &mut crate::state::ShellState) {
    let row = &mut state.threads[0];
    row.has_pending_approval = false;
    row.has_pending_user_input = false;
    row.has_claude_cache_review = false;
    row.has_usage_limit_recovery = false;
    row.has_actionable_proposed_plan = false;
    row.sidechat_expired_at.clear();
}

#[test]
fn composer_resume_click_guard_blocks_repeated_stop_click_for_500ms() {
    let mut state = composer_footer_test_state();
    state.working = true;
    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.update(|s, tx| {
        crate::composer::composer_footer_poll(s, 1.0, tx);
    });
    assert!(rt.state.composer_show_stop_prev);
    rt.update(|s, tx| {
        s.working = false;
        crate::composer::composer_footer_poll(s, 2.0, tx);
    });
    assert_eq!(rt.state.composer_resume_guard_until_clock, 2.5);
    assert!(!crate::composer::composer_resume_click_allowed(&rt.state, 2.49));
    assert!(crate::composer::composer_resume_click_allowed(&rt.state, 2.5));
}

#[test]
fn composer_send_button_switches_to_resume_task_for_interrupted_turns() {
    let mut state = composer_footer_test_state();
    crate::state::apply_thread_detail(
        &mut state,
        &json!({
            "thread":{
                "id":"thread-fast",
                "messages":[{"role":"user","turnId":"turn-1","text":"work"}],
                "activities":[],
                "latestTurn":{"state":"interrupted"},
                "session":{"status":"ready","providerName":"claudeAgent"},
                "hasPendingApprovals":false,
                "hasPendingUserInput":false,
                "claudeCacheReview":null
            }
        }),
    );
    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    let items: Vec<serde_json::Value> =
        serde_json::from_str(&rt.a11y_json()).expect("a11y item list");
    let send = a11y_item_by_key(&items, "send-button").expect("send button a11y node");
    assert_eq!(send.get("t"), Some(&json!("Resume task")));
    assert_eq!(send.get("d"), Some(&json!("Resume task")));

    rt.update(|s, _| {
        s.prompt = rune::TextEdit::new(" refine");
    });
    rt.frame(0.016);
    let items: Vec<serde_json::Value> =
        serde_json::from_str(&rt.a11y_json()).expect("a11y item list");
    let send = a11y_item_by_key(&items, "send-button").expect("send button a11y node");
    assert_eq!(
        send.get("t"),
        Some(&json!("Send message")),
        "a draft keeps the normal Send affordance",
    );
}

#[test]
fn composer_attachment_content_is_sendable_and_rendered_in_started_thread() {
    use crate::composer::{
        composer_has_sendable_content, composer_submit_intent, ComposerSubmitIntent,
    };
    let mut state = composer_footer_test_state();
    state.prompt = rune::TextEdit::new("");
    state.attachments.clear();
    assert!(!composer_has_sendable_content(&state));
    assert_eq!(composer_submit_intent(&state), ComposerSubmitIntent::None);

    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    let items: Vec<serde_json::Value> =
        serde_json::from_str(&rt.a11y_json()).expect("a11y item list");
    let send = a11y_item_by_key(&items, "send-button").expect("send button a11y node");
    assert_eq!(send.get("dis"), Some(&json!(true)), "empty composer disables Send");

    rt.update(|s, _| s.attachments.push("pasted.png".into()));
    for index in 1..=10 {
        rt.frame(index as f64 * 0.016);
    }
    assert!(composer_has_sendable_content(&rt.state));
    assert_eq!(composer_submit_intent(&rt.state), ComposerSubmitIntent::Send);
    let items: Vec<serde_json::Value> =
        serde_json::from_str(&rt.a11y_json()).expect("a11y item list");
    let chip = a11y_item_by_key(&items, "composer-attach-0").expect("started-thread attachment chip");
    assert_eq!(chip.get("t"), Some(&json!("Remove pasted.png")));
    assert_eq!(chip.get("k"), Some(&json!("button")));
    let send = a11y_item_by_key(&items, "send-button").expect("send button a11y node");
    assert_ne!(
        send.get("dis"),
        Some(&json!(true)),
        "an attachment-only draft enables Send",
    );

    let chip = rt.presented("composer-attach-0").expect("attachment chip rect").0;
    let x = chip[0] + chip[2] * 0.5;
    let y = chip[1] + chip[3] * 0.5;
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(0.176);
    assert!(rt.state.attachments.is_empty(), "pressing the chip removes the attachment");
    assert_eq!(composer_submit_intent(&rt.state), ComposerSubmitIntent::None);

    rt.update(|s, _| s.attachments.push("pasted.png".into()));
    for index in 12..=20 {
        rt.frame(index as f64 * 0.016);
    }
    let chip = rt.presented("composer-attach-0").expect("attachment chip rect").0;
    assert!(chip[3] > 0.0);
    rt.update(|_s, tx| tx.focus("composer-attach-0", true));
    rt.frame(0.352);
    assert_eq!(rt.presented_focus_key(), Some("composer-attach-0"));
    rt.key(rune::KeyEvent { key: rune::Key::Enter, mods: rune::Mods::default() });
    rt.frame(0.368);
    assert!(rt.state.attachments.is_empty(), "keyboard activates the chip remove action");
}

fn composer_menu_test_state() -> crate::state::ShellState {
    let mut state = crate::state::ShellState::default();
    state.dark_theme = true;
    state.tour_step = -1;
    state.onboarding_step = -1;
    state.surface = "chat".into();
    state
}

#[test]
fn composer_menu_highlight_resolution_and_arrow_nudging_match_upstream() {
    use crate::composer::{
        nudge_composer_menu_highlight, resolve_composer_highlight_index, slash_menu_items,
        ComposerMenuItem, ComposerMenuNudge,
    };

    let items = slash_menu_items("/");
    assert_eq!(items.len(), 9);
    assert_eq!(items[0].id, "slash:fork");
    assert_eq!(resolve_composer_highlight_index(None, &items), Some(0));
    assert_eq!(
        resolve_composer_highlight_index(Some("slash:goal"), &items),
        Some(3)
    );
    assert_eq!(
        resolve_composer_highlight_index(Some("slash:missing"), &items),
        Some(0),
        "a highlight whose item disappeared falls back to the first row"
    );
    assert_eq!(resolve_composer_highlight_index(None, &[]), None);

    assert_eq!(
        nudge_composer_menu_highlight(None, &items, ComposerMenuNudge::Down).as_deref(),
        Some("slash:side"),
        "ArrowDown from the resolved first row advances to the second row"
    );
    assert_eq!(
        nudge_composer_menu_highlight(None, &items, ComposerMenuNudge::Up).as_deref(),
        Some("slash:automation"),
        "ArrowUp from the resolved first row wraps to the last row"
    );
    assert_eq!(
        nudge_composer_menu_highlight(Some("slash:goal"), &items, ComposerMenuNudge::Down)
            .as_deref(),
        Some("slash:rename")
    );
    assert_eq!(
        nudge_composer_menu_highlight(Some("slash:goal"), &items, ComposerMenuNudge::Up)
            .as_deref(),
        Some("slash:export")
    );

    let single = vec![ComposerMenuItem {
        id: "slash:only".into(),
        label: "Only".into(),
        description: String::new(),
        insert: "/only".into(),
        kind: crate::composer::ComposerMenuItemKind::SlashCommand,
        trailing: "/only".into(),
    }];
    assert_eq!(
        nudge_composer_menu_highlight(Some("slash:only"), &single, ComposerMenuNudge::Down)
            .as_deref(),
        Some("slash:only")
    );
    assert_eq!(
        nudge_composer_menu_highlight(None, &[], ComposerMenuNudge::Down),
        None
    );

    for len in 1..=12usize {
        let rows: Vec<ComposerMenuItem> = (0..len)
            .map(|index| ComposerMenuItem {
                id: format!("item:{index}"),
                label: format!("Item {index}"),
                description: String::new(),
                insert: format!("/{index}"),
                kind: crate::composer::ComposerMenuItemKind::SlashCommand,
                trailing: format!("/{index}"),
            })
            .collect();
        let mut current = Some(rows[0].id.clone());
        for _ in 0..len {
            current =
                nudge_composer_menu_highlight(current.as_deref(), &rows, ComposerMenuNudge::Down);
        }
        assert_eq!(
            current,
            Some(rows[0].id.clone()),
            "nudging down wraps across {len} rows"
        );
        for _ in 0..len {
            current = nudge_composer_menu_highlight(current.as_deref(), &rows, ComposerMenuNudge::Up);
        }
        assert_eq!(
            current,
            Some(rows[0].id.clone()),
            "nudging up wraps across {len} rows"
        );
    }
}

#[test]
fn composer_menu_selection_updates_prompt_and_keeps_existing_attachments() {
    use crate::composer::{choose_mention_menu_item, choose_slash_menu_item};

    let mut state = composer_menu_test_state();
    state.attachments.push("pasted.png".into());
    state.composer_menu_highlighted_id = Some("slash:goal".into());
    choose_slash_menu_item(&mut state, "/goal");
    assert_eq!(state.prompt.text, "/goal ");
    assert_eq!(state.composer_menu_highlighted_id, None);
    assert_eq!(
        state.attachments,
        vec!["pasted.png".to_string()],
        "slash selection must not clear existing attachments"
    );

    state.prompt = rune::TextEdit::new("check @ma");
    state.composer_menu_highlighted_id = Some("mention:src/main.rs".into());
    choose_mention_menu_item(&mut state, 6, "src/main.rs");
    assert_eq!(state.prompt.text, "check @src/main.rs ");
    assert_eq!(state.composer_menu_highlighted_id, None);
    assert_eq!(
        state.attachments,
        vec!["pasted.png".to_string(), "@src/main.rs".to_string()]
    );
    choose_mention_menu_item(&mut state, 6, "src/main.rs");
    assert_eq!(
        state.attachments,
        vec!["pasted.png".to_string(), "@src/main.rs".to_string()],
        "re-selecting an attachment tag does not duplicate it"
    );
}

#[test]
fn composer_slash_menu_keyboard_navigation_and_enter_tab_selection() {
    let mut state = composer_menu_test_state();
    state.prompt = rune::TextEdit::new("/");
    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    rt.update(|_s, tx| tx.focus("prompt", true));
    rt.frame(0.0);
    assert_eq!(rt.presented_focus_key(), Some("prompt"));

    rt.key(rune::KeyEvent { key: rune::Key::Down, mods: rune::Mods::default() });
    rt.frame(0.0);
    assert_eq!(rt.state.composer_menu_highlighted_id.as_deref(), Some("slash:side"));
    rt.key(rune::KeyEvent { key: rune::Key::Tab, mods: rune::Mods::default() });
    rt.frame(0.0);
    assert_eq!(rt.state.prompt.text, "/side ");
    assert_eq!(rt.state.composer_menu_highlighted_id, None);
}

#[test]
fn composer_slash_menu_arrow_up_enter_and_default_tab_selection() {
    let mut state = composer_menu_test_state();
    state.prompt = rune::TextEdit::new("/");
    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    rt.update(|_s, tx| tx.focus("prompt", true));
    rt.frame(0.0);
    rt.key(rune::KeyEvent { key: rune::Key::Up, mods: rune::Mods::default() });
    rt.frame(0.0);
    assert_eq!(
        rt.state.composer_menu_highlighted_id.as_deref(),
        Some("slash:automation"),
        "ArrowUp wraps to the last slash command"
    );
    rt.key(rune::KeyEvent { key: rune::Key::Enter, mods: rune::Mods::default() });
    rt.frame(0.0);
    assert_eq!(rt.state.prompt.text, "/automation ");
    assert_eq!(rt.state.composer_menu_highlighted_id, None);

    let mut state = composer_menu_test_state();
    state.prompt = rune::TextEdit::new("/");
    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    rt.update(|_s, tx| tx.focus("prompt", true));
    rt.frame(0.0);
    rt.key(rune::KeyEvent { key: rune::Key::Tab, mods: rune::Mods::default() });
    rt.frame(0.0);
    assert_eq!(rt.state.prompt.text, "/fork ");
    assert_eq!(rt.state.composer_menu_highlighted_id, None);
}

#[test]
fn composer_slash_key_dismisses_lone_slash_and_shift_tab_falls_through() {
    let mut state = composer_menu_test_state();
    state.prompt = rune::TextEdit::new("/");
    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    rt.update(|_s, tx| tx.focus("prompt", true));
    rt.frame(0.0);
    rt.key(rune::KeyEvent { key: rune::Key::Text("/".into()), mods: rune::Mods::default() });
    rt.frame(0.0);
    assert_eq!(rt.state.prompt.text, "");
    assert_eq!(rt.state.composer_menu_highlighted_id, None);
}

#[test]
fn composer_slash_key_mid_line_types_through_and_shift_tab_does_not_select() {
    let mut state = composer_menu_test_state();
    state.prompt = rune::TextEdit::new("abc /");
    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    rt.update(|_s, tx| tx.focus("prompt", true));
    rt.frame(0.0);
    rt.key(rune::KeyEvent { key: rune::Key::Text("/".into()), mods: rune::Mods::default() });
    rt.frame(0.0);
    assert_eq!(rt.state.prompt.text, "abc //", "mid-line slash types through");

    let mut state = composer_menu_test_state();
    state.prompt = rune::TextEdit::new("/go");
    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    rt.update(|_s, tx| tx.focus("prompt", true));
    rt.frame(0.0);
    let shift_tab = rune::Mods { shift: true, ..Default::default() };
    rt.key(rune::KeyEvent { key: rune::Key::Tab, mods: shift_tab });
    rt.frame(0.0);
    assert_eq!(rt.state.prompt.text, "/go", "Shift+Tab must not select a menu row");
}

struct ComposerTempProject(std::path::PathBuf);

impl Drop for ComposerTempProject {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn composer_mention_menu_keyboard_navigation_and_tab_enter_selection() {
    use crate::composer::{active_composer_menu, ComposerMenuKind};

    let unique = format!(
        "synara-composer-menu-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let project = ComposerTempProject(std::env::temp_dir().join(unique));
    std::fs::create_dir_all(&project.0).unwrap();
    std::fs::write(project.0.join("alpha.txt"), "a").unwrap();
    std::fs::write(project.0.join("beta.txt"), "b").unwrap();

    let mut state = composer_menu_test_state();
    state.projects.push(crate::state::ProjectRow {
        id: "p-menu".into(),
        name: "MenuProj".into(),
        root: project.0.to_string_lossy().into(),
        kind: "project".into(),
        ..Default::default()
    });
    state.prompt = rune::TextEdit::new("inspect @a");
    state.attachments.push("pasted.png".into());
    let menu = active_composer_menu(&state).expect("mention menu");
    assert_eq!(menu.kind, ComposerMenuKind::Mention);
    assert_eq!(menu.items.len(), 2);
    let first_insert = menu.items[0].insert.clone();
    let second_insert = menu.items[1].insert.clone();
    assert_eq!(menu.items[0].id, format!("mention:{}", first_insert));
    assert_eq!(menu.items[1].id, format!("mention:{}", second_insert));

    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    rt.update(|_s, tx| tx.focus("prompt", true));
    rt.frame(0.0);
    rt.key(rune::KeyEvent { key: rune::Key::Tab, mods: rune::Mods::default() });
    rt.frame(0.0);
    assert_eq!(rt.state.prompt.text, format!("inspect @{first_insert} "));
    assert_eq!(
        rt.state.attachments,
        vec!["pasted.png".to_string(), format!("@{first_insert}")],
        "mention selection keeps existing attachments and records the mention tag"
    );
    assert_eq!(rt.state.composer_menu_highlighted_id, None);

    let mut state = composer_menu_test_state();
    state.projects.push(crate::state::ProjectRow {
        id: "p-menu".into(),
        name: "MenuProj".into(),
        root: project.0.to_string_lossy().into(),
        kind: "project".into(),
        ..Default::default()
    });
    state.prompt = rune::TextEdit::new("inspect @a");
    let menu = active_composer_menu(&state).expect("mention menu");
    let selected_insert = menu.items[1].insert.clone();
    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    rt.update(|_s, tx| tx.focus("prompt", true));
    rt.frame(0.0);
    rt.key(rune::KeyEvent { key: rune::Key::Down, mods: rune::Mods::default() });
    rt.frame(0.0);
    assert_eq!(
        rt.state.composer_menu_highlighted_id.as_deref(),
        Some(format!("mention:{}", selected_insert).as_str())
    );
    rt.key(rune::KeyEvent { key: rune::Key::Enter, mods: rune::Mods::default() });
    rt.frame(0.0);
    assert_eq!(rt.state.prompt.text, format!("inspect @{selected_insert} "));
    assert_eq!(rt.state.composer_menu_highlighted_id, None);
}

fn composer_provider_menu_test_state(
    provider: &str,
    instance_id: &str,
    commands: &[&str],
) -> crate::state::ShellState {
    let mut state = composer_menu_test_state();
    state.provider_account_options.push(crate::state::ProviderAccountOption {
        instance_id: instance_id.into(),
        provider: provider.into(),
        label: "Personal".into(),
        enabled: true,
        is_default: true,
        accent_color: String::new(),
    });
    state.models.push(crate::state::ModelOption {
        provider: provider.into(),
        slug: "test-model".into(),
        name: "Test Model".into(),
    });
    state.model_native_commands.insert(
        (instance_id.into(), provider.into()),
        commands.iter().map(|command| command.to_string()).collect(),
    );
    crate::commit_model_selection_for_instance(
        &mut state,
        provider,
        instance_id,
        "test-model",
        "Test Model",
    );
    state
}

#[test]
fn composer_provider_native_slash_rows_match_collision_filters_and_aliases() {
    use crate::composer::{
        active_composer_menu, provider_slash_menu_items, ComposerMenuKind,
    };

    let commands: Vec<String> = [
        "automation",
        "compact",
        "clear",
        "config",
        "debug",
        "default",
        "export",
        "feedback",
        "fork",
        "goal",
        "rename",
        "review",
    ]
    .iter()
    .map(|command| command.to_string())
    .collect();
    let items = provider_slash_menu_items("claudeAgent", &commands, "");
    let ids: Vec<&str> = items.iter().map(|item| item.id.as_str()).collect();
    assert_eq!(
        ids,
        vec![
            "provider-command:claudeAgent:compact",
            "provider-command:claudeAgent:clear",
            "provider-command:claudeAgent:config",
            "provider-command:claudeAgent:review",
        ],
        "app-owned and non-colliding commands follow upstream hide rules"
    );
    assert_eq!(items[0].label, "Compact Context");
    assert_eq!(items[0].description, "Run claudeAgent native command");
    assert_eq!(items[0].insert, "/compact");
    assert_eq!(items[1].label, "Clear");
    assert_eq!(items[2].label, "Config");
    assert_eq!(items[3].label, "Code Review");

    let reset = provider_slash_menu_items("claudeAgent", &commands, "reset");
    assert_eq!(reset.len(), 1);
    assert_eq!(reset[0].id, "provider-command:claudeAgent:clear");
    let settings = provider_slash_menu_items("claudeAgent", &commands, "settings");
    assert_eq!(settings.len(), 1);
    assert_eq!(settings[0].id, "provider-command:claudeAgent:config");
    let compact = provider_slash_menu_items("claudeAgent", &commands, "compact");
    assert_eq!(compact.len(), 1);
    assert_eq!(compact[0].insert, "/compact");
    assert!(
        provider_slash_menu_items("codex", &["clear".to_string()], "reset").is_empty(),
        "native aliases are Claude-specific"
    );
    assert!(
        provider_slash_menu_items("codex", &["review".to_string()], "").is_empty(),
        "codex keeps the app-owned /review command"
    );
    assert!(
        provider_slash_menu_items("opencode", &["review".to_string()], "").is_empty(),
        "opencode keeps the app-owned /review command"
    );
    let hyphenated = provider_slash_menu_items(
        "claudeAgent",
        &["remote-control".to_string()],
        "remote-control",
    );
    assert_eq!(hyphenated.len(), 1);
    assert_eq!(hyphenated[0].label, "Remote Control");
    assert_eq!(hyphenated[0].insert, "/remote-control");

    let mut state = composer_provider_menu_test_state(
        "claudeAgent",
        "claudeAgent",
        &["compact", "automation"],
    );
    state.prompt = rune::TextEdit::new("/");
    let menu = active_composer_menu(&state).expect("slash menu");
    assert_eq!(menu.kind, ComposerMenuKind::Slash);
    assert_eq!(menu.items.len(), 10, "nine built-ins plus one visible native row");
    assert_eq!(menu.items[9].id, "provider-command:claudeAgent:compact");
    assert_eq!(menu.items[9].label, "Compact Context");
}

#[test]
fn composer_provider_native_slash_selection_preserves_keyboard_and_attachments() {
    let mut state = composer_provider_menu_test_state(
        "claudeAgent",
        "claudeAgent",
        &["compact", "clear"],
    );
    state.prompt = rune::TextEdit::new("/comp");
    state.attachments.push("pasted.png".into());
    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    rt.update(|_s, tx| tx.focus("prompt", true));
    rt.frame(0.0);
    rt.key(rune::KeyEvent { key: rune::Key::Tab, mods: rune::Mods::default() });
    rt.frame(0.0);
    assert_eq!(rt.state.prompt.text, "/compact ");
    assert_eq!(rt.state.composer_menu_highlighted_id, None);
    assert_eq!(rt.state.attachments, vec!["pasted.png".to_string()]);

    let mut state = composer_provider_menu_test_state("claudeAgent", "claudeAgent", &["compact"]);
    state.prompt = rune::TextEdit::new("/");
    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    rt.update(|_s, tx| tx.focus("prompt", true));
    rt.frame(0.0);
    for _ in 0..9 {
        rt.key(rune::KeyEvent { key: rune::Key::Down, mods: rune::Mods::default() });
        rt.frame(0.0);
    }
    assert_eq!(
        rt.state.composer_menu_highlighted_id.as_deref(),
        Some("provider-command:claudeAgent:compact"),
        "arrow navigation walks from built-in rows into provider rows"
    );
    rt.key(rune::KeyEvent { key: rune::Key::Enter, mods: rune::Mods::default() });
    rt.frame(0.0);
    assert_eq!(rt.state.prompt.text, "/compact ");
    assert_eq!(rt.state.composer_menu_highlighted_id, None);
}

#[test]
fn composer_slash_overlay_renders_and_selects_provider_native_rows() {
    let mut state = composer_provider_menu_test_state("claudeAgent", "claudeAgent", &["compact"]);
    state.prompt = rune::TextEdit::new("/");
    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    assert!(rt.presented("slash-popover").is_some());
    assert!(rt.presented("slash-provider-hdr").is_some());
    let provider_row = rt
        .presented("slash-cmd-9")
        .expect("provider native command row")
        .0;
    let x = provider_row[0] + provider_row[2] * 0.5;
    let y = provider_row[1] + provider_row[3] * 0.5;
    rt.pointer_move(x, y);
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(0.0);
    assert_eq!(rt.state.prompt.text, "/compact ");
    assert_eq!(rt.state.composer_menu_highlighted_id, None);
}

fn provider_skill_fixture(
    name: &str,
    description: Option<&str>,
    path: &str,
    scope: Option<&str>,
    display_name: Option<&str>,
    short_description: Option<&str>,
) -> crate::state::ProviderSkillOption {
    crate::state::ProviderSkillOption {
        name: name.to_string(),
        description: description.map(str::to_string),
        path: path.to_string(),
        enabled: true,
        scope: scope.map(str::to_string),
        display_name: display_name.map(str::to_string),
        short_description: short_description.map(str::to_string),
    }
}

#[test]
fn composer_provider_skill_rows_rank_with_skill_fields_and_fallbacks() {
    use crate::composer::{
        format_skill_scope, provider_skill_slash_menu_items, ComposerMenuItemKind,
    };

    let skills = vec![
        provider_skill_fixture(
            "swiftui-liquid-glass",
            Some("Audit SwiftUI checks and platform UI behavior."),
            "/Users/tester/.codex/skills/swiftui-liquid-glass/SKILL.md",
            Some("user"),
            Some("SwiftUI Liquid Glass"),
            Some("Build SwiftUI Liquid Glass features"),
        ),
        provider_skill_fixture(
            "check-code",
            Some("Review recent code changes to find bugs and risks."),
            "/Users/tester/.codex/skills/check-code/SKILL.md",
            Some("user"),
            Some("Check Code"),
            Some("Review code changes for bugs and refactor ideas"),
        ),
        provider_skill_fixture(
            "stripe-integration",
            Some("Implement Stripe checkout, subscriptions, and webhooks."),
            "/Users/tester/.codex/skills/stripe-integration/SKILL.md",
            Some("user"),
            Some("Stripe Integration"),
            Some("Implement Stripe checkout"),
        ),
        provider_skill_fixture(
            "name-prospector",
            Some("Generate names and map similar-name competitors."),
            "/Users/tester/.codex/skills/name-prospector/SKILL.md",
            Some("user"),
            Some("Name Prospector"),
            Some("Generate names and check domains"),
        ),
    ];
    let ranked = provider_skill_slash_menu_items("codex", &skills, "check");
    let ids: Vec<&str> = ranked.iter().map(|item| item.id.as_str()).collect();
    assert_eq!(
        ids,
        vec![
            "skill:/Users/tester/.codex/skills/check-code/SKILL.md",
            "skill:/Users/tester/.codex/skills/swiftui-liquid-glass/SKILL.md",
            "skill:/Users/tester/.codex/skills/stripe-integration/SKILL.md",
            "skill:/Users/tester/.codex/skills/name-prospector/SKILL.md",
        ]
    );
    assert_eq!(ranked[0].label, "Check Code");
    assert_eq!(ranked[0].description, "Review code changes for bugs and refactor ideas");
    assert_eq!(ranked[0].insert, "/check-code");
    assert_eq!(ranked[0].trailing, "User");
    assert_eq!(ranked[0].kind, ComposerMenuItemKind::Skill);

    let compact = provider_skill_slash_menu_items("codex", &skills, "checkcode");
    assert_eq!(
        compact.iter().map(|item| item.id.as_str()).collect::<Vec<_>>(),
        vec!["skill:/Users/tester/.codex/skills/check-code/SKILL.md"]
    );

    let namespaced = vec![
        provider_skill_fixture(
            "workflow-kit:feature-delivery",
            Some("Deliver a feature from planning through review."),
            "/Users/tester/.claude/plugins/cache/skill-forge/workflow-kit/1.21.0/skills/feature-delivery/SKILL.md",
            Some("claude"),
            None,
            None,
        ),
        provider_skill_fixture(
            "check-code",
            None,
            "/skills/check-code/SKILL.md",
            None,
            None,
            None,
        ),
    ];
    let found = provider_skill_slash_menu_items("claudeAgent", &namespaced, "feature-delivery");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].label, "workflow-kit:feature-delivery");
    assert_eq!(
        found[0].description,
        "Deliver a feature from planning through review."
    );
    assert_eq!(found[0].trailing, "Claude");

    let fallback = provider_skill_slash_menu_items("codex", &namespaced, "");
    assert_eq!(fallback.len(), 2);
    assert_eq!(fallback[1].label, "check-code");
    assert_eq!(fallback[1].description, "/skills/check-code/SKILL.md");
    assert_eq!(fallback[1].trailing, "Personal");
    assert_eq!(fallback[1].insert, "/check-code");

    let pi = provider_skill_slash_menu_items("pi", &namespaced, "check-code");
    assert_eq!(pi.len(), 1);
    assert_eq!(pi[0].insert, "/skill:check-code");
    assert_eq!(format_skill_scope(None), "Personal");
    assert_eq!(format_skill_scope(Some("   ")), "Personal");
    assert_eq!(format_skill_scope(Some("project")), "Project");
}

#[test]
fn composer_provider_skill_slash_sections_keyboard_select_and_prefix() {
    use crate::composer::{
        active_composer_menu, select_composer_menu_item, ComposerMenuItemKind,
    };

    let mut state = composer_provider_menu_test_state("claudeAgent", "claudeAgent", &["compact"]);
    state.model_skills.insert(
        ("claudeAgent".into(), "claudeAgent".into(), String::new(), String::new()),
        vec![provider_skill_fixture(
            "check-code",
            Some("Review recent code changes."),
            "/skills/check-code/SKILL.md",
            Some("user"),
            Some("Check Code"),
            Some("Review code changes"),
        )],
    );
    state.prompt = rune::TextEdit::new("/");
    state.attachments.push("pasted.png".into());
    let menu = active_composer_menu(&state).expect("slash menu");
    assert_eq!(menu.items.len(), 11, "built-ins, one provider command, one skill");
    assert_eq!(menu.items[10].id, "skill:/skills/check-code/SKILL.md");
    assert_eq!(menu.items[10].kind, ComposerMenuItemKind::Skill);
    assert_eq!(menu.items[10].label, "Check Code");

    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    rt.update(|_s, tx| tx.focus("prompt", true));
    rt.frame(0.0);
    for _ in 0..10 {
        rt.key(rune::KeyEvent { key: rune::Key::Down, mods: rune::Mods::default() });
        rt.frame(0.0);
    }
    assert_eq!(
        rt.state.composer_menu_highlighted_id.as_deref(),
        Some("skill:/skills/check-code/SKILL.md")
    );
    rt.key(rune::KeyEvent { key: rune::Key::Enter, mods: rune::Mods::default() });
    rt.frame(0.0);
    assert_eq!(rt.state.prompt.text, "/check-code ");
    assert_eq!(rt.state.composer_menu_highlighted_id, None);
    assert_eq!(rt.state.attachments, vec!["pasted.png".to_string()]);

    let mut pi_state = composer_provider_menu_test_state("pi", "pi", &[]);
    pi_state.model_skills.insert(
        ("pi".into(), "pi".into(), String::new(), String::new()),
        vec![provider_skill_fixture(
            "planner",
            None,
            "/skills/planner/SKILL.md",
            None,
            None,
            None,
        )],
    );
    pi_state.prompt = rune::TextEdit::new("/");
    let pi_menu = active_composer_menu(&pi_state).expect("pi slash menu");
    assert_eq!(pi_menu.items[9].insert, "/skill:planner");
    assert_eq!(pi_menu.items[9].trailing, "Personal");
    select_composer_menu_item(&mut pi_state, &pi_menu, &pi_menu.items[9]);
    assert_eq!(pi_state.prompt.text, "/skill:planner ");
}

#[test]
fn composer_slash_overlay_renders_and_selects_provider_skill_rows() {
    let mut state = composer_provider_menu_test_state("claudeAgent", "claudeAgent", &[]);
    state.model_skills.insert(
        ("claudeAgent".into(), "claudeAgent".into(), String::new(), String::new()),
        vec![provider_skill_fixture(
            "check-code",
            None,
            "/skills/check-code/SKILL.md",
            Some("claude"),
            Some("Check Code"),
            Some("Review code changes"),
        )],
    );
    state.prompt = rune::TextEdit::new("/");
    let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    assert!(rt.presented("slash-popover").is_some());
    assert!(rt.presented("slash-skills-hdr").is_some());
    assert!(rt.presented("slash-skills-sep").is_some());
    let skill_row = rt
        .presented("slash-cmd-9")
        .expect("provider skill row")
        .0;
    let x = skill_row[0] + skill_row[2] * 0.5;
    let y = skill_row[1] + skill_row[3] * 0.5;
    rt.pointer_move(x, y);
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(0.0);
    assert_eq!(rt.state.prompt.text, "/check-code ");
    assert_eq!(rt.state.composer_menu_highlighted_id, None);
}

#[test]
fn provider_skill_bridge_parses_descriptors_and_gates_refresh() {
    let parsed = crate::bridge::parse_provider_skills(&json!({
        "skills": [
            {
                "name": " check-code ",
                "description": " Review code ",
                "path": " /skills/check-code/SKILL.md ",
                "enabled": true,
                "scope": " user ",
                "interface": {
                    "displayName": " Check Code ",
                    "shortDescription": " Review changes "
                }
            },
            { "name": "", "path": "/invalid/SKILL.md" },
            { "name": "missing-path" }
        ]
    }));
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].name, "check-code");
    assert_eq!(parsed[0].description.as_deref(), Some("Review code"));
    assert_eq!(parsed[0].path, "/skills/check-code/SKILL.md");
    assert!(parsed[0].enabled);
    assert_eq!(parsed[0].scope.as_deref(), Some("user"));
    assert_eq!(parsed[0].display_name.as_deref(), Some("Check Code"));
    assert_eq!(parsed[0].short_description.as_deref(), Some("Review changes"));

    let mut state = composer_menu_test_state();
    assert!(crate::bridge::provider_skills_need_fetch(
        &state,
        "claudeAgent",
        "claudeAgent"
    ));
    let key = (
        "claudeAgent".to_string(),
        "claudeAgent".to_string(),
        crate::bridge::provider_skill_discovery_cwd(&state).unwrap_or_default(),
        crate::bridge::provider_skill_agent_dir(&state, "claudeAgent").unwrap_or_default(),
    );
    state.model_skills_pending.insert(key.clone());
    assert!(!crate::bridge::provider_skills_need_fetch(
        &state,
        "claudeAgent",
        "claudeAgent"
    ));
    state.model_skills_pending.remove(&key);
    state
        .model_skills_fetched_at
        .insert(key, std::time::Instant::now());
    assert!(!crate::bridge::provider_skills_need_fetch(
        &state,
        "claudeAgent",
        "claudeAgent"
    ));
}

#[test]
fn provider_skill_discovery_cwd_uses_thread_project_then_server_cwd_only() {
    let mut state = composer_menu_test_state();
    state.projects = vec![
        crate::state::ProjectRow {
            id: "p1".into(),
            root: "/project-one".into(),
            kind: "project".into(),
            ..Default::default()
        },
        crate::state::ProjectRow {
            id: "p2".into(),
            root: "/project-two".into(),
            kind: "project".into(),
            ..Default::default()
        },
    ];
    state.plugin_server_cwd = "/plugin-cwd".into();
    state.server_cwd = "/server-cwd".into();

    assert_eq!(
        crate::bridge::provider_skill_discovery_cwd(&state),
        Some("/server-cwd".into()),
        "no active thread project must fall through to server cwd, not arbitrary projects"
    );

    state.selected_thread = Some("t1".into());
    state.threads.push(crate::state::ThreadRow {
        id: "t1".into(),
        project_id: "p2".into(),
        ..Default::default()
    });
    assert_eq!(
        crate::bridge::provider_skill_discovery_cwd(&state),
        Some("/project-two".into())
    );

    state.threads[0].worktree_path = "/worktree".into();
    assert_eq!(
        crate::bridge::provider_skill_discovery_cwd(&state),
        Some("/worktree".into())
    );

    state.selected_thread = Some("missing".into());
    assert_eq!(
        crate::bridge::provider_skill_discovery_cwd(&state),
        Some("/server-cwd".into())
    );

    state.server_cwd.clear();
    assert_eq!(crate::bridge::provider_skill_discovery_cwd(&state), None);
}

#[test]
fn provider_skill_discovery_gates_triggers_capabilities_and_pi_omp() {
    let key_for = |provider: &str, instance: &str, cwd: &str, agent_dir: &str| {
        (
            instance.to_string(),
            provider.to_string(),
            cwd.to_string(),
            agent_dir.to_string(),
        )
    };

    let mut idle = composer_provider_menu_test_state("codex", "codex", &[]);
    idle.server_cwd = "/repo".into();
    crate::bridge::queue_provider_skills_fetch(&mut idle, "codex", "codex");
    assert!(idle
        .model_skills_pending
        .is_empty(), "plain prompt without a slash/skill trigger must not fetch");

    let mut slash = composer_provider_menu_test_state("codex", "codex", &[]);
    slash.server_cwd = "/repo".into();
    slash.prompt = rune::TextEdit::new("/co");
    crate::bridge::queue_provider_skills_fetch(&mut slash, "codex", "codex");
    assert!(slash
        .model_skills_pending
        .contains(&key_for("codex", "codex", "/repo", "")));

    let mut skill_trigger = composer_provider_menu_test_state("codex", "codex", &[]);
    skill_trigger.server_cwd = "/repo".into();
    skill_trigger.prompt = rune::TextEdit::new("Use $check");
    crate::bridge::queue_provider_skills_fetch(&mut skill_trigger, "codex", "codex");
    assert!(skill_trigger
        .model_skills_pending
        .contains(&key_for("codex", "codex", "/repo", "")));

    let mut slash_model = composer_provider_menu_test_state("codex", "codex", &[]);
    slash_model.server_cwd = "/repo".into();
    slash_model.prompt = rune::TextEdit::new("/model");
    crate::bridge::queue_provider_skills_fetch(&mut slash_model, "codex", "codex");
    assert!(
        slash_model.model_skills_pending.is_empty(),
        "upstream `/model` is slash-model, not slash-command"
    );

    let mut disabled = composer_provider_menu_test_state("codex", "codex", &[]);
    disabled.server_cwd = "/repo".into();
    disabled.prompt = rune::TextEdit::new("/co");
    if let Some(account) = disabled
        .provider_account_options
        .iter_mut()
        .find(|account| account.provider == "codex" && account.instance_id == "codex")
    {
        account.enabled = false;
    }
    crate::bridge::queue_provider_skills_fetch(&mut disabled, "codex", "codex");
    assert!(
        disabled.model_skills_pending.is_empty(),
        "disabled provider instance reports supportsSkillDiscovery=false"
    );

    let mut pi = composer_provider_menu_test_state("pi", "pi", &[]);
    pi.server_cwd = "/repo".into();
    crate::bridge::queue_provider_skills_fetch(&mut pi, "pi", "pi");
    assert!(
        pi.model_skills_pending
            .contains(&key_for("pi", "pi", "/repo", "")),
        "Pi fetches eagerly without a composer trigger"
    );

    let mut omp = composer_provider_menu_test_state("omp", "omp", &[]);
    omp.server_cwd = "/repo".into();
    crate::bridge::queue_provider_skills_fetch(&mut omp, "omp", "omp");
    assert!(
        omp.model_skills_pending
            .contains(&key_for("omp", "omp", "/repo", "")),
        "OMP fetches eagerly without a composer trigger"
    );

    let mut pi_disabled = composer_provider_menu_test_state("pi", "pi", &[]);
    pi_disabled.server_cwd = "/repo".into();
    if let Some(account) = pi_disabled
        .provider_account_options
        .iter_mut()
        .find(|account| account.provider == "pi" && account.instance_id == "pi")
    {
        account.enabled = false;
    }
    crate::bridge::queue_provider_skills_fetch(&mut pi_disabled, "pi", "pi");
    assert!(
        pi_disabled
            .model_skills_pending
            .contains(&key_for("pi", "pi", "/repo", "")),
        "Pi/OMP bypass the capabilities gate upstream"
    );

    let mut no_cwd = composer_provider_menu_test_state("pi", "pi", &[]);
    crate::bridge::queue_provider_skills_fetch(&mut no_cwd, "pi", "pi");
    assert!(
        no_cwd.model_skills_pending.is_empty(),
        "discovery is disabled when no cwd resolves"
    );
}

#[test]
fn provider_skill_discovery_refreshes_after_30s_and_keys_agent_dir() {
    let mut state = composer_provider_menu_test_state("pi", "pi", &[]);
    state.server_cwd = "/repo".into();
    state.pi_agent_dir = " /profiles/pi ".into();
    let key = (
        "pi".to_string(),
        "pi".to_string(),
        "/repo".to_string(),
        "/profiles/pi".to_string(),
    );

    crate::bridge::queue_provider_skills_fetch(&mut state, "pi", "pi");
    assert!(state.model_skills_pending.contains(&key));

    state.model_skills_pending.remove(&key);
    state
        .model_skills_fetched_at
        .insert(key.clone(), std::time::Instant::now());
    crate::bridge::queue_provider_skills_fetch(&mut state, "pi", "pi");
    assert!(!state.model_skills_pending.contains(&key));

    state.model_skills_fetched_at.insert(
        key.clone(),
        std::time::Instant::now() - std::time::Duration::from_secs(31),
    );
    crate::bridge::queue_provider_skills_fetch(&mut state, "pi", "pi");
    assert!(state.model_skills_pending.contains(&key));
}

#[test]
fn provider_skill_request_payload_carries_supported_context_fields() {
    let codex = crate::bridge::provider_skills_request_payload(
        "codex",
        "codex",
        "/repo",
        Some("thread-1"),
        None,
    );
    assert_eq!(
        codex,
        json!({
            "provider": "codex",
            "cwd": "/repo",
            "instanceId": "codex",
            "threadId": "thread-1",
        })
    );
    assert!(codex.get("agentDir").is_none());

    let pi = crate::bridge::provider_skills_request_payload(
        "pi",
        "pi_work",
        "/repo",
        Some("   "),
        Some(" /profiles/pi "),
    );
    assert_eq!(
        pi,
        json!({
            "provider": "pi",
            "cwd": "/repo",
            "instanceId": "pi_work",
            "agentDir": "/profiles/pi",
        })
    );
    assert!(pi.get("threadId").is_none());

    let mut state = composer_menu_test_state();
    state.pi_agent_dir = " /profiles/pi ".into();
    state.omp_agent_dir = "/profiles/omp".into();
    assert_eq!(
        crate::bridge::provider_skill_agent_dir(&state, "pi").as_deref(),
        Some("/profiles/pi")
    );
    assert_eq!(
        crate::bridge::provider_skill_agent_dir(&state, "omp").as_deref(),
        Some("/profiles/omp")
    );
    assert_eq!(
        crate::bridge::provider_skill_agent_dir(&state, "codex"),
        None
    );
}

#[test]
fn composer_skill_discovery_trigger_matches_upstream_lanes() {
    use crate::composer::{active_skill_query, composer_skill_discovery_triggered};

    assert_eq!(active_skill_query("Use $che"), Some("che"));
    assert_eq!(active_skill_query("$"), Some(""));
    assert_eq!(active_skill_query("Use $che "), None);
    assert_eq!(active_skill_query("foo$bar"), None);

    for prompt in ["/", "/co", "Use /co", "/refactor-code /ui", "/modelx"] {
        assert!(
            composer_skill_discovery_triggered(prompt),
            "{prompt:?} is a slash-command trigger"
        );
    }
    for prompt in [
        "",
        "hello",
        "/model",
        "/model ",
        "/model\n",
        "/foo/bar",
        "foo/bar",
        "Use $che ",
    ] {
        assert!(
            !composer_skill_discovery_triggered(prompt),
            "{prompt:?} must not enable skill discovery"
        );
    }
    assert!(composer_skill_discovery_triggered("Use $che"));
}
