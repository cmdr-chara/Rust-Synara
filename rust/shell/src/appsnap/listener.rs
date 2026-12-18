use super::*;
use std::io::{BufRead, BufReader, Write};
use std::process::Stdio;
use std::sync::mpsc::{self, RecvTimeoutError};

fn launch(path: PathBuf, external: bool) -> std::io::Result<std::process::Child> {
    let mut command = Command::new(path);
    let cache = cache();
    let bundle = crate::desktop_identity::bundle_id().unwrap_or_else(|| "dev.synara.shell".into());
    command
        .arg("--watch")
        .arg("--output-dir")
        .arg(&cache)
        .arg("--excluded-bundle-id")
        .arg(bundle);
    if external {
        command.arg("--external-trigger");
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
}

pub(super) fn valid_capture(event: &Value, dir: &Path) -> bool {
    let (Some(name), Some(id), Some(path)) = (
        event["name"].as_str(),
        event["id"].as_str(),
        event["path"].as_str(),
    ) else {
        return false;
    };
    if uuid::Uuid::parse_str(id).is_err() || name != format!("appsnap-{id}.png") {
        return false;
    }
    let file = dir.join(name);
    Path::new(path) == file
        && file
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.len() > 0)
}

// A composer request can run even with the global shortcut turned off. Keep
// this helper alive only for the requested operation, without a key monitor.
pub(super) fn request(path: PathBuf, window: Option<u32>) -> Result<Value, String> {
    let id = uuid::Uuid::new_v4().to_string();
    let line = match window {
        Some(window) => format!("capture-window {id} {window}"),
        None => format!("list-windows {id}"),
    };
    let mut child = launch(path, true).map_err(|e| e.to_string())?;
    let (send, receive) = mpsc::sync_channel(1);
    if let (Some(mut input), Some(output)) = (child.stdin.take(), child.stdout.take()) {
        std::thread::spawn(move || {
            if writeln!(input, "{line}").is_err() {
                return;
            }
            for line in BufReader::new(output).lines().map_while(Result::ok) {
                let Ok(event) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                match event["type"].as_str() {
                    Some("error") => {}
                    Some("windows") if window.is_none() && event["requestId"] == id => {}
                    Some("captured")
                        if window.is_some()
                            && event["id"] == id
                            && valid_capture(&event, &cache()) => {}
                    _ => continue,
                }
                let _ = send.send(event);
                break;
            }
        });
    }
    let event = receive.recv_timeout(Duration::from_secs(15));
    let _ = child.kill();
    let _ = child.wait();
    let reply = event.map_err(|_| "The AppSnap helper did not return a result.")?;
    if reply["type"] == "error" {
        return Err(reply["message"]
            .as_str()
            .unwrap_or("Window capture failed.")
            .into());
    }
    Ok(reply)
}

pub(super) fn start(
    path: PathBuf,
    app: AppHandle<ShellState>,
    generation: u64,
    external: bool,
) -> SyncSender<()> {
    let (send, receive) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let cache = cache();
        let mut child = launch(path, external);
        if let Ok(child) = &mut child {
            let reader = app.clone();
            if let Some(output) = child.stdout.take() {
                std::thread::spawn(move || {
                    for line in BufReader::new(output).lines().map_while(Result::ok) {
                        let Ok(event) = serde_json::from_str::<Value>(&line) else {
                            continue;
                        };
                        if event["type"] == "captured" && !valid_capture(&event, &cache) {
                            continue;
                        }
                        reader.update(move |s, tx| {
                            if s.appsnap.generation == generation {
                                handle(s, event, tx);
                            }
                        });
                    }
                });
            }
            let mut input = child.stdin.take().unwrap();
            while matches!(child.try_wait(), Ok(None)) {
                match receive.recv_timeout(Duration::from_millis(250)) {
                    Ok(()) => {
                        if writeln!(input, "trigger").is_err() {
                            break;
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
            drop(input);
            let _ = child.kill();
            let _ = child.wait();
        }
        app.update(move |s, tx| {
            if s.appsnap.generation != generation {
                return;
            }
            stop(s);
            s.appsnap.error = "Capture listener stopped. Reconnecting…".into();
            let delay = Duration::from_secs(5);
            s.appsnap.retry = Some(Instant::now() + delay);
            tx.wake_after(delay);
        });
    });
    send
}

fn handle(s: &mut ShellState, event: Value, tx: &mut Tx) {
    let id = event["id"].as_str().unwrap_or_default();
    match event["type"].as_str() {
        Some("ready") => s.appsnap.ready = true,
        Some("triggered") => {
            let thread = s
                .appsnap
                .recent
                .as_ref()
                .filter(|(at, _)| at.elapsed() <= Duration::from_secs(60))
                .and_then(|(_, thread)| thread.clone())
                .filter(|id| s.threads.iter().any(|t| &t.id == id));
            s.appsnap.target = Some((id.to_owned(), thread));
        }
        Some("captured") => {
            let Some((_, thread)) = s.appsnap.target.take_if(|(key, _)| key == id) else {
                return;
            };
            if thread.is_none()
                && s.selected_thread.is_some()
                && s.appsnap
                    .recent
                    .as_ref()
                    .is_none_or(|(at, _)| at.elapsed() > Duration::from_secs(60))
            {
                crate::open_new_chat_landing(s);
            }
            if s.selected_thread == thread {
                s.surface = "chat".into();
                s.appsnap.interact(thread.clone());
                tx.focus("prompt", false);
            }
            attach(s, thread, event);
        }
        Some("error") => {
            s.appsnap.target.take_if(|(key, _)| key == id);
            let message = event["message"]
                .as_str()
                .unwrap_or("Could not capture the window.");
            commands::push_error_toast(s, "AppSnap", message);
            if matches!(
                event["code"].as_str(),
                Some("input-monitoring-required" | "screen-recording-required")
            ) {
                check(s, Check::Refresh);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captures_must_match_the_helper_id_and_private_cache() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&dir).unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        let name = format!("appsnap-{id}.png");
        let file = dir.join(&name);
        let mut event = json!({"name":name,"path":file,"id":id});
        assert!(!valid_capture(&event, &dir));
        std::fs::write(&file, b"fixture").unwrap();
        assert!(valid_capture(&event, &dir));
        event["path"] = json!(dir.join("other.png"));
        assert!(!valid_capture(&event, &dir));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn capture_keeps_its_original_draft_after_switching_threads() {
        let mut s = ShellState::default();
        s.settings_toggles.insert("appsnap-sound".into(), false);
        s.threads.push(crate::state::ThreadRow {
            id: "first".into(),
            ..Default::default()
        });
        s.selected_thread = Some("other".into());
        let event = json!({"name":"appsnap-test.png","sourceAppName":"Preview","sourceWindowTitle":"Diagram"});
        attach(&mut s, Some("first".into()), event.clone());
        attach(&mut s, Some("first".into()), event);
        assert!(s.attachments.is_empty());
        assert_eq!(
            s.split_chat.drafts[&Some("first".into())].1,
            ["appsnap-test.png"]
        );
        assert_eq!(
            s.appsnap.attachment_label("appsnap-test.png").as_deref(),
            Some("Preview — Diagram")
        );
    }
}
