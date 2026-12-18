//! A canvas draft belongs to the open document, even if a workspace thread is selected.
use super::*;

pub(crate) fn linked_threads(work: &Value) -> Vec<String> {
    let mut chats: Vec<_> = work["chats"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|chat| {
            Some((
                chat["usedAt"].as_str().unwrap_or_default(),
                chat["threadId"].as_str()?,
            ))
        })
        .collect();
    chats.sort_by(|a, b| b.0.cmp(a.0));
    let mut ids: Vec<_> = chats.into_iter().map(|(_, id)| id.to_owned()).collect();
    if ids.is_empty() {
        ids.extend(
            work["chatThreadIds"]
                .as_array()
                .into_iter()
                .flatten()
                .rev()
                .filter_map(|id| id.as_str().map(str::to_owned)),
        );
    }
    ids
}

pub(crate) fn restore(s: &mut ShellState) {
    let latest = s.canvas.chat_ids.iter().find(|id| {
        s.threads
            .iter()
            .any(|thread| thread.id == **id && thread.archived_at.is_empty())
    });
    if let Some(id) = latest {
        select(s, id.clone());
    }
}

pub(crate) fn select(s: &mut ShellState, thread: String) {
    s.canvas.menu = None;
    s.canvas.chat_id = Some(thread.clone());
    send(ShellCommand::CanvasOpenChat {
        work: s.canvas.active_work_id.clone(),
        thread,
    });
}

pub struct Request {
    work: String,
    project: Option<String>,
    home: String,
    thread: Option<String>,
    page: String,
    items: Vec<Value>,
    text: String,
    attachments: Vec<String>,
}

pub fn submit(s: &mut ShellState) {
    let cs = &s.canvas;
    if cs.read_only || cs.sending || (cs.prompt.text.trim().is_empty() && cs.attachments.is_empty())
    {
        return;
    }
    let Some(page) = cs.active_page() else { return };
    let project = s.projects.iter().find(|p| match &cs.project_id {
        Some(id) => p.id == *id,
        None => {
            crate::state::project_is_home_chat_container(p, &s.home_dir, &s.chat_workspace_root)
        }
    });
    if project.is_none() && (cs.project_id.is_some() || s.home_dir.is_empty()) {
        push_error_toast(
            s,
            "Message not sent",
            "The associated project or home chat is unavailable.",
        );
        return;
    }
    let items = cs
        .chat_selection()
        .into_iter()
        .map(|id| {
            json!({
                "frameId": id, "layerId":cs.selected_layer_id
            })
        })
        .collect();
    let request = Request {
        work: cs.active_work_id.clone(),
        project: project.map(|p| p.id.clone()),
        home: s.home_dir.clone(),
        thread: cs.chat_id.clone(),
        page: page.id.clone(),
        items,
        text: cs.prompt.text.clone(),
        attachments: cs.attachments.clone(),
    };
    s.canvas.sending = true;
    send(ShellCommand::CanvasSend(request));
}

impl Request {
    fn resolve_project(&self, client: &Client) -> Result<String, String> {
        if let Some(id) = &self.project {
            return Ok(id.clone());
        }
        // Like the web composer, create the Home chat container on first use.
        // A concurrent first send can claim the same root before this request.
        let id = uuid();
        let create = json!({
            "type":"project.create", "commandId":uuid(), "projectId":id,
            "kind":"chat", "title":"Home", "workspaceRoot":self.home, "createdAt":now_iso()
        });
        let failure = match client.call_result("orchestration.dispatchCommand", create) {
            Ok(Some(_)) => return Ok(id),
            Ok(None) => "Missing Home project confirmation.".to_owned(),
            Err(error) => error,
        };
        let snapshot = client.call("orchestration.getShellSnapshot", json!({}));
        snapshot
            .as_ref()
            .and_then(|snap| snap["projects"].as_array())
            .and_then(|rows| {
                rows.iter()
                    .find(|p| p["kind"] == "chat" && p["workspaceRoot"] == self.home)
            })
            .and_then(|p| p["id"].as_str())
            .map(str::to_owned)
            .ok_or(failure)
    }

    pub(super) fn failed(self, handle: &AppHandle<ShellState>, error: String) {
        handle.update(move |s, _| {
            if s.canvas.active_work_id == self.work {
                s.canvas.sending = false;
                s.canvas.chat_id = self.thread;
            }
            push_error_toast(s, "Message not sent", &error);
        });
    }

    fn start(
        &mut self,
        client: &Arc<Client>,
        handle: &AppHandle<ShellState>,
    ) -> Result<String, String> {
        let selection = model_selection_for_thread(handle, self.thread.clone());
        if !model_selection_provider_enabled(handle, &selection) {
            return Err("Provider is disabled in Synara settings.".into());
        }
        let tid = match &self.thread {
            Some(id) => id.clone(),
            None => {
                let title: String = if self.text.trim().is_empty() {
                    "New chat".into()
                } else {
                    self.text.chars().take(40).collect()
                };
                let project = self.resolve_project(client)?;
                let id = dispatch_thread_create(client, handle, &project, &title, None)?;
                self.thread = Some(id.clone());
                id
            }
        };
        let mut payload = json!({"threadId":tid,"workId":self.work,"pageId":self.page});
        client
            .call_result("canvas.bindChat", payload.clone())?
            .ok_or("Missing chat binding.")?;
        payload["items"] = json!(self.items);
        client
            .call_result("canvas.setChatSelection", payload)?
            .ok_or("Missing selection confirmation.")?;
        let attachments = upload_pasted_images(&tid, &self.attachments)?;
        let command = turn_command(handle, &tid, &self.text, attachments, selection);
        client
            .call_result("orchestration.dispatchCommand", command)?
            .ok_or("Missing send confirmation.")?;
        Ok(tid)
    }

    pub(super) fn run(mut self, client: &Arc<Client>, handle: &AppHandle<ShellState>) {
        match self.start(client, handle) {
            Ok(tid) => {
                let work = self.work;
                refresh_shell_snapshot(client, handle);
                let linked = tid.clone();
                open_thread(client, handle, tid, Some(work.clone()));
                handle.update(move |s, _| {
                    if s.canvas.active_work_id == work {
                        s.canvas.chat_ids.retain(|id| id != &linked);
                        s.canvas.chat_ids.insert(0, linked);
                        s.canvas.sending = false;
                        if s.canvas.prompt.text == self.text {
                            s.canvas.prompt = Default::default();
                            s.canvas.attachments.clear();
                        }
                    }
                });
            }
            Err(error) => self.failed(handle, error),
        }
    }
}
