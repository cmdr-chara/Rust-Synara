//! Bridge between the blocking WS-RPC backend client and the rune app state.
//! A background thread owns the socket lifecycle: connect, fetch the shell
//! snapshot, subscribe to shell events, refetch on each event, reconnect on
//! drop. Mutations reach the UI through `AppHandle::update`.

fn provider_display(p: &str) -> &str {
    match p {
        "commandcode" => "Command Code",
        "codex" => "Codex",
        "devin" => "Devin",
        "claudeAgent" => "Claude Agent",
        other => other,
    }
}

use crate::state::{self, ShellState};
use crate::ws_client::Client;
use rune::AppHandle;
use serde_json::json;
use std::sync::mpsc::channel;
use std::time::Duration;

pub fn start(handle: AppHandle<ShellState>) {
    std::thread::spawn(move || {
        loop {
            let _launch = crate::backend::ensure_backend();
            let Some(client) = Client::connect() else {
                handle.update(|s, _tx| {
                    s.status = "backend unreachable — retrying…".into();
                });
                std::thread::sleep(Duration::from_secs(3));
                continue;
            };
            if let Ok(mut guard) = crate::commands::client_cell().lock() {
                *guard = Some(client.clone());
            }
            handle.update(|s, _tx| {
                s.status = "connected".into();
            });
            {
                // Model catalog for the picker (upstream provider.listModels per driver).
                let mut options = Vec::new();
                let mut failed: Vec<&str> = Vec::new();
                for prov in ["commandcode", "codex", "devin", "claudeAgent"] {
                    let result = client.call(
                        "provider.listModels",
                        json!({"provider": prov, "instanceId": prov, "cwd": null}),
                    );
                    if result.is_none() {
                        failed.push(prov);
                    }
                    if let Some(v) = result {
                        let rows = v
                            .get("models")
                            .or_else(|| v.get("values"))
                            .and_then(serde_json::Value::as_array)
                            .cloned()
                            .unwrap_or_default();
                        for m in rows {
                            let slug = m.get("slug").and_then(serde_json::Value::as_str).unwrap_or("");
                            let name = m.get("name").and_then(serde_json::Value::as_str).unwrap_or("");
                            if !slug.is_empty() {
                                options.push(crate::state::ModelOption {
                                    provider: prov.to_string(),
                                    slug: slug.to_string(),
                                    name: if name.is_empty() { slug.to_string() } else { name.to_string() },
                                });
                            }
                        }
                    }
                }
                if !failed.is_empty() {
                    let names: Vec<String> = failed.iter().map(|p| p.to_string()).collect();
                    let names2 = names.clone();
                    handle.update(move |s, _tx| {
                        s.providers_failed = names2.clone();
                        for (i, p) in names.iter().enumerate() {
                            if s.toasts.iter().any(|t| t.title.contains(provider_display(p))) {
                                continue;
                            }
                            s.toasts.push(crate::state::ToastRow {
                                id: 100 + i as u64,
                                title: format!("{} provider status", provider_display(p)),
                                body: format!("{} CLI is not installed or not on PATH.", provider_display(p)),
                            });
                        }
                    });
                }
                if !options.is_empty() {
                    handle.update(move |s, _tx| {
                        s.models = options;
                        if s.model_slug.is_empty() {
                            if let Some(first) = s.models.iter().find(|m| m.slug == "deepseek/deepseek-v4.1-flash")
                                .or_else(|| s.models.iter().find(|m| m.provider == "commandcode" && m.slug.contains("flash")))
                                .or_else(|| s.models.iter().find(|m| m.provider == "commandcode"))
                                .or_else(|| s.models.first()) {
                                s.model_slug = first.slug.clone();
                                s.model_name = first.name.clone();
                            }
                        }
                    });
                }
            }
            if let Some(snap) = client.call("orchestration.getShellSnapshot", json!({})) {
                let first_thread = snap
                    .get("threads")
                    .and_then(serde_json::Value::as_array)
                    .and_then(|rows| rows.first())
                    .and_then(|t| t.get("id"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string);
                handle.update(move |s, _tx| {
                    state::apply_snapshot(s, &snap);
                });
                // upstream boots to the empty-thread home; no thread is auto-selected.
                let _ = first_thread;
            }
            {
                // upstream: provider CLI versions are probed in the background so
                // the settings rows and the update toast reflect reality.
                std::thread::spawn(|| {
                    crate::commands::send(crate::commands::ShellCommand::RefreshProviders);
                });
            }
            if let Ok(test_msg) = std::env::var("SYNARA_TEST_SEND") {
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_secs(3));
                    crate::commands::send(crate::commands::ShellCommand::SendMessage(test_msg));
                });
            }
            let (tx, rx) = channel::<()>();
            let streamer = client.clone();
            std::thread::spawn(move || {
                streamer.call_stream("orchestration.subscribeShell", json!({}), move |_values| {
                    let _ = tx.send(());
                });
            });
            {
                // Terminal output events stream the live scrollback into the dock pane.
                let term_streamer = client.clone();
                let term_handle = handle.clone();
                std::thread::spawn(move || {
                    term_streamer.call_stream("terminal.subscribeEvents", json!({}), move |values| {
                        for ev in &values {
                            let kind = ev.get("type").and_then(serde_json::Value::as_str).unwrap_or("");
                            if kind == "output" {
                                let data = ev
                                    .get("data")
                                    .and_then(serde_json::Value::as_str)
                                    .unwrap_or("")
                                    .to_string();
                                if data.is_empty() {
                                    continue;
                                }
                                term_handle.update(move |s, _tx| {
                                    s.terminal_output.push_str(&data);
                                    if s.terminal_output.len() > 200_000 {
                                        let cut = s.terminal_output.len() - 200_000;
                                        s.terminal_output.drain(..cut);
                                    }
                                });
                            } else if kind == "started" || kind == "restarted" {
                                let history = ev
                                    .get("snapshot")
                                    .and_then(|sn| sn.get("history"))
                                    .and_then(serde_json::Value::as_str)
                                    .unwrap_or("")
                                    .to_string();
                                term_handle.update(move |s, _tx| {
                                    s.terminal_output = history.clone();
                                });
                            } else if kind == "cleared" {
                                term_handle.update(|s, _tx| {
                                    s.terminal_output.clear();
                                });
                            }
                        }
                    });
                });
            }
            while rx.recv().is_ok() {
                let Some(snap) = client.call("orchestration.getShellSnapshot", json!({})) else {
                    continue;
                };
                handle.update(move |s, _tx| {
                    state::apply_snapshot(s, &snap);
                });
            }
            handle.update(|s, _tx| {
                s.status = "connection dropped — reconnecting…".into();
            });
            std::thread::sleep(Duration::from_secs(1));
        }
    });
}
