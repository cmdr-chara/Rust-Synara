use super::{El, Kit, ShellState, action_row, set_card, settings_caption};
use crate::commands::{self, ShellCommand};
use serde_json::{Value, json};

#[derive(Default)]
pub(crate) struct State {
    pub(crate) has_messages: bool,
    pub(crate) confirming: bool,
    pub(crate) expanded: bool,
    repairing: bool,
}

fn available(s: &ShellState) -> bool {
    s.threads_hydrated
        && !s.projects.is_empty()
        && (s.threads.is_empty() || !s.recovery.has_messages)
}

pub(super) fn panel(s: &ShellState, k: &Kit, scale: f32) -> El {
    let offered = available(s);
    let status = if offered {
        "Visible because projects exist but no chat history is currently available."
    } else {
        "Shown automatically only when recovery actions are relevant."
    };
    let mut rows = vec![action_row(
        "Recovery tools",
        &format!(
            "Rebuild local project indexes without clearing existing chats when the local state gets out of sync.\n{status}"
        ),
        if s.recovery.repairing {
            "Repairing..."
        } else {
            "Repair state"
        },
        k,
        !offered || s.recovery.repairing,
        |s| s.recovery.confirming = available(s) && !s.recovery.repairing,
    )];
    if offered {
        rows.push(super::set_row_action(
            "What this does",
            "",
            if s.recovery.expanded { "Hide" } else { "Show" },
            k,
            |s| s.recovery.expanded = !s.recovery.expanded,
        ));
        if s.recovery.expanded {
            rows.push(settings_caption(
                "Rebuilds local project indexes and refreshes project snapshots. Existing chats stay in place.", k,
            ));
        }
    }
    set_card("sb-adv-recovery", k, scale, rows)
}

pub(crate) fn confirmation(s: &ShellState, k: &Kit, width: f32, height: f32) -> El {
    crate::project_menu::confirmation_overlay(
        s, k, width, height,
        "Repair local state?".into(),
        "This rebuilds local project indexes and refreshes project snapshots. It keeps existing chats in place, but it may take a moment.".into(),
        |s| s.recovery.confirming = false,
        |s| {
            s.recovery.confirming = false;
            if available(s) && !s.recovery.repairing {
                s.recovery.repairing = true;
                commands::send(ShellCommand::RepairState);
            }
        },
    )
}

pub(crate) fn repair(client: &crate::ws_client::Client) -> Result<Value, String> {
    // Use the current shell projection for the rail. The repair response
    // contains full threads, including deleted ones, and lacks provider rows.
    client
        .call_result("orchestration.repairState", json!({}))?
        .filter(|v| v["threads"].is_array())
        .ok_or("The server did not confirm the repair.")?;
    client
        .call_result("orchestration.getShellSnapshot", json!({}))?
        .filter(|v| v["projects"].is_array() && v["threads"].is_array())
        .ok_or_else(|| "Repair completed, but refreshing the project list failed.".into())
}

pub(crate) fn finish(s: &mut ShellState, result: Result<Value, String>) {
    s.recovery.repairing = false;
    match result {
        Ok(snapshot) => {
            crate::state::apply_snapshot(s, &snapshot);
            commands::sync_thread_streams(s);
            if let Some(thread) = &s.selected_thread {
                commands::send(ShellCommand::LoadThread(thread.clone()));
            }
            s.recovery.expanded = false;
            commands::push_error_toast(
                s,
                "Local state repaired",
                "Project indexes were rebuilt without clearing existing chats.",
            );
        }
        Err(error) => commands::push_error_toast(s, "Repair failed", &error),
    }
}
