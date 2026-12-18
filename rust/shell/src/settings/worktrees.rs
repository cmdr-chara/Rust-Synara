use super::{action_row, col, set_card, set_subhead, settings_caption, El, Kit, ShellState};
use crate::{
    commands::{self, ShellCommand},
    ws_client::Client,
};
use rune::AppHandle;
use serde::Deserialize;
use serde_json::json;
use std::{collections::BTreeSet, sync::Arc};

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Checkout {
    workspace_root: String,
    path: String,
}

#[derive(Default)]
pub(crate) struct State {
    rows: Vec<Checkout>,
    busy: bool,
    error: Option<String>,
    pending: Option<Removal>,
}

impl State {
    pub(crate) fn confirming(&self) -> bool {
        self.pending.is_some()
    }
}

fn linked(path: &str, associated: &str, target: &str) -> bool {
    !target.is_empty()
        && [path, associated].iter().any(|path| {
            path.trim_matches(|c: char| c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}'))
                == target
        })
}

#[derive(PartialEq, Eq)]
pub(crate) struct Removal {
    checkout: Checkout,
    active: BTreeSet<String>,
    archived: BTreeSet<String>,
}

fn list(client: &Client) -> Result<Vec<Checkout>, String> {
    let reply = client
        .call_result("server.listWorktrees", json!({}))?
        .ok_or("Unable to load worktrees.")?;
    serde_json::from_value(reply["worktrees"].clone()).map_err(|e| e.to_string())
}

fn verify(client: &Client, checkout: Checkout) -> Result<Removal, String> {
    if !list(client)?.contains(&checkout) {
        return Err("This worktree is no longer managed by Synara.".into());
    }
    let snapshot = client
        .call_result("orchestration.getShellSnapshot", json!({}))?
        .ok_or("Could not verify conversations.")?;
    let mut removal = Removal {
        checkout,
        active: Default::default(),
        archived: Default::default(),
    };
    for row in snapshot["threads"]
        .as_array()
        .ok_or("Could not verify conversations.")?
    {
        if row["deletedAt"].is_null()
            && linked(
                row["worktreePath"].as_str().unwrap_or_default(),
                row["associatedWorktreePath"].as_str().unwrap_or_default(),
                &removal.checkout.path,
            )
        {
            let set = if row["archivedAt"].is_null() {
                &mut removal.active
            } else {
                &mut removal.archived
            };
            set.insert(
                row["id"]
                    .as_str()
                    .ok_or("Missing conversation ID.")?
                    .to_owned(),
            );
        }
    }
    Ok(removal)
}

pub(crate) enum Request {
    List,
    Verify(Checkout),
    Remove(Removal),
}

impl Request {
    pub(crate) fn execute(self, client: &Arc<Client>, handle: &AppHandle<ShellState>) {
        if let Err(error) = self.run(client, handle) {
            handle.update(move |s, _| failed(s, &error));
        }
    }

    fn run(self, client: &Arc<Client>, handle: &AppHandle<ShellState>) -> Result<(), String> {
        let removal = match self {
            Self::List => {
                let rows = list(client)?;
                handle.update(move |s, _| {
                    s.worktrees.rows = rows;
                    s.worktrees.busy = false;
                });
                return Ok(());
            }
            Self::Verify(checkout) => verify(client, checkout)?,
            Self::Remove(approved) => {
                let latest = verify(client, approved.checkout.clone())?;
                if latest == approved {
                    for id in latest.archived {
                        commands::try_delete_thread(
                            client,
                            handle,
                            id,
                            Some(&latest.checkout.path),
                        )?;
                    }
                    let checkout = latest.checkout;
                    client.call_result(
                        "git.removeWorktree",
                        json!({
                            "cwd":checkout.workspace_root,"path":checkout.path,"force":true
                        }),
                    )?;
                    handle.update(move |s, _| {
                        s.worktrees.busy = false;
                        s.worktrees.rows.retain(|row| row != &checkout);
                        commands::push_error_toast(s, "Worktree deleted", &checkout.path);
                        refresh(s);
                    });
                    return Ok(());
                }
                latest
            }
        };
        handle.update(move |s, _| {
            s.worktrees.busy = false;
            if s.surface == "settings" && s.settings_section == "worktrees" {
                s.worktrees.pending = Some(removal);
            }
        });
        Ok(())
    }
}

fn start(s: &mut ShellState, request: Request) {
    if !s.worktrees.busy {
        s.worktrees.busy = true;
        s.worktrees.error = None;
        commands::send(ShellCommand::Worktrees(request));
    }
}

pub(super) fn refresh(s: &mut ShellState) {
    start(s, Request::List);
}

pub(crate) fn failed(s: &mut ShellState, error: &str) {
    s.worktrees.busy = false;
    s.worktrees.error = Some(error.into());
}

pub(crate) fn cancel(s: &mut ShellState) {
    s.worktrees.pending = None;
}

pub(crate) fn confirmation(s: &ShellState, k: &Kit, width: f32, height: f32) -> Option<El> {
    let removal = s.worktrees.pending.as_ref()?;
    let name = commands::format_worktree_path_for_display(&removal.checkout.path);
    let archived = removal.archived.len();
    let active = removal.active.len();
    let description = if active + archived == 0 {
        "This removes the Git worktree from disk.".into()
    } else {
        let warning = if archived > 0 {
            "Archived conversations will be deleted first."
        } else {
            "Deleting it can break reopening those chats in the same workspace."
        };
        let noun = if active + archived == 1 {
            "conversation is"
        } else {
            "conversations are"
        };
        format!("{active} active and {archived} archived {noun} linked to this worktree.\n{warning}\n\nDelete the worktree anyway?")
    };
    Some(crate::project_menu::confirmation_overlay(
        s,
        k,
        width,
        height,
        format!("Delete worktree \"{name}\"?"),
        description,
        cancel,
        |s| {
            if let Some(removal) = s.worktrees.pending.take() {
                start(s, Request::Remove(removal));
            }
        },
    ))
}

pub(super) fn panel(s: &ShellState, k: &Kit, scale: f32) -> El {
    let state = &s.worktrees;
    let mut panel = col().key("managed-worktrees").w_full();
    if let Some(error) = &state.error {
        panel = panel.child(action_row("Worktrees", error, "Retry", k, false, refresh));
    } else if state.rows.is_empty() {
        return settings_caption(
            if state.busy {
                "Loading worktrees…"
            } else {
                "No app-managed worktrees found yet."
            },
            k,
        );
    }
    let mut roots = BTreeSet::new();
    for checkout in &state.rows {
        let root = &checkout.workspace_root;
        if !roots.insert(root) {
            continue;
        }
        let rows = state
            .rows
            .iter()
            .filter(|row| &row.workspace_root == root)
            .map(|row| {
                let titles = s
                    .threads
                    .iter()
                    .filter(|thread| {
                        thread.deleted_at.is_empty()
                            && linked(
                                &thread.worktree_path,
                                &thread.associated_worktree_path,
                                &row.path,
                            )
                    })
                    .map(|thread| thread.title.as_str())
                    .collect::<Vec<_>>();
                let conversations = if titles.is_empty() {
                    "No conversations linked to this worktree.".to_owned()
                } else {
                    format!(
                        "{}\nLinked conversations exist. Deleting will ask for confirmation.",
                        titles.join("\n")
                    )
                };
                let caption = format!("{}\nConversations\n{conversations}", row.path);
                let target = row.clone();
                action_row("Worktree", &caption, "Delete", k, state.busy, move |s| {
                    start(s, Request::Verify(target.clone()));
                })
                .key(format!("managed-{}", row.path))
            })
            .collect();
        panel = panel.child(set_subhead(root, k)).child(set_card(
            &format!("managed-group-{root}"),
            k,
            scale,
            rows,
        ));
    }
    panel
}
