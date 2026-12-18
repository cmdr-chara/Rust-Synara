use crate::{col, desktop_identity, el, motion, row, text, type_, El, Kit, ShellState};
use serde::Deserialize;
use std::{collections::HashSet, sync::OnceLock, time::Duration};

#[derive(Deserialize)]
struct Release {
    version: String,
    date: String,
    features: Vec<Feature>,
}

#[derive(Deserialize)]
struct Feature {
    title: String,
    description: String,
    details: Option<String>,
}

// Electron compares three decimal prefixes, ignoring prerelease suffixes.
fn version(value: &str) -> [f64; 3] {
    let mut parts = value.split('.');
    std::array::from_fn(|_| {
        let raw = parts
            .next()
            .unwrap_or("")
            .trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
        let sign = usize::from(raw.starts_with(['-', '+']));
        let digits = raw[sign..].bytes().take_while(u8::is_ascii_digit).count();
        raw[..sign + digits]
            .parse::<f64>()
            .ok()
            .filter(|x| x.is_finite())
            .unwrap_or(0.)
    })
}

fn catalog() -> &'static [Release] {
    static ENTRIES: OnceLock<Vec<Release>> = OnceLock::new();
    ENTRIES.get_or_init(|| {
        // Text fields of WHATS_NEW_ENTRIES, including the shared releaseHistory archive.
        let mut rows: Vec<Release> =
            serde_json::from_str(include_str!("../../assets/release-history.json"))
                .expect("bundled release history");
        rows.sort_by(|a, b| {
            version(&b.version)
                .partial_cmp(&version(&a.version))
                .unwrap()
        });
        rows
    })
}

#[derive(Default, PartialEq, Eq)]
enum View {
    #[default]
    Closed,
    Card,
    Current,
    Changelog,
    History,
}

#[derive(Default)]
pub(crate) struct State {
    pending: bool,
    due: Option<f64>,
    current: Option<&'static Release>,
    view: View,
    expanded: HashSet<&'static str>,
}

impl State {
    pub(crate) fn modal(&self) -> bool {
        matches!(self.view, View::Current | View::Changelog | View::History)
    }

    pub(crate) fn start(&mut self, seen: Option<&str>) {
        if let Some(seen) = seen {
            self.pending = version(desktop_identity::version()) > version(seen);
        } else {
            crate::preferences::acknowledge_release();
        }
    }
}

pub(crate) fn poll(s: &mut ShellState, clock: f64, tx: &mut rune::Tx) -> bool {
    if !s.releases.pending || !s.threads_hydrated || s.tour_step >= 0 {
        return false;
    }
    let due = *s.releases.due.get_or_insert(clock + 1.);
    if clock < due {
        tx.wake_after(Duration::from_secs_f64(due - clock));
        return false;
    }
    s.releases.pending = false;
    let current = version(desktop_identity::version());
    if let Some(entry) = catalog().iter().find(|e| version(&e.version) == current) {
        s.releases.current = Some(entry);
        if s.releases.view == View::Closed {
            s.releases.view = View::Card;
        }
        true
    } else {
        crate::preferences::acknowledge_release();
        false
    }
}

pub(super) fn open_history(s: &mut ShellState) {
    s.releases.expanded.clear();
    s.releases.view = View::History;
}

pub(crate) fn close(s: &mut ShellState) {
    let state = &mut s.releases;
    if state.view == View::History && state.current.is_some() {
        state.view = View::Card;
    } else {
        if state.current.take().is_some() {
            crate::preferences::acknowledge_release();
        }
        state.view = View::Closed;
    }
    state.expanded.clear();
}

fn features(entry: &Release, k: &Kit, gap: f32) -> El {
    col()
        .w_full()
        .gap(gap)
        .children(entry.features.iter().map(|feature| {
            let mut block = col().gap(4.).w_full().child(
                text(feature.title.clone())
                    .w_full()
                    .wrap()
                    .font(rune::TextStyle::new(16., 600.))
                    .color(k.c.text_base),
            );
            for line in std::iter::once(&feature.description).chain(feature.details.iter()) {
                block = block.child(
                    text(line.clone())
                        .w_full()
                        .wrap()
                        .font(type_::body())
                        .color(k.c.text_muted),
                );
            }
            block
        }))
        .into()
}

fn accordion(s: &ShellState, k: &Kit) -> El {
    col()
        .w_full()
        .children(catalog().iter().map(|entry| {
            let id = entry.version.as_str();
            let open = s.releases.expanded.contains(id);
            let n = entry.features.len();
            let label = format!("Version {id}");
            let trigger = row()
                .key(format!("release-{id}"))
                .role("button")
                .label(label.clone())
                .w_full()
                .items_center()
                .py(12.)
                .gap(8.)
                .focusable(true)
                .press_on_return()
                .child(motion::disclosure_chevron(
                    el().size(12., 12.).center().child(
                        rune::icon(&crate::central_icons::CI_CHEVRON_RIGHT_SMALL, 12.)
                            .color(k.c.text_muted),
                    ),
                    open,
                ))
                .child(
                    text(entry.date.clone())
                        .font(type_::body())
                        .color(k.c.text_muted),
                )
                .child(text(label).font(type_::body()).color(k.c.text_base))
                .child(
                    text(format!(
                        "({n} {})",
                        if n == 1 { "update" } else { "updates" }
                    ))
                    .font(type_::body())
                    .color(k.c.text_muted),
                )
                .on_press(move |s: &mut ShellState| {
                    if !s.releases.expanded.remove(id) {
                        s.releases.expanded.insert(id);
                    }
                });
            let mut item = col().key(format!("notes-{id}")).w_full().child(trigger);
            if open {
                item = item.child(
                    col()
                        .w_full()
                        .px(24.)
                        .gap(16.)
                        .child(features(entry, k, 24.))
                        .child(el().h(0.)),
                );
            }
            item.child(el().w_full().h(1.).fill(k.c.border_base))
        }))
        .into()
}

fn button(k: &Kit, label: &str, title: &str) -> El {
    motion::text_button(format!("notes-{label}"), label, title, k)
        .focusable(true)
        .press_on_return()
}

fn popout(entry: &Release, k: &Kit, width: f32) -> El {
    let label = format!("Open What's new in v{}", desktop_identity::version());
    let mut body = col()
        .w_full()
        .role("button")
        .label(label)
        .focusable(true)
        .press_on_return()
        .gap(6.)
        .px(16.)
        .py(16.)
        .child(
            el().w_full()
                .h(96.)
                .center()
                .fill(k.c.layer_02)
                .child(rune::icon(&crate::logo::SYNARA_LOGO, 36.).color(k.c.text_base)),
        )
        .child(
            text(format!("New · v{}", desktop_identity::version()))
                .font(type_::body())
                .color(k.c.text_base),
        )
        .on_press(|s: &mut ShellState| s.releases.view = View::Current);
    if let Some(first) = entry.features.first() {
        body = body
            .child(
                text(first.title.clone())
                    .w_full()
                    .wrap()
                    .max_lines(2)
                    .font(type_::body())
                    .color(k.c.text_base),
            )
            .child(
                text(first.description.clone())
                    .w_full()
                    .wrap()
                    .max_lines(2)
                    .font(type_::body())
                    .color(k.c.text_muted),
            );
    }
    col()
        .key("release-popout")
        .pin(Some(12.), None, None, Some(12.))
        .w(width)
        .radius(14.)
        .fill(k.c.layer_01)
        .border(1., k.c.border_base)
        .child(
            body.child(
                text("Find out what’s new →")
                    .font(type_::body())
                    .color(k.c.text_muted),
            ),
        )
        .child(
            button(k, "Dismiss What's new", "×")
                .pin(None, Some(8.), Some(8.), None)
                .on_press(close),
        )
        .into()
}

pub(crate) fn overlay(s: &ShellState, k: &Kit, width: f32, height: f32) -> Option<El> {
    let state = &s.releases;
    let mut header = row().w_full().items_center().gap(12.);
    let mut footer = row().w_full().items_center();
    let (title, subtitle, content) = match state.view {
        View::Closed => return None,
        View::Card => {
            if s.surface != "chat" || s.tour_step >= 0 || s.quit.visible() {
                return None;
            }
            let fitted = if s.sidebar_hidden {
                256.
            } else {
                crate::SIDEBAR_WIDTH + crate::RAIL_WIDTH - 24.
            };
            return Some(popout(state.current?, k, fitted.min(288.).min(width - 24.)));
        }
        View::Current => {
            let entry = state.current?;
            header = header.child(rune::icon(&crate::logo::SYNARA_LOGO, 32.).color(k.c.text_base));
            footer = footer
                .child(button(k, "View changelog", "View changelog →").on_press(
                    move |s: &mut ShellState| {
                        s.releases.view = View::Changelog;
                        s.releases.expanded.clear();
                        s.releases.expanded.insert(&entry.version);
                    },
                ))
                .child(el().grow(1.))
                .child(button(k, "Got it", "Got it").on_press(close));
            (
                "What’s new?",
                format!("Version {} · {}", desktop_identity::version(), entry.date),
                features(entry, k, 32.),
            )
        }
        View::History | View::Changelog => {
            let title = if state.view == View::History {
                footer = footer
                    .child(el().grow(1.))
                    .child(button(k, "Close", "Close").on_press(close));
                "Release history"
            } else {
                header = header.child(
                    button(k, "Back", "←")
                        .on_press(|s: &mut ShellState| s.releases.view = View::Current),
                );
                "Complete changelog"
            };
            (
                title,
                "Every curated release, newest first.".into(),
                accordion(s, k),
            )
        }
    };
    header = header
        .child(
            col()
                .grow(1.)
                .gap(4.)
                .child(
                    text(title)
                        .font(rune::TextStyle::new(16., 600.))
                        .color(k.c.text_base),
                )
                .child(text(subtitle).font(type_::body()).color(k.c.text_muted)),
        )
        .child(button(k, "Close release notes", "×").on_press(close));
    let mut card = motion::dialog_pop_motion(
        col()
            .key("release-dialog")
            .w(512f32.min(width - 32.))
            .px(16.)
            .py(16.)
            .gap(12.)
            .radius(14.)
            .fill(k.c.layer_01)
            .border(1., k.c.border_base),
    )
    .child(header)
    .child(
        col()
            .key(if state.view == View::Current {
                "current-release"
            } else {
                "release-list"
            })
            .w_full()
            .max_h((height * 0.62).min(520.))
            .scroll(Default::default())
            .child(content),
    );
    if state.view != View::Changelog {
        card = card.child(footer);
    }
    Some(
        el().key("release-overlay")
            .pin(Some(0.), Some(0.), Some(0.), Some(0.))
            .fill(crate::theme::c(if s.ui_dark_theme() {
                "#00000066"
            } else {
                "#00000033"
            }))
            .modal_trap()
            .center()
            .child(card),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn releases_are_distinct_and_ordered_by_numeric_components() {
        assert_eq!(version("1.7.0-beta.2"), version("1.7"));
        assert!(version("1.10") > version("1.9.9"));
        assert!(catalog()
            .windows(2)
            .all(|pair| version(&pair[0].version) >= version(&pair[1].version)));
        let versions: HashSet<_> = catalog().iter().map(|entry| &entry.version).collect();
        assert_eq!(versions.len(), catalog().len());
        assert!(catalog().iter().all(|row| !row.features.is_empty()));
    }
}
