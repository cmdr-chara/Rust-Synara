//! Shared synchronous command execution boundary with a hard timeout, bounded
//! output capture, and process-tree teardown. Keep OS-specific termination
//! here rather than open-coding it in provider or GitHub callers.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CliOutputMode {
    Error,
    Truncate,
}

#[derive(Clone, Debug)]
pub(crate) struct CliCommandResult {
    pub(crate) code: i32,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

#[derive(Clone, Debug)]
pub(crate) struct CliCommandCapture {
    pub(crate) code: i32,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    pub(crate) timed_out: bool,
    pub(crate) stdout_truncated: bool,
    pub(crate) stderr_truncated: bool,
}

impl CliCommandCapture {
    fn into_basic(self) -> CliCommandResult {
        CliCommandResult {
            code: self.code,
            stdout: self.stdout,
            stderr: self.stderr,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum CliCommandError {
    /// Process creation failed; the payload is the operating-system error.
    Spawn(String),
    /// The process ran, but stdin/write or output-buffer enforcement failed.
    /// The payload is already in upstream process-runner message shape.
    Run(String),
    Internal(String),
}

impl CliCommandError {
    pub(crate) fn message(&self) -> &str {
        match self {
            Self::Spawn(message) | Self::Run(message) | Self::Internal(message) => message,
        }
    }
}

pub(crate) type CliOutputCallback =
    std::sync::Arc<std::sync::Mutex<dyn FnMut(&str, bool) + Send>>;
pub(crate) type CliCancellationToken = std::sync::Arc<std::sync::atomic::AtomicBool>;

#[derive(Clone, Copy, Debug)]
pub(crate) struct CliCommandOptions {
    pub(crate) max_buffer_bytes: usize,
    pub(crate) output_mode: CliOutputMode,
}

impl Default for CliCommandOptions {
    fn default() -> Self {
        Self {
            max_buffer_bytes: 8 * 1024 * 1024,
            output_mode: CliOutputMode::Error,
        }
    }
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
    match run_command_capture_with_timeout(command, timeout, None, CliCommandOptions::default()) {
        Ok(output) if output.timed_out => Ok(None),
        Ok(output) => Ok(Some(output.into_basic())),
        Err(error) => Err(error.message().to_string()),
    }
}

pub(crate) fn run_command_with_stdin_and_timeout(
    command: std::process::Command,
    timeout: std::time::Duration,
    stdin: String,
) -> Result<Option<CliCommandResult>, String> {
    match run_command_capture_with_timeout(
        command,
        timeout,
        Some(stdin),
        CliCommandOptions::default(),
    ) {
        Ok(output) if output.timed_out => Ok(None),
        Ok(output) => Ok(Some(output.into_basic())),
        Err(error) => Err(error.message().to_string()),
    }
}

fn command_label(command: &std::process::Command) -> String {
    let program = command.get_program().to_string_lossy();
    let args = command
        .get_args()
        .map(|arg| arg.to_string_lossy())
        .collect::<Vec<_>>();
    if args.is_empty() {
        program.into_owned()
    } else {
        format!("{} {}", program, args.join(" "))
    }
}

fn decode_output(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_string(),
        Err(error) if error.error_len().is_none() => {
            // Node's StringDecoder holds an incomplete trailing sequence instead
            // of turning it into U+FFFD when capture stops at the limit.
            String::from_utf8_lossy(&bytes[..error.valid_up_to()]).into_owned()
        }
        Err(_) => String::from_utf8_lossy(bytes).into_owned(),
    }
}

#[derive(Default)]
struct CaptureState {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    stdout_bytes: usize,
    stderr_bytes: usize,
    stdout_truncated: bool,
    stderr_truncated: bool,
    run_error: Option<String>,
}

#[derive(Clone, Copy)]
enum CaptureStream {
    Stdout,
    Stderr,
}

fn append_capture(
    state: &mut CaptureState,
    stream: &CaptureStream,
    chunk: &[u8],
    max_buffer_bytes: usize,
    output_mode: CliOutputMode,
    label: &str,
) -> bool {
    let (target, total, truncated, name) = match stream {
        CaptureStream::Stdout => (
            &mut state.stdout,
            &mut state.stdout_bytes,
            &mut state.stdout_truncated,
            "stdout",
        ),
        CaptureStream::Stderr => (
            &mut state.stderr,
            &mut state.stderr_bytes,
            &mut state.stderr_truncated,
            "stderr",
        ),
    };
    if output_mode == CliOutputMode::Truncate {
        let remaining = max_buffer_bytes.saturating_sub(*total);
        let accepted = remaining.min(chunk.len());
        target.extend_from_slice(&chunk[..accepted]);
        *total += accepted;
        if accepted < chunk.len() || (remaining == 0 && !chunk.is_empty()) {
            *truncated = true;
        }
        return false;
    }
    target.extend_from_slice(chunk);
    *total += chunk.len();
    if *total > max_buffer_bytes && state.run_error.is_none() {
        state.run_error = Some(format!(
            "{label} exceeded {name} buffer limit ({max_buffer_bytes} bytes)."
        ));
        return true;
    }
    false
}

fn spawn_capture_reader<R: std::io::Read + Send + 'static>(
    mut pipe: R,
    stream: CaptureStream,
    capture: std::sync::Arc<std::sync::Mutex<CaptureState>>,
    label: String,
    pid: u32,
    options: CliCommandOptions,
    output_callback: Option<CliOutputCallback>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut buffer = [0_u8; 8192];
        loop {
            match pipe.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => {
                    let should_kill = {
                        let mut state = match capture.lock() {
                            Ok(state) => state,
                            Err(_) => break,
                        };
                        append_capture(
                            &mut state,
                            &stream,
                            &buffer[..read],
                            options.max_buffer_bytes,
                            options.output_mode,
                            &label,
                        )
                    };
                    if let Some(callback) = &output_callback {
                        let text = decode_output(&buffer[..read]);
                        let is_stderr = matches!(stream, CaptureStream::Stderr);
                        if let Ok(mut callback) = callback.lock() {
                            callback(&text, is_stderr);
                        }
                    }
                    if should_kill {
                        terminate_process_id(pid);
                    }
                }
                Err(_) => break,
            }
        }
    })
}

pub(crate) fn run_command_capture_with_timeout(
    command: std::process::Command,
    timeout: std::time::Duration,
    stdin: Option<String>,
    options: CliCommandOptions,
) -> Result<CliCommandCapture, CliCommandError> {
    run_command_capture_with_timeout_and_output_callback(command, timeout, stdin, options, None)
}

pub(crate) fn run_command_capture_with_timeout_and_output_callback(
    command: std::process::Command,
    timeout: std::time::Duration,
    stdin: Option<String>,
    options: CliCommandOptions,
    output_callback: Option<CliOutputCallback>,
) -> Result<CliCommandCapture, CliCommandError> {
    run_command_capture_with_timeout_output_and_cancellation(
        command,
        timeout,
        stdin,
        options,
        output_callback,
        None,
    )
}

pub(crate) fn run_command_capture_with_timeout_output_and_cancellation(
    mut command: std::process::Command,
    timeout: std::time::Duration,
    stdin: Option<String>,
    options: CliCommandOptions,
    output_callback: Option<CliOutputCallback>,
    cancellation: Option<CliCancellationToken>,
) -> Result<CliCommandCapture, CliCommandError> {
    enum CommandProbeEvent {
        SpawnError(String),
        Spawned(u32),
        Finished(Result<CliCommandCapture, CliCommandError>),
    }

    let label = command_label(&command);
    let (tx, rx) = std::sync::mpsc::channel();
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let worker_cancel = cancel.clone();
    let waiter_label = label.clone();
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

                let capture = std::sync::Arc::new(std::sync::Mutex::new(CaptureState::default()));
                let mut readers = Vec::new();
                if let Some(pipe) = child.stdout.take() {
                    readers.push(spawn_capture_reader(
                        pipe,
                        CaptureStream::Stdout,
                        capture.clone(),
                        label.clone(),
                        pid,
                        options,
                        output_callback.clone(),
                    ));
                }
                if let Some(pipe) = child.stderr.take() {
                    readers.push(spawn_capture_reader(
                        pipe,
                        CaptureStream::Stderr,
                        capture.clone(),
                        label.clone(),
                        pid,
                        options,
                        output_callback.clone(),
                    ));
                }

                if let Some(input) = stdin {
                    if let Some(mut pipe) = child.stdin.take() {
                        use std::io::Write;
                        if let Err(error) = pipe.write_all(input.as_bytes()) {
                            let should_kill = {
                                if let Ok(mut state) = capture.lock() {
                                    if state.run_error.is_none() {
                                        state.run_error = Some(format!(
                                            "Failed to write stdin for {label}: {error}"
                                        ));
                                    }
                                    true
                                } else {
                                    true
                                }
                            };
                            if should_kill {
                                terminate_process_id(pid);
                            }
                        }
                    }
                }

                let wait_result = child.wait();
                for reader in readers {
                    let _ = reader.join();
                }
                let result = match wait_result {
                    Ok(status) => match capture.lock() {
                        Ok(capture) => {
                            if let Some(error) = &capture.run_error {
                                Err(CliCommandError::Run(error.clone()))
                            } else {
                                Ok(CliCommandCapture {
                                    code: status.code().unwrap_or(-1),
                                    stdout: decode_output(&capture.stdout),
                                    stderr: decode_output(&capture.stderr),
                                    timed_out: false,
                                    stdout_truncated: capture.stdout_truncated,
                                    stderr_truncated: capture.stderr_truncated,
                                })
                            }
                        }
                        Err(_) => Err(CliCommandError::Internal(
                            "command output capture lock failed".to_string(),
                        )),
                    },
                    Err(error) => Err(CliCommandError::Internal(error.to_string())),
                };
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
                if let Ok(CommandProbeEvent::Finished(mut result)) =
                    rx.recv_timeout(std::time::Duration::from_secs(2))
                {
                    if let Ok(output) = &mut result {
                        output.timed_out = true;
                    }
                    return result;
                }
            }
            return Ok(CliCommandCapture {
                code: -1,
                stdout: String::new(),
                stderr: String::new(),
                timed_out: true,
                stdout_truncated: false,
                stderr_truncated: false,
            });
        }
        if cancellation
            .as_ref()
            .is_some_and(|token| token.load(std::sync::atomic::Ordering::SeqCst))
        {
            cancel.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Some(pid) = pid {
                terminate_process_id(pid);
            }
            let cleanup_deadline =
                std::time::Instant::now() + std::time::Duration::from_secs(2);
            loop {
                let now = std::time::Instant::now();
                if now >= cleanup_deadline {
                    break;
                }
                match rx.recv_timeout(cleanup_deadline - now) {
                    Ok(CommandProbeEvent::Spawned(spawned_pid)) => {
                        terminate_process_id(spawned_pid);
                    }
                    Ok(CommandProbeEvent::SpawnError(error)) => {
                        return Err(CliCommandError::Spawn(error));
                    }
                    Ok(CommandProbeEvent::Finished(result)) => return result,
                    Err(_) => break,
                }
            }
            return Err(CliCommandError::Run(format!(
                "Command cancelled before completion: {waiter_label}"
            )));
        }
        let remaining = deadline - now;
        let wait_slice = if cancellation.is_some() {
            remaining.min(std::time::Duration::from_millis(100))
        } else {
            remaining
        };
        match rx.recv_timeout(wait_slice) {
            Ok(CommandProbeEvent::SpawnError(error)) => {
                return Err(CliCommandError::Spawn(error));
            }
            Ok(CommandProbeEvent::Spawned(spawned_pid)) => {
                pid = Some(spawned_pid);
            }
            Ok(CommandProbeEvent::Finished(result)) => return result,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err(CliCommandError::Internal(
                    "provider command output pipe disconnected".to_string(),
                ));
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

    #[test]
    fn timeout_preserves_partial_output() {
        #[cfg(windows)]
        let mut command = {
            let mut command = std::process::Command::new("cmd.exe");
            command.args([
                "/C",
                "echo partial-out&& echo partial-err 1>&2&& ping -n 5 127.0.0.1 >nul",
            ]);
            command
        };
        #[cfg(not(windows))]
        let mut command = {
            let mut command = std::process::Command::new("sh");
            command.args(["-c", "echo partial-out; echo partial-err >&2; sleep 5"]);
            command
        };
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let output = run_command_capture_with_timeout(
            command,
            std::time::Duration::from_millis(400),
            None,
            CliCommandOptions::default(),
        )
        .unwrap();
        assert!(output.timed_out);
        assert!(output.stdout.contains("partial-out"), "{}", output.stdout);
        assert!(output.stderr.contains("partial-err"), "{}", output.stderr);
    }

    #[test]
    fn cancellation_token_terminates_a_running_command() {
        #[cfg(windows)]
        let mut command = {
            let mut command = std::process::Command::new("cmd.exe");
            command.args(["/C", "ping", "-n", "30", "127.0.0.1", ">nul"]);
            command
        };
        #[cfg(not(windows))]
        let mut command = {
            let mut command = std::process::Command::new("sh");
            command.args(["-c", "sleep 30"]);
            command
        };
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let cancellation: CliCancellationToken =
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancellation2 = cancellation.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(150));
            cancellation2.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        let started = std::time::Instant::now();
        let result = run_command_capture_with_timeout_output_and_cancellation(
            command,
            std::time::Duration::from_secs(10),
            None,
            CliCommandOptions::default(),
            None,
            Some(cancellation),
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(3),
            "cancellation did not stop the command promptly: {result:?}"
        );
        if let Ok(output) = result {
            assert!(!output.timed_out);
        }
    }

    #[test]
    fn truncate_mode_retains_bounded_output() {
        #[cfg(windows)]
        let mut command = {
            let mut command = std::process::Command::new("cmd.exe");
            command.args(["/C", "echo 123456789"]);
            command
        };
        #[cfg(not(windows))]
        let mut command = {
            let mut command = std::process::Command::new("sh");
            command.args(["-c", "echo 123456789"]);
            command
        };
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let output = run_command_capture_with_timeout(
            command,
            std::time::Duration::from_secs(3),
            None,
            CliCommandOptions {
                max_buffer_bytes: 5,
                output_mode: CliOutputMode::Truncate,
            },
        )
        .unwrap();
        assert_eq!(output.stdout, "12345");
        assert!(output.stdout_truncated);
    }

    #[test]
    fn error_mode_fails_when_output_exceeds_the_buffer() {
        #[cfg(windows)]
        let mut command = {
            let mut command = std::process::Command::new("cmd.exe");
            command.args(["/C", "echo 123456789"]);
            command
        };
        #[cfg(not(windows))]
        let mut command = {
            let mut command = std::process::Command::new("sh");
            command.args(["-c", "echo 123456789"]);
            command
        };
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let error = run_command_capture_with_timeout(
            command,
            std::time::Duration::from_secs(3),
            None,
            CliCommandOptions {
                max_buffer_bytes: 5,
                output_mode: CliOutputMode::Error,
            },
        )
        .unwrap_err();
        assert!(matches!(error, CliCommandError::Run(_)));
        assert!(error.message().contains("exceeded stdout buffer limit (5 bytes)"));
    }
}
