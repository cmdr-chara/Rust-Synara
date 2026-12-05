//! Bridge between the blocking WS-RPC backend client and the rune app state.
//! A background thread owns the socket lifecycle: connect, fetch the shell
//! snapshot, subscribe to shell events, refetch on each event, reconnect on
//! drop. Mutations reach the UI through `AppHandle::update`.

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
            if let Some(snap) = client.call("orchestration.getShellSnapshot", json!({})) {
                handle.update(move |s, _tx| {
                    state::apply_snapshot(s, &snap);
                });
            }
            let (tx, rx) = channel::<()>();
            let streamer = client.clone();
            std::thread::spawn(move || {
                streamer.call_stream("orchestration.subscribeShell", json!({}), move |_values| {
                    let _ = tx.send(());
                });
            });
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
