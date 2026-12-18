//! Shared synchronous command execution boundary with a hard timeout, bounded
//! output capture, and process-tree teardown. Keep OS-specific termination
//! here rather than open-coding it in provider or GitHub callers.

use std::path::PathBuf;

#[cfg(windows)]
pub(crate) fn parse_windows_path_extensions(configured: &str) -> Vec<String> {
    let fallback = [".COM", ".EXE", ".BAT", ".CMD"];
    let mut out: Vec<String> = Vec::new();
    let source: Vec<String> = if configured.trim().is_empty() {
        fallback.iter().map(|ext| ext.to_string()).collect()
    } else {
        configured
            .split(';')
            .map(str::trim)
            .filter(|ext| !ext.is_empty())
            .map(|ext| {
                let upper = ext.to_ascii_uppercase();
                if upper.starts_with('.') { upper } else { format!(".{upper}") }
            })
            .collect()
    };
    for ext in source {
        if !out.iter().any(|existing| existing == &ext) {
            out.push(ext);
        }
    }
    if out.is_empty() {
        out.extend(fallback.iter().map(|ext| ext.to_string()));
    }
    out
}

#[cfg(windows)]
fn windows_path_extensions() -> Vec<String> {
    parse_windows_path_extensions(&std::env::var("PATHEXT").unwrap_or_default())
}

#[cfg(windows)]
pub(crate) fn parse_provider_windows_path_extensions(configured: &str) -> Vec<String> {
    parse_windows_path_extensions(configured)
}

#[cfg(windows)]
fn windows_executable_names(binary: &str) -> Vec<String> {
    let mut names = vec![binary.to_string()];
    let lower = binary.to_ascii_lowercase();
    for ext in windows_path_extensions() {
        if !lower.ends_with(&ext.to_ascii_lowercase()) {
            names.push(format!("{binary}{}", ext.to_ascii_lowercase()));
        }
    }
    names
}

fn executable_file_with_windows_extensions(
    path: &std::path::Path,
    #[cfg_attr(not(windows), allow(unused_variables))] windows_extensions: &[String],
) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        return metadata.permissions().mode() & 0o111 != 0;
    }
    #[cfg(windows)]
    {
        let Some(ext) = path.extension().and_then(|ext| ext.to_str()) else {
            return false;
        };
        let ext = format!(".{}", ext.to_ascii_uppercase());
        windows_extensions.iter().any(|candidate| candidate == &ext)
            || [".COM", ".EXE", ".BAT", ".CMD"]
                .iter()
                .any(|candidate| candidate == &ext)
    }
    #[cfg(not(any(unix, windows)))]
    {
        true
    }
}

pub(crate) fn is_executable_file(path: &std::path::Path) -> bool {
    #[cfg(windows)]
    {
        executable_file_with_windows_extensions(path, &windows_path_extensions())
    }
    #[cfg(not(windows))]
    {
        executable_file_with_windows_extensions(path, &[])
    }
}

pub(crate) fn provider_executable_file(path: &std::path::Path) -> bool {
    is_executable_file(path)
}

#[cfg(windows)]
pub(crate) fn provider_executable_file_with_extensions(
    path: &std::path::Path,
    extensions: &[String],
) -> bool {
    executable_file_with_windows_extensions(path, extensions)
}

pub(crate) fn executable_on_path(binary: &str) -> bool {
    if binary.contains('/') || binary.contains(char::from(92)) {
        return is_executable_file(std::path::Path::new(binary));
    }
    #[cfg(windows)]
    {
        return resolve_executable_on_path(binary).is_some();
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("PATH")
            .map(|paths| std::env::split_paths(&paths).any(|dir| is_executable_file(&dir.join(binary))))
            .unwrap_or(false)
    }
}

/// Create a provider child process. Windows npm/bun CLIs are often `.cmd`
/// shims and cannot be spawned directly by CreateProcess; route them through
/// cmd.exe while preserving piped stdio.
#[cfg(windows)]
pub(crate) fn resolve_executable_on_path(binary: &str) -> Option<PathBuf> {
    if binary.contains('/') || binary.contains(char::from(92)) {
        return is_executable_file(std::path::Path::new(binary)).then(|| PathBuf::from(binary));
    }
    let names = windows_executable_names(binary);
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths).find_map(|dir| {
            names
                .iter()
                .map(|name| dir.join(name))
                .find(|candidate| is_executable_file(candidate))
        })
    })
}

#[cfg(not(windows))]
pub(crate) fn resolve_executable_on_path(binary: &str) -> Option<PathBuf> {
    if binary.contains('/') {
        return is_executable_file(std::path::Path::new(binary)).then(|| PathBuf::from(binary));
    }
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|dir| dir.join(binary))
            .find(|candidate| is_executable_file(candidate))
    })
}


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

/// Terminate a background process and its descendants. Windows uses
/// `taskkill /T /F`; Unix walks the live process tree before killing leaves so
/// shell children cannot be reparented out of reach.
pub(crate) fn terminate_process_tree_id(pid: u32) {
    #[cfg(windows)]
    {
        terminate_process_id(pid);
    }
    #[cfg(not(windows))]
    {
        let mut system = sysinfo::System::new();
        system.refresh_processes();
        let mut children: std::collections::HashMap<u32, Vec<u32>> =
            std::collections::HashMap::new();
        for (child_pid, process) in system.processes() {
            let parent = process.parent().map(|parent| parent.as_u32()).unwrap_or(0);
            children.entry(parent).or_default().push(child_pid.as_u32());
        }
        let mut stack = vec![pid];
        let mut order = Vec::new();
        let mut seen = std::collections::HashSet::new();
        while let Some(current) = stack.pop() {
            if !seen.insert(current) {
                continue;
            }
            order.push(current);
            if let Some(descendants) = children.get(&current) {
                stack.extend(descendants.iter().copied());
            }
        }
        for target in order.into_iter().rev() {
            unsafe {
                libc::kill(target as i32, libc::SIGKILL);
            }
        }
    }
}

/// Spawn a detached background shell command. Windows follows the terminal
/// default shell (PowerShell, then ComSpec/cmd.exe fallback); Unix uses sh -c.
pub(crate) fn spawn_shell_child(
    command: &str,
    cwd: &std::path::Path,
    env: &[(String, String)],
) -> std::io::Result<std::process::Child> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        let comspec = std::env::var("ComSpec")
            .ok()
            .or_else(|| std::env::var("COMSPEC").ok());
        let mut attempts: Vec<(String, Vec<String>)> = Vec::new();
        let mut push_attempt = |program: String, args: Vec<String>| {
            if !attempts
                .iter()
                .any(|(existing, _)| existing.eq_ignore_ascii_case(&program))
            {
                attempts.push((program, args));
            }
        };
        push_attempt(
            "powershell.exe".to_string(),
            vec![
                "-NoProfile".to_string(),
                "-Command".to_string(),
                command.to_string(),
            ],
        );
        if let Some(comspec) = comspec {
            push_attempt(comspec, vec!["/C".to_string(), command.to_string()]);
        }
        push_attempt(
            "cmd.exe".to_string(),
            vec!["/C".to_string(), command.to_string()],
        );
        let mut last_error = None;
        for (program, args) in attempts {
            let mut cmd = std::process::Command::new(&program);
            cmd.args(&args);
            cmd.current_dir(cwd);
            for (key, value) in env {
                cmd.env(key, value);
            }
            cmd.stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .creation_flags(CREATE_NO_WINDOW);
            match cmd.spawn() {
                Ok(child) => return Ok(child),
                Err(error) => last_error = Some(error),
            }
        }
        Err(last_error
            .unwrap_or_else(|| std::io::Error::other("no shell available for dev server")))
    }
    #[cfg(not(windows))]
    {
        let mut cmd = std::process::Command::new("sh");
        cmd.arg("-c").arg(command);
        cmd.current_dir(cwd);
        for (key, value) in env {
            cmd.env(key, value);
        }
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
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

/// Mirrors Node's `StringDecoder("utf8")`: incomplete trailing sequences are
/// held across chunks and emitted as U+FFFD only when the stream ends.
#[derive(Default)]
struct StreamUtf8Decoder {
    pending: Vec<u8>,
}

impl StreamUtf8Decoder {
    fn decode_chunk(&mut self, input: &[u8], flush: bool) -> String {
        let mut bytes = std::mem::take(&mut self.pending);
        bytes.extend_from_slice(input);
        let mut output = String::new();
        let mut offset = 0;
        while offset < bytes.len() {
            match std::str::from_utf8(&bytes[offset..]) {
                Ok(text) => {
                    output.push_str(text);
                    break;
                }
                Err(error) => {
                    let valid_up_to = error.valid_up_to();
                    if valid_up_to > 0 {
                        if let Ok(text) =
                            std::str::from_utf8(&bytes[offset..offset + valid_up_to])
                        {
                            output.push_str(text);
                        }
                        offset += valid_up_to;
                    }
                    match error.error_len() {
                        Some(length) => {
                            output.push('\u{FFFD}');
                            offset += length;
                        }
                        None => {
                            if flush {
                                output.push('\u{FFFD}');
                            } else {
                                self.pending.extend_from_slice(&bytes[offset..]);
                            }
                            break;
                        }
                    }
                }
            }
        }
        output
    }

    fn write(&mut self, input: &[u8]) -> String {
        self.decode_chunk(input, false)
    }

    fn end(&mut self) -> String {
        self.decode_chunk(&[], true)
    }
}

fn decode_output(bytes: &[u8], truncated: bool) -> String {
    let mut decoder = StreamUtf8Decoder::default();
    let mut text = decoder.write(bytes);
    // Node skips `decoder.end()` when capture stopped at the byte limit so a
    // split trailing code point never turns into a replacement character.
    if !truncated {
        text.push_str(&decoder.end());
    }
    text
}

fn invoke_output_callback(callback: &CliOutputCallback, text: &str, is_stderr: bool) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut callback = match callback.lock() {
            Ok(callback) => callback,
            Err(poisoned) => poisoned.into_inner(),
        };
        callback(text, is_stderr);
    }));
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
        let is_stderr = matches!(stream, CaptureStream::Stderr);
        let mut observer_decoder = StreamUtf8Decoder::default();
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
                        let text = observer_decoder.write(&buffer[..read]);
                        if !text.is_empty() {
                            invoke_output_callback(callback, &text, is_stderr);
                        }
                    }
                    if should_kill {
                        terminate_process_id(pid);
                    }
                }
                Err(_) => break,
            }
        }
        if let Some(callback) = &output_callback {
            let text = observer_decoder.end();
            if !text.is_empty() {
                invoke_output_callback(callback, &text, is_stderr);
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
    command: std::process::Command,
    timeout: std::time::Duration,
    stdin: Option<String>,
    options: CliCommandOptions,
    output_callback: Option<CliOutputCallback>,
    cancellation: Option<CliCancellationToken>,
) -> Result<CliCommandCapture, CliCommandError> {
    run_command_capture(
        command,
        Some(timeout),
        stdin,
        options,
        output_callback,
        cancellation,
    )
}

/// Capture a command without a timeout, mirroring upstream `timeoutMs: null`.
/// Output bounds still apply.
pub(crate) fn run_command_capture_without_timeout(
    command: std::process::Command,
    stdin: Option<String>,
    options: CliCommandOptions,
) -> Result<CliCommandCapture, CliCommandError> {
    run_command_capture(command, None, stdin, options, None, None)
}

fn run_command_capture(
    mut command: std::process::Command,
    timeout: Option<std::time::Duration>,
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
    if cancellation
        .as_ref()
        .is_some_and(|token| token.load(std::sync::atomic::Ordering::SeqCst))
    {
        return Err(CliCommandError::Run(format!(
            "Command cancelled before completion: {label}"
        )));
    }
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
                                    stdout: decode_output(
                                        &capture.stdout,
                                        capture.stdout_truncated,
                                    ),
                                    stderr: decode_output(
                                        &capture.stderr,
                                        capture.stderr_truncated,
                                    ),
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

    let deadline = timeout.map(|timeout| std::time::Instant::now() + timeout);
    let mut pid = None;
    loop {
        let now = std::time::Instant::now();
        if let Some(deadline) = deadline {
            if now >= deadline {
                cancel.store(true, std::sync::atomic::Ordering::SeqCst);
                if let Some(pid) = pid {
                    // Descendants can keep the capture pipes open after the shell exits.
                    terminate_process_tree_id(pid);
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
        let event = match deadline {
            Some(deadline) => {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                let wait_slice = if cancellation.is_some() {
                    remaining.min(std::time::Duration::from_millis(100))
                } else {
                    remaining
                };
                rx.recv_timeout(wait_slice)
            }
            None if cancellation.is_some() => {
                rx.recv_timeout(std::time::Duration::from_millis(100))
            }
            None => rx
                .recv()
                .map_err(|_| std::sync::mpsc::RecvTimeoutError::Disconnected),
        };
        match event {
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

    #[cfg(windows)]
    #[test]
    fn windows_executable_resolution_accepts_backslash_cmd_paths() {
        let root = std::env::temp_dir().join(format!(
            "synara-process-command-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let command = root.join("probe.cmd");
        let plain = root.join("probe");
        let text = root.join("probe.txt");
        std::fs::write(&command, "@echo off\r\n").unwrap();
        std::fs::write(&plain, "").unwrap();
        std::fs::write(&text, "").unwrap();
        let command_string = command.to_string_lossy().replace('/', "\\");
        assert!(command_string.contains('\\'));
        assert!(executable_on_path(&command_string));
        assert!(!executable_on_path(&plain.to_string_lossy()));
        assert!(!executable_on_path(&text.to_string_lossy()));
        let names = windows_executable_names("probe");
        assert!(names.iter().any(|name| name == "probe.cmd"));
        assert!(names.iter().any(|name| name == "probe.exe"));
        let _ = std::fs::remove_dir_all(root);
    }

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

    #[test]
    fn streaming_decoder_matches_node_string_decoder_across_chunks() {
        let mut split = StreamUtf8Decoder::default();
        assert_eq!(split.write(&[0xe2]), "");
        assert_eq!(split.write(&[0x82, 0xac]), "€");
        assert_eq!(split.end(), "");

        let mut partial = StreamUtf8Decoder::default();
        assert_eq!(partial.write(&[0xe2, 0x82]), "");
        assert_eq!(partial.end(), "\u{FFFD}");

        let mut invalid = StreamUtf8Decoder::default();
        assert_eq!(invalid.write(&[0xe2, 0x82, 0xff]), "��");
        assert_eq!(invalid.end(), "");
    }

    #[test]
    fn captured_output_drops_only_truncated_trailing_sequences() {
        // Mirrors upstream: truncation at a byte cap never emits a replacement
        // character, while an intact stream ending mid-codepoint does.
        assert_eq!(decode_output(&[b'a', b'b', 0xe2, 0x82], true), "ab");
        assert_eq!(decode_output(&[0xe2], false), "\u{FFFD}");
        assert_eq!(decode_output(&[0xe2, 0x82, 0xac], false), "€");
    }

    #[test]
    fn output_observer_panics_do_not_break_capture() {
        #[cfg(windows)]
        let mut command = {
            let mut command = std::process::Command::new("cmd.exe");
            command.args(["/C", "echo observer-ok"]);
            command
        };
        #[cfg(not(windows))]
        let mut command = {
            let mut command = std::process::Command::new("sh");
            command.args(["-c", "echo observer-ok"]);
            command
        };
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let callback: CliOutputCallback =
            std::sync::Arc::new(std::sync::Mutex::new(|_chunk: &str, _stderr: bool| {
                panic!("observer failed");
            }));
        let output = run_command_capture_with_timeout_and_output_callback(
            command,
            std::time::Duration::from_secs(3),
            None,
            CliCommandOptions::default(),
            Some(callback),
        )
        .unwrap();
        assert_eq!(output.code, 0);
        assert!(output.stdout.contains("observer-ok"), "{}", output.stdout);
    }

    #[test]
    fn pre_cancelled_token_rejects_without_spawning() {
        let root = std::env::temp_dir().join(format!(
            "synara-process-cancel-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&root).unwrap();
        let marker = root.join("spawned");
        let marker_arg = marker.to_string_lossy().to_string();
        #[cfg(windows)]
        let mut command = {
            let mut command = std::process::Command::new("cmd.exe");
            command.args(["/C", &format!("echo ran> \"{marker_arg}\"")]);
            command
        };
        #[cfg(not(windows))]
        let mut command = {
            let mut command = std::process::Command::new("sh");
            command.args(["-c", &format!("echo ran > \"{marker_arg}\"")]);
            command
        };
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let cancellation: CliCancellationToken =
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let error = run_command_capture_with_timeout_output_and_cancellation(
            command,
            std::time::Duration::from_secs(3),
            None,
            CliCommandOptions::default(),
            None,
            Some(cancellation),
        )
        .unwrap_err();
        assert!(matches!(error, CliCommandError::Run(_)));
        assert!(error.message().contains("cancelled"));
        assert!(!marker.exists(), "cancelled command must not spawn");
        let _ = std::fs::remove_dir_all(root);
    }
}
