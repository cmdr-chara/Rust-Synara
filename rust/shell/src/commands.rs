//! UI→backend command channel. Click handlers are non-blocking: they push a
//! command here, and a dedicated executor thread performs the blocking RPCs
//! against the shared client published by the bridge.

use crate::state::ShellState;
use crate::split_chat::ComposerTarget;
use crate::ws_client::{Client, RpcFailure};
use rune::AppHandle;
use serde_json::{Map, Value, json};
use std::sync::mpsc::{Sender, channel};
use std::time::Duration;
use std::sync::{Arc, Mutex, OnceLock};
use std::sync::atomic::{AtomicBool, Ordering};

pub(crate) mod canvas_chat;
pub(crate) mod message_actions;
mod thread_streams;
pub(crate) use thread_streams::sync as sync_thread_streams;

pub enum ShellCommand {
    OpenThread(String),
    LoadThread(String),
    MessageAction(Value),
    SetChatMode(String, ChatMode),
    WatchThreads(Vec<String>),
    WatchMates(Option<u64>),
    WatchHub(Option<String>, u64),
    MateAction(crate::mates::Action),
    #[cfg(target_os = "macos")]
    QuickChat(crate::quick_chat::Request),
    #[cfg(target_os = "macos")]
    IslandReply(String, String, Value),
    #[cfg(target_os = "macos")]
    LoadQuickChat(String),
    CreateHub(crate::hubs::HubRequest),
    Hubs(crate::hubs::Request),
    OpenProviderSignIn(String, String, String),
    OpenExternalUrl(String),
    CopyText(String),
    CloseProviderSignIn,
    RetryProviderSignIn,
    SendMessage(OutgoingMessage),
    CreateSidechat,
    OpenSidechat(String),
    SendSidechatMessage(String),
    GitAction(Value),
    CancelGitGeneration(Value),
    PrStatus(u64, String),
    SummarizeDiff(u64, Value, std::sync::mpsc::Receiver<()>),
    Debug(&'static str, Value),
    FetchDiff(u64, &'static str, Value),
    OpenExplorerFile(String),
    OpenLocation(crate::palette::workspace::Location),
    EditorRequest(u64, &'static str, Value),
    SaveExplorerFile,
    NewThread,
    NewTerminalThread(String),
    TerminalOpen(bool),
    TerminalOpenFor(bool, String),
    OpenThreadPath(String, String, String),
    WorkspaceNewTerminal,
    WorkspaceSelectTerminal(String),
    TerminalClose(bool),
    TerminalCloseTarget(bool, String, String),
    TerminalWriteTarget(String, String, String),
    TerminalResize(String, u16, u16, u64),
    TerminalAckOutput(String, String, u64),
    UpdateProvider(String),
    UpdateGeneral(Value),
    UpdateAccount(crate::settings::account_editor::Update),
    SetProviderEnabled(String, bool),
    SetClaudeConfirmColdCacheResume(bool),
    SetClaudeEnableArtifacts(bool),
    SetClaudeBinaryPath(String, String),
    SetClaudeHomePath(String, String),
    ResetProviderEnablement(Vec<String>, Vec<String>),
    UpdateCustomModels(Vec<(String, Vec<String>, Vec<String>)>),
    RefreshProviders,
    FetchRecap,
    FetchTodos,
    FetchAutomations,
    FetchCodeReview,
    FetchReviewDetail(String, String, i64, String),
    FetchReviewDiff(String, String, i64),
    ReviewAction(String, String, i64, String, String, String),
    ReviewCommentPost(String, String, i64, String, String),
    PinReview(String, String, i64, bool),
    SetAutomationEnabled(String, bool),
    RunAutomationNow(String),
    SaveAutomation(Value, Option<DraftAutomation>),
    ResolveProposal(String, &'static str),
    DeleteAutomation(String),
    UpdateAutomationFields(String, String, String),
    MarkAutomationRunRead(String, bool),
    CancelAutomationRun(String),
    ArchiveAutomationRun(String),
    Task(crate::tasks::Request),
    StopTurn(String),
    ResumeTurn,
    CompactThread(String),
    RespondInteraction(Value),
    ImplementPlan(crate::plans::Plan),
    RespondClaudeCacheReview {
        thread_id: String,
        review_id: String,
        message_id: String,
        decision: String,
        disable_future_reviews: bool,
    },
    ArchiveThread(String),
    ArchiveThreads(Vec<String>),
    UnarchiveThread(String),
    ArchiveUndoExpired(String, i64),
    ArchiveCleanupDismissed(String, i64),
    PinThread(String, bool),
    SnoozeThread(String, Option<String>),
    DeleteThread(String),
    RenameThread(String, String),
    FetchBillingStatus,
    BillingCheckout(String),
    BillingPortal,
    SignInSso(String),
    PairBegin,
    PairNewCode,
    ImportScan,
    ImportChat(String, crate::palette::imports::Request),
    ImportRun(Vec<String>),
    OpenProjectDialog,
    CreateProjectAtPath(String, Option<String>),
    PinProject(String, bool),
    MoveProjectToSpace(String, Option<String>, Option<String>),
    CreateSpaceForProject {
        project_id: String,
        previous_space_id: Option<String>,
        space_id: String,
        name: String,
        icon: String,
    },
    FetchDevServers,
    FetchLocalServers,
    StopDevServer(String),
    StartProjectDevServer {
        project_id: String,
        project_name: String,
        project_root: String,
        command: String,
        cwd: String,
    },
    PersistProjectRunScripts(String, Vec<crate::state::ProjectScriptRow>),
    DiscoverProjectScripts {
        cwd: String,
    },
    OpenPathInEditor(String),
    OpenKeybindingsFile(String),
    SubmitFeedback(Value),

    CanvasList(crate::canvas_library::Section),
    CanvasLibraryUpdate(Value),
    CanvasDuplicate(String),
    CanvasOpen(String),
    CanvasOpenChat { work: String, thread: String },
    CanvasPaste(String),
    CanvasSend(canvas_chat::Request),
    CanvasRefresh(String),
    CanvasCreate {
        resource: crate::canvas_library::Resource,
        title: String,
        folder: Option<String>,
        project: Option<String>,
    },
    CanvasChangePages(Value),
    CanvasComment(Value),
    CanvasPutFrame(Value),
    CanvasEditLayers(Value),
    CanvasRestore(Value),
    CanvasPlaceImage(crate::design_canvas::images::Placement),
    CanvasLoadImage { work: String, asset: String, hash: Option<String>, pixels: rune_image::Pixels },
    CanvasSaveLayout(serde_json::Value),
    CanvasExportTarget(crate::design_canvas::export::Job),
    PasteClipboardImage,
    BrowserNavigate(String),
    BrowserOpenNative(String),
    BrowserInputClick(f64, f64),
    BrowserInputWheel(f64, f64, f64, f64),
    BrowserInputText(String),
    BrowserInputKey(&'static str),
    FetchProviderUsage(u64),
    FetchProfile,
    UsageAnalytics(crate::settings::analytics::Request),
    RepairState,
    Worktrees(crate::settings::worktrees::Request),
    FetchSkillCatalog,
    Connectors(crate::settings::connectors::Request),
    Integrations(crate::settings::integrations::Request),
    SetSkillEnabled(String, bool),
    FetchPluginLibrary,
    FetchProviderAgents(String, String, Option<String>),
    FetchProviderSkills(
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
    ),
    RefreshKeybindings,
    EditKeybindings(Vec<Value>),
    ModsRefresh,
    ModSetEnabled {
        mod_id: String,
        enabled: bool,
        approved_capabilities: Vec<String>,
    },
    ModDispatchAction {
        mod_id: String,
        action_id: String,
        payload: Value,
    },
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

static SIDEBAR_PALETTE_QUERY_SIGNAL: OnceLock<Sender<()>> = OnceLock::new();

const ARCHIVE_UNDO_TOAST_DURATION: Duration = Duration::from_secs(8);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ArchiveToastView {
    present: bool,
    focused: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ArchiveCleanupTimerMode {
    #[default]
    UndoToast,
    Headless,
}

#[derive(Clone, Debug)]
struct ArchiveCleanupTimer {
    sequence: i64,
    mode: ArchiveCleanupTimerMode,
    remaining: f64,
    running_since: Option<f64>,
    due_notified: bool,
}

#[derive(Debug, PartialEq)]
enum ArchiveCleanupTimerStep {
    Paused,
    Running(Duration),
    ExpiredWaiting,
    Due,
}

impl ArchiveCleanupTimer {
    fn new(sequence: i64, mode: ArchiveCleanupTimerMode) -> Self {
        Self {
            sequence,
            mode,
            remaining: ARCHIVE_UNDO_TOAST_DURATION.as_secs_f64(),
            running_since: None,
            due_notified: false,
        }
    }

    fn pause(&mut self, clock: f64) {
        if let Some(started) = self.running_since.take() {
            let elapsed = (clock - started).max(0.0);
            self.remaining = (self.remaining - elapsed).max(0.0);
        }
    }

    fn sync(&mut self, clock: f64, can_run: bool) -> ArchiveCleanupTimerStep {
        self.pause(clock);
        if !can_run {
            self.due_notified = false;
            return ArchiveCleanupTimerStep::Paused;
        }
        if self.remaining <= 0.0 {
            if self.due_notified {
                return ArchiveCleanupTimerStep::ExpiredWaiting;
            }
            self.due_notified = true;
            return ArchiveCleanupTimerStep::Due;
        }
        self.due_notified = false;
        self.running_since = Some(clock);
        ArchiveCleanupTimerStep::Running(Duration::from_secs_f64(self.remaining))
    }
}

#[derive(Default)]
struct ArchiveCleanupTick {
    due: Vec<(String, i64)>,
    wake_after: Option<Duration>,
}

#[derive(Default)]
struct ArchiveCleanupState {
    sequences_by_thread_id: std::collections::HashMap<String, i64>,
    delete_worktree_by_thread_id: std::collections::HashMap<String, bool>,
    undo_pending_thread_ids: std::collections::HashSet<String>,
    timers_by_thread_id: std::collections::HashMap<String, ArchiveCleanupTimer>,
}

impl ArchiveCleanupState {
    fn register_sequence(&mut self, thread_id: &str, sequence: i64, delete_worktree: bool) {
        self.register_timed_sequence(
            thread_id,
            sequence,
            ArchiveCleanupTimerMode::UndoToast,
            delete_worktree,
        );
    }

    fn register_headless_sequence(&mut self, thread_id: &str, sequence: i64) {
        self.register_timed_sequence(
            thread_id,
            sequence,
            ArchiveCleanupTimerMode::Headless,
            true,
        );
    }

    fn register_timed_sequence(
        &mut self,
        thread_id: &str,
        sequence: i64,
        mode: ArchiveCleanupTimerMode,
        delete_worktree: bool,
    ) {
        self.sequences_by_thread_id
            .insert(thread_id.to_string(), sequence);
        self.delete_worktree_by_thread_id
            .insert(thread_id.to_string(), delete_worktree);
        self.timers_by_thread_id
            .insert(thread_id.to_string(), ArchiveCleanupTimer::new(sequence, mode));
    }

    fn begin_undo(&mut self, thread_id: &str, clock: f64) {
        self.undo_pending_thread_ids.insert(thread_id.to_string());
        if let Some(timer) = self.timers_by_thread_id.get_mut(thread_id) {
            timer.pause(clock);
            timer.due_notified = false;
        }
    }

    fn clear_thread(&mut self, thread_id: &str) {
        self.sequences_by_thread_id.remove(thread_id);
        self.delete_worktree_by_thread_id.remove(thread_id);
        self.undo_pending_thread_ids.remove(thread_id);
        self.timers_by_thread_id.remove(thread_id);
    }

    fn finish_undo(&mut self, thread_id: &str) {
        self.undo_pending_thread_ids.remove(thread_id);
        if let Some(timer) = self.timers_by_thread_id.get_mut(thread_id) {
            timer.due_notified = false;
        }
    }

    fn claim_sequence(&mut self, thread_id: &str, sequence: i64) -> Option<bool> {
        if self.undo_pending_thread_ids.contains(thread_id) {
            return None;
        }
        if self.sequences_by_thread_id.get(thread_id).copied() != Some(sequence) {
            return None;
        }
        self.sequences_by_thread_id.remove(thread_id);
        self.timers_by_thread_id.remove(thread_id);
        self.delete_worktree_by_thread_id.remove(thread_id)
    }

    fn sync(
        &mut self,
        clock: f64,
        window_visible: bool,
        window_focused: bool,
        toast_view: impl Fn(&str, i64) -> ArchiveToastView,
    ) -> ArchiveCleanupTick {
        let mut thread_ids: Vec<String> = self.timers_by_thread_id.keys().cloned().collect();
        thread_ids.sort();
        let mut tick = ArchiveCleanupTick::default();
        for thread_id in thread_ids {
            let Some((sequence, mode)) = self
                .timers_by_thread_id
                .get(&thread_id)
                .map(|timer| (timer.sequence, timer.mode))
            else {
                continue;
            };
            let can_run = match mode {
                ArchiveCleanupTimerMode::UndoToast => {
                    let view = toast_view(&thread_id, sequence);
                    let undo_pending = self.undo_pending_thread_ids.contains(&thread_id);
                    !undo_pending
                        && window_visible
                        && window_focused
                        && view.present
                        && !view.focused
                }
                ArchiveCleanupTimerMode::Headless => true,
            };
            let step = match self.timers_by_thread_id.get_mut(&thread_id) {
                Some(timer) => timer.sync(clock, can_run),
                None => continue,
            };
            match step {
                ArchiveCleanupTimerStep::Running(remaining) => {
                    tick.wake_after = Some(match tick.wake_after {
                        Some(current) => current.min(remaining),
                        None => remaining,
                    });
                }
                ArchiveCleanupTimerStep::Due => tick.due.push((thread_id, sequence)),
                ArchiveCleanupTimerStep::Paused | ArchiveCleanupTimerStep::ExpiredWaiting => {}
            }
        }
        tick
    }
}

static ARCHIVE_CLEANUP_STATE: OnceLock<Mutex<ArchiveCleanupState>> = OnceLock::new();

fn archive_cleanup_state() -> &'static Mutex<ArchiveCleanupState> {
    ARCHIVE_CLEANUP_STATE.get_or_init(|| Mutex::new(ArchiveCleanupState::default()))
}

fn register_archive_cleanup_sequence(thread_id: &str, sequence: i64, delete_worktree: bool) {
    archive_cleanup_state()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .register_sequence(thread_id, sequence, delete_worktree);
}

fn register_archive_headless_sequence(thread_id: &str, sequence: i64) {
    archive_cleanup_state()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .register_headless_sequence(thread_id, sequence);
}

pub(crate) fn begin_archive_undo(thread_id: &str, clock: f64) {
    archive_cleanup_state()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .begin_undo(thread_id, clock);
}

pub(crate) fn archive_undo_pending(thread_id: &str) -> bool {
    archive_cleanup_state()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .undo_pending_thread_ids
        .contains(thread_id)
}

fn clear_archive_cleanup_state(thread_id: &str) {
    archive_cleanup_state()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear_thread(thread_id);
}

fn finish_archive_undo(thread_id: &str) {
    archive_cleanup_state()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .finish_undo(thread_id);
}

fn claim_archive_cleanup_sequence(thread_id: &str, sequence: i64) -> Option<bool> {
    archive_cleanup_state()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .claim_sequence(thread_id, sequence)
}

static ARCHIVE_PENDING_DISPATCHES: OnceLock<Mutex<std::collections::HashSet<String>>> = OnceLock::new();

fn archive_pending_dispatches() -> &'static Mutex<std::collections::HashSet<String>> {
    ARCHIVE_PENDING_DISPATCHES.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
}

struct ArchiveDispatchGuard {
    thread_id: String,
}

impl Drop for ArchiveDispatchGuard {
    fn drop(&mut self) {
        archive_pending_dispatches()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.thread_id);
    }
}

fn begin_archive_dispatch(thread_id: &str) -> Option<ArchiveDispatchGuard> {
    let mut pending = archive_pending_dispatches()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if !pending.insert(thread_id.to_string()) {
        return None;
    }
    Some(ArchiveDispatchGuard {
        thread_id: thread_id.to_string(),
    })
}

pub(crate) fn signal_sidebar_palette_query_changed() {
    if let Some(tx) = SIDEBAR_PALETTE_QUERY_SIGNAL.get() {
        let _ = tx.send(());
    }
}

pub fn send(cmd: ShellCommand) {
    if let Some(tx) = CMD_TX.get() {
        let _ = tx.send(cmd);
    }
}

pub(crate) fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn uuid() -> String {
    uuid::Uuid::new_v4().to_string()
}


fn parse_todos(v: Value) -> Vec<crate::tasks::Todo> {
    let todos = v.as_array().or_else(|| v["todos"].as_array());
    todos.into_iter().flatten().filter_map(crate::tasks::Todo::parse).collect()
}

fn fetch_todos(client: &Arc<Client>, handle: &AppHandle<ShellState>) {
    let (tx, rx) = channel();
    handle.update(move |s, _| { let _ = tx.send(s.task_revision); });
    let Ok(revision) = rx.recv_timeout(Duration::from_secs(2)) else { return };
    let result = client.call_result("todo.list", Value::Null);
    handle.update(move |s, _| {
        if revision != s.task_revision {
            return;
        }
        if let Ok(Some(value)) = result {
            s.todos = parse_todos(value);
            s.task_load = crate::tasks::Load::Ready;
        } else {
            s.task_load = crate::tasks::Load::Failed;
        }
    });
}

fn fetch_dev_servers(client: &Arc<Client>, handle: &AppHandle<ShellState>) {
    if let Ok(Some(v)) = client.call_result("projects.listDevServers", json!({})) {
        handle.update(move |s, _tx| {
            crate::state::apply_dev_server_snapshot(s, &v);
        });
    }
}

fn fetch_local_servers(client: &Arc<Client>, handle: &AppHandle<ShellState>) {
    if let Ok(Some(v)) = client.call_result("server.listLocalServers", json!({})) {
        handle.update(move |s, _tx| {
            crate::state::apply_local_servers_snapshot(s, &v);
        });
    }
}

fn stop_dev_server(client: &Arc<Client>, handle: &AppHandle<ShellState>, project_id: String) {
    let result = client.call_result("projects.stopDevServer", json!({"projectId": project_id}));
    if let Err(error) = result {
        let authoritative = client
            .call_result("projects.listDevServers", json!({}))
            .ok()
            .flatten();
        let project_id_for_update = project_id.clone();
        handle.update(move |s, _tx| {
            if let Some(v) = authoritative {
                crate::state::apply_dev_server_snapshot(s, &v);
            } else {
                s.dev_servers
                    .retain(|run| run.project_id != project_id_for_update);
            }
            let description = if error.trim().is_empty() {
                "Unable to stop the dev server.".to_string()
            } else {
                error.clone()
            };
            crate::commands::push_error_toast(s, "Failed to stop run", &description);
        });
    }
    send(ShellCommand::FetchLocalServers);
}

fn start_project_dev_server(
    client: &Arc<Client>,
    handle: &AppHandle<ShellState>,
    project_id: String,
    project_name: String,
    project_root: String,
    command: String,
    cwd: String,
) {
    let payload = json!({
        "projectId": project_id,
        "command": command,
        "cwd": cwd,
        "env": { "SYNARA_PROJECT_ROOT": project_root },
    });
    let outcome = match client.call_result("projects.runDevServer", payload) {
        Ok(Some(value)) => Ok(value),
        Ok(None) => Err(String::new()),
        Err(error) => Err(error),
    };
    match outcome {
        Ok(value) => {
            let server = value.get("server").cloned();
            let project_id_for_update = project_id.clone();
            handle.update(move |s, _tx| {
                match server
                    .as_ref()
                    .and_then(crate::state::parse_dev_server_row)
                {
                    Some(row) => crate::state::upsert_dev_server_row(s, row),
                    None => s
                        .dev_servers
                        .retain(|run| run.project_id != project_id_for_update),
                }
            });
            send(ShellCommand::FetchLocalServers);
        }
        Err(error) => {
            let description = if error.trim().is_empty() {
                "Unable to start the run command.".to_string()
            } else {
                error
            };
            handle.update(move |s, _tx| {
                s.dev_servers.retain(|run| run.project_id != project_id);
                let title = format!("Failed to run \"{project_name}\"");
                crate::commands::push_error_toast(s, &title, &description);
            });
        }
    }
}

fn persist_project_run_scripts(
    client: &Arc<Client>,
    project_id: &str,
    scripts: &[crate::state::ProjectScriptRow],
) {
    let scripts_json: Vec<Value> = scripts
        .iter()
        .map(|script| {
            json!({
                "id": script.id,
                "name": script.name,
                "command": script.command,
                "icon": script.icon,
                "runOnWorktreeCreate": script.run_on_worktree_create,
            })
        })
        .collect();
    let cmd = json!({
        "type": "project.meta.update",
        "commandId": uuid(),
        "projectId": project_id,
        "scripts": scripts_json,
    });
    let _ = client.call_result("orchestration.dispatchCommand", cmd);
}

fn discover_project_scripts(
    client: &Arc<Client>,
    handle: &AppHandle<ShellState>,
    cwd: String,
) {
    let result = client.call_result(
        "projects.discoverScripts",
        json!({ "cwd": cwd, "depth": 2 }),
    );
    let now = std::time::Instant::now();
    let targets = result
        .ok()
        .flatten()
        .map(|value| crate::state::parse_project_discovered_targets(&value));
    handle.update(move |s, tx| match targets {
        Some(targets) => {
            crate::state::record_project_discovery_success(s, &cwd, targets, now);
            if s.project_discovery_cache
                .get(&cwd)
                .is_some_and(|entry| entry.refetch_pending)
            {
                tx.wake_after(std::time::Duration::ZERO);
            }
        }
        None => {
            crate::state::record_project_discovery_failure(s, &cwd, now);
        }
    });
}

fn cadence_label(schedule: &serde_json::Value) -> String {
    let ty = schedule.get("type").and_then(|v| v.as_str()).unwrap_or("manual");
    match ty {
        "manual" => "Manual".to_string(),
        "project-event" => "On project events".to_string(),
        "once" => "Once".to_string(),
        "interval" => {
            let secs = schedule.get("everySeconds").and_then(|v| v.as_i64()).unwrap_or(0);
            if secs == 3600 {
                "Hourly".to_string()
            } else if secs % 3600 == 0 && secs > 0 {
                format!("Every {} hours", secs / 3600)
            } else if secs == 60 {
                "Every minute".to_string()
            } else if secs % 60 == 0 && secs > 0 {
                format!("Every {} minutes", secs / 60)
            } else if secs == 1 {
                "Every second".to_string()
            } else {
                format!("Every {} seconds", secs)
            }
        }
        "daily" => format!("Daily at {}", schedule.get("timeOfDay").and_then(|v| v.as_str()).unwrap_or("9:00").trim_start_matches('0')),
        "weekdays" => format!("Weekdays at {}", schedule.get("timeOfDay").and_then(|v| v.as_str()).unwrap_or("9:00").trim_start_matches('0')),
        "weekly" => {
            let day = match schedule.get("dayOfWeek").and_then(|v| v.as_i64()).unwrap_or(0) {
                1 => "Mon",
                2 => "Tue",
                3 => "Wed",
                4 => "Thu",
                5 => "Fri",
                6 => "Sat",
                _ => "Sun",
            };
            format!("{} at {}", day, schedule.get("timeOfDay").and_then(|v| v.as_str()).unwrap_or("9:00").trim_start_matches('0'))
        }
        "cron" => format!("Cron {}", schedule.get("expression").and_then(|v| v.as_str()).unwrap_or("")),
        _ => "Manual".to_string(),
    }
}

fn next_run_label(next_run_at: Option<&str>) -> Option<String> {
    let raw = next_run_at?;
    let then = chrono::DateTime::parse_from_rfc3339(raw).ok()?.with_timezone(&chrono::Utc);
    let delta = then - chrono::Utc::now();
    let seconds = delta.num_seconds();
    if seconds < 60 {
        return Some("now".into());
    }
    let minutes = (seconds + 30) / 60;
    if minutes < 60 {
        return Some(if minutes == 1 { "in 1 minute".into() } else { format!("in {minutes} minutes") });
    }
    let hours = (minutes + 30) / 60;
    if hours < 24 {
        return Some(if hours == 1 { "in 1 hour".into() } else { format!("in {hours} hours") });
    }
    let days = (hours + 12) / 24;
    Some(if days == 1 { "in 1 day".into() } else { format!("in {days} days") })
}

fn parse_automations(v: serde_json::Value) -> Vec<crate::state::AutomationRow> {
    let defs = v.get("definitions").and_then(|d| d.as_array()).cloned().unwrap_or_default();
    let runs = v.get("runs").and_then(|d| d.as_array()).cloned().unwrap_or_default();
    let memories = v.get("memories").and_then(|d| d.as_array()).cloned().unwrap_or_default();
    defs.iter().filter_map(|d| {
        let id = d.get("id")?.as_str()?.to_string();
        let latest = runs.iter().find(|r| r.get("automationId").and_then(|x| x.as_str()) == Some(id.as_str()));
        let status = latest.and_then(|r| r.get("status")).and_then(|x| x.as_str()).unwrap_or("").to_string();
        let run_id = latest.and_then(|r| r.get("id")).and_then(|x| x.as_str()).unwrap_or("").to_string();
        let unread = latest
            .and_then(|r| r.get("result"))
            .map(|res| {
                res.get("unread").and_then(|x| x.as_bool()).unwrap_or(false)
                    && res.get("archivedAt").map(|x| x.is_null()).unwrap_or(false)
            })
            .unwrap_or(false);
        let enabled = d.get("enabled").and_then(|x| x.as_bool()).unwrap_or(false);
        let cadence = cadence_label(d.get("schedule").unwrap_or(&serde_json::Value::Null));
        let mut segments = vec![cadence.clone()];
        let live = matches!(status.as_str(), "pending" | "claimed" | "running" | "waiting-for-approval");
        if live {
            let label = match status.as_str() {
                "pending" => "Queued",
                "claimed" => "Starting",
                "running" => "Running",
                "waiting-for-approval" => "Waiting for approval",
                _ => "Running",
            };
            segments.push(label.to_string());
        } else if enabled {
            if let Some(nr) = next_run_label(d.get("nextRunAt").and_then(|x| x.as_str())) {
                segments.push(format!("Next run {nr}"));
            }
        } else if let Some(reason) = d.get("disabledReason").and_then(|x| x.as_str()) {
            let count = d.get("consecutiveFailureCount").and_then(|x| x.as_i64()).unwrap_or(0);
            let stopped = match reason {
                "failures" if count == 1 => Some("Stopped after a failed run".to_string()),
                "failures" => Some(format!("Stopped after {count} failed runs")),
                "max-iterations" => Some("Stopped at run limit".to_string()),
                "completion" => Some("Stop condition met".to_string()),
                _ => None,
            };
            if let Some(stopped) = stopped {
                segments.push(stopped);
            }
        }
        if !live && matches!(status.as_str(), "failed" | "cancelled" | "interrupted") {
            segments.push(match status.as_str() { "cancelled" => "Last run cancelled".to_string(), "interrupted" => "Last run interrupted".to_string(), _ => "Last run failed".to_string() });
        }
        let memory = memories.iter()
            .find(|m| m.get("automationId").and_then(|x| x.as_str()) == Some(id.as_str()))
            .and_then(|m| m.get("content"))
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        let run_summary = latest
            .and_then(|r| r.get("result"))
            .and_then(|r| r.get("summary"))
            .and_then(|x| x.as_str())
            .or_else(|| latest.and_then(|r| r.get("error")).and_then(|x| x.as_str()))
            .unwrap_or("")
            .to_string();
        let last_run_at = latest.and_then(|r| r["finishedAt"].as_str().or_else(|| r["startedAt"].as_str()))
            .map(str::to_string);
        let automation_id_owned = id.clone();
        Some(crate::state::AutomationRow {
            definition: d.clone(),
            id,
            name: d.get("name").and_then(|x| x.as_str()).unwrap_or("Automation").to_string(),
            enabled,
            detail: segments.join(" · "),
            prompt: d.get("prompt").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            cadence,
            next_run_at: d.get("nextRunAt").and_then(|x| x.as_str()).map(str::to_string),
            last_run_at,
            run_summary,
            memory,
            project_id: d.get("projectId").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            mode: d.get("mode").and_then(|x| x.as_str()).unwrap_or("standalone").to_string(),
            runtime_mode: d.get("runtimeMode").and_then(|x| x.as_str()).unwrap_or("approval-required").to_string(),
            worktree_mode: d.get("worktreeMode").and_then(|x| x.as_str()).unwrap_or("auto").to_string(),
            status,
            unread,
            run_id,
            runs: {
                let mut rows: Vec<crate::state::AutomationRunRow> = runs.iter()
                    .filter(|r| r.get("automationId").and_then(|x| x.as_str()) == Some(automation_id_owned.as_str()))
                    .filter(|r| r.get("result").and_then(|res| res.get("archivedAt")).map(|x| x.is_null()).unwrap_or(true))
                    .take(20)
                    .map(|r| {
                        let st = r.get("status").and_then(|x| x.as_str()).unwrap_or("").to_string();
                        let res = r.get("result").cloned().unwrap_or(serde_json::Value::Null);
                        let summary = res.get("summary").and_then(|x| x.as_str()).unwrap_or("").to_string();
                        crate::state::AutomationRunRow {
                            id: r.get("id").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                            status: st,
                            summary,
                            run_at: r["finishedAt"].as_str().or_else(|| r["createdAt"].as_str()).map(str::to_string),
                            unread: res.get("unread").and_then(|x| x.as_bool()).unwrap_or(false),
                            thread_id: r.get("threadId").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                        }
                    })
                    .collect();
                rows.truncate(20);
                rows
            },
        })
    }).collect()
}

fn automation_action(client: &Arc<Client>, handle: &AppHandle<ShellState>, method: &str, payload: Value) {
    if let Err(error) = client.call_result(method, payload) {
        handle.update(move |s, _| push_error_toast(s, "Automation request failed", &error));
    }
    fetch_automations(client, handle);
}

fn update_automation_fields(client: &Arc<Client>, handle: &AppHandle<ShellState>, id: &str, name: &str, prompt: &str) {
    if let Err(error) = crate::automations::Form::validate_text(name, prompt) {
        handle.update(move |s, _| push_error_toast(s, "Automation not saved", error));
        return;
    }
    automation_action(client, handle, "automation.update", serde_json::json!({
        "id":id, "name":name.trim(), "prompt":prompt.trim()
    }));
}

pub(crate) struct DraftWorktree {
    root: String,
    fetch: bool,
}

impl DraftWorktree {
    pub(crate) fn new(s: &ShellState, root: &str) -> Self {
        Self { root: root.to_owned(), fetch: s.settings_toggles.get("wt-fetch") != Some(&false) }
    }
}

pub(crate) struct DraftAutomation {
    pub options: ThreadOptions,
    pub worktree: Option<DraftWorktree>,
}

fn save_automation(client: &Arc<Client>, handle: &AppHandle<ShellState>, mut payload: Value, draft:Option<DraftAutomation>) {
    if let Some(draft) = draft {
        let project = payload["projectId"].as_str().unwrap_or_default();
        let title = payload["name"].as_str().unwrap_or_default();
        match dispatch_thread_create(client,project,title,draft.worktree.as_ref(),&draft.options) {
            Ok(thread) => {
                payload["sourceThreadId"] = json!(thread);
                payload["targetThreadId"] = json!(thread);
                handle.update(move |s,_|s.automation_form.promoted(thread));
                refresh_shell_snapshot(client,handle);
            }
            Err(error) => {
                handle.update(move |s,_|crate::automations::Form::finish(s,Err(error)));
                return;
            }
        }
    }
    let source = payload["sourceThreadId"].as_str().map(str::to_owned);
    let rpc = if payload["id"].is_string() { "automation.update" } else { "automation.create" };
    let result = client.call_result(rpc, payload)
        .and_then(|v| v.ok_or_else(|| "Save unconfirmed. Check Automations before retrying.".to_string()));
    if let (Ok(definition),Some(thread)) = (&result,source) {
        let now = now_iso();
        let name = definition["name"].as_str().unwrap_or_default();
        let cadence = cadence_label(&definition["schedule"]);
        let note = json!({
            "type":"thread.activity.append","threadId":thread,"commandId":uuid(),"createdAt":now,
            "activity":{"id":uuid(),"tone":"info","kind":"automation.created",
                "summary":format!("Created automation: {name} - {cadence}"),"createdAt":now,"turnId":null,
                "payload":{"source":"chat-composer","automationId":definition["id"],"automationName":name,
                    "mode":definition["mode"],"cadenceLabel":cadence,"schedule":definition["schedule"]}}
        });
        let note_result = client.call_result("orchestration.dispatchCommand", note);
        if !matches!(note_result, Ok(Some(_))) {
            let detail = note_result.err().unwrap_or_else(|| "No confirmation received.".into());
            handle.update(move |s, _| push_error_toast(s, "Thread note not confirmed",
                &format!("The automation was created. {detail}")));
        }
    }
    handle.update(move |s, _| crate::automations::Form::finish(s, result));
    fetch_automations(client, handle);
}

fn parse_iso_seconds(iso: &str) -> Option<i64> {
    // "YYYY-MM-DDTHH:MM:SS..." UTC — days-from-civil (Howard Hinnant inverse)
    if iso.len() < 19 { return None; }
    let y: i64 = iso.get(0..4)?.parse().ok()?;
    let m: i64 = iso.get(5..7)?.parse().ok()?;
    let d: i64 = iso.get(8..10)?.parse().ok()?;
    let hh: i64 = iso.get(11..13)?.parse().ok()?;
    let mm: i64 = iso.get(14..16)?.parse().ok()?;
    let ss: i64 = iso.get(17..19)?.parse().ok()?;
    let yy = if m <= 2 { y - 1 } else { y };
    let era = if yy >= 0 { yy } else { yy - 399 } / 400;
    let yoe = yy - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(days * 86400 + hh * 3600 + mm * 60 + ss)
}

fn relative_time(iso: &str) -> String {
    // compact upstream-style relative label: 5m / 3h / 2d / 4w
    let then = parse_iso_seconds(iso).unwrap_or(0);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let delta = (now - then).max(0);
    if delta < 3600 { format!("{}m", (delta / 60).max(1)) }
    else if delta < 86400 { format!("{}h", delta / 3600) }
    else if delta < 86400 * 7 { format!("{}d", delta / 86400) }
    else { format!("{}w", delta / (86400 * 7)) }
}

fn fetch_review_detail(client: &Arc<Client>, handle: &AppHandle<ShellState>, project_id: &str, repository: &str, number: i64, kind: &str) {
    let tag = if kind == "issue" { "githubInbox.issueDetail" } else { "pullRequests.detail" };
    let payload = serde_json::json!({"projectId": project_id, "repository": repository, "number": number});
    if let Ok(Some(v)) = client.call_result(tag, payload) {
        let title = v.get("title").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let state = v.get("state").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let author = v.get("author").and_then(|a| a.get("login")).and_then(|x| x.as_str()).unwrap_or("").to_string();
        let head = v.get("headBranch").and_then(|x| x.as_str()).unwrap_or("");
        let base = v.get("baseBranch").and_then(|x| x.as_str()).unwrap_or("");
        let adds = v.get("additions").and_then(|x| x.as_i64()).unwrap_or(0);
        let dels = v.get("deletions").and_then(|x| x.as_i64()).unwrap_or(0);
        let meta = format!("#{} {} · {} · {} -> {} · +{} -{}", number, state, author, head, base, adds, dels);
        let _ = &meta;
        let repo = v.get("repository").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let repo_line = format!("{} #{}", repo, number);
        let created = v.get("createdAt").and_then(|x| x.as_str()).unwrap_or("");
        let created_rel = if created.is_empty() { String::new() } else { relative_time(created) };
        let branches = format!("{} -> {}", head, base);
        let state_word = if v.get("isDraft").and_then(|x| x.as_bool()).unwrap_or(false) { "draft".to_string() } else { state.clone() };

        let body = v.get("body").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let body = if body.trim().is_empty() { "No description provided.".to_string() } else { body };
        let mut checks: Vec<(String, String)> = Vec::new();
        if let Some(carr) = v.get("checks").and_then(|x| x.as_array()) {
            for c in carr.iter().take(12) {
                let name = c.get("name").and_then(|x| x.as_str()).unwrap_or("").to_string();
                let status = c.get("status").and_then(|x| x.as_str()).unwrap_or("pending").to_string();
                if !name.is_empty() { checks.push((name, status)); }
            }
        }
        let mut labels: Vec<String> = Vec::new();
        if let Some(larr) = v.get("labels").and_then(|x| x.as_array()) {
            for l in larr.iter().take(8) {
                if let Some(name) = l.get("name").and_then(|x| x.as_str()) {
                    labels.push(name.to_string());
                }
            }
        }
        let mut comments: Vec<crate::state::ReviewComment> = Vec::new();
        if let Some(arr) = v.get("comments").and_then(|x| x.as_array()) {
            for c in arr.iter().take(30) {
                let author = c.get("author").and_then(|a| a.get("login")).and_then(|x| x.as_str()).unwrap_or("ghost").to_string();
                let created = c.get("createdAt").and_then(|x| x.as_str()).unwrap_or("");
                let body = c.get("body").and_then(|x| x.as_str()).unwrap_or("").to_string();
                if body.trim().is_empty() { continue; }
                comments.push(crate::state::ReviewComment {
                    author,
                    reltime: if created.is_empty() { String::new() } else { relative_time(created) },
                    body,
                });
            }
        }
        let mergeable = v.get("mergeable").map(|m| {
            if let Some(b) = m.as_bool() { if b { "MERGEABLE".to_string() } else { "CONFLICTING".to_string() } }
            else { m.as_str().unwrap_or("").to_string() }
        }).unwrap_or_default();
        let is_draft = v.get("isDraft").and_then(|x| x.as_bool()).unwrap_or(false);
        let base_branch = base.to_string();
        let mut reviewers: Vec<String> = Vec::new();
        if let Some(rarr) = v.get("reviewers").and_then(|x| x.as_array()) {
            for r in rarr.iter().take(8) {
                let login = r.get("login").and_then(|x| x.as_str())
                    .or_else(|| r.as_str())
                    .unwrap_or("");
                if !login.is_empty() { reviewers.push(login.to_string()); }
            }
        }
        handle.update(move |s, _tx| {
            s.review_detail_mergeable = mergeable.clone();
            s.review_detail_is_draft = is_draft;
            s.review_detail_base = base_branch.clone();
            s.review_detail_reviewers = reviewers.clone();
            s.review_comments = comments.clone();
            s.review_labels = labels.clone();
            s.review_checks = checks.clone();
            s.review_detail_title = title.clone();
            s.review_detail_meta = meta;
            s.review_detail_state = state_word.clone();
            s.review_detail_repo_line = repo_line.clone();
            s.review_detail_author = author.clone();
            s.review_detail_created = created_rel.clone();
            s.review_detail_branches = branches.clone();
            s.review_detail_body = body;
        });
    }
}

fn fetch_code_review(client: &Arc<Client>, handle: &AppHandle<ShellState>) {
    if let Ok(Some(v)) = client.call_result("githubInbox.list", serde_json::json!({})) {
        let mut rows = Vec::new();
        if let Some(items) = v.get("items").and_then(|x| x.as_array()) {
            for it in items {
                let author = it.get("author").and_then(|a| a.get("login")).and_then(|x| x.as_str())
                    .or_else(|| it.get("author").and_then(|x| x.as_str()))
                    .unwrap_or("").to_string();
                let ts = it.get("updatedAt").and_then(|x| x.as_str())
                    .or_else(|| it.get("createdAt").and_then(|x| x.as_str()))
                    .unwrap_or("");
                rows.push(crate::state::ReviewRow {
                    repository: it.get("repository").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                    project_id: it.get("projectId").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                    number: it.get("number").and_then(|x| x.as_i64()).unwrap_or(0),
                    title: it.get("title").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                    author,
                    time_display: relative_time(ts),
                    state: it.get("state").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                    kind: it.get("kind").and_then(|x| x.as_str()).unwrap_or("pullRequest").to_string(),
                    is_draft: it.get("isDraft").and_then(|x| x.as_bool()).unwrap_or(false),
                    pinned: it.get("isPinned").and_then(|x| x.as_bool()).unwrap_or(false),
                    created_iso: it.get("createdAt").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                    updated_iso: it.get("updatedAt").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                });
            }
        }
        handle.update(move |s, _tx| {
            s.review_items = rows;
        });
    }
}

fn fetch_automations(client: &Arc<Client>, handle: &AppHandle<ShellState>) {
    if let Ok(Some(v)) = client.call_result("automation.list", serde_json::json!({})) {
        let rows = parse_automations(v);
        handle.update(|s, _tx| {
            if s.automation_selected.as_ref().is_some_and(|id| !rows.iter().any(|r| &r.id == id)) {
                s.automation_selected = None;
            }
            s.automations = rows;
        });
    }
}

mod task_actions;

fn fetch_recap(client: &Arc<Client>, handle: &AppHandle<ShellState>) {
    let now = chrono::Local::now();
    // upstream inboxDay: the working day starts at 4am local
    let today_start = now.date_naive().and_hms_opt(4, 0, 0).unwrap();
    // windows must be UTC RFC3339: projections store "...Z" and the backend
    // compares them as strings — mixed offsets break the comparison
    let utc = |ndt: chrono::NaiveDateTime| -> String {
        // the rust port's ISO parser is off-by-one for "+HH:MM" offsets; Z parses correctly
        ndt.and_local_timezone(chrono::Local).unwrap().with_timezone(&chrono::Utc)
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    };
    let today_from = utc(today_start);
    let tomorrow_from = utc(today_start + chrono::Duration::days(1));
    let yesterday_start = (now.date_naive() - chrono::Duration::days(1)).and_hms_opt(4, 0, 0).unwrap();
    let yesterday_from = utc(yesterday_start);

    let mk = |from: &str, to: &str| serde_json::json!({"from": from, "to": to, "slotBoundaries": []});
    // hourly boundaries across the working day for the sparkline dashes
    let mut hour_edges: Vec<String> = Vec::new();
    {
        let mut h = today_start;
        loop {
            h = h + chrono::Duration::hours(1);
            let iso = utc(h);
            if iso >= tomorrow_from { break; }
            hour_edges.push(iso);
            if hour_edges.len() > 20 { break; }
        }
    }
    let mk_hourly = |from: &str, to: &str, edges: &[String]| serde_json::json!({"from": from, "to": to, "slotBoundaries": edges});
    let today_r = client.call_result("stats.getRecap", mk_hourly(&today_from, &tomorrow_from, &hour_edges));
    let yesterday_r = client.call_result("stats.getRecap", mk(&yesterday_from, &today_from));
    let account_raw = client.call_result("account.status", serde_json::json!({}));
    let account_state = account_raw
        .as_ref()
        .ok()
        .cloned()
        .flatten()
        .and_then(|v| v.get("state").and_then(|x| x.as_str()).map(|x| x.to_string()))
        .unwrap_or_default();
    let today = today_r.ok().flatten();
    let yesterday = yesterday_r.ok().flatten();

    let extract = |r: Option<serde_json::Value>| -> (i64, i64) {
        r.map(|v| {
            let t = v.get("totals").cloned().unwrap_or(serde_json::Value::Null);
            let prompts = t.get("prompts").and_then(serde_json::Value::as_i64).unwrap_or(0);
            let tokens = t.get("tokens").map(|tk| {
                tk.get("user").and_then(serde_json::Value::as_i64).unwrap_or(0)
                    + tk.get("automation").and_then(serde_json::Value::as_i64).unwrap_or(0)
                    + tk.get("agent").and_then(serde_json::Value::as_i64).unwrap_or(0)
            }).unwrap_or(0);
            (prompts, tokens)
        }).unwrap_or((0, 0))
    };
    let (tp, tt) = extract(today.clone());
    let (yp, yt) = extract(yesterday);
    // per-hour token totals for the sparkline dashes
    let hour_tokens: Vec<i64> = today
        .as_ref()
        .and_then(|v| v.get("slots"))
        .and_then(serde_json::Value::as_array)
        .map(|slots| {
            slots.iter().map(|sl| {
                sl.get("tokens").map(|tk| {
                    tk.get("user").and_then(serde_json::Value::as_i64).unwrap_or(0)
                        + tk.get("automation").and_then(serde_json::Value::as_i64).unwrap_or(0)
                        + tk.get("agent").and_then(serde_json::Value::as_i64).unwrap_or(0)
                }).unwrap_or(0)
            }).collect()
        })
        .unwrap_or_default();
    let hour_prompts: Vec<i64> = today
        .as_ref()
        .and_then(|v| v.get("slots"))
        .and_then(serde_json::Value::as_array)
        .map(|slots| {
            slots.iter().map(|sl| {
                sl.get("prompts").and_then(serde_json::Value::as_i64).unwrap_or(0)
            }).collect()
        })
        .unwrap_or_default();
    // dominant model across the day, for "mostly with <model>" upstream copy
    let top_model = today
        .as_ref()
        .and_then(|v| v.get("models"))
        .and_then(serde_json::Value::as_array)
        .and_then(|ms| ms.first())
        .and_then(|m| m.get("model").or_else(|| m.get("name")))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_string();
    // tile grid data: dominant model tokens/turns, top project, agent minutes,
    // failed turns, cache reads — all straight from stats.getRecap totals.
    let model_tokens = today
        .as_ref()
        .and_then(|v| v.get("models"))
        .and_then(serde_json::Value::as_array)
        .and_then(|ms| ms.first())
        .and_then(|m| m.get("tokens"))
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(0);
    let model_turns = today
        .as_ref()
        .and_then(|v| v.get("models"))
        .and_then(serde_json::Value::as_array)
        .and_then(|ms| ms.first())
        .and_then(|m| m.get("turns"))
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(0);
    let proj = today
        .as_ref()
        .and_then(|v| v.get("projects"))
        .and_then(serde_json::Value::as_array)
        .and_then(|ps| ps.first())
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let proj_title = proj.get("title").and_then(serde_json::Value::as_str).unwrap_or("").to_string();
    let proj_prompts = proj.get("prompts").and_then(serde_json::Value::as_i64).unwrap_or(0);
    let proj_tokens = proj.get("tokens").and_then(serde_json::Value::as_i64).unwrap_or(0);
    let totals_obj = today.as_ref().and_then(|v| v.get("totals")).cloned().unwrap_or(serde_json::Value::Null);
    let agent_ms = totals_obj.get("agentWorkMs").and_then(serde_json::Value::as_i64).unwrap_or(0);
    let failed_turns = totals_obj.get("failedTurns").and_then(serde_json::Value::as_i64).unwrap_or(0);
    let cache_tokens = totals_obj.get("cacheReadTokens").and_then(serde_json::Value::as_i64).unwrap_or(0);
    let chats_count = totals_obj.get("chats").and_then(serde_json::Value::as_i64).unwrap_or(0);
    let total_tokens_all = {
        let tk = totals_obj.get("tokens").cloned().unwrap_or(serde_json::Value::Null);
        tk.get("user").and_then(serde_json::Value::as_i64).unwrap_or(0)
            + tk.get("automation").and_then(serde_json::Value::as_i64).unwrap_or(0)
            + tk.get("agent").and_then(serde_json::Value::as_i64).unwrap_or(0)
    };
    handle.update(move |s, _tx| {
        if !account_state.is_empty() {
            s.account_state = account_state.clone();
        }
        s.recap_today_prompts = tp;
        s.recap_today_tokens = tt;
        s.recap_yesterday_prompts = yp;
        s.recap_yesterday_tokens = yt;
        s.recap_top_model = top_model;
        s.recap_model_tokens = model_tokens;
        s.recap_model_turns = model_turns;
        s.recap_proj_title = proj_title;
        s.recap_proj_prompts = proj_prompts;
        s.recap_proj_tokens = proj_tokens;
        s.recap_agent_ms = agent_ms;
        s.recap_failed_turns = failed_turns;
        s.recap_cache_tokens = cache_tokens;
        s.recap_chats = chats_count;
        s.recap_total_tokens = total_tokens_all;
        s.recap_hour_tokens = hour_tokens;
            s.recap_hour_prompts = hour_prompts;
    });
    mods_refresh(client, handle);
}

fn start_sidebar_palette_search_watcher(handle: AppHandle<ShellState>) {
    let (signal_tx, signal_rx) = channel::<()>();
    let _ = SIDEBAR_PALETTE_QUERY_SIGNAL.set(signal_tx);
    std::thread::spawn(move || {
        let mut in_flight_or_completed_query = String::new();
        let mut browse_in_flight_or_completed_query = String::new();
        loop {
            // Input edits and programmatic browse navigation signal this worker.
            // Block while the palette is quiet instead of waking the UI thread on a
            // fixed polling cadence, then coalesce keystrokes into one trailing-edge
            // lookup after the debounce window.
            if signal_rx.recv().is_err() {
                break;
            }
            loop {
                match signal_rx.recv_timeout(Duration::from_millis(180)) {
                    Ok(()) => {}
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => break,
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
                }
            }
            let (tx, rx) = channel();
            handle.update_if(move |s, _tx| {
                let cwd = s
                    .selected_thread
                    .as_ref()
                    .and_then(|thread_id| {
                        s.threads
                            .iter()
                            .find(|thread| thread.id == *thread_id)
                            .and_then(|thread| {
                                s.projects
                                    .iter()
                                    .find(|project| project.id == thread.project_id)
                                    .map(|project| project.root.clone())
                            })
                    })
                    .or_else(|| s.projects.first().map(|project| project.root.clone()));
                let _ = tx.send((
                    s.sidebar_palette_open,
                    s.sidebar_palette_input.text.trim().to_string(),
                    s.sidebar_palette_server_query.clone(),
                    s.sidebar_palette_browse_query.clone(),
                    cwd,
                    crate::palette::workspace::search_request(s),
                    s.workspace_palette.mode,
                ));
                false
            });
            let Ok((open, query, server_query, browse_server_query, browse_cwd, search, mode)) = rx.recv() else {
                continue;
            };
            if let Some((mode, root)) = search {
                let files = mode == crate::palette::workspace::Mode::Files;
                if query.is_empty() || (!files && query.chars().count() < 2) {
                    continue;
                }
                let mut payload = json!({"query":query,"cwd":root,"limit":100});
                let tag = if files {
                    payload["kind"] = json!("file");
                    "projects.searchEntries"
                } else {
                    "projects.searchContent"
                };
                let result = shared_client().ok_or_else(|| "Disconnected".to_owned())
                    .and_then(|client| client.call_result(tag, payload));
                handle.update(move |s, _| crate::palette::workspace::search_results(s,mode,root,query,result));
                continue;
            }
            if mode != crate::palette::workspace::Mode::General {
                continue;
            }
            let browsing = open
                && !query.is_empty()
                && crate::sidebar_palette_is_browse_query(&query);
            if browsing {
                if query == browse_in_flight_or_completed_query && query == browse_server_query {
                    continue;
                }
                browse_in_flight_or_completed_query = query.clone();
                let Some(client) = shared_client() else {
                    continue;
                };
                let mut payload = json!({ "partialPath": query });
                if let Some(cwd) = browse_cwd {
                    payload["cwd"] = Value::String(cwd);
                }
                let result = client.call_result("filesystem.browse", payload);
                handle.update(move |s, _tx| {
                    if !s.sidebar_palette_open || s.sidebar_palette_input.text.trim() != query {
                        return;
                    }
                    s.sidebar_palette_browse_query = query.clone();
                    s.sidebar_palette_browse_entries.clear();
                    if let Ok(Some(value)) = result {
                        s.sidebar_palette_browse_parent = value
                            .get("parentPath")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        if let Some(entries) = value.get("entries").and_then(Value::as_array) {
                            for entry in entries {
                                let Some(name) = entry.get("name").and_then(Value::as_str) else {
                                    continue;
                                };
                                let Some(full_path) = entry.get("fullPath").and_then(Value::as_str) else {
                                    continue;
                                };
                                s.sidebar_palette_browse_entries.push((
                                    name.to_string(),
                                    full_path.to_string(),
                                ));
                            }
                        }
                    }
                });
                continue;
            }
            browse_in_flight_or_completed_query.clear();
            if !browse_server_query.is_empty() {
                handle.update(|s, _tx| {
                    s.sidebar_palette_browse_query.clear();
                    s.sidebar_palette_browse_parent.clear();
                    s.sidebar_palette_browse_entries.clear();
                });
            }
            if !open || query.chars().count() < 2 {
                in_flight_or_completed_query.clear();
                if !server_query.is_empty() {
                    handle.update(|s, _tx| {
                        s.sidebar_palette_server_query.clear();
                        s.sidebar_palette_server_matches.clear();
                    });
                }
                continue;
            }
            if query == in_flight_or_completed_query && query == server_query {
                continue;
            }
            in_flight_or_completed_query = query.clone();
            let Some(client) = shared_client() else {
                continue;
            };
            let result = client.call_result(
                "orchestration.searchThreads",
                json!({ "query": query, "limit": 20 }),
            );
            handle.update(move |s, _tx| {
                if !s.sidebar_palette_open || s.sidebar_palette_input.text.trim() != query {
                    return;
                }
                s.sidebar_palette_server_query = query.clone();
                s.sidebar_palette_server_matches.clear();
                if let Ok(Some(value)) = result {
                    if let Some(matches) = value.get("matches").and_then(Value::as_array) {
                        for row in matches {
                            let Some(thread_id) = row.get("threadId").and_then(Value::as_str) else {
                                continue;
                            };
                            let excerpt = row
                                .get("excerpt")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            let count = row
                                .get("matchCount")
                                .and_then(Value::as_i64)
                                .unwrap_or(1);
                            s.sidebar_palette_server_matches.insert(
                                thread_id.to_string(),
                                (excerpt, count),
                            );
                        }
                    }
                }
            });
        }
    });
}

fn plugin_library_observed_cache_key(s: &ShellState) -> Option<String> {
    if s.surface == "plugins"
        && s.plugins_tab != "mods"
        && !s.plugin_library_active_cache_key.is_empty()
    {
        Some(s.plugin_library_active_cache_key.clone())
    } else {
        None
    }
}

fn plugin_library_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

static PLUGIN_LIBRARY_CACHE_MAY_HAVE_ENTRIES: AtomicBool = AtomicBool::new(false);

fn publish_plugin_library_cache_len(len: usize) {
    PLUGIN_LIBRARY_CACHE_MAY_HAVE_ENTRIES.store(len > 0, Ordering::Relaxed);
}

fn start_plugin_library_cache_gc(handle: AppHandle<ShellState>) {
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(30));
        if !PLUGIN_LIBRARY_CACHE_MAY_HAVE_ENTRIES.load(Ordering::Relaxed) {
            continue;
        }
        let now_ms = plugin_library_now_ms();
        handle.update(move |s, _tx| {
            let active_key = plugin_library_observed_cache_key(s);
            if let Some(active_key) = active_key.as_deref() {
                if let Some(entry) = s.plugin_library_cache.get_mut(active_key) {
                    entry.last_used_ms = now_ms;
                }
            }
            crate::state::collect_plugin_library_cache_garbage(
                &mut s.plugin_library_cache,
                active_key.as_deref(),
                now_ms,
            );
            publish_plugin_library_cache_len(s.plugin_library_cache.len());
        });
    });
}

pub fn start_executor(handle: AppHandle<ShellState>) {
    start_sidebar_palette_search_watcher(handle.clone());
    start_plugin_library_cache_gc(handle.clone());
    let (tx, rx) = channel::<ShellCommand>();
    let _ = CMD_TX.set(tx);
    std::thread::spawn(move || {
        let mut streams = thread_streams::Subscriptions::default();
        let mut mates: Option<(Arc<Client>, String)> = None;
        let mut hub: Option<(Arc<Client>, String)> = None;
        for cmd in rx {
            if let ShellCommand::SubmitFeedback(submission) = cmd {
                submit_feedback(&handle, submission);
                continue;
            }
            if let ShellCommand::WatchHub(project, epoch) = cmd {
                if let Some((client, request)) = hub.take() {
                    client.interrupt_stream(&request);
                }
                if let Some(project) = project {
                    hub = crate::hubs::watch(shared_client(), &handle, project, epoch);
                }
                continue;
            }
            if let ShellCommand::WatchMates(epoch) = cmd {
                if let Some((client, request)) = mates.take() {
                    Client::interrupt_stream(&client, &request);
                }
                if let (Some(epoch), Some(client)) = (epoch, shared_client()) {
                    mates = crate::mates::watch(client, &handle, epoch);
                }
                continue;
            }
            if let ShellCommand::MateAction(action) = cmd {
                crate::mates::execute(shared_client(), &handle, action);
                continue;
            }
            if let ShellCommand::Integrations(request) = cmd {
                let handle = handle.clone();
                let client = shared_client();
                std::thread::spawn(move || request.execute(client, &handle));
                continue;
            }
            if let ShellCommand::Connectors(request) = cmd {
                let handle = handle.clone();
                let client = shared_client();
                std::thread::spawn(move || crate::settings::connectors::execute(client, &handle, request));
                continue;
            }
            if let ShellCommand::FetchSkillCatalog = cmd {
                let handle = handle.clone();
                let client = shared_client();
                std::thread::spawn(move || crate::settings::skills::fetch(client, &handle));
                continue;
            }
            if let ShellCommand::SetSkillEnabled(name, enabled) = cmd {
                crate::settings::skills::save(shared_client(), &handle, name, enabled);
                continue;
            }
            if let ShellCommand::Hubs(request) = cmd {
                crate::hubs::execute(shared_client(), &handle, request);
                continue;
            }
            let Some(client) = shared_client() else {
                if let ShellCommand::Worktrees(_) = cmd {
                    handle.update(|s, _| crate::settings::worktrees::failed(s, "Server disconnected."));
                    continue;
                }
                if let ShellCommand::CreateHub(request) = cmd {
                    handle.update(move |s, _| {
                        s.hub_form.saving = false;
                        s.hub_form.attempt = Some(request);
                        s.space_creator_error = "Server disconnected.".into();
                    });
                    continue;
                }
                if let ShellCommand::SaveAutomation(..) = cmd {
                    handle.update(|s, _| crate::automations::Form::finish(s, Err("Server disconnected.".into())));
                    continue;
                }
                if let ShellCommand::ResolveProposal(..) = cmd {
                    handle.update(|s, _| {
                        s.resolving_proposal = None;
                        push_error_toast(s, "Proposal not updated", "Server disconnected.");
                    });
                    continue;
                }
                if let ShellCommand::RepairState = cmd {
                    handle.update(|s, _| crate::settings::recovery::finish(s, Err("Server disconnected.".into())));
                    continue;
                }
                if let ShellCommand::UsageAnalytics(request) = cmd {
                    handle.update(move |s, _| s.analytics.finish(request, None));
                    continue;
                }
                if let ShellCommand::FetchTodos = cmd {
                    handle.update(|s, _| s.task_load = crate::tasks::Load::Failed);
                    continue;
                }
                if let ShellCommand::Task(request) = cmd {
                    handle.update(move |s, tx| request.finish(s, tx, Err("Server disconnected.".into())));
                    continue;
                }
                #[cfg(target_os = "macos")]
                if let ShellCommand::IslandReply(..) = cmd {
                    handle.update(|s, _| push_error_toast(s, "Message not sent", "Server disconnected."));
                    continue;
                }
                #[cfg(target_os = "macos")]
                if let ShellCommand::QuickChat(request) = cmd {
                    request.finish(&handle, Err("Server disconnected.".into()));
                    continue;
                }
                if let ShellCommand::SendMessage(request) = cmd {
                    restore_failed_send(&handle, request, "Server disconnected.".into());
                } else if let ShellCommand::MessageAction(command) = cmd {
                    handle.update(move |s, _| {
                        s.revisions.finish(command["commandId"].as_str().unwrap_or_default(), false);
                        push_error_toast(s, "Message action failed", "Server disconnected.");
                    });
                } else if let ShellCommand::SetChatMode(id, mode) = cmd {
                    handle.update(move |s, _| {
                        finish_chat_mode(s, &id);
                        push_error_toast(s, mode.error(), "Server disconnected.");
                    });
                } else if let ShellCommand::CanvasExportTarget(job) = cmd {
                    export_targets(handle.clone(), job);
                } else if let ShellCommand::CanvasSend(request) = cmd {
                    request.failed(&handle, "Server disconnected.".into());
                } else if let ShellCommand::RespondInteraction(command) = cmd {
                    handle.update(move |s, _| {
                        s.interactions.failed(&command);
                        s.mates.interactions.failed(&command);
                        #[cfg(target_os = "macos")]
                        s.quick_chat.interactions.failed(&command);
                        #[cfg(target_os = "macos")]
                        s.island.interactions.failed(&command);
                        push_error_toast(s, "Could not send the response", "Server disconnected.");
                    });
                } else if let ShellCommand::ImplementPlan(plan) = cmd {
                    handle.update(move |s, _| {
                        if s.plans.sending.as_ref() == Some(&plan) {
                            s.plans.sending = None;
                        }
                        push_error_toast(s, "Could not start implementation", "Server disconnected.");
                    });
                } else if let ShellCommand::ImportChat(id, _) = cmd {
                    handle.update(move |s, tx| crate::palette::imports::receive(s, id, Err("Server disconnected.".into()), tx));
                } else if matches!(cmd, ShellCommand::CanvasLibraryUpdate(_) | ShellCommand::CanvasDuplicate(_)) {
                    canvas_error(&handle, "canvas.update", "Server disconnected.".into());
                } else if matches!(cmd, ShellCommand::CanvasCreate { .. }) {
                    canvas_error(&handle, "canvas.create", "Server disconnected.".into());
                } else if matches!(cmd, ShellCommand::CanvasChangePages(_)) {
                    canvas_error(&handle, "canvas.changePages", "Server disconnected.".into());
                } else if matches!(cmd, ShellCommand::CanvasComment(_)) {
                    canvas_error(&handle, "canvas.changeComments", "Server disconnected.".into());
                } else if matches!(cmd, ShellCommand::CanvasRestore(_)) {
                    canvas_error(&handle, "canvas.restoreFrames", "Server disconnected.".into());
                } else if matches!(cmd, ShellCommand::CanvasSaveLayout(_)) {
                    canvas_error(&handle, "canvas.layout", "Server disconnected.".into());
                } else if matches!(cmd, ShellCommand::CanvasPlaceImage(_)) {
                    canvas_error(&handle, "canvas.importImage", "Server disconnected.".into());
                }
                continue;
            };
            match cmd {
                ShellCommand::OpenThread(tid) => {
                    let id = tid.clone();
                    handle.update(move |s, tx| activate_thread(s, id, tx));
                    load_thread(&client, &handle, tid);
                }
                ShellCommand::LoadThread(tid) => load_thread(&client, &handle, tid),
                ShellCommand::MessageAction(command) => message_actions::dispatch(&client, &handle, command),
                ShellCommand::SetChatMode(id, mode) => persist_chat_mode(&client, &handle, id, mode),
                #[cfg(target_os = "macos")]
                ShellCommand::QuickChat(request) => send_quick_chat(&client, &handle, request),
                #[cfg(target_os = "macos")]
                ShellCommand::IslandReply(id, text, thread) => {
                    let options = ThreadOptions {
                        selection: thread["modelSelection"].clone(),
                        runtime: thread["runtimeMode"].as_str().unwrap_or("approval-required").into(),
                        interaction: thread["interactionMode"].as_str().unwrap_or("default").into(),
                    };
                    let result = if model_selection_provider_enabled(&handle, &options.selection) {
                        let command = turn_with_options(&id, &text, vec![], &options);
                        client.call_result("orchestration.dispatchCommand", command)
                    } else {
                        Err("Provider is disabled in Synara settings.".into())
                    };
                    if !matches!(result, Ok(Some(_))) {
                        handle.update(|s, _| push_error_toast(s, "Could not confirm the message", "Check the conversation before trying again."));
                    }
                }
                #[cfg(target_os = "macos")]
                ShellCommand::LoadQuickChat(id) => {
                    let detail = client.call("orchestration.getThreadDetailSnapshot", json!({"threadId":id}));
                    handle.update(move |s, _| {
                        if let Some(detail) = detail {
                            s.quick_chat.update(&id, &detail);
                            crate::island::update(s, &id, &detail);
                        }
                    });
                }
                ShellCommand::WatchMates(_) | ShellCommand::MateAction(_) => unreachable!(),
                ShellCommand::FetchSkillCatalog | ShellCommand::SetSkillEnabled(..) => unreachable!(),
                ShellCommand::Connectors(_) | ShellCommand::Integrations(_) => unreachable!(),
                ShellCommand::WatchThreads(ids) => streams.reconcile(&client, &handle, ids),
                ShellCommand::CreateHub(request) => create_hub(&client, &handle, request),
                ShellCommand::Hubs(_) | ShellCommand::WatchHub(..) => unreachable!(),
                ShellCommand::RefreshKeybindings => refresh_keybindings(&client, &handle),
                ShellCommand::EditKeybindings(edits) => edit_keybindings(&client, &handle, edits),
                ShellCommand::NewThread => {
                    handle.update(|s, _tx| {
                        crate::split_chat::switch_thread(s, None);
                        s.reset_draft_workspace();
                        s.selected_thread = None;
                        sync_thread_streams(s);
                        s.messages.clear();
                        s.composer_resume_target_available = false;
                        s.transcript_visible_limit = 80;
                    });
                }
                ShellCommand::NewTerminalThread(project_id) => {
                    create_terminal_thread(&client, &handle, &project_id);
                }
                ShellCommand::OpenProjectDialog => {
                    handle.update(|_s, tx| open_project_folder_dialog(tx));
                }
                ShellCommand::SendMessage(request) => send_message(&client, &handle, request),
                ShellCommand::CreateSidechat => create_sidechat(&client, &handle),
                ShellCommand::OpenSidechat(tid) => open_sidechat(&client, &handle, tid),
                ShellCommand::SendSidechatMessage(text) => send_sidechat_message(&client, &handle, text),
                ShellCommand::PrStatus(id, root) => {
                    let client = client.clone();
                    let handle = handle.clone();
                    std::thread::spawn(move || {
                        let read = |method| client.call_result(method,json!({"cwd":root}))?
                            .ok_or_else(|| "Git status is unavailable.".to_owned());
                        let result = read("git.status").and_then(|status|
                            read("git.listBranches").map(|branches| (status,branches)));
                        handle.update(move |s,_| crate::diff::pr_status(s, id, root, result));
                    });
                }
                ShellCommand::SummarizeDiff(id, payload, cancel) => {
                    let client = client.clone();
                    let handle = handle.clone();
                    std::thread::spawn(move || {
                        let result = client.call_cancellable("git.summarizeDiff", payload, &cancel);
                        handle.update(move |s,_| crate::diff::summarized(s,id,result));
                    });
                }
                ShellCommand::CancelGitGeneration(payload) => {
                    let client = client.clone();
                    let handle = handle.clone();
                    std::thread::spawn(move || {
                        if let Err(message) = client.call_result("git.cancelGeneration", payload) {
                            handle.update(move |s, _| push_error_toast(s, "Could not cancel generation", &message));
                        }
                    });
                }
                ShellCommand::GitAction(payload) => {
                    let client=client.clone();
                    let handle=handle.clone();
                    std::thread::spawn(move || {
                        let mut outcome = None;
                        let result = client.call_result_with_chunks("git.runStackedAction", payload, |event| {
                            if event["kind"] == "action_finished" {
                                outcome = event.get("result").cloned();
                            }
                            if event["kind"] == "phase_started" {
                                if let Some(label) = event["label"].as_str().map(str::to_owned) {
                                    let generation = event["generationId"].as_str().map(str::to_owned);
                                    handle.update(move |s, _| crate::diff::progress(s, label, generation));
                                }
                            }
                        });
                        handle.update(move |s,_| crate::diff::committed(s,result.map(|_| outcome)));
                    });
                }
                ShellCommand::Debug(method,payload) => {
                    let client=client.clone();
                    let handle=handle.clone();
                    std::thread::spawn(move || {
                        let result=client.call_result(method,payload.clone());
                        handle.update(move |s,tx| crate::editor_debug::receive(s,method,payload,result,tx));
                    });
                }
                ShellCommand::FetchDiff(id,method,payload) => {
                    let client=client.clone();
                    let handle=handle.clone();
                    std::thread::spawn(move || {
                        let result=client.call_result(method,payload);
                        handle.update(move |s,_| s.diff.receive(id,result));
                    });
                }
                ShellCommand::OpenExplorerFile(path) => open_explorer_file(&client, &handle, path, None),
                ShellCommand::OpenLocation(loc) => {
                    let path = std::path::Path::new(&loc.root).join(&loc.path).to_string_lossy().into_owned();
                    open_explorer_file(&client, &handle, path, Some(loc));
                }
                ShellCommand::EditorRequest(id, operation, payload) => {
                    let client = client.clone();
                    let handle = handle.clone();
                    std::thread::spawn(move || {
                        let result = client.call_result("editor.intelligence", payload.clone());
                        handle.update(move |s, tx| {
                            crate::palette::workspace::editor_result(s,id,operation,payload,result,tx);
                        });
                    });
                }
                ShellCommand::SaveExplorerFile => save_explorer_file(&client, &handle),
                ShellCommand::StopTurn(tid) => stop_turn(&client, &handle, tid),
                ShellCommand::ResumeTurn => resume_turn(&client, &handle),
                ShellCommand::CompactThread(tid) => compact_thread(&client, &handle, tid),
                ShellCommand::RespondInteraction(command) => respond_interaction(&client, &handle, command),
                ShellCommand::ImplementPlan(plan) => implement_plan(&client, &handle, plan),
                ShellCommand::RespondClaudeCacheReview {
                    thread_id,
                    review_id,
                    message_id,
                    decision,
                    disable_future_reviews,
                } => respond_claude_cache_review(
                    &client,
                    &handle,
                    thread_id,
                    review_id,
                    message_id,
                    decision,
                    disable_future_reviews,
                ),
                ShellCommand::RenameThread(tid, title) => {
                    let cmd = json!({
                        "type": "thread.meta.update",
                        "commandId": uuid(),
                        "threadId": tid,
                        "title": title,
                        "createdAt": now_iso(),
                    });
                    let _ = client.call_result("orchestration.dispatchCommand", cmd);
                }
                ShellCommand::DeleteThread(tid) => delete_thread(&client, &handle, tid),
                ShellCommand::SnoozeThread(tid, until) => {
                    let cmd = json!({
                        "type": "thread.meta.update", "threadId": tid, "snoozedUntil": until,
                        "commandId": uuid(), "createdAt": now_iso(),
                    });
                    match client.call_result("orchestration.dispatchCommand", cmd) {
                        Ok(Some(_)) => refresh_shell_snapshot(&client, &handle),
                        result => handle.update(move |s, _| {
                            let error = result.err().unwrap_or_else(|| "Empty backend reply.".into());
                            push_error_toast(s, "Unable to update snooze", &error);
                        }),
                    }
                }
                ShellCommand::PinThread(tid, pinned) => {
                    let cmd = json!({
                        "type": "thread.meta.update",
                        "commandId": uuid(),
                        "threadId": tid,
                        "isPinned": pinned,
                        "createdAt": now_iso(),
                    });
                    let _ = client.call_result("orchestration.dispatchCommand", cmd);
                }
                ShellCommand::ArchiveThread(tid) => archive_thread(&client, &handle, tid),
                ShellCommand::ArchiveThreads(tids) => archive_threads(&client, &handle, tids),
                ShellCommand::UnarchiveThread(tid) => unarchive_thread(&client, &handle, tid),
                ShellCommand::ArchiveUndoExpired(tid, sequence) => {
                    finish_archive_undo_cleanup(&client, &handle, &tid, sequence)
                }
                ShellCommand::ArchiveCleanupDismissed(tid, sequence) => {
                    finish_archive_undo_cleanup(&client, &handle, &tid, sequence)
                }
                ShellCommand::FetchBillingStatus => fetch_billing_status(&client, &handle),
                ShellCommand::BillingCheckout(interval) => billing_redirect(&client, &handle, "account.billingCheckout", json!({ "interval": interval }), "Opened checkout in browser"),
                ShellCommand::BillingPortal => billing_redirect(&client, &handle, "account.billingPortal", json!({}), "Opened billing portal in browser"),
                ShellCommand::SignInSso(provider) => sign_in_sso(&client, &handle, provider),
                ShellCommand::PairBegin => pair_flow(&client, &handle, false),
                ShellCommand::PairNewCode => pair_flow(&client, &handle, true),
                ShellCommand::ImportScan => import_scan(&client, &handle),
                ShellCommand::ImportChat(id, request) => {
                    let client = client.clone();
                    let handle = handle.clone();
                    std::thread::spawn(move || {
                        let result = crate::palette::imports::execute(&client, request);
                        if result.as_ref().is_ok_and(|v| v["threadId"].is_string()) {
                            refresh_shell_snapshot(&client, &handle);
                        }
                        handle.update(move |s, tx| crate::palette::imports::receive(s, id, result, tx));
                    });
                }
                ShellCommand::ImportRun(keys) => import_run(&client, &handle, keys),
                ShellCommand::CreateProjectAtPath(path, space) => create_project_at_path(&client, &handle, path, space),
                ShellCommand::PinProject(project_id, pinned) => {
                    let cmd = project_meta_update_pin_command(&project_id, pinned);
                    match client.call_result("orchestration.dispatchCommand", cmd) {
                        Ok(Some(_)) => {}
                        Ok(None) => handle.update(move |s, _tx| {
                            revert_project_pin(s, &project_id, pinned);
                            push_error_toast(
                                s,
                                project_pin_error_title(pinned),
                                "The backend returned an empty reply.",
                            );
                        }),
                        Err(error) => handle.update(move |s, _tx| {
                            revert_project_pin(s, &project_id, pinned);
                            push_error_toast(s, project_pin_error_title(pinned), &error);
                        }),
                    }
                }
                ShellCommand::MoveProjectToSpace(project_id, previous_space_id, next_space_id) => {
                    let cmd = project_meta_update_space_command(
                        &project_id,
                        next_space_id.as_deref(),
                    );
                    match client.call_result("orchestration.dispatchCommand", cmd) {
                        Ok(Some(_)) => {}
                        Ok(None) => handle.update(move |s, _tx| {
                            revert_project_space(
                                s,
                                &project_id,
                                next_space_id.as_deref(),
                                previous_space_id.as_deref(),
                            );
                            push_error_toast(
                                s,
                                "Unable to move project",
                                "The backend returned an empty reply.",
                            );
                        }),
                        Err(error) => handle.update(move |s, _tx| {
                            revert_project_space(
                                s,
                                &project_id,
                                next_space_id.as_deref(),
                                previous_space_id.as_deref(),
                            );
                            push_error_toast(s, "Unable to move project", &error);
                        }),
                    }
                }
                ShellCommand::CreateSpaceForProject {
                    project_id,
                    previous_space_id,
                    space_id,
                    name,
                    icon,
                } => {
                    let create = space_create_command(&space_id, &name, &icon);
                    let create_result = client.call_result("orchestration.dispatchCommand", create);
                    let created = match create_result {
                        Ok(Some(_)) => true,
                        Ok(None) => {
                            let project_id = project_id.clone();
                            let space_id = space_id.clone();
                            let previous_space_id = previous_space_id.clone();
                            handle.update(move |s, _tx| {
                                s.spaces.retain(|(id, _)| id != &space_id);
                                revert_project_space(
                                    s,
                                    &project_id,
                                    Some(space_id.as_str()),
                                    previous_space_id.as_deref(),
                                );
                                push_error_toast(
                                    s,
                                    "Unable to save the space",
                                    "The backend returned an empty reply.",
                                );
                            });
                            false
                        }
                        Err(error) => {
                            let project_id = project_id.clone();
                            let space_id = space_id.clone();
                            let previous_space_id = previous_space_id.clone();
                            handle.update(move |s, _tx| {
                                s.spaces.retain(|(id, _)| id != &space_id);
                                revert_project_space(
                                    s,
                                    &project_id,
                                    Some(space_id.as_str()),
                                    previous_space_id.as_deref(),
                                );
                                push_error_toast(s, "Unable to save the space", &error);
                            });
                            false
                        }
                    };
                    if !created {
                        continue;
                    }
                    let cmd = project_meta_update_space_command(&project_id, Some(&space_id));
                    match client.call_result("orchestration.dispatchCommand", cmd) {
                        Ok(Some(_)) => {}
                        Ok(None) => {
                            let project_id = project_id.clone();
                            let space_id = space_id.clone();
                            let previous_space_id = previous_space_id.clone();
                            let title = format!("{name} was created, but the project was not moved");
                            handle.update(move |s, _tx| {
                                revert_project_space(
                                    s,
                                    &project_id,
                                    Some(space_id.as_str()),
                                    previous_space_id.as_deref(),
                                );
                                push_error_toast(
                                    s,
                                    &title,
                                    "The backend returned an empty reply.",
                                );
                            });
                        }
                        Err(error) => {
                            let project_id = project_id.clone();
                            let space_id = space_id.clone();
                            let previous_space_id = previous_space_id.clone();
                            let title = format!("{name} was created, but the project was not moved");
                            handle.update(move |s, _tx| {
                                revert_project_space(
                                    s,
                                    &project_id,
                                    Some(space_id.as_str()),
                                    previous_space_id.as_deref(),
                                );
                                push_error_toast(s, &title, &error);
                            });
                        }
                    }
                }
                ShellCommand::FetchDevServers => fetch_dev_servers(&client, &handle),
                ShellCommand::FetchLocalServers => fetch_local_servers(&client, &handle),
                ShellCommand::StopDevServer(project_id) => stop_dev_server(&client, &handle, project_id),
                ShellCommand::StartProjectDevServer {
                    project_id,
                    project_name,
                    project_root,
                    command,
                    cwd,
                } => start_project_dev_server(
                    &client,
                    &handle,
                    project_id,
                    project_name,
                    project_root,
                    command,
                    cwd,
                ),
                ShellCommand::PersistProjectRunScripts(project_id, scripts) => {
                    persist_project_run_scripts(&client, &project_id, &scripts)
                },
                ShellCommand::DiscoverProjectScripts { cwd } => {
                    discover_project_scripts(&client, &handle, cwd)
                },
                ShellCommand::OpenPathInEditor(target) => open_path_in_editor(&client, &handle, target),
                ShellCommand::OpenKeybindingsFile(target) => open_keybindings_file(&client, &handle, target),
                ShellCommand::SubmitFeedback(submission) => submit_feedback(&handle, submission),
                ShellCommand::CanvasList(section) => canvas_list(&client, &handle, section),
                ShellCommand::CanvasLibraryUpdate(payload) => canvas_write(&client, &handle, "canvas.update", payload),
                ShellCommand::CanvasDuplicate(id) => canvas_write(&client, &handle, "canvas.duplicate", json!({"id":id})),
                ShellCommand::CanvasPaste(work) => {
                    let image = crate::composer::paste_clipboard_image();
                    handle.update(move |s, _| {
                        if s.canvas.active_work_id != work || s.canvas.read_only || s.canvas.sending {
                            return;
                        }
                        if let Some(name) = image {
                            if !s.canvas.attachments.contains(&name) {
                                s.canvas.attachments.push(name);
                            }
                        } else {
                            push_error_toast(s, "Paste image", "Copy an image to the clipboard first.");
                        }
                    });
                }
                ShellCommand::CanvasSend(request) => request.run(&client, &handle),
                ShellCommand::CanvasOpen(id) => canvas_get(&client, &handle, id, true, None),
                ShellCommand::CanvasOpenChat { work, thread } => {
                    open_canvas_thread(&client, &handle, thread, work);
                }
                ShellCommand::CanvasRefresh(id) => canvas_get(&client, &handle, id, false, None),
                ShellCommand::CanvasCreate { resource, title, folder, project } => {
                    let mut payload = json!({"title": title, "folderId": folder});
                    let method = match resource {
                        crate::canvas_library::Resource::Canvas => {
                            payload["projectId"] = json!(project);
                            "canvas.create"
                        }
                        crate::canvas_library::Resource::Folder => {
                            payload["id"] = json!(uuid());
                            "canvas.createFolder"
                        }
                    };
                    canvas_write(&client, &handle, method, payload);
                }
                ShellCommand::CanvasChangePages(payload) => canvas_write(&client, &handle, "canvas.changePages", payload),
                ShellCommand::CanvasComment(payload) => canvas_write(&client, &handle, "canvas.changeComments", payload),
                ShellCommand::CanvasPutFrame(payload) => canvas_write(&client, &handle, "canvas.putFrame", payload),
                ShellCommand::CanvasEditLayers(payload) => canvas_write(&client, &handle, "canvas.editLayers", payload),
                ShellCommand::CanvasRestore(payload) => canvas_write(&client, &handle, "canvas.restoreFrames", payload),
                ShellCommand::CanvasPlaceImage(request) => {
                    if let Err(error) = request.run(&client, &handle) {
                        canvas_error(&handle, "canvas.importImage", error);
                    }
                }
                ShellCommand::CanvasLoadImage { work, asset, hash, pixels } => {
                    if let Err(error) = crate::design_canvas::images::load(&client, work, asset, hash, pixels) {
                        canvas_error(&handle, "canvas.getAsset", error);
                    } else {
                        // Filtered layers need a view rebuild to derive pixels from the loaded source.
                        handle.update(|_, _| {});
                    }
                }
                ShellCommand::CanvasSaveLayout(payload) => canvas_write(&client, &handle, "canvas.layout", payload),
                ShellCommand::CanvasExportTarget(job) => export_targets(handle.clone(), job),
                ShellCommand::PasteClipboardImage => {
                    if let Some(name) = crate::composer::paste_clipboard_image() {
                        handle.update(move |s, _tx| {
                            if !s.attachments.contains(&name) {
                                s.attachments.push(name.clone());
                            }
                            s.toasts.push(crate::state::ToastRow {
                                id: s.toasts.len() as u64 + 1,
                                title: "Image pasted".into(),
                                body: format!("Attached {name} from clipboard."),
                                provider_actions: false,
                                ..Default::default()
                            });
                        });
                    }
                }
                ShellCommand::BrowserNavigate(url) => browser_navigate(&handle, url),
                ShellCommand::BrowserInputClick(x, y) => browser_input(&handle, "browser_input_click", json!({"x": x, "y": y})),
                ShellCommand::BrowserInputWheel(x, y, dx, dy) => browser_input(&handle, "browser_input_wheel", json!({"x": x, "y": y, "dx": dx, "dy": dy})),
                ShellCommand::BrowserInputText(text) => browser_input(&handle, "browser_input_key", json!({"text": text})),
                ShellCommand::BrowserInputKey(key) => browser_input(&handle, "browser_input_key", json!({"key": key})),
                ShellCommand::BrowserOpenNative(url) => {
                    if url.starts_with("https://") || url.starts_with("http://") {
                        let helper = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                            .join("../native/webview/synara-webview");
                        let launched = helper.is_file()
                            && std::process::Command::new(&helper).arg(&url).spawn().is_ok();
                        if !launched {
                            let _ = std::process::Command::new("open").arg(&url).spawn();
                        }
                    }
                }
                ShellCommand::OpenThreadPath(tid, term, cwd) => {
                    open_terminal_session(&client, &handle, true, tid, term, cwd, true);
                }
                ShellCommand::TerminalOpen(workspace) => terminal_open(&client, &handle, workspace, None),
                ShellCommand::TerminalOpenFor(workspace, thread_id) => {
                    terminal_open(&client, &handle, workspace, Some(thread_id));
                }
                ShellCommand::WorkspaceNewTerminal => workspace_new_terminal(&client, &handle),
                ShellCommand::WorkspaceSelectTerminal(terminal_id) => {
                    workspace_select_terminal(&client, &handle, &terminal_id);
                }
                ShellCommand::TerminalClose(workspace) => terminal_close(&client, &handle, workspace, None),
                ShellCommand::TerminalCloseTarget(workspace, thread_id, terminal_id) => terminal_close(
                    &client,
                    &handle,
                    workspace,
                    Some((thread_id, terminal_id)),
                ),
                ShellCommand::TerminalWriteTarget(thread_id, terminal_id, data) => {
                    client.call(
                        "terminal.write",
                        json!({"threadId": thread_id, "terminalId": terminal_id, "data": data}),
                    );
                }
                ShellCommand::OpenProviderSignIn(provider, instance_id, label) => {
                    open_provider_sign_in(&client, &handle, provider, instance_id, label, 0);
                }
                ShellCommand::OpenExternalUrl(url) => open_external_url(&url),
                ShellCommand::CopyText(text) => copy_text_to_clipboard(&text),
                ShellCommand::CloseProviderSignIn => close_provider_sign_in(&client, &handle),
                ShellCommand::RetryProviderSignIn => retry_provider_sign_in(&client, &handle),
                ShellCommand::TerminalResize(key, cols, rows, generation) => {
                    let current = {
                        let (tx, rx) = channel();
                        let key_for_read = key.clone();
                        handle.update(move |s, _tx| {
                            let current = s
                                .terminal_emulators
                                .get(&key_for_read)
                                .map(|emulator| (emulator.resize_generation, emulator.pending_backend_size));
                            let _ = tx.send(current);
                        });
                        rx.recv().ok().flatten()
                    };
                    if current != Some((generation, Some((cols, rows)))) {
                        continue;
                    }
                    let Some((thread_id, terminal_id)) = key.split_once(':') else {
                        continue;
                    };
                    let resize_result = client.call_result(
                        "terminal.resize",
                        json!({"threadId": thread_id, "terminalId": terminal_id, "cols": cols, "rows": rows}),
                    );
                    let key_for_update = key.clone();
                    handle.update(move |s, _tx| {
                        if let Some(emulator) = s.terminal_emulators.get_mut(&key_for_update) {
                            if emulator.resize_generation == generation {
                                if resize_result.is_ok() {
                                    emulator.sent_backend_size = Some((cols, rows));
                                }
                                emulator.pending_backend_size = None;
                            }
                        }
                    });
                }
                ShellCommand::TerminalAckOutput(thread_id, terminal_id, bytes) => {
                    client.call(
                        "terminal.ackOutput",
                        json!({"threadId": thread_id, "terminalId": terminal_id, "bytes": bytes}),
                    );
                }
                ShellCommand::UpdateProvider(provider) => {
                    match client.call_result("server.updateProvider", json!({"provider": provider})) {
                        Ok(_) => refresh_shell_snapshot(&client, &handle),
                        Err(error) => handle.update(move |s, _tx| push_error_toast(s, "Provider update failed", &error)),
                    }
                }
                ShellCommand::FetchRecap => {
                    fetch_recap(&client, &handle);
                    handle.update(|s,_| crate::workspace_sidebar::usage::refresh(s));
                }
                ShellCommand::Worktrees(request) => {
                    let handle = handle.clone();
                    std::thread::spawn(move || request.execute(&client, &handle));
                }
                ShellCommand::RepairState => {
                    let client = client.clone();
                    let handle = handle.clone();
                    std::thread::spawn(move || {
                        let result = crate::settings::recovery::repair(&client);
                        handle.update(move |s, _| crate::settings::recovery::finish(s, result));
                    });
                }
                ShellCommand::UsageAnalytics(request) => {
                    let client = client.clone();
                    let handle = handle.clone();
                    std::thread::spawn(move || {
                        let data = client.call("stats.getUsageAnalytics", request.payload());
                        let view = data.as_ref().map(|v| request.summarize(v));
                        handle.update(move |s, _| s.analytics.finish(request, view));
                    });
                }
                ShellCommand::FetchProfile => {
                    let client = client.clone();
                    let handle = handle.clone();
                    std::thread::spawn(move || fetch_profile(&client, &handle));
                }
                ShellCommand::FetchProviderUsage(generation) => {
                    let client = client.clone();
                    let handle = handle.clone();
                    std::thread::spawn(move || fetch_provider_usage(&client, &handle, generation));
                }
                ShellCommand::ModsRefresh => mods_refresh(&client, &handle),
                ShellCommand::ModSetEnabled {
                    mod_id,
                    enabled,
                    approved_capabilities,
                } => mods_set_enabled(&client, &handle, &mod_id, enabled, approved_capabilities),
                ShellCommand::ModDispatchAction {
                    mod_id,
                    action_id,
                    payload,
                } => mods_dispatch_action(&client, &handle, &mod_id, &action_id, payload),
                ShellCommand::FetchTodos => fetch_todos(&client, &handle),
                ShellCommand::FetchAutomations => fetch_automations(&client, &handle),
                ShellCommand::FetchCodeReview => fetch_code_review(&client, &handle),
                ShellCommand::FetchReviewDetail(p, r, n, k) => fetch_review_detail(&client, &handle, &p, &r, n, &k),
                ShellCommand::ReviewCommentPost(p, r, n, body, kind) => {
        let payload = serde_json::json!({"projectId": p, "repository": r, "number": n, "body": body});
        if client.call_result("pullRequests.comment", payload).is_ok() {
            fetch_review_detail(&client, &handle, &p, &r, n, &kind);
        }
    },
    ShellCommand::ReviewAction(p, r, n, act, kind, method) => {
        let payload = serde_json::json!({"projectId": p, "repository": r, "number": n, "action": act, "mergeMethod": method});
        if client.call_result("pullRequests.action", payload).is_ok() {
            fetch_review_detail(&client, &handle, &p, &r, n, &kind);
            fetch_code_review(&client, &handle);
        }
    },
    ShellCommand::FetchReviewDiff(p, r, n) => {
        let payload = serde_json::json!({"projectId": p, "repository": r, "number": n});
        let mut patch = String::new();
        let mut truncated = false;
        let mut available = false;
        if let Ok(Some(v)) = client.call_result("pullRequests.diff", payload) {
            patch = v.get("patch").and_then(|x| x.as_str()).unwrap_or("").to_string();
            truncated = v.get("truncated").and_then(|x| x.as_bool()).unwrap_or(false);
            available = true;
        }
        handle.update(move |s, _tx| {
            s.review_diff = patch;
            s.review_diff_truncated = truncated;
            s.review_diff_state = if available { "ready".into() } else { "unavailable".into() };
        });
    },
    ShellCommand::PinReview(p, r, n, pin) => {
                    let payload = serde_json::json!({"projectId": p, "repository": r, "number": n, "isPinned": pin});
                    if client.call_result("pullRequests.setPinned", payload).is_ok() {
                        fetch_code_review(&client, &handle);
                    }
                },
                ShellCommand::SetAutomationEnabled(id, enabled) => automation_action(&client, &handle, "automation.update", serde_json::json!({"id": id, "enabled": enabled})),
                ShellCommand::RunAutomationNow(id) => automation_action(&client, &handle, "automation.runNow", serde_json::json!({"automationId": id})),
                ShellCommand::SaveAutomation(payload, draft) => save_automation(&client, &handle, payload, draft),
                ShellCommand::ResolveProposal(id, resolution) => {
                    automation_action(&client, &handle, "automation.resolveProposal", serde_json::json!({
                        "automationId":id, "resolution":resolution
                    }));
                    handle.update(|s, _| s.resolving_proposal = None);
                }
                ShellCommand::DeleteAutomation(id) => automation_action(&client, &handle, "automation.delete", serde_json::json!({"id": id})),
                ShellCommand::UpdateAutomationFields(id, name, prompt) => update_automation_fields(&client, &handle, &id, &name, &prompt),
                ShellCommand::MarkAutomationRunRead(run_id, unread) => automation_action(&client, &handle, "automation.markRunRead", serde_json::json!({"runId": run_id, "unread": unread})),
                ShellCommand::CancelAutomationRun(run_id) => automation_action(&client, &handle, "automation.cancelRun", serde_json::json!({"runId": run_id})),
                ShellCommand::ArchiveAutomationRun(run_id) => automation_action(&client, &handle, "automation.archiveRun", serde_json::json!({"runId": run_id, "archived": true})),
                ShellCommand::Task(request) => task_actions::run(&client, &handle, request),
                ShellCommand::UpdateAccount(update) => {
                    if let Err(error) = update.save(&client) {
                        handle.update(move |s, _| push_error_toast(s, "Account update failed", &error));
                    }
                    crate::bridge::sync_server_provider_settings(&client, &handle);
                }
                ShellCommand::UpdateGeneral(patch) => {
                    // Settings and keep-awake streams publish the authoritative state.
                    if let Err(error) = client.call_result("server.updateSettings", patch) {
                        handle.update(move |s, _| push_error_toast(s, "Settings update failed", &error));
                    }
                }
                ShellCommand::SetProviderEnabled(provider, enabled) => {
                    let mut providers_patch = Map::new();
                    providers_patch.insert(provider.clone(), json!({"enabled": enabled}));
                    let patch = json!({"providers": Value::Object(providers_patch)});
                    match client.call_result("server.updateSettings", patch) {
                        Ok(_) => {
                            let _ = client.call_result("server.refreshProviders", json!({}));
                            refresh_shell_snapshot(&client, &handle);
                            crate::bridge::fetch_model_catalog(&client, &handle);
                        }
                        Err(error) => handle.update(move |s, _tx| {
                            // Roll back to the inverse of the rejected target state.
                            // A blind toggle would race with a second click queued
                            // while the first settings patch was still in flight.
                            if enabled {
                                if !s.disabled_providers.iter().any(|disabled| disabled == &provider) {
                                    s.disabled_providers.push(provider.clone());
                                    s.disabled_providers.sort();
                                }
                            } else {
                                s.disabled_providers.retain(|disabled| disabled != &provider);
                            }
                            crate::save_disabled_providers(&s.disabled_providers);
                            push_error_toast(s, "Provider update failed", &error);
                        }),
                    }
                }
                ShellCommand::SetClaudeConfirmColdCacheResume(enabled) => {
                    match client.call_result(
                        "server.updateSettings",
                        json!({"providers": {"claudeAgent": {"confirmColdCacheResume": enabled}}}),
                    ) {
                        Ok(_) => {}
                        Err(error) => handle.update(move |s, _tx| {
                            s.claude_confirm_cold_cache_resume = !enabled;
                            push_error_toast(s, "Claude setting update failed", &error);
                        }),
                    }
                }
                ShellCommand::SetClaudeEnableArtifacts(enabled) => {
                    match client.call_result(
                        "server.updateSettings",
                        json!({"providers": {"claudeAgent": {"enableArtifacts": enabled}}}),
                    ) {
                        Ok(_) => {}
                        Err(error) => handle.update(move |s, _tx| {
                            s.claude_enable_artifacts = !enabled;
                            push_error_toast(s, "Claude setting update failed", &error);
                        }),
                    }
                }
                ShellCommand::SetClaudeBinaryPath(value, rollback) => {
                    match client.call_result(
                        "server.updateSettings",
                        json!({"providers": {"claudeAgent": {"binaryPath": value.clone()}}}),
                    ) {
                        Ok(_) => {}
                        Err(error) => handle.update(move |s, _tx| {
                            s.claude_binary_path_committed = rollback.clone();
                            if !s.claude_binary_path_input.focused
                                || s.claude_binary_path_input.text == value
                            {
                                s.claude_binary_path_input = rune::TextEdit::new(rollback.clone());
                            }
                            push_error_toast(s, "Claude setting update failed", &error);
                        }),
                    }
                }
                ShellCommand::SetClaudeHomePath(value, rollback) => {
                    match client.call_result(
                        "server.updateSettings",
                        json!({"providers": {"claudeAgent": {"homePath": value.clone()}}}),
                    ) {
                        Ok(_) => {}
                        Err(error) => handle.update(move |s, _tx| {
                            s.claude_home_path_committed = rollback.clone();
                            if !s.claude_home_path_input.focused
                                || s.claude_home_path_input.text == value
                            {
                                s.claude_home_path_input = rune::TextEdit::new(rollback.clone());
                            }
                            push_error_toast(s, "Claude setting update failed", &error);
                        }),
                    }
                }
                ShellCommand::ResetProviderEnablement(providers, rollback_disabled) => {
                    let mut providers_patch = Map::new();
                    for provider in &providers {
                        providers_patch.insert(provider.clone(), json!({"enabled": true}));
                    }
                    let patch = json!({"providers": Value::Object(providers_patch)});
                    match client.call_result("server.updateSettings", patch) {
                        Ok(_) => {
                            let _ = client.call_result("server.refreshProviders", json!({}));
                            refresh_shell_snapshot(&client, &handle);
                            crate::bridge::fetch_model_catalog(&client, &handle);
                        }
                        Err(error) => handle.update(move |s, _tx| {
                            s.disabled_providers = rollback_disabled;
                            crate::save_disabled_providers(&s.disabled_providers);
                            push_error_toast(s, "Provider update failed", &error);
                        }),
                    }
                }
                ShellCommand::UpdateCustomModels(updates) => {
                    let mut providers_patch = Map::new();
                    for (provider, models, _) in &updates {
                        providers_patch.insert(
                            provider.clone(),
                            json!({"customModels": models}),
                        );
                    }
                    let patch = json!({"providers": Value::Object(providers_patch)});
                    match client.call_result("server.updateSettings", patch) {
                        Ok(_) => {
                            crate::bridge::fetch_model_catalog(&client, &handle);
                        }
                        Err(error) => handle.update(move |s, _tx| {
                            for (provider, _, rollback) in &updates {
                                s.custom_models_by_provider
                                    .insert(provider.clone(), rollback.clone());
                            }
                            push_error_toast(s, "Custom model update failed", &error);
                        }),
                    }
                }
                ShellCommand::RefreshProviders => {
                    match client.call_result("server.refreshProviders", json!({})) {
                        Ok(_) => refresh_shell_snapshot(&client, &handle),
                        Err(error) => handle.update(move |s, _tx| push_error_toast(s, "Provider refresh failed", &error)),
                    }
                    crate::bridge::fetch_model_catalog(&client, &handle);
                }
                ShellCommand::FetchPluginLibrary => fetch_plugin_library(&client, &handle),
                ShellCommand::FetchProviderAgents(provider, instance_id, cwd) => {
                    crate::bridge::fetch_provider_agents(
                        &client,
                        &handle,
                        &provider,
                        &instance_id,
                        cwd.as_deref(),
                    );
                }
                ShellCommand::FetchProviderSkills(
                    provider,
                    instance_id,
                    cwd,
                    thread_id,
                    agent_dir,
                ) => {
                    crate::bridge::fetch_provider_skills(
                        &client,
                        &handle,
                        &provider,
                        &instance_id,
                        cwd.as_deref(),
                        thread_id.as_deref(),
                        agent_dir.as_deref(),
                    );
                }
            }
        }
    });
}


/// Fetch any visual spec the transcript has not loaded yet. Cheap: visuals are
/// content-addressed, so each id is fetched once and cached in state.
fn fetch_missing_visual_specs(
    client: &Arc<Client>,
    handle: &AppHandle<ShellState>,
    tid: &str,
) {
    let (tx, rx) = channel();
    handle.update(move |s, _tx2| {
        let missing: Vec<String> = s
            .visuals
            .iter()
            .filter(|v| v.spec.is_none())
            .map(|v| v.visual_id.clone())
            .collect();
        let _ = tx.send(missing);
    });
    let missing = rx.recv().unwrap_or_default();
    for vid in missing {
        let payload = json!({"threadId": tid, "visualId": vid});
        if let Some(res) = client.call("orchestration.getInlineVisual", payload) {
            if let Some(html) = res.get("html").and_then(Value::as_str) {
                let spec = html.to_string();
                let vid2 = vid.clone();
                handle.update(move |s, _tx2| {
                    if let Some(v) = s.visuals.iter_mut().find(|v| v.visual_id == vid2) {
                        v.spec = Some(spec.clone());
                    }
                });
            }
        }
    }
}

fn queue_workspace_terminal_open_if_needed(handle: &AppHandle<ShellState>, tid: &str) {
    let (tx, rx) = channel();
    let thread_id = tid.to_string();
    handle.update(move |s, _tx| {
        let workspace = s.terminal_workspace_for(&thread_id);
        let terminal_id = workspace.active_terminal_id.clone();
        let should_open = workspace.terminal_open
            && !s.terminal_key_running(&thread_id, &terminal_id);
        let _ = tx.send(should_open);
    });
    if rx.recv().unwrap_or(false) {
        crate::commands::send(ShellCommand::TerminalOpenFor(true, tid.to_string()));
    }
}

pub(super) fn open_thread(s: &mut ShellState, tid: String, tx: &mut rune::Tx) {
    activate_thread(s, tid.clone(), tx);
    send(ShellCommand::LoadThread(tid));
}

fn open_canvas_thread(client: &Arc<Client>, handle: &AppHandle<ShellState>, tid: String, work: String) {
    let id = tid.clone();
    handle.update(move |s, _| {
        if s.canvas.active_work_id == work && crate::design_canvas::chrome::chat_active(s) {
            s.canvas.chat_id = Some(id.clone());
            select_thread(s, id);
        }
    });
    load_thread(client, handle, tid);
}

fn activate_thread(s: &mut ShellState, tid: String, tx: &mut rune::Tx) {
    s.surface = "chat".into();
    crate::hubs::route(s, &tid);
    crate::thread_tabs::record(s, &tid, tx);
    select_thread(s, tid);
}

fn select_thread(s: &mut ShellState, tid: String) {
    crate::split_chat::switch_thread(s, Some(&tid));
    s.thread_find = None;
    s.expanded_turns.clear();
    s.message_pins = Default::default();
    s.revisions = Default::default();
    s.predictions.sync(&Value::Null);
    s.sent_anchor = None;
    crate::diff::reset_thread(s);
    s.selected_thread = Some(tid.clone());
    if let Some(thread) = s.threads.iter().find(|thread| thread.id == tid) {
        s.runtime_mode.clone_from(&thread.runtime_mode);
        s.interaction_mode.clone_from(&thread.interaction_mode);
        s.working = crate::state::turn_active(&thread.turn_status);
        let model = thread
            .model_selection
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !model.is_empty() {
            s.model_slug = model.to_string();
            s.model_name = crate::composer::display_name(model);
            s.model_explicit = true;
        }
    }
    s.sidechat_thread_id.clear();
    s.sidechat_messages.clear();
    s.sidechat_loading = false;
    sync_thread_streams(s);
    s.messages.clear();
    s.composer_resume_target_available = false;
    s.transcript_visible_limit = 80;
    s.status = "loading thread…".into();
    // upstream reveals the active thread in the sidebar list
    s.sidebar_chats_open = true;
    {
        let workspace = s.terminal_workspace_mut(&tid);
        if workspace.entry_point == "terminal" {
            crate::open_thread_terminal_page_state(workspace, None);
        } else {
            crate::open_thread_chat_page_state(workspace);
        }
    }
    crate::persist_terminal_workspaces(s);
}

fn load_thread(client: &Arc<Client>, handle: &AppHandle<ShellState>, tid: String) {
    queue_workspace_terminal_open_if_needed(handle, &tid);
    let payload = json!({"threadId": tid});
    if let Some(detail) = client.call("orchestration.getThreadDetailSnapshot", payload.clone()) {
        let tid2 = tid.clone();
        handle.update(move |s, _tx| {
            #[cfg(target_os = "macos")]
            s.quick_chat.update(&tid2, &detail);
            if s.selected_thread.as_deref() == Some(tid2.as_str()) {
                crate::state::apply_thread_detail(s, &detail);
                s.status = "connected".into();
            }
        });
    }
    fetch_missing_visual_specs(&client, &handle, &tid);
    // Safety net: upstream subscription events can be missed entirely when the
    // turn starts and finishes before subscribeThread is live, leaving the
    // transcript frozen at the pre-stream state. Poll the detail snapshot while
    // the turn is active so the transcript always converges.
    {
        let client = client.clone();
        let handle = handle.clone();
        let payload = payload.clone();
        std::thread::spawn(move || {
            for iter in 0..120 {
                std::thread::sleep(Duration::from_millis(1500));
                let still_selected = {
                    let (tx, rx) = channel();
                    handle.update(move |s, _tx| {
                        let sel = s.selected_thread.clone();
                        let working = s.working;
                        let _ = tx.send((sel, working));
                    });
                    rx.recv().unwrap_or((None, false))
                };
                let tid = payload.get("threadId").and_then(Value::as_str).unwrap_or("");
                if still_selected.0.as_deref() != Some(tid) {
                    break;
                }
                if let Some(detail) =
                    client.call("orchestration.getThreadDetailSnapshot", payload.clone())
                {
                    let tid4 = tid.to_string();
                    handle.update(move |s, _tx| {
                        if s.selected_thread.as_deref() == Some(tid4.as_str()) {
                            crate::state::apply_thread_detail(s, &detail);
                        }
                    });
                    fetch_missing_visual_specs(&client, &handle, tid);
                }
                if !still_selected.1 && iter >= 4 {
                    refresh_shell_snapshot(&client, &handle);
                    break;
                }
            }
        });
    }
}

pub(super) fn detail_message_rows(detail: &Value) -> Vec<crate::state::MessageRow> {
    let thread = &detail["thread"];
    use crate::state::{MessageId, MessageRow};
    let mut rows = Vec::new();
    for m in thread["messages"].as_array().into_iter().flatten() {
        let Some(body) = m["text"].as_str().filter(|text| !text.trim().is_empty()) else {
            continue;
        };
        let id = m["id"].as_str()
            .filter(|id| !id.is_empty() && m["streaming"] != true)
            .map(|id| MessageId::Saved(id.to_owned()))
            .unwrap_or_default();
        let role = m["role"].as_str().unwrap_or("assistant");
        // A steer can split one assistant response around another user row.
        // Use only complete segment projections, and expose actions once.
        if let Some(parts) = m["textSegments"].as_array().filter(|parts| {
            role == "assistant" && parts.len() > 1
                && parts.iter().all(|part| part["startedAt"].is_string())
                && parts.iter().filter_map(|part| part["text"].as_str()).collect::<String>() == body
        }) {
            for part in parts {
                let Some(text) = part["text"].as_str().filter(|t| !t.trim().is_empty()) else {
                    continue;
                };
                rows.push(MessageRow {
                    id: MessageId::Transient,
                    role: role.to_owned(),
                    body: text.to_owned(),
                    created_at: part["startedAt"].as_str().unwrap_or_default().to_owned(),
                });
            }
            if let Some(last) = rows.last_mut() {
                last.id = id;
            }
        } else {
            rows.push(MessageRow {
                id,
                role: role.to_owned(),
                body: body.to_owned(),
                created_at: m["createdAt"].as_str().unwrap_or_default().to_owned(),
            });
        }
    }
    rows.sort_by(|a, b| a.created_at.cmp(&b.created_at));
    rows
}

fn sidechat_active(handle: &AppHandle<ShellState>) -> String {
    let (tx, rx) = channel();
    handle.update(move |s, _tx| {
        let _ = tx.send(s.sidechat_thread_id.clone());
    });
    rx.recv().unwrap_or_default()
}

fn open_sidechat(client: &Arc<Client>, handle: &AppHandle<ShellState>, tid: String) {
    handle.update({
        let tid = tid.clone();
        move |s, _tx| {
            s.sidechat_thread_id = tid;
            sync_thread_streams(s);
            s.sidechat_messages.clear();
            s.sidechat_loading = true;
        }
    });
    let payload = json!({"threadId": tid});
    if let Some(detail) = client.call("orchestration.getThreadDetailSnapshot", payload.clone()) {
        let tid2 = tid.clone();
        handle.update(move |s, _tx| {
            if s.sidechat_thread_id == tid2 {
                s.sidechat_messages = detail_message_rows(&detail);
                s.sidechat_loading = false;
            }
        });
    }

    // Creation can win the race against the projection. Poll briefly, then keep
    // the live thread subscription as the convergence mechanism.
    {
        let client = client.clone();
        let handle = handle.clone();
        let payload = payload.clone();
        std::thread::spawn(move || {
            for _ in 0..20 {
                std::thread::sleep(Duration::from_millis(500));
                let active = sidechat_active(&handle);
                let tid = payload.get("threadId").and_then(Value::as_str).unwrap_or("");
                if active != tid {
                    break;
                }
                if let Some(detail) = client.call("orchestration.getThreadDetailSnapshot", payload.clone()) {
                    let tid2 = tid.to_string();
                    handle.update(move |s, _tx| {
                        if s.sidechat_thread_id == tid2 {
                            s.sidechat_messages = detail_message_rows(&detail);
                            s.sidechat_loading = false;
                        }
                    });
                }
            }
        });
    }
}

fn create_sidechat(client: &Arc<Client>, handle: &AppHandle<ShellState>) {
    let (tx, rx) = channel();
    handle.update(move |s, _tx| {
        if s.sidechat_creating {
            let _ = tx.send(None);
            return;
        }
        s.sidechat_creating = true;
        let data = s.selected_thread.as_deref().and_then(|selected| {
            s.threads.iter().find(|t| t.id == selected).map(|t| {
                (
                    t.id.clone(),
                    t.project_id.clone(),
                    t.title.clone(),
                    t.model_selection.clone(),
                    t.runtime_mode.clone(),
                    t.env_mode.clone(),
                    t.branch.clone(),
                    t.worktree_path.clone(),
                    t.working_directory.clone(),
                    t.associated_worktree_path.clone(),
                    t.associated_worktree_branch.clone(),
                    t.associated_worktree_ref.clone(),
                )
            })
        });
        let _ = tx.send(data);
    });
    let Some((
        source_tid,
        project_id,
        source_title,
        source_model,
        source_runtime,
        env_mode,
        branch,
        worktree_path,
        working_directory,
        associated_path,
        associated_branch,
        associated_ref,
    )) = rx.recv().ok().flatten()
    else {
        handle.update(|s, _tx| {
            s.sidechat_creating = false;
            push_error_toast(s, "Side chat unavailable", "Open a thread before starting a side chat.");
        });
        return;
    };

    let tid = uuid();
    let created_at = now_iso();
    let title_seed: String = source_title.chars().take(56).collect();
    let null_if_empty = |v: String| if v.is_empty() { Value::Null } else { json!(v) };
    let model_selection = if source_model.is_object() {
        source_model
    } else {
        model_selection(handle)
    };
    let command = json!({
        "type": "thread.fork.create",
        "commandId": uuid(),
        "threadId": tid,
        "sourceThreadId": source_tid,
        "sidechatSourceThreadId": source_tid,
        "projectId": project_id,
        "title": format!("Sidechat: {title_seed}"),
        "modelSelection": model_selection,
        "runtimeMode": if source_runtime.is_empty() { runtime_mode(handle) } else { source_runtime },
        "interactionMode": "default",
        "envMode": env_mode,
        "branch": null_if_empty(branch),
        "worktreePath": null_if_empty(worktree_path),
        "workingDirectory": null_if_empty(working_directory),
        "associatedWorktreePath": null_if_empty(associated_path),
        "associatedWorktreeBranch": null_if_empty(associated_branch),
        "associatedWorktreeRef": null_if_empty(associated_ref),
        // The backend expands this sentinel from the durable source transcript,
        // avoiding a potentially huge command envelope on long conversations.
        "importedMessages": "source-thread",
        "createdAt": created_at,
    });
    match client.call_result("orchestration.dispatchCommand", command) {
        Ok(Some(_)) => {
            let tid2 = tid.clone();
            handle.update(move |s, _tx| {
                s.sidechat_creating = false;
                s.sidechat_thread_id = tid2.clone();
                s.sidechat_messages.clear();
                s.sidechat_loading = true;
            });
            open_sidechat(client, handle, tid);
        }
        other => {
            let error = match other {
                Ok(None) => "empty reply".to_string(),
                Err(e) => e,
                _ => unreachable!(),
            };
            handle.update(move |s, _tx| {
                s.sidechat_creating = false;
                push_error_toast(s, "Could not start side chat", &format!("The backend rejected the side chat: {error}"));
            });
        }
    }
}

fn send_sidechat_message(client: &Arc<Client>, handle: &AppHandle<ShellState>, text: String) {
    let prompt = text.trim();
    if prompt.is_empty() {
        return;
    }
    let tid = sidechat_active(handle);
    if tid.is_empty() {
        handle.update(|s, _tx| {
            push_error_toast(s, "No side chat", "Start or open a side chat first.");
        });
        return;
    }
    let selection = model_selection_for_thread(handle, Some(tid.clone()));
    if !model_selection_provider_enabled(handle, &selection) {
        handle.update(|s, _tx| {
            push_error_toast(s, "Message not sent", "Provider is disabled in Synara settings.");
        });
        return;
    }
    let cmd = json!({
        "type": "thread.turn.start",
        "commandId": uuid(),
        "threadId": tid,
        "message": {
            "messageId": uuid(),
            "role": "user",
            "text": prompt,
            "attachments": [],
        },
        "runtimeMode": runtime_mode(handle),
        "interactionMode": "default",
        "modelSelection": selection,
        "createdAt": now_iso(),
    });
    let optimistic = prompt.to_string();
    handle.update(move |s, _tx| {
        s.sidechat_messages.push(crate::state::MessageRow {
            id: Default::default(),
            role: "user".into(),
            body: optimistic,
            created_at: now_iso(),
        });
    });
    match client.call_result("orchestration.dispatchCommand", cmd) {
        Ok(Some(_)) => {
            open_sidechat(client, handle, tid);
        }
        other => {
            let error = match other {
                Ok(None) => "empty reply".to_string(),
                Err(e) => e,
                _ => unreachable!(),
            };
            let optimistic = prompt.to_string();
            let restore = prompt.to_string();
            handle.update(move |s, _tx| {
                if s.sidechat_messages
                    .last()
                    .is_some_and(|m| m.role == "user" && m.body == optimistic)
                {
                    s.sidechat_messages.pop();
                }
                if s.sidechat_input.text.trim().is_empty() {
                    s.sidechat_input = rune::TextEdit::new(restore);
                }
                push_error_toast(s, "Side chat message not sent", &format!("The backend rejected the message: {error}"));
            });
        }
    }
}

fn open_explorer_file(client: &Arc<Client>, handle: &AppHandle<ShellState>, path: String, location: Option<crate::palette::workspace::Location>) {
    let (tx, rx) = channel();
    handle.update(move |s, _tx| {
        if s.explorer_file_saving || s.explorer_file_input.text != s.explorer_file_original {
            push_error_toast(s,"Unsaved changes","Save the open file before switching files.");
            return;
        }
        let mut roots: Vec<String> = s.projects.iter().map(|p| p.root.clone()).filter(|r| !r.is_empty()).collect();
        roots.extend(s.threads.iter().filter(|t| !t.worktree_path.is_empty()).map(|t| t.worktree_path.clone()));
        roots.sort_by_key(|root| std::cmp::Reverse(root.len()));
        let _ = tx.send(roots);
    });
    let Ok(roots) = rx.recv() else { return; };
    let target = std::path::Path::new(&path);
    let Some((root, relative)) = roots.iter().find_map(|root| {
        let root_path = std::path::Path::new(root);
        if location.as_ref().is_some_and(|loc| &loc.root != root) {
            return None;
        }
        target.strip_prefix(root_path).ok().map(|rel| {
            (
                root.clone(),
                rel.to_string_lossy().replace('\\', "/"),
            )
        })
    }) else {
        handle.update(|s, _tx| {
            push_error_toast(s, "File unavailable", "The file is outside the workspace roots known to this window.");
        });
        return;
    };
    if relative.is_empty() {
        return;
    }

    handle.update({
        let root = root.clone();
        let relative = relative.clone();
        move |s, _tx| {
            s.explorer_file_root = root;
            s.explorer_file_path = relative;
            s.explorer_file_input = rune::TextEdit::new("");
            s.explorer_file_original.clear();
            s.explorer_file_version.clear();
            s.explorer_file_encoding.clear();
            s.explorer_file_line_ending.clear();
            s.explorer_file_loading = true;
            s.explorer_file_saving = false;
            s.explorer_file_truncated = false;
        }
    });
    let result = client.call_result(
        "projects.readFile",
        json!({
            "cwd": root,
            "relativePath": relative,
            "maxBytes": 1_000_000,
        }),
    );
    handle.update(move |s, tx| {
        if s.explorer_file_path != relative || s.explorer_file_root != root { return; }
        s.explorer_file_loading = false;
        match result {
            Ok(Some(file)) => {
                let contents = file.get("contents").and_then(Value::as_str).unwrap_or("");
                s.explorer_file_input = rune::TextEdit::new(contents);
                s.explorer_file_original = contents.to_string();
                s.explorer_file_version = file.get("version").and_then(Value::as_str).unwrap_or("").to_string();
                s.explorer_file_encoding = file.get("encoding").and_then(Value::as_str).unwrap_or("utf8").to_string();
                s.explorer_file_line_ending = file.get("lineEnding").and_then(Value::as_str).unwrap_or("lf").to_string();
                s.explorer_file_truncated = file.get("truncated").and_then(Value::as_bool).unwrap_or(false);
                if let Some(location) = &location {
                    crate::palette::workspace::reveal(s,location,tx);
                }
                if let Some(rel) = file.get("relativePath").and_then(Value::as_str) {
                    s.explorer_file_path = rel.replace('\\', "/");
                }
            }
            Ok(None) => {
                s.explorer_file_path.clear();
                push_error_toast(s, "File not opened", "The backend returned an empty reply.");
            }
            Err(error) => {
                s.explorer_file_path.clear();
                push_error_toast(s, "File not opened", &error);
            }
        }
    });
}

fn save_explorer_file(client: &Arc<Client>, handle: &AppHandle<ShellState>) {
    let (tx, rx) = channel();
    handle.update(move |s, _tx| {
        if s.explorer_file_saving || s.explorer_file_loading {
            let _ = tx.send(None);
            return;
        }
        let data = if s.explorer_file_root.is_empty() || s.explorer_file_path.is_empty() {
            None
        } else {
            s.explorer_file_saving = true;
            Some((
                s.explorer_file_root.clone(),
                s.explorer_file_path.clone(),
                s.explorer_file_input.text.clone(),
                s.explorer_file_version.clone(),
                if s.explorer_file_encoding.is_empty() { "utf8".to_string() } else { s.explorer_file_encoding.clone() },
                if s.explorer_file_line_ending.is_empty() { "lf".to_string() } else { s.explorer_file_line_ending.clone() },
                s.explorer_file_truncated,
            ))
        };
        let _ = tx.send(data);
    });
    let Some((root, relative, contents, version, encoding, line_ending, truncated)) = rx.recv().ok().flatten() else {
        handle.update(|s, _tx| {
            push_error_toast(s, "No file open", "Open a file before saving.");
        });
        return;
    };
    if truncated {
        handle.update(|s, _tx| {
            s.explorer_file_saving = false;
            push_error_toast(s, "File is read-only", "Large truncated files cannot be saved safely in the dock yet.");
        });
        return;
    }

    let mut payload = Map::new();
    payload.insert("cwd".into(), json!(root));
    payload.insert("relativePath".into(), json!(relative));
    payload.insert("contents".into(), json!(contents.clone()));
    payload.insert("encoding".into(), json!(encoding));
    payload.insert("lineEnding".into(), json!(line_ending));
    payload.insert("format".into(), json!(false));
    if !version.is_empty() {
        payload.insert("expectedVersion".into(), json!(version));
    }
    let result = client.call_result("projects.writeFile", Value::Object(payload));
    handle.update(move |s, _tx| {
        if s.explorer_file_path != relative || s.explorer_file_root != root { return; }
        s.explorer_file_saving = false;
        match result {
            Ok(Some(saved)) => {
                if let Some(version) = saved.get("version").and_then(Value::as_str) {
                    s.explorer_file_version = version.to_string();
                }
                s.explorer_file_original = contents;
                s.status = "file saved".into();
            }
            Ok(None) => {
                push_error_toast(s, "File not saved", "The backend returned an empty reply.");
            }
            Err(error) => {
                push_error_toast(s, "File not saved", &error);
            }
        }
    });
}

#[derive(Clone, Copy)]
pub enum ChatMode {
    Runtime(&'static str),
    Interaction(&'static str),
}

impl ChatMode {
    fn error(self) -> &'static str {
        match self {
            Self::Runtime(_) => "Could not update access mode",
            Self::Interaction(_) => "Could not update interaction mode",
        }
    }

    fn apply(self, s: &mut ShellState) {
        match self {
            Self::Runtime(value) => s.runtime_mode = value.into(),
            Self::Interaction(value) => s.interaction_mode = value.into(),
        }
    }
}

pub(crate) fn set_chat_mode(s: &mut ShellState, mode: ChatMode) {
    if let Some(id) = &s.selected_thread {
        *s.split_chat.pending_modes.entry(id.clone()).or_default() += 1;
        send(ShellCommand::SetChatMode(id.clone(), mode));
    } else {
        mode.apply(s);
    }
}

fn finish_chat_mode(s: &mut ShellState, id: &str) {
    if let Some(count) = s.split_chat.pending_modes.get_mut(id) {
        *count -= 1;
        if *count == 0 {
            s.split_chat.pending_modes.remove(id);
        }
    }
}

fn persist_chat_mode(client: &Client, handle: &AppHandle<ShellState>, id: String, mode: ChatMode) {
    let (kind, key, value) = match mode {
        ChatMode::Runtime(value) => ("thread.runtime-mode.set", "runtimeMode", value),
        ChatMode::Interaction(value) => ("thread.interaction-mode.set", "interactionMode", value),
    };
    let result = client.call_result("orchestration.dispatchCommand", json!({
        "type": kind, "commandId": uuid(), "threadId": id, "createdAt": now_iso(), (key): value,
    }));
    handle.update(move |s, _| {
        finish_chat_mode(s, &id);
        match result {
            Ok(Some(_)) => {
                if let Some(row) = s.threads.iter_mut().find(|row| row.id == id) {
                    match mode {
                        ChatMode::Runtime(_) => row.runtime_mode = value.into(),
                        ChatMode::Interaction(_) => row.interaction_mode = value.into(),
                    }
                }
                if s.selected_thread.as_ref() == Some(&id) {
                    mode.apply(s);
                }
            }
            Ok(None) => push_error_toast(s, mode.error(), "Empty server response."),
            Err(error) => push_error_toast(s, mode.error(), &error),
        }
    });
}

fn runtime_mode(handle: &AppHandle<ShellState>) -> String {
    let (tx, rx) = channel();
    handle.update(move |s, _tx| {
        let _ = tx.send(s.runtime_mode.clone());
    });
    rx.recv().unwrap_or_else(|_| "full-access".into())
}

fn interaction_mode(handle: &AppHandle<ShellState>) -> String {
    let (tx, rx) = channel();
    handle.update(move |s, _tx| {
        let _ = tx.send(s.interaction_mode.clone());
    });
    rx.recv().unwrap_or_else(|_| "default".into())
}

pub(crate) fn choose_enabled_model_index(
    models: &[crate::state::ModelOption],
    disabled_providers: &[String],
    current_slug: &str,
) -> Option<usize> {
    let enabled = |model: &crate::state::ModelOption| {
        !disabled_providers
            .iter()
            .any(|provider| provider == &model.provider)
    };
    models
        .iter()
        .position(|m| m.slug == current_slug && enabled(m))
        .or_else(|| models.iter().position(enabled))
}

fn locked_disabled_thread_model_selection_for(s: &ShellState, thread_id: &str) -> Option<Value> {
    let thread = s.threads.iter().find(|thread| thread.id == thread_id)?;
    let provider_locked = !thread.provider.is_empty()
        || !thread.session_status.is_empty()
        || !thread.turn_status.is_empty();
    if !provider_locked {
        return None;
    }
    let selection_provider = thread
        .model_selection
        .get("provider")
        .and_then(Value::as_str)
        .filter(|provider| !provider.is_empty());
    let provider = if thread.provider.is_empty() {
        selection_provider?
    } else {
        thread.provider.as_str()
    };
    if crate::provider_enabled(s, provider) {
        return None;
    }
    let instance_id = thread
        .model_selection
        .get("instanceId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or(provider);
    let model = thread
        .model_selection
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("");
    Some(json!({"provider": provider, "instanceId": instance_id, "model": model}))
}

pub(crate) fn locked_disabled_thread_model_selection(s: &ShellState) -> Option<Value> {
    locked_disabled_thread_model_selection_for(s, s.selected_thread.as_deref()?)
}

/// Build the provider-specific transport options for the selected traits.
/// Runtime-discovered effort ladders use their exact values and defaults;
/// models without discovery use the static capability table as upstream.
fn valid_effort_value(levels: &[crate::model_traits::ModelEffortLevel], value: &str) -> bool {
    levels.iter().any(|level| level.value == value)
}

pub(crate) fn model_selection_options_from_draft(
    provider: &str,
    model: &str,
    stored_options: Option<&Value>,
    runtime_descriptor: Option<&Value>,
) -> Option<Value> {
    let mut options = serde_json::Map::new();
    let key = crate::model_traits::runtime_primary_select_key(runtime_descriptor)
        .unwrap_or_else(|| match provider {
            "claudeAgent" => "effort",
            "pi" | "omp" => "thinkingLevel",
            "opencode" => "variant",
            _ => "reasoningEffort",
        }
        .to_string());
    let effort = crate::model_options::option_string(stored_options, &key);
    let levels = crate::model_traits::effort_levels_for_model(provider, model, runtime_descriptor);
    let valid_pi_omp_level = |value: &str| {
        match provider {
            "pi" => matches!(value, "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"),
            "omp" => matches!(
                value,
                "off" | "auto" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
            ),
            _ => false,
        }
    };
    if provider == "pi" || provider == "omp" {
        // Pi/OMP normalization validates against the fixed provider enums, not
        // the currently discovered model ladder.
        if let Some(value) = effort.filter(|value| valid_pi_omp_level(value)) {
            options.insert(key.clone(), json!(value));
        }
    } else if provider == "codex" && effort.is_some() && levels.is_empty() {
        // Codex validates exact efforts when either runtime or static metadata
        // knows a ladder. A genuinely unknown model stays forward-compatible
        // with runtime-only values before discovery arrives.
        if let Some(value) = effort {
            options.insert(key.clone(), json!(value));
        }
    } else if provider == "antigravity"
        && effort.is_some()
        && (runtime_descriptor
            .and_then(|descriptor| descriptor.get("supportedReasoningEfforts"))
            .is_none()
            || model.trim().eq_ignore_ascii_case("orchestrator"))
    {
        // Antigravity discovery owns its planner ladder; before discovery (and
        // always for Orchestrator) upstream preserves the raw saved option.
        if let Some(value) = effort {
            options.insert(key.clone(), json!(value));
        }
    } else if !levels.is_empty() {
        let valid = |value: &str| levels.iter().any(|level| level.value == value);
        let selected = effort.filter(|selected| !selected.trim().is_empty() && valid(selected));
        let default = levels
            .iter()
            .find(|level| level.is_default)
            .map(|level| level.value.as_str());
        let transport_value = match provider {
            // Cursor's fast variants change the implicit default, so upstream
            // always sends the selected effort or the capability default.
            // Provider-reported current values are display state, not implicit
            // user choices.
            "cursor" => selected.or(default),
            // Droid's advertised default is mutable CLI state; explicit user
            // choices are always transported, even when they equal it.
            "droid" | "opencode" => selected,
            _ => selected.filter(|selected| Some(*selected) != default),
        };
        if let Some(value) = transport_value {
            let prompt_injected = provider == "claudeAgent"
                && levels.iter().any(|level| {
                    level.value == value
                        && level.control
                            == crate::model_metadata::StaticEffortControl::PromptPrefix
                });
            if !prompt_injected {
                options.insert(key.clone(), json!(value));
            }
        }
    }

    if provider == "opencode" {
        if levels.is_empty() {
            if let Some(variant) = crate::model_options::option_string(stored_options, "variant") {
                options.insert("variant".to_string(), json!(variant));
            }
        }
        if let Some(agent) = crate::model_options::option_string(stored_options, "agent") {
            options.insert("agent".to_string(), json!(agent));
        }
    }

    let fast_mode = crate::model_options::option_bool(stored_options, "fastMode");
    if provider == "codex" {
        let ultrafast_requested = crate::model_options::option_string(stored_options, "serviceTier")
            == Some("ultrafast");
        if ultrafast_requested {
            if crate::model_traits::supports_ultrafast_mode(provider, runtime_descriptor) {
                options.insert("serviceTier".to_string(), json!("ultrafast"));
            } else {
                // Older Codex builds cannot use the ultrafast lane; upstream
                // still pins the request out of fast mode instead of silently
                // upgrading it to fast.
                options.insert("fastMode".to_string(), json!(false));
            }
        } else if fast_mode == Some(true)
            && crate::model_traits::supports_fast_mode(provider, model, runtime_descriptor)
        {
            options.insert("fastMode".to_string(), json!(true));
        } else if fast_mode == Some(false) {
            options.insert("fastMode".to_string(), json!(false));
        }
    } else if crate::model_traits::supports_fast_mode(provider, model, runtime_descriptor) {
        if provider == "cursor" {
            // Cursor round-trips explicit Standard/Fast choices in either
            // direction, but an untouched draft stays implicit.
            if let Some(value) = fast_mode {
                options.insert("fastMode".to_string(), json!(value));
            }
        } else if fast_mode == Some(true) {
            options.insert("fastMode".to_string(), json!(true));
        }
    }

    if let Some(thinking) = crate::model_options::option_bool(stored_options, "thinking") {
        let supported = crate::model_traits::supports_thinking_toggle(
            provider,
            model,
            runtime_descriptor,
        );
        match provider {
            // Claude only transports the non-default Off state.
            "claudeAgent" if supported && !thinking => {
                options.insert("thinking".to_string(), json!(false));
            }
            // Cursor and Devin round-trip the explicit boolean in both directions.
            "cursor" | "devin" if supported => {
                options.insert("thinking".to_string(), json!(thinking));
            }
            _ => {}
        }
    }

    if let Some(trait_) = crate::model_traits::context_window_trait_for_model(
        provider,
        model,
        runtime_descriptor,
    ) {
        let raw = if provider == "claudeAgent" {
            crate::model_options::option_string(stored_options, "autoCompactWindow")
                .or_else(|| crate::model_options::option_string(stored_options, "contextWindow"))
        } else {
            crate::model_options::option_string(stored_options, &trait_.id)
        };
        let default = crate::model_traits::select_trait_default(&trait_);
        if let Some(value) = raw.filter(|value| {
            trait_.options.iter().any(|choice| choice.value == *value)
                && default.as_deref() != Some(*value)
        }) {
            options.insert(trait_.id, json!(value));
        }
    }

    if provider == "devin" {
        let raw_effort = effort.filter(|value| valid_effort_value(&levels, value));
        let raw_context = crate::model_options::option_string(stored_options, "contextWindow")
            .filter(|value| {
                crate::model_traits::context_window_trait_for_model(
                    provider,
                    model,
                    runtime_descriptor,
                )
                .is_some_and(|trait_| trait_.options.iter().any(|choice| choice.value == *value))
            });
        let requested_thinking = crate::model_options::option_bool(stored_options, "thinking")
            .filter(|_| {
                crate::model_traits::supports_thinking_toggle(provider, model, runtime_descriptor)
            });
        let fast_input = crate::model_traits::supports_fast_mode(provider, model, runtime_descriptor)
            .then_some(fast_mode)
            .flatten();
        let explicit_variant = crate::model_options::option_string(stored_options, "modelVariant");
        let model_variant = crate::model_traits::resolve_devin_model_variant(
            model,
            runtime_descriptor,
            explicit_variant,
            raw_effort,
            fast_input,
            requested_thinking,
            raw_context,
        );
        let include_variant = model_variant.is_some()
            && (options.get("reasoningEffort").is_some()
                || options.get("fastMode").and_then(Value::as_bool) == Some(true)
                || options.get("thinking").is_some()
                || options.get("contextWindow").is_some()
                || explicit_variant.is_some());
        if include_variant {
            if let Some(model_variant) = model_variant {
                options.insert("modelVariant".to_string(), json!(model_variant));
            }
        }
    }
    (!options.is_empty()).then_some(Value::Object(options))
}

/// Compatibility wrapper used by focused transport tests. Production passes
/// the whole provider-shaped draft to `model_selection_options_from_draft`.
pub(crate) fn model_selection_options(
    provider: &str,
    model: &str,
    effort: Option<&str>,
    fast_mode: bool,
    fast_mode_explicit: bool,
    runtime_descriptor: Option<&Value>,
) -> Option<Value> {
    let key = crate::model_traits::runtime_primary_select_key(runtime_descriptor)
        .unwrap_or_else(|| match provider {
            "claudeAgent" => "effort",
            "pi" | "omp" => "thinkingLevel",
            "opencode" => "variant",
            _ => "reasoningEffort",
        }
        .to_string());
    let mut stored = serde_json::Map::new();
    if let Some(effort) = effort {
        stored.insert(key, json!(effort));
    }
    if fast_mode || fast_mode_explicit {
        stored.insert("fastMode".to_string(), json!(fast_mode));
    }
    let stored = (!stored.is_empty()).then_some(Value::Object(stored));
    model_selection_options_from_draft(provider, model, stored.as_ref(), runtime_descriptor)
}

fn model_selection_provider_enabled(handle: &AppHandle<ShellState>, selection: &Value) -> bool {
    let provider = selection
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if provider.is_empty() {
        return false;
    }
    let (tx, rx) = channel();
    handle.update(move |s, _tx| {
        let _ = tx.send(crate::provider_enabled(s, &provider));
    });
    rx.recv().unwrap_or(false)
}

fn model_selection_for_thread(handle: &AppHandle<ShellState>, thread_id: Option<String>) -> Value {
    let (tx, rx) = channel();
    handle.update(move |s, _tx| {
        let _ = tx.send(composer_selection(s, thread_id.as_deref()));
    });
    rx.recv().unwrap_or_else(|_| json!({"provider": "commandcode"}))
}

pub(crate) fn composer_selection(s: &mut ShellState, thread_id: Option<&str>) -> Value {
    let locked = match thread_id {
        Some(thread_id) => locked_disabled_thread_model_selection_for(s, thread_id),
        None => locked_disabled_thread_model_selection(s),
    };
    if let Some(locked) = locked {
        return locked;
    }
    let found = choose_enabled_model_index(&s.models, &s.disabled_providers, &s.model_slug)
        .and_then(|index| s.models.get(index));
    let selected = found.map(|m| (m.provider.clone(), m.slug.clone(), m.name.clone()));
    match selected {
        Some((provider, slug, name)) if !slug.is_empty() => {
            if s.model_slug != slug {
                s.model_slug = slug.clone();
                s.model_name = name;
            }
            let instance_id = crate::model_selection_instance_id_for_model(s, &provider, &slug);
            let mut selection =
                json!({"provider": provider.clone(), "instanceId": instance_id, "model": slug});
            let runtime_descriptor = crate::model_traits::runtime_descriptor_for_model(
                &s.model_runtime_descriptors,
                &instance_id,
                &provider,
                &slug,
            );
            let stored_options = crate::model_options::effective_options_for_instance(
                s,
                &instance_id,
            );
            if let Some(options) = model_selection_options_from_draft(
                &provider,
                &slug,
                stored_options,
                runtime_descriptor,
            ) {
                selection["options"] = options;
            }
            selection
        }
        _ if s.models.is_empty() => {
            let mut selection = json!({"provider": "commandcode", "instanceId": "commandcode", "model": "deepseek/deepseek-v4.1-flash"});
            let stored_options = crate::model_options::effective_options_for_instance(
                s,
                "commandcode",
            );
            if let Some(options) = model_selection_options_from_draft(
                "commandcode",
                "deepseek/deepseek-v4.1-flash",
                stored_options,
                None,
            ) {
                selection["options"] = options;
            }
            selection
        }
        _ => json!({"provider": "", "model": ""}),
    }
}

fn model_selection(handle: &AppHandle<ShellState>) -> Value {
    model_selection_for_thread(handle, None)
}

fn refresh_shell_snapshot(client: &Arc<Client>, handle: &AppHandle<ShellState>) {
    if let Some(snap) = client.call("orchestration.getShellSnapshot", json!({})) {
        handle.update(move |s, _tx| {
            crate::state::apply_snapshot(s, &snap);
        });
    }
}

const PLUGIN_PROVIDER_ORDER: [&str; 10] = [
    "codex", "claudeAgent", "cursor", "antigravity", "grok", "droid", "opencode", "pi", "devin", "omp",
];

fn plugin_caps_for<'a>(
    caps: &'a [crate::state::ProviderCapabilityRow],
    provider: &str,
) -> Option<&'a crate::state::ProviderCapabilityRow> {
    caps.iter().find(|row| row.provider == provider)
}

fn plugin_preferred_provider(s: &ShellState) -> String {
    crate::plugin_library_preferred_provider(s)
}

fn plugin_effective_provider(
    caps: &[crate::state::ProviderCapabilityRow],
    selected: &str,
    preferred: &str,
    tab: &str,
    disabled: &[String],
) -> String {
    let supports = |provider: &str| {
        if disabled.iter().any(|p| p == provider) {
            return false;
        }
        plugin_caps_for(caps, provider)
            .map(|row| if tab == "plugins" { row.plugins } else { row.skills })
            .unwrap_or(false)
    };
    if supports(selected) {
        return selected.to_string();
    }
    let enabled_order: Vec<&str> = PLUGIN_PROVIDER_ORDER
        .iter()
        .copied()
        .filter(|provider| !disabled.iter().any(|p| p == provider))
        .collect();
    let fallback_order: Vec<String> = if tab == "skills" {
        let mut order = Vec::new();
        if !disabled.iter().any(|p| p == preferred) {
            order.push(preferred.to_string());
        }
        order.extend(
            enabled_order
                .iter()
                .filter(|provider| **provider != preferred)
                .map(|provider| (*provider).to_string()),
        );
        order
    } else {
        enabled_order.iter().map(|provider| (*provider).to_string()).collect()
    };
    fallback_order
        .iter()
        .find(|provider| supports(provider))
        .cloned()
        .or_else(|| fallback_order.first().cloned())
        .unwrap_or_else(|| selected.to_string())
}

fn plugin_logo_percent_decode(input: &str) -> Vec<u8> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push(((hi << 4) | lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn decode_plugin_logo_bytes(bytes: &[u8]) -> Option<rune::Pixels> {
    if bytes.is_empty() {
        return None;
    }
    let head_len = bytes.len().min(512);
    let head = std::str::from_utf8(&bytes[..head_len]).unwrap_or("").trim_start();
    let is_svg = head.starts_with("<svg") || (head.starts_with("<?xml") && head.contains("<svg"));
    if is_svg {
        let (width, height, rgba) = rune_image::svg_rgba(bytes, 40).ok()?;
        return Some(rune::Pixels::from_rgba(width, height, rgba));
    }
    let img = image::load_from_memory(bytes).ok()?.to_rgba8();
    let (width, height) = img.dimensions();
    Some(rune::Pixels::from_rgba(width, height, img.into_raw()))
}

pub(crate) fn fetch_plugin_logo_pixels(url: &str) -> Option<rune::Pixels> {
    use base64::Engine as _;
    use std::io::Read as _;

    const MAX_LOGO_BYTES: usize = 5 * 1024 * 1024;
    let url = url.trim();
    if url.is_empty() {
        return None;
    }
    let bytes = if let Some(rest) = url.strip_prefix("data:") {
        let (meta, data) = rest.split_once(',')?;
        if meta.split(';').any(|part| part.eq_ignore_ascii_case("base64")) {
            base64::engine::general_purpose::STANDARD.decode(data).ok()?
        } else {
            plugin_logo_percent_decode(data)
        }
    } else if url.starts_with("https://") || url.starts_with("http://") {
        let agent = ureq::AgentBuilder::new()
            .timeout(std::time::Duration::from_secs(4))
            .build();
        let response = agent.get(url).call().ok()?;
        if response.status() >= 400 {
            return None;
        }
        let mut bytes = Vec::new();
        response
            .into_reader()
            .take((MAX_LOGO_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() > MAX_LOGO_BYTES {
            return None;
        }
        bytes
    } else {
        let path = if let Some(rest) = url.strip_prefix("file://") {
            let decoded = plugin_logo_percent_decode(rest);
            let mut path = String::from_utf8(decoded).ok()?;
            if path.as_bytes().len() >= 3 && path.as_bytes()[0] == b'/' && path.as_bytes()[2] == b':' {
                path.remove(0);
            }
            path
        } else {
            url.to_string()
        };
        std::fs::read(path).ok()?
    };
    decode_plugin_logo_bytes(&bytes)
}

fn prepare_plugin_logo_rows(
    logo_cache: &std::collections::HashMap<String, Option<rune::Pixels>>,
    logo_pending: &mut std::collections::HashSet<String>,
    rows: &mut [crate::state::PluginCatalogRow],
) -> Vec<String> {
    let mut logo_jobs = Vec::new();
    for row in rows.iter_mut() {
        if row.logo.is_empty() {
            continue;
        }
        match logo_cache.get(&row.logo) {
            Some(Some(pixels)) => {
                row.logo_pixels = Some(pixels.clone());
            }
            Some(None) => {
                row.logo_failed = true;
            }
            None => {
                if logo_pending.insert(row.logo.clone()) {
                    logo_jobs.push(row.logo.clone());
                }
            }
        }
    }
    logo_jobs
}

fn spawn_plugin_logo_fetches(handle: AppHandle<ShellState>, logos: Vec<String>) {
    if logos.is_empty() {
        return;
    }
    std::thread::spawn(move || {
        for logo in logos {
            let pixels = fetch_plugin_logo_pixels(&logo);
            let logo_key = logo.clone();
            handle.update(move |s, _tx| {
                s.plugin_logo_pending.remove(&logo_key);
                s.plugin_logo_cache.insert(logo_key.clone(), pixels.clone());
                for row in s.plugin_rows.iter_mut().filter(|row| row.logo == logo_key) {
                    row.logo_failed = pixels.is_none();
                    row.logo_pixels = pixels.clone();
                }
            });
        }
    });
}

fn fetch_plugin_library(client: &Arc<Client>, handle: &AppHandle<ShellState>) {
    let (tx, rx) = channel();
    handle.update(move |s, _tx| {
        let cwd = s
            .selected_thread
            .as_deref()
            .and_then(|tid| s.threads.iter().find(|thread| thread.id == tid))
            .map(|thread| {
                if !thread.worktree_path.is_empty() {
                    thread.worktree_path.clone()
                } else {
                    s.projects
                        .iter()
                        .find(|project| project.id == thread.project_id)
                        .map(|project| project.root.clone())
                        .unwrap_or_default()
                }
            })
            .filter(|root| !root.is_empty())
            .or_else(|| s.projects.first().map(|project| project.root.clone()))
            .unwrap_or_default();
        let _ = tx.send((
            s.plugins_provider_filter.clone(),
            plugin_preferred_provider(s),
            s.plugins_tab.clone(),
            cwd,
            s.selected_thread.clone().unwrap_or_default(),
            s.disabled_providers.clone(),
            s.plugin_capabilities.clone(),
            s.plugin_server_cwd.clone(),
        ));
    });
    let Ok((selected_provider, preferred_provider, tab, mut cwd, thread_id, disabled, cached_capabilities, plugin_server_cwd)) = rx.recv() else {
        return;
    };
    if tab == "mods" {
        return;
    }

    let mut resolved_capabilities: std::collections::HashMap<
        &'static str,
        crate::state::ProviderCapabilityRow,
    > = std::collections::HashMap::new();
    for row in cached_capabilities {
        if !row.resolved {
            continue;
        }
        if let Some(provider) = PLUGIN_PROVIDER_ORDER
            .iter()
            .copied()
            .find(|provider| *provider == row.provider)
        {
            resolved_capabilities.insert(provider, row);
        }
    }
    let missing_providers = PLUGIN_PROVIDER_ORDER
        .iter()
        .copied()
        .filter(|provider| !resolved_capabilities.contains_key(provider))
        .collect::<Vec<_>>();
    if !missing_providers.is_empty() {
        // Upstream issues one React Query per provider; parallel probes keep a
        // slow CLI from serially starving the rest of the picker.
        let jobs = missing_providers
            .iter()
            .map(|provider| {
                let provider = *provider;
                let client = Arc::clone(client);
                (
                    provider,
                    std::thread::spawn(move || {
                        client.call_result(
                            "provider.getComposerCapabilities",
                            json!({ "provider": provider }),
                        )
                    }),
                )
            })
            .collect::<Vec<_>>();
        for (provider, job) in jobs {
            let value = job.join().ok().and_then(Result::ok).flatten();
            if let Some(value) = value {
                resolved_capabilities.insert(
                    provider,
                    crate::state::ProviderCapabilityRow {
                        provider: provider.to_string(),
                        plugins: value
                            .get("supportsPluginDiscovery")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        skills: value
                            .get("supportsSkillDiscovery")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        resolved: true,
                    },
                );
            }
        }
    }
    let capabilities = PLUGIN_PROVIDER_ORDER
        .iter()
        .copied()
        .map(|provider| {
            resolved_capabilities.remove(provider).unwrap_or_else(|| {
                crate::state::ProviderCapabilityRow {
                    provider: provider.to_string(),
                    plugins: false,
                    skills: false,
                    resolved: false,
                }
            })
        })
        .collect::<Vec<_>>();
    let effective_provider = plugin_effective_provider(&capabilities, &selected_provider, &preferred_provider, &tab, &disabled);
    if cwd.is_empty() {
        if !plugin_server_cwd.is_empty() {
            cwd = plugin_server_cwd.clone();
        } else if let Ok(Some(config)) = client.call_result("server.getConfig", json!({})) {
            cwd = config
                .get("cwd")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
        }
    }
    let workspace_missing = cwd.is_empty();
    let cache_key = if tab == "plugins" {
        format!("plugins|{effective_provider}|{cwd}|{thread_id}")
    } else {
        format!("skills|{effective_provider}|{cwd}")
    };
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0);
    let (cache_tx, cache_rx) = channel();
    let cache_capabilities = capabilities.clone();
    let cache_key_for_read = cache_key.clone();
    handle.update(move |s, _tx| {
        let observed_key = plugin_library_observed_cache_key(s);
        crate::state::collect_plugin_library_cache_garbage(
            &mut s.plugin_library_cache,
            observed_key.as_deref(),
            now_ms,
        );
        publish_plugin_library_cache_len(s.plugin_library_cache.len());
        s.plugin_library_active_cache_key = cache_key_for_read.clone();
        if let Some(entry) = s.plugin_library_cache.get_mut(&cache_key_for_read) {
            entry.last_used_ms = now_ms;
        }
        let cached_entry = s.plugin_library_cache.get(&cache_key_for_read).cloned();
        let fresh = cached_entry
            .as_ref()
            .map(|entry| now_ms.saturating_sub(entry.fetched_ms) < 30_000)
            .unwrap_or(false);
        if let Some(entry) = cached_entry {
            s.plugin_capabilities = cache_capabilities;
            s.plugins_loading = false;
            s.plugins_error.clear();
            s.plugins_warnings = entry.warnings;
            s.plugins_workspace_missing = entry.workspace_missing;
            s.plugins_installed_count = entry.plugins_installed_count;
            s.skills_enabled_count = entry.skills_enabled_count;
            s.installed_plugins = entry.installed_plugins;
            s.plugin_rows = entry.plugin_rows;
            s.skill_rows = entry.skill_rows;
            let logo_jobs = prepare_plugin_logo_rows(&s.plugin_logo_cache, &mut s.plugin_logo_pending, &mut s.plugin_rows);
            let _ = cache_tx.send((fresh, true, logo_jobs));
        } else {
            let _ = cache_tx.send((false, false, Vec::new()));
        }
    });
    let Ok((cache_hit, had_cached_entry, cache_logo_jobs)) = cache_rx.recv() else {
        return;
    };
    if cache_hit {
        spawn_plugin_logo_fetches(handle.clone(), cache_logo_jobs);
        return;
    }

    let capability = capabilities
        .iter()
        .find(|row| row.provider == effective_provider);
    let discovery_enabled = !disabled.iter().any(|provider| provider == &effective_provider)
        && if tab == "plugins" {
            capability.map(|row| row.plugins).unwrap_or(false)
        } else {
            capability.map(|row| row.skills).unwrap_or(false) && !workspace_missing
        };
    if !discovery_enabled {
        let disabled_capabilities = capabilities.clone();
        let disabled_cwd = cwd.clone();
        handle.update(move |s, _tx| {
            s.plugin_capabilities = disabled_capabilities;
            s.plugins_loading = false;
            s.plugins_workspace_missing = workspace_missing;
            s.plugins_error.clear();
            s.plugins_warnings.clear();
            s.plugin_rows.clear();
            s.skill_rows.clear();
            s.plugins_installed_count = 0;
            s.skills_enabled_count = 0;
            s.installed_plugins.clear();
            if !disabled_cwd.is_empty() {
                s.plugin_server_cwd = disabled_cwd;
            }
        });
        return;
    }

    let loading_tab = tab.clone();
    handle.update(move |s, _tx| {
        if loading_tab != "mods" {
            s.plugins_loading = true;
            s.plugins_error.clear();
        }
    });

    let mut payload = json!({
        "provider": effective_provider,
    });
    if !cwd.is_empty() {
        payload["cwd"] = json!(cwd.clone());
    }
    if !thread_id.is_empty() {
        payload["threadId"] = json!(thread_id);
    }

    let result = if tab == "plugins" {
        client.call_result("provider.listPlugins", payload)
    } else {
        client.call_result("provider.listSkills", payload)
    };

    let logo_handle = handle.clone();
    handle.update(move |s, _tx| {
        let completed_ms = plugin_library_now_ms();
        s.plugin_capabilities = capabilities;
        s.plugins_loading = false;
        s.plugins_workspace_missing = workspace_missing;
        s.plugins_error.clear();
        s.plugins_warnings.clear();
        match result {
            Ok(Some(value)) if tab == "plugins" => {
                if let Some(remote) = value.get("remoteSyncError").and_then(Value::as_str).filter(|v| !v.is_empty()) {
                    s.plugins_warnings.push(remote.to_string());
                }
                if let Some(errors) = value.get("marketplaceLoadErrors").and_then(Value::as_array) {
                    let messages: Vec<String> = errors
                        .iter()
                        .map(|error| {
                            let path = error.get("marketplacePath").and_then(Value::as_str).unwrap_or("");
                            let message = error.get("message").and_then(Value::as_str).unwrap_or("failed to load");
                            format!("{}: {message}", crate::plugin_library_section_title(path))
                        })
                        .collect();
                    if !messages.is_empty() {
                        s.plugins_warnings.push(messages.join(" • "));
                    }
                }
                let featured: std::collections::HashSet<String> = value
                    .get("featuredPluginIds")
                    .and_then(Value::as_array)
                    .map(|items| items.iter().filter_map(Value::as_str).map(str::to_string).collect())
                    .unwrap_or_default();
                let mut rows = Vec::new();
                if let Some(marketplaces) = value.get("marketplaces").and_then(Value::as_array) {
                    for marketplace in marketplaces {
                        let marketplace_name = marketplace.get("name").and_then(Value::as_str).unwrap_or("Unknown marketplace").to_string();
                        let marketplace_path = marketplace.get("path").and_then(Value::as_str).unwrap_or("").to_string();
                        if let Some(plugins) = marketplace.get("plugins").and_then(Value::as_array) {
                            for plugin in plugins {
                                let installed = plugin.get("installed").and_then(Value::as_bool).unwrap_or(false)
                                    || plugin.get("enabled").and_then(Value::as_bool).unwrap_or(false)
                                    || plugin.get("installPolicy").and_then(Value::as_str) == Some("INSTALLED_BY_DEFAULT");
                                if !installed {
                                    continue;
                                }
                                let name = plugin.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                                let interface = plugin.get("interface");
                                let display_name = interface
                                    .and_then(|v| v.get("displayName"))
                                    .and_then(Value::as_str)
                                    .unwrap_or(name.as_str())
                                    .to_string();
                                let short_description = interface
                                    .and_then(|v| v.get("shortDescription"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string();
                                let description = if short_description.is_empty() {
                                    interface
                                        .and_then(|v| v.get("longDescription"))
                                        .and_then(Value::as_str)
                                        .or_else(|| plugin.pointer("/source/path").and_then(Value::as_str))
                                        .unwrap_or("")
                                        .to_string()
                                } else {
                                    short_description.clone()
                                };
                                let id = plugin.get("id").and_then(Value::as_str).unwrap_or(name.as_str()).to_string();
                                let _is_featured = featured.contains(&id);
                                let brand_color = interface
                                    .and_then(|v| v.get("brandColor"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string();
                                rows.push(crate::state::PluginCatalogRow {
                                    id,
                                    name,
                                    display_name,
                                    short_description,
                                    description,
                                    category: interface
                                        .and_then(|v| v.get("category"))
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .to_string(),
                                    developer_name: interface
                                        .and_then(|v| v.get("developerName"))
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .to_string(),
                                    composer_icon: interface
                                        .and_then(|v| v.get("composerIcon"))
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .to_string(),
                                    brand_color,
                                    marketplace_name: marketplace_name.clone(),
                                    marketplace_path: marketplace_path.clone(),
                                    installed,
                                    logo: interface
                                        .and_then(|v| v.get("logo"))
                                        .and_then(Value::as_str)
                                        .map(str::trim)
                                        .unwrap_or("")
                                        .to_string(),
                                    logo_pixels: None,
                                    logo_failed: false,
                                });
                            }
                        }
                    }
                }
                let mut rows = rows;
                let logo_jobs = prepare_plugin_logo_rows(&s.plugin_logo_cache, &mut s.plugin_logo_pending, &mut rows);
                s.plugins_installed_count = rows.len();
                s.installed_plugins = rows.iter().map(|row| row.id.clone()).collect();
                s.plugin_rows = rows;
                s.skill_rows.clear();
                spawn_plugin_logo_fetches(logo_handle.clone(), logo_jobs);
            }
            Ok(Some(value)) => {
                let rows = value
                    .get("skills")
                    .and_then(Value::as_array)
                    .map(|skills| {
                        skills
                            .iter()
                            .map(|skill| {
                                let name = skill.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                                let interface = skill.get("interface");
                                crate::state::SkillCatalogRow {
                                    display_name: interface
                                        .and_then(|v| v.get("displayName"))
                                        .and_then(Value::as_str)
                                        .unwrap_or(name.as_str())
                                        .to_string(),
                                    short_description: interface
                                        .and_then(|v| v.get("shortDescription"))
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .to_string(),
                                    description: skill
                                        .get("description")
                                        .and_then(Value::as_str)
                                        .unwrap_or("No description available")
                                        .to_string(),
                                    path: skill.get("path").and_then(Value::as_str).unwrap_or("").to_string(),
                                    scope: skill.get("scope").and_then(Value::as_str).unwrap_or("").to_string(),
                                    enabled: skill.get("enabled").and_then(Value::as_bool).unwrap_or(false),
                                    name,
                                }
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                s.skills_enabled_count = rows.iter().filter(|row| row.enabled).count();
                s.installed_plugins = rows
                    .iter()
                    .filter(|row| row.enabled)
                    .map(|row| row.name.clone())
                    .collect();
                s.skill_rows = rows;
                s.plugin_rows.clear();
            }
            Ok(None) => {
                s.plugins_error = "The backend returned an empty plugin discovery reply.".into();
                if !had_cached_entry {
                    s.plugin_rows.clear();
                    s.skill_rows.clear();
                    s.plugins_installed_count = 0;
                    s.skills_enabled_count = 0;
                    s.installed_plugins.clear();
                }
            }
            Err(error) => {
                s.plugins_error = error;
                if !had_cached_entry {
                    s.plugin_rows.clear();
                    s.skill_rows.clear();
                    s.plugins_installed_count = 0;
                    s.skills_enabled_count = 0;
                    s.installed_plugins.clear();
                }
            }
        }
        if !cwd.is_empty() {
            s.plugin_server_cwd = cwd.clone();
        }
        if s.plugins_error.is_empty() {
            s.plugin_library_cache.insert(
                cache_key.clone(),
                crate::state::PluginLibraryCacheEntry {
                    fetched_ms: completed_ms,
                    last_used_ms: completed_ms,
                    plugin_rows: s.plugin_rows.clone(),
                    skill_rows: s.skill_rows.clone(),
                    warnings: s.plugins_warnings.clone(),
                    workspace_missing: s.plugins_workspace_missing,
                    plugins_installed_count: s.plugins_installed_count,
                    skills_enabled_count: s.skills_enabled_count,
                    installed_plugins: s.installed_plugins.clone(),
                },
            );
            publish_plugin_library_cache_len(s.plugin_library_cache.len());
        }
    });
}

fn implement_plan(client: &Client, handle: &AppHandle<ShellState>, plan: crate::plans::Plan) {
    let selection = model_selection_for_thread(handle, Some(plan.thread.clone()));
    let result = if !model_selection_provider_enabled(handle, &selection) {
        Err("Provider is disabled in Synara settings.".to_owned())
    } else {
        let mut command = turn_command(handle, &plan.thread, &plan.prompt(), vec![], selection);
        command["interactionMode"] = json!("default");
        command["sourceProposedPlan"] = plan.source();
        client.call_result("orchestration.dispatchCommand", command)
            .and_then(|value| value.ok_or_else(|| "Missing confirmation.".into()))
    };
    let detail = client.call("orchestration.getThreadDetailSnapshot", json!({"threadId":plan.thread}));
    handle.update(move |s, _| {
        if s.plans.sending.as_ref() == Some(&plan) {
            s.plans.sending = None;
        }
        if s.selected_thread.as_ref() == Some(&plan.thread) {
            if let Some(detail) = detail {
                crate::state::apply_thread_detail(s, &detail);
            }
            if result.is_ok() {
                s.interaction_mode = "default".into();
            }
        }
        if let Err(error) = result {
            push_error_toast(s, "Could not start implementation", &error);
        }
    });
}

fn respond_interaction(client: &Client, handle: &AppHandle<ShellState>, mut command: Value) {
    let Some(thread) = command["threadId"].as_str().map(str::to_owned) else {return};
    command["commandId"] = json!(uuid());
    command["createdAt"] = json!(now_iso());
    let result = client.call_result("orchestration.dispatchCommand", command.clone());
    // Acceptance and provider settlement are separate. Re-read the authoritative
    // pending rows even on failure, including a response from another window.
    let detail = client.call("orchestration.getThreadDetailSnapshot", json!({"threadId":thread}));
    handle.update(move |s, _| {
        if let Some(detail) = &detail {
            #[cfg(target_os = "macos")]
            s.quick_chat.update(&thread, detail);
            #[cfg(target_os = "macos")]
            crate::island::update(s, &thread, detail);
            if s.selected_thread.as_deref() == Some(&thread) {
                crate::state::apply_thread_detail(s, detail);
            }
        }
        if !matches!(result, Ok(Some(_))) || detail.is_none() {
            s.interactions.failed(&command);
                        s.mates.interactions.failed(&command);
            #[cfg(target_os = "macos")]
            s.quick_chat.interactions.failed(&command);
            #[cfg(target_os = "macos")]
            s.island.interactions.failed(&command);
            push_error_toast(s, "Could not confirm the response", "Check the conversation before trying again.");
        }
    });
}

fn dispatch_thread_command(
    client: &Arc<Client>,
    kind: &str,
    tid: &str,
) -> Result<Option<Value>, String> {
    client.call_result(
        "orchestration.dispatchCommand",
        json!({
            "type": kind,
            "commandId": uuid(),
            "threadId": tid,
            "createdAt": now_iso(),
        }),
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ArchiveThreadBatchItem {
    Archived {
        thread_id: String,
        sequence: Option<i64>,
    },
    Failed {
        thread_id: String,
        error: String,
    },
}

pub(crate) fn bulk_archive_target_ids(
    threads: &[crate::state::ThreadRow],
    requested: &[String],
) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut targets = Vec::new();
    for thread_id in requested {
        if thread_id.trim().is_empty() || !seen.insert(thread_id.as_str()) {
            continue;
        }
        let Some(thread) = threads.iter().find(|thread| thread.id == *thread_id) else {
            continue;
        };
        if !thread.parent_thread_id.trim().is_empty()
            || !thread.archived_at.trim().is_empty()
            || !thread.deleted_at.trim().is_empty()
        {
            continue;
        }
        targets.push(thread_id.clone());
    }
    targets
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ArchiveThreadBatchOutcome {
    archived_count: usize,
    failure_count: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum BulkArchiveToast {
    Info { title: String, body: String },
    Success { title: String, body: String },
    Warning { title: String, body: String },
    Error { title: String, body: String },
}

fn archive_thread_plural(count: usize) -> &'static str {
    if count == 1 {
        "thread"
    } else {
        "threads"
    }
}

pub(crate) fn bulk_archive_confirmation_lines(project_name: &str, count: usize) -> (String, String) {
    (
        format!(
            "Archive {} {} in \"{}\"?",
            count,
            archive_thread_plural(count),
            project_name
        ),
        "Archived threads are hidden from the sidebar but can be restored later.".to_string(),
    )
}

fn run_archive_thread_batch<F>(
    targets: &[String],
    delete_worktree_on_archive: bool,
    mut dispatch: F,
) -> Vec<ArchiveThreadBatchItem>
where
    F: FnMut(&str) -> Result<Option<Value>, String>,
{
    let mut items = Vec::with_capacity(targets.len());
    for thread_id in targets {
        let item = match begin_archive_dispatch(thread_id) {
            None => ArchiveThreadBatchItem::Failed {
                thread_id: thread_id.clone(),
                error: "Thread archive is already in progress.".to_string(),
            },
            Some(_guard) => match dispatch(thread_id) {
                Ok(Some(receipt)) => {
                    let sequence = receipt.get("sequence").and_then(Value::as_i64);
                    if let Some(sequence) = sequence {
                        if delete_worktree_on_archive {
                            register_archive_headless_sequence(thread_id, sequence);
                        }
                    }
                    ArchiveThreadBatchItem::Archived {
                        thread_id: thread_id.clone(),
                        sequence,
                    }
                }
                Ok(None) => ArchiveThreadBatchItem::Failed {
                    thread_id: thread_id.clone(),
                    error: "The backend returned an empty reply.".to_string(),
                },
                Err(error) => ArchiveThreadBatchItem::Failed {
                    thread_id: thread_id.clone(),
                    error,
                },
            },
        };
        items.push(item);
    }
    items
}

fn archive_thread_batch_outcome(items: &[ArchiveThreadBatchItem]) -> ArchiveThreadBatchOutcome {
    let mut outcome = ArchiveThreadBatchOutcome::default();
    for item in items {
        match item {
            ArchiveThreadBatchItem::Archived { .. } => outcome.archived_count += 1,
            ArchiveThreadBatchItem::Failed { .. } => outcome.failure_count += 1,
        }
    }
    outcome
}

fn bulk_archive_aggregate_toast(
    project_name: &str,
    outcome: ArchiveThreadBatchOutcome,
) -> Option<BulkArchiveToast> {
    if outcome.archived_count > 0 {
        let title = if outcome.archived_count == 1 {
            "Thread archived".to_string()
        } else {
            format!("Archived {} threads", outcome.archived_count)
        };
        let body = if outcome.failure_count > 0 {
            format!(
                "Failed to archive {} {}.",
                outcome.failure_count,
                archive_thread_plural(outcome.failure_count)
            )
        } else {
            format!("\"{project_name}\" cleared.")
        };
        let toast = if outcome.failure_count > 0 {
            BulkArchiveToast::Warning { title, body }
        } else {
            BulkArchiveToast::Success { title, body }
        };
        Some(toast)
    } else if outcome.failure_count > 0 {
        Some(BulkArchiveToast::Error {
            title: "Failed to archive threads".to_string(),
            body: format!(
                "Could not archive {} {} in \"{project_name}\".",
                outcome.failure_count,
                archive_thread_plural(outcome.failure_count)
            ),
        })
    } else {
        None
    }
}

fn bulk_archive_empty_toast(project_name: &str) -> BulkArchiveToast {
    BulkArchiveToast::Info {
        title: "Nothing to archive".to_string(),
        body: format!("\"{project_name}\" has no threads to archive."),
    }
}

fn bulk_archive_project_name(s: &ShellState, requested: &[String]) -> String {
    for thread_id in requested {
        if let Some(thread) = s.threads.iter().find(|thread| thread.id == *thread_id) {
            if let Some(project) = s
                .projects
                .iter()
                .find(|project| project.id == thread.project_id)
            {
                if !project.name.trim().is_empty() {
                    return project.name.clone();
                }
            }
        }
    }
    String::new()
}

fn push_bulk_archive_toast(s: &mut ShellState, toast: BulkArchiveToast) {
    let (title, body) = match toast {
        BulkArchiveToast::Info { title, body }
        | BulkArchiveToast::Success { title, body }
        | BulkArchiveToast::Warning { title, body }
        | BulkArchiveToast::Error { title, body } => (title, body),
    };
    let id = s.toasts.iter().map(|toast| toast.id).max().unwrap_or(0) + 1;
    s.toasts.push(crate::state::ToastRow {
        id,
        title,
        body,
        ..Default::default()
    });
}

pub(crate) fn push_bulk_archive_empty_toast(s: &mut ShellState, project_name: &str) {
    let toast = bulk_archive_empty_toast(project_name);
    push_bulk_archive_toast(s, toast);
}

fn archive_delete_worktree_enabled(s: &ShellState) -> bool {
    s.settings_toggles
        .get("wt-delete-on-archive")
        .copied()
        .unwrap_or(false)
}

fn archive_thread(client: &Arc<Client>, handle: &AppHandle<ShellState>, tid: String) {
    let Some(_guard) = begin_archive_dispatch(&tid) else {
        return;
    };
    let (settings_tx, settings_rx) = channel();
    handle.update(move |s, _tx| {
        let _ = settings_tx.send(archive_delete_worktree_enabled(s));
    });
    let delete_worktree_on_archive = settings_rx.recv().unwrap_or(false);
    match dispatch_thread_command(client, "thread.archive", &tid) {
        Ok(Some(receipt)) => {
            let sequence = receipt.get("sequence").and_then(Value::as_i64);
            if let Some(sequence) = sequence {
                register_archive_cleanup_sequence(&tid, sequence, delete_worktree_on_archive);
            }
            refresh_shell_snapshot(client, handle);
            let toast_tid = tid.clone();
            let toast_sequence = sequence;
            handle.update(move |s, tx| {
                let id = s.toasts.iter().map(|toast| toast.id).max().unwrap_or(0) + 1;
                s.toasts.push(crate::state::ToastRow {
                    id,
                    title: "Thread archived".into(),
                    body: "It was removed from the sidebar.".into(),
                    action_label: "Undo".into(),
                    action_thread_id: toast_tid,
                    archive_cleanup_sequence: toast_sequence,
                    ..Default::default()
                });
                tx.request_poll();
            });
        }
        Ok(None) => {
            handle.update(|s, _tx| {
                push_error_toast(s, "Thread not archived", "The backend returned an empty reply.")
            });
        }
        Err(error) => {
            handle.update(move |s, _tx| push_error_toast(s, "Thread not archived", &error));
        }
    }
}

fn archive_threads(client: &Arc<Client>, handle: &AppHandle<ShellState>, tids: Vec<String>) {
    let (tx, rx) = channel();
    handle.update(move |s, _tx| {
        let targets = bulk_archive_target_ids(&s.threads, &tids);
        let project_name = bulk_archive_project_name(s, &tids);
        let delete_worktree_on_archive = archive_delete_worktree_enabled(s);
        let _ = tx.send((targets, project_name, delete_worktree_on_archive));
    });
    let (targets, project_name, delete_worktree_on_archive) = rx.recv().unwrap_or_default();
    if targets.is_empty() {
        let toast = bulk_archive_empty_toast(&project_name);
        handle.update(move |s, tx| {
            push_bulk_archive_toast(s, toast);
            tx.request_poll();
        });
        return;
    }
    let items = run_archive_thread_batch(&targets, delete_worktree_on_archive, |thread_id| {
        dispatch_thread_command(client, "thread.archive", thread_id)
    });
    let outcome = archive_thread_batch_outcome(&items);
    for item in &items {
        if let ArchiveThreadBatchItem::Failed { thread_id, error } = item {
            eprintln!(
                "Failed to archive thread during bulk archive: project=\"{}\" threadId={} error={}",
                project_name, thread_id, error
            );
        }
    }
    if outcome.archived_count > 0 {
        refresh_shell_snapshot(client, handle);
    }
    if let Some(toast) = bulk_archive_aggregate_toast(&project_name, outcome) {
        handle.update(move |s, tx| {
            push_bulk_archive_toast(s, toast);
            tx.request_poll();
        });
    }
}

fn is_thread_already_unarchived_error(error: &str, thread_id: &str) -> bool {
    error.contains(&format!("thread {thread_id} is not archived"))
        || (error.contains("thread.unarchive")
            && error.contains("is not archived for command")
            && error.contains(thread_id))
}

fn unarchive_thread(client: &Arc<Client>, handle: &AppHandle<ShellState>, tid: String) {
    match dispatch_thread_command(client, "thread.unarchive", &tid) {
        Ok(Some(_)) => {
            clear_archive_cleanup_state(&tid);
            refresh_shell_snapshot(client, handle);
            handle.update(move |s, tx| {
                s.archive_delete_confirm = None;
                s.toasts.retain(|toast| toast.action_thread_id != tid);
                tx.request_poll();
            });
        }
        Ok(None) => {
            finish_archive_undo(&tid);
            handle.update(|s, tx| {
                push_error_toast(s, "Thread not restored", "The backend returned an empty reply.");
                tx.request_poll();
            });
        }
        Err(error) if is_thread_already_unarchived_error(&error, &tid) => {
            clear_archive_cleanup_state(&tid);
            refresh_shell_snapshot(client, handle);
            handle.update(move |s, tx| {
                s.archive_delete_confirm = None;
                s.toasts.retain(|toast| toast.action_thread_id != tid);
                tx.request_poll();
            });
        }
        Err(error) => {
            finish_archive_undo(&tid);
            handle.update(move |s, tx| {
                push_error_toast(s, "Thread not restored", &error);
                tx.request_poll();
            });
        }
    }
}

struct ArchiveCleanupTarget {
    cwd: String,
    path: String,
}

fn resolve_archive_cleanup_target(
    archived: bool,
    worktree_path: &str,
    associated_worktree_path: &str,
    project_root: Option<&str>,
) -> Option<ArchiveCleanupTarget> {
    if !archived {
        return None;
    }
    let path = [worktree_path, associated_worktree_path]
        .into_iter()
        .map(str::trim)
        .find(|value| !value.is_empty())?;
    let cwd = project_root?.trim();
    if cwd.is_empty() {
        return None;
    }
    Some(ArchiveCleanupTarget {
        cwd: cwd.to_string(),
        path: path.to_string(),
    })
}

fn archive_cleanup_target_from_state(
    s: &ShellState,
    thread_id: &str,
) -> Option<ArchiveCleanupTarget> {
    let thread = s.threads.iter().find(|thread| thread.id == thread_id)?;
    let project_root = s
        .projects
        .iter()
        .find(|project| project.id == thread.project_id)
        .map(|project| project.root.as_str());
    resolve_archive_cleanup_target(
        !thread.archived_at.is_empty(),
        &thread.worktree_path,
        &thread.associated_worktree_path,
        project_root,
    )
}

pub(crate) fn format_worktree_path_for_display(worktree_path: &str) -> String {
    let trimmed = worktree_path.trim();
    if trimmed.is_empty() {
        return worktree_path.to_string();
    }
    let normalized = trimmed.replace('\\', "/");
    let normalized = normalized.trim_end_matches('/');
    let last = normalized.rsplit('/').next().unwrap_or("").trim();
    if last.is_empty() {
        trimmed.to_string()
    } else {
        last.to_string()
    }
}

pub(crate) fn sync_archive_cleanup_timers(
    s: &mut ShellState,
    clock: f64,
    tx: &mut rune::Tx,
) -> bool {
    let window_visible = tx.window_visible();
    let window_focused = s.window_focused;
    let tick = {
        let mut state = archive_cleanup_state()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        state.sync(clock, window_visible, window_focused, |thread_id, sequence| {
            let mut view = ArchiveToastView::default();
            for toast in &s.toasts {
                if toast.action_thread_id == thread_id
                    && toast.archive_cleanup_sequence == Some(sequence)
                {
                    view.present = true;
                    if tx.focus_within(&format!("toast-{}", toast.id)) {
                        view.focused = true;
                        break;
                    }
                }
            }
            view
        })
    };
    if let Some(remaining) = tick.wake_after {
        tx.wake_after(remaining);
    }
    let mut changed = false;
    for (thread_id, sequence) in tick.due {
        changed |= discard_archive_undo_toast_rows(s, &thread_id, sequence);
        send(ShellCommand::ArchiveUndoExpired(thread_id, sequence));
    }
    changed
}

fn discard_archive_undo_toast_rows(
    s: &mut ShellState,
    thread_id: &str,
    sequence: i64,
) -> bool {
    let before = s.toasts.len();
    s.toasts.retain(|toast| {
        !(toast.action_thread_id == thread_id
            && toast.archive_cleanup_sequence == Some(sequence))
    });
    s.toasts.len() != before
}

fn discard_archive_undo_toast(
    handle: &AppHandle<ShellState>,
    thread_id: &str,
    sequence: i64,
) {
    let thread_id = thread_id.to_string();
    handle.update(move |s, _tx| {
        discard_archive_undo_toast_rows(s, &thread_id, sequence);
    });
}

fn finish_archive_undo_cleanup(
    client: &Arc<Client>,
    handle: &AppHandle<ShellState>,
    thread_id: &str,
    sequence: i64,
) {
    discard_archive_undo_toast(handle, thread_id, sequence);
    release_archived_worktree(client, handle, thread_id, sequence);
}

fn archive_cleanup_payload(
    thread_id: &str,
    sequence: i64,
    target: &ArchiveCleanupTarget,
) -> Value {
    json!({
        "cwd": target.cwd,
        "path": target.path,
        "force": false,
        "reclaimTemporaryBranch": false,
        "archiveCleanup": {
            "threadId": thread_id,
            "archiveSequence": sequence,
        },
    })
}

fn release_archived_worktree(
    client: &Arc<Client>,
    handle: &AppHandle<ShellState>,
    thread_id: &str,
    sequence: i64,
) {
    let Some(delete_worktree_on_archive) = claim_archive_cleanup_sequence(thread_id, sequence)
    else {
        return;
    };
    if !delete_worktree_on_archive {
        return;
    }
    let (tx, rx) = channel();
    let lookup_thread_id = thread_id.to_string();
    handle.update(move |s, _tx| {
        let _ = tx.send(archive_cleanup_target_from_state(s, &lookup_thread_id));
    });
    let Some(target) = rx.recv().ok().flatten() else {
        return;
    };
    let display_name = format_worktree_path_for_display(&target.path);
    let payload = archive_cleanup_payload(thread_id, sequence, &target);
    match client.call_result("git.removeWorktree", payload) {
        Ok(_) => {
            let body =
                format!("{display_name} was deleted. Its branch remains available for recovery.");
            handle.update(move |s, _tx| {
                let id = s.toasts.iter().map(|toast| toast.id).max().unwrap_or(0) + 1;
                s.toasts.push(crate::state::ToastRow {
                    id,
                    title: "Worktree removed".into(),
                    body,
                    ..Default::default()
                });
            });
        }
        Err(error) => {
            eprintln!(
                "Kept worktree after archiving its thread: threadId={} worktreePath={} error={}",
                thread_id, target.path, error
            );
            let body = format!(
                "{display_name} could not be removed safely. Check its task, Git status, or connection."
            );
            handle.update(move |s, _tx| {
                let id = s.toasts.iter().map(|toast| toast.id).max().unwrap_or(0) + 1;
                s.toasts.push(crate::state::ToastRow {
                    id,
                    title: "Worktree kept".into(),
                    body,
                    ..Default::default()
                });
            });
        }
    }
}

fn delete_thread(client: &Arc<Client>, handle: &AppHandle<ShellState>, tid: String) {
    if let Err(error) = try_delete_thread(client, handle, tid, None) {
        handle.update(move |s, _tx| push_error_toast(s, "Thread not deleted", &error));
    }
}

pub(crate) fn try_delete_thread(
    client: &Arc<Client>,
    handle: &AppHandle<ShellState>,
    tid: String,
    archived_worktree: Option<&str>,
) -> Result<(), String> {
    client.call_result("orchestration.dispatchCommand", json!({
        "type": "thread.delete", "commandId": uuid(), "threadId": tid,
        "createdAt": now_iso(), "archivedWorktree": archived_worktree
    }))?.ok_or("The backend returned an empty reply.")?;
    refresh_shell_snapshot(client, handle);
    handle.update(move |s, _tx| {
        if s.selected_thread.as_deref() == Some(tid.as_str()) {
            crate::split_chat::switch_thread(s, None);
            s.reset_draft_workspace();
            s.selected_thread = None;
            sync_thread_streams(s);
            s.messages.clear();
            s.composer_resume_target_available = false;
        }
        s.thread_menu_delete_confirm = None;
        s.split_chat.drafts.remove(&Some(tid.clone()));
        s.split_chat.history.remove(&tid);
        s.archive_delete_confirm = None;
        s.terminal_workspaces.remove(&tid);
        let terminal_prefix = format!("{tid}:");
        s.terminal_outputs.retain(|key, _| !key.starts_with(&terminal_prefix));
        s.terminal_running.retain(|key| !key.starts_with(&terminal_prefix));
        s.terminal_activity_running.retain(|key| !key.starts_with(&terminal_prefix));
        crate::persist_terminal_workspaces(s);
    });
    Ok(())
}

fn keybinding_rows(value: &Value) -> Vec<Value> {
    value
        .get("keybindings")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn edit_keybindings(client: &Client, handle: &AppHandle<ShellState>, edits: Vec<Value>) {
    let is_reset_all = edits
        .iter()
        .any(|edit| edit.get("type").and_then(Value::as_str) == Some("reset"));
    match client.call_result("server.editKeybindings", json!({ "edits": edits })) {
        Ok(Some(result)) => {
            let keybindings = keybinding_rows(&result);
            #[cfg(target_os = "macos")]
            crate::quick_chat::sync(handle, &keybindings);
            handle.update(move |s, _tx| {
                s.keybindings = keybindings;
                s.keybindings_loaded = true;
                s.shortcut_recorder = None;
                s.shortcut_reset_all_confirm = false;
                s.shortcut_reset_focus_pending = false;
                if is_reset_all {
                    let id = s.toasts.iter().map(|toast| toast.id).max().unwrap_or(0) + 1;
                    s.toasts.push(crate::state::ToastRow {
                        id,
                        title: "Shortcuts reset to defaults".into(),
                        provider_actions: false,
                        ..Default::default()
                    });
                }
            });
        }
        Ok(None) => {
            handle.update(|s, _tx| {
                if let Some(recorder) = &mut s.shortcut_recorder {
                    recorder.saving = false;
                    recorder.reset_confirm = false;
                    recorder.frozen_keybindings = None;
                    recorder.frozen_default_keybindings = None;
                }
                s.shortcut_reset_focus_pending = false;
                push_error_toast(s, "Could not change shortcuts", "Try again");
            });
        }
        Err(error) => {
            handle.update(move |s, _tx| {
                if let Some(recorder) = &mut s.shortcut_recorder {
                    recorder.saving = false;
                    recorder.reset_confirm = false;
                    recorder.frozen_keybindings = None;
                    recorder.frozen_default_keybindings = None;
                }
                s.shortcut_reset_focus_pending = false;
                push_error_toast(s, "Could not change shortcuts", &error);
            });
        }
    }
}

fn refresh_keybindings(client: &Client, handle: &AppHandle<ShellState>) {
    if let Ok(Some(config)) = client.call_result("server.getConfig", json!({})) {
        let keybindings = config
            .get("keybindings")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let default_keybindings = config
            .get("defaultKeybindings")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let keybindings_config_path = config
            .get("keybindingsConfigPath")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let server_cwd = config
            .get("cwd")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        let home_dir = config
            .get("homeDir")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        let editor_label = crate::commands::preferred_editor_label(&config);
        let groups_root = config.get("groupsWorkspaceRoot")
            .and_then(serde_json::Value::as_str).unwrap_or_default().to_owned();
        let chat_workspace_root = config
            .get("chatWorkspaceRoot")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        #[cfg(target_os = "macos")]
        crate::quick_chat::sync(handle, &keybindings);
        handle.update(move |s, _tx| {
            s.keybindings = keybindings;
            s.default_keybindings = default_keybindings;
            s.keybindings_loaded = true;
            s.keybindings_config_path = keybindings_config_path;
            s.server_cwd = server_cwd;
            s.home_dir = home_dir;
            s.preferred_editor = editor_label;
            s.groups_workspace_root = groups_root;
            s.studio_workspace_root = config["studioWorkspaceRoot"].as_str().unwrap_or_default().to_owned();
            s.chat_workspace_root = chat_workspace_root;
        });
    }
}

const EDITOR_PRIORITY: &[&str] = &[
    "cursor",
    "trae",
    "vscode",
    "vscode-insiders",
    "vscodium",
    "zed",
    "windsurf",
    "sublime",
    "antigravity",
    "ghostty",
    "muxy",
    "terminal",
    "iterm",
    "warp",
    "xcode",
    "idea",
    "webstorm",
    "pycharm",
    "phpstorm",
    "goland",
    "clion",
    "rider",
    "rubymine",
    "datagrip",
    "rustrover",
    "android-studio",
    "file-manager",
    "system-default",
];

fn choose_preferred_editor(stored: Option<&str>, available: &[String]) -> Option<String> {
    if let Some(stored) = stored {
        if EDITOR_PRIORITY.contains(&stored) && available.iter().any(|editor| editor == stored) {
            return Some(stored.to_string());
        }
    }
    EDITOR_PRIORITY
        .iter()
        .find(|editor| available.iter().any(|candidate| candidate == *editor))
        .map(|editor| (*editor).to_string())
}

fn preferred_editor_path() -> std::path::PathBuf {
    crate::desktop_identity::configured_home_dir().join("last-editor")
}

fn available_editors(config: &Value) -> Vec<String> {
    config["availableEditors"].as_array().into_iter().flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

pub(crate) fn preferred_editor_label(config: &Value) -> Option<String> {
    let stored = std::fs::read_to_string(preferred_editor_path()).ok();
    let id = choose_preferred_editor(stored.as_deref().map(str::trim), &available_editors(config))?;
    let label = match id.as_str() {
        "vscode" => "VS Code",
        "vscode-insiders" => "VS Code Insiders",
        "vscodium" => "VSCodium",
        "sublime" => "Sublime Text",
        "iterm" => "iTerm",
        "idea" => "IntelliJ IDEA",
        "webstorm" => "WebStorm",
        "pycharm" => "PyCharm",
        "phpstorm" => "PhpStorm",
        "goland" => "GoLand",
        "clion" => "CLion",
        "rubymine" => "RubyMine",
        "datagrip" => "DataGrip",
        "rustrover" => "RustRover",
        "android-studio" => "Android Studio",
        "file-manager" => "File Manager",
        "system-default" => "System Default",
        "xcode" => "Xcode",
        _ => {
            let mut chars = id.chars();
            return Some(format!("{}{}", chars.next()?.to_uppercase(), chars.as_str()));
        }
    };
    Some(label.to_owned())
}

fn open_editor_target(client: &Arc<Client>, target: String) -> Result<(), String> {
    let config = client
        .call_result("server.getConfig", json!({}))
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "The backend returned an empty config reply.".to_string())?;
    let available = available_editors(&config);
    let path = preferred_editor_path();
    let stored = std::fs::read_to_string(&path).ok();
    let editor = choose_preferred_editor(stored.as_deref().map(str::trim), &available)
        .ok_or_else(|| "No available editors found.".to_string())?;
    client
        .call_result("shell.openInEditor", json!({"cwd": target, "editor": editor}))
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "The backend returned an empty editor reply.".to_string())?;
    if stored.as_deref().map(str::trim) != Some(&editor) {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(path, editor);
    }
    Ok(())
}

fn open_path_in_editor(client: &Arc<Client>, handle: &AppHandle<ShellState>, target: String) {
    if let Err(error) = open_editor_target(client, target) {
        handle.update(move |s, _tx| {
            push_error_toast(s, "Unable to open path", &error);
        });
    }
}

fn open_keybindings_file(client: &Arc<Client>, handle: &AppHandle<ShellState>, target: String) {
    let result = open_editor_target(client, target);
    handle.update(move |s, _tx| {
        s.keybindings_file_opening = false;
        match result {
            Ok(()) => s.keybindings_file_error.clear(),
            Err(error) => s.keybindings_file_error = error,
        }
    });
}

fn submit_feedback(handle: &AppHandle<ShellState>, submission: Value) {
    let endpoint = std::env::var("SYNARA_FEEDBACK_ENDPOINT")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "https://www.trysynara.com/api/feedback".to_string());
    let result = ureq::post(&endpoint)
        .set("x-synara-feedback", "1")
        .timeout(Duration::from_secs(20))
        .send_json(submission);
    handle.update(move |s, _tx| {
        s.feedback_sending = false;
        match result {
            Ok(_) => {
                s.feedback_open = false;
                s.feedback_focus_pending = false;
                s.feedback_category = None;
                s.feedback_input = rune::TextEdit::default();
                s.toasts.push(crate::state::ToastRow {
                    id: s.toasts.iter().map(|toast| toast.id).max().unwrap_or(0) + 1,
                    title: "Feedback sent".into(),
                    body: "Thanks for helping make Synara better.".into(),
                    provider_actions: false,
                    ..Default::default()
                });
            }
            Err(error) => {
                let body = match error {
                    ureq::Error::Status(status, response) => response
                        .into_json::<Value>()
                        .ok()
                        .and_then(|payload| {
                            payload
                                .get("error")
                                .and_then(Value::as_str)
                                .map(str::to_string)
                        })
                        .filter(|message| !message.trim().is_empty())
                        .unwrap_or_else(|| format!("Feedback could not be sent ({status}).")),
                    ureq::Error::Transport(transport) => {
                        if transport.message().map(|message| message.contains("timed out")).unwrap_or(false) {
                            "Feedback delivery timed out. Please try again.".to_string()
                        } else {
                            "Could not send feedback. Check your connection and try again.".to_string()
                        }
                    }
                };
                push_error_toast(s, "Could not send feedback", &body);
            }
        }
    });
}

pub(crate) fn project_meta_update_pin_command(project_id: &str, pinned: bool) -> Value {
    json!({
        "type": "project.meta.update",
        "commandId": uuid(),
        "projectId": project_id,
        "isPinned": pinned,
    })
}

pub(crate) fn project_meta_update_space_command(
    project_id: &str,
    space_id: Option<&str>,
) -> Value {
    json!({
        "type": "project.meta.update",
        "commandId": uuid(),
        "projectId": project_id,
        "spaceId": space_id,
    })
}

pub(crate) fn space_create_command(space_id: &str, name: &str, icon: &str) -> Value {
    json!({
        "type": "space.create",
        "commandId": uuid(),
        "spaceId": space_id,
        "name": name,
        "icon": icon,
        "createdAt": now_iso(),
    })
}

pub(crate) fn new_space_id() -> String {
    uuid()
}

fn revert_project_space(
    s: &mut ShellState,
    project_id: &str,
    expected: Option<&str>,
    previous: Option<&str>,
) {
    if let Some(project) = s.projects.iter_mut().find(|project| project.id == project_id) {
        if project.space_id.as_deref() == expected {
            project.space_id = previous.map(str::to_string);
        }
    }
}

fn revert_project_pin(s: &mut ShellState, project_id: &str, pinned: bool) {
    if let Some(project) = s
        .projects
        .iter_mut()
        .find(|project| project.id == project_id)
    {
        if project.pinned == pinned {
            project.pinned = !pinned;
        }
    }
}

fn project_pin_error_title(pinned: bool) -> &'static str {
    if pinned {
        "Unable to pin project"
    } else {
        "Unable to unpin project"
    }
}

pub(crate) fn push_error_toast(s: &mut ShellState, title: &str, body: &str) {
    let id = s.toasts.iter().map(|toast| toast.id).max().unwrap_or(0) + 1;
    s.toasts.push(crate::state::ToastRow {
        id,
        title: title.into(),
        body: body.into(),
        provider_actions: false,
        ..Default::default()
    });
}

fn restore_failed_send(handle: &AppHandle<ShellState>, request: OutgoingMessage, error: String) {
    handle.update(move |s, _| {
        let (prompt, attachments) = if s.selected_thread == request.thread {
            (&mut s.prompt, &mut s.attachments)
        } else {
            let draft = s.split_chat.drafts.entry(request.thread).or_default();
            (&mut draft.0, &mut draft.1)
        };
        if prompt.text.trim().is_empty() {
            *prompt = rune::TextEdit::new(request.text);
        } else if !request.text.is_empty() {
            *prompt = rune::TextEdit::new(format!("{}\n{}", request.text, prompt.text));
        }
        for attachment in request.attachments {
            if !attachments.contains(&attachment) {
                attachments.push(attachment);
            }
        }
        s.status = format!("send failed: {error}");
        push_error_toast(s, "Message not sent", &error);
    });
}

fn upload_pasted_images(thread_id: &str, names: &[String]) -> Result<Vec<Value>, String> {
    let mut uploaded = Vec::new();
    if names.is_empty() {
        return Ok(uploaded);
    }
    let base = crate::ws_client::BACKEND_BASE
        .get()
        .cloned()
        .unwrap_or_else(crate::backend::active_backend_base);
    let base = base.trim_end_matches('/');
    let agent = ureq::AgentBuilder::new().build();
    for name in names {
        if name.starts_with('@')
            || name.trim().is_empty()
            || name.contains('/')
            || name.contains('\\')
        {
            continue;
        }
        let path = crate::desktop_identity::configured_home_dir()
            .join("paste-cache")
            .join(name);
        if !path.symlink_metadata().is_ok_and(|metadata| metadata.is_file()) {
            if name.starts_with("appsnap-") {
                return Err(format!("Capture {name} is no longer available."));
            }
            continue;
        }
        let bytes = std::fs::read(&path)
            .map_err(|e| format!("could not read attachment {name}: {e}"))?;
        #[cfg(target_os = "macos")]
        let (upload_name, mime, bytes) = crate::appsnap::drafts::upload(name, bytes)?;
        #[cfg(not(target_os = "macos"))]
        let (upload_name, mime) = (name, "image/png");
        let url = format!(
            "{base}/api/attachments/upload?threadId={}&type=image&name={}&mimeType={mime}",
            urlencoding::encode(thread_id),
            urlencoding::encode(&upload_name),
        );
        let mut request = agent
            .post(&url)
            .set("Origin", base)
            .set("Content-Type", "application/octet-stream");
        if let Some(cookie) = crate::ws_client::SESSION_COOKIE.get() {
            request = request.set("Cookie", cookie);
        }
        let response = request
            .send_bytes(&bytes)
            .map_err(|e| format!("could not upload attachment {name}: {e}"))?;
        let value = response
            .into_json::<Value>()
            .map_err(|e| format!("could not read attachment upload reply: {e}"))?;
        if value.get("id").and_then(Value::as_str).is_none() {
            return Err(format!("attachment upload for {name} returned no id"));
        }
        uploaded.push(value);
    }
    Ok(uploaded)
}

pub(super) struct ThreadOptions {
    pub selection: Value,
    pub runtime: String,
    pub interaction: String,
}

impl ThreadOptions {
    fn current(handle: &AppHandle<ShellState>, selection: Value) -> Self {
        Self { selection, runtime: runtime_mode(handle), interaction: interaction_mode(handle) }
    }
}

fn turn_command(
    handle: &AppHandle<ShellState>,
    tid: &str,
    text: &str,
    uploaded_attachments: Vec<Value>,
    selection: Value,
) -> Value {
    turn_with_options(tid, text, uploaded_attachments, &ThreadOptions::current(handle, selection))
}

pub(super) fn turn_with_options(
    tid: &str,
    text: &str,
    uploaded_attachments: Vec<Value>,
    options: &ThreadOptions,
) -> Value {
    json!({
        "type": "thread.turn.start",
        "commandId": uuid(),
        "threadId": tid,
        "message": {
            "messageId": uuid(),
            "role": "user",
            "text": text,
            "attachments": uploaded_attachments,
        },
        "runtimeMode": options.runtime,
        "interactionMode": options.interaction,
        "modelSelection": options.selection,
        "createdAt": now_iso(),
    })
}

#[cfg(target_os = "macos")]
fn send_quick_chat(client: &Arc<Client>, handle: &AppHandle<ShellState>, mut request: crate::quick_chat::Request) {
    let result = (|| -> Result<(), String> {
        let options = ThreadOptions {
            selection: request.selection.clone(),
            runtime: request.runtime.clone(),
            interaction: request.interaction.clone(),
        };
        if !model_selection_provider_enabled(handle, &options.selection) {
            return Err("Provider is disabled in Synara settings.".into());
        }
        if request.thread.is_none() {
            let title: String = request.text.trim().chars().take(40).collect();
            let project = match &request.project {
                Some(id) => id.clone(),
                None => canvas_chat::ensure_home_project(client, &request.home)?,
            };
            request.thread = Some(dispatch_thread_create(client, &project, &title, None, &options)?);
        }
        let tid = request.thread.as_deref().unwrap();
        let command = turn_with_options(tid, &request.text, vec![], &options);
        client.call_result("orchestration.dispatchCommand", command)?.ok_or("Missing send confirmation.")?;
        Ok(())
    })();
    request.finish(handle, result);
}

// Capture the destination and composer options in the same UI event as the draft.
// A tab change while the executor is uploading files must not redirect a turn.
pub struct OutgoingMessage {
    thread: Option<String>,
    start: Arc<OnceLock<String>>,
    project: Option<(String, Option<DraftWorktree>)>,
    text: String,
    attachments: Vec<String>,
    options: ThreadOptions,
    dispatch: &'static str,
    delivery: &'static str,
    title_words: usize,
    slash_context: Option<Value>,
}

pub(crate) fn submit_message(s: &mut ShellState, text: String, attachments: Vec<String>, opposite: bool) {
    let project = s.draft_project().map(|p| {
        let worktree = s.draft_mode() == "worktree" && p.kind == "project";
        (p.id.clone(), worktree.then(|| DraftWorktree::new(s, &p.root)))
    });
    let options = ThreadOptions {
        selection: composer_selection(s, None),
        runtime: s.runtime_mode.clone(),
        interaction: s.interaction_mode.clone(),
    };
    // The executor runs sends in order. Two submits before the first create
    // returns belong to the same draft and must share the new thread ID.
    let target = s.selected_thread.clone().map(ComposerTarget::Thread)
        .or_else(|| project.as_ref().map(|(id, _)| ComposerTarget::Project(id.clone())));
    let starting = &mut s.split_chat.starting;
    starting.retain(|_, pending| pending.strong_count() > 0);
    let pending = target.as_ref().and_then(|key| starting.get(key)?.upgrade());
    let active = pending.is_some() || (s.selected_thread.is_some() && s.working);
    let start = pending.unwrap_or_default();
    if let Some(key) = target {
        starting.insert(key, Arc::downgrade(&start));
    }
    let dispatch = crate::general::follow_up_mode(s.general.follow_up, active, opposite);
    let delivery = if s.settings_toggles.get("chats-stream") == Some(&false) {
        "buffered"
    } else {
        "streaming"
    };
    let slash_context = text.trim_start().starts_with('/').then(|| current_mod_context(s));
    send(ShellCommand::SendMessage(OutgoingMessage {
        thread: s.selected_thread.clone(),
        start,
        project,
        text,
        attachments,
        options,
        dispatch,
        delivery,
        title_words: s.general.title_words.parse().unwrap_or(6),
        slash_context,
    }));
}

fn send_message(client: &Arc<Client>, handle: &AppHandle<ShellState>, mut request: OutgoingMessage) {
    if request.thread.is_none() {
        request.thread = request.start.get().cloned();
    }
    if let Some(title) = rename_argument(&request.text).map(str::to_owned) {
        rename_from_composer(client, handle, request, &title);
        return;
    }
    if let Some(mut ctx) = request.slash_context.take() {
        ctx["threadId"] = json!(request.thread);
        let mut parts = request.text.trim()[1..].splitn(2, char::is_whitespace);
        let cmd = parts.next().unwrap_or("").trim();
        let args = parts.next().unwrap_or("").trim();
        if !cmd.is_empty() && mods_run_slash(client, handle, cmd, args, ctx) {
            return;
        }
    }
    if !model_selection_provider_enabled(handle, &request.options.selection) {
        restore_failed_send(handle, request, "Provider is disabled in Synara settings.".into());
        return;
    }
    let mut initial_title = None;
    let tid = match &request.thread {
        Some(id) => id.clone(),
        None => {
            let title = draft_title(&request.text, request.title_words);
            match create_thread(client, handle, &request, &title) {
                Ok(tid) => {
                    let seed = request.text.trim().trim_end_matches(['!', '.', '?']).to_lowercase();
                    let greeting = matches!(seed.as_str(), "hi" | "hello" | "hey" | "ciao" | "hola" | "bonjour");
                    if !greeting || !request.attachments.is_empty() {
                        initial_title = Some(title);
                    }
                    request.thread = Some(tid.clone());
                    tid
                }
                Err(error) => return restore_failed_send(handle, request, error),
            }
        },
    };
    let uploaded = match upload_pasted_images(&tid, &request.attachments) {
        Ok(uploaded) => uploaded,
        Err(error) => return restore_failed_send(handle, request, error),
    };
    let mut cmd = turn_with_options(&tid, &request.text, uploaded, &request.options);
    cmd["dispatchMode"] = json!(request.dispatch);
    cmd["assistantDeliveryMode"] = json!(request.delivery);
    let optimistic = request.text.clone();
    let created_at = now_iso();
    let message_id = cmd["message"]["messageId"].as_str().unwrap().to_owned();
    let pending = message_id.clone();
    handle.update(move |s, tx| {
        if s.selected_thread.as_ref() == Some(&tid) {
            s.messages.push(crate::state::MessageRow {
                id: crate::state::MessageId::Pending(pending.clone()),
                role: "user".into(),
                body: optimistic,
                created_at,
            });
            crate::transcript_view::sent(s, pending, tx);
        }
    });
    let error = match client.call_result("orchestration.dispatchCommand", cmd) {
        Ok(Some(_)) => {
            #[cfg(target_os = "macos")]
            for name in &request.attachments {
                crate::appsnap::drafts::forget(name);
            }
            handle.update(|s, _| s.status = "sent".into());
            if let (Some(title), Some(id)) = (initial_title, request.thread) {
                generate_title(client, handle, id, Some(title));
            }
            return;
        }
        Ok(None) => "empty reply".to_string(),
        Err(error) => error,
    };
    let target = request.thread.clone();
    handle.update(move |s, _| {
        let keep = |msg: &crate::state::MessageRow| {
            !matches!(&msg.id, crate::state::MessageId::Pending(id) if id == &message_id)
        };
        if s.selected_thread == target {
            s.messages.retain(keep);
            if s.sent_anchor.as_ref() == Some(&message_id) {
                s.sent_anchor = None;
            }
        } else if let Some(history) = target.and_then(|id| s.split_chat.history.get_mut(&id)) {
            history.retain(keep);
        }
    });
    restore_failed_send(handle, request, error);
}

fn claude_compaction_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn claude_compaction_requests_path() -> std::path::PathBuf {
    crate::desktop_identity::configured_home_dir().join("claude-compaction-requests.json")
}

fn read_claude_compaction_requests() -> Map<String, Value> {
    let Ok(text) = std::fs::read_to_string(claude_compaction_requests_path()) else {
        return Map::new();
    };
    serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|doc| doc.get("requests").and_then(Value::as_object).cloned())
        .unwrap_or_default()
}

fn write_claude_compaction_requests(requests: &Map<String, Value>) {
    let path = claude_compaction_requests_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let body = json!({"version": 1, "requests": requests});
    if let Ok(text) = serde_json::to_string_pretty(&body) {
        let _ = std::fs::write(path, format!("{text}\n"));
    }
}

pub(crate) fn pending_claude_compaction_command(thread_id: &str) -> Option<Value> {
    let _guard = claude_compaction_lock().lock().ok()?;
    read_claude_compaction_requests().get(thread_id).cloned()
}

pub(crate) fn remember_claude_compaction_command(thread_id: &str, command: &Value) {
    if let Ok(_guard) = claude_compaction_lock().lock() {
        let mut requests = read_claude_compaction_requests();
        requests.insert(thread_id.to_string(), command.clone());
        write_claude_compaction_requests(&requests);
    }
}

pub(crate) fn forget_claude_compaction_command(thread_id: &str, command_id: &str) {
    if let Ok(_guard) = claude_compaction_lock().lock() {
        let mut requests = read_claude_compaction_requests();
        let matches = requests
            .get(thread_id)
            .and_then(|command| command.get("commandId"))
            .and_then(Value::as_str)
            == Some(command_id);
        if matches {
            requests.remove(thread_id);
            write_claude_compaction_requests(&requests);
        }
    }
}

/// Drop an uncertain persisted retry once the durable user message (or cache
/// review row, when modeled) proves the original request was accepted.
pub(crate) fn forget_observed_claude_compaction(thread_id: &str, thread: &Value) {
    let Some(command) = pending_claude_compaction_command(thread_id) else {
        return;
    };
    let Some(message_id) = command
        .get("message")
        .and_then(|message| message.get("messageId"))
        .and_then(Value::as_str)
    else {
        return;
    };
    let in_messages = thread
        .get("messages")
        .and_then(Value::as_array)
        .is_some_and(|messages| {
            messages.iter().any(|message| {
                message.get("id").and_then(Value::as_str) == Some(message_id)
            })
        });
    let in_cache_review = thread
        .get("claudeCacheReview")
        .and_then(|review| review.get("messageId"))
        .and_then(Value::as_str)
        == Some(message_id);
    if in_messages || in_cache_review {
        let command_id = command
            .get("commandId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        forget_claude_compaction_command(thread_id, &command_id);
    }
}

pub(crate) fn new_claude_compact_command(
    thread_id: &str,
    runtime_mode: &str,
    interaction_mode: &str,
) -> Value {
    json!({
        "type": "thread.turn.start",
        "commandId": uuid(),
        "threadId": thread_id,
        "message": {
            "messageId": uuid(),
            "role": "user",
            "text": "/compact",
            "attachments": [],
        },
        "dispatchMode": "queue",
        "runtimeMode": runtime_mode,
        "interactionMode": interaction_mode,
        "createdAt": now_iso(),
    })
}

fn compaction_message_observed(client: &Arc<Client>, thread_id: &str, message_id: &str) -> bool {
    if message_id.is_empty() {
        return false;
    }
    let Ok(Some(detail)) = client.call_result(
        "orchestration.getThreadDetailSnapshot",
        json!({"threadId": thread_id}),
    ) else {
        return false;
    };
    detail
        .get("thread")
        .and_then(|thread| thread.get("messages"))
        .and_then(Value::as_array)
        .is_some_and(|messages| {
            messages.iter().any(|message| {
                message.get("id").and_then(Value::as_str) == Some(message_id)
            })
        })
}

fn respond_claude_cache_review(
    client: &Arc<Client>,
    handle: &AppHandle<ShellState>,
    thread_id: String,
    review_id: String,
    message_id: String,
    decision: String,
    disable_future_reviews: bool,
) {
    // Upstream maps the panel-only "never" choice to a continue response plus
    // the provider setting write; the orchestration contract itself only knows
    // continue/compact/cancel.
    if disable_future_reviews {
        let _ = client.call_result(
            "server.updateSettings",
            json!({
                "providers": {
                    "claudeAgent": {
                        "confirmColdCacheResume": false,
                    }
                }
            }),
        );
    }
    let result = client.call_result(
        "orchestration.dispatchCommand",
        json!({
            "type": "thread.claude-cache.respond",
            "commandId": uuid(),
            "threadId": thread_id,
            "reviewId": review_id,
            "messageId": message_id,
            "decision": decision,
            "createdAt": now_iso(),
        }),
    );
    match result {
        Ok(Some(_)) => {}
        Ok(None) => handle.update(move |s, _tx| {
            push_error_toast(s, "Cache review not updated", "The backend returned an empty reply.");
        }),
        Err(error) => handle.update(move |s, _tx| {
            push_error_toast(s, "Cache review not updated", &error);
        }),
    }
}

fn compact_thread(client: &Arc<Client>, handle: &AppHandle<ShellState>, thread_id: String) {
    let (tx, rx) = channel();
    let thread_id_for_read = thread_id.clone();
    handle.update(move |s, _tx| {
        let row = s.threads.iter().find(|thread| thread.id == thread_id_for_read);
        let _ = tx.send(row.map(|thread| {
            let active_turn = s.working
                || matches!(
                    thread.turn_status.as_str(),
                    "running" | "in-progress" | "in_progress" | "streaming" | "queued" | "pending" | "started"
                )
                || matches!(thread.session_status.as_str(), "running" | "connecting");
            let blocked = active_turn
                || thread.has_pending_approval
                || thread.has_pending_user_input
                || thread.has_claude_cache_review
                || !thread.archived_at.trim().is_empty()
                || !thread.sidechat_expired_at.trim().is_empty()
                || !thread.deleted_at.trim().is_empty();
            (
                if thread.runtime_mode.trim().is_empty() {
                    s.runtime_mode.clone()
                } else {
                    thread.runtime_mode.clone()
                },
                if thread.interaction_mode.trim().is_empty() {
                    s.interaction_mode.clone()
                } else {
                    thread.interaction_mode.clone()
                },
                blocked,
            )
        }));
    });
    let Some((runtime_mode, interaction_mode, blocked)) = rx.recv().ok().flatten() else {
        let missing_thread_id = thread_id.clone();
        handle.update(move |s, _tx| {
            if s.claude_compact_submitting_thread_id == missing_thread_id {
                s.claude_compact_submitting_thread_id.clear();
            }
        });
        return;
    };
    if blocked {
        let blocked_thread_id = thread_id.clone();
        handle.update(move |s, _tx| {
            if s.claude_compact_submitting_thread_id == blocked_thread_id {
                s.claude_compact_submitting_thread_id.clear();
            }
        });
        return;
    }
    let cmd = pending_claude_compaction_command(&thread_id).unwrap_or_else(|| {
        new_claude_compact_command(&thread_id, &runtime_mode, &interaction_mode)
    });
    let command_id = cmd
        .get("commandId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let message_id = cmd
        .get("message")
        .and_then(|message| message.get("messageId"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    remember_claude_compaction_command(&thread_id, &cmd);
    let optimistic_thread_id = thread_id.clone();
    handle.update(move |s, _tx| {
        if s.selected_thread.as_deref() == Some(optimistic_thread_id.as_str())
            && !s.messages
                .last()
                .is_some_and(|message| message.role == "user" && message.body == "/compact")
        {
            s.messages.push(crate::state::MessageRow {
                id: Default::default(),
                role: "user".into(),
                body: "/compact".into(),
                created_at: now_iso(),
            });
        }
    });
    let result = client.call_result("orchestration.dispatchCommand", cmd);
    match result {
        Ok(Some(_)) => {
            forget_claude_compaction_command(&thread_id, &command_id);
            let done_thread_id = thread_id.clone();
            handle.update(move |s, _tx| {
                if s.claude_compact_submitting_thread_id == done_thread_id {
                    s.claude_compact_submitting_thread_id.clear();
                }
                s.status = "sent".into();
            });
        }
        other => {
            let error = match other {
                Ok(None) => "empty reply".to_string(),
                Err(e) => e,
                _ => unreachable!(),
            };
            if compaction_message_observed(client, &thread_id, &message_id) {
                forget_claude_compaction_command(&thread_id, &command_id);
                let done_thread_id = thread_id.clone();
                handle.update(move |s, _tx| {
                    if s.claude_compact_submitting_thread_id == done_thread_id {
                        s.claude_compact_submitting_thread_id.clear();
                    }
                    s.status = "sent".into();
                });
                return;
            }
            let rejected = error.to_ascii_lowercase().contains("rejected");
            if rejected {
                forget_claude_compaction_command(&thread_id, &command_id);
            }
            let title = if rejected {
                "Could not request compaction"
            } else {
                "Could not confirm compaction"
            };
            let body = if rejected {
                error.clone()
            } else {
                "Retry to confirm the same request. A second compaction will not be created.".to_string()
            };
            let failed_thread_id = thread_id.clone();
            handle.update(move |s, _tx| {
                if s.selected_thread.as_deref() == Some(failed_thread_id.as_str())
                    && s.messages
                        .last()
                        .is_some_and(|message| message.role == "user" && message.body == "/compact")
                {
                    s.messages.pop();
                }
                if s.claude_compact_submitting_thread_id == failed_thread_id {
                    s.claude_compact_submitting_thread_id.clear();
                }
                push_error_toast(s, title, &body);
            });
        }
    }
}

fn stop_turn(client: &Client, handle: &AppHandle<ShellState>, tid: String) {
    let cmd = json!({
        "type": "thread.turn.interrupt",
        "commandId": uuid(),
        "threadId": tid,
        "createdAt": now_iso(),
    });
    if let Err(error) = client.call_result("orchestration.dispatchCommand", cmd) {
        handle.update(move |s, _| {
            #[cfg(target_os = "macos")]
            if s.quick_chat.thread.as_ref() == Some(&tid) {
                s.quick_chat.error = error;
                return;
            }
            push_error_toast(s, "Could not stop turn", &error);
        });
    }
}

/// Upstream composer Resume / Continue-task dispatch: `thread.turn.resume`
/// continues an interrupted turn or resends the newest unattached request
/// without adding a chat message.
pub(crate) fn new_turn_resume_command(thread_id: &str) -> Value {
    json!({
        "type": "thread.turn.resume",
        "commandId": uuid(),
        "threadId": thread_id,
        "computerControlGeneration": 0,
        "createdAt": now_iso(),
    })
}

fn resume_turn(client: &Arc<Client>, handle: &AppHandle<ShellState>) {
    let tid = match handle_thread_target(handle) {
        Some(t) => t,
        None => return,
    };
    let cmd = new_turn_resume_command(&tid);
    match client.call_result("orchestration.dispatchCommand", cmd) {
        Ok(Some(_)) => {
            handle.update(|s, _tx| {
                s.status = "sent".into();
            });
        }
        Ok(None) => handle.update(|s, _tx| {
            push_error_toast(s, "Could not resume task", "The backend returned an empty reply.");
        }),
        Err(error) => handle.update(move |s, _tx| {
            push_error_toast(s, "Could not resume task", &error);
        }),
    }
}

fn handle_thread_target(handle: &AppHandle<ShellState>) -> Option<String> {
    let (tx, rx) = channel();
    handle.update(move |s, _tx| {
        let _ = tx.send(s.selected_thread.clone());
    });
    rx.recv().ok().flatten()
}

fn prepare_draft_worktree(client: &Client, draft: &DraftWorktree) -> Result<Value, String> {
    // The relay sends the checkout in the completed event, before an empty Exit.
    let mut checkout = None;
    client.call_result_with_chunks(
        "git.createDetachedWorktree",
        json!({"cwd": draft.root, "ref": "HEAD", "startFromUpstream": draft.fetch}),
        |event| {
            if event["kind"] == "completed" {
                checkout = event.pointer("/result/worktree").cloned();
            }
        },
    ).map_err(RpcFailure::message)?;
    checkout.filter(|w| w["path"].as_str().is_some_and(|p| !p.is_empty()))
        .ok_or_else(|| "Git did not return a worktree path.".to_string())
}

fn dispatch_thread_create(
    client: &Arc<Client>,
    project_id: &str,
    title: &str,
    worktree: Option<&DraftWorktree>,
    options: &ThreadOptions,
) -> Result<String, String> {
    let tid = uuid();
    let mut create = json!({
        "type": "thread.create",
        "commandId": uuid(),
        "threadId": tid,
        "projectId": project_id,
        "title": title,
        "runtimeMode": options.runtime,
        "interactionMode": options.interaction,
        "modelSelection": options.selection,
        "envMode": "local",
        "createdAt": now_iso(),
    });
    for key in ["branch", "worktreePath", "associatedWorktreePath", "associatedWorktreeBranch", "associatedWorktreeRef"] {
        create[key] = Value::Null;
    }
    if let Some(draft) = worktree {
        let checkout = prepare_draft_worktree(client, draft)?;
        create["envMode"] = json!("worktree");
        create["worktreePath"] = checkout["path"].clone();
        create["associatedWorktreePath"] = checkout["path"].clone();
        create["associatedWorktreeRef"] = checkout["ref"].clone();
    }
    let path = create["worktreePath"].clone();
    let failure = match client.call_result_with_chunks("orchestration.dispatchCommand", create, |_| {}) {
        Ok(Some(_)) => return Ok(tid),
        Ok(None) => RpcFailure::Unconfirmed("empty reply".into()),
        Err(error) => error,
    };
    let rejected = matches!(failure, RpcFailure::Rejected(_));
    let err = failure.message();
    if let Some(draft) = worktree {
        // A timeout can race the commit. A missing snapshot alone never proves rejection.
        match client.call_result("orchestration.getThreadDetailSnapshot", json!({"threadId": tid})) {
            Ok(Some(detail)) if detail["thread"]["worktreePath"] == path => return Ok(tid),
            Ok(Some(Value::Null)) if rejected => {
                if let Err(cleanup) = client.call_result("git.removeWorktree", json!({
                    "cwd": draft.root, "path": path, "force": false,
                })) {
                    return Err(format!("Thread creation failed: {err}. Worktree {path}: {cleanup}"));
                }
            }
            _ => return Err(format!("Thread creation unconfirmed: {err}. Kept worktree {path}.")),
        }
    }
    Err(format!("thread create failed: {err}"))
}

fn open_created_thread(handle: &AppHandle<ShellState>, tid: &str) {
    let tid2 = tid.to_string();
    handle.update(move |s, _tx| {
        s.selected_thread = Some(tid2);
        s.messages.clear();
        s.composer_resume_target_available = false;
        s.transcript_visible_limit = 80;
    });
    crate::commands::send(ShellCommand::OpenThread(tid.to_string()));
}

fn draft_title(text: &str, max_words: usize) -> String {
    let words = text
        .split(|ch: char| (ch.is_whitespace() && ch != '\u{85}') || ch == '\u{feff}')
        .map(|word| {
            word.trim_start_matches(['"', '\'', '`', '(', '[', '{'])
                .trim_end_matches(['"', '\'', '`', ')', ']', '}', ':', ';', ',', '.', '!', '?'])
        })
        .filter(|word| !word.is_empty())
        .take(max_words)
        .collect::<Vec<_>>()
        .join(" ");
    if words.is_empty() {
        return "New thread".into();
    }
    let mut units = 0;
    for (index, ch) in words.char_indices() {
        units += ch.len_utf16();
        if units > 60 {
            return format!("{}...", &words[..index]);
        }
    }
    words
}

fn rename_argument(text: &str) -> Option<&str> {
    let mut parts = text.trim().splitn(2, char::is_whitespace);
    parts.next()?.eq_ignore_ascii_case("/rename").then(|| parts.next().unwrap_or("").trim())
}

fn generate_title(client: &Arc<Client>, handle: &AppHandle<ShellState>, id: String, initial: Option<String>) {
    let client = client.clone();
    let handle = handle.clone();
    std::thread::spawn(move || {
        let mut payload = json!({"threadId":id});
        if let Some(title) = &initial {
            payload["initialTitle"] = json!(title);
        }
        let result = client.call_result("orchestration.regenerateThreadTitle", payload);
        refresh_shell_snapshot(&client, &handle);
        if initial.is_some() {
            return;
        }
        let (title, body) = match result {
            Ok(Some(value)) => match value["status"].as_str() {
                Some("renamed") => ("Thread renamed", value["title"].as_str().unwrap_or_default().to_owned()),
                Some("stale") => ("Newer thread title kept", String::new()),
                Some("no-context") => ("Nothing to rename yet", "Send a message before generating a thread title.".into()),
                _ => ("Thread title is unchanged", String::new()),
            },
            error => ("Rename is unavailable", error.err().unwrap_or_default()),
        };
        handle.update(move |s, _| push_error_toast(s, title, &body));
    });
}

fn rename_from_composer(client: &Arc<Client>, handle: &AppHandle<ShellState>, request: OutgoingMessage, title: &str) {
    if title.is_empty() {
        if let Some(id) = request.thread {
            generate_title(client, handle, id, None);
        } else {
            handle.update(|s, _| push_error_toast(s, "Nothing to rename yet", "Send a message before generating a thread title."));
        }
        return;
    }
    let result = if let Some(id) = &request.thread {
        client.call_result("orchestration.dispatchCommand", json!({
            "type":"thread.meta.update", "commandId":uuid(), "threadId":id, "title":title, "createdAt":now_iso()
        })).and_then(|value| value.map(|_| ()).ok_or_else(|| "Missing server confirmation.".to_owned()))
    } else {
        create_thread(client, handle, &request, title).map(|_| ())
    };
    if let Err(error) = result {
        restore_failed_send(handle, request, error);
        return;
    }
    refresh_shell_snapshot(client, handle);
    handle.update(|s, _| push_error_toast(s, "Thread renamed", ""));
}

fn create_thread(client: &Arc<Client>, handle: &AppHandle<ShellState>, request: &OutgoingMessage, title: &str) -> Result<String, String> {
    let Some((pid, root)) = &request.project else {
        return Err("Add a project before sending.".to_string());
    };
    let tid = dispatch_thread_create(client, pid, title, root.as_ref(), &request.options)?;
    let _ = request.start.set(tid.clone());
    let pending = Arc::downgrade(&request.start);
    let id = tid.clone();
    let project = pid.clone();
    handle.update(move |s, tx| {
        s.split_chat.starting.insert(ComposerTarget::Thread(id.clone()), pending);
        s.split_chat.starting.remove(&ComposerTarget::Project(project.clone()));
        if s.selected_thread.is_none() && s.draft_project().is_some_and(|p| p.id == project) {
            // Keep anything typed during creation in this conversation.
            s.selected_thread = Some(id.clone());
            open_thread(s, id, tx);
        }
    });
    Ok(tid)
}

fn create_terminal_thread(client: &Arc<Client>, handle: &AppHandle<ShellState>, project_id: &str) {
    let options = ThreadOptions::current(handle, model_selection(handle));
    match dispatch_thread_create(client, project_id, "New terminal", None, &options) {
        Ok(tid) => {
            let state_thread = tid.clone();
            handle.update(move |s, _tx| {
                let workspace = s.terminal_workspace_mut(&state_thread);
                crate::open_thread_terminal_page_state(workspace, Some(true));
                crate::persist_terminal_workspaces(s);
            });
            open_created_thread(handle, &tid);
        }
        Err(error) => {
            handle.update(move |s, _tx| {
                push_error_toast(s, "Terminal thread not created", &error);
            });
        }
    }
}

fn current_terminal_key(
    handle: &AppHandle<ShellState>,
    workspace: bool,
    thread_override: Option<String>,
) -> (String, String) {
    let (tx, rx) = channel();
    handle.update(move |s, _tx| {
        let key = if workspace {
            if let Some(thread_id) = thread_override.as_deref() {
                s.workspace_terminal_key_for(thread_id)
            } else {
                s.workspace_terminal_key()
            }
        } else {
            s.dock_terminal_key()
        };
        let _ = tx.send(key);
    });
    rx.recv()
        .unwrap_or_else(|_| ("shell".to_string(), if workspace { "default" } else { "dock-terminal" }.to_string()))
}

fn non_empty_path(value: &str) -> Option<String> {
    if value.is_empty() { None } else { Some(value.to_string()) }
}

fn is_likely_windows_workspace_root(value: &str) -> bool {
    let bytes = value.as_bytes();
    (bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes.len() == 2 || matches!(bytes[2], b'/' | b'\\')))
        || value.starts_with("\\\\")
        || value.starts_with("//")
}

fn normalize_workspace_root_for_comparison(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let forward = trimmed.replace('\\', "/");
    let bytes = forward.as_bytes();
    let drive_root = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && bytes[2..].iter().all(|byte| *byte == b'/');
    if drive_root {
        let root = format!("{}/", &forward[..2]);
        return if is_likely_windows_workspace_root(trimmed) { root.to_lowercase() } else { root };
    }

    let prefix_len = if forward.starts_with("//") {
        2
    } else if forward.starts_with('/') {
        1
    } else {
        0
    };
    let collapsed = forward[prefix_len..]
        .split('/')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("/");
    let mut normalized = if prefix_len > 0 {
        format!("{}{}", &forward[..prefix_len], collapsed)
    } else {
        collapsed
    };
    if normalized.is_empty() && prefix_len > 0 {
        normalized = forward[..prefix_len].to_string();
    }
    if cfg!(target_os = "macos") {
        for private_prefix in ["/private/var/", "/private/tmp/"] {
            if normalized.starts_with(private_prefix) {
                normalized = normalized["/private".len()..].to_string();
                break;
            }
        }
    }
    if is_likely_windows_workspace_root(trimmed) { normalized.to_lowercase() } else { normalized }
}

fn workspace_root_within(candidate: &str, ancestor_root: &str) -> bool {
    let candidate = normalize_workspace_root_for_comparison(candidate);
    let ancestor = normalize_workspace_root_for_comparison(ancestor_root);
    if candidate.is_empty() || ancestor.is_empty() {
        return false;
    }
    if candidate == ancestor {
        return true;
    }
    let prefix = if ancestor.ends_with('/') { ancestor } else { format!("{ancestor}/") };
    candidate.starts_with(&prefix)
}

/// Upstream `resolveThreadWorkspaceCwd`: runtime operations target the materialized
/// worktree when present, preserving an imported nested cwd only when it remains inside it.
fn resolve_thread_workspace_cwd(
    project_cwd: &str,
    env_mode: &str,
    worktree_path: &str,
    working_directory: &str,
) -> Option<String> {
    let project_cwd = non_empty_path(project_cwd);
    let worktree_path = non_empty_path(worktree_path);
    let working_directory = non_empty_path(working_directory);
    if worktree_path.is_some() || env_mode == "worktree" {
        if let (Some(worktree), Some(working)) = (worktree_path.as_ref(), working_directory.as_ref()) {
            let has_parent_segment = working.replace('\\', "/").split('/').any(|part| part == "..");
            if !has_parent_segment && workspace_root_within(working, worktree) {
                return Some(working.clone());
            }
        }
        return worktree_path;
    }
    working_directory.or(project_cwd)
}

pub(crate) fn thread_workspace_cwd(s: &ShellState, thread_id: &str) -> Option<String> {
    let thread = s.threads.iter().find(|thread| thread.id == thread_id)?;
    let project_cwd = s
        .projects
        .iter()
        .find(|project| project.id == thread.project_id)
        .map(|project| project.root.as_str())
        .unwrap_or("");
    resolve_thread_workspace_cwd(
        project_cwd,
        &thread.env_mode,
        &thread.worktree_path,
        &thread.working_directory,
    )
}

fn selected_thread_workspace_cwd(s: &ShellState) -> Option<String> {
    thread_workspace_cwd(s, s.selected_thread.as_deref()?)
}

fn terminal_workspace_cwd_for(s: &ShellState, thread_id: Option<&str>) -> Option<String> {
    if let Some(thread_id) = thread_id {
        if s.threads.iter().any(|thread| thread.id == thread_id) {
            return thread_workspace_cwd(s, thread_id);
        }
    } else if s
        .selected_thread
        .as_deref()
        .and_then(|selected| s.threads.iter().find(|thread| thread.id == selected))
        .is_some()
    {
        return selected_thread_workspace_cwd(s);
    }
    s.projects
        .first()
        .and_then(|project| non_empty_path(&project.root))
        .or_else(|| Some(std::env::temp_dir().to_string_lossy().into_owned()))
}


fn workspace_new_terminal(client: &Arc<Client>, handle: &AppHandle<ShellState>) {
    // upstream randomTerminalId: a fresh workspace tab becomes active immediately and
    // opens its own session; labels number by position at creation time.
    let new_id = format!("terminal-{}", uuid::Uuid::new_v4());
    let created = {
        let (tx, rx) = channel();
        let id_for_state = new_id.clone();
        handle.update(move |s, _tx| {
            let thread_id = s.terminal_thread_key();
            if thread_id.is_empty() {
                let _ = tx.send(false);
                return;
            }
            let workspace = s.terminal_workspace_mut(&thread_id);
            if !workspace.terminal_open {
                let _ = tx.send(false);
                return;
            }
            let label = format!("Terminal {}", workspace.terminal_ids.len() + 1);
            if !workspace.terminal_ids.iter().any(|id| id == &id_for_state) {
                workspace.terminal_ids.push(id_for_state.clone());
            }
            workspace
                .terminal_labels_by_id
                .insert(id_for_state.clone(), label);
            workspace.active_terminal_id = id_for_state.clone();
            crate::persist_terminal_workspaces(s);
            let _ = tx.send(true);
        });
        rx.recv().ok().unwrap_or(false)
    };
    if created {
        terminal_open(client, handle, true, None);
    }
}

fn workspace_select_terminal(client: &Arc<Client>, handle: &AppHandle<ShellState>, terminal_id: &str) {
    // upstream setActiveTerminal: switching tabs reuses the live session; a restored tab
    // whose session was never opened attaches on first activation.
    let needs_open = {
        let (tx, rx) = channel();
        let tid = terminal_id.to_string();
        handle.update(move |s, _tx| {
            let thread_id = s.terminal_thread_key();
            let known = {
                let workspace = s.terminal_workspace_mut(&thread_id);
                if !workspace.terminal_ids.iter().any(|id| id == &tid) {
                    false
                } else {
                    workspace.active_terminal_id = tid.clone();
                    true
                }
            };
            if !known {
                let _ = tx.send(false);
                return;
            }
            crate::persist_terminal_workspaces(s);
            let key = ShellState::terminal_storage_key(&thread_id, &tid);
            let running = s.terminal_running.contains(&key);
            let _ = tx.send(!running);
        });
        rx.recv().ok().unwrap_or(false)
    };
    if needs_open {
        terminal_open(client, handle, true, None);
    }
}

pub(super) fn open_thread_path(s: &mut ShellState, id: String, tx: &mut rune::Tx) {
    let Some(path) = thread_workspace_cwd(s, &id) else {
        push_error_toast(s, "Path unavailable", "This thread does not have a workspace path to open.");
        return;
    };
    if path.chars().any(char::is_control) || !std::path::Path::new(&path).is_absolute() {
        push_error_toast(s, "Path unavailable", "The workspace path is invalid.");
        return;
    }
    let (_, terminal) = s.workspace_terminal_key_for(&id);
    let key = ShellState::terminal_storage_key(&id, &terminal);
    if s.terminal_activity_running.contains(&key) {
        push_error_toast(s, "Terminal is busy", "Stop its command before opening another path.");
        return;
    }
    open_thread(s, id.clone(), tx);
    // Windows may start either cmd or PowerShell. Supply the cwd directly
    // to a fresh PTY instead of interpreting it in an unknown shell.
    #[cfg(windows)]
    let terminal = format!("terminal-{}", uuid::Uuid::new_v4());
    send(ShellCommand::OpenThreadPath(id, terminal, path));
}

fn terminal_open(
    client: &Arc<Client>,
    handle: &AppHandle<ShellState>,
    workspace: bool,
    thread_override: Option<String>,
) {
    let (tid, term) = current_terminal_key(handle, workspace, thread_override.clone());
    let cwd = {
        let (tx, rx) = channel();
        let thread_override = thread_override.clone();
        handle.update(move |s, _tx| {
            let _ = tx.send(terminal_workspace_cwd_for(s, thread_override.as_deref()));
        });
        rx.recv().ok().flatten()
    };
    let Some(cwd) = cwd else {
        handle.update(move |s, _tx| {
            push_error_toast(
                s,
                "Path unavailable",
                "This thread does not have a workspace path to open.",
            );
        });
        return;
    };
    open_terminal_session(client, handle, workspace, tid, term, cwd, false);
}

fn open_terminal_session(
    client: &Arc<Client>,
    handle: &AppHandle<ShellState>,
    workspace: bool,
    tid: String,
    term: String,
    cwd: String,
    navigate: bool,
) {
    let key = ShellState::terminal_storage_key(&tid, &term);
    let initial_size = {
        let (tx, rx) = channel();
        let key_for_read = key.clone();
        handle.update(move |s, _tx| {
            let size = s
                .terminal_emulators
                .get(&key_for_read)
                .and_then(|emulator| emulator.layout_size);
            let _ = tx.send(size);
        });
        rx.recv().ok().flatten()
    };
    let (cols, rows) = initial_size.unwrap_or((
        crate::terminal_emulator::TERMINAL_DEFAULT_COLS,
        crate::terminal_emulator::TERMINAL_DEFAULT_ROWS,
    ));
    let result = client.call(
        "terminal.open",
        json!({
            "threadId": tid,
            "terminalId": term,
            "cwd": cwd,
            "cols": cols,
            "rows": rows,
            "streamOutput": true,
        }),
    );
    if let Some(snap) = result {
        if navigate && snap["status"] != "running" {
            handle.update(|s, _| push_error_toast(s, "Terminal failed to open", "Check the workspace path."));
            return;
        }
        #[cfg(unix)]
        if navigate {
            let data = format!("cd '{}'\r", cwd.replace('\'', "'\\''"));
            let payload = json!({"threadId":tid,"terminalId":term,"data":data,"onlyIfIdle":true});
            if let Err(error) = client.call_result("terminal.write", payload) {
                handle.update(move |s, _| push_error_toast(s, "Cannot open path in terminal", &error));
                return;
            }
        }
        let history = snap
            .get("history")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let output_seq = snap
            .get("outputSeq")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let replay_preamble = snap
            .get("replayPreamble")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let session_cwd = snap
            .get("cwd")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let state_thread = tid.clone();
        let state_terminal = term.clone();
        handle.update(move |s, _tx| {
            let key = ShellState::terminal_storage_key(&state_thread, &state_terminal);
            s.terminal_running.insert(key.clone());
            if !session_cwd.is_empty() {
                s.terminal_cwds.insert(key.clone(), session_cwd.clone());
            }
            if workspace {
                let workspace_state = s.terminal_workspace_mut(&state_thread);
                if navigate {
                    workspace_state.workspace_active_tab = "terminal".into();
                }
                workspace_state.has_session = true;
                workspace_state.terminal_open = true;
                if !workspace_state.terminal_ids.iter().any(|id| id == &state_terminal) {
                    workspace_state.terminal_ids.push(state_terminal.clone());
                }
                workspace_state.active_terminal_id = state_terminal.clone();
            } else {
                s.terminal_active = true;
            }
            crate::persist_terminal_workspaces(s);
            if let Some(emulator) = s.terminal_emulators.get_mut(&key) {
                emulator.sent_backend_size = Some((cols, rows));
                if emulator.pending_backend_size == Some((cols, rows)) {
                    emulator.pending_backend_size = None;
                }
            }
            s.set_terminal_output_with_replay_for(
                &state_thread,
                &state_terminal,
                history.clone(),
                output_seq,
                &replay_preamble,
            );
        });
    } else {
        handle.update(move |s, _tx| {
            push_error_toast(
                s,
                "Terminal failed to open",
                "The backend could not start or reattach the terminal session.",
            );
        });
    }
}

fn open_external_url(url: &str) {
    // upstream shell.openExternal: the sign-in page belongs in the system browser.
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return;
    }
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("cmd")
            .args(["/c", "start", "", url])
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

fn copy_text_to_clipboard(text: &str) {
    if text.is_empty() {
        return;
    }
    #[cfg(target_os = "windows")]
    {
        use std::io::Write;
        if let Ok(mut child) = std::process::Command::new("clip")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            let _ = child.wait();
        }
    }
    #[cfg(target_os = "macos")]
    {
        use std::io::Write;
        if let Ok(mut child) = std::process::Command::new("pbcopy")
            .stdin(std::process::Stdio::piped())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            let _ = child.wait();
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        use std::io::Write;
        if let Ok(mut child) = std::process::Command::new("xclip")
            .args(["-selection", "clipboard"])
            .stdin(std::process::Stdio::piped())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            let _ = child.wait();
        }
    }
}

fn open_provider_sign_in(
    client: &Arc<Client>,
    handle: &AppHandle<ShellState>,
    provider: String,
    instance_id: String,
    label: String,
    attempt: u32,
) {
    // upstream: one attempt owns one login session; a fresh attempt gets a fresh
    // synthetic thread so late output from the retired login never crosses over.
    {
        let (tx, rx) = channel();
        handle.update(move |s, _tx| {
            let existing = s
                .provider_sign_in
                .as_ref()
                .map(|d| (d.thread_id.clone(), d.terminal_id.clone()));
            let _ = tx.send(existing);
        });
        if let Some((thread_id, terminal_id)) = rx.recv().ok().flatten() {
            let _ = client.call_result(
                "terminal.close",
                json!({"threadId": thread_id, "terminalId": terminal_id, "deleteHistory": true}),
            );
        }
    }
    let thread_id = format!("provider-auth-{}", uuid::Uuid::new_v4());
    let terminal_id = "sign-in".to_string();
    {
        let dialog = crate::state::ProviderSignInState {
            provider,
            instance_id: instance_id.clone(),
            label,
            attempt,
            thread_id: thread_id.clone(),
            terminal_id: terminal_id.clone(),
            opening: true,
            ..Default::default()
        };
        handle.update(move |s, _tx| {
            s.provider_sign_in = Some(dialog);
        });
    }
    let cwd = std::env::temp_dir().to_string_lossy().to_string();
    let result = client.call_result(
        "terminal.open",
        json!({
            "threadId": thread_id,
            "terminalId": terminal_id,
            "cwd": cwd,
            "cols": 80,
            "rows": 24,
            "streamOutput": true,
            "providerAuthInstanceId": instance_id,
        }),
    );
    match result {
        Ok(Some(snap)) => {
            let history = snap
                .get("history")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let output_seq = snap
                .get("outputSeq")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let replay_preamble = snap
                .get("replayPreamble")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let state_thread = thread_id.clone();
            let state_terminal = terminal_id.clone();
            handle.update(move |s, _tx| {
                let key = ShellState::terminal_storage_key(&state_thread, &state_terminal);
                s.terminal_running.insert(key.clone());
                if let Some(emulator) = s.terminal_emulators.get_mut(&key) {
                    emulator.sent_backend_size = Some((80, 24));
                    if emulator.pending_backend_size == Some((80, 24)) {
                        emulator.pending_backend_size = None;
                    }
                }
                s.set_terminal_output_with_replay_for(
                    &state_thread,
                    &state_terminal,
                    history.clone(),
                    output_seq,
                    &replay_preamble,
                );
                if let Some(d) = s.provider_sign_in.as_mut() {
                    if d.thread_id == state_thread {
                        d.opening = false;
                        d.started = true;
                    }
                }
            });
        }
        Ok(None) => {
            handle.update(move |s, _tx| {
                if let Some(d) = s.provider_sign_in.as_mut() {
                    d.opening = false;
                    d.failed = true;
                    d.error = "The backend did not answer the sign-in request.".to_string();
                }
            });
        }
        Err(error) => {
            handle.update(move |s, _tx| {
                if let Some(d) = s.provider_sign_in.as_mut() {
                    d.opening = false;
                    d.failed = true;
                    d.error = error;
                }
            });
        }
    }
}

fn close_provider_sign_in(client: &Arc<Client>, handle: &AppHandle<ShellState>) {
    let ids = {
        let (tx, rx) = channel();
        handle.update(move |s, _tx| {
            let ids = s
                .provider_sign_in
                .as_ref()
                .map(|d| (d.thread_id.clone(), d.terminal_id.clone()));
            let _ = tx.send(ids);
        });
        rx.recv().ok().flatten()
    };
    if let Some((thread_id, terminal_id)) = ids {
        let _ = client.call_result(
            "terminal.close",
            json!({"threadId": thread_id, "terminalId": terminal_id, "deleteHistory": true}),
        );
    }
    handle.update(move |s, _tx| {
        if let Some(d) = s.provider_sign_in.take() {
            let key = ShellState::terminal_storage_key(&d.thread_id, &d.terminal_id);
            s.terminal_running.remove(&key);
            s.terminal_activity_running.remove(&key);
            s.terminal_activity_agent.remove(&key);
            s.terminal_cli_kind.remove(&key);
            s.terminal_outputs.remove(&key);
            s.terminal_emulators.remove(&key);
        }
        s.provider_sign_in_code_input = rune::TextEdit::new("");
    });
}

fn retry_provider_sign_in(client: &Arc<Client>, handle: &AppHandle<ShellState>) {
    let current = {
        let (tx, rx) = channel();
        handle.update(move |s, _tx| {
            let current = s.provider_sign_in.as_ref().map(|d| {
                (
                    d.provider.clone(),
                    d.instance_id.clone(),
                    d.label.clone(),
                    d.attempt,
                )
            });
            let _ = tx.send(current);
        });
        rx.recv().ok().flatten()
    };
    if let Some((provider, instance_id, label, attempt)) = current {
        open_provider_sign_in(client, handle, provider, instance_id, label, attempt + 1);
    }
}

fn is_empty_terminal_placeholder(
    s: &ShellState,
    workspace: &crate::state::TerminalWorkspaceState,
    thread_id: &str,
) -> bool {
    workspace.entry_point == "terminal"
        && workspace.terminal_ids.len() <= 1
        && s.messages.is_empty()
        && s
            .threads
            .iter()
            .find(|thread| thread.id == thread_id)
            .map(|thread| {
                thread.title.trim() == "New terminal"
                    && thread.preview.trim().is_empty()
                    && thread.turn_status.trim().is_empty()
            })
            .unwrap_or(true)
}

fn terminal_close(
    client: &Arc<Client>,
    handle: &AppHandle<ShellState>,
    workspace: bool,
    target: Option<(String, String)>,
) {
    let (tid, term) = target.unwrap_or_else(|| current_terminal_key(handle, workspace, None));
    let result = client.call_result(
        "terminal.close",
        json!({
            "threadId": tid,
            "terminalId": term,
            "deleteHistory": true,
        }),
    );
    match result {
        Ok(_) => {
            let state_thread = tid.clone();
            let state_terminal = term.clone();
            let (delete_tx, delete_rx) = channel();
            handle.update(move |s, _tx| {
                let should_delete_placeholder = workspace && {
                    let workspace_state = s.terminal_workspace_for(&state_thread);
                    is_empty_terminal_placeholder(s, &workspace_state, &state_thread)
                };
                let key = ShellState::terminal_storage_key(&state_thread, &state_terminal);
                s.terminal_running.remove(&key);
                s.terminal_activity_running.remove(&key);
                s.terminal_outputs.remove(&key);
                if workspace {
                    let workspace_state = s.terminal_workspace_mut(&state_thread);
                    crate::close_terminal_in_workspace_state(workspace_state, &state_terminal);
                } else {
                    s.terminal_active = false;
                }
                crate::persist_terminal_workspaces(s);
                s.terminal_output_rev = s.terminal_output_rev.wrapping_add(1).max(1);
                let _ = delete_tx.send(should_delete_placeholder);
            });
            if delete_rx.recv().unwrap_or(false) {
                delete_thread(client, handle, tid.clone());
            }
        }
        Err(error) => {
            handle.update(move |s, _tx| {
                push_error_toast(s, "Unable to close terminal", &error);
            });
        }
    }
}

pub(crate) fn parse_billing_status(v: &Value) -> (bool, String, bool, bool, bool, String, Vec<crate::state::BillingPlan>) {
    let available = v.get("available").and_then(Value::as_bool).unwrap_or(false);
    let access = v.get("access").and_then(Value::as_str).unwrap_or("none").to_string();
    let can_checkout = v.get("canCheckout").and_then(Value::as_bool).unwrap_or(false);
    let can_manage = v.get("canManage").and_then(Value::as_bool).unwrap_or(false);
    let cancel_at_period_end = v.get("cancelAtPeriodEnd").and_then(Value::as_bool).unwrap_or(false);
    let valid_until = v.get("validUntil").and_then(Value::as_str).unwrap_or("").to_string();
    let plans = v
        .get("plans")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|p| {
                    let interval = p.get("interval")?.as_str()?.to_string();
                    let amount_minor = p.get("amountMinor")?.as_i64()?;
                    let currency = p.get("currency").and_then(Value::as_str).unwrap_or("USD").to_string();
                    Some(crate::state::BillingPlan { interval, amount_minor, currency })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    (available, access, can_checkout, can_manage, cancel_at_period_end, valid_until, plans)
}

fn fetch_billing_status(client: &Arc<Client>, handle: &AppHandle<ShellState>) {
    handle.update(|s, _tx| {
        s.billing_status = "loading".into();
        s.billing_error.clear();
    });
    match client.call_result("account.billingStatus", json!({})) {
        Ok(Some(v)) => {
            let (available, access, can_checkout, can_manage, cancel_at_period_end, valid_until, plans) =
                parse_billing_status(&v);
            handle.update(move |s, _tx| {
                s.billing_status = "loaded".into();
                s.billing_available = available;
                if access == "granted" && s.billing_access != "granted" && !s.canvas.unlocked_local {
                    send(ShellCommand::CanvasList(s.canvas_library.section));
                }
                s.billing_access = access;
                s.billing_can_checkout = can_checkout;
                s.billing_can_manage = can_manage;
                s.billing_cancel_at_period_end = cancel_at_period_end;
                s.billing_valid_until = valid_until;
                s.billing_plans = plans;
                s.billing_error.clear();
            });
        }
        Ok(None) => {
            handle.update(|s, _tx| {
                s.billing_status = "error".into();
                s.billing_error = "Empty billing response from server".into();
            });
        }
        Err(err) => {
            handle.update(move |s, _tx| {
                s.billing_status = "error".into();
                s.billing_error = err;
            });
        }
    }
}


/// upstream useOnboardingImportScan: scan codex/claude session dirs for importable
/// projects. Runs off the UI thread; the result decides whether the import step
/// appears between agents and tasks.
fn import_scan(client: &Arc<Client>, handle: &AppHandle<ShellState>) {
    handle.update(|s, _tx| {
        s.import_scan = "scanning".to_string();
    });
    let result = client.call_result(
        "orchestration.listProjectImports",
        json!({ "providers": ["codex", "claudeAgent"] }),
    );
    let parsed = result.ok().flatten();
    handle.update(move |s, _tx| {
        let Some(v) = parsed else {
            s.import_scan = "failed".to_string();
            return;
        };
        let mut projects: Vec<(String, String, String, i64, bool)> = Vec::new();
        let cutoff = chrono::Utc::now().timestamp_millis() - 30 * 24 * 3600 * 1000;
        for p in v.get("projects").and_then(|x| x.as_array()).cloned().unwrap_or_default() {
            let key = p.get("key").and_then(|x| x.as_str()).unwrap_or_default().to_string();
            let title = p.get("title").and_then(|x| x.as_str()).unwrap_or_default().to_string();
            let root = p.get("workspaceRoot").and_then(|x| x.as_str()).unwrap_or_default().to_string();
            let threads = p.get("threads").and_then(|x| x.as_array()).cloned().unwrap_or_default();
            let count = threads.len() as i64;
            // upstream recommended: active in the last 30 days and not fully imported
            let newest = threads.iter()
                .filter_map(|t| t.get("updatedAt").and_then(|x| x.as_str()).map(String::from))
                .max()
                .unwrap_or_default();
            let newest_ms = crate::onboarding::parse_iso_ms(&newest);
            let already_all = count > 0 && threads.iter().all(|t| t.get("alreadyImported").and_then(|x| x.as_bool()).unwrap_or(false));
            let recommended = newest_ms >= cutoff && !already_all && count > 0;
            if !key.is_empty() && count > 0 {
                projects.push((key, title, root, count, recommended));
            }
        }
        let mut sources: Vec<(String, String, String, i64, String)> = Vec::new();
        for src in v.get("sources").and_then(|x| x.as_array()).cloned().unwrap_or_default() {
            let id = src.get("providerInstanceId").and_then(|x| x.as_str()).unwrap_or_default().to_string();
            let provider = src.get("provider").and_then(|x| x.as_str()).unwrap_or_default().to_string();
            let label = src.get("accountLabel").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let count = src.get("sessionCount").and_then(|x| x.as_i64()).unwrap_or(0);
            let home = src.get("sourceHome").and_then(|x| x.as_str()).unwrap_or_default().to_string();
            let error = src.get("error").and_then(|x| x.as_str()).unwrap_or_default().to_string();
            if count > 0 || !error.is_empty() {
                let shown = if !label.is_empty() { label.clone() } else if !error.is_empty() { error.clone() } else { home.clone() };
                sources.push((id, provider, shown, count, home));
            }
        }
        s.import_projects = projects;
        s.import_sources = sources;
        s.import_scan = if s.import_projects.is_empty() { "empty".to_string() } else { "found".to_string() };
    });
}

/// upstream importRecent: import the recommended projects thread by thread,
/// then continue. The backend copies one conversation per importProject call;
/// threads whose provider cannot be copied natively fail and are counted.
/// Open the platform-native folder picker used by the ready step and sidebar.
/// The answer is marshalled back into the shell command queue so project creation
/// still goes through the same backend command path on every platform.
pub fn open_project_folder_dialog(tx: &mut rune::Tx) {
    let mut options = rune::FileDialogOptions::new();
    options.title = "Open a project in Synara".to_string();
    tx.open_folder(options, |s: &mut ShellState, result, _tx| {
        if let Ok(Some(path)) = result {
            send(ShellCommand::CreateProjectAtPath(
                path.to_string_lossy().into_owned(), s.active_space_id.clone(),
            ));
        }
    });
}

/// Configure the coordinator only after the project exists. A retry can resume at either step.
fn create_hub(client: &Arc<Client>, handle: &AppHandle<ShellState>, mut request: crate::hubs::HubRequest) {
    let result = (|| -> Result<String, String> {
        if !request.created {
            client.call_result("orchestration.dispatchCommand", request.project.clone())?
                .ok_or("Empty reply while creating the hub.")?;
            request.created = true;
        }
        let overview = client.call_result("projectAgent.configure", request.config.clone())?
            .ok_or("Empty reply while configuring the hub.")?;
        overview.pointer("/config/coordinatorThreadId")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| "The hub coordinator is not ready yet.".into())
    })();
    if request.created {
        refresh_shell_snapshot(client, handle);
    }
    handle.update(move |s, tx| {
        s.hub_form.saving = false;
        match result {
            Ok(thread) => {
                crate::project_menu::close_space_creator(s);
                open_thread(s, thread, tx);
                s.sidebar_mode = "hubs".into();
                crate::hubs::refresh(s, false);
            }
            Err(error) => {
                s.space_creator_error = error;
                s.hub_form.attempt = Some(request);
            }
        }
    });
}

/// Create a project through the orchestration engine, same command bots use.
fn create_project_at_path(client: &Arc<Client>, handle: &AppHandle<ShellState>, path: String, space: Option<String>) {
    let title = std::path::Path::new(&path)
        .file_name().and_then(|v| v.to_str()).filter(|v| !v.is_empty())
        .unwrap_or(path.as_str()).to_string();
    let project_id = format!("proj-{}", uuid_simple());
    let payload = json!({
        "type": "project.create",
        "commandId": format!("shell-open-project:{project_id}"),
        "spaceId": space,
        "projectId": project_id,
        "title": title,
        "workspaceRoot": path,
        "kind": "project",
        "createdAt": now_iso(),
        "isPinned": false,
    });
    let result = client.call_result("orchestration.dispatchCommand", payload);
    handle.update(|s, _tx| match result {
        Ok(Some(_)) => {
            s.status = "project added".into();
        }
        Ok(None) => {
            s.status = "project add failed: empty reply".into();
            push_error_toast(s, "Project not added", "The backend returned an empty reply.");
        }
        Err(error) => {
            s.status = format!("project add failed: {error}");
            push_error_toast(s, "Project not added", &error);
        }
    });
}

fn uuid_simple() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("{:x}", nanos)
}

fn import_run(client: &Arc<Client>, handle: &AppHandle<ShellState>, keys: Vec<String>) {
    handle.update(|s, _tx| {
        s.import_running = true;
    });
    for key in keys {
        let _ = client.call_result(
            "orchestration.importProject",
            json!({ "projectKey": key }),
        );
    }
    handle.update(|s, _tx| {
        s.import_running = false;
        s.import_done = true;
    });
}

/// Full upstream SSO sign-in flow (components/account/SignInDialog.tsx handleSso):
/// begin the attempt, open the provider page in the browser, block on completion,
/// then re-check the authoritative status before surfacing any error.
fn sign_in_sso(client: &Arc<Client>, handle: &AppHandle<ShellState>, provider: String) {
    handle.update(|s, _tx| {
        s.sso_busy = true;
        s.sso_error.clear();
    });
    let outcome: Result<(), String> = (|| {
        let begin = client
            .call_result("account.beginSso", json!({ "provider": provider }))
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "Failed to start sign-in".to_string())?;
        let sso_id = begin.get("ssoId").and_then(Value::as_str).unwrap_or_default().to_string();
        let url = begin.get("authorizeUrl").and_then(Value::as_str).unwrap_or_default().to_string();
        if sso_id.is_empty() || url.is_empty() {
            return Err("Failed to start sign-in".to_string());
        }
        let _ = client.call_result("account.openVerificationUrl", json!({ "url": url }));
        if url.starts_with("https://") || url.starts_with("http://") {
            let _ = std::process::Command::new("open").arg(&url).spawn();
        }
        client
            .call_result("account.completeSso", json!({ "ssoId": sso_id }))
            .map_err(|e| e.to_string())?;
        Ok(())
    })();
    // a slow provider can push the grant past the RPC timeout while the session
    // still lands: the authoritative status decides before any error is shown.
    let status = client
        .call_result("account.status", json!({}))
        .ok()
        .flatten()
        .and_then(|v| v.get("state").and_then(|x| x.as_str()).map(|x| x.to_string()))
        .unwrap_or_default();
    let signed_in = !status.is_empty() && status != "signed-out";
    handle.update(move |s, _tx| {
        s.sso_busy = false;
        if signed_in {
            s.account_state = status.clone();
            s.sso_error.clear();
            // signed in on the account step: upstream swaps in the pair step.
            if s.onboarding_step == 4 {
                s.onboarding_step = 5;
            }
        } else {
            s.sso_error = match &outcome {
                Err(e) if !e.is_empty() => e.clone(),
                _ => "Sign-in did not finish. Try again.".to_string(),
            };
        }
    });
}

fn billing_redirect(client: &Arc<Client>, handle: &AppHandle<ShellState>, tag: &str, payload: Value, ok_msg: &str) {
    handle.update(|s, _tx| {
        s.billing_busy = true;
        s.billing_error.clear();
    });
    match client.call_result(tag, payload) {
        Ok(Some(v)) => {
            let url = v.get("url").and_then(Value::as_str).unwrap_or("").to_string();
            if url.starts_with("https://") || url.starts_with("http://") {
                let _ = std::process::Command::new("open").arg(&url).spawn();
                let msg = ok_msg.to_string();
                handle.update(move |s, _tx| {
                    s.billing_busy = false;
                    s.billing_error.clear();
                    s.toasts.push(crate::state::ToastRow {
                        id: s.toasts.len() as u64 + 1,
                        title: "Synara Alto (Pro)".into(),
                        body: msg,
                        provider_actions: false,
                        ..Default::default()
                    });
                });
            } else {
                handle.update(|s, _tx| {
                    s.billing_busy = false;
                    s.billing_error = "Invalid checkout redirect URL".into();
                });
            }
        }
        Ok(None) => {
            handle.update(|s, _tx| {
                s.billing_busy = false;
                s.billing_error = "No redirect URL returned".into();
            });
        }
        Err(err) => {
            handle.update(move |s, _tx| {
                s.billing_busy = false;
                s.billing_error = err;
            });
        }
    }
}

fn canvas_error(handle: &AppHandle<ShellState>, method: &'static str, error: String) {
    let creation = matches!(method, "canvas.create" | "canvas.createFolder");
    handle.update(move |s, _| {
        if matches!(method, "canvas.update" | "canvas.duplicate") {
            s.canvas_library.updating = false;
            if s.canvas_library.renaming.is_some() {
                s.canvas_library.creating = false;
                s.space_creator_error = error;
                return;
            }
        }
        if method == "canvas.restoreFrames" {
            s.canvas.restore_failed();
        }
        if method == "canvas.changeComments" {
            s.canvas.comment_result(false);
        }
        if method == "canvas.layout" {
            s.canvas.drag_frame_origin = None;
        }
        if creation {
            s.canvas_library.creating = false;
            s.space_creator_error = error;
            return;
        }
        if error.contains("PRO_REQUIRED") && s.canvas.active_work_id == "work-local" {
            s.canvas_library.visible = false;
            s.canvas.status_msg = "Preview".into();
        } else {
            s.canvas.status_msg = "Sync failed".into();
            push_error_toast(s, "Canvas sync failed", &error);
        }
    });
}

fn canvas_list(client: &Client, handle: &AppHandle<ShellState>, section: crate::canvas_library::Section) {
    let archived = section == crate::canvas_library::Section::Archive;
    match client.call_result("canvas.list", json!({"includeArchived": archived, "includePreviews": true})) {
        Ok(Some(v)) => {
            handle.update(move |s, _| {
                if s.canvas_library.section == section {
                    s.canvas_library.load(&v);
                    if s.canvas.active_work_id == "work-local" {
                        s.canvas_library.visible = true;
                    }
                }
            });
        }
        Err(error) => canvas_error(handle, "canvas.list", error),
        Ok(None) => canvas_error(handle, "canvas.list", "Missing canvas library.".into()),
    }
}

enum CanvasCreated {
    Frame(String),
    Layer(String, String),
    Edited(String),
}

fn canvas_get(client: &Client, handle: &AppHandle<ShellState>, id: String, open: bool, created: Option<CanvasCreated>) {
    match client.call_result("canvas.get", json!({ "id": id })) {
        Ok(Some(v)) => handle.update(move |s, tx| {
            if !open && (s.canvas_library.visible || s.canvas.active_work_id != id) {
                return;
            }
            let edited = match &created {
                Some(CanvasCreated::Frame(id) | CanvasCreated::Layer(id, _) | CanvasCreated::Edited(id)) => Some(id.as_str()),
                None => None,
            };
            if !s.canvas.load_edit(&v, edited.as_slice()) {
                push_error_toast(s, "Canvas sync failed", "Invalid document.");
                return;
            }
            if open {
                s.canvas_library.visible = false;
                s.canvas.status_msg.clear();
                if !s.canvas.read_only {
                    canvas_chat::restore(s);
                }
            }
            let (frame, layer) = match created {
                Some(CanvasCreated::Frame(frame)) => (frame, None),
                Some(CanvasCreated::Layer(frame, layer)) => (frame, Some(layer)),
                None | Some(CanvasCreated::Edited(_)) => return,
            };
            s.canvas.select_created(frame, layer, tx);
        }),
        Err(error) => canvas_error(handle, "canvas.get", error),
        Ok(None) => canvas_error(handle, "canvas.get", "Missing canvas document.".into()),
    }
}

pub(crate) fn canvas_write(client: &Client, handle: &AppHandle<ShellState>, method: &'static str, payload: Value) {
    let work_id = payload["workId"].as_str().unwrap_or_default().to_owned();
    let target = payload["frameId"].as_str().map(str::to_owned);
    let page_op = payload.pointer("/operations/0").cloned().unwrap_or_default();
    let comment_page = payload["pageId"].as_str().map(str::to_owned);
    let archived = payload["archived"].as_bool();
    let resource_id = payload["id"].as_str().map(str::to_owned);
    let layout_ids: Vec<_> = payload["frames"].as_array().into_iter().flatten()
        .filter_map(|frame| frame["id"].as_str().map(str::to_owned)).collect();
    match client.call_result(method, payload) {
        Ok(Some(v)) if method == "canvas.editLayers" => {
            let created = target.map(|frame| match v.pointer("/createdNodeIds/0").and_then(Value::as_str) {
                Some(layer) => CanvasCreated::Layer(frame, layer.into()),
                None => CanvasCreated::Edited(frame),
            });
            canvas_get(client, handle, work_id, false, created);
        }
        Ok(Some(v)) if method == "canvas.putFrame" => {
            let frame = v.pointer("/frame/id").and_then(Value::as_str).map(|id| CanvasCreated::Frame(id.into()));
            canvas_get(client, handle, work_id, false, frame);
        }
        Ok(Some(v)) => handle.update(move |s, _| {
            if matches!(method, "canvas.update" | "canvas.duplicate") {
                s.canvas_library.updating = false;
                let editor = crate::design_canvas::chrome::editor_visible(s)
                    && resource_id.as_deref() == Some(&s.canvas.active_work_id);
                if editor && method == "canvas.duplicate" {
                    if let Some(id) = v["work"]["id"].as_str() {
                        send(ShellCommand::CanvasOpen(id.into()));
                    }
                } else if editor && v["work"]["id"] == s.canvas.active_work_id {
                    s.canvas.load_document(&v);
                    if let Some(archived) = archived {
                        s.canvas.read_only = archived;
                        if !archived {
                            canvas_chat::restore(s);
                        }
                    }
                    s.canvas.status_msg = "Saved".into();
                }
                if s.canvas_library.renaming.is_some() && s.canvas_library.renaming == resource_id {
                    s.canvas_library.creating = false;
                    crate::close_space_creator(s);
                }
                if let Some(archive) = archived {
                    let entry = v.get("folder").unwrap_or(&v["work"]);
                    if let Some(target) = entry["id"].as_str() {
                        s.toasts.retain(|t| t.action_canvas_id.as_deref() != Some(target));
                        if archive {
                            s.toasts.push(crate::state::ToastRow {
                                id: s.toasts.iter().map(|t| t.id).max().unwrap_or(0) + 1,
                                title: format!("Archived {}", entry["title"].as_str().unwrap_or_default()),
                                action_label: "Undo".into(),
                                action_canvas_id: Some(target.into()),
                                ..Default::default()
                            });
                        }
                    }
                }
                send(ShellCommand::CanvasList(s.canvas_library.section));
                return;
            }
            if method == "canvas.createFolder" {
                s.canvas_library.creating = false;
                crate::close_space_creator(s);
                send(ShellCommand::CanvasList(s.canvas_library.section));
                return;
            }
            if method == "canvas.create" {
                s.canvas_library.creating = false;
            } else if s.canvas.active_work_id != work_id {
                return;
            }
            if method == "canvas.restoreFrames" {
                s.canvas.restored(&v);
                return;
            }
            let old_index=s.canvas.active_page_idx;
            let old_page=s.canvas.active_page().map(|p|p.id.clone());
            let edited: Vec<_> = layout_ids.iter().map(String::as_str).collect();
            if !s.canvas.load_edit(&v, &edited) {
                s.canvas.drag_frame_origin = None;
                push_error_toast(s, "Canvas sync failed", "Invalid document.");
                return;
            }
            if method == "canvas.create" {
                crate::close_space_creator(s);
                s.canvas_library.visible = false;
                s.canvas_library.search = Default::default();
            }
            if method == "canvas.changePages" && page_op["type"]=="add" {
                s.canvas.select_page(s.canvas.pages.len() - 1);
                s.canvas.clear_selection();
            } else if method=="canvas.changePages" && page_op["type"]=="delete"
                && old_page.as_deref()==page_op["id"].as_str(){
                s.canvas.select_page(old_index.min(s.canvas.pages.len()-1));
            }
            if method == "canvas.changeComments" && comment_page==old_page {
                s.canvas.comment_result(true);
            }
            s.canvas.status_msg = "Saved".into();
        }),
        Err(error) if matches!(method, "canvas.layout" | "canvas.restoreFrames") => {
            canvas_error(handle, method, error);
            canvas_get(client, handle, work_id, false, None);
        }
        Err(error) => canvas_error(handle, method, error),
        Ok(None) => canvas_error(handle, method, "Missing save confirmation.".into()),
    }
}

fn export_targets(handle: AppHandle<ShellState>, job: crate::design_canvas::export::Job) {
    std::thread::spawn(move || {
        let result = job.save();
        handle.update(move |s, _| {
            s.canvas.exporting = false;
            match result {
                Ok(message) => {
                    s.canvas.status_msg = message.clone();
                    s.toasts.push(crate::state::ToastRow {
                        id: s.toasts.iter().map(|t|t.id).max().unwrap_or_default() + 1,
                        title: "Synara Design".into(),
                        body: message,
                        ..Default::default()
                    });
                }
                Err(error) => {
                    s.canvas.status_msg = "Export failed".into();
                    push_error_toast(s, "Export failed", &error);
                }
            }
        });
    });
}

pub fn extract_html_title_and_text(html: &str) -> (String, String) {
    let lower = html.to_ascii_lowercase();
    let title = if let (Some(a), Some(b)) = (lower.find("<title>"), lower.find("</title>")) {
        if a + 7 < b {
            html[a + 7..b].trim().to_string()
        } else {
            String::new()
        }
    } else {
        String::new()
    };
    let mut text_out = String::with_capacity(html.len().min(4096));
    let mut in_tag = false;
    let mut last_ws = true;
    for ch in html.chars() {
        if text_out.len() >= 4000 {
            break;
        }
        match ch {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                if !last_ws {
                    text_out.push(' ');
                    last_ws = true;
                }
            }
            c if !in_tag => {
                if c.is_whitespace() {
                    if !last_ws {
                        text_out.push(' ');
                        last_ws = true;
                    }
                } else {
                    text_out.push(c);
                    last_ws = false;
                }
            }
            _ => {}
        }
    }
    (title, text_out.trim().to_string())
}

fn cdp_runtime() -> &'static tokio::runtime::Runtime {
    static RT: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("browserhost tokio runtime")
    })
}

fn decode_cdp_png_to_pixels(b64: &str) -> Option<rune::Pixels> {
    use base64::Engine as _;
    let bytes = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    let img = image::load_from_memory_with_format(&bytes, image::ImageFormat::Png).ok()?.to_rgba8();
    let (w, h) = img.dimensions();
    Some(rune::Pixels::from_rgba(w, h, img.into_raw()))
}

fn browser_thread_id(handle: &AppHandle<ShellState>) -> String {
    let (tx_tid, rx_tid) = channel();
    handle.update(move |s, _tx| {
        let _ = tx_tid.send(s.selected_thread.clone().unwrap_or_else(|| "default".into()));
    });
    rx_tid.recv().unwrap_or_else(|_| "default".into())
}

fn decode_browser_shot(shot: Option<&Value>) -> Option<rune::Pixels> {
    shot.and_then(|v| {
        v.get("data")
            .or_else(|| v.get("base64"))
            .or_else(|| v.pointer("/image/data"))
            .and_then(|s| s.as_str())
    })
    .and_then(decode_cdp_png_to_pixels)
}

fn browser_input(handle: &AppHandle<ShellState>, action: &'static str, args: Value) {
    if !browserhost_rs::cdp::cdp_available() {
        handle.update(|s, _tx| {
            s.browser_status = "Interactive browser unavailable: Chrome was not found".into();
        });
        return;
    }
    let thread_id = browser_thread_id(handle);
    let rt = cdp_runtime();
    let result = rt.block_on(async move {
        browserhost_rs::cdp::call_cdp_tool(action, &args, Some(&thread_id)).await?;
        tokio::time::sleep(Duration::from_millis(160)).await;
        let meta = browserhost_rs::cdp::call_cdp_tool(
            "browser_snapshot",
            &json!({ "backend": "ego-lite" }),
            Some(&thread_id),
        )
        .await?;
        let shot = browserhost_rs::cdp::call_cdp_tool(
            "browser_screenshot",
            &json!({ "backend": "ego-lite" }),
            Some(&thread_id),
        )
        .await
        .ok();
        let pixels = decode_browser_shot(shot.as_ref());
        Ok::<(Value, Option<rune::Pixels>), String>((meta, pixels))
    });
    match result {
        Ok((meta, pixels)) => {
            let title = meta.get("title").and_then(Value::as_str).unwrap_or("").to_string();
            let url = meta.get("url").and_then(Value::as_str).unwrap_or("").to_string();
            handle.update(move |s, _tx| {
                if !url.is_empty() && url != s.browser_current_url {
                    if s.browser_history_idx + 1 < s.browser_history.len() {
                        s.browser_history.truncate(s.browser_history_idx + 1);
                    }
                    if s.browser_history.last().map(String::as_str) != Some(url.as_str()) {
                        s.browser_history.push(url.clone());
                        s.browser_history_idx = s.browser_history.len().saturating_sub(1);
                    }
                    s.browser_current_url = url.clone();
                    s.browser_url_input = rune::TextEdit::new(url);
                }
                if !title.is_empty() {
                    s.browser_title = title;
                }
                s.browser_status = "Ego Lite · interactive".into();
                if let Some(frame) = pixels {
                    s.browser_frame = Some(frame);
                }
            });
        }
        Err(err) => {
            handle.update(move |s, _tx| {
                s.browser_status = format!("Interactive input failed: {err}");
            });
        }
    }
}

fn browser_navigate(handle: &AppHandle<ShellState>, url: String) {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return;
    }
    let thread_id = browser_thread_id(handle);

    // Exposed dock/sidebar browser always uses Ego Lite (visible Chrome CDP);
    // Obscura is reserved for headless agent automation; WKWebView/HTTP is automatic fallback.
    if browserhost_rs::cdp::cdp_available() {
        let rt = cdp_runtime();
        let u = url.clone();
        let tid = thread_id.clone();
        let cdp_res = rt.block_on(async move {
            let opened = browserhost_rs::cdp::call_cdp_tool(
                "browser_open",
                &json!({ "url": u, "backend": "ego-lite" }),
                Some(&tid),
            )
            .await?;
            let title = opened
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let shot = browserhost_rs::cdp::call_cdp_tool(
                "browser_screenshot",
                &json!({ "backend": "ego-lite" }),
                Some(&tid),
            )
            .await
            .ok();
            let pixels = shot
                .as_ref()
                .and_then(|v| {
                    v.get("data")
                        .or_else(|| v.get("base64"))
                        .or_else(|| v.pointer("/image/data"))
                        .and_then(|s| s.as_str())
                })
                .and_then(decode_cdp_png_to_pixels);
            Ok::<(String, Option<rune::Pixels>), String>((title, pixels))
        });
        match cdp_res {
            Ok((title, pixels)) => {
                let preview = format!("Live Ego Lite browser session at {url}");
                handle.update(move |s, _tx| {
                    s.browser_title = if title.is_empty() { url.clone() } else { title };
                    s.browser_status = "Ego Lite · connected".into();
                    s.browser_preview_text = preview;
                    s.browser_frame = pixels;
                });
                return;
            }
            Err(err) => {
                let fallback_note = format!("Ego Lite unavailable ({err}); falling back to WKWebView preview.");
                handle.update(move |s, _tx| {
                    s.browser_status = fallback_note;
                    s.browser_frame = None;
                });
            }
        }
    }

    let agent = ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(5))
        .build();
    match agent.get(&url).call() {
        Ok(resp) => {
            let status = resp.status();
            let body = resp.into_string().unwrap_or_default();
            let kb = (body.len() as f64 / 1024.0).max(0.1);
            let (title, preview) = extract_html_title_and_text(&body);
            handle.update(move |s, _tx| {
                s.browser_title = title;
                s.browser_status = format!("{status} OK · {kb:.1} KB");
                s.browser_preview_text = preview;
                s.browser_frame = None;
            });
        }
        Err(err) => {
            let msg = format!("Connection error: {err}");
            handle.update(move |s, _tx| {
                s.browser_title = String::new();
                s.browser_status = "Error".into();
                s.browser_preview_text = msg;
                s.browser_frame = None;
            });
        }
    }
}

/// Parse `server.listProviderUsage` into `(title, value_pct, reset_detail)` for the Inbox quota card.
pub fn parse_provider_quota_tile(v: &Value) -> Option<(String, String, String)> {
    let arr = v.as_array()?;
    let pick = arr
        .iter()
        .find(|e| e.get("provider").and_then(|x| x.as_str()) == Some("devin"))
        .or_else(|| {
            arr.iter().find(|e| {
                e.get("limits")
                    .and_then(|l| l.as_array())
                    .map(|a| !a.is_empty())
                    .unwrap_or(false)
            })
        })?;
    let provider = pick.get("provider").and_then(|x| x.as_str()).unwrap_or("Devin");
    let display_prov = match provider {
        "devin" => "Devin",
        "claudeAgent" | "claude" => "Claude",
        "codex" => "Codex",
        "cursor" => "Cursor",
        "antigravity" => "Antigravity",
        other => other,
    };
    let limit = pick.get("limits")?.as_array()?.first()?;
    let window = limit.get("label").or_else(|| limit.get("window")).and_then(|x| x.as_str()).unwrap_or("weekly");
    let rem = limit
        .get("remainingPercent")
        .and_then(|x| x.as_f64())
        .or_else(|| {
            limit
                .get("usedPercent")
                .and_then(|x| x.as_f64())
                .map(|u| (100.0 - u).clamp(0.0, 100.0))
        })?;
    let pct = format!("{}%", rem.round().clamp(0.0, 100.0) as i64);
    let reset = limit
        .get("resetsAt")
        .and_then(|x| x.as_str())
        .and_then(|iso| next_run_label(Some(iso)).map(|d| format!("Resets {d}")))
        .unwrap_or_else(|| "Live quota".into());
    Some((format!("Left on {display_prov}, {window}"), pct, reset))
}

fn fetch_profile(client: &Arc<Client>, handle: &AppHandle<ShellState>) {
    let offset = chrono::Local::now().offset().local_minus_utc() / 60;
    let args = json!({"utcOffsetMinutes": offset});
    let stats = client.call("stats.getProfileStats", args.clone()).unwrap_or_default();
    let failed = stats.is_null();
    handle.update(move |s, _| {
        s.profile_stats = stats.clone();
        s.profile_tokens = Value::Null;
        if failed {
            s.profile_loading = false;
        }
    });
    if !failed {
        let tokens = client.call("stats.getProfileTokenStats", args).unwrap_or_default();
        handle.update(move |s, _| {
            s.profile_tokens = tokens.clone();
            s.profile_loading = false;
        });
    }
}

fn fetch_provider_usage(client: &Arc<Client>, handle: &AppHandle<ShellState>, generation: u64) {
    let result = client.call_result("server.listProviderUsage", json!({}));
    handle.update(move |s, _tx| {
        if s.rail_usage.generation != generation { return; }
        s.rail_usage.loading = false;
        s.rail_usage.failed = !matches!(result, Ok(Some(_)));
        if let Ok(Some(v)) = result {
            let (title, value, detail) = parse_provider_quota_tile(&v).unwrap_or_default();
            s.quota_title = title;
            s.rail_usage.snapshots = v;
            s.quota_value = value;
            s.quota_detail = detail;
        }
    });
}

fn mod_ui_context(handle: &AppHandle<ShellState>) -> Value {
    let (tx, rx) = channel();
    handle.update(move |s, _tx| {
        let _ = tx.send(current_mod_context(s));
    });
    rx.recv().unwrap_or_else(|_| json!({}))
}

fn current_mod_context(s: &ShellState) -> Value {
    let msg_count = s.messages.len();
    json!({
        "threadId": s.selected_thread,
        "model": s.model_slug,
        "messageCount": msg_count,
        "usedTokens": (msg_count as u64).saturating_mul(650),
        "maxTokens": 200_000,
    })
}

fn parse_mod_list(v: &Value) -> Vec<crate::mods_ui::ShellModItem> {
    let Some(arr) = v.get("mods").and_then(|x| x.as_array()) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            let m = item.get("manifest")?;
            let id = m.get("id")?.as_str()?.to_string();
            let name = m.get("name")?.as_str()?.to_string();
            let version = m.get("version").and_then(|x| x.as_str()).unwrap_or("0.1.0").to_string();
            let description = m.get("description").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let author = m.get("author").and_then(|x| x.as_str()).unwrap_or("Local").to_string();
            let builtin = m.get("builtin").and_then(|x| x.as_bool()).unwrap_or(false);
            let enabled = item.get("enabled").and_then(|x| x.as_bool()).unwrap_or(false);
            let needs_reapproval = item.get("needsReapproval").and_then(|x| x.as_bool()).unwrap_or(false);
            let capabilities = m
                .get("capabilities")
                .and_then(|x| x.as_array())
                .map(|a| a.iter().filter_map(|c| c.as_str().map(str::to_string)).collect())
                .unwrap_or_default();
            let commands = m
                .get("commands")
                .and_then(|x| x.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|c| {
                            Some(crate::mods_ui::ShellModCommand {
                                name: c.get("name")?.as_str()?.to_string(),
                                description: c
                                    .get("description")
                                    .and_then(|x| x.as_str())
                                    .unwrap_or("")
                                    .to_string(),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            Some(crate::mods_ui::ShellModItem {
                id,
                name,
                version,
                description,
                author,
                builtin,
                enabled,
                needs_reapproval,
                capabilities,
                commands,
            })
        })
        .collect()
}

fn parse_mod_slots(v: &Value) -> Vec<crate::mods_ui::ShellSlotRender> {
    v.get("slots")
        .cloned()
        .and_then(|arr| serde_json::from_value(arr).ok())
        .unwrap_or_default()
}

fn mods_refresh(client: &Arc<Client>, handle: &AppHandle<ShellState>) {
    let ctx = mod_ui_context(handle);
    let mods = client
        .call_result("mods.list", json!({}))
        .ok()
        .flatten()
        .map(|v| parse_mod_list(&v));
    let slots = client
        .call_result("mods.evaluateUi", ctx)
        .ok()
        .flatten()
        .map(|v| parse_mod_slots(&v));
    handle.update(move |s, _tx| {
        if let Some(list) = mods {
            if !list.is_empty() {
                s.mods = list;
            }
        }
        if let Some(sl) = slots {
            s.mod_slots = sl;
        }
    });
}

fn mods_set_enabled(
    client: &Arc<Client>,
    handle: &AppHandle<ShellState>,
    mod_id: &str,
    enabled: bool,
    approved_capabilities: Vec<String>,
) {
    let _ = client.call_result(
        "mods.setEnabled",
        json!({
            "modId": mod_id,
            "enabled": enabled,
            "approvedCapabilities": approved_capabilities,
        }),
    );
    mods_refresh(client, handle);
}

fn mods_dispatch_action(
    client: &Arc<Client>,
    handle: &AppHandle<ShellState>,
    mod_id: &str,
    action_id: &str,
    payload: Value,
) {
    if let Ok(Some(res)) = client.call_result(
        "mods.dispatchAction",
        json!({
            "modId": mod_id,
            "actionId": action_id,
            "payload": payload,
        }),
    ) {
        if let Some(msg) = res.get("message").and_then(|x| x.as_str()).map(str::to_string) {
            let title = format!("Mod · {mod_id}");
            handle.update(move |s, _tx| {
                s.toasts.push(crate::state::ToastRow {
                    id: s.toasts.len() as u64 + 1,
                    title,
                    body: msg,
                    provider_actions: false,
                    ..Default::default()
                });
            });
        }
    }
    mods_refresh(client, handle);
}

fn mods_run_slash(
    client: &Arc<Client>,
    handle: &AppHandle<ShellState>,
    command: &str,
    args: &str,
    ctx: Value,
) -> bool {
    if let Ok(Some(res)) = client.call_result(
        "mods.runSlash",
        json!({
            "command": command,
            "args": args,
            "context": ctx,
        }),
    ) {
        if res.get("handled").and_then(|x| x.as_bool()).unwrap_or(false) {
            if let Some(msg) = res.get("message").and_then(|x| x.as_str()).map(str::to_string) {
                let title = format!("/{command}");
                handle.update(move |s, _tx| {
                    s.toasts.push(crate::state::ToastRow {
                        id: s.toasts.len() as u64 + 1,
                        title,
                        body: msg,
                        provider_actions: false,
                        ..Default::default()
                    });
                });
            }
            mods_refresh(client, handle);
            return true;
        }
    }
    false
}

// upstream sort-aware rendering hooks: expose the ISO helpers to the view layer.
pub(crate) fn parse_iso_seconds_pub(iso: &str) -> Option<i64> {
    parse_iso_seconds(iso)
}

pub(crate) fn relative_time_pub(iso: &str) -> String {
    relative_time(iso)
}


/// Onboarding pairing flow, ported from upstream useDevicePairing: withdraw any live
/// code, ask the backend for a fresh single-use code (hosts.remoteAccess create-code),
/// render its synara://connect QR link, then poll the host state until the iPhone
/// joins, the code is spent, or the user leaves the step.
fn pair_flow(client: &Arc<Client>, handle: &AppHandle<ShellState>, cancel_first: bool) {
    let client = Arc::clone(client);
    let handle = handle.clone();
    std::thread::spawn(move || {
        // state read-back rides an Arc cell: update closures are 'static and run on the
        // UI thread moments later, long before the 2.5s poll cadence below needs them.
        let prior_cell = Arc::new(Mutex::new(String::new()));
        let prior_writer = Arc::clone(&prior_cell);
        handle.update(move |s, _tx| {
            s.pair_status = "creating".to_string();
            s.pair_error = String::new();
            s.pair_joined_names = String::new();
            s.pair_qr = None;
            if let Ok(mut cell) = prior_writer.lock() {
                *cell = s.pair_invite_id.clone();
            }
        });
        // give the UI thread a beat to drain the update before reading the cell.
        std::thread::sleep(std::time::Duration::from_millis(80));
        let prior_invite = prior_cell.lock().map(|c| c.clone()).unwrap_or_default();
        if cancel_first && !prior_invite.is_empty() {
            let _ = client.call_result(
                "hosts.remoteAccess",
                json!({"request": {"operation": "cancel-invitation", "inviteId": prior_invite}}),
            );
        }
        let result = client.call_result(
            "hosts.remoteAccess",
            json!({"request": {"operation": "create-code"}}),
        );
        let value = match result {
            Ok(Some(v)) => v,
            Ok(None) => {
                handle.update(|s, _tx| {
                    s.pair_status = "error".to_string();
                    s.pair_error = "Could not create a pairing code.".to_string();
                });
                return;
            }
            Err(e) => {
                let msg = format!("Could not create a pairing code. {e}");
                handle.update(move |s, _tx| {
                    s.pair_status = "error".to_string();
                    s.pair_error = msg.clone();
                });
                return;
            }
        };
        if value.get("kind").and_then(|k| k.as_str()) != Some("pairing-code") {
            handle.update(|s, _tx| {
                s.pair_status = "error".to_string();
                s.pair_error = "Could not create a pairing code.".to_string();
            });
            return;
        }
        let code = value.get("code").and_then(|c| c.as_str()).unwrap_or_default().to_string();
        let invite_id = value.get("inviteId").and_then(|c| c.as_str()).unwrap_or_default().to_string();
        let expires_at = value.get("expiresAt").and_then(|c| c.as_str()).unwrap_or_default().to_string();
        let fingerprint = value.get("rootFingerprint").and_then(|c| c.as_str()).unwrap_or_default().to_string();
        let expires_ms = chrono::DateTime::parse_from_rfc3339(&expires_at)
            .map(|d| d.timestamp_millis())
            .unwrap_or(0);

        // synara://connect#v=1&account=…&code=…&fingerprint=…&expires=…
        // (upstream remotePairingLink; the QR falls back to the short code without an authority).
        let authority = client
            .call_result("account.status", serde_json::Value::Null)
            .ok()
            .flatten()
            .and_then(|st| st.get("accountAuthority").and_then(|a| a.as_str()).map(|s| s.to_string()))
            .unwrap_or_default();
        let qr_link = if authority.starts_with("https://") {
            let origin = authority.trim_end_matches("/api/v1").trim_end_matches('/');
            Some(format!(
                "synara://connect#v=1&account={}&code={}&fingerprint={}&expires={}",
                urlencoding::encode(origin),
                urlencoding::encode(&code),
                urlencoding::encode(&fingerprint),
                urlencoding::encode(&expires_at),
            ))
        } else {
            None
        };
        let qr = qr_link.as_deref().and_then(crate::onboarding::qr_pixels);
        handle.update(move |s, _tx| {
            s.pair_status = "ready".to_string();
            s.pair_code = code.clone();
            s.pair_invite_id = invite_id.clone();
            s.pair_expires_ms = expires_ms;
            s.pair_qr = qr;
        });

        // Poll the host state until the phone joins or the code is spent.
        // the thread created this code itself, so it already knows the invite id.
        let invite_watch = {
            let cell = Arc::new(Mutex::new(String::new()));
            let writer = Arc::clone(&cell);
            handle.update(move |s, _tx| {
                if let Ok(mut w) = writer.lock() {
                    *w = s.pair_invite_id.clone();
                }
            });
            std::thread::sleep(std::time::Duration::from_millis(80));
            cell.lock().map(|c| c.clone()).unwrap_or_default()
        };
        for _ in 0..300 {
            std::thread::sleep(std::time::Duration::from_millis(2500));
            let watch_cell = Arc::new(Mutex::new(false));
            let watch_writer = Arc::clone(&watch_cell);
            handle.update(move |s, _tx| {
                if let Ok(mut w) = watch_writer.lock() {
                    *w = s.onboarding_step == 5
                        && matches!(s.pair_status.as_str(), "ready" | "creating");
                }
            });
            std::thread::sleep(std::time::Duration::from_millis(30));
            let keep_watching = watch_cell.lock().map(|w| *w).unwrap_or(false);
            if !keep_watching {
                return;
            }
            let state = client.call_result(
                "hosts.remoteAccess",
                json!({"request": {"operation": "list"}}),
            );
            let Ok(Some(state)) = state else { continue };
            let now_ms = chrono::Utc::now().timestamp_millis();
            if let Some(invites) = state.get("invitations").and_then(|i| i.as_array()) {
                if let Some(inv) = invites.iter().find(|i| {
                    i.get("inviteId").and_then(|x| x.as_str()) == Some(invite_watch.as_str())
                }) {
                    let spent = inv.get("revoked").and_then(|r| r.as_bool()).unwrap_or(false)
                        || inv.get("approved").and_then(|r| r.as_bool()).unwrap_or(false)
                        || inv.get("pendingDevice").map(|p| !p.is_null()).unwrap_or(false);
                    let expired = inv
                        .get("expiresAt")
                        .and_then(|e| e.as_str())
                        .and_then(|e| chrono::DateTime::parse_from_rfc3339(e).ok())
                        .map(|e| e.timestamp_millis() <= now_ms)
                        .unwrap_or(false);
                    if spent || expired {
                        handle.update(move |s, _tx| {
                            if s.pair_status == "ready" {
                                s.pair_status = if spent { "used" } else { "expired" }.to_string();
                            }
                        });
                    }
                }
            }
            if let Some(devices) = state.get("devices").and_then(|d| d.as_array()) {
                let names: Vec<String> = devices
                    .iter()
                    .filter(|d| {
                        d.get("approvedAt")
                            .and_then(|a| a.as_str())
                            .and_then(|a| chrono::DateTime::parse_from_rfc3339(a).ok())
                            .map(|a| now_ms - a.timestamp_millis() < 120_000)
                            .unwrap_or(false)
                    })
                    .map(|d| {
                        d.get("label").and_then(|l| l.as_str()).unwrap_or("iPhone").to_string()
                    })
                    .collect();
                if !names.is_empty() {
                    let joined = names.join(", ");
                    handle.update(move |s, _tx| {
                        s.pair_status = "joined".to_string();
                        s.pair_joined_names = joined.clone();
                    });
                    return;
                }
            }
        }
    });
}

#[cfg(test)]
mod terminal_workspace_tests {
    use super::*;

    #[test]
    fn workspace_root_containment_matches_upstream() {
        assert!(workspace_root_within("/Users/dev/app", "/Users/dev/app"));
        assert!(workspace_root_within("/Users/dev/app/apps/web/", "/Users/dev/app/"));
        assert!(!workspace_root_within("/Users/dev/app-extra", "/Users/dev/app"));
        assert!(!workspace_root_within("/Users/dev", "/Users/dev/app"));
        assert!(!workspace_root_within("", "/Users/dev/app"));
        assert!(!workspace_root_within("/Users/dev/app", ""));

        assert_eq!(normalize_workspace_root_for_comparison("C:\\"), "c:/");
        assert_eq!(normalize_workspace_root_for_comparison("C:"), "c:");
        assert_ne!(
            normalize_workspace_root_for_comparison("C:"),
            normalize_workspace_root_for_comparison("C:\\"),
        );
        assert!(workspace_root_within("C:\\repo", "C:\\"));
    }

    #[test]
    fn thread_workspace_cwd_matches_upstream_environment_rules() {
        assert_eq!(
            resolve_thread_workspace_cwd("/repo", "local", "", "").as_deref(),
            Some("/repo"),
        );
        assert_eq!(
            resolve_thread_workspace_cwd("/repo", "worktree", "", ""),
            None,
        );
        assert_eq!(
            resolve_thread_workspace_cwd("/repo", "worktree", "/repo/.worktrees/feature-a", "")
                .as_deref(),
            Some("/repo/.worktrees/feature-a"),
        );
        assert_eq!(
            resolve_thread_workspace_cwd(
                "/repo/apps/api",
                "worktree",
                "/worktrees/feature-a",
                "/worktrees/feature-a/apps/api/src",
            )
            .as_deref(),
            Some("/worktrees/feature-a/apps/api/src"),
        );
        assert_eq!(
            resolve_thread_workspace_cwd(
                "",
                "worktree",
                "C:\\worktrees\\feature-a",
                "C:\\worktrees\\feature-a\\apps\\api",
            )
            .as_deref(),
            Some("C:\\worktrees\\feature-a\\apps\\api"),
        );
    }

    #[test]
    fn thread_workspace_cwd_rejects_stale_or_escaping_imported_cwd() {
        for working in [
            "/repo/apps/api",
            "/worktrees/feature-ab/apps/api",
            "/worktrees/feature-a/../other",
        ] {
            assert_eq!(
                resolve_thread_workspace_cwd("", "worktree", "/worktrees/feature-a", working)
                    .as_deref(),
                Some("/worktrees/feature-a"),
                "working directory {working} must not escape the materialized worktree",
            );
        }
        assert_eq!(
            resolve_thread_workspace_cwd("", "worktree", "", "/previous/worktree/apps/api"),
            None,
        );
    }

    #[test]
    fn selected_thread_workspace_cwd_uses_project_root_and_thread_fields() {
        let mut state = crate::state::ShellState::default();
        state.projects.push(crate::state::ProjectRow {
            id: "project-1".to_string(),
            root: "C:/repo".to_string(),
            ..Default::default()
        });
        state.threads.push(crate::state::ThreadRow {
            id: "thread-1".to_string(),
            project_id: "project-1".to_string(),
            env_mode: "worktree".to_string(),
            worktree_path: "C:/worktrees/feature".to_string(),
            working_directory: "C:/worktrees/feature/apps/api".to_string(),
            ..Default::default()
        });
        state.selected_thread = Some("thread-1".to_string());

        assert_eq!(
            selected_thread_workspace_cwd(&state).as_deref(),
            Some("C:/worktrees/feature/apps/api"),
        );
    }

    #[test]
    fn pending_selected_worktree_does_not_fall_back_to_project_root() {
        let mut state = crate::state::ShellState::default();
        state.projects.push(crate::state::ProjectRow {
            id: "project-1".to_string(),
            root: "C:/repo".to_string(),
            ..Default::default()
        });
        state.threads.push(crate::state::ThreadRow {
            id: "thread-1".to_string(),
            project_id: "project-1".to_string(),
            env_mode: "worktree".to_string(),
            ..Default::default()
        });
        state.selected_thread = Some("thread-1".to_string());

        assert_eq!(terminal_workspace_cwd_for(&state, None), None);
    }

    #[test]
    fn unselected_terminal_falls_back_to_first_project_root() {
        let mut state = crate::state::ShellState::default();
        state.projects.push(crate::state::ProjectRow {
            id: "project-1".to_string(),
            root: "C:/repo".to_string(),
            ..Default::default()
        });

        assert_eq!(terminal_workspace_cwd_for(&state, None).as_deref(), Some("C:/repo"));
    }

    #[test]
    fn materialized_worktree_path_is_authoritative_over_local_mode() {
        assert_eq!(
            resolve_thread_workspace_cwd("/repo", "local", "/repo/.worktrees/feature-a", "")
                .as_deref(),
            Some("/repo/.worktrees/feature-a"),
        );
    }

    #[test]
    fn empty_terminal_placeholder_requires_terminal_entry_and_no_thread_content() {
        let mut state = crate::state::ShellState::default();
        state.threads.push(crate::state::ThreadRow {
            id: "thread-1".into(),
            title: "New terminal".into(),
            ..Default::default()
        });
        let mut workspace = crate::state::TerminalWorkspaceState {
            entry_point: "terminal".into(),
            ..Default::default()
        };
        assert!(is_empty_terminal_placeholder(&state, &workspace, "thread-1"));

        workspace.entry_point = "chat".into();
        assert!(!is_empty_terminal_placeholder(&state, &workspace, "thread-1"));

        workspace.entry_point = "terminal".into();
        state.threads[0].preview = "user reply".into();
        assert!(!is_empty_terminal_placeholder(&state, &workspace, "thread-1"));
    }
}

#[cfg(test)]
mod editor_preference_tests {
    use super::*;

    #[test]
    fn preferred_editor_uses_stored_choice_when_still_available() {
        let available = vec!["cursor".to_string(), "vscode".to_string(), "file-manager".to_string()];
        assert_eq!(
            choose_preferred_editor(Some("vscode"), &available).as_deref(),
            Some("vscode"),
        );
    }

    #[test]
    fn preferred_editor_falls_back_to_upstream_priority_and_persistable_ids() {
        let available = vec!["file-manager".to_string(), "vscode".to_string()];
        assert_eq!(
            choose_preferred_editor(Some("not-an-editor"), &available).as_deref(),
            Some("vscode"),
        );
        assert_eq!(choose_preferred_editor(None, &available).as_deref(), Some("vscode"));
        assert_eq!(choose_preferred_editor(None, &[]), None);
    }
}

#[cfg(test)]
mod plugin_logo_tests {
    use super::*;

    #[test]
    fn plugin_logo_fetches_png_data_url() {
        let url = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
        let pixels = fetch_plugin_logo_pixels(url).expect("png data url should decode");
        assert_eq!(pixels.size(), (1, 1));
    }

    #[test]
    fn plugin_logo_decodes_svg_bytes() {
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="8"><rect width="10" height="8" fill="#f00"/></svg>"##;
        let pixels = decode_plugin_logo_bytes(svg).expect("svg should rasterize");
        assert_eq!(pixels.size().0, 40);
    }
}

#[cfg(test)]
mod archive_cleanup_tests {
    use super::*;

    #[test]
    fn display_name_uses_the_last_path_component() {
        assert_eq!(
            format_worktree_path_for_display("/home/user/.synara/worktrees/repo/feature-a"),
            "feature-a",
        );
        assert_eq!(
            format_worktree_path_for_display("C:\\worktrees\\feature-a\\"),
            "feature-a",
        );
        assert_eq!(
            format_worktree_path_for_display("/tmp/custom-worktrees/my-worktree/"),
            "my-worktree",
        );
        assert_eq!(format_worktree_path_for_display("  "), "  ");
    }

    #[test]
    fn target_resolution_falls_back_to_the_associated_worktree_and_requires_archive() {
        let target = resolve_archive_cleanup_target(
            true,
            " ",
            " /worktrees/feature-a ",
            Some(" /repo "),
        )
        .expect("associated worktree should resolve");
        assert_eq!(target.cwd, "/repo");
        assert_eq!(target.path, "/worktrees/feature-a");

        assert!(resolve_archive_cleanup_target(false, "/worktrees/a", "", Some("/repo")).is_none());
        assert!(resolve_archive_cleanup_target(true, "/worktrees/a", "", None).is_none());
        assert!(resolve_archive_cleanup_target(true, "/worktrees/a", "", Some(" ")).is_none());
        assert!(resolve_archive_cleanup_target(true, " ", " ", Some("/repo")).is_none());
    }

    #[test]
    fn target_resolution_reads_the_archived_thread_and_project() {
        let mut state = crate::state::ShellState::default();
        state.projects.push(crate::state::ProjectRow {
            id: "project-1".into(),
            root: "C:/repo".into(),
            ..Default::default()
        });
        state.threads.push(crate::state::ThreadRow {
            id: "thread-1".into(),
            project_id: "project-1".into(),
            archived_at: "2026-09-01T00:00:00.000Z".into(),
            worktree_path: "C:/worktrees/feature-a".into(),
            ..Default::default()
        });

        let target = archive_cleanup_target_from_state(&state, "thread-1")
            .expect("archived worktree should resolve");
        assert_eq!(target.cwd, "C:/repo");
        assert_eq!(target.path, "C:/worktrees/feature-a");

        state.threads[0].worktree_path.clear();
        state.threads[0].associated_worktree_path = "C:/worktrees/feature-b".into();
        let target = archive_cleanup_target_from_state(&state, "thread-1")
            .expect("associated worktree should resolve");
        assert_eq!(target.path, "C:/worktrees/feature-b");

        state.threads[0].archived_at.clear();
        assert!(archive_cleanup_target_from_state(&state, "thread-1").is_none());
    }

    #[test]
    fn cleanup_claim_matches_the_latest_archive_sequence_once() {
        let thread_id = "test-thread-sequence";
        clear_archive_cleanup_state(thread_id);
        register_archive_cleanup_sequence(thread_id, 7, true);

        assert_eq!(claim_archive_cleanup_sequence(thread_id, 6), None);
        assert_eq!(claim_archive_cleanup_sequence(thread_id, 7), Some(true));
        assert_eq!(claim_archive_cleanup_sequence(thread_id, 7), None);
    }

    #[test]
    fn undo_pending_blocks_cleanup_until_the_undo_resolves() {
        let thread_id = "test-thread-undo-pending";
        clear_archive_cleanup_state(thread_id);
        register_archive_cleanup_sequence(thread_id, 9, true);

        begin_archive_undo(thread_id, 0.0);
        assert!(!claim_archive_cleanup_sequence(thread_id, 9).is_some());
        finish_archive_undo(thread_id);
        assert!(claim_archive_cleanup_sequence(thread_id, 9).is_some());

        register_archive_cleanup_sequence(thread_id, 10, true);
        begin_archive_undo(thread_id, 0.0);
        clear_archive_cleanup_state(thread_id);
        assert!(!claim_archive_cleanup_sequence(thread_id, 10).is_some());
    }

    fn toast_view(present: bool, focused: bool) -> ArchiveToastView {
        ArchiveToastView { present, focused }
    }

    fn assert_seconds(actual: Option<Duration>, expected: f64) {
        let actual = actual.expect("expected a scheduled wake").as_secs_f64();
        assert!(
            (actual - expected).abs() < 1e-9,
            "expected {expected}s wake, got {actual}s"
        );
    }

    #[test]
    fn timer_pauses_while_hidden_or_unfocused_and_resumes_remaining_time() {
        let mut state = ArchiveCleanupState::default();
        state.register_sequence("thread-visibility", 11, true);
        let visible = |_: &str, _: i64| toast_view(true, false);

        let tick = state.sync(10.0, true, true, visible);
        assert!(tick.due.is_empty());
        assert_seconds(tick.wake_after, 8.0);

        let tick = state.sync(12.0, true, false, visible);
        assert!(tick.due.is_empty());
        assert!(tick.wake_after.is_none());

        let tick = state.sync(20.0, true, false, visible);
        assert!(tick.due.is_empty());
        assert!(tick.wake_after.is_none());

        let tick = state.sync(25.0, false, true, visible);
        assert!(tick.due.is_empty());
        assert!(tick.wake_after.is_none());

        let tick = state.sync(30.0, true, true, visible);
        assert!(tick.due.is_empty());
        assert_seconds(tick.wake_after, 6.0);

        let tick = state.sync(35.5, true, true, visible);
        assert!(tick.due.is_empty());
        assert_seconds(tick.wake_after, 0.5);

        let tick = state.sync(36.0, true, true, visible);
        assert_eq!(tick.due, vec![("thread-visibility".to_string(), 11)]);
        assert!(tick.wake_after.is_none());
    }

    #[test]
    fn timer_pauses_while_the_toast_is_focused_or_missing() {
        let mut state = ArchiveCleanupState::default();
        state.register_sequence("thread-toast-focus", 12, true);

        let tick = state.sync(0.0, true, true, |_, _| toast_view(true, true));
        assert!(tick.due.is_empty());
        assert!(tick.wake_after.is_none());

        let tick = state.sync(4.0, true, true, |_, _| toast_view(true, false));
        assert_seconds(tick.wake_after, 8.0);

        let tick = state.sync(8.0, true, true, |_, _| toast_view(false, false));
        assert!(tick.due.is_empty());
        assert!(tick.wake_after.is_none());

        let tick = state.sync(12.0, true, true, |_, _| toast_view(true, false));
        assert_seconds(tick.wake_after, 4.0);

        let tick = state.sync(16.0, true, true, |_, _| toast_view(true, false));
        assert_eq!(tick.due, vec![("thread-toast-focus".to_string(), 12)]);
    }

    #[test]
    fn failed_undo_resumes_the_paused_remaining_lifetime() {
        let mut state = ArchiveCleanupState::default();
        state.register_sequence("thread-undo-retry", 21, true);
        let running = |_: &str, _: i64| toast_view(true, false);

        let tick = state.sync(0.0, true, true, running);
        assert_seconds(tick.wake_after, 8.0);
        let tick = state.sync(2.0, true, true, running);
        assert_seconds(tick.wake_after, 6.0);

        state.begin_undo("thread-undo-retry", 3.0);
        let tick = state.sync(10.0, true, true, running);
        assert!(tick.due.is_empty());
        assert!(tick.wake_after.is_none());

        state.finish_undo("thread-undo-retry");
        let tick = state.sync(11.0, true, true, running);
        assert!(tick.due.is_empty());
        assert_seconds(tick.wake_after, 5.0);

        let tick = state.sync(16.0, true, true, running);
        assert_eq!(tick.due, vec![("thread-undo-retry".to_string(), 21)]);
    }

    #[test]
    fn undo_pending_defers_an_expired_timer_until_the_undo_fails() {
        let mut state = ArchiveCleanupState::default();
        state.register_sequence("thread-undo-expired", 22, true);
        let running = |_: &str, _: i64| toast_view(true, false);

        let tick = state.sync(0.0, true, true, running);
        assert_seconds(tick.wake_after, 8.0);
        state.begin_undo("thread-undo-expired", 8.0);

        let tick = state.sync(9.0, true, true, running);
        assert!(tick.due.is_empty());
        assert!(tick.wake_after.is_none());

        state.finish_undo("thread-undo-expired");
        let tick = state.sync(9.5, true, true, running);
        assert_eq!(tick.due, vec![("thread-undo-expired".to_string(), 22)]);
        assert!(tick.wake_after.is_none());
    }

    #[test]
    fn a_due_timer_rearms_after_undo_blocks_its_claim() {
        let mut state = ArchiveCleanupState::default();
        state.register_sequence("thread-undo-due-race", 23, true);
        let running = |_: &str, _: i64| toast_view(true, false);

        let tick = state.sync(0.0, true, true, running);
        assert_seconds(tick.wake_after, 8.0);
        let tick = state.sync(8.0, true, true, running);
        assert_eq!(tick.due, vec![("thread-undo-due-race".to_string(), 23)]);

        state.begin_undo("thread-undo-due-race", 8.5);
        assert_eq!(state.claim_sequence("thread-undo-due-race", 23), None);
        let tick = state.sync(9.0, true, true, running);
        assert!(tick.due.is_empty());

        state.finish_undo("thread-undo-due-race");
        let tick = state.sync(9.5, true, true, running);
        assert_eq!(tick.due, vec![("thread-undo-due-race".to_string(), 23)]);
        assert_eq!(state.claim_sequence("thread-undo-due-race", 23), Some(true));
        assert!(state.sync(10.0, true, true, running).due.is_empty());
    }

    #[test]
    fn successful_undo_clears_the_timer_and_sequence() {
        let mut state = ArchiveCleanupState::default();
        state.register_sequence("thread-undo-success", 24, true);
        let running = |_: &str, _: i64| toast_view(true, false);
        let tick = state.sync(0.0, true, true, running);
        assert_seconds(tick.wake_after, 8.0);
        state.begin_undo("thread-undo-success", 2.0);
        state.clear_thread("thread-undo-success");

        let tick = state.sync(20.0, true, true, running);
        assert!(tick.due.is_empty());
        assert!(tick.wake_after.is_none());
        assert_eq!(state.claim_sequence("thread-undo-success", 24), None);
    }

    #[test]
    fn sync_removes_an_expired_undo_toast_once() {
        let thread_id = "test-sync-archive-expiry";
        clear_archive_cleanup_state(thread_id);
        register_archive_cleanup_sequence(thread_id, 33, true);
        let mut state = crate::state::ShellState::default();
        state.window_focused = true;
        state.toasts.push(crate::state::ToastRow {
            id: 1,
            action_thread_id: thread_id.to_string(),
            archive_cleanup_sequence: Some(33),
            ..Default::default()
        });
        let mut tx = rune::Tx::default();

        assert!(!sync_archive_cleanup_timers(&mut state, 10.0, &mut tx));
        assert_eq!(state.toasts.len(), 1);
        assert!(sync_archive_cleanup_timers(&mut state, 18.0, &mut tx));
        assert!(state.toasts.is_empty());
        assert_eq!(claim_archive_cleanup_sequence(thread_id, 33), Some(true));
        clear_archive_cleanup_state(thread_id);
    }

    #[test]
    fn already_unarchived_errors_are_scoped_to_this_unarchive_command() {
        assert!(is_thread_already_unarchived_error(
            "thread thread-1 is not archived",
            "thread-1",
        ));
        assert!(is_thread_already_unarchived_error(
            "thread.unarchive failed: Thread 'thread-1' is not archived for command 'thread.unarchive'",
            "thread-1",
        ));
        assert!(!is_thread_already_unarchived_error(
            "thread thread-2 is not archived",
            "thread-1",
        ));
        assert!(!is_thread_already_unarchived_error(
            "thread thread-1 not found",
            "thread-1",
        ));
    }

    #[test]
    fn bulk_archive_targets_skip_children_unavailable_threads_and_duplicates() {
        let active = crate::state::ThreadRow {
            id: "bulk-plan-a".into(),
            ..Default::default()
        };
        let child = crate::state::ThreadRow {
            id: "bulk-plan-b".into(),
            parent_thread_id: "bulk-plan-a".into(),
            ..Default::default()
        };
        let archived = crate::state::ThreadRow {
            id: "bulk-plan-c".into(),
            archived_at: "2026-09-01T00:00:00.000Z".into(),
            ..Default::default()
        };
        let deleted = crate::state::ThreadRow {
            id: "bulk-plan-d".into(),
            deleted_at: "2026-09-01T00:00:00.000Z".into(),
            ..Default::default()
        };
        let second_active = crate::state::ThreadRow {
            id: "bulk-plan-e".into(),
            ..Default::default()
        };
        let threads = vec![active, child, archived, deleted, second_active];
        let requested = vec![
            "bulk-plan-a".to_string(),
            "bulk-plan-b".to_string(),
            "bulk-plan-c".to_string(),
            "bulk-plan-d".to_string(),
            "bulk-plan-e".to_string(),
            "bulk-plan-a".to_string(),
            "bulk-plan-missing".to_string(),
            " ".to_string(),
        ];

        assert_eq!(
            bulk_archive_target_ids(&threads, &requested),
            vec!["bulk-plan-a".to_string(), "bulk-plan-e".to_string()],
        );
    }

    #[test]
    fn bulk_archive_batch_registers_each_headless_sequence_and_continues_after_failures() {
        let ids = [
            "test-bulk-run-a",
            "test-bulk-run-b",
            "test-bulk-run-c",
            "test-bulk-run-d",
        ];
        for thread_id in ids {
            clear_archive_cleanup_state(thread_id);
        }
        let targets: Vec<String> = ids.iter().map(|id| id.to_string()).collect();
        let mut dispatched = Vec::new();

        let items = run_archive_thread_batch(&targets, true, |thread_id| {
            dispatched.push(thread_id.to_string());
            match thread_id {
                "test-bulk-run-a" => Ok(Some(json!({"sequence": 101}))),
                "test-bulk-run-b" => Err("archive rejected".to_string()),
                "test-bulk-run-c" => Ok(None),
                "test-bulk-run-d" => Ok(Some(json!({"sequence": 104}))),
                _ => unreachable!(),
            }
        });

        assert_eq!(dispatched, targets);
        assert_eq!(
            items,
            vec![
                ArchiveThreadBatchItem::Archived {
                    thread_id: "test-bulk-run-a".into(),
                    sequence: Some(101),
                },
                ArchiveThreadBatchItem::Failed {
                    thread_id: "test-bulk-run-b".into(),
                    error: "archive rejected".into(),
                },
                ArchiveThreadBatchItem::Failed {
                    thread_id: "test-bulk-run-c".into(),
                    error: "The backend returned an empty reply.".into(),
                },
                ArchiveThreadBatchItem::Archived {
                    thread_id: "test-bulk-run-d".into(),
                    sequence: Some(104),
                },
            ],
        );
        assert_eq!(
            archive_thread_batch_outcome(&items),
            ArchiveThreadBatchOutcome {
                archived_count: 2,
                failure_count: 2,
            },
        );
        {
            let cleanup = archive_cleanup_state()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            assert_eq!(
                cleanup.timers_by_thread_id["test-bulk-run-a"].mode,
                ArchiveCleanupTimerMode::Headless,
            );
            assert_eq!(
                cleanup.timers_by_thread_id["test-bulk-run-d"].mode,
                ArchiveCleanupTimerMode::Headless,
            );
            assert!(!cleanup.timers_by_thread_id.contains_key("test-bulk-run-b"));
        }
        assert_eq!(claim_archive_cleanup_sequence("test-bulk-run-a", 101), Some(true));
        assert_eq!(claim_archive_cleanup_sequence("test-bulk-run-b", 101), None);
        assert_eq!(claim_archive_cleanup_sequence("test-bulk-run-d", 104), Some(true));
        assert_eq!(claim_archive_cleanup_sequence("test-bulk-run-d", 104), None);
        for thread_id in ids {
            clear_archive_cleanup_state(thread_id);
        }
    }

    #[test]
    fn bulk_archive_pending_guard_counts_a_pending_thread_as_failure() {
        let thread_id = "test-bulk-run-pending";
        clear_archive_cleanup_state(thread_id);
        let guard = begin_archive_dispatch(thread_id).expect("first dispatch should be allowed");
        let items = run_archive_thread_batch(
            &[thread_id.to_string()],
            true,
            |_| -> Result<Option<Value>, String> {
                panic!("a pending thread must not dispatch a second archive")
            },
        );
        assert_eq!(
            items,
            vec![ArchiveThreadBatchItem::Failed {
                thread_id: thread_id.into(),
                error: "Thread archive is already in progress.".into(),
            }],
        );
        assert_eq!(
            archive_thread_batch_outcome(&items),
            ArchiveThreadBatchOutcome {
                archived_count: 0,
                failure_count: 1,
            },
        );

        drop(guard);
        let items = run_archive_thread_batch(&[thread_id.to_string()], true, |_| {
            Ok(Some(json!({"sequence": 207})))
        });
        assert_eq!(
            items,
            vec![ArchiveThreadBatchItem::Archived {
                thread_id: thread_id.into(),
                sequence: Some(207),
            }],
        );
        assert_eq!(claim_archive_cleanup_sequence(thread_id, 207), Some(true));
        clear_archive_cleanup_state(thread_id);
    }

    #[test]
    fn bulk_archive_headless_timers_ignore_visible_undo_rows_and_window_state() {
        let mut state = ArchiveCleanupState::default();
        state.register_headless_sequence("test-bulk-timer-a", 301);
        state.register_headless_sequence("test-bulk-timer-b", 302);

        let tick = state.sync(0.0, false, false, |_, _| {
            panic!("headless bulk cleanup must not inspect visible Undo rows")
        });
        assert!(tick.due.is_empty());
        assert_seconds(tick.wake_after, 8.0);

        let tick = state.sync(8.0, false, false, |_, _| {
            panic!("headless bulk cleanup must not inspect visible Undo rows")
        });
        assert_eq!(
            tick.due,
            vec![
                ("test-bulk-timer-a".to_string(), 301),
                ("test-bulk-timer-b".to_string(), 302),
            ],
        );
        assert_eq!(state.claim_sequence("test-bulk-timer-a", 301), Some(true));
        assert_eq!(state.claim_sequence("test-bulk-timer-b", 302), Some(true));
        assert_eq!(state.claim_sequence("test-bulk-timer-a", 301), None);
    }

    #[test]
    fn bulk_archive_cleanup_payload_carries_each_thread_sequence() {
        let target_a = ArchiveCleanupTarget {
            cwd: "C:/repo".into(),
            path: "C:/worktrees/feature-a".into(),
        };
        let target_b = ArchiveCleanupTarget {
            cwd: "C:/repo".into(),
            path: "C:/worktrees/feature-b".into(),
        };

        assert_eq!(
            archive_cleanup_payload("thread-a", 17, &target_a),
            json!({
                "cwd": "C:/repo",
                "path": "C:/worktrees/feature-a",
                "force": false,
                "reclaimTemporaryBranch": false,
                "archiveCleanup": {
                    "threadId": "thread-a",
                    "archiveSequence": 17,
                },
            }),
        );
        assert_eq!(
            archive_cleanup_payload("thread-b", 18, &target_b),
            json!({
                "cwd": "C:/repo",
                "path": "C:/worktrees/feature-b",
                "force": false,
                "reclaimTemporaryBranch": false,
                "archiveCleanup": {
                    "threadId": "thread-b",
                    "archiveSequence": 18,
                },
            }),
        );
    }

    #[test]
    fn bulk_archive_aggregate_toast_matches_success_warning_and_error_states() {
        let success = bulk_archive_aggregate_toast(
            "Synara",
            ArchiveThreadBatchOutcome {
                archived_count: 1,
                failure_count: 0,
            },
        )
        .expect("successful archive should toast");
        assert_eq!(
            success,
            BulkArchiveToast::Success {
                title: "Thread archived".into(),
                body: "\"Synara\" cleared.".into(),
            },
        );

        let warning = bulk_archive_aggregate_toast(
            "Synara",
            ArchiveThreadBatchOutcome {
                archived_count: 3,
                failure_count: 1,
            },
        )
        .expect("partial failure should warn");
        assert_eq!(
            warning,
            BulkArchiveToast::Warning {
                title: "Archived 3 threads".into(),
                body: "Failed to archive 1 thread.".into(),
            },
        );

        let error = bulk_archive_aggregate_toast(
            "Synara",
            ArchiveThreadBatchOutcome {
                archived_count: 0,
                failure_count: 2,
            },
        )
        .expect("total failure should error");
        assert_eq!(
            error,
            BulkArchiveToast::Error {
                title: "Failed to archive threads".into(),
                body: "Could not archive 2 threads in \"Synara\".".into(),
            },
        );

        assert_eq!(
            bulk_archive_aggregate_toast(
                "Synara",
                ArchiveThreadBatchOutcome {
                    archived_count: 0,
                    failure_count: 0,
                },
            ),
            None,
        );
        assert_eq!(
            bulk_archive_empty_toast("Synara"),
            BulkArchiveToast::Info {
                title: "Nothing to archive".into(),
                body: "\"Synara\" has no threads to archive.".into(),
            },
        );
    }

    #[test]
    fn bulk_archive_confirmation_matches_upstream_title_and_description() {
        assert_eq!(
            bulk_archive_confirmation_lines("Synara", 1),
            (
                "Archive 1 thread in \"Synara\"?".into(),
                "Archived threads are hidden from the sidebar but can be restored later.".into(),
            ),
        );
        assert_eq!(
            bulk_archive_confirmation_lines("Synara", 2),
            (
                "Archive 2 threads in \"Synara\"?".into(),
                "Archived threads are hidden from the sidebar but can be restored later.".into(),
            ),
        );
    }

    #[test]
    fn bulk_archive_toast_has_no_undo_action_and_sequences_stay_independent() {
        let toast = bulk_archive_aggregate_toast(
            "Synara",
            ArchiveThreadBatchOutcome {
                archived_count: 2,
                failure_count: 0,
            },
        )
        .expect("successful bulk archive should toast");
        let mut shell_state = crate::state::ShellState::default();
        push_bulk_archive_toast(&mut shell_state, toast);
        assert_eq!(shell_state.toasts.len(), 1);
        assert!(shell_state.toasts[0].action_label.is_empty());
        assert!(shell_state.toasts[0].action_thread_id.is_empty());
        assert_eq!(shell_state.toasts[0].archive_cleanup_sequence, None);

        let mut cleanup = ArchiveCleanupState::default();
        cleanup.register_headless_sequence("thread-a", 17);
        cleanup.register_headless_sequence("thread-b", 18);
        cleanup.register_headless_sequence("thread-a", 19);
        assert_eq!(cleanup.claim_sequence("thread-a", 17), None);
        assert_eq!(cleanup.claim_sequence("thread-b", 18), Some(true));
        assert_eq!(cleanup.claim_sequence("thread-a", 19), Some(true));

        let target = ArchiveCleanupTarget {
            cwd: "C:/repo".into(),
            path: "C:/worktrees/feature-a".into(),
        };
        assert_eq!(
            archive_cleanup_payload("thread-a", 19, &target),
            json!({
                "cwd": "C:/repo",
                "path": "C:/worktrees/feature-a",
                "force": false,
                "reclaimTemporaryBranch": false,
                "archiveCleanup": {
                    "threadId": "thread-a",
                    "archiveSequence": 19,
                },
            }),
        );
    }

    #[test]
    fn single_archive_cleanup_enablement_is_captured_at_archive_dispatch() {
        let enabled_id = "test-timing-single-enabled";
        let disabled_id = "test-timing-single-disabled";
        clear_archive_cleanup_state(enabled_id);
        clear_archive_cleanup_state(disabled_id);

        let mut state = crate::state::ShellState::default();
        state
            .settings_toggles
            .insert("wt-delete-on-archive".into(), true);
        register_archive_cleanup_sequence(enabled_id, 401, archive_delete_worktree_enabled(&state));
        state
            .settings_toggles
            .insert("wt-delete-on-archive".into(), false);
        assert_eq!(claim_archive_cleanup_sequence(enabled_id, 401), Some(true));

        let mut disabled_state = crate::state::ShellState::default();
        disabled_state
            .settings_toggles
            .insert("wt-delete-on-archive".into(), false);
        register_archive_cleanup_sequence(
            disabled_id,
            402,
            archive_delete_worktree_enabled(&disabled_state),
        );
        disabled_state
            .settings_toggles
            .insert("wt-delete-on-archive".into(), true);
        assert_eq!(claim_archive_cleanup_sequence(disabled_id, 402), Some(false));

        clear_archive_cleanup_state(enabled_id);
        clear_archive_cleanup_state(disabled_id);
    }

    #[test]
    fn bulk_archive_headless_cleanup_is_scheduled_only_when_enabled_at_dispatch() {
        let enabled_id = "test-timing-bulk-enabled";
        let disabled_id = "test-timing-bulk-disabled";
        clear_archive_cleanup_state(enabled_id);
        clear_archive_cleanup_state(disabled_id);

        let mut state = crate::state::ShellState::default();
        state
            .settings_toggles
            .insert("wt-delete-on-archive".into(), true);
        let enabled = archive_delete_worktree_enabled(&state);
        let targets = vec![enabled_id.to_string()];
        let items = run_archive_thread_batch(&targets, enabled, |_| {
            Ok(Some(json!({"sequence": 501})))
        });
        assert!(matches!(
            items.as_slice(),
            [ArchiveThreadBatchItem::Archived {
                sequence: Some(501),
                ..
            }]
        ));
        state
            .settings_toggles
            .insert("wt-delete-on-archive".into(), false);
        {
            let cleanup = archive_cleanup_state()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            assert_eq!(
                cleanup.timers_by_thread_id[enabled_id].mode,
                ArchiveCleanupTimerMode::Headless,
            );
        }
        assert_eq!(claim_archive_cleanup_sequence(enabled_id, 501), Some(true));

        let mut disabled_state = crate::state::ShellState::default();
        disabled_state
            .settings_toggles
            .insert("wt-delete-on-archive".into(), false);
        let disabled = archive_delete_worktree_enabled(&disabled_state);
        let targets = vec![disabled_id.to_string()];
        let items = run_archive_thread_batch(&targets, disabled, |_| {
            Ok(Some(json!({"sequence": 502})))
        });
        assert!(matches!(
            items.as_slice(),
            [ArchiveThreadBatchItem::Archived {
                sequence: Some(502),
                ..
            }]
        ));
        disabled_state
            .settings_toggles
            .insert("wt-delete-on-archive".into(), true);
        {
            let cleanup = archive_cleanup_state()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            assert!(!cleanup.timers_by_thread_id.contains_key(disabled_id));
            assert!(!cleanup.sequences_by_thread_id.contains_key(disabled_id));
        }
        assert_eq!(claim_archive_cleanup_sequence(disabled_id, 502), None);

        clear_archive_cleanup_state(enabled_id);
        clear_archive_cleanup_state(disabled_id);
    }
}

#[cfg(test)]
mod project_pin_command_tests {
    use super::*;

    #[test]
    fn project_pin_command_matches_upstream_meta_update_contract() {
        let cmd = project_meta_update_pin_command("project-1", true);
        assert_eq!(cmd["type"], "project.meta.update");
        assert_eq!(cmd["projectId"], "project-1");
        assert_eq!(cmd["isPinned"], true);
        assert!(cmd["commandId"].as_str().is_some_and(|id| !id.is_empty()));

        let unpin = project_meta_update_pin_command("project-1", false);
        assert_eq!(unpin["type"], "project.meta.update");
        assert_eq!(unpin["projectId"], "project-1");
        assert_eq!(unpin["isPinned"], false);
    }

    #[test]
    fn failed_project_pin_reverts_only_matching_optimistic_state() {
        let mut s = crate::state::ShellState::default();
        s.projects.push(crate::state::ProjectRow {
            id: "project-1".into(),
            pinned: true,
            ..Default::default()
        });
        revert_project_pin(&mut s, "project-1", true);
        assert!(!s.projects[0].pinned);

        s.projects[0].pinned = true;
        revert_project_pin(&mut s, "project-1", false);
        assert!(s.projects[0].pinned);
        assert_eq!(project_pin_error_title(true), "Unable to pin project");
        assert_eq!(project_pin_error_title(false), "Unable to unpin project");
    }

    #[test]
    fn project_space_commands_match_upstream_contracts() {
        let to_space = project_meta_update_space_command("project-1", Some("space-1"));
        assert_eq!(to_space["type"], "project.meta.update");
        assert_eq!(to_space["projectId"], "project-1");
        assert_eq!(to_space["spaceId"], "space-1");
        assert!(to_space["commandId"].as_str().is_some_and(|id| !id.is_empty()));

        let to_void = project_meta_update_space_command("project-1", None);
        assert_eq!(to_void["type"], "project.meta.update");
        assert_eq!(to_void["spaceId"], Value::Null);

        let space = space_create_command("space-1", "Work", "bag");
        assert_eq!(space["type"], "space.create");
        assert_eq!(space["spaceId"], "space-1");
        assert_eq!(space["name"], "Work");
        assert_eq!(space["icon"], "bag");
        assert!(space["commandId"].as_str().is_some_and(|id| !id.is_empty()));
        assert!(space["createdAt"].as_str().is_some_and(|at| !at.is_empty()));
        assert!(!new_space_id().is_empty());
    }

    #[test]
    fn failed_project_space_move_reverts_only_matching_optimistic_state() {
        let mut s = crate::state::ShellState::default();
        s.projects.push(crate::state::ProjectRow {
            id: "project-1".into(),
            space_id: Some("space-1".into()),
            ..Default::default()
        });
        revert_project_space(&mut s, "project-1", Some("space-1"), None);
        assert_eq!(s.projects[0].space_id, None);

        s.projects[0].space_id = Some("space-2".into());
        revert_project_space(&mut s, "project-1", Some("space-1"), None);
        assert_eq!(s.projects[0].space_id.as_deref(), Some("space-2"));
    }

    #[test]
    fn parse_todos_reads_project_association() {
        let rows = parse_todos(serde_json::json!({
            "todos": [
                {"id": "todo-1", "title": "Alpha", "projectId": "project-1", "completedAt": null},
                {"id": "todo-2", "title": "Beta", "projectId": null, "completedAt": "2026-01-01T00:00:00.000Z"},
                {"id": "todo-3", "title": "Gamma"}
            ]
        }));
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].project_id.as_deref(), Some("project-1"));
        assert_eq!(rows[1].project_id, None);
        assert!(rows[1].done());
        assert_eq!(rows[2].project_id, None);
    }
}
