use crate::commands::{ShellCommand, send};
use crate::{El, Kit, ShellState, col, el, row, state::ProviderAccountOption, text, type_};
use serde_json::{Map, Value};
use std::collections::HashMap;

pub const WINDOWS: [&str; 3] = ["both", "fiveHour", "weekly"];
pub const MAX_ACCOUNTS: usize = 4;
const PROVIDERS: &[&str] = &[
    "codex",
    "claudeAgent",
    "cursor",
    "antigravity",
    "grok",
    "droid",
    "opencode",
    "pi",
    "devin",
];

pub(crate) struct RailUsage {
    pub window: &'static str,
    pub ids: Vec<String>,
    pub snapshots: Value,
    pub loading: bool,
    pub failed: bool,
    pub generation: u64,
    pub online: bool,
    refresh_at: f64,
    hover: Option<(String, f64)>,
}

impl Default for RailUsage {
    fn default() -> Self {
        Self {
            window: "both",
            ids: vec!["codex".into(), "claudeAgent".into()],
            snapshots: Value::Null,
            loading: false,
            failed: false,
            generation: 0,
            online: false,
            refresh_at: 0.,
            hover: None,
        }
    }
}

impl RailUsage {
    pub fn disconnect(&mut self) {
        self.generation += 1;
        self.online = false;
        self.loading = false;
        self.snapshots = Value::Null;
        self.refresh_at = 0.;
        self.hover = None;
    }

    pub fn reset_preferences(&mut self) {
        self.window = "both";
        self.ids = Self::default().ids;
    }

    pub fn load(&mut self, object: &Map<String, Value>, toggles: &HashMap<String, bool>) {
        self.window = WINDOWS
            .into_iter()
            .find(|w| object.get("railUsageWindow").and_then(Value::as_str) == Some(*w))
            .unwrap_or("both");
        self.ids.clear();
        if let Some(saved) = ["railUsageInstanceIds", "railUsageProviders"]
            .iter()
            .find_map(|key| object.get(*key)?.as_array())
        {
            for id in saved.iter().filter_map(Value::as_str) {
                if !self.ids.iter().any(|saved| saved == id) {
                    self.ids.push(id.into());
                }
            }
        } else {
            // Older Rune builds saved one boolean per default provider.
            for &provider in PROVIDERS {
                if toggles.get(&format!("usage-side-{}", icon_name(provider))) == Some(&true) {
                    self.ids.push(provider.into());
                }
            }
        }
    }
}

pub fn icon_name(provider: &str) -> &str {
    if provider == "claudeAgent" {
        "claude"
    } else {
        provider
    }
}

pub fn available(s: &ShellState) -> impl Iterator<Item = &ProviderAccountOption> {
    PROVIDERS.iter().flat_map(move |provider| {
        s.provider_account_options.iter().filter(move |account| {
            account.enabled
                && account.provider == *provider
                && !s.disabled_providers.contains(&account.provider)
        })
    })
}

pub fn selected(s: &ShellState) -> Vec<&ProviderAccountOption> {
    s.rail_usage
        .ids
        .iter()
        .filter_map(|id| available(s).find(|a| a.instance_id == *id))
        .take(MAX_ACCOUNTS)
        .collect()
}

pub fn label(s: &ShellState, account: &ProviderAccountOption) -> String {
    let provider = crate::accounts::provider_display_name(&account.provider);
    if !account.is_default || account.label != provider {
        if account
            .label
            .to_lowercase()
            .contains(&provider.to_lowercase())
        {
            account.label.clone()
        } else {
            format!("{provider} · {}", account.label)
        }
    } else if available(s)
        .filter(|a| a.provider == account.provider)
        .count()
        > 1
    {
        format!("{provider} · Default")
    } else {
        provider.to_owned()
    }
}

pub fn toggle(s: &mut ShellState, id: &str) {
    let active = selected(s);
    if active.iter().any(|a| a.instance_id == id) {
        s.rail_usage.ids.retain(|v| v != id);
    } else if active.len() < MAX_ACCOUNTS && !s.rail_usage.ids.iter().any(|v| v == id) {
        s.rail_usage.ids.push(id.to_owned());
        refresh(s);
    } else {
        return;
    }
    crate::preferences::save_appearance_settings(s);
}

fn limit(row: &Value) -> Option<(&str, u8)> {
    let label = row["label"].as_str().or_else(|| row["window"].as_str())?;
    let label = match label {
        "fiveHour" | "five_hour" | "5h" => "5h",
        "weekly" | "seven_day" | "7d" => "Weekly",
        other => other,
    };
    let remaining = row["remainingPercent"]
        .as_f64()
        .or_else(|| row["usedPercent"].as_f64().map(|used| 100. - used))?;
    Some((label, remaining.clamp(0., 100.).round() as u8))
}

fn select_rows<'a>(rows: &[(&'a str, u8)], window: &str) -> Vec<(&'a str, u8)> {
    let weekly = rows.iter().copied().find(|r| r.0 == "Weekly");
    let short = rows.iter().copied().find(|r| r.0 == "5h");
    let preferred = match window {
        "both" => [weekly, short],
        "weekly" => [weekly.or(short), None],
        _ => [short.or(weekly), None],
    };
    if weekly.is_none() && short.is_none() {
        return rows.first().copied().into_iter().collect();
    }
    preferred.into_iter().flatten().collect()
}

fn tone(remaining: u8) -> [u8; 3] {
    match remaining {
        0..=10 => [239, 68, 68],
        11..=25 => [249, 115, 22],
        26..=50 => [234, 179, 8],
        _ => [16, 185, 129],
    }
}

fn pixels(values: &[u8], dark: bool) -> rune::Pixels {
    // Two device pixels per point, with round caps on the remaining quota.
    thread_local! {
        static CACHE: std::cell::RefCell<HashMap<(Vec<u8>,bool),rune::Pixels>> = Default::default();
    }
    let key = (values.to_vec(), dark);
    if let Some(pixels) = CACHE.with_borrow(|cache| cache.get(&key).cloned()) {
        return pixels;
    }
    let (size, half_stroke) = if values.len() > 1 {
        (68usize, 2.25)
    } else {
        (56, 2.5)
    };
    let mut rgba = vec![0; size * size * 4];
    let center = size as f32 / 2.;
    for index in 0..values.len().max(1) {
        let radius = center - half_stroke - index as f32 * 9.;
        let percent = values.get(index).copied().unwrap_or(0);
        let end = f32::from(percent) * std::f32::consts::TAU / 100.;
        let (sin, cos) = end.sin_cos();
        for y in 0..size {
            for x in 0..size {
                let dx = x as f32 + 0.5 - center;
                let dy = y as f32 + 0.5 - center;
                let distance = (dx.hypot(dy) - radius).abs();
                let coverage = (half_stroke + 0.5 - distance).clamp(0., 1.);
                if coverage == 0. {
                    continue;
                }
                let angle = dx.atan2(-dy).rem_euclid(std::f32::consts::TAU);
                let active = percent > 0
                    && (angle <= end
                        || dx.hypot(dy + radius) <= half_stroke
                        || (dx - radius * sin).hypot(dy + radius * cos) <= half_stroke);
                let offset = (y * size + x) * 4;
                let color = if active {
                    tone(percent)
                } else if dark {
                    [255; 3]
                } else {
                    [0; 3]
                };
                rgba[offset..offset + 3].copy_from_slice(&color);
                rgba[offset + 3] = (coverage * if active { 255. } else { 38. }).round() as u8;
            }
        }
    }
    let pixels = rune::Pixels::from_rgba(size as u32, size as u32, rgba);
    CACHE.with_borrow_mut(|cache| {
        if cache.len() >= 64 {
            cache.clear();
        }
        cache.insert(key, pixels.clone());
    });
    pixels
}

pub fn refresh(s: &mut ShellState) {
    if s.rail_usage.online && !s.rail_usage.loading {
        s.rail_usage.loading = true;
        s.rail_usage.generation += 1;
        send(ShellCommand::FetchProviderUsage(s.rail_usage.generation));
    }
}

pub fn poll(s: &mut ShellState, clock: f64, tx: &mut rune::Tx) -> bool {
    if !s.rail_usage.online {
        return false;
    }
    if !s.rail_usage.ids.is_empty() || (s.surface == "settings" && s.settings_section == "usage") {
        if clock >= s.rail_usage.refresh_at {
            s.rail_usage.refresh_at = clock + 60.;
            refresh(s);
        }
        tx.wake_after(std::time::Duration::from_secs_f64(
            s.rail_usage.refresh_at - clock,
        ));
    }
    if let Some((_, due)) = &mut s.rail_usage.hover {
        if *due > 0. && clock >= *due {
            *due = 0.;
            return true;
        }
    }
    false
}

pub fn snapshot<'a>(s: &'a ShellState, account: &ProviderAccountOption) -> Option<&'a Value> {
    s.rail_usage.snapshots.as_array()?.iter().find(|v| {
        v["provider"] == account.provider
            && v["instanceId"].as_str().unwrap_or(&account.provider) == account.instance_id
    })
}

pub fn details(
    s: &ShellState,
    account: &ProviderAccountOption,
    k: &Kit,
    popup: bool,
) -> Option<El> {
    let data = snapshot(s, account)?;
    let mut card = col().w_full().gap(6.).child(
        row()
            .w_full()
            .items_center()
            .gap(6.)
            .child(
                rune::icon(crate::provider_glyph(icon_name(&account.provider)), 14.)
                    .color(k.c.text_muted),
            )
            .child(
                text(label(s, account))
                    .font(type_::body())
                    .color(k.c.text_base),
            )
            .child(
                text(data["planName"].as_str().unwrap_or_default().to_owned())
                    .font(type_::ui_sm())
                    .color(k.c.text_muted),
            ),
    );
    let detail = |value: String| {
        text(value)
            .font(type_::ui_sm())
            .color(k.c.text_muted)
            .wrap()
    };
    if let Some(message) = data["detail"].as_str() {
        card = card.child(detail(message.to_owned()));
    }
    for entry in data["limits"].as_array().into_iter().flatten() {
        let Some((window, percent)) = limit(entry) else {
            continue;
        };
        card = card.child(detail(format!("{window} · {percent}% remaining")));
        if let Some(at) = entry["resetsAt"]
            .as_str()
            .and_then(|v| chrono::DateTime::parse_from_rfc3339(v).ok())
        {
            card = card.child(detail(format!(
                "Resets {}",
                at.with_timezone(&chrono::Local).format("%b %-d, %H:%M")
            )));
        }
    }
    if !popup || s.settings_toggles.get("usage-credits-totals") != Some(&false) {
        for line in data["usageLines"].as_array().into_iter().flatten() {
            if let (Some(name), Some(value)) = (line["label"].as_str(), line["value"].as_str()) {
                card = card.child(detail(format!("{name} · {value}")));
            }
        }
    }
    Some(card.into())
}

pub fn overlay(s: &ShellState, k: &Kit) -> Option<El> {
    let (id, due) = s.rail_usage.hover.as_ref()?;
    if *due != 0. {
        return None;
    }
    let account = selected(s).into_iter().find(|a| a.instance_id == *id)?;
    let panel = el()
        .w(252.)
        .px(12.)
        .py(10.)
        .child(details(s, account, k, true)?);
    Some(
        rune_kit::popover::anchored(
            k,
            rune_kit::popover::raised(k, panel, 8.),
            &format!("rail-usage-{id}"),
            rune_kit::Placement::RightStart,
            6.,
        )
        .on_escape(|s: &mut ShellState, _| s.rail_usage.hover = None),
    )
}

pub fn button(s: &ShellState, account: &ProviderAccountOption, k: &Kit) -> Option<El> {
    let snapshot = snapshot(s, account)?;
    let limits: Vec<_> = snapshot["limits"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(limit)
        .collect();
    if limits.is_empty()
        && snapshot["status"] != "error"
        && !snapshot["usageLines"]
            .as_array()
            .is_some_and(|lines| !lines.is_empty())
    {
        return None;
    }
    let rows = select_rows(&limits, s.rail_usage.window);
    let values: Vec<_> = rows.iter().map(|r| r.1).collect();
    let (size, icon_size) = if rows.len() > 1 {
        (34., 12.)
    } else {
        (28., 14.)
    };
    let mut summary = format!("Open usage settings for {}", label(s, account));
    for (name, percent) in rows {
        summary.push_str(&format!(", {name} {percent}% remaining"));
    }
    let ring = pixels(&values, s.ui_dark_theme());
    let id = account.instance_id.clone();
    let mut icon = el().size(icon_size, icon_size).center().child(
        rune::icon(
            crate::provider_glyph(icon_name(&account.provider)),
            icon_size,
        )
        .color(k.c.text_muted),
    );
    if !account.accent_color.is_empty()
        || (!account.is_default
            && available(s)
                .filter(|a| a.provider == account.provider)
                .count()
                > 1)
    {
        let color = if account.accent_color.is_empty() {
            k.c.text_muted
        } else {
            crate::theme::c(&account.accent_color)
        };
        icon = icon.child(
            el().size(6., 6.)
                .radius(3.)
                .pin(None, Some(-2.), Some(-4.), None)
                .fill(color)
                .border(1., k.c.layer_02),
        );
    }
    Some(
        el().key(format!("rail-usage-{}", account.instance_id))
            .role("button")
            .label(summary)
            .focusable(true)
            .press_on_return()
            .size(36., 36.)
            .center()
            .radius(10.)
            .hover_fill(k.c.layer_02)
            .child(
                el().size(size, size)
                    .center()
                    .pixels_fit(&ring, rune::SurfaceFit::Fit)
                    .child(icon),
            )
            .on_hover_change(move |s: &mut ShellState, inside: bool, tx: &mut rune::Tx| {
                if inside {
                    s.rail_usage.hover = Some((id.clone(), tx.clock() + 0.15));
                    tx.wake_after(std::time::Duration::from_millis(150));
                } else if s
                    .rail_usage
                    .hover
                    .as_ref()
                    .is_some_and(|(active, _)| *active == id)
                {
                    s.rail_usage.hover = None;
                }
            })
            .on_press(|s: &mut ShellState| {
                s.rail_usage.hover = None;
                crate::settings::open_settings_surface(s);
                crate::settings::select_settings_section(s, "usage");
            })
            .into(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn window_precedence_and_fallback() {
        let limits = [("Other", 81), ("5h", 25), ("Weekly", 60)];
        assert_eq!(select_rows(&limits, "both"), [("Weekly", 60), ("5h", 25)]);
        assert_eq!(select_rows(&limits, "weekly"), [("Weekly", 60)]);
        assert_eq!(select_rows(&limits[..2], "weekly"), [("5h", 25)]);
        assert_eq!(select_rows(&limits[..1], "both"), [("Other", 81)]);
        assert_ne!(tone(10), tone(11));
        assert_ne!(tone(25), tone(26));
        assert_ne!(tone(50), tone(51));
    }
}
