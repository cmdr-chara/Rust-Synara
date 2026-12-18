//! A macOS global shortcut opens an independent draft in a shared Rune window.
use crate::state::StickyModelSelection;
use crate::{col, commands, el, row, text, type_, El, ShellState};
use rune::{AppHandle, SharedWindowSpec, Tx};
use serde_json::{json, Value};

const COMPACT: (f32, f32) = (620., 214.);
const EXPANDED: (f32, f32) = (440., 640.);

#[derive(Default)]
pub(crate) struct State {
    bindings: Vec<(String, rune::ShortcutId)>,
    window: Option<rune::WindowHandle>,
    focused: bool,
    draft: rune::TextEdit,
    saved_drafts: std::collections::HashMap<Option<String>, rune::TextEdit>,
    quick_options: Option<(Option<String>, Option<StickyModelSelection>, String)>,
    project: Option<String>,
    pub(super) thread: Option<String>,
    messages: Vec<crate::state::MessageRow>,
    model: Option<StickyModelSelection>,
    runtime: String,
    interaction: String,
    pub(crate) interactions: crate::interactions::Interactions,
    pending: bool,
    working: bool,
    pub(super) error: String,
}

impl State {
    pub(super) fn close_docked(&self, id: &str) {
        if self.thread.as_deref() == Some(id) && !self.pending {
            if let Some(window) = &self.window {
                window.close();
            }
        }
    }

    pub(crate) fn visible_thread(&self) -> Option<&String> {
        self.window.as_ref().and(self.thread.as_ref())
    }

    fn save_draft(&mut self) {
        if self.draft.text.is_empty() {
            return;
        }
        self.saved_drafts
            .insert(self.thread.clone(), std::mem::take(&mut self.draft));
        if self.thread.is_none() && self.model.is_some() {
            self.quick_options = Some((
                self.project.take(),
                self.model.take(),
                std::mem::take(&mut self.runtime),
            ));
        }
    }

    pub(crate) fn update(&mut self, id: &str, detail: &Value) {
        if self.thread.as_deref() == Some(id) && detail["thread"]["id"] == id {
            let thread = &detail["thread"];
            let selection = &thread["modelSelection"];
            if let (Some(provider), Some(slug)) =
                (selection["provider"].as_str(), selection["model"].as_str())
            {
                self.model = Some(StickyModelSelection {
                    provider: provider.into(),
                    instance_id: selection["instanceId"].as_str().unwrap_or(provider).into(),
                    slug: slug.into(),
                    options: selection["options"]
                        .as_object()
                        .map(|v| Value::Object(v.clone())),
                });
            }
            if let Some(runtime) = thread["runtimeMode"].as_str() {
                self.runtime = runtime.into();
            }
            self.interaction = thread["interactionMode"]
                .as_str()
                .unwrap_or("default")
                .into();
            self.messages = commands::detail_message_rows(detail);
            self.working = crate::state::thread_is_working(detail);
            self.interactions.sync(&detail["thread"]);
            if let Some(error) = detail["thread"]["session"]["lastError"].as_str() {
                self.error = error.to_owned();
            }
        }
    }
}

pub(crate) struct Request {
    pub project: Option<String>,
    pub home: String,
    pub selection: Value,
    pub runtime: String,
    pub interaction: String,
    pub thread: Option<String>,
    pub text: String,
}

impl Request {
    pub fn finish(self, handle: &AppHandle<ShellState>, result: Result<(), String>) {
        handle.update(move |s, _| {
            let chat = &mut s.quick_chat;
            chat.pending = false;
            let started = chat.thread.is_none() && self.thread.is_some();
            chat.thread = self.thread;
            match result {
                Ok(()) if chat.draft.text == self.text => chat.draft = Default::default(),
                Ok(()) => (),
                Err(error) => chat.error = error,
            }
            if chat.window.is_none() {
                chat.save_draft();
                chat.thread = None;
                return;
            }
            if started {
                if let Some(window) = &chat.window {
                    window.resize(EXPANDED);
                }
            }
            commands::sync_thread_streams(s);
        });
    }
}

// A global shortcut intercepts input in every foreground application.
pub(super) fn accelerator(shortcut: &Value) -> Option<String> {
    let key = shortcut["key"].as_str()?;
    let cmd = shortcut["modKey"] == true || shortcut["metaKey"] == true;
    let ctrl = shortcut["ctrlKey"] == true;
    let alt = shortcut["altKey"] == true;
    let shift = shortcut["shiftKey"] == true;
    if !cmd && !ctrl || key == "unassigned" {
        return None;
    }
    if !shift
        && !alt
        && !ctrl
        && matches!(
            key,
            "a" | "c"
                | "f"
                | "h"
                | "m"
                | "n"
                | "o"
                | "p"
                | "q"
                | "s"
                | "t"
                | "v"
                | "w"
                | "x"
                | "z"
                | " "
                | "tab"
                | ","
                | "`"
        )
    {
        return None;
    }
    if !cmd && !alt && !shift && matches!(key, "c" | "d" | "z" | " ") {
        return None;
    }
    let mut chord = Vec::new();
    if cmd {
        chord.push("cmd");
    }
    if ctrl {
        chord.push("ctrl");
    }
    if alt {
        chord.push("alt");
    }
    if shift {
        chord.push("shift");
    }
    chord.push(if key == " " { "space" } else { key });
    let chord = chord.join("+");
    if matches!(
        chord.as_str(),
        "cmd+alt+space"
            | "cmd+ctrl+space"
            | "ctrl+alt+space"
            | "cmd+ctrl+q"
            | "cmd+shift+q"
            | "cmd+shift+3"
            | "cmd+shift+4"
            | "cmd+shift+5"
            | "cmd+ctrl+f"
            | "cmd+shift+z"
    ) {
        return None;
    }
    chord.parse::<rune::Shortcut>().ok()?;
    Some(chord)
}

pub(crate) fn sync(handle: &AppHandle<ShellState>, rules: &[Value]) {
    let chords: Vec<_> = rules
        .iter()
        .filter(|r| r["command"] == "quickChat.toggle" && !crate::keybindings::is_unassigned(r))
        .filter_map(|r| accelerator(&r["shortcut"]))
        .collect();
    let app = handle.clone();
    handle.update(move |s, _| {
        s.quick_chat.bindings.retain(|(key, id)| {
            if chords.contains(key) {
                return true;
            }
            app.unregister_shortcut(*id).is_err()
        });
        for chord in chords {
            if s.quick_chat.bindings.iter().any(|(key, _)| key == &chord) {
                continue;
            }
            let Ok(shortcut) = chord.parse() else {
                continue;
            };
            match app.register_shortcut(shortcut, toggle) {
                Ok(id) => s.quick_chat.bindings.push((chord, id)),
                Err(e) => {
                    commands::push_error_toast(s, "Quick chat shortcut unavailable", &e.to_string())
                }
            }
        }
    });
}

fn latest_project(s: &ShellState) -> Option<String> {
    let project = s
        .projects
        .iter()
        .filter(|p| p.kind == "project")
        .max_by_key(|p| {
            s.threads
                .iter()
                .filter(|t| t.project_id == p.id)
                .map(|t| {
                    (
                        s.thread_visits.get(&t.id).copied().unwrap_or(0),
                        t.updated_at.as_str(),
                    )
                })
                .max()
        });
    project
        .or_else(|| {
            s.projects.iter().find(|p| {
                crate::state::project_is_home_chat_container(p, &s.home_dir, &s.chat_workspace_root)
            })
        })
        .map(|p| p.id.clone())
}

fn default_model(s: &ShellState) -> Option<StickyModelSelection> {
    crate::accounts::sticky_model_for_independent_draft(s)
        .filter(|m| {
            crate::picker::model_available_for_instance(s, &m.provider, &m.slug, &m.instance_id)
        })
        .or_else(|| {
            let preferred = crate::accounts::resolve_new_chat_default_instance_id(s);
            crate::accounts::account_models(s)
                .into_iter()
                .min_by_key(|(_, m)| {
                    (
                        Some(&m.instance_id) != preferred.as_ref(),
                        m.provider != s.default_provider,
                        m.slug != s.model_slug,
                    )
                })
                .map(|(_, m)| m)
        })
}

fn pick_model(s: &mut ShellState, tx: &mut Tx) {
    if s.quick_chat.pending || s.quick_chat.thread.is_some() {
        return;
    }
    let choices = crate::accounts::account_models(s);
    let menu = rune::PopupMenu::new().items(
        choices
            .iter()
            .enumerate()
            .map(|(index, (label, _))| rune::PopupItem::new(index.to_string(), label.clone())),
    );
    tx.popup_menu(menu, "quick-model", move |s: &mut ShellState, choice, _| {
        let Some(index) = choice.and_then(|id| id.parse::<usize>().ok()) else {
            return;
        };
        if !s.quick_chat.pending && s.quick_chat.thread.is_none() {
            s.quick_chat.model = choices.get(index).map(|(_, m)| m.clone());
        }
    });
}

pub(super) fn toggle(s: &mut ShellState, tx: &mut Tx) {
    if s.quick_chat.pending && s.quick_chat.window.is_none() {
        return;
    }
    if let Some(window) = &s.quick_chat.window {
        if s.quick_chat.focused && s.quick_chat.thread.is_none() && !s.quick_chat.pending {
            window.close();
            return;
        }
        if s.quick_chat.pending || s.quick_chat.thread.is_none() {
            window.focus();
            return;
        }
    }
    show(s, None, tx);
}

pub(super) fn pop_out(s: &mut ShellState, id: String, tx: &mut Tx) {
    if s.quick_chat.visible_thread() == Some(&id) {
        if let Some(window) = &s.quick_chat.window {
            window.focus();
        }
        return;
    }
    if s.quick_chat.pending || !s.threads.iter().any(|t| t.id == id) {
        return;
    }
    show(s, Some(id), tx);
}

fn show(s: &mut ShellState, thread: Option<String>, tx: &mut Tx) {
    if s.quick_chat.window.is_some() {
        s.quick_chat.save_draft();
    }
    let size = if thread.is_some() { EXPANDED } else { COMPACT };
    let (project, model, runtime) = if let Some(id) = &thread {
        // A shared stream may already be live for this chat in the main window.
        if s.selected_thread.as_ref() == Some(id)
            || crate::split_chat::contains(s, id)
            || s.island.thread() == Some(id)
            || s.sidechat_thread_id == *id
        {
            commands::send(commands::ShellCommand::LoadQuickChat(id.clone()));
        }
        (
            s.threads
                .iter()
                .find(|t| &t.id == id)
                .map(|t| t.project_id.clone()),
            None,
            String::new(),
        )
    } else {
        let saved = s.quick_chat.quick_options.take();
        saved.unwrap_or_else(|| (latest_project(s), default_model(s), s.runtime_mode.clone()))
    };
    let chat = &mut s.quick_chat;
    chat.thread = thread;
    chat.draft = chat.saved_drafts.remove(&chat.thread).unwrap_or_default();
    chat.model = model;
    chat.runtime = runtime;
    chat.interaction = "default".into();
    chat.interactions = Default::default();
    chat.project = project;
    chat.working = false;
    chat.error.clear();
    chat.messages.clear();
    if let Some(window) = &s.quick_chat.window {
        window.resize(size);
        window.focus();
        commands::sync_thread_streams(s);
        return;
    }
    let mut spec = SharedWindowSpec::new("quick-chat", "Quick chat", size, view)
        .on_focus(|s, focused, tx| {
            s.quick_chat.focused = focused;
            if focused {
                tx.focus("quick-input", false);
            }
        })
        .on_close(|s, _| {
            s.quick_chat.focused = false;
            s.quick_chat.window = None;
            s.quick_chat.interactions = Default::default();
            if !s.quick_chat.pending {
                s.quick_chat.save_draft();
                s.quick_chat.thread = None;
                s.quick_chat.messages.clear();
            }
            commands::sync_thread_streams(s);
        })
        .on_key_capture(|s, ev, tx| {
            if ev.key == rune::Key::Escape
                && !crate::recorder_mods_have_any(ev.mods)
                && s.quick_chat.thread.is_none()
                && !s.quick_chat.pending
            {
                tx.close_window();
                return true;
            }
            false
        });
    if let Some(display) = rune::displays().into_iter().find(|d| d.primary) {
        let ((x, y), (w, h)) = display.work_area();
        let scale = display.scale;
        let width = w as f64 / scale;
        let height = h as f64 / scale;
        let size = (size.0.min(width as f32), size.1.min(height as f32));
        spec = spec.size(size).logical_position((
            x as f64 / scale + ((width - size.0 as f64) * 0.5).round(),
            y as f64 / scale + (height * 0.18).round().min(height - size.1 as f64),
        ));
    }
    let window = tx.open_shared_window(spec);
    window.set_always_on_top(true);
    s.quick_chat.window = Some(window);
    commands::sync_thread_streams(s);
}

fn submit(s: &mut ShellState, _: &mut Tx) {
    if s.quick_chat.thread.is_none()
        && s.quick_chat.model.as_ref().is_some_and(|m| {
            !crate::picker::model_available_for_instance(s, &m.provider, &m.slug, &m.instance_id)
        })
    {
        s.quick_chat.error = "Choose an available model.".into();
        return;
    }
    let chat = &mut s.quick_chat;
    if chat.pending || chat.working || chat.draft.text.trim().is_empty() {
        return;
    }
    let Some(model) = chat.model.as_ref() else {
        chat.error = "Choose an available model.".into();
        return;
    };
    let mut selection =
        json!({"provider":model.provider,"instanceId":model.instance_id,"model":model.slug});
    if let Some(options) = &model.options {
        selection["options"] = options.clone();
    }
    chat.pending = true;
    chat.error.clear();
    commands::send(commands::ShellCommand::QuickChat(Request {
        project: chat.project.clone(),
        home: s.home_dir.clone(),
        selection,
        runtime: chat.runtime.clone(),
        interaction: chat.interaction.clone(),
        thread: chat.thread.clone(),
        text: chat.draft.text.clone(),
    }));
}

fn view(s: &ShellState, _: &mut rune::Cx<ShellState>) -> El {
    crate::type_scale::with_size(s.chat_font_size_px, || {
        let k = rune_theme_opencode::kit(s.ui_dark_theme());
        let th = crate::theme::of(s.ui_dark_theme());
        let chat = &s.quick_chat;
        let mut header = row()
            .key("quick-header")
            .h(40.)
            .w_full()
            .items_center()
            .gap(8.);
        if let Some(id) = &chat.thread {
            let target = id.clone();
            if let Some(thread) = s.threads.iter().find(|t| &t.id == id) {
                let provider = thread.model_selection["provider"]
                    .as_str()
                    .unwrap_or(&thread.provider);
                header = header
                    .child(
                        rune::icon(crate::provider_glyph(provider), 14.).color(th.muted_foreground),
                    )
                    .child(
                        text(thread.title.clone())
                            .font(type_::body())
                            .color(th.foreground)
                            .truncate(),
                    );
            }
            header = header.child(el().grow(1.));
            if s.island.ready() {
                let dock_id = id.clone();
                header = header.child(
                    el().key("quick-dock")
                        .role("button")
                        .label("Dock in notch")
                        .size(26., 26.)
                        .center()
                        .child(
                            rune::icon(&crate::central_icons::CI_SCREEN_CAPTURE, 14.)
                                .color(th.foreground),
                        )
                        .on_press(move |s: &mut ShellState| s.island.dock(&dock_id)),
                );
            }
            header = header.child(
                el().key("quick-open")
                    .role("button")
                    .label("Open in Synara")
                    .size(26., 26.)
                    .center()
                    .child(rune::icon(&crate::central_icons::CI_EXTERNAL, 14.).color(th.foreground))
                    .on_press_tx(move |s: &mut ShellState, tx| {
                        commands::open_thread(s, target.clone(), tx);
                        tx.close_window();
                    }),
            );
        } else if let Some(project) = s
            .projects
            .iter()
            .find(|p| Some(&p.id) == chat.project.as_ref())
        {
            header = header.child(
                text(project.name.clone())
                    .font(type_::body())
                    .color(th.foreground)
                    .truncate(),
            );
        }
        let mut body = col()
            .key("quick-chat-body")
            .grow(1.)
            .w_full()
            .fill(th.background)
            .px(16.)
            .py(12.)
            .gap(10.)
            .child(header);
        if let Some(id) = &chat.thread {
            let mut list = col().w_full().gap(14.);
            for (index, message) in chat.messages.iter().enumerate() {
                list = list.child(crate::workspace_dock::compact_message(
                    s,
                    &k,
                    message,
                    format!("quick-{id}-{index}"),
                ));
            }
            body = body.child(
                el().grow(1.)
                    .min_h(0.)
                    .scroll(rune::ScrollSpec::stick_bottom())
                    .child(list),
            );
        }
        if !chat.error.is_empty() {
            body = body.child(
                text(chat.error.clone())
                    .font(type_::body())
                    .color(th.foreground)
                    .wrap(),
            );
        }
        if let Some(panel) = crate::interactions::panel_for(&chat.interactions, &th, |s| {
            (
                s.quick_chat.window.is_some(),
                &mut s.quick_chat.interactions,
            )
        }) {
            return body.child(panel).into();
        }
        let name = chat
            .model
            .as_ref()
            .map(|m| crate::composer::display_name(&m.slug))
            .unwrap_or_else(|| "Choose model".into());
        body.child(
            rune::text_input(&chat.draft, type_::body())
                .key("quick-input")
                .label("Quick chat message")
                .placeholder("Ask anything…", th.faint)
                .color(th.foreground)
                .caret(th.foreground, th.accent_orange.alpha(0.3))
                .w_full()
                .h(84.)
                .on_edit(|s: &mut ShellState| &mut s.quick_chat.draft)
                .on_submit(submit),
        )
        .child(
            row()
                .w_full()
                .items_center()
                .gap(10.)
                .child(
                    el().key("quick-runtime")
                        .role("button")
                        .label("Runtime mode")
                        .disabled(chat.pending || chat.thread.is_some())
                        .child(
                            text(if chat.runtime == "approval-required" {
                                "Approval required"
                            } else {
                                "Full access"
                            })
                            .font(type_::body())
                            .color(th.muted_foreground),
                        )
                        .on_press_tx(|_: &mut ShellState, tx| {
                            let menu = rune::PopupMenu::new().items([
                                rune::PopupItem::new("approval-required", "Approval required"),
                                rune::PopupItem::new("full-access", "Full access"),
                            ]);
                            tx.popup_menu(
                                menu,
                                "quick-runtime",
                                |s: &mut ShellState, choice, _| {
                                    if let Some(mode) = choice {
                                        if !s.quick_chat.pending && s.quick_chat.thread.is_none() {
                                            s.quick_chat.runtime = mode.to_owned();
                                        }
                                    }
                                },
                            );
                        }),
                )
                .child(
                    el().key("quick-model")
                        .role("button")
                        .label("Quick chat model")
                        .disabled(chat.pending || chat.thread.is_some())
                        .child(text(name).font(type_::body()).color(th.muted_foreground))
                        .on_press_tx(pick_model),
                )
                .child(el().grow(1.))
                .child(if chat.working {
                    crate::composer::stop_button(&th, chat.thread.clone())
                } else {
                    el().key("quick-send")
                        .role("button")
                        .label("Send quick chat")
                        .px(12.)
                        .py(6.)
                        .radius(14.)
                        .fill(th.foreground)
                        .child(
                            text(if chat.pending { "Sending…" } else { "Send" })
                                .font(type_::body())
                                .color(th.background),
                        )
                        .on_press_tx(submit)
                        .into()
                }),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn system_chords_stay_available_to_other_apps() {
        for key in [
            "cmd+c",
            "ctrl+d",
            "cmd+shift+3",
            "cmd+ctrl+q",
            "shift+b",
            "alt+x",
            "ctrl+space",
        ] {
            let value = keybindingrules_rs::port::parse_keybinding_shortcut(serde_json::json!(key))
                .unwrap();
            assert_eq!(accelerator(&value), None);
        }
        let value = keybindingrules_rs::port::parse_keybinding_shortcut(serde_json::json!(
            "mod+shift+space"
        ))
        .unwrap();
        assert_eq!(accelerator(&value).as_deref(), Some("cmd+shift+space"));
    }
}
