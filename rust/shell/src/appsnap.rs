//! Opt-in AppSnap listener and the one-shot window picker both feed the
//! composer's image cache. A late result belongs to the draft at trigger time.
pub(crate) mod drafts;
mod listener;
mod sound;
pub(crate) use sound::play;
mod shortcut;

use crate::{commands, ShellState};
use rune::{AppHandle, Tx};
use serde_json::{json, Value};
use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::mpsc::SyncSender,
    time::{Duration, Instant},
};

#[derive(Default)]
pub(crate) struct State {
    pub(crate) shortcut: Option<shortcut::Chord>,
    pub(crate) recording: bool,
    pub(crate) error: String,
    permissions: Option<Value>,
    pending: Option<u64>,
    request_id: u64,
    guide: Option<SyncSender<()>>,
    generation: u64,
    pipe: Option<SyncSender<()>>,
    binding: Option<rune::ShortcutId>,
    ready: bool,
    retry: Option<Instant>,
    target: Option<(String, Option<String>)>,
    recent: Option<(Instant, Option<String>)>,
    pub(crate) windows: Vec<(u32, String)>,
    pub(crate) window_status: String,
    list_id: u64,
    pub(crate) sources: std::collections::HashMap<String, Value>,
    pub(crate) icons: std::collections::HashMap<String, rune::Pixels>,
}

#[derive(Clone, Copy)]
pub(crate) enum Check {
    Refresh,
    Enable,
    Grant(&'static str),
}

impl State {
    pub(crate) fn permission(&self, name: &str) -> &'static str {
        match self.permissions.as_ref().and_then(|v| v[name].as_str()) {
            Some("granted") => "Permission granted",
            Some("denied") => "Permission required",
            _ if self.pending.is_some() => "Checking…",
            _ => "Unavailable",
        }
    }
    fn granted(&self) -> bool {
        self.permissions
            .as_ref()
            .is_some_and(|v| v["inputMonitoring"] == "granted" && v["screenRecording"] == "granted")
    }
    pub(crate) fn status(&self) -> &str {
        if !self.error.is_empty() {
            &self.error
        } else if self.pending.is_some() {
            "Checking permissions…"
        } else if self.ready {
            "Ready"
        } else if self.pipe.is_some() {
            "Starting…"
        } else if !self.granted() {
            "Allow Screen Recording and Input Monitoring to use AppSnap."
        } else {
            "Run the capture listener in the background while Synara is open."
        }
    }
    pub(crate) fn label(&self) -> String {
        self.shortcut
            .as_ref()
            .map_or_else(|| "⌥ left + ⌥ right".into(), shortcut::Chord::label)
    }
    pub(crate) fn interact(&mut self, thread: Option<String>) {
        self.recent = Some((Instant::now(), thread));
    }
    pub(crate) fn attachment_label(&self, name: &str) -> Option<String> {
        let source = self.sources.get(name)?;
        Some(window_label(source, "sourceAppName", "sourceWindowTitle"))
    }
}

fn permissions(path: &Path, check: Check) -> Result<Value, String> {
    let mut command = Command::new(path);
    if matches!(check, Check::Refresh) {
        command.args([
            "--check-permissions",
            "--permission",
            "screenRecording",
            "--permission",
            "inputMonitoring",
            "--permission",
            "accessibility",
        ]);
    } else {
        let bundle = path
            .ancestors()
            .find(|p| p.extension().is_some_and(|e| e == "app"))
            .ok_or("Open Synara from its app bundle to grant permissions.")?;
        command
            .arg("--request-permissions")
            .arg("--app-path")
            .arg(bundle);
        if let Check::Grant(pane) = check {
            command.args(["--permission", pane]);
        }
    }
    let output = command.output().map_err(|e| e.to_string())?;
    let reply: Value = serde_json::from_slice(&output.stdout)
        .map_err(|_| "Could not read AppSnap permissions.")?;
    if reply["type"] != "permissions" {
        return Err(reply["message"]
            .as_str()
            .unwrap_or("AppSnap setup failed.")
            .into());
    }
    if !matches!(check, Check::Refresh) {
        return permissions(path, Check::Refresh);
    }
    Ok(reply)
}

pub(crate) fn check(s: &mut ShellState, check: Check) {
    let Some((path, app)) = s.island.launch.clone() else {
        return;
    };
    let state = &mut s.appsnap;
    if state.pending.is_some() {
        return;
    }
    state.request_id = state.request_id.wrapping_add(1);
    let id = state.request_id;
    state.pending = Some(id);
    state.guide = None;
    state.error.clear();
    std::thread::spawn(move || {
        let result = permissions(&path, check);
        app.update(move |s, _| {
            if s.appsnap.pending != Some(id) {
                return;
            }
            s.appsnap.pending = None;
            let reply = match result {
                Ok(reply) => reply,
                Err(error) => {
                    s.appsnap.permissions = None;
                    s.appsnap.error = error;
                    return;
                }
            };
            let requested = match check {
                Check::Enable => {
                    s.settings_toggles.insert("appsnap-enabled".into(), true);
                    crate::preferences::save_settings_toggles(&s.settings_toggles);
                    ["inputMonitoring", "screenRecording"]
                        .into_iter()
                        .find(|key| reply[*key] != "granted")
                }
                Check::Grant(key) if reply[key] != "granted" => Some(key),
                _ => None,
            };
            s.appsnap.permissions = Some(reply);
            if let Some(key) = requested {
                guide(s, key, id);
            }
        });
    });
}

fn guide(s: &mut ShellState, key: &str, id: u64) {
    use std::process::Stdio;
    use std::sync::mpsc;
    let Some((path, app)) = s.island.launch.clone() else {
        return;
    };
    let (pane, section) = match key {
        "accessibility" => ("accessibility", "Accessibility"),
        "inputMonitoring" => ("input-monitoring", "ListenEvent"),
        _ => ("screen-recording", "ScreenCapture"),
    };
    let url = format!("x-apple.systempreferences:com.apple.preference.security?Privacy_{section}");
    let (sender, receiver) = mpsc::sync_channel(1);
    s.appsnap.guide = Some(sender);
    std::thread::spawn(move || {
        // Rune only accepts web/mail links. The pane is an allowlisted macOS constant.
        if !Command::new("/usr/bin/open")
            .arg(url)
            .status()
            .is_ok_and(|status| status.success())
        {
            app.update(move |s, _| {
                if s.appsnap.request_id == id && s.appsnap.guide.take().is_some() {
                    commands::push_error_toast(s, "AppSnap", "Could not open System Settings.");
                }
            });
            return;
        }
        let mut command = Command::new(&path);
        if let Some(bundle) = path
            .ancestors()
            .find(|p| p.extension().is_some_and(|e| e == "app"))
        {
            let process = command
                .args(["--permission-guide", "--pane", pane, "--app-path"])
                .arg(bundle)
                .args([
                    "--app-name",
                    bundle
                        .file_stem()
                        .and_then(|n| n.to_str())
                        .unwrap_or("Synara"),
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn();
            if let Ok(mut child) = process {
                while matches!(child.try_wait(), Ok(None)) {
                    if !matches!(
                        receiver.recv_timeout(Duration::from_millis(250)),
                        Err(mpsc::RecvTimeoutError::Timeout)
                    ) {
                        let _ = child.kill();
                        break;
                    }
                }
                let _ = child.wait();
            }
        }
        app.update(move |s, _| {
            if s.appsnap.request_id == id && s.appsnap.guide.take().is_some() {
                check(s, Check::Refresh);
            }
        });
    });
}

pub(crate) fn reset(s: &mut ShellState) {
    stop(s);
    s.appsnap.guide = None;
    s.appsnap.pending = None;
    s.appsnap.recording = false;
    s.appsnap.error.clear();
}

fn stop(s: &mut ShellState) {
    let state = &mut s.appsnap;
    state.generation = state.generation.wrapping_add(1);
    state.pipe = None;
    state.ready = false;
    state.retry = None;
    state.target = None;
    if let (Some(id), Some((_, app))) = (state.binding.take(), s.island.launch.as_ref()) {
        let _ = app.unregister_shortcut(id);
    }
}

pub(crate) fn reconcile(s: &mut ShellState, tx: &mut Tx) {
    if s.surface != "settings" || !matches!(s.settings_section.as_str(), "appsnap" | "computer") {
        s.appsnap.guide = None;
    }
    if s.surface != "settings" || s.settings_section != "appsnap" {
        s.appsnap.recording = false;
    }
    if s.settings_toggles.get("appsnap-enabled") != Some(&true) || !s.appsnap.granted() {
        if s.appsnap.pipe.is_some() || s.appsnap.binding.is_some() {
            stop(s);
        }
        if s.settings_toggles.get("appsnap-enabled") == Some(&true)
            && s.appsnap.permissions.is_none()
            && s.appsnap.error.is_empty()
        {
            check(s, Check::Refresh);
        }
        return;
    }
    if s.appsnap.pipe.is_some() {
        return;
    }
    if let Some(deadline) = s.appsnap.retry {
        if let Some(delay) = deadline.checked_duration_since(Instant::now()) {
            tx.wake_after(delay);
            return;
        }
        s.appsnap.retry = None;
        s.appsnap.error.clear();
    }
    if !s.appsnap.error.is_empty() {
        return;
    }
    let Some((path, app)) = s.island.launch.clone() else {
        return;
    };
    if let Some(chord) = &s.appsnap.shortcut {
        if !s.keybindings_loaded {
            return;
        }
        let result = chord.validate(&s.keybindings).and_then(|shortcut| {
            app.register_shortcut(shortcut, |s: &mut ShellState, _| {
                if let Some(pipe) = &s.appsnap.pipe {
                    let _ = pipe.try_send(());
                }
            })
            .map_err(|e| e.to_string())
        });
        match result {
            Ok(id) => s.appsnap.binding = Some(id),
            Err(error) => {
                s.appsnap.error = error;
                return;
            }
        }
    }
    s.appsnap.generation = s.appsnap.generation.wrapping_add(1);
    s.appsnap.pipe = Some(listener::start(
        path,
        app,
        s.appsnap.generation,
        s.appsnap.shortcut.is_some(),
    ));
}

pub(crate) fn key(s: &mut ShellState, ev: &rune::KeyEvent, tx: &mut Tx) -> bool {
    if !s.appsnap.recording || s.surface != "settings" || s.settings_section != "appsnap" {
        return false;
    }
    if ev.key == rune::Key::Escape && !ev.mods.logo && !ev.mods.ctrl && !ev.mods.alt {
        s.appsnap.recording = false;
        s.appsnap.error.clear();
        return true;
    }
    let Some(value) = crate::keybindings::shortcut_from_event_with_physical(ev, tx.physical_key())
    else {
        return true;
    };
    let result =
        shortcut::Chord::from_binding(&value).and_then(|c| c.validate(&s.keybindings).map(|_| c));
    match result {
        Ok(chord) => save_shortcut(s, Some(chord)),
        Err(error) => s.appsnap.error = error,
    }
    true
}

fn save_shortcut(s: &mut ShellState, chord: Option<shortcut::Chord>) {
    reset(s);
    s.appsnap.shortcut = chord;
    crate::preferences::save_appearance_settings(s);
}

pub(crate) fn default_shortcut(s: &mut ShellState) {
    save_shortcut(s, None)
}

pub(crate) fn shortcut_setting(s: &ShellState) -> Value {
    s.appsnap.shortcut.as_ref().map_or_else(
        || json!({"kind":"both-option-keys"}),
        |c| json!({"kind":"key-chord","modifier":c.modifier,"key":c.key}),
    )
}

pub(crate) fn load_shortcut(s: &mut ShellState, value: Option<&Value>) {
    s.appsnap.shortcut = value
        .filter(|v| v["kind"] == "key-chord")
        .and_then(|v| serde_json::from_value(v.clone()).ok());
}

fn cache() -> PathBuf {
    crate::desktop_identity::configured_home_dir().join("paste-cache")
}

fn window_label(source: &Value, app: &str, title: &str) -> String {
    let app = source[app]
        .as_str()
        .filter(|name| !name.is_empty())
        .unwrap_or("Window");
    match source[title]
        .as_str()
        .filter(|name| !name.is_empty() && *name != app)
    {
        Some(title) => format!("{app} — {title}"),
        None => app.into(),
    }
}

fn attach(s: &mut ShellState, thread: Option<String>, event: Value) {
    if thread
        .as_ref()
        .is_some_and(|id| !s.threads.iter().any(|row| row.id == *id))
    {
        commands::push_error_toast(s, "AppSnap", "The destination task is no longer available.");
        return;
    }
    if listener::valid_capture(&event, &cache()) && drafts::save(&event, &thread).is_err() {
        commands::push_error_toast(
            s,
            "AppSnap",
            "The capture is attached, but could not be saved for restart.",
        );
    }
    if insert(s, thread, event) && s.settings_toggles.get("appsnap-sound") == Some(&true) {
        play();
    }
}

fn insert(s: &mut ShellState, thread: Option<String>, event: Value) -> bool {
    let Some(name) = event["name"].as_str().map(str::to_owned) else {
        return false;
    };
    s.appsnap.sources.retain(|key, _| {
        s.attachments.contains(key)
            || s.split_chat
                .drafts
                .values()
                .any(|(_, names)| names.contains(key))
    });
    s.appsnap
        .icons
        .retain(|key, _| s.appsnap.sources.contains_key(key));
    if let Some(icon) = event["sourceAppIconDataUrl"]
        .as_str()
        .filter(|url| url.len() <= 256000 && url.starts_with("data:image/png;base64,"))
        .and_then(commands::fetch_plugin_logo_pixels)
    {
        s.appsnap.icons.insert(name.clone(), icon);
    }
    s.appsnap.sources.insert(name.clone(), event);
    let images = if s.selected_thread == thread {
        &mut s.attachments
    } else {
        &mut s.split_chat.drafts.entry(thread).or_default().1
    };
    if images.contains(&name) {
        return false;
    }
    images.push(name);
    true
}

pub(crate) fn windows(s: &mut ShellState, window: Option<u32>) {
    let Some((path, app)) = s.island.launch.clone() else {
        s.appsnap.window_status = "AppSnap requires the macOS desktop app.".into();
        return;
    };
    let thread = s.selected_thread.clone();
    if window.is_none() {
        s.appsnap.windows.clear();
        s.appsnap.window_status = "Loading windows…".into();
        s.appsnap.list_id = s.appsnap.list_id.wrapping_add(1);
    }
    let list_id = s.appsnap.list_id;
    std::thread::spawn(move || {
        let reply = listener::request(path, window);
        app.update(move |s, _| {
            if window.is_some() {
                match reply {
                    Ok(event) => attach(s, thread, event),
                    Err(error) => commands::push_error_toast(s, "AppSnap", &error),
                }
                return;
            }
            if list_id != s.appsnap.list_id || !s.extras_menu_open || s.extras_view != "windows" {
                return;
            }
            match reply {
                Ok(event) => {
                    s.appsnap.windows = event["windows"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|row| {
                            let id = u32::try_from(row["windowId"].as_u64()?).ok()?;
                            Some((id, window_label(row, "appName", "windowTitle")))
                        })
                        .collect();
                    s.appsnap.window_status = "No windows available.".into();
                }
                Err(error) => s.appsnap.window_status = error,
            }
        });
    });
}
