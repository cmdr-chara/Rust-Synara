//! Keep one detail stream per visible conversation, shared across windows.
use super::{detail_message_rows, send, AppHandle, Client, ShellCommand, ShellState};
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;

const TAG: &str = "orchestration.subscribeThread";

pub(crate) fn sync(s: &ShellState) {
    let mut ids = Vec::new();
    if let Some(layout) = crate::split_chat::active(s) {
        ids.extend(layout.threads().cloned());
    } else if let Some(id) = &s.selected_thread {
        ids.push(id.clone());
    }
    if !s.sidechat_thread_id.is_empty() {
        ids.push(s.sidechat_thread_id.clone());
    }
    #[cfg(target_os = "macos")]
    ids.extend(s.quick_chat.visible_thread().cloned());
    #[cfg(target_os = "macos")]
    ids.extend(s.island.thread().cloned());
    ids.extend(s.mates.visible_thread().cloned());
    send(ShellCommand::WatchThreads(ids));
}

struct Subscription {
    client: Arc<Client>,
    request: String,
    _lifetime: Arc<()>,
}

#[derive(Default)]
pub(super) struct Subscriptions(HashMap<String, Subscription>);

impl Subscriptions {
    pub(super) fn reconcile(
        &mut self,
        client: &Arc<Client>,
        handle: &AppHandle<ShellState>,
        ids: Vec<String>,
    ) {
        self.0.retain(|id, sub| {
            if ids.contains(id)
                && Arc::ptr_eq(client, &sub.client)
                && client.stream_pending(&sub.request)
            {
                return true;
            }
            sub.client.interrupt_stream(&sub.request);
            false
        });
        for id in ids {
            if self.0.contains_key(&id) {
                continue;
            }
            let payload = json!({"threadId": id});
            let Some((request, rx)) = client.request(TAG, payload.clone()) else {
                continue;
            };
            let lifetime = Arc::new(());
            let active = Arc::downgrade(&lifetime);
            self.0.insert(
                id.clone(),
                Subscription {
                    client: client.clone(),
                    request: request.clone(),
                    _lifetime: lifetime,
                },
            );
            let client = client.clone();
            let handle = handle.clone();
            std::thread::spawn(move || {
                client.read_stream(TAG, request, rx, |values| {
                    if active.upgrade().is_none() {
                        return;
                    }
                    // The initial chunk already contains a full snapshot.
                    let detail = values
                        .last()
                        .and_then(|chunk| chunk.get("snapshot"))
                        .cloned()
                        .or_else(|| {
                            client.call("orchestration.getThreadDetailSnapshot", payload.clone())
                        });
                    let Some(detail) = detail else { return };
                    let id = id.clone();
                    let active = active.clone();
                    handle.update(move |s, _| {
                        if active.upgrade().is_none() || detail["thread"]["id"] != id {
                            return;
                        }
                        #[cfg(target_os = "macos")]
                        s.quick_chat.update(&id, &detail);
                        #[cfg(target_os = "macos")]
                        crate::island::update(s, &id, &detail);
                        s.mates.detail(&id, &detail);
                        if s.sidechat_thread_id == id {
                            s.sidechat_messages = detail_message_rows(&detail);
                            s.sidechat_loading = false;
                        }
                        if s.selected_thread.as_ref() == Some(&id) {
                            crate::state::apply_thread_detail(s, &detail);
                        } else if crate::split_chat::contains(s, &id) {
                            s.split_chat
                                .history
                                .insert(id, detail_message_rows(&detail));
                        }
                    });
                });
            });
        }
    }
}
