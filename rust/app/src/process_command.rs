//! Shared synchronous command execution boundary with a hard timeout and
//! process-tree teardown. Keep OS-specific process termination here rather
//! than open-coding it in provider or GitHub callers.

#[derive(Clone, Debug)]
pub(crate) struct CliCommandResult {
    pub(crate) code: i32,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

pub(crate) fn terminate_process_id(pid: u32) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(0x08000000)
            .output();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("kill")
            .args(["-9", &pid.to_string()])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output();
    }
}

pub(crate) fn run_command_with_timeout(
    command: std::process::Command,
    timeout: std::time::Duration,
) -> Result<Option<CliCommandResult>, String> {
    run_command_with_timeout_inner(command, timeout, None)
}

pub(crate) fn run_command_with_stdin_and_timeout(
    command: std::process::Command,
    timeout: std::time::Duration,
    stdin: String,
) -> Result<Option<CliCommandResult>, String> {
    run_command_with_timeout_inner(command, timeout, Some(stdin))
}

fn run_command_with_timeout_inner(
    mut command: std::process::Command,
    timeout: std::time::Duration,
    stdin: Option<String>,
) -> Result<Option<CliCommandResult>, String> {
    enum CommandProbeEvent {
        SpawnError(String),
        Spawned(u32),
        Finished(Result<std::process::Output, String>),
    }

    // Even `CreateProcess` can remain stuck in the OS loader/compatibility
    // path for a corrupt executable on Windows. The upstream health probe has
    // one timeout around the whole command attempt, so spawn happens on the
    // helper thread too; otherwise that OS-level hang would poison the shared
    // provider refresh forever.
    let (tx, rx) = std::sync::mpsc::channel();
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let worker_cancel = cancel.clone();
    std::thread::spawn(move || {
        match command.spawn() {
            Ok(mut child) => {
                let pid = child.id();
                if tx.send(CommandProbeEvent::Spawned(pid)).is_err() {
                    let _ = child.kill();
                    let _ = child.wait();
                    return;
                }
                if worker_cancel.load(std::sync::atomic::Ordering::SeqCst) {
                    let _ = child.kill();
                }
                if let Some(input) = stdin {
                    if let Some(mut pipe) = child.stdin.take() {
                        use std::io::Write;
                        let _ = pipe.write_all(input.as_bytes());
                    }
                }
                let result = child
                    .wait_with_output()
                    .map_err(|error| error.to_string());
                let _ = tx.send(CommandProbeEvent::Finished(result));
            }
            Err(error) => {
                let _ = tx.send(CommandProbeEvent::SpawnError(error.to_string()));
            }
        }
    });

    let deadline = std::time::Instant::now() + timeout;
    let mut pid = None;
    loop {
        let now = std::time::Instant::now();
        if now >= deadline {
            cancel.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Some(pid) = pid {
                terminate_process_id(pid);
                let _ = rx.recv_timeout(std::time::Duration::from_secs(2));
            }
            return Ok(None);
        }
        match rx.recv_timeout(deadline - now) {
            Ok(CommandProbeEvent::SpawnError(error)) => return Err(error),
            Ok(CommandProbeEvent::Spawned(spawned_pid)) => {
                pid = Some(spawned_pid);
            }
            Ok(CommandProbeEvent::Finished(Ok(output))) => {
                return Ok(Some(CliCommandResult {
                    code: output.status.code().unwrap_or(-1),
                    stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                    stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
                }));
            }
            Ok(CommandProbeEvent::Finished(Err(error))) => return Err(error),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                cancel.store(true, std::sync::atomic::Ordering::SeqCst);
                if let Some(pid) = pid {
                    terminate_process_id(pid);
                    let _ = rx.recv_timeout(std::time::Duration::from_secs(2));
                }
                return Ok(None);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err("provider command output pipe disconnected".to_string());
            }
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stdin_reaches_command_and_output_is_captured() {
        #[cfg(windows)]
        let mut command = {
            let mut command = std::process::Command::new("cmd.exe");
            command.args(["/C", "findstr", "stdin-probe"]);
            command
        };
        #[cfg(not(windows))]
        let mut command = {
            let mut command = std::process::Command::new("sh");
            command.args(["-c", "cat"]);
            command
        };
        command
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let output = run_command_with_stdin_and_timeout(
            command,
            std::time::Duration::from_secs(3),
            "stdin-probe\n".to_string(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(output.code, 0, "stderr: {}", output.stderr);
        assert!(output.stdout.contains("stdin-probe"), "{}", output.stdout);
    }

    #[test]
    fn timeout_terminates_a_hung_command() {
        #[cfg(windows)]
        let mut command = {
            let mut command = std::process::Command::new("cmd.exe");
            command.args(["/C", "ping", "-n", "5", "127.0.0.1", ">nul"]);
            command
        };
        #[cfg(not(windows))]
        let mut command = {
            let mut command = std::process::Command::new("sh");
            command.args(["-c", "sleep 5"]);
            command
        };
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let started = std::time::Instant::now();
        let output = run_command_with_timeout(command, std::time::Duration::from_millis(300)).unwrap();
        assert!(output.is_none());
        assert!(started.elapsed() < std::time::Duration::from_secs(4));
    }
}
