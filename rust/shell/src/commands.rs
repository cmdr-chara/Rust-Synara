//! UI→backend command channel. Click handlers are non-blocking: they push a
//! command here, and a dedicated executor thread performs the blocking RPCs
//! against the shared client published by the bridge.

use crate::state::ShellState;
use crate::ws_client::Client;
use rune::AppHandle;
use serde_json::{Value, json};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};

pub enum ShellCommand {
    OpenThread(String),
    SendMessage(String),
    NewThread,
}

static CMD_TX: OnceLock<Sender<ShellCommand>> = OnceLock::new();
static CLIENT_CELL: OnceLock<Arc<Mutex<Option<Arc<Client>>>>> = OnceLock::new();

pub fn client_cell() -> Arc<Mutex<Option<Arc<Client>>>> {
    CLIENT_CELL
        .get_or_init(|| Arc::new(Mutex::new(None)))
        .clone()
}

pub fn shared_client() -> Option<Arc<Client>> {
    client_cell().lock().ok()?.clone()
}

pub fn send(cmd: ShellCommand) {
    if let Some(tx) = CMD_TX.get() {
        let _ = tx.send(cmd);
    }
}

fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn uuid() -> String {
    uuid::Uuid::new_v4().to_string()
}

pub fn start_executor(handle: AppHandle<ShellState>) {
    let (tx, rx) = channel::<ShellCommand>();
    let _ = CMD_TX.set(tx);
    std::thread::spawn(move || {
        for cmd in rx {
            let Some(client) = shared_client() else {
                continue;
            };
            match cmd {
                ShellCommand::OpenThread(tid) => open_thread(&client, &handle, tid),
                ShellCommand::NewThread => {
                    handle.update(|s, _tx| {
                        s.selected_thread = None;
                        s.messages.clear();
                    });
                }
                ShellCommand::SendMessage(text) => send_message(&client, &handle, text),
            }
        }
    });
}

fn open_thread(client: &Arc<Client>, handle: &AppHandle<ShellState>, tid: String) {
    handle.update({
        let tid = tid.clone();
        move |s, _tx| {
            s.selected_thread = Some(tid);
            s.messages.clear();
            s.status = "loading thread…".into();
        }
    });
    let payload = json!({"threadId": tid});
    if let Some(detail) = client.call("orchestration.getThreadDetailSnapshot", payload.clone()) {
        dump_detail_once(&detail);
        let tid2 = tid.clone();
        handle.update(move |s, _tx| {
            if s.selected_thread.as_deref() == Some(tid2.as_str()) {
                crate::state::apply_thread_detail(s, &detail);
                s.status = "connected".into();
            }
        });
    }
    // Live subscription: each chunk triggers a detail refetch.
    let client = client.clone();
    let handle = handle.clone();
    std::thread::spawn(move || {
        let stream_client = client.clone();
        let fetch_client = client.clone();
        let stream_payload = payload.clone();
        stream_client.call_stream("orchestration.subscribeThread", stream_payload.clone(), move |_values| {
            if let Some(detail) =
                fetch_client.call("orchestration.getThreadDetailSnapshot", stream_payload.clone())
            {
                let tid3 = payload
                    .get("threadId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                handle.update(move |s, _tx| {
                    if s.selected_thread.as_deref() == Some(tid3.as_str()) {
                        crate::state::apply_thread_detail(s, &detail);
                    }
                });
            }
        });
    });
}

fn send_message(client: &Arc<Client>, handle: &AppHandle<ShellState>, text: String) {
    let tid = handle_thread_target(handle);
    let Some(tid) = tid else {
        // No thread selected: create one first (upstream auto-creates Scratch
        // project + thread). TODO: full upstream flow; for now require a thread.
        handle.update(|s, _tx| {
            s.status = "select a thread first (auto-create pending)".into();
        });
        return;
    };
    let cmd = json!({
        "type": "thread.turn.start",
        "commandId": uuid(),
        "threadId": tid,
        "message": {
            "messageId": uuid(),
            "role": "user",
            "text": text,
            "attachments": [],
        },
        "runtimeMode": "full-access",
        "interactionMode": "default",
        "createdAt": now_iso(),
    });
    let result = client.call_result("orchestration.dispatchCommand", cmd);
    handle.update(move |s, _tx| match result {
        Ok(Some(_)) => {
            s.status = "sent".into();
        }
        Ok(None) => {
            s.status = "send failed: empty reply".into();
        }
        Err(e) => {
            s.status = format!("send failed: {e}");
        }
    });
}

fn handle_thread_target(handle: &AppHandle<ShellState>) -> Option<String> {
    let (tx, rx) = channel();
    handle.update(move |s, _tx| {
        let _ = tx.send(s.selected_thread.clone());
    });
    rx.recv().ok().flatten()
}

fn dump_detail_once(detail: &Value) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static DUMPED: AtomicBool = AtomicBool::new(false);
    if DUMPED.swap(true, Ordering::SeqCst) {
        return;
    }
    if let Ok(pretty) = serde_json::to_string_pretty(detail) {
        let _ = std::fs::write("/tmp/thread-detail.json", pretty);
    }
}
