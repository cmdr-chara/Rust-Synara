use crate::{El, Kit, ShellState, col, commands, el, motion, row, text, type_};
use rune::{AppHandle, Key, KeyEvent, QuitReason, QuitResponse, Tx};
use serde_json::{Value, json};
use std::time::Duration;

#[derive(Default)]
pub(crate) struct State {
    pub(crate) handle: Option<AppHandle<ShellState>>,
    chats: Option<Vec<Chat>>,
    busy: bool,
    quiet: bool,
}

impl State {
    pub(crate) fn visible(&self) -> bool {
        self.chats.is_some()
    }
}

#[derive(Clone)]
struct Chat {
    id: String,
    title: String,
    resumable: bool,
}

fn running(snapshot: &Value) -> Option<Vec<Chat>> {
    let mut seen = std::collections::HashSet::new();
    let mut chats = Vec::new();
    for thread in snapshot["threads"].as_array()? {
        let status = thread["session"]["status"].as_str().unwrap_or_default();
        let live = thread["latestTurn"]["state"] == "running"
            || (status != "error" && !thread["session"]["activeTurnId"].is_null());
        let background = thread["pendingBackgroundTaskCount"].as_u64().unwrap_or(0);
        let resumable = live || matches!(status, "starting" | "running");
        if !resumable && background == 0 && status != "connecting" {
            continue;
        }
        let id = thread["id"].as_str()?;
        if seen.insert(id) {
            let title = thread["title"]
                .as_str()
                .map(str::trim)
                .filter(|title| !title.is_empty())
                .unwrap_or("Untitled chat");
            chats.push(Chat {
                id: id.into(),
                title: title.into(),
                resumable,
            });
        }
    }
    chats.sort_by_cached_key(|chat| (chat.title.to_lowercase(), chat.id.clone()));
    Some(chats)
}

fn changed(shown: &[Chat], current: &[Chat]) -> bool {
    current.iter().any(|chat| {
        !shown
            .iter()
            .any(|old| old.id == chat.id && old.resumable == chat.resumable)
    })
}

pub(crate) fn request(s: &mut ShellState, reason: QuitReason, _: &mut Tx) -> QuitResponse {
    // Only the process that owns the local backend can stop its work.
    if reason.is_session_end() || !crate::backend::manages_backend() {
        return QuitResponse::Quit;
    }
    if !s.quit.visible() {
        check(s);
    }
    QuitResponse::Defer
}

fn check(s: &mut ShellState) {
    if s.quit.busy {
        return;
    }
    let Some(app) = s.quit.handle.clone() else {
        return;
    };
    s.quit.busy = true;
    let shown = s.quit.chats.clone();
    let ask = s.settings_toggles.get("quit-ask") != Some(&false);
    let resume = s.settings_toggles.get("quit-resume") != Some(&false);
    std::thread::spawn(move || {
        let client = commands::shared_client();
        let current = client
            .as_ref()
            .and_then(|client| {
                client.call_bounded(
                    "orchestration.getShellSnapshot",
                    json!({}),
                    Duration::from_millis(750),
                )
            })
            .as_ref()
            .and_then(running);

        // Re-read the snapshot on confirmation. A new chat, or background
        // work turning into a live turn, requires a fresh decision.
        let prompt = match (&shown, &current) {
            (None, None) => true,
            (None, Some(chats)) => ask && !chats.is_empty(),
            (Some(previous), Some(chats)) => changed(previous, chats),
            (Some(_), None) => false,
        };
        if prompt {
            let focus = app.clone();
            app.update(move |s, tx| {
                s.quit.busy = false;
                s.quit.chats = Some(current.unwrap_or_default());
                focus.focus();
                tx.focus("quit-accept", false);
            });
            return;
        }

        let known = current.is_some();
        if let (Some(client), Some(chats)) = (client, current.filter(|list| !list.is_empty())) {
            let ids: Vec<_> = chats.iter().map(|chat| &chat.id).collect();
            let prepared = client.call_bounded(
                "orchestration.prepareQuitResume",
                json!({
                    "threadIds": ids,
                    "continuationPrompt": "Synara was closed while this chat was still running. Continue where you left off.",
                    "resume": resume,
                }),
                Duration::from_millis(1500),
            );
            if !resume && prepared.is_none() {
                for id in ids {
                    let _ = client.request(
                        "orchestration.dispatchCommand",
                        json!({
                            "type":"thread.turn.interrupt", "threadId":id,
                            "requestedBy":"user", "commandId":uuid::Uuid::new_v4().to_string(),
                            "createdAt":chrono::Utc::now().to_rfc3339(),
                        }),
                    );
                }
            }
        }
        app.update(move |s, tx| {
            if known && s.quit.quiet && s.settings_toggles.get("quit-ask") == Some(&true) {
                crate::preferences::toggle_setting_key(s, "quit-ask");
            }
            tx.quit();
        });
    });
}

fn cancel(s: &mut ShellState) {
    if !s.quit.busy {
        s.quit.chats = None;
        s.quit.quiet = false;
    }
}

pub(crate) fn key(s: &mut ShellState, ev: &KeyEvent) -> bool {
    match ev.key {
        Key::Escape => cancel(s),
        Key::Enter if ev.mods.cmd => check(s),
        _ => return false,
    }
    true
}

pub(crate) fn dialog(s: &ShellState, k: &Kit, width: f32, height: f32) -> Option<El> {
    let chats = s.quit.chats.as_ref()?;
    let count = chats.iter().filter(|c| c.resumable).count();
    let title = match chats.len() {
        0 => "Quit Synara?",
        1 => "A chat is still running",
        _ => "Chats are still running",
    };
    let mut description = if chats.is_empty() {
        "Are you sure you want to quit?".to_owned()
    } else {
        "Work in progress will stop when Synara is closed.".to_owned()
    };
    if count < chats.len() {
        description.push_str(" Background-only tasks will stop and will not resume automatically.");
    }
    let mut body = col()
        .key("quit-body")
        .w_full()
        .gap(8.)
        .px(16.)
        .py(12.)
        .child(
            text(title.to_owned())
                .font(type_::body())
                .color(k.c.text_base),
        )
        .child(
            text(description)
                .font(type_::body())
                .wrap()
                .color(k.c.text_muted),
        );
    if !chats.is_empty() {
        body = body.child(
            col()
                .key("quit-chats")
                .w_full()
                .gap(8.)
                .max_h(height * 0.4)
                .scroll(Default::default())
                .children(chats.iter().map(|chat| {
                    text(chat.title.clone())
                        .key(format!("quit-chat-{}", chat.id))
                        .font(type_::body())
                        .color(k.c.text_base)
                })),
        );
    }
    body = body.child(
        rune_kit::Checkbox::new(s.quit.quiet)
            .label("Quit without asking")
            .on_toggle(|s: &mut ShellState| s.quit.quiet = !s.quit.quiet)
            .build(k)
            .disabled(s.quit.busy),
    );
    let mut footer = row()
        .key("quit-footer")
        .w_full()
        .items_center()
        .gap(8.)
        .px(12.)
        .py(8.);
    if count > 0 {
        footer = footer.child(
            rune_kit::Checkbox::new(s.settings_toggles.get("quit-resume") != Some(&false))
                .label(if count == 1 {
                    "Resume chat automatically"
                } else {
                    "Resume chats automatically"
                })
                .on_toggle(|s: &mut ShellState| {
                    crate::preferences::toggle_setting_key(s, "quit-resume")
                })
                .build(k)
                .disabled(s.quit.busy),
        );
    }
    footer = footer
        .child(el().grow(1.))
        .child(
            motion::text_button("quit-cancel".into(), "Cancel", "Cancel  esc", k)
                .focusable(true)
                .press_on_return()
                .disabled(s.quit.busy)
                .on_press(cancel),
        )
        .child(
            motion::text_button("quit-accept".into(), "Quit", "Quit  ↵", k)
                .focusable(true)
                .press_on_return()
                .disabled(s.quit.busy)
                .fill(k.c.layer_02)
                .on_press(check),
        );
    let card = motion::dialog_pop_motion(
        col()
            .key("quit-card")
            .w(520f32.min(width - 32.))
            .radius(14.)
            .fill(k.c.layer_01)
            .border(1., k.c.border_base),
    )
    .child(body)
    .child(footer);
    Some(
        el().key("quit-modal")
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
