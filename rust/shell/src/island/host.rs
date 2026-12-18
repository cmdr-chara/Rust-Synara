//! AppSnap owns the macOS panel. Each launch gets its own command pipe and
//! generation so events left in the Rune queue can't reach a replacement.
use super::{event, ShellState};
use rune::AppHandle;
use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, SyncSender};
use std::time::{Duration, Instant};

pub(super) fn helper() -> Option<PathBuf> {
    if objc2_foundation::NSProcessInfo::processInfo()
        .operatingSystemVersion()
        .majorVersion
        < 13
    {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    let contents = exe.parent()?.parent()?;
    let path = if contents.ends_with("Contents") {
        contents.join("Helpers/synara-appsnap-helper")
    } else if cfg!(debug_assertions) {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../native/appsnap/build/synara-appsnap-helper")
    } else {
        return None;
    };
    path.is_file().then_some(path)
}

pub(super) fn start(
    path: PathBuf,
    app: AppHandle<ShellState>,
    generation: u64,
) -> SyncSender<Value> {
    let (tx, rx) = mpsc::sync_channel::<Value>(8);
    std::thread::spawn(move || {
        if let Ok(mut child) = Command::new(path)
            .arg("--island")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        {
            let mut input = child.stdin.take().expect("piped stdin");
            let output = child.stdout.take().expect("piped stdout");
            let reader = app.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(output).lines().map_while(Result::ok) {
                    let Ok(message) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    let app = reader.clone();
                    reader.update(move |s, tx| {
                        if s.island.generation == generation && s.island.pipe.is_some() {
                            event(s, tx, &app, message);
                        }
                    });
                }
            });
            let started = Instant::now();
            let mut active = false;
            while matches!(child.try_wait(), Ok(None)) {
                match rx.recv_timeout(Duration::from_millis(500)) {
                    Ok(command) => {
                        active = true;
                        if writeln!(input, "{command}").is_err() {
                            break;
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if !active && started.elapsed() > Duration::from_secs(10) {
                            break;
                        }
                    }
                }
            }
            drop(input);
            let _ = child.kill();
            let _ = child.wait();
        }
        app.update(move |s, tx| {
            if s.island.generation == generation && s.island.pipe.is_some() {
                super::stop(s);
                let pause = Duration::from_secs((1_u64 << s.island.failures.min(5)).min(30));
                s.island.failures = s.island.failures.saturating_add(1);
                s.island.retry = Some(Instant::now() + pause);
                tx.wake_after(pause);
            }
        });
    });
    tx
}
