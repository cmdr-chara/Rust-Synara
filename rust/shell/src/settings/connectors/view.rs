use super::{Form, Mode, active, catalog::PRESETS, close, refresh, submit};
use crate::{
    El, Kit, ShellState, col, el, motion, row,
    settings::{conn_item, set_subhead},
    text, type_,
};
use rune::TextEdit;

fn button(k: &Kit, key: &str, label: &str, caption: &str) -> El {
    motion::text_button(format!("connector-{key}"), label, caption, k)
        .focusable(true)
        .press_on_return()
        .border(1., k.c.border_base)
}

pub(crate) fn field(
    k: &Kit,
    label: &'static str,
    value: &TextEdit,
    edit: fn(&mut ShellState) -> &mut TextEdit,
    secure: bool,
) -> El {
    let input = rune::text_input(value, type_::body())
        .key(format!("connector-{label}"))
        .single_line()
        .label(label)
        .on_edit(edit)
        .grow(1.)
        .h(30.)
        .color(k.c.text_base)
        .placeholder(label, k.c.text_faint);
    let input = if secure { input.secure() } else { input };
    row()
        .grow(1.)
        .min_h(32.)
        .px(8.)
        .radius(8.)
        .border(1., k.c.border_base)
        .items_center()
        .child(input)
}

fn caption(k: &Kit, value: &str) -> El {
    text(value.to_owned())
        .font(type_::body())
        .color(k.c.text_muted)
        .w_full()
        .wrap()
}

fn details(k: &Kit, target: &serde_json::Value) -> El {
    if let Some(command) = target["command"].as_str() {
        let keys = target["envKeys"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|value| value.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let args = &target["args"];
        let cwd = target["cwd"].as_str().unwrap_or("Home directory");
        let keys = if keys.is_empty() {
            "None"
        } else {
            keys.as_str()
        };
        col()
            .w_full()
            .gap(6.)
            .child(caption(k, &format!("Command  {command}")))
            .child(caption(k, &format!("Arguments (exact array)  {args}")))
            .child(caption(k, &format!("Working directory  {cwd}")))
            .child(caption(
                k,
                &format!("Environment keys (values hidden)  {keys}"),
            ))
    } else {
        caption(k, target["url"].as_str().unwrap_or_default())
    }
}

pub(crate) fn panel(s: &ShellState, k: &Kit) -> El {
    let state = &s.connectors;
    let query = state.search.text.trim().to_lowercase();
    let matches = |fields: &[&str]| {
        query.is_empty() || fields.iter().any(|v| v.to_lowercase().contains(&query))
    };
    let mut body = col().key("sb-connectors").w_full().gap(12.).child(
        row()
            .w_full()
            .gap(8.)
            .items_center()
            .child(field(
                k,
                "Search connectors",
                &state.search,
                |s| &mut s.connectors.search,
                false,
            ))
            .child(
                button(k, "custom", "Add custom", "Add custom")
                    .on_press(|s: &mut ShellState| s.connectors.form = Form::open(Mode::Custom)),
            )
            .child(
                button(k, "local", "Add local server", "Add local server")
                    .on_press(|s: &mut ShellState| s.connectors.form = Form::open(Mode::Local)),
            ),
    );
    if !state.error.is_empty() {
        body = body
            .child(caption(k, &state.error))
            .child(button(k, "retry", "Retry", "Retry").on_press(refresh));
    } else if !state.loaded {
        body = body.child(caption(k, "Loading connectors…"));
    }
    let mut visible = false;
    for proposal in &state.proposals {
        let Some(id) = proposal["proposalId"].as_str() else {
            continue;
        };
        let target = &proposal["connector"];
        let name = target["name"]
            .as_str()
            .or(target["serverName"].as_str())
            .or(target["url"].as_str())
            .or(target["command"].as_str())
            .unwrap_or("Connector");
        let action = if proposal["action"] == "remove" {
            "Remove"
        } else {
            "Add"
        };
        let title = format!("{action} {name}");
        let pending = proposal.clone();
        let dismiss = serde_json::json!({"proposalId":id,"resolution":"dismissed"});
        body = body.child(
            row()
                .w_full()
                .items_center()
                .gap(8.)
                .child(
                    text(title.clone())
                        .font(type_::body())
                        .color(k.c.text_base)
                        .grow(1.),
                )
                .child(
                    button(
                        k,
                        &format!("review-{id}"),
                        &format!("Review {name}"),
                        "Review",
                    )
                    .on_press(move |s: &mut ShellState| {
                        let mut form = Form::open(Mode::Review);
                        form.name = TextEdit::new(&title);
                        if pending["action"] == "add" && pending["connector"]["command"].is_null() {
                            let raw = pending["connector"]["url"].as_str().unwrap_or_default();
                            let Ok((url, default_name)) = super::normalize(raw) else {
                                s.connectors.error = "Invalid connector URL.".into();
                                return;
                            };
                            form = Form::target(
                                &url,
                                pending["connector"]["name"]
                                    .as_str()
                                    .unwrap_or(&default_name),
                            );
                        }
                        form.proposal = Some(pending.clone());
                        s.connectors.form = form;
                    }),
                )
                .child(
                    button(
                        k,
                        &format!("dismiss-{id}"),
                        &format!("Dismiss {name}"),
                        "Dismiss",
                    )
                    .disabled(state.busy)
                    .on_press(move |s: &mut ShellState| {
                        super::request(s, super::Action::Resolve(dismiss.clone()))
                    }),
                ),
        );
    }
    for entry in &state.rows {
        let Some(id) = entry["connectorId"].as_str() else {
            continue;
        };
        let name = entry["name"]
            .as_str()
            .or(entry["serverName"].as_str())
            .unwrap_or("Connector");
        let url = entry["url"].as_str().unwrap_or_default();
        let host = url::Url::parse(url)
            .ok()
            .map(|u| u[url::Position::BeforeHost..url::Position::AfterPort].to_owned())
            .unwrap_or_else(|| entry["command"].as_str().unwrap_or_default().to_owned());
        let preset = PRESETS.iter().find(|p| p.url == url);
        if !matches(&[name, &host, preset.map_or("", |p| p.description)]) {
            continue;
        }
        if !visible {
            body = body.child(set_subhead("Connected", k));
            visible = true;
        }
        let status = match entry["status"].as_str() {
            Some("unreachable") => "Not running",
            Some("needs-auth") => "Needs sign-in",
            _ => "Connected",
        };
        let mut line = row().w_full().items_center().gap(8.).child(
            col()
                .grow(1.)
                .gap(4.)
                .child(
                    text(name.to_owned())
                        .font(type_::body())
                        .color(k.c.text_base),
                )
                .child(
                    text(format!("{host} · {status}"))
                        .font(type_::mono_caption())
                        .color(k.c.text_muted),
                ),
        );
        let key = id.to_owned();
        let expanded = state.expanded.contains(id);
        line = line.child(
            button(
                k,
                &format!("details-{id}"),
                &format!("Details for {name}"),
                if expanded { "Hide details" } else { "Details" },
            )
            .on_press(move |s: &mut ShellState| {
                let open = &mut s.connectors.expanded;
                if !open.remove(&key) {
                    open.insert(key.clone());
                }
            }),
        );
        if !url.is_empty() {
            let (url, title, own) = (
                url.to_owned(),
                name.to_owned(),
                entry["usesOwnOAuthApp"] == true,
            );
            line = line.child(
                button(
                    k,
                    &format!("auth-{id}"),
                    &format!("Reconnect {name}"),
                    "Reconnect",
                )
                .on_press(move |s: &mut ShellState| {
                    let mut form = Form::target(&url, &title);
                    form.saved_client = own;
                    s.connectors.form = form;
                }),
            );
        }
        let (key, title) = (id.to_owned(), name.to_owned());
        line = line.child(
            button(
                k,
                &format!("remove-{id}"),
                &format!("Disconnect {name}"),
                "Disconnect",
            )
            .on_press(move |s: &mut ShellState| {
                s.connectors.form = Form {
                    mode: Mode::Disconnect,
                    id: key.clone(),
                    name: TextEdit::new(&title),
                    ..Default::default()
                }
            }),
        );
        body = body.child(line);
        if expanded {
            body = body.child(details(k, entry));
        }
    }
    for (category, title) in [
        ("popular", "Popular connectors"),
        ("developer", "Developer tools"),
        ("productivity", "Productivity"),
    ] {
        let entries = PRESETS
            .iter()
            .enumerate()
            .filter(|(_, p)| {
                p.category == category
                    && !state.rows.iter().any(|r| r["url"] == p.url)
                    && matches(&[p.name, p.description])
            })
            .collect::<Vec<_>>();
        if entries.is_empty() {
            continue;
        }
        visible = true;
        body = body.child(set_subhead(title, k));
        for pair in entries.chunks(2) {
            body = body.child(
                row().w_full().gap(8.).children(
                    pair.iter()
                        .map(|(i, p)| conn_item(*i, p.name, p.description, k)),
                ),
            );
        }
    }
    if !visible && state.loaded {
        body = body.child(caption(
            k,
            "No connectors match. Use Add custom to connect any MCP server.",
        ));
    }
    body
}

pub(crate) fn dialog(s: &ShellState, k: &Kit, win_w: f32, win_h: f32) -> Option<El> {
    let state = &s.connectors;
    let f = &state.form;
    if !active(s) || f.mode == Mode::Closed {
        return None;
    }
    let (title, action) = match f.mode {
        Mode::Custom => ("Add custom connector".into(), "Continue"),
        Mode::Stdio => ("Add local server".into(), "Add server"),
        Mode::Local => ("Add local server".into(), "Continue"),
        Mode::Connect => (format!("Connect {}", f.name.text), "Connect"),
        Mode::Disconnect => (format!("Disconnect {}?", f.name.text), "Disconnect"),
        Mode::Review => (format!("{}?", f.name.text), "Approve"),
        Mode::Waiting => (format!("Sign in to {}", f.name.text), ""),
        Mode::Closed => return None,
    };
    let width = 510f32.min(win_w - 32.);
    let height = if f.mode == Mode::Stdio {
        536f32
    } else if f.own_app {
        450.
    } else {
        292.
    }
    .min(win_h - 32.);
    let mut content = col()
        .w_full()
        .gap(10.)
        .scroll(rune::ScrollSpec::default())
        .grow(1.);
    if matches!(f.mode, Mode::Local | Mode::Stdio) {
        content = content.child(
            row().gap(8.).children(
                [
                    (Mode::Local, "Local HTTP URL"),
                    (Mode::Stdio, "Command (stdio)"),
                ]
                .into_iter()
                .map(|(mode, label)| {
                    button(k, label, label, label)
                        .disabled(f.mode == mode || state.busy)
                        .on_press(move |s: &mut ShellState| {
                            let form = &mut s.connectors.form;
                            form.mode = mode;
                            form.error.clear();
                        })
                }),
            ),
        );
    }
    let input = |label: &'static str,
                 value: &TextEdit,
                 edit: fn(&mut ShellState) -> &mut TextEdit,
                 secure: bool| {
        col()
            .w_full()
            .gap(3.)
            .child(
                text(label)
                    .font(type_::mono_caption())
                    .color(k.c.text_muted),
            )
            .child(
                row()
                    .w_full()
                    .h(34.)
                    .child(field(k, label, value, edit, secure)),
            )
    };
    content = match f.mode {
        Mode::Custom | Mode::Local => {
            let label = if f.mode == Mode::Local { "Local MCP URL" } else { "Server URL" };
            content.child(input(label, &f.url, |s| &mut s.connectors.form.url, false))
        }
        Mode::Stdio => content
            .child(input("Name", &f.name, |s| &mut s.connectors.form.name, false))
            .child(input("Command", &f.command, |s| &mut s.connectors.form.command, false))
            .child(input("Arguments (JSON array)", &f.args, |s| &mut s.connectors.form.args, false))
            .child(input("Working directory", &f.cwd, |s| &mut s.connectors.form.cwd, false))
            .child(input("Environment (JSON object, values hidden)", &f.env, |s| &mut s.connectors.form.env, true))
            .child(caption(k, "Adding this server runs the exact command and arguments above. Environment values are saved in Synara’s secrets store.")),
        Mode::Disconnect => content.child(caption(k, "Agents in new chats will lose access to this connector.")),
        Mode::Waiting => content.child(caption(k, "Complete sign-in in your browser, then return to Synara.")),
        Mode::Review => {
            let proposal = f.proposal.as_ref()?;
            let target = &proposal["connector"];
            content=content.child(details(k,target));
            if target["command"].is_string() && proposal["action"]=="add" {
                content=content.child(caption(k, "Adding this server runs the command and arguments above."));
            }
            content
        }
        Mode::Connect => {
            content = content.child(caption(k, &f.url.text));
            if let Some(preset) = PRESETS.iter().find(|p| p.url == f.url.text) {
                let mut links = row().gap(6.).child(
                    button(k, "docs", "Documentation", "Documentation")
                        .on_press_tx(move |_: &mut ShellState, tx| {
                            let _ = tx.open_url(preset.docs);
                        }),
                );
                if preset.id == "slack" {
                    links = links.child(button(k, "setup", "Open app setup", "Open app setup")
                        .on_press_tx(|_: &mut ShellState, tx| {
                            let _ = tx.open_url("https://api.slack.com/apps");
                        }));
                }
                content = content.child(caption(k, preset.description)).child(links);
            }
            if f.own_app && !f.saved_client {
                content = content.child(caption(k, &format!("Redirect URL  {}", state.redirect)))
                    .child(input("Client ID", &f.client, |s| &mut s.connectors.form.client, false))
                    .child(input("Client secret (optional)", &f.secret, |s| &mut s.connectors.form.secret, true));
            } else {
                content = content.child(button(k, "own", "Use your own OAuth app", "Use your own OAuth app")
                    .on_press(|s: &mut ShellState| {
                        s.connectors.form.own_app = true;
                        s.connectors.form.saved_client = false;
                    }));
            }
            content
        }
        Mode::Closed => return None,
    };
    let mut footer = row()
        .w_full()
        .items_center()
        .gap(8.)
        .child(el().grow(1.))
        .child(
            button(k, "cancel", "Cancel", "Cancel")
                .disabled(state.busy)
                .on_press(close),
        );
    if !action.is_empty() {
        footer = footer.child(
            button(k, "submit", action, action)
                .disabled(state.busy)
                .on_press(submit),
        );
    }
    let card = motion::dialog_pop_motion(
        col()
            .key("connector-dialog")
            .modal(true, close)
            .w(width)
            .h(height)
            .px(20.)
            .py(18.)
            .gap(12.)
            .radius(14.)
            .fill(k.c.layer_01)
            .border(1., k.c.border_base),
    )
    .child(text(title).font(type_::body()).color(k.c.text_base))
    .child(content)
    .children((!f.error.is_empty()).then(|| caption(k, &f.error)))
    .child(footer);
    Some(
        el().key("connector-scrim")
            .pin(Some(0.), Some(0.), Some(0.), Some(0.))
            .fill(crate::theme::c(if s.ui_dark_theme() {
                "#00000066"
            } else {
                "#00000033"
            }))
            .child(
                el().pin(
                    Some((win_w - width) * 0.5),
                    Some((win_h - height) * 0.5),
                    None,
                    None,
                )
                .child(card),
            ),
    )
}
