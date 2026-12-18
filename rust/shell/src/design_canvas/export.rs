use super::*;
use crate::commands::{send, ShellCommand};
use rune::{PopupItem, PopupMenu, TextEdit, Tx};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;

mod files;
#[cfg(test)]
pub(super) use files::page_png;
pub(crate) use files::{Job, WorkFormat};

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub(super) struct Entry {
    format: String,
    scale: String,
    suffix: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    quality: Option<Quality>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Quality {
    Low,
    Medium,
    #[default]
    High,
}

pub(super) type Settings = HashMap<String, Vec<Entry>>;

pub(super) fn parse_settings(value: &Value) -> Settings {
    value
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(key, rows)| {
            let entries: Vec<Entry> = serde_json::from_value(rows.clone()).ok()?;
            (1..=20)
                .contains(&entries.len())
                .then(|| (key.clone(), entries))
        })
        .collect()
}

fn scale(text: &str) -> Option<(f64, char)> {
    let text = text
        .split_whitespace()
        .collect::<String>()
        .to_ascii_lowercase();
    let (digits, unit) = if let Some(px) = text.strip_suffix("px") {
        (px, 'w')
    } else if let Some(unit @ ('w' | 'h' | 'p' | 'x')) = text.chars().last() {
        (&text[..text.len() - 1], unit)
    } else {
        (text.as_str(), 'x')
    };
    if digits.ends_with('.') || !digits.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return None;
    }
    let n = digits.parse::<f64>().ok()?;
    let n = if unit == 'x' {
        (n * 10000.).round() / 10000.
    } else {
        n.trunc()
    };
    (n.is_finite() && n > 0.).then_some((n, unit))
}

impl Entry {
    fn new(format: &str, scale: &str) -> Self {
        let scale = if format == "pdf" { "1x" } else { scale };
        Self {
            format: format.into(),
            scale: scale.into(),
            suffix: if scale == "1x" {
                String::new()
            } else {
                format!("@{scale}")
            },
            quality: None,
        }
    }

    fn resize(&mut self, value: &str) -> bool {
        let Some((n, unit)) = scale(value) else {
            return false;
        };
        let next = format!("{n}{unit}");
        self.suffix = if next == "1x" {
            String::new()
        } else if self.scale == "1x" && self.suffix.is_empty() {
            format!("@{next}")
        } else {
            self.suffix.replacen(&self.scale, &next, 1)
        };
        self.scale = next;
        true
    }
}

impl Item {
    fn export_key(&self) -> String {
        match &self.layer {
            Some(layer) => format!("layer:{}:{layer}", self.frame),
            None => format!("frame:{}", self.frame),
        }
    }
}

#[derive(Clone)]
pub(super) struct Draft {
    input: TextEdit,
    keys: Vec<String>,
    index: usize,
    suffix: bool,
}

fn rows<'a>(page: &'a CanvasPage, keys: &[String]) -> (&'a [Entry], bool) {
    let mut entries = keys
        .iter()
        .map(|key| page.exports.get(key).map(Vec::as_slice).unwrap_or_default());
    let first = entries
        .clone()
        .find(|list| !list.is_empty())
        .unwrap_or_default();
    (first, entries.any(|list| list != first))
}

impl CanvasEditorState {
    fn export_keys(&self) -> Vec<String> {
        self.selection.items.iter().map(Item::export_key).collect()
    }

    fn change_exports(&mut self, keys: Vec<String>, change: impl FnOnce(&mut Vec<Entry>)) {
        if self.read_only || keys.is_empty() {
            return;
        }
        let persistent = self.can_persist();
        let Some(page) = self.active_page_mut() else {
            return;
        };
        let (first, mixed) = rows(page, &keys);
        let mut entries = first.to_vec();
        if !mixed {
            change(&mut entries);
            if entries == first {
                return;
            }
        }
        if entries.len() > 20 || keys.len() > 200 {
            self.status_msg = "Select up to 200 elements with up to 20 exports each.".into();
            return;
        }
        for key in &keys {
            if entries.is_empty() {
                page.exports.remove(key);
            } else {
                page.exports.insert(key.clone(), entries.clone());
            }
        }
        if persistent {
            let page_id = page.id.clone();
            let settings = keys
                .iter()
                .map(|key| json!({"key":key,"entries":entries}))
                .collect::<Vec<_>>();
            send(ShellCommand::CanvasSaveLayout(json!({
                "workId":self.active_work_id,"pageId":page_id,"exportSettings":settings
            })));
        }
    }

    fn finish_export_edit(&mut self) {
        let Some(draft) = self.export_edit.take() else {
            return;
        };
        let mut valid = true;
        self.change_exports(draft.keys, |rows| {
            let Some(entry) = rows.get_mut(draft.index) else {
                return;
            };
            if draft.suffix {
                let suffix = draft
                    .input
                    .text
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                valid = suffix.encode_utf16().count() <= 60;
                if valid {
                    entry.suffix = suffix;
                }
            } else {
                valid = entry.resize(&draft.input.text);
            }
        });
        if !valid {
            self.status_msg = if draft.suffix {
                "Suffix must be at most 60 characters."
            } else {
                "Enter a size such as 2x, 512w, 512h or 720p."
            }
            .into();
        }
    }

    pub(super) fn export_selection(&mut self) {
        if self.selection.items.is_empty() {
            self.export_png();
            return;
        }
        self.run_export(false);
    }

    pub(super) fn export_png(&mut self) {
        if let Some(page) = self.active_page() {
            self.export_work(WorkFormat::Png(page.id.clone()));
        }
    }

    pub(super) fn export_work(&mut self, format: WorkFormat) {
        if self.exporting {
            return;
        }
        let job = if self.active_work_id == "work-local" {
            Job::Preview(self.active_work_title.clone(), self.pages.clone(), format)
        } else {
            self.flush_viewport();
            Job::Document(self.active_work_id.clone(), format)
        };
        self.exporting = true;
        self.status_msg = "Exporting…".into();
        send(ShellCommand::CanvasExportTarget(job));
    }

    fn run_export(&mut self, combined: bool) {
        self.finish_export_edit();
        if self.exporting {
            return;
        }
        let Some(page) = self.active_page() else {
            return;
        };
        let targets: Vec<_> = self
            .selection
            .items
            .iter()
            .filter_map(|item| {
                let target = self.export_target(item)?;
                if target.hidden {
                    return None;
                }
                let entries = page
                    .exports
                    .get(&item.export_key())
                    .cloned()
                    .unwrap_or_else(|| vec![Entry::new(&self.export_format, "2x")]);
                Some((target, entries))
            })
            .collect();
        if targets.is_empty() {
            self.status_msg = "Select a visible element.".into();
            return;
        }
        self.exporting = true;
        self.status_msg = "Exporting…".into();
        send(ShellCommand::CanvasExportTarget(Job::Selection(
            files::Selection { targets, combined },
        )));
    }
}

fn edit_button(cs: &CanvasEditorState, index: usize, suffix: bool, value: &str, k: &Kit) -> El {
    let label = if suffix {
        "Export suffix"
    } else {
        "Export size"
    };
    let id = format!("{label}-{index}");
    if let Some(draft) = cs
        .export_edit
        .as_ref()
        .filter(|d| d.index == index && d.suffix == suffix && d.keys == cs.export_keys())
    {
        return rune::text_input(&draft.input, type_::body())
            .key("dc-export-edit")
            .label(label)
            .grow(1.)
            .min_w(0.)
            .color(k.c.text_base)
            .on_edit(|s: &mut ShellState| &mut s.canvas.export_edit.as_mut().unwrap().input)
            .on_submit(|s: &mut ShellState, tx| {
                s.canvas.finish_export_edit();
                tx.blur();
            })
            .on_focus_change(|s: &mut ShellState, focus, _| {
                if !focus {
                    s.canvas.finish_export_edit()
                }
            })
            .on_input_key(|s: &mut ShellState, ev, tx| {
                if ev.key != rune::Key::Escape {
                    return false;
                }
                s.canvas.export_edit = None;
                tx.blur();
                true
            });
    }
    let value = value.to_owned();
    chrome::button(label, k)
        .key(id)
        .h(24.)
        .grow(1.)
        .min_w(0.)
        .px(3.)
        .fill(k.c.layer_02)
        .label(format!("{label} {value}").trim().to_owned())
        .disabled(cs.read_only)
        .child(
            text(if value.is_empty() {
                "Suffix".into()
            } else {
                value.clone()
            })
            .font(type_::ui_sm())
            .color(k.c.text_base)
            .truncate()
            .shrink(),
        )
        .on_press_tx(move |s: &mut ShellState, tx: &mut Tx| {
            let mut input = TextEdit::new(value.clone());
            input.set_selection(0, input.text.len());
            s.canvas.export_edit = Some(Draft {
                input,
                index,
                suffix,
                keys: s.canvas.export_keys(),
            });
            tx.focus_when_shown("dc-export-edit", true);
        })
}

fn picker(index: usize, quality: bool, value: &str, disabled: bool, k: &Kit) -> El {
    let label = if quality {
        "PDF quality"
    } else {
        "Export format"
    };
    let key = format!("dc-{label}-{index}");
    chrome::button(label, k)
        .key(key.clone())
        .h(24.)
        .px(4.)
        .fill(k.c.layer_02)
        .disabled(disabled)
        .label(format!("{label} {value}"))
        .child(
            text(value.to_owned())
                .font(type_::ui_sm())
                .color(k.c.text_base),
        )
        .on_press_tx(move |s: &mut ShellState, tx| {
            let options: &[&str] = if quality {
                &["High", "Medium", "Low"]
            } else {
                &["PNG", "JPG", "WEBP", "AVIF", "PDF"]
            };
            let menu =
                PopupMenu::new().items(options.iter().map(|&name| PopupItem::new(name, name)));
            let keys = s.canvas.export_keys();
            tx.popup_menu(menu, &key, move |s: &mut ShellState, choice, _| {
                let Some(choice) = choice else { return };
                if s.canvas.export_keys() != keys {
                    return;
                }
                if !quality {
                    s.canvas.export_format = choice.to_ascii_lowercase();
                }
                s.canvas.change_exports(keys.clone(), |rows| {
                    let Some(entry) = rows.get_mut(index) else {
                        return;
                    };
                    if quality {
                        entry.quality = Some(match choice {
                            "Low" => Quality::Low,
                            "Medium" => Quality::Medium,
                            _ => Quality::High,
                        });
                    } else {
                        entry.format = choice.to_ascii_lowercase();
                        if choice == "PDF" {
                            if entry.suffix == format!("@{}", entry.scale) {
                                entry.suffix.clear();
                            }
                            entry.scale = "1x".into();
                        } else {
                            entry.quality = None;
                        }
                    }
                });
            });
        })
}

pub(super) fn controls(cs: &CanvasEditorState, page: &CanvasPage, k: &Kit) -> El {
    let keys = cs.export_keys();
    let (entries, mixed) = rows(page, &keys);
    let mut group = col().key("dc-export-settings").w_full().gap(4.).child(
        row()
            .items_center()
            .w_full()
            .child(
                text("Export")
                    .font(type_::body())
                    .color(k.c.text_base)
                    .grow(1.),
            )
            .child(
                chrome::button("Add export", k)
                    .disabled(cs.read_only || (!mixed && entries.len() >= 20))
                    .child(
                        text(if mixed { "Replace mixed settings" } else { "+" })
                            .font(type_::body())
                            .color(k.c.text_base),
                    )
                    .on_press(|s: &mut ShellState| {
                        let format = s.canvas.export_format.clone();
                        s.canvas.change_exports(s.canvas.export_keys(), |rows| {
                            let Some(first) = rows.first() else {
                                rows.push(Entry::new(&format, "2x"));
                                return;
                            };
                            let scale = ["1x", "2x", "3x"]
                                .into_iter()
                                .find(|scale| !rows.iter().any(|row| row.scale == *scale))
                                .unwrap_or("3x");
                            let added = Entry::new(&first.format, scale);
                            let at = usize::from(
                                rows.len() == 1 && first.scale == "2x" && scale == "1x",
                            );
                            rows.insert(at, added);
                        });
                    }),
            ),
    );
    if !mixed {
        for (i, entry) in entries.iter().enumerate() {
            let size = if entry.format == "pdf" {
                picker(
                    i,
                    true,
                    &format!("{:?}", entry.quality.unwrap_or_default()),
                    cs.read_only,
                    k,
                )
            } else {
                edit_button(cs, i, false, &entry.scale, k)
            };
            group = group.child(
                row()
                    .key(format!("export-{i}"))
                    .items_center()
                    .w_full()
                    .gap(4.)
                    .child(size)
                    .child(picker(
                        i,
                        false,
                        &entry.format.to_ascii_uppercase(),
                        cs.read_only,
                        k,
                    ))
                    .child(edit_button(cs, i, true, &entry.suffix, k))
                    .child(
                        chrome::button("Remove export", k)
                            .key(format!("remove-export-{i}"))
                            .h(24.)
                            .px(4.)
                            .disabled(cs.read_only)
                            .child(text("−").font(type_::body()).color(k.c.text_base))
                            .on_press(move |s: &mut ShellState| {
                                s.canvas.change_exports(s.canvas.export_keys(), |rows| {
                                    if i < rows.len() {
                                        rows.remove(i);
                                    }
                                })
                            }),
                    ),
            );
        }
    }
    let action = |label, combined| {
        chrome::button(label, k)
            .w_full()
            .fill(k.c.layer_02)
            .disabled(cs.exporting)
            .child(text(label).font(type_::ui_sm()).color(k.c.text_base))
            .on_press(move |s: &mut ShellState| s.canvas.run_export(combined))
    };
    group = group.child(action("Export selection", false));
    if keys.len() > 1
        && keys
            .iter()
            .filter_map(|key| page.exports.get(key))
            .flatten()
            .any(|e| e.format == "pdf")
    {
        group = group.child(action("Export combined PDF", true));
    }
    group
}
