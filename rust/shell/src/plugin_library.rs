use crate::{Color, El, Kit, ShellState, col, el, provider_glyph, row, state, text, type_};

pub(super) fn plugin_library_preferred_provider(s: &ShellState) -> String {
    let active_thread = s
        .selected_thread
        .as_deref()
        .and_then(|thread_id| s.threads.iter().find(|thread| thread.id == thread_id));
    if let Some(provider) = active_thread
        .and_then(|thread| thread.model_selection.get("provider"))
        .and_then(serde_json::Value::as_str)
        .filter(|provider| !provider.is_empty())
    {
        return provider.to_string();
    }
    let active_project = active_thread
        .and_then(|thread| {
            s.projects
                .iter()
                .find(|project| project.id == thread.project_id)
        })
        .or_else(|| s.projects.first());
    active_project
        .and_then(|project| project.default_model_selection.get("provider"))
        .and_then(serde_json::Value::as_str)
        .filter(|provider| !provider.is_empty())
        .unwrap_or("codex")
        .to_string()
}

fn plugin_library_provider_label(provider: &str) -> &'static str {
    match provider {
        "codex" => "Codex",
        "claudeAgent" => "Claude",
        "cursor" => "Cursor",
        "antigravity" => "Antigravity",
        "grok" => "Grok",
        "droid" => "Droid",
        "opencode" => "OpenCode",
        "pi" => "Pi",
        "devin" => "Devin",
        "omp" => "Oh My Pi",
        _ => "Provider",
    }
}

fn plugin_library_provider_order() -> [&'static str; 10] {
    ["codex", "claudeAgent", "cursor", "antigravity", "grok", "droid", "opencode", "pi", "devin", "omp"]
}

fn plugin_library_provider_icon(provider: &str) -> &'static rune::Icon {
    if provider == "codex" {
        return &crate::central_icons::CI_HAMMER;
    }
    provider_glyph(match provider { "claudeAgent" => "claude", other => other })
}

fn plugin_library_capability<'a>(s: &'a ShellState, provider: &str) -> Option<&'a state::ProviderCapabilityRow> {
    s.plugin_capabilities.iter().find(|row| row.provider == provider)
}

fn plugin_library_supports(s: &ShellState, provider: &str, tab: &str) -> bool {
    plugin_library_capability(s, provider)
        .map(|row| if tab == "plugins" { row.plugins } else { row.skills })
        .unwrap_or(false)
}

fn plugin_library_effective_provider(s: &ShellState) -> String {
    let selected = s.plugins_provider_filter.as_str();
    let selected_enabled = !s.disabled_providers.iter().any(|disabled| disabled == selected);
    if selected_enabled && plugin_library_supports(s, selected, &s.plugins_tab) {
        return selected.to_string();
    }
    let enabled_order: Vec<&str> = plugin_library_provider_order()
        .iter()
        .copied()
        .filter(|provider| !s.disabled_providers.iter().any(|disabled| disabled == provider))
        .collect();
    let fallback_order: Vec<String> = if s.plugins_tab == "skills" {
        let preferred = plugin_library_preferred_provider(s);
        let mut order = Vec::new();
        if !s.disabled_providers.iter().any(|disabled| disabled == &preferred) {
            order.push(preferred.clone());
        }
        order.extend(
            enabled_order
                .iter()
                .filter(|provider| **provider != preferred)
                .map(|provider| (*provider).to_string()),
        );
        order
    } else {
        enabled_order.iter().map(|provider| (*provider).to_string()).collect()
    };
    fallback_order
        .iter()
        .find(|provider| plugin_library_supports(s, provider, &s.plugins_tab))
        .cloned()
        .or_else(|| fallback_order.first().cloned())
        .unwrap_or_else(|| selected.to_string())
}

pub(super) fn plugin_library_normalize_text(value: &str) -> String {
    let mut out = String::new();
    let mut pending_space = false;
    for ch in value.chars() {
        if matches!(ch, ':' | '/' | '_' | '-') || ch.is_whitespace() {
            pending_space = !out.is_empty();
            continue;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        out.extend(ch.to_lowercase());
    }
    out
}

fn plugin_library_compact_text(value: &str) -> String {
    value.chars().filter(|ch| !ch.is_whitespace()).collect()
}

fn plugin_library_subsequence_score(value: &str, query: &str) -> Option<usize> {
    if query.is_empty() {
        return Some(0);
    }
    let value_chars: Vec<char> = value.chars().collect();
    let query_chars: Vec<char> = query.chars().collect();
    let mut query_index = 0usize;
    let mut first_match_index = None;
    let mut previous_match_index = None;
    let mut gap_penalty = 0usize;

    for (value_index, ch) in value_chars.iter().enumerate() {
        if *ch != query_chars[query_index] {
            continue;
        }
        if first_match_index.is_none() {
            first_match_index = Some(value_index);
        }
        if let Some(previous) = previous_match_index {
            gap_penalty += value_index - previous - 1;
        }
        previous_match_index = Some(value_index);
        query_index += 1;
        if query_index == query_chars.len() {
            let length_penalty = (value_chars.len() - query_chars.len()).min(64);
            return Some(first_match_index? * 2 + gap_penalty * 4 + length_penalty);
        }
    }
    None
}

fn plugin_library_token_coverage_score(value: &str, query: &str) -> Option<usize> {
    let tokens: Vec<&str> = query.split(' ').filter(|token| !token.is_empty()).collect();
    if tokens.len() <= 1 {
        return None;
    }
    let mut offset = 0usize;
    let mut total_distance = 0usize;
    for token in tokens {
        let index = value.get(offset..)?.find(token).map(|position| position + offset)?;
        total_distance += index - offset;
        offset = index + token.len();
    }
    Some(total_distance)
}

fn plugin_library_text_score(value: &str, query: &str, allow_fuzzy: bool) -> Option<usize> {
    if query.is_empty() {
        return Some(0);
    }
    if value.is_empty() {
        return None;
    }
    let compact_value = plugin_library_compact_text(value);
    let compact_query = plugin_library_compact_text(query);
    if value == query || compact_value == compact_query {
        return Some(0);
    }
    if value.starts_with(query) || compact_value.starts_with(&compact_query) {
        return Some(10);
    }
    let words: Vec<&str> = value.split(' ').filter(|word| !word.is_empty()).collect();
    if let Some(index) = words.iter().position(|word| word.starts_with(query)) {
        return Some(20 + index);
    }
    if let Some(index) = value.find(&format!(" {query}")) {
        return Some(30 + index);
    }
    if let Some(index) = value.find(query) {
        return Some(40 + index);
    }
    if let Some(score) = plugin_library_token_coverage_score(value, query) {
        return Some(80 + score);
    }
    if !allow_fuzzy {
        return None;
    }
    plugin_library_subsequence_score(&compact_value, &compact_query).map(|score| 120 + score)
}

fn plugin_library_search_score(normalized_query: &str, fields: &[(&str, usize)]) -> Option<usize> {
    if normalized_query.is_empty() {
        return Some(0);
    }
    let mut best_score = None;
    for (value, weight) in fields {
        let normalized_value = plugin_library_normalize_text(value);
        let Some(score) = plugin_library_text_score(&normalized_value, normalized_query, *weight == 0) else {
            continue;
        };
        let weighted = weight + score;
        if best_score.is_none_or(|best| weighted < best) {
            best_score = Some(weighted);
        }
    }
    best_score
}

pub(super) fn plugin_library_ranked<'a, T>(
    items: &'a [T],
    normalized_query: &str,
    fields_for_item: impl Fn(&T) -> Vec<(&str, usize)>,
) -> Vec<&'a T> {
    let mut ranked: Vec<(usize, usize, &T)> = items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            plugin_library_search_score(normalized_query, &fields_for_item(item))
                .map(|score| (score, index, item))
        })
        .collect();
    ranked.sort_by(|left, right| left.0.cmp(&right.0).then(left.1.cmp(&right.1)));
    ranked.into_iter().map(|(_, _, item)| item).collect()
}

fn plugin_library_name_hue(name: &str) -> f32 {
    let mut hash = 0i32;
    for unit in name.encode_utf16() {
        hash = hash
            .wrapping_shl(5)
            .wrapping_sub(hash)
            .wrapping_add(unit as i32);
    }
    (hash.unsigned_abs() % 360) as f32
}

fn plugin_library_hsl(hue: f32, saturation: f32, lightness: f32) -> Color {
    let chroma = (1.0 - (2.0 * lightness - 1.0).abs()) * saturation;
    let hue_segment = hue / 60.0;
    let x = chroma * (1.0 - ((hue_segment % 2.0) - 1.0).abs());
    let (red, green, blue) = if hue_segment < 1.0 {
        (chroma, x, 0.0)
    } else if hue_segment < 2.0 {
        (x, chroma, 0.0)
    } else if hue_segment < 3.0 {
        (0.0, chroma, x)
    } else if hue_segment < 4.0 {
        (0.0, x, chroma)
    } else if hue_segment < 5.0 {
        (x, 0.0, chroma)
    } else {
        (chroma, 0.0, x)
    };
    let offset = lightness - chroma / 2.0;
    let to_byte = |value: f32| ((value + offset) * 255.0).round().clamp(0.0, 255.0) as u8;
    rune::color::hex(&format!("#{:02x}{:02x}{:02x}", to_byte(red), to_byte(green), to_byte(blue)))
        .unwrap_or(Color::TRANSPARENT)
}

fn plugin_library_brand_key(value: &str) -> String {
    value.chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .flat_map(|ch| ch.to_lowercase())
        .collect()
}

pub(crate) fn plugin_library_section_title(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() { "Unknown".to_string() } else { trimmed.to_string() }
}

fn plugin_library_paper_pixels() -> &'static rune::Pixels {
    use std::sync::OnceLock;
    static PIXELS: OnceLock<rune::Pixels> = OnceLock::new();
    PIXELS.get_or_init(|| {
        let (w, h, rgba) = rune_image::png_rgba_bytes(include_bytes!("../assets/brand-paper.png"))
            .expect("paper brand png");
        rune::Pixels::from_rgba(w, h, rgba)
    })
}

fn plugin_library_brand_tile(key: String, accent: &str, k: &Kit) -> El {
    let mut tile = el().key(key)
        .size(44.0, 44.0)
        .radius(14.0)
        .center()
        .fill(k.c.bg_base)
        .border(1.0, k.c.border_base);
    if !accent.is_empty() {
        tile = tile.box_shadow(rune::Shadow {
            spread: 0.5,
            color: crate::theme::c(accent).alpha(0x25 as f32 / 255.0),
            ..rune::Shadow::default()
        });
    }
    tile
}

fn plugin_library_plugin_glyph(key: String, row: &state::PluginCatalogRow, seed: &str, k: &Kit) -> El {
    if !row.logo.is_empty() && !row.logo_failed {
        let mut artwork = el().key(format!("{key}-logo-artwork")).size(24.0, 24.0);
        if let Some(pixels) = &row.logo_pixels {
            artwork = artwork.pixels_fit(pixels, rune::SurfaceFit::Fit);
        }
        return plugin_library_brand_tile(key, &row.brand_color, k)
            .child(artwork)
            .into();
    }
    for candidate in [&row.composer_icon, &row.display_name, &row.name] {
        let brand_key = plugin_library_brand_key(candidate);
        if brand_key.is_empty() {
            continue;
        }
        if brand_key == "paper" {
            return plugin_library_brand_tile(key.clone(), &row.brand_color, k)
                .child(
                    el().key(format!("{key}-paper-artwork"))
                        .size(20.0, 20.0)
                        .pixels_fit(plugin_library_paper_pixels(), rune::SurfaceFit::Fit),
                )
                .into();
        }
        if let Some((icon, hex)) = crate::brand_icons::named(&brand_key) {
            let ink = if crate::brand_icons::readable(hex) { crate::theme::c(hex) } else { k.c.text_base };
            return plugin_library_brand_tile(key, &row.brand_color, k)
                .child(rune::icon(icon, 20.0).color(ink))
                .into();
        }
    }
    plugin_library_glyph_accent(key, &crate::central_icons::CI_PUZZLE, seed, &row.brand_color)
}

static PLUGIN_LIBRARY_ALERT_CIRCLE: rune::Icon = rune::Icon {
    name: "plugin-library-alert-circle",
    view: 24.0,
    body: r#"<g fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="9"/><path d="M12 8v4"/><path d="M12 16h.01"/></g>"#,
};

static PLUGIN_LIBRARY_LIST_CHECKS: rune::Icon = rune::Icon {
    name: "plugin-library-list-checks",
    view: 24.0,
    body: r#"<g fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M3.5 5.5l1.5 1.5l2.5 -2.5"/><path d="M3.5 11.5l1.5 1.5l2.5 -2.5"/><path d="M3.5 17.5l1.5 1.5l2.5 -2.5"/><path d="M11 6h9"/><path d="M11 12h9"/><path d="M11 18h9"/></g>"#,
};

static PLUGIN_LIBRARY_CHECK: rune::Icon = rune::Icon {
    name: "plugin-library-check",
    view: 24.0,
    body: r#"<g fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M5 12l5 5l10 -10"/></g>"#,
};

fn plugin_library_glyph(key: String, icon: &'static rune::Icon, seed: &str) -> El {
    plugin_library_glyph_accent(key, icon, seed, "")
}

fn plugin_library_glyph_accent(key: String, icon: &'static rune::Icon, seed: &str, accent: &str) -> El {
    let hue = plugin_library_name_hue(seed);
    let (start, end, ring) = if accent.is_empty() {
        (
            plugin_library_hsl(hue, 0.55, 0.30),
            plugin_library_hsl(hue, 0.45, 0.18),
            plugin_library_hsl(hue, 0.40, 0.30).alpha(0.35),
        )
    } else {
        let accent_color = crate::theme::c(accent);
        (
            accent_color.alpha(0xcc as f32 / 255.0),
            accent_color.alpha(0x77 as f32 / 255.0),
            accent_color.alpha(0x35 as f32 / 255.0),
        )
    };
    el().key(key)
        .size(44.0, 44.0)
        .radius(14.0)
        .center()
        .linear_gradient(145.0f32.to_radians(), [(0.0, start), (1.0, end)])
        .box_shadow(rune::Shadow {
            spread: 0.5,
            color: ring,
            ..rune::Shadow::default()
        })
        .child(rune::icon(icon, 20.0).color(Color::WHITE.alpha(0.80)))
        .into()
}

fn plugin_library_installed(installed: bool, key: String, k: &Kit) -> El {
    if !installed {
        return el().key(key).w(0.0).into();
    }
    el().key(key)
        .size(28.0, 28.0)
        .radius(8.0)
        .center()
        .border(1.0, k.c.text_base.alpha(0.06))
        .child(rune::icon(&PLUGIN_LIBRARY_CHECK, 14.0).color(k.c.text_base.alpha(0.45)))
        .into()
}

fn plugin_library_skeleton_row(key: String) -> El {
    let transparent = Color::WHITE.alpha(0.0);
    let highlight = Color::WHITE.alpha(0.04);
    let sweep = rune::LoopSpec::slide(2.0, [-1.0, 0.0], [4.0, 0.0]).easing(rune::Easing::LINEAR);
    el().key(key.clone())
        .w_full()
        .h(68.0)
        .radius(12.0)
        .fill(Color::WHITE.alpha(0.04))
        .clip_rounded(12.0)
        .child(
            el().key(format!("{key}-highlight"))
                .w_frac(0.25)
                .h_full()
                .linear_gradient(
                    120.0f32.to_radians(),
                    [
                        (0.0, transparent),
                        (0.4, transparent),
                        (0.5, highlight),
                        (0.6, transparent),
                        (1.0, transparent),
                    ],
                )
                .looping(sweep),
        )
        .into()
}

fn plugin_library_empty(title: &str, description: &str, k: &Kit) -> El {
    col().key(format!("plugin-empty-{title}"))
        .w_full()
        .min_h(160.0)
        .center()
        .radius(12.0)
        .border(1.0, k.c.border_base)
        .border_dash(4.0, 3.0)
        .fill(k.c.bg_base.alpha(0.40))
        .px(20.0)
        .py(24.0)
        .child(
            col().key(format!("plugin-empty-copy-{title}"))
                .w_full()
                .max_w(384.0)
                .items_center()
                .gap(4.0)
                .child(text(title.to_string()).font(rune::TextStyle::new(14.0, 500.0).lh(19.25)).color(k.c.text_base))
                .child(text(description.to_string()).font(rune::TextStyle::new(13.0, 400.0).lh(17.875)).color(k.c.text_muted).wrap()),
        )
        .into()
}

fn plugin_library_row(key: String, title: String, description: String, glyph: El, installed: bool, k: &Kit) -> El {
    row().key(key.clone())
        .w_full()
        .min_h(68.0)
        .px(12.0)
        .py(12.0)
        .gap(12.0)
        .items_center()
        .radius(12.0)
        .hover_fill(k.c.layer_01)
        .child(glyph)
        .child(
            col().key(format!("{key}-copy"))
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(text(title).font(rune::TextStyle::new(14.0, 600.0).lh(19.25)).color(k.c.text_base).truncate())
                .child(text(description).font(rune::TextStyle::new(13.0, 400.0).lh(17.875)).color(k.c.text_muted).truncate()),
        )
        .child(plugin_library_installed(installed, format!("{key}-installed"), k))
        .into()
}

pub(super) fn plugins_surface(s: &ShellState, k: &Kit, win_w: f32) -> El {
    let query = if s.plugins_tab == "plugins" {
        plugin_library_normalize_text(&s.plugins_search_input.text)
    } else {
        plugin_library_normalize_text(&s.skills_search_input.text)
    };
    let effective_provider = plugin_library_effective_provider(s);
    let provider_label = plugin_library_provider_label(&effective_provider);
    let supported = s.plugins_tab == "mods"
        || plugin_library_supports(s, &effective_provider, &s.plugins_tab);
    let any_enabled_provider = plugin_library_provider_order()
        .iter()
        .any(|provider| !s.disabled_providers.iter().any(|disabled| disabled == provider));

    let mut tabs = row().key("plugins-tabs").gap(12.0).items_center();
    for (tab_id, tab_label) in [("plugins", "Plugins"), ("skills", "Skills"), ("mods", "Mods")] {
        let active = s.plugins_tab == tab_id;
        let tab_value = tab_id.to_string();
        tabs = tabs.child(
            col().key(format!("plugins-tab-{tab_id}"))
                .role("button")
                .label(tab_label)
                .checked(active)
                .h(40.0)
                .px(4.0)
                .justify_center()
                .child(
                    text(tab_label)
                        .font(rune::TextStyle::new(14.0, 500.0))
                        .color(if active { k.c.text_base } else { k.c.text_muted }),
                )
                .child(el().key(format!("plugins-tab-line-{tab_id}")).h(2.0).w_full().fill(if active { k.c.text_base } else { Color::TRANSPARENT }))
                .on_press(move |s: &mut ShellState| {
                    if s.plugins_tab != tab_value {
                        s.plugins_tab = tab_value.clone();
                        crate::commands::send(crate::commands::ShellCommand::FetchPluginLibrary);
                    }
                }),
        );
    }

    let mut provider_pills = row().key("plugins-provider-pills")
        .gap(2.0)
        .items_center()
        .px(2.0)
        .py(2.0)
        .radius(9999.0)
        .fill(k.c.bg_base.alpha(0.60))
        .border(1.0, k.c.border_base);
    for provider in plugin_library_provider_order() {
        if s.disabled_providers.iter().any(|p| p == provider) {
            continue;
        }
        let capability = plugin_library_capability(s, provider);
        let disabled = capability.map(|row| !row.plugins && !row.skills).unwrap_or(true);
        let active = effective_provider == provider;
        let hovered = s.plugin_provider_hover == provider;
        let ink = if active {
            k.c.bg_base
        } else if disabled {
            k.c.text_faint
        } else if hovered {
            k.c.text_base
        } else {
            k.c.text_muted
        };
        let provider_value = provider.to_string();
        let label = plugin_library_provider_label(provider);
        let mut pill = row().key(format!("plugin-provider-{provider}"))
            .role("button")
            .label(label)
            .checked(active)
            .h(28.0)
            .px(10.0)
            .gap(6.0)
            .items_center()
            .radius(9999.0)
            .disabled(disabled)
            .opacity(if disabled { 0.35 } else { 1.0 })
            .fill(if active { k.c.text_base } else { Color::TRANSPARENT })
            .child(rune::icon(plugin_library_provider_icon(provider), 14.0).color(ink))
            .child(text(label).font(type_::label_medium()).color(ink));
        if active {
            pill = pill.shadow(1.0, 2.0, Color::BLACK.alpha(0.05));
        }
        if !disabled {
            let hover_provider = provider_value.clone();
            pill = pill
                .hover_fill(if active { k.c.text_base } else { k.c.layer_02 })
                .on_hover_change(move |s: &mut ShellState, inside, _tx| {
                    if inside {
                        s.plugin_provider_hover = hover_provider.clone();
                    } else if s.plugin_provider_hover == hover_provider {
                        s.plugin_provider_hover.clear();
                    }
                })
                .on_press(move |s: &mut ShellState| {
                    s.plugins_provider_filter = provider_value.clone();
                    if let Some(cap) = plugin_library_capability(s, &provider_value) {
                        if s.plugins_tab == "plugins" && !cap.plugins && cap.skills {
                            s.plugins_tab = "skills".into();
                        } else if s.plugins_tab == "skills" && !cap.skills && cap.plugins {
                            s.plugins_tab = "plugins".into();
                        }
                    }
                    crate::commands::send(crate::commands::ShellCommand::FetchPluginLibrary);
                });
        }
        provider_pills = provider_pills.child(pill);
    }

    let header = row().key("plugins-topbar")
        .w_full()
        .px(if win_w < 640.0 { 16.0 } else { 24.0 })
        .gap(12.0)
        .items_center()
        .border_sides([0.0, 0.0, 0.0, 1.0], k.c.border_base)
        .child(tabs)
        .child(
            el().key("plugins-provider-scroll")
                .grow(1.0)
                .min_w(0.0)
                .scroll_x()
                .child(
                    row().key("plugins-provider-scroll-content")
                        .w_full()
                        .child(el().key("plugins-topbar-spacer").grow(1.0))
                        .child(provider_pills),
                ),
        );

    let provider_in_enabled_order = plugin_library_provider_order()
        .iter()
        .any(|provider| *provider == effective_provider)
        && !s.disabled_providers.iter().any(|provider| provider == &effective_provider);
    let hero = row().key("plugins-hero")
        .w_full()
        .py(40.0)
        .justify_center()
        .child(
            text(if provider_in_enabled_order { format!("Make {provider_label} work your way") } else { "Plugins and skills".to_string() })
                .font(rune::TextStyle::new(28.0, 600.0))
                .color(k.c.text_base),
        );

    let search_focus_key = if s.plugins_tab == "plugins" { "plugins-search-input" } else { "skills-search-input" };
    let search_focused = if s.plugins_tab == "plugins" {
        s.plugins_search_input.focused
    } else {
        s.skills_search_input.focused
    };
    let search_input = if s.plugins_tab == "plugins" {
        rune::text_input(&s.plugins_search_input, type_::body())
            .key("plugins-search-input")
            .label("Search plugins")
            .placeholder("Search plugins", k.c.text_faint)
            .grow(1.0)
            .font(rune::TextStyle::new(13.0, 400.0).lh(17.875))
            .disabled(!any_enabled_provider)
            .on_edit(|s: &mut ShellState| &mut s.plugins_search_input)
    } else {
        rune::text_input(&s.skills_search_input, type_::body())
            .key("skills-search-input")
            .label("Search skills")
            .placeholder("Search skills", k.c.text_faint)
            .grow(1.0)
            .font(rune::TextStyle::new(13.0, 400.0).lh(17.875))
            .disabled(!any_enabled_provider)
            .on_edit(|s: &mut ShellState| &mut s.skills_search_input)
    };
    let search = row().key("plugins-search-center")
        .w_full()
        .px(24.0)
        .justify_center()
        .child(
            row().key("plugins-search-box")
                .w_full()
                .max_w(624.0)
                .min_h(32.0)
                .pl(11.0)
                .items_center()
                .radius(12.0)
                .opacity(if any_enabled_provider { 1.0 } else { 0.64 })
                .fill(k.c.bg_base.alpha(0.70))
                .border(1.0, if search_focused { k.c.text_base.alpha(0.16) } else { k.c.border_base })
                .focus_within_ring(2.0, 0.0, k.c.border_focus)
                .shadow(1.0, 2.0, Color::BLACK.alpha(0.05))
                .on_press_tx(move |_s: &mut ShellState, tx: &mut rune::Tx| {
                    if any_enabled_provider {
                        tx.focus(search_focus_key, false);
                    }
                })
                .child(rune::icon(&rune_theme_opencode::icons::MAGNIFYING_GLASS, 16.0).color(k.c.text_faint))
                .child(
                    el().key("plugins-search-input-padding")
                        .grow(1.0)
                        .px(12.0)
                        .py(6.0)
                        .child(search_input),
                ),
        );

    let has_plugin_warnings = (s.plugins_tab == "skills" && s.plugins_workspace_missing) || !s.plugins_warnings.is_empty();
    let mut warnings = col().key("plugins-warnings").w_full().gap(6.0).px(24.0).pb(16.0).items_center();
    if s.plugins_tab == "skills" && s.plugins_workspace_missing {
        warnings = warnings.child(
            row().key("plugin-warning-workspace")
                .w_full()
                .max_w(624.0)
                .px(12.0)
                .py(10.0)
                .gap(8.0)
                .radius(12.0)
                .fill(crate::theme::c("#f59e0b").alpha(0.06))
                .border(1.0, crate::theme::c("#f59e0b").alpha(0.20))
                .child(rune::icon(&PLUGIN_LIBRARY_ALERT_CIRCLE, 14.0).color(crate::theme::c("#f59e0b")))
                .child(text("Skills need a workspace path. Open a project or thread first.").font(rune::TextStyle::new(13.0, 400.0).lh(17.875)).color(k.c.text_muted).wrap()),
        );
    }
    for (index, warning) in s.plugins_warnings.iter().enumerate() {
        warnings = warnings.child(
            row().key(format!("plugin-warning-{index}"))
                .w_full()
                .max_w(624.0)
                .px(12.0)
                .py(10.0)
                .gap(8.0)
                .radius(12.0)
                .fill(crate::theme::c("#f59e0b").alpha(0.06))
                .border(1.0, crate::theme::c("#f59e0b").alpha(0.20))
                .child(rune::icon(&PLUGIN_LIBRARY_ALERT_CIRCLE, 14.0).color(crate::theme::c("#f59e0b")))
                .child(text(warning.clone()).font(rune::TextStyle::new(13.0, 400.0).lh(17.875)).color(k.c.text_muted).wrap()),
        );
    }

    let mut body = col().key("plugins-body").w_full().px(if win_w < 640.0 { 12.0 } else { 20.0 }).pb(40.0).gap(24.0);
    if s.plugins_tab == "mods" {
        body = body.child(crate::mods_ui::render_mods_catalog(s, k, &query));
    } else if !supported {
        let noun = if s.plugins_tab == "plugins" { "Plugins" } else { "Skills" };
        let (title, description) = if !any_enabled_provider {
            (
                "No enabled providers".to_string(),
                "Enable a provider in Settings → Providers to browse plugins and skills.".to_string(),
            )
        } else {
            (
                format!("{noun} unavailable for {provider_label}"),
                if s.plugins_tab == "plugins" { "This provider does not expose plugin discovery.".to_string() } else { "This provider does not expose skill discovery.".to_string() },
            )
        };
        body = body.child(row().key("plugins-unsupported-center").w_full().justify_center().child(
            el().key("plugins-unsupported-width").w_full().max_w(672.0).child(plugin_library_empty(&title, &description, k)),
        ));
    } else if s.plugins_loading && if s.plugins_tab == "plugins" { s.plugin_rows.is_empty() } else { s.skill_rows.is_empty() } {
        let mut skeletons = col().key("plugin-skeletons").w_full().gap(4.0);
        for index in 0..6 {
            skeletons = skeletons.child(plugin_library_skeleton_row(format!("plugin-skeleton-{index}")));
        }
        body = body.child(skeletons);
    } else if s.plugins_tab == "plugins" {
        let visible: Vec<&state::PluginCatalogRow> = plugin_library_ranked(&s.plugin_rows, &query, |row| vec![
            (row.name.as_str(), 0),
            (row.display_name.as_str(), 0),
            (row.short_description.as_str(), 200),
            (row.category.as_str(), 200),
            (row.developer_name.as_str(), 200),
        ]);
        if visible.is_empty() {
            body = body.child(row().key("plugins-empty-center").w_full().justify_center().child(
                el().key("plugins-empty-width").w_full().max_w(672.0).child(plugin_library_empty(
                    "No installed plugins found",
                    "This view only shows plugins already available in your Codex setup.",
                    k,
                )),
            ));
        } else {
            let mut sections: Vec<String> = Vec::new();
            for row in &visible {
                if !sections.iter().any(|key| key == &row.marketplace_path) {
                    sections.push(row.marketplace_path.clone());
                }
            }
            for marketplace_path in sections {
                let rows: Vec<&state::PluginCatalogRow> = visible.iter().copied().filter(|row| row.marketplace_path == marketplace_path).collect();
                let title = rows.first().map(|row| plugin_library_section_title(&row.marketplace_name)).unwrap_or_else(|| "Unknown".into());
                let mut section = col().key(format!("plugin-section-{marketplace_path}")).w_full();
                section = section.child(text(title).font(rune::TextStyle::new(15.0, 600.0)).color(k.c.text_base).px(12.0).pb(4.0).pt(8.0));
                let columns = if win_w < 640.0 { 1 } else { 2 };
                for pair in rows.chunks(columns) {
                    let mut line = row().key(format!("plugin-section-row-{}", pair[0].id)).w_full();
                    for item in pair {
                        line = line.child(el().key(format!("plugin-cell-{}", item.id)).grow(1.0).min_w(0.0).child(plugin_library_row(
                            format!("plugin-row-{}", item.id),
                            item.display_name.clone(),
                            item.description.clone(),
                            plugin_library_plugin_glyph(format!("plugin-glyph-{}", item.id), item, &item.display_name, k),
                            item.installed,
                            k,
                        )));
                    }
                    if columns == 2 && pair.len() == 1 {
                        line = line.child(el().key(format!("plugin-cell-spacer-{}", pair[0].id)).grow(1.0));
                    }
                    section = section.child(line);
                }
                body = body.child(section);
            }
        }
    } else {
        let visible: Vec<&state::SkillCatalogRow> = plugin_library_ranked(&s.skill_rows, &query, |row| vec![
            (row.name.as_str(), 0),
            (row.display_name.as_str(), 0),
            (row.short_description.as_str(), 200),
            (row.description.as_str(), 200),
            (row.path.as_str(), 400),
        ]);
        if visible.is_empty() {
            body = body.child(row().key("skills-empty-center").w_full().justify_center().child(
                el().key("skills-empty-width").w_full().max_w(672.0).child(plugin_library_empty("No skills found", "No skills match this search.", k)),
            ));
        } else {
            let mut section = col().key("skills-section").w_full();
            section = section.child(text("Skills").font(rune::TextStyle::new(15.0, 600.0)).color(k.c.text_base).px(12.0).pb(4.0).pt(8.0));
            let columns = if win_w < 640.0 { 1 } else { 2 };
            for pair in visible.chunks(columns) {
                let mut line = row().key(format!("skill-section-row-{}", pair[0].path)).w_full();
                for item in pair {
                    line = line.child(el().key(format!("skill-cell-{}", item.path)).grow(1.0).min_w(0.0).child(plugin_library_row(
                        format!("skill-row-{}", item.path),
                        item.display_name.clone(),
                        if item.short_description.is_empty() {
                            if item.description.is_empty() { "No description available".to_string() } else { item.description.clone() }
                        } else {
                            item.short_description.clone()
                        },
                        plugin_library_glyph(format!("skill-glyph-{}", item.path), &PLUGIN_LIBRARY_LIST_CHECKS, &item.display_name),
                        item.enabled,
                        k,
                    )));
                }
                if columns == 2 && pair.len() == 1 {
                    line = line.child(el().key(format!("skill-cell-spacer-{}", pair[0].path)).grow(1.0));
                }
                section = section.child(line);
            }
            body = body.child(section);
        }
    }

    let mut scroll = col().key("plugins-scroll")
        .grow(1.0)
        .min_h(0.0)
        .scroll(rune::ScrollSpec::default())
        .child(hero)
        .child(search)
        .child(el().key("plugins-search-gap").h(24.0));
    if has_plugin_warnings {
        scroll = scroll.child(warnings);
    }
    scroll = scroll.child(body);

    col().key("plugins-surface")
        .grow(1.0)
        .w_full()
        .h_full()
        .fill(k.c.bg_base)
        .child(header)
        .child(scroll)
        .into()
}

#[cfg(test)]
mod plugin_library_cache_tests;
