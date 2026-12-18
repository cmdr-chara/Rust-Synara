use super::{
    col, el, row, segmented_setting, set_card, set_row_action, set_subhead, settings_caption,
    settings_row, text, type_, El, Kit, Segment, ShellState,
};
use crate::commands::{send, ShellCommand};
use chrono::{Datelike, Days, Local, NaiveDate, TimeZone, Timelike};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};

const DAYS: [u64; 4] = [7, 30, 90, 365];

#[derive(Default)]
pub(crate) struct State {
    pub active: bool,
    pub range: usize,
    pub cost: Option<bool>,
    pub device: bool,
    generation: u64,
    loading: bool,
    view: Option<View>,
}

#[derive(Clone, Copy)]
pub(crate) struct Request {
    generation: u64,
    start: NaiveDate,
    end: NaiveDate,
    previous: Option<NaiveDate>,
    device: bool,
}

#[derive(Default)]
struct Amount {
    tokens: f64,
    cost: f64,
    turns: f64,
}

impl Amount {
    fn add(&mut self, entry: &Value, kind: &str) {
        let value = |field: &str| entry[field].as_f64().unwrap_or_default();
        match kind {
            "tokens" => self.tokens += value("tokens"),
            "costs" => self.cost += value("costUsd"),
            _ => self.turns += value("turns"),
        }
    }
    fn metric(&self, cost: bool) -> f64 {
        if cost {
            self.cost
        } else {
            self.tokens
        }
    }
    fn display(&self, cost: bool) -> String {
        if cost {
            format!("${:.2}", self.cost)
        } else {
            format!("{:.0}", self.tokens)
        }
    }
}

#[derive(Default)]
pub(crate) struct View {
    current: Amount,
    previous: Amount,
    cache: f64,
    failures: f64,
    missing_prices: f64,
    unsplit_tokens: f64,
    price_date: Option<String>,
    file_providers: String,
    providers: BTreeMap<String, Amount>,
    models: BTreeMap<String, Amount>,
    projects: BTreeMap<String, Amount>,
    days: BTreeMap<NaiveDate, Amount>,
    daily_providers: BTreeMap<NaiveDate, BTreeMap<String, Amount>>,
    origins: BTreeMap<String, Amount>,
    rhythm: [[f64; 24]; 7],
}

impl Request {
    fn new(s: &State, today: NaiveDate) -> Self {
        let count = DAYS[s.range];
        let end = today + Days::new(1);
        let start = end - Days::new(count);
        Self {
            generation: s.generation,
            device: s.device,
            start,
            end,
            previous: (count <= 90).then(|| start - Days::new(count)),
        }
    }

    pub fn payload(&self) -> Value {
        // Use calendar boundaries, including 23/25-hour days at DST changes.
        let iso = |day: NaiveDate| {
            let midnight = day.and_time(chrono::NaiveTime::MIN);
            (0..=24)
                .find_map(|hour| {
                    Local
                        .from_local_datetime(&(midnight + chrono::Duration::hours(hour)))
                        .earliest()
                })
                .map(|dt| dt.to_utc().to_rfc3339())
        };
        json!({"from":iso(self.previous.unwrap_or(self.start)), "to":iso(self.end), "scope":if self.device {"mac"}else{"synara"}})
    }

    pub fn summarize(&self, data: &Value) -> View {
        let mut view = View::default();
        view.price_date = data["pricing"]["fetchedAt"]
            .as_str()
            .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
            .map(|at| at.with_timezone(&Local).format("%b %-d, %Y").to_string());
        view.file_providers = data["sessionFileProviders"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(crate::accounts::provider_display_name)
            .collect::<Vec<_>>()
            .join(", ");
        for day in self.start.iter_days().take_while(|day| *day < self.end) {
            view.days.insert(day, Amount::default());
        }
        let titles: HashMap<_, _> = data["projects"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| Some((p["projectId"].as_str()?, p["title"].as_str()?)))
            .collect();
        let mut title_counts = HashMap::new();
        for title in titles.values() {
            *title_counts.entry(*title).or_insert(0) += 1;
        }
        for kind in ["tokens", "turns", "costs"] {
            for entry in data[kind].as_array().into_iter().flatten() {
                let Some(at) = entry["hour"]
                    .as_str()
                    .and_then(|v| chrono::DateTime::parse_from_rfc3339(v).ok())
                else {
                    continue;
                };
                let at = at.with_timezone(&Local);
                let day = at.date_naive();
                let Some(bucket) = view.days.get_mut(&day) else {
                    if day < self.start && self.previous.is_some_and(|p| day >= p) {
                        view.previous.add(entry, kind);
                    }
                    continue;
                };
                let value = |field: &str| entry[field].as_f64().unwrap_or_default();
                let provider = match entry["provider"].as_str() {
                    None | Some("unknown") => "Other",
                    Some(id) => crate::accounts::provider_display_name(id),
                };
                let model = entry["model"].as_str().unwrap_or("unknown");
                let project_id = entry["projectId"].as_str().unwrap_or("");
                let title = match titles.get(project_id) {
                    Some(title) if title_counts[title] > 1 || *title == "Chats" => {
                        format!("{title} · {project_id}")
                    }
                    Some(title) => (*title).to_owned(),
                    None => "Chats".to_owned(),
                };
                bucket.add(entry, kind);
                view.daily_providers
                    .entry(day)
                    .or_default()
                    .entry(provider.to_owned())
                    .or_default()
                    .add(entry, kind);
                view.current.add(entry, kind);
                view.providers
                    .entry(provider.to_owned())
                    .or_default()
                    .add(entry, kind);
                view.models
                    .entry(format!("{provider} · {model}"))
                    .or_default()
                    .add(entry, kind);
                view.projects.entry(title).or_default().add(entry, kind);
                if kind == "tokens" {
                    view.cache += value("cacheReadTokens");
                    view.missing_prices += value("unpricedTokens");
                    view.unsplit_tokens += value("unsplitTokens");
                    view.rhythm[day.weekday().num_days_from_monday() as usize]
                        [at.hour() as usize] += value("tokens");
                    if let Some(origin) = entry["origin"].as_str() {
                        view.origins
                            .entry(origin.to_owned())
                            .or_default()
                            .add(entry, kind);
                    }
                } else if kind == "turns" {
                    view.failures += value("failedTurns");
                }
            }
        }
        view
    }
}

pub(super) fn refresh(s: &mut ShellState) {
    s.analytics.generation += 1;
    s.analytics.loading = true;
    s.analytics.view = None;
    send(ShellCommand::UsageAnalytics(Request::new(
        &s.analytics,
        Local::now().date_naive(),
    )));
}

impl State {
    pub fn disconnect(&mut self) {
        self.generation += 1;
        self.loading = false;
        self.view = None;
    }

    pub fn finish(&mut self, request: Request, view: Option<View>) {
        if request.generation == self.generation {
            self.view = view;
            self.loading = false;
        }
    }
}

pub(super) fn tabs(s: &ShellState, k: &Kit) -> El {
    let mut tabs = row().key("usage-tabs").gap(14.).pb(6.);
    for (analytics, label) in [(false, "Overview"), (true, "Analytics")] {
        let selected = s.analytics.active == analytics;
        tabs = tabs.child(
            col()
                .key(format!("usage-tab-{label}"))
                .gap(3.)
                .role("button")
                .label(label)
                .focusable(true)
                .press_on_return()
                .tab_always(true)
                .child(text(label).font(type_::body()).color(if selected {
                    k.c.text_base
                } else {
                    k.c.text_muted
                }))
                .child(el().h(2.).w_full().fill(if selected {
                    k.c.text_base
                } else {
                    rune::Color::TRANSPARENT
                }))
                .on_press(move |s: &mut ShellState| {
                    s.analytics.active = analytics;
                    if analytics {
                        if s.analytics.generation == 0 {
                            s.analytics.range = 1;
                        }
                        refresh(s);
                    } else {
                        super::usage::refresh(s);
                    }
                }),
        );
    }
    tabs.into()
}

fn series_color(provider: &str, k: &Kit) -> rune::Color {
    crate::theme::c(match provider {
        "Claude" => "#D97757",
        "Codex" => return k.c.text_base,
        "Cursor" => "#7C93C9",
        "Antigravity" => "#4F9D8C",
        "Grok" => "#9B8BD0",
        "Droid" => "#D4A13A",
        "OpenCode" => "#6FA86B",
        "Pi" => "#C77DA6",
        "Devin" => "#5E9BD6",
        "Oh My Pi" => "#B0855A",
        _ => "#A3A3A3",
    })
}

fn breakdown(title: &str, rows: &BTreeMap<String, Amount>, cost: bool, k: &Kit, scale: f32) -> El {
    let mut sorted: Vec<_> = rows.iter().filter(|(_, a)| a.metric(cost) > 0.).collect();
    sorted.sort_by(|a, b| b.1.metric(cost).total_cmp(&a.1.metric(cost)));
    let total: f64 = sorted.iter().map(|row| row.1.metric(cost)).sum();
    let max_rows = if title == "Projects" { 8 } else { usize::MAX };
    let list = sorted
        .into_iter()
        .take(max_rows)
        .map(|(name, amount)| {
            let percent = amount.metric(cost) * 100. / total;
            let label = if title == "Models" {
                format!(
                    "{:.0} turns · {:.0} tokens · {}",
                    amount.turns,
                    amount.tokens,
                    amount.display(true)
                )
            } else {
                format!("{} · {percent:.1}%", amount.display(cost))
            };
            let color = if title == "Models" || title.ends_with("provider") {
                series_color(name.split(" · ").next().unwrap_or(name), k)
            } else {
                k.c.text_base
            };
            col()
                .w_full()
                .gap(2.)
                .pb(6.)
                .child(settings_row(name, &label, k))
                .child(
                    row()
                        .w_full()
                        .radius(2.)
                        .h(4.)
                        .fill(k.c.border_base)
                        .child(el().h(4.).radius(2.).grow(percent as f32).fill(color))
                        .child(el().grow((100. - percent).max(0.) as f32)),
                )
                .into()
        })
        .collect::<Vec<_>>();
    if list.is_empty() {
        return el();
    }
    col()
        .gap(4.)
        .child(set_subhead(title, k))
        .child(set_card(title, k, scale, list))
        .into()
}

fn activity(view: &View, cost: bool, k: &Kit) -> El {
    let peak = view
        .days
        .values()
        .map(|a| a.metric(cost))
        .fold(0., f64::max);
    let mut chart = row()
        .key("daily-usage")
        .w_full()
        .h(200.)
        .items_end()
        .gap(if view.days.len() <= 30 { 3. } else { 0. });
    for (day, amount) in &view.days {
        let mut bar = col()
            .grow(1.)
            .role("img")
            .label(format!("{day} · {}", amount.display(cost)));
        if amount.metric(cost) > 0. {
            for (name, part) in &view.daily_providers[day] {
                let height = part.metric(cost) / peak * 200.;
                if height > 0. {
                    bar = bar.child(el().w_full().h(height as f32).fill(series_color(name, k)));
                }
            }
        } else {
            bar = bar.h(1.).fill(k.c.border_base);
        }
        chart = chart.child(bar);
    }
    chart.into()
}

fn rhythm(view: &View, k: &Kit) -> El {
    let peak = view.rhythm.iter().flatten().copied().fold(1., f64::max);
    let mut grid = col().gap(3.).w_full();
    for (name, values) in ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"]
        .iter()
        .zip(&view.rhythm)
    {
        let mut line = row().gap(3.).items_center().w_full().child(
            text(*name)
                .w(44.)
                .font(type_::ui_sm())
                .color(k.c.text_muted),
        );
        for (hour, tokens) in values.iter().enumerate() {
            let color = if *tokens == 0. {
                k.c.border_base
            } else {
                k.c.text_base
                    .alpha(0.15 + 0.85 * (*tokens / peak).sqrt() as f32)
            };
            line = line.child(
                el().grow(1.)
                    .h(12.)
                    .radius(2.)
                    .fill(color)
                    .role("img")
                    .label(format!("{name} {hour}:00 · {tokens:.0} tokens")),
            );
        }
        grid = grid.child(line);
    }
    grid.into()
}

pub(super) fn panel(s: &ShellState, k: &Kit, scale: f32) -> El {
    let state = &s.analytics;
    let cost = state.cost.unwrap_or_else(|| {
        state
            .view
            .as_ref()
            .is_some_and(|view| view.current.cost > 0.)
    });
    let device = if cfg!(target_os = "macos") {
        "This Mac"
    } else {
        "This Device"
    };
    let mut body = col()
        .key("usage-analytics")
        .gap(6.)
        .child(tabs(s, k))
        .child(set_card(
            "usage-controls",
            k,
            scale,
            vec![
                segmented_setting(
                    "Metric",
                    "",
                    None,
                    &["Cost", "Tokens"],
                    usize::from(!cost),
                    Some(Segment::Metric),
                    k,
                ),
                segmented_setting(
                    "Period",
                    "",
                    None,
                    &["7d", "30d", "90d", "1y"],
                    state.range,
                    Some(Segment::Period),
                    k,
                ),
                segmented_setting(
                    "Usage scope",
                    "",
                    None,
                    &["In Synara", device],
                    usize::from(state.device),
                    Some(Segment::Scope),
                    k,
                ),
            ],
        ));
    if state.loading {
        return body.child(settings_caption("Loading usage…", k)).into();
    }
    let Some(view) = state.view.as_ref() else {
        return body
            .child(set_row_action(
                "Could not load usage",
                "",
                "Try again",
                k,
                refresh,
            ))
            .into();
    };
    let total = &view.current;
    if total.tokens == 0. && total.cost == 0. && total.turns == 0. {
        return body
            .child(settings_caption("No usage in this period", k))
            .into();
    }
    let active = view
        .days
        .values()
        .filter(|a| a.tokens > 0. || a.cost > 0.)
        .count();
    let mut summary = vec![settings_row(
        if cost { "API cost" } else { "Tokens processed" },
        &total.display(cost),
        k,
    )];
    let previous = view.previous.metric(cost);
    if !state.device && previous > 0. {
        let change = (((total.metric(cost) - previous) / previous) * 100. + 0.5).floor();
        summary.push(settings_row(
            "Change from previous period",
            &format!("{change:+.0}%"),
            k,
        ));
    }
    if state.device && !view.file_providers.is_empty() {
        summary.push(settings_row("Local session files", &view.file_providers, k));
    }
    if cost {
        summary.push(settings_caption(
            "Cost uses API rates. Your plan may bill differently.",
            k,
        ));
        if let Some(date) = &view.price_date {
            summary.push(settings_row("LiteLLM prices updated", date, k));
        }
        if view.missing_prices > 0. {
            let reason = if view.price_date.is_some() {
                "have no API list price"
            } else {
                "could not be priced because API prices are unavailable"
            };
            summary.push(settings_caption(
                &format!("{:.0} tokens {reason}.", view.missing_prices),
                k,
            ));
        }
        if view.unsplit_tokens > 0. {
            summary.push(settings_caption(
                &format!("{:.0} tokens from deleted or older chats have no input/output split, so they have no cost.", view.unsplit_tokens),
                k,
            ));
        }
    }
    let peak = view
        .days
        .iter()
        .filter(|(_, a)| a.metric(cost) > 0.)
        .max_by(|a, b| a.1.metric(cost).total_cmp(&b.1.metric(cost)))
        .map(|(date, amount)| format!("{} · {}", date.format("%b %-d"), amount.display(cost)))
        .unwrap_or_else(|| "—".into());
    let weekdays: Vec<_> = view
        .days
        .iter()
        .filter(|(date, _)| date.weekday().num_days_from_monday() < 5)
        .collect();
    let average = Amount {
        tokens: weekdays.iter().map(|(_, a)| a.tokens).sum::<f64>() / weekdays.len() as f64,
        cost: weekdays.iter().map(|(_, a)| a.cost).sum::<f64>() / weekdays.len() as f64,
        ..Default::default()
    };
    summary.extend([
        settings_row("Peak day", &peak, k),
        settings_row("Weekday avg.", &average.display(cost), k),
        settings_row(
            "Active days",
            &format!("{active} of {}", view.days.len()),
            k,
        ),
        settings_row("Cache reads", &format!("{:.0} tokens", view.cache), k),
        settings_row("Turns", &format!("{:.0}", total.turns), k),
        settings_row("Failed turns", &format!("{:.0}", view.failures), k),
    ]);
    body = body
        .child(set_card("usage-totals", k, scale, summary))
        .child(set_subhead(
            if cost { "Daily cost" } else { "Daily tokens" },
            k,
        ))
        .child(activity(view, cost, k))
        .child(breakdown(
            if cost {
                "Cost by provider"
            } else {
                "Tokens by provider"
            },
            &view.providers,
            cost,
            k,
            scale,
        ))
        .child(breakdown("Models", &view.models, cost, k, scale))
        .child(breakdown("Projects", &view.projects, cost, k, scale))
        .child(breakdown(
            "Who started the work",
            &view.origins,
            false,
            k,
            scale,
        ));
    body.child(set_subhead("Activity by hour", k))
        .child(rhythm(view, k))
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn analytics_keeps_previous_range_out_of_current_totals_and_excludes_tomorrow() {
        let today = NaiveDate::from_ymd_opt(2026, 3, 30).unwrap();
        let mut state = State::default();
        let request = Request::new(&state, today);
        let at = |day: NaiveDate| {
            Local
                .from_local_datetime(&day.and_hms_opt(12, 0, 0).unwrap())
                .unwrap()
                .to_utc()
                .to_rfc3339()
        };
        let view=request.summarize(&json!({
            "projects":[{"projectId":"p","title":"Samples"}],
            "tokens":[{"hour":at(today),"provider":"codex","projectId":"p","tokens":35,"cacheReadTokens":5},
            {"hour":at(today-Days::new(7)),"tokens":40},{"hour":at(request.end),"tokens":91}],
            "turns":[{"hour":at(today),"turns":2,"failedTurns":1}],
            "costs":[{"hour":at(today),"costUsd":3.5}]
        }));
        assert_eq!(view.days.len(), 7);
        assert_eq!(view.current.tokens, 35.);
        assert_eq!(view.current.cost, 3.5);
        assert_eq!(view.previous.tokens, 40.);
        assert_eq!(view.projects["Samples"].tokens, 35.);
        assert_eq!(view.cache, 5.);
        assert_eq!(view.failures, 1.);
        state.range = 3;
        assert!(Request::new(&state, today).previous.is_none());
        state.generation += 1;
        state.finish(request, Some(view));
        assert!(state.view.is_none());
    }
}
