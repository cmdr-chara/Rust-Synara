//! Synara desktop shell, rune port. Talks to the rust/app backend over the
//! native WS-RPC protocol; renders the workspace natively.

mod appsnap;
mod commands;
mod backend;
mod bridge;
mod desktop_identity;
mod reliability;
mod ws_client;

use rune::tok::{space, type_};
use rune::{App, AppSpec, Color, Cx, El, col, row, text, text_input};
use rune_kit::Kit;

mod state {
    use rune::TextEdit;
    use serde_json::Value;

    pub struct ShellState {
        pub status: String,
        pub threads: Vec<ThreadRow>,
        pub projects: Vec<ProjectRow>,
        pub selected_thread: Option<String>,
        pub messages: Vec<MessageRow>,
        pub prompt: TextEdit,
    }

    pub struct ThreadRow {
        pub id: String,
        pub title: String,
    }

    pub struct ProjectRow {
        pub id: String,
        pub name: String,
    }

    pub struct MessageRow {
        pub role: String,
        pub body: String,
    }

    impl Default for ShellState {
        fn default() -> Self {
            ShellState {
                status: "connecting…".into(),
                threads: Vec::new(),
                projects: Vec::new(),
                selected_thread: None,
                messages: Vec::new(),
                prompt: TextEdit::new(""),
            }
        }
    }

    pub fn apply_thread_detail(s: &mut ShellState, detail: &Value) {
        let Some(activities) = detail
            .get("thread")
            .and_then(|t| t.get("activities"))
            .and_then(Value::as_array)
        else {
            return;
        };
        let mut out = Vec::new();
        for a in activities {
            let kind = a.get("kind").and_then(Value::as_str).unwrap_or("");
            let role = a.get("role").and_then(Value::as_str).unwrap_or("");
            let text_body = a
                .get("text")
                .and_then(Value::as_str)
                .or_else(|| {
                    a.get("message")
                        .and_then(|m| m.get("text"))
                        .and_then(Value::as_str)
                })
                .unwrap_or("");
            if text_body.is_empty() {
                continue;
            }
            let r = if role == "user" || kind.contains("user") {
                "user"
            } else {
                "assistant"
            };
            out.push(MessageRow {
                role: r.to_string(),
                body: text_body.to_string(),
            });
        }
        s.messages = out;
    }

    pub fn apply_snapshot(s: &mut ShellState, snap: &Value) {
        s.projects = snap
            .get("projects")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(|r| {
                        Some(ProjectRow {
                            id: r.get("id")?.as_str()?.to_string(),
                            name: r
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("Project")
                                .to_string(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        s.threads = snap
            .get("threads")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(|r| {
                        Some(ThreadRow {
                            id: r.get("id")?.as_str()?.to_string(),
                            title: r
                                .get("title")
                                .and_then(Value::as_str)
                                .unwrap_or("Untitled")
                                .to_string(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
    }
}

use state::ShellState;

fn sidebar(s: &ShellState, k: &Kit) -> El {
    let mut list = col().key("sidebar-list").gap(2.0).padding(space::S2);
    for t in &s.threads {
        let selected = s.selected_thread.as_deref() == Some(t.id.as_str());
        let tid = t.id.clone();
        list = list.child(
            row().key(format!("thread-{}", t.id))
                .padding(space::S2)
                .radius(6.0)
                .fill(if selected { k.c.layer_02 } else { Color::TRANSPARENT })
                .child(text(t.title.clone()).font(type_::BODY).color(k.c.text_base))
                .on_press(move |_s: &mut ShellState| {
                    crate::commands::send(crate::commands::ShellCommand::OpenThread(tid.clone()));
                }),
        );
    }
    col().key("sidebar")
        .w(240.0)
        .fill(k.c.layer_01)
        .child(
            row().key("sidebar-header")
                .padding(space::S3)
                .child(text("Synara").font(type_::TITLE).color(k.c.text_base)),
        )
        .child(list)
}

fn transcript(s: &ShellState, k: &Kit) -> El {
    let mut list = col().key("transcript-list").gap(space::S3).padding(space::S3);
    for (i, m) in s.messages.iter().enumerate() {
        let (name, color) = if m.role == "user" {
            ("You", k.c.bg_accent)
        } else {
            ("Assistant", k.c.text_muted)
        };
        list = list.child(
            col().key(format!("msg-{i}"))
                .gap(2.0)
                .child(text(name).font(type_::LABEL).color(color))
                .child(text(m.body.clone()).font(type_::BODY).color(k.c.text_base)),
        );
    }
    if s.messages.is_empty() {
        list = list.child(
            text("Select a thread or start a new conversation")
                .font(type_::BODY)
                .color(k.c.text_faint),
        );
    }
    col().key("transcript").grow(1.0).child(list)
}

fn composer(s: &ShellState, k: &Kit) -> El {
    col().key("composer")
        .padding(space::S3)
        .fill(k.c.layer_01)
        .radius(12.0)
        .grow(1.0)
        .child(
            text_input(&s.prompt, type_::BODY)
                .key("prompt")
                .w_full()
                .on_submit(|s: &mut ShellState, _tx| {
                    let text = s.prompt.text.clone();
                    if !text.trim().is_empty() {
                        s.prompt = rune::TextEdit::new("");
                        crate::commands::send(crate::commands::ShellCommand::SendMessage(text));
                    }
                }),
        )
}

fn view(s: &ShellState, cx: &mut Cx<ShellState>) -> El {
    let k = rune_theme_opencode::kit(cx.system_dark());
    col().key("root")
        .fill(k.c.bg_base)
        .child(
            row().key("body")
                .grow(1.0)
                .child(sidebar(s, &k))
                .child(
                    col().key("main")
                        .grow(1.0)
                        .child(transcript(s, &k))
                        .child(
                            row().key("composer-wrap")
                                .padding(space::S3)
                                .child(composer(s, &k)),
                        ),
                ),
        )
        .child(
            row().key("statusbar")
                .padding(space::S1)
                .child(text(s.status.clone()).font(type_::LABEL).color(k.c.text_faint)),
        )
}

fn main() {
    let spec = AppSpec::<ShellState> {
        scenes: &[("default", |_| {})],
        ..AppSpec::new("Synara", (1200.0, 800.0), ShellState::default, view)
    };
    let app = App::new(spec);
    let handle = app.handle();
    let app = app.init(move || {
        bridge::start(handle.clone());
        commands::start_executor(handle.clone());
        ShellState::default()
    });
    rune::set_app_id("dev.synara.shell");
    app.run();
}
