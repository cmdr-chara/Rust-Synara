use super::workspace::{show, Mode};
use super::{close_sidebar_palette, SidebarPaletteRow, SidebarPaletteTarget};
use crate::accounts::{provider_display_name, provider_enabled};
use crate::commands::{now_iso, open_thread, push_error_toast, send, ShellCommand};
use crate::ws_client::{Client, RpcFailure};
use crate::ShellState;
use serde_json::{json, Value};
use uuid::Uuid;

#[derive(Default)]
pub(super) struct State {
    pending: Option<String>,
    entries: Vec<SidebarPaletteRow>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Choice {
    Review(Value),
    Copy(Value),
    Open(String),
    Provider(String, String),
    Resume(Value),
}

pub(crate) enum Request {
    Catalog(Vec<String>, Vec<(String, String)>),
    Copy(Value),
    Resume(Value, String),
}

fn row(choice: Choice, title: String, meta: String, snippet: Option<String>) -> SidebarPaletteRow {
    SidebarPaletteRow {
        target: SidebarPaletteTarget::Import(choice),
        group: "Import chat",
        title,
        meta,
        snippet,
        score: 0,
        recency: String::new(),
    }
}

fn request(s: &mut ShellState, request: Request, message: &str) {
    let id = Uuid::new_v4().to_string();
    s.workspace_palette.import.pending = Some(id.clone());
    s.workspace_palette.message = message.into();
    send(ShellCommand::ImportChat(id, request));
}

pub(crate) fn open(s: &mut ShellState, tx: &mut rune::Tx) {
    show(s, Mode::Import, tx);
    let providers = ["codex", "claudeAgent", "devinCloud"]
        .into_iter()
        .filter(|p| {
            provider_enabled(s, p)
                && (*p != "devinCloud"
                    || s.provider_rows
                        .iter()
                        .any(|r| r.provider == *p && r.installed))
        })
        .map(str::to_owned)
        .collect();
    let accounts = s
        .provider_account_options
        .iter()
        .filter(|account| {
            account.enabled
                && provider_enabled(s, &account.provider)
                && matches!(
                    account.provider.as_str(),
                    "cursor" | "omp" | "opencode" | "droid"
                )
        })
        .map(|a| (a.provider.clone(), a.instance_id.clone()))
        .collect();
    request(
        s,
        Request::Catalog(providers, accounts),
        "Looking for chats…",
    );
}

fn catalog(s: &ShellState, value: &Value) -> Vec<SidebarPaletteRow> {
    let mut rows = Vec::new();
    for project in value["projects"].as_array().into_iter().flatten() {
        for item in project["threads"].as_array().into_iter().flatten() {
            let Some(provider) = item["provider"].as_str() else {
                continue;
            };
            let label = match provider {
                "devinCloud" => "Devin Cloud",
                "claudeAgent" => "Claude Code",
                other => provider_display_name(other),
            };
            let title = item["title"].as_str().unwrap_or(label).to_owned();
            let choice = if let Some(id) = item["importedThreadId"].as_str() {
                Choice::Open(id.to_string())
            } else if item["alreadyImported"] == true {
                continue;
            } else {
                let mut payload = json!({"projectKey":project["key"],"threadKey":item["key"]});
                if let Some(space) = &s.active_space_id {
                    payload["spaceId"] = json!(space);
                }
                Choice::Review(
                    json!({"payload":payload,"title":title,"folder":project["workspaceRoot"],
                    "exists":project["directoryExists"],"cloud":provider=="devinCloud"}),
                )
            };
            let mut meta = label.to_owned();
            if let Some(account) = item["accountLabel"].as_str() {
                meta.push_str(&format!(" · {account}"));
            }
            if matches!(choice, Choice::Open(_)) {
                meta.push_str(" · Imported");
            }
            let snippet = format!(
                "{} · {}",
                project["title"].as_str().unwrap_or_default(),
                item["externalId"].as_str().unwrap_or_default()
            );
            let mut entry = row(choice, title, meta, Some(snippet));
            entry.recency = item["updatedAt"].as_str().unwrap_or_default().to_string();
            rows.push(entry);
        }
    }
    rows.sort_by(|a, b| b.recency.cmp(&a.recency));
    for account in &s.provider_account_options {
        let provider = &account.provider;
        if account.enabled
            && provider_enabled(s, provider)
            && value["directImports"].as_array().is_some_and(|accounts| {
                accounts
                    .iter()
                    .any(|v| v["provider"] == *provider && v["instanceId"] == account.instance_id)
            })
        {
            rows.push(row(
                Choice::Provider(provider.clone(), account.instance_id.clone()),
                format!("Import from {}", provider_display_name(provider)),
                account.label.clone(),
                None,
            ));
        }
    }
    rows
}

pub(super) fn rows(s: &ShellState) -> Vec<SidebarPaletteRow> {
    let state = &s.workspace_palette.import;
    if state.pending.is_some() {
        return Vec::new();
    }
    let query = s.sidebar_palette_input.text.trim().to_lowercase();
    state
        .entries
        .iter()
        .filter(|r| {
            s.workspace_palette.mode == Mode::ImportId
                || query.is_empty()
                || [&r.title, &r.meta]
                    .iter()
                    .any(|v| v.to_lowercase().contains(&query))
                || r.snippet
                    .as_ref()
                    .is_some_and(|v| v.to_lowercase().contains(&query))
        })
        .take(60)
        .cloned()
        .collect()
}

pub(super) fn activate(s: &mut ShellState, choice: Choice, tx: &mut rune::Tx) {
    if s.workspace_palette.import.pending.is_some() {
        return;
    }
    match choice {
        Choice::Open(id) => {
            close_sidebar_palette(s);
            open_thread(s, id, tx);
        }
        Choice::Review(item) => {
            show(s, Mode::ImportReview, tx);
            let folder = item["folder"].as_str().unwrap_or_default();
            let title = item["title"].as_str().unwrap_or_default();
            let mut entries = Vec::new();
            let payload = &item["payload"];
            if item["exists"] == true {
                let description = if item["cloud"] == true {
                    "Devin Cloud"
                } else {
                    "Independent history copy"
                };
                entries.push(row(
                    Choice::Copy(payload.clone()),
                    "Import chat".into(),
                    description.into(),
                    Some(format!("{title} · {folder}")),
                ));
            } else {
                entries.push(row(
                    Choice::Copy(payload.clone()),
                    "History only".into(),
                    title.into(),
                    Some(folder.into()),
                ));
            }
            if item["cloud"] != true {
                for project in s.projects.iter().filter(|p| {
                    p.kind == "project"
                        && !p.root.is_empty()
                        && p.root != folder
                        && s.project_in_space(p)
                }) {
                    let mut target = payload.clone();
                    target["workspaceRoot"] = json!(project.root);
                    entries.push(row(
                        Choice::Copy(target),
                        format!("Import into {}", project.name),
                        "History copy".into(),
                        Some(project.root.clone()),
                    ));
                }
            }
            s.workspace_palette.import.entries = entries;
        }
        Choice::Copy(payload) => request(s, Request::Copy(payload), "Importing chat…"),
        Choice::Provider(provider, instance) => {
            show(s, Mode::ImportId, tx);
            let mut entries = Vec::new();
            for project in s
                .projects
                .iter()
                .filter(|p| p.kind == "project" && s.project_in_space(p))
            {
                for model in s.models.iter().filter(|m| {
                    m.provider == provider
                        && crate::picker::model_available_for_instance(
                            s, &provider, &m.slug, &instance,
                        )
                }) {
                    let target = json!({"projectId":project.id,"modelSelection":{"provider":provider,"instanceId":instance,"model":model.slug},
                        "envMode":s.general.default_mode,"runtimeMode":s.runtime_mode});
                    entries.push(row(
                        Choice::Resume(target),
                        format!("Import into {}", project.name),
                        model.name.clone(),
                        None,
                    ));
                }
            }
            s.workspace_palette.message = format!(
                "Add a project and select a {} model to import.",
                provider_display_name(&provider)
            );
            s.workspace_palette.import.entries = entries;
        }
        Choice::Resume(target) => {
            let id = s.sidebar_palette_input.text.trim().to_string();
            if id.is_empty()
                || id.len() > 512
                || id.contains(['/', '\\', '\0'])
                || matches!(id.as_str(), "." | "..")
            {
                push_error_toast(s, "Import chat", "Enter a valid session ID.");
                return;
            }
            request(s, Request::Resume(target, id), "Importing chat…");
        }
    }
}

pub(crate) fn execute(client: &Client, request: Request) -> Result<Value, String> {
    let result = match request {
        Request::Catalog(providers, accounts) => {
            let mut catalog = client
                .call_result(
                    "orchestration.listProjectImports",
                    json!({"providers":providers,"includeSessionIds":true}),
                )?
                .ok_or("The server returned an empty import catalog.")?;
            let mut supported = Vec::new();
            for (provider, instance) in accounts {
                let caps = client.call(
                    "provider.getComposerCapabilities",
                    json!({"provider":provider,"instanceId":instance}),
                );
                if caps.is_some_and(|value| value["supportsThreadImport"] == true) {
                    supported.push(json!({"provider":provider,"instanceId":instance}));
                }
            }
            catalog["directImports"] = json!(supported);
            Ok(Some(catalog))
        }
        Request::Copy(payload) => client.call_result("orchestration.importProject", payload),
        Request::Resume(mut create, external_id) => {
            let tid = Uuid::new_v4().to_string();
            let suffix = external_id
                .chars()
                .rev()
                .take(8)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<String>();
            let provider = provider_display_name(
                create["modelSelection"]["provider"]
                    .as_str()
                    .unwrap_or_default(),
            );
            create["type"] = json!("thread.create");
            create["threadId"] = json!(tid);
            create["commandId"] = json!(Uuid::new_v4().to_string());
            create["title"] = json!(format!("Imported {provider} session {suffix}"));
            create["createdAt"] = json!(now_iso());
            client.call_result("orchestration.dispatchCommand", create)?;
            let result = client.call_result_with_chunks(
                "orchestration.importThread",
                json!({"threadId":tid,"externalId":external_id}),
                |_| {},
            );
            finish_resume(result, || {
                client
                    .call_result(
                        "orchestration.dispatchCommand",
                        json!({
                            "type":"thread.delete", "commandId":Uuid::new_v4().to_string(),
                            "threadId":tid, "createdAt":now_iso()
                        }),
                    )
                    .map(|_| ())
            })
        }
    };
    result?.ok_or_else(|| "The server returned an empty import response.".into())
}

// A lost acknowledgement can hide a successful import. Only discard a
// new thread when the server confirmed rejection.
fn finish_resume(
    result: Result<Option<Value>, RpcFailure>,
    remove: impl FnOnce() -> Result<(), String>,
) -> Result<Option<Value>, String> {
    match result {
        Err(RpcFailure::Rejected(reason)) => {
            remove()
                .map_err(|error| format!("{reason}. Could not remove the new thread: {error}"))?;
            Err(reason)
        }
        other => other.map_err(RpcFailure::message),
    }
}

#[test]
fn lost_import_acknowledgements_preserve_the_new_thread() {
    for error in ["timed out", "connection closed", "worker interrupted"] {
        let result = Err(RpcFailure::Unconfirmed(error.into()));
        assert_eq!(
            finish_resume(result, || panic!("unexpected delete")),
            Err(error.into())
        );
    }
    let mut removed = false;
    let result = finish_resume(Err(RpcFailure::Rejected("rejected".into())), || {
        removed = true;
        Ok(())
    });
    assert!(removed);
    assert_eq!(result, Err("rejected".into()));
}

pub(crate) fn receive(
    s: &mut ShellState,
    id: String,
    result: Result<Value, String>,
    tx: &mut rune::Tx,
) {
    if s.workspace_palette.import.pending.as_ref() != Some(&id) {
        return;
    }
    s.workspace_palette.import.pending = None;
    match result {
        Err(error) => {
            s.workspace_palette.message = error.clone();
            push_error_toast(s, "Could not import chat", &error);
        }
        Ok(value) => {
            if let Some(tid) = value["threadId"].as_str() {
                close_sidebar_palette(s);
                open_thread(s, tid.to_string(), tx);
                return;
            }
            s.workspace_palette.import.entries = catalog(s, &value);
            s.workspace_palette.message = "No matching chats".into();
            for source in value["sources"].as_array().into_iter().flatten() {
                if let Some(message) = source["error"].as_str() {
                    push_error_toast(s, "Could not load chats", message);
                }
            }
        }
    }
}
