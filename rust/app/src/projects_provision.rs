//! `projects.provisionFromGitHub` — clone a GitHub repository into the
//! chosen parent directory, register it as a project, and stream upstream
//! provisioning progress. Checkout mutation is staged beside the destination
//! so failed clones never leave a partial workspace at the requested path.

use regex::Regex;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex};

use crate::process_command::{
    CliCommandOptions, CliOutputCallback, CliOutputMode,
    run_command_capture_with_timeout_output_and_cancellation,
};
use crate::todo::WsErr;

const CLONE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30 * 60);
const CLONE_OUTPUT_LIMIT_BYTES: usize = 2 * 1024 * 1024;
const VERIFY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
const VERIFY_OUTPUT_LIMIT_BYTES: usize = 64 * 1024;
const MAX_CLONE_PROGRESS_MESSAGE_CHARS: usize = 240;
const CLONE_SLOTS_LIMIT: usize = 2;

pub(crate) type ProvisionProgress = Arc<Mutex<dyn FnMut(Value) + Send>>;
pub(crate) type ProvisionCancellation = Arc<AtomicBool>;

static PROVISION_CANCELLATIONS: LazyLock<Mutex<HashMap<String, ProvisionCancellation>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub(crate) fn begin_stream_cancellation(stream_key: &str) -> ProvisionCancellation {
    let token = Arc::new(AtomicBool::new(false));
    if let Ok(mut tokens) = PROVISION_CANCELLATIONS.lock() {
        tokens.insert(stream_key.to_string(), token.clone());
    }
    token
}

pub(crate) fn end_stream_cancellation(stream_key: &str) {
    if let Ok(mut tokens) = PROVISION_CANCELLATIONS.lock() {
        tokens.remove(stream_key);
    }
}

pub(crate) fn cancel_stream(stream_key: &str) {
    let token = PROVISION_CANCELLATIONS
        .lock()
        .ok()
        .and_then(|mut tokens| tokens.remove(stream_key));
    if let Some(token) = token {
        token.store(true, Ordering::SeqCst);
    }
}

#[derive(Clone)]
struct ProvisionInput {
    operation_id: String,
    repository_input: String,
    destination_parent_input: String,
    directory_name_input: String,
    command_id: String,
    project_id: String,
    new_project_space_id: Option<String>,
    default_model_selection: Value,
    created_at: String,
}

struct Checkout {
    repository: String,
    workspace_root: String,
    checkout: &'static str,
    recovery_path: Option<PathBuf>,
}

pub fn handles(tag: &str) -> bool {
    tag == "projects.provisionFromGitHub"
}

/// Compatibility for non-streaming native callers. The websocket relay uses
/// `handle_streaming`, which is the upstream wire shape.
pub fn handle(_tag: &str, payload: &Value) -> Result<Value, WsErr> {
    let progress: ProvisionProgress = Arc::new(Mutex::new(|_| {}));
    provision_and_register(payload, progress, Arc::new(AtomicBool::new(false)))
}

pub fn handle_streaming(
    payload: &Value,
    progress: ProvisionProgress,
    cancellation: ProvisionCancellation,
) -> Result<(), WsErr> {
    provision_and_register(payload, progress, cancellation).map(|_| ())
}

fn provision_and_register(
    payload: &Value,
    progress: ProvisionProgress,
    cancellation: ProvisionCancellation,
) -> Result<Value, WsErr> {
    let input = input_from_payload(payload)?;
    let checkout = provision_checkout(&input, &progress, &cancellation)?;
    let result = register_checkout(&input, &checkout, &progress)?;
    publish(
        &progress,
        json!({
            "operationId": input.operation_id,
            "kind": "completed",
            "result": result,
        }),
    );
    Ok(result)
}

fn input_from_payload(payload: &Value) -> Result<ProvisionInput, WsErr> {
    if !payload.is_object() {
        return Err(WsErr(
            "provisioning input must be an object".to_string(),
            Some("VALIDATION"),
        ));
    }
    if !payload
        .as_object()
        .is_some_and(|object| object.contains_key("newProjectSpaceId"))
    {
        return Err(WsErr(
            "newProjectSpaceId is required".to_string(),
            Some("VALIDATION"),
        ));
    }
    let new_project_space_id = match payload.get("newProjectSpaceId") {
        Some(Value::Null) => None,
        Some(Value::String(value)) if !value.trim().is_empty() => Some(value.trim().to_string()),
        _ => {
            return Err(WsErr(
                "newProjectSpaceId must be a non-empty string or null".to_string(),
                Some("VALIDATION"),
            ));
        }
    };
    let default_model_selection = normalize_model_selection(
        payload
            .get("defaultModelSelection")
            .ok_or_else(|| {
                WsErr(
                    "defaultModelSelection is required".to_string(),
                    Some("VALIDATION"),
                )
            })?,
    )?;
    Ok(ProvisionInput {
        operation_id: bounded_str_req(payload, "operationId", 128)?,
        repository_input: bounded_str_req(payload, "repository", 512)?,
        destination_parent_input: bounded_str_req(payload, "destinationParent", 4096)?,
        directory_name_input: bounded_str_req(payload, "directoryName", 255)?,
        command_id: str_req(payload, "commandId")?,
        project_id: str_req(payload, "projectId")?,
        new_project_space_id,
        default_model_selection,
        created_at: string_req(payload, "createdAt")?,
    })
}

fn publish(progress: &ProvisionProgress, event: Value) {
    if let Ok(mut publish) = progress.lock() {
        publish(event);
    }
}

fn publish_phase(
    progress: &ProvisionProgress,
    operation_id: &str,
    phase: &str,
    message: impl Into<String>,
) {
    publish(
        progress,
        json!({
            "operationId": operation_id,
            "kind": "phase",
            "phase": phase,
            "message": message.into(),
        }),
    );
}

fn provision_checkout(
    input: &ProvisionInput,
    progress: &ProvisionProgress,
    cancellation: &ProvisionCancellation,
) -> Result<Checkout, WsErr> {
    publish_phase(
        progress,
        &input.operation_id,
        "validating",
        "Validating repository",
    );
    let Some(repository) = parse_github_repository_input(&input.repository_input) else {
        return Err(provisioning_error(
            "INVALID_REPOSITORY",
            "Enter a GitHub repository as `owner/repository` or a GitHub.com repository URL.",
        ));
    };
    let Some(directory_name) = normalize_project_directory_name(&input.directory_name_input) else {
        return Err(provisioning_error(
            "INVALID_DESTINATION",
            "Choose a valid folder name without path separators or reserved characters.",
        ));
    };
    let expanded_parent = expand_home(&input.destination_parent_input);
    if !is_absolute_upstream(&expanded_parent) {
        return Err(provisioning_error(
            "INVALID_DESTINATION",
            "Choose an absolute destination folder on the Synara server.",
        ));
    }
    let parent_path = resolve_upstream_path(&expanded_parent);
    if !parent_path.is_dir() {
        return Err(provisioning_error(
            "INVALID_DESTINATION",
            "The destination folder does not exist or is not a directory.",
        ));
    }
    let parent = parent_path
        .canonicalize()
        .map(normalize_real_path)
        .map_err(|_| {
            provisioning_error(
                "INVALID_DESTINATION",
                "The destination folder could not be resolved.",
            )
        })?;
    let dest = parent.join(&directory_name);
    let workspace_root = dest.to_string_lossy().to_string();

    let lock_key = crate::orchestration_engine::normalize_root_pub(&workspace_root);
    let destination_lock = destination_lock_entry(&lock_key);
    let provisioning_result = match lock_destination_cancelable(
        &destination_lock.mutex,
        cancellation,
    ) {
        Err(error) => Err(error),
        Ok(destination_guard) => {
            let result = (|| {
                if let Some(existing) =
                    inspect_existing_destination(&dest, &repository, &workspace_root, cancellation)?
                {
                    return Ok(existing);
                }

                publish_phase(
                    progress,
                    &input.operation_id,
                    "resolving-access",
                    "Resolving GitHub access",
                );
                let staging_path = parent.join(format!(
                    ".synara-clone-{}-{}",
                    std::process::id(),
                    crate::os_random::uuid_v4().replace('-', "")
                ));
                let mut promoted = false;
                let result = (|| {
                    publish_phase(
                        progress,
                        &input.operation_id,
                        "cloning",
                        format!("Cloning {repository}"),
                    );
                    {
                        let _slot = CloneSlot::acquire(cancellation)?;
                        clone_to_staging(
                            input,
                            &repository,
                            &parent,
                            &staging_path,
                            progress,
                            cancellation,
                        )?;
                    }

                    publish_phase(
                        progress,
                        &input.operation_id,
                        "verifying",
                        "Verifying checkout",
                    );
                    if !verify_checkout(&staging_path, &repository, cancellation)? {
                        return Err(provisioning_error(
                            "CLONE_FAILED",
                            "The cloned repository's origin does not match the requested GitHub repository.",
                        ));
                    }

                    if let Some(appeared) = inspect_existing_destination(
                        &dest,
                        &repository,
                        &workspace_root,
                        cancellation,
                    )? {
                        return Ok(appeared);
                    }

                    std::fs::rename(&staging_path, &dest).map_err(classify_promotion_failure)?;
                    promoted = true;
                    Ok(Checkout {
                        repository,
                        workspace_root,
                        checkout: "created",
                        recovery_path: Some(staging_path.clone()),
                    })
                })();
                if !promoted {
                    let _ = std::fs::remove_dir_all(&staging_path);
                }
                result
            })();
            drop(destination_guard);
            result
        }
    };
    release_destination_lock(&lock_key, &destination_lock);
    provisioning_result
}

pub(crate) fn canonicalize_project_workspace_root(
    workspace_root: &str,
    create_if_missing: bool,
) -> Result<String, WsErr> {
    let expanded = expand_home(workspace_root.trim());
    let resolved = resolve_upstream_path(&expanded);
    let normalized = resolved.to_string_lossy().to_string();
    if !resolved.exists() {
        if !create_if_missing {
            return Err(WsErr(
                format!("Project directory does not exist: {normalized}"),
                None,
            ));
        }
        std::fs::create_dir_all(&resolved).map_err(|_| {
            WsErr(
                format!("Failed to create project directory: {normalized}"),
                None,
            )
        })?;
        if !resolved.exists() {
            return Err(WsErr(
                format!("Failed to create project directory: {normalized}"),
                None,
            ));
        }
    }
    if !resolved.is_dir() {
        return Err(WsErr(
            format!("Project path is not a directory: {normalized}"),
            None,
        ));
    }
    Ok(resolved
        .canonicalize()
        .map(normalize_real_path)
        .unwrap_or(resolved)
        .to_string_lossy()
        .to_string())
}

fn register_checkout(
    input: &ProvisionInput,
    checkout: &Checkout,
    progress: &ProvisionProgress,
) -> Result<Value, WsErr> {
    publish_phase(
        progress,
        &input.operation_id,
        "registering",
        "Adding project to Synara",
    );
    let mut registration_committed = false;
    let registration = (|| {
        let workspace_root = canonicalize_project_workspace_root(&checkout.workspace_root, false)?;
        let existing = find_registered_project_id(&workspace_root)?;
        let project_id = if let Some(existing) = existing {
            existing
        } else {
            let title = Path::new(&checkout.workspace_root)
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_else(|| checkout.workspace_root.clone());
            let mut command = Map::new();
            command.insert("type".to_string(), json!("project.create"));
            command.insert("commandId".to_string(), json!(input.command_id));
            command.insert("projectId".to_string(), json!(input.project_id));
            command.insert("kind".to_string(), json!("project"));
            command.insert("title".to_string(), json!(title));
            command.insert("workspaceRoot".to_string(), json!(workspace_root.clone()));
            command.insert("createWorkspaceRootIfMissing".to_string(), json!(false));
            command.insert(
                "defaultModelSelection".to_string(),
                input.default_model_selection.clone(),
            );
            command.insert(
                "spaceId".to_string(),
                input
                    .new_project_space_id
                    .as_ref()
                    .map_or(Value::Null, |space| json!(space)),
            );
            command.insert("createdAt".to_string(), json!(input.created_at));
            match crate::orchestration_engine::project_create(&command) {
                Ok(_) => {
                    registration_committed = true;
                    input.project_id.clone()
                }
                Err(error) => {
                    if let Some(raced) = find_registered_project_id(&workspace_root)? {
                        raced
                    } else {
                        return Err(error);
                    }
                }
            }
        };
        Ok((project_id, workspace_root))
    })();

    let (project_id, workspace_root) = match registration {
        Ok(registration) => registration,
        Err(error) => {
            recover_unregistered_checkout(checkout, registration_committed);
            return Err(error);
        }
    };
    Ok(json!({
        "operationId": input.operation_id,
        "repository": checkout.repository,
        "workspaceRoot": workspace_root,
        "projectId": project_id,
        "checkout": checkout.checkout,
    }))
}

fn recover_unregistered_checkout(checkout: &Checkout, registration_committed: bool) {
    if checkout.checkout != "created" || registration_committed {
        return;
    }
    let Some(recovery_path) = &checkout.recovery_path else {
        return;
    };
    let _ = std::fs::rename(&checkout.workspace_root, recovery_path);
}

fn find_registered_project_id(workspace_root: &str) -> Result<Option<String>, WsErr> {
    let conn = crate::orchestration_engine::open_state_rw()?;
    let normalized = crate::orchestration_engine::normalize_root_pub(workspace_root);
    let mut statement = conn
        .prepare(
            "SELECT project_id, workspace_root, kind FROM projection_projects \
             WHERE deleted_at IS NULL ORDER BY rowid",
        )
        .map_err(|error| WsErr(error.to_string(), None))?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })
        .map_err(|error| WsErr(error.to_string(), None))?;
    for row in rows {
        let (project_id, root, kind) = row.map_err(|error| WsErr(error.to_string(), None))?;
        if kind.as_deref().unwrap_or("project") == "project"
            && crate::orchestration_engine::normalize_root_pub(&root) == normalized
        {
            return Ok(Some(project_id));
        }
    }
    Ok(None)
}

fn inspect_existing_destination(
    dest: &Path,
    repository: &str,
    workspace_root: &str,
    cancellation: &ProvisionCancellation,
) -> Result<Option<Checkout>, WsErr> {
    if !dest.exists() {
        return Ok(None);
    }
    if !dest.is_dir() {
        return Err(provisioning_error(
            "DESTINATION_CONFLICT",
            "The destination already exists and is not a directory. Choose another folder name.",
        ));
    }
    if !verify_checkout(dest, repository, cancellation)? {
        return Err(provisioning_error(
            "DESTINATION_CONFLICT",
            "The destination already contains different files or a different repository. Choose another folder name.",
        ));
    }
    Ok(Some(Checkout {
        repository: repository.to_string(),
        workspace_root: workspace_root.to_string(),
        checkout: "reused",
        recovery_path: None,
    }))
}

fn verify_checkout(
    workspace_root: &Path,
    expected_repository: &str,
    cancellation: &ProvisionCancellation,
) -> Result<bool, WsErr> {
    let mut command = Command::new("git");
    command
        .args(["remote", "get-url", "origin"])
        .current_dir(workspace_root)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let output = run_command_capture_with_timeout_output_and_cancellation(
        command,
        VERIFY_TIMEOUT,
        None,
        CliCommandOptions {
            max_buffer_bytes: VERIFY_OUTPUT_LIMIT_BYTES,
            output_mode: CliOutputMode::Error,
        },
        None,
        Some(cancellation.clone()),
    )
    .map_err(|error| {
        if cancellation.load(Ordering::SeqCst) {
            provisioning_interrupted()
        } else {
            classify_clone_failure(error.message(), false)
        }
    })?;
    if cancellation.load(Ordering::SeqCst) {
        return Err(provisioning_interrupted());
    }
    if output.timed_out {
        return Err(classify_clone_failure(
            "git remote get-url origin timed out.",
            false,
        ));
    }
    if output.code != 0 {
        let detail = format!("{}\n{}", output.stdout, output.stderr)
            .trim()
            .to_string();
        let lower = detail.to_lowercase();
        if lower.contains("not a git repository") || lower.contains("no such remote 'origin'") {
            return Ok(false);
        }
        let detail = if detail.is_empty() {
            format!("git exited with code {}.", output.code)
        } else {
            detail
        };
        return Err(classify_clone_failure(&detail, false));
    }
    Ok(
        crate::pull_requests::repo_from_remote_url(output.stdout.trim())
            .is_some_and(|actual| actual.eq_ignore_ascii_case(expected_repository)),
    )
}

fn clone_to_staging(
    input: &ProvisionInput,
    repository: &str,
    parent: &Path,
    staging_path: &Path,
    progress: &ProvisionProgress,
    cancellation: &ProvisionCancellation,
) -> Result<(), WsErr> {
    let on_output = clone_progress_output_callback(&input.operation_id, progress);
    let parent_text = parent.to_string_lossy().to_string();
    let viewer_args = vec![
        "api".to_string(),
        "user".to_string(),
        "--hostname".to_string(),
        "github.com".to_string(),
        "--jq".to_string(),
        ".login".to_string(),
    ];
    if cancellation.load(Ordering::SeqCst) {
        return Err(provisioning_interrupted());
    }
    let github_cli_ready =
        crate::github_inbox::gh_run_cancelable(&viewer_args, &parent_text, cancellation.clone())
            .ok()
            .is_some_and(|output| !output.stdout.trim().is_empty());
    if cancellation.load(Ordering::SeqCst) {
        return Err(provisioning_interrupted());
    }

    if github_cli_ready {
        let mut command = Command::new("gh");
        command
            .args([
                "repo",
                "clone",
                "--no-upstream",
                repository,
                &staging_path.to_string_lossy(),
                "--",
                "--progress",
            ])
            .current_dir(parent)
            .env("GCM_INTERACTIVE", "never")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("SSH_ASKPASS", "")
            .env("SSH_ASKPASS_REQUIRE", "never")
            .env("GH_HOST", "github.com")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        return run_clone_command(command, on_output, cancellation);
    }

    let url = format!("https://github.com/{repository}.git");
    let mut command = Command::new("git");
    command
        .args([
            "clone",
            "--progress",
            "--",
            &url,
            &staging_path.to_string_lossy(),
        ])
        .current_dir(parent)
        .env("GCM_INTERACTIVE", "never")
        .env("GIT_ASKPASS", "")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    run_clone_command(command, on_output, cancellation)
}

fn run_clone_command(
    command: Command,
    on_output: CliOutputCallback,
    cancellation: &ProvisionCancellation,
) -> Result<(), WsErr> {
    if cancellation.load(Ordering::SeqCst) {
        return Err(provisioning_interrupted());
    }
    let output = run_command_capture_with_timeout_output_and_cancellation(
        command,
        CLONE_TIMEOUT,
        None,
        CliCommandOptions {
            max_buffer_bytes: CLONE_OUTPUT_LIMIT_BYTES,
            output_mode: CliOutputMode::Truncate,
        },
        Some(on_output),
        Some(cancellation.clone()),
    )
    .map_err(|error| {
        if cancellation.load(Ordering::SeqCst) {
            provisioning_interrupted()
        } else {
            classify_clone_failure(error.message(), false)
        }
    })?;
    if cancellation.load(Ordering::SeqCst) {
        return Err(provisioning_interrupted());
    }
    if output.timed_out {
        return Err(classify_clone_failure("", true));
    }
    if output.code != 0 {
        let detail = format!("{}\n{}", output.stdout, output.stderr);
        return Err(classify_clone_failure(&detail, false));
    }
    Ok(())
}

fn clone_progress_output_callback(
    operation_id: &str,
    progress: &ProvisionProgress,
) -> CliOutputCallback {
    let operation_id = operation_id.to_string();
    let progress = progress.clone();
    let mut buffer = String::new();
    let mut last_message = String::new();
    Arc::new(Mutex::new(move |chunk: &str, _is_stderr: bool| {
        buffer.push_str(chunk);
        let mut parts: Vec<String> = buffer.split(['\r', '\n']).map(str::to_string).collect();
        buffer = parts.pop().unwrap_or_default();
        if buffer.encode_utf16().count() > 4_096 {
            buffer = utf16_suffix(&buffer, 4_096);
        }
        for part in parts {
            let Some(message) = safe_clone_progress_message(&part) else {
                continue;
            };
            if message == last_message {
                continue;
            }
            last_message = message.clone();
            publish(
                &progress,
                json!({
                    "operationId": operation_id,
                    "kind": "clone-progress",
                    "phase": "cloning",
                    "message": message,
                }),
            );
        }
    }))
}

fn safe_clone_progress_message(raw_line: &str) -> Option<String> {
    static ANSI: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new("\u{1b}\\[[0-?]*[ -/]*[@-~]").unwrap());
    static PROGRESS: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new("(?i)^(?:remote:\\s*)?(?:Enumerating objects|Counting objects|Compressing objects|Receiving objects|Resolving deltas|Updating files|Checking out files|Filtering content):").unwrap()
    });
    let without_ansi = ANSI.replace_all(raw_line, "");
    let normalized: String = without_ansi
        .chars()
        .filter(|c| {
            let code = *c as u32;
            !matches!(code, 0..=8 | 11 | 12 | 14..=31 | 127)
        })
        .collect();
    let normalized = normalized.trim();
    if !PROGRESS.is_match(normalized) {
        return None;
    }
    Some(utf16_prefix(
        normalized,
        MAX_CLONE_PROGRESS_MESSAGE_CHARS,
    ))
}

fn utf16_prefix(text: &str, max_units: usize) -> String {
    let mut units = 0;
    let mut end = text.len();
    for (index, ch) in text.char_indices() {
        let next = units + ch.len_utf16();
        if next > max_units {
            end = index;
            break;
        }
        units = next;
    }
    if units <= max_units && end == text.len() {
        return text.to_string();
    }
    text[..end].to_string()
}

fn utf16_suffix(text: &str, max_units: usize) -> String {
    let mut units = 0;
    let mut start = 0;
    for (index, ch) in text.char_indices().rev() {
        let next = units + ch.len_utf16();
        if next > max_units {
            start = index + ch.len_utf8();
            break;
        }
        units = next;
    }
    text[start..].to_string()
}

fn classify_clone_failure(detail: &str, configured_timeout: bool) -> WsErr {
    if configured_timeout {
        return provisioning_error(
            "CLONE_TIMEOUT",
            "The repository clone exceeded Synara's 30-minute limit. For very large repositories, clone it manually and add the local folder instead.",
        );
    }
    let lower = detail.to_lowercase();
    if lower.contains("repository not found")
        || lower.contains("could not resolve to a repository")
        || lower.contains("http 404")
    {
        return provisioning_error(
            "REPOSITORY_NOT_FOUND",
            "The GitHub repository was not found, or the current account cannot access it.",
        );
    }
    if lower.contains("authentication failed")
        || lower.contains("could not read username")
        || lower.contains("permission denied (publickey)")
        || lower.contains("not authenticated")
        || lower.contains("bad credentials")
        || lower.contains("http 401")
        || lower.contains("http 403")
        || lower.contains("returned error: 401")
        || lower.contains("returned error: 403")
        || lower.contains("401 unauthorized")
        || lower.contains("403 forbidden")
    {
        return provisioning_error(
            "AUTH_REQUIRED",
            "GitHub authentication is required. Sign in with `gh auth login` or configure Git credentials, then retry.",
        );
    }
    if lower.contains("could not resolve host")
        || lower.contains("failed to connect")
        || lower.contains("connection timed out")
        || lower.contains("network is unreachable")
        || lower.contains("connection reset")
        || lower.contains("timed out")
    {
        return provisioning_error(
            "NETWORK_ERROR",
            "Synara could not reach GitHub. Check the server's network connection and retry.",
        );
    }
    if lower.contains("no space left on device") || lower.contains("disk full") {
        return provisioning_error(
            "DISK_FULL",
            "The repository could not be cloned because the destination disk is full.",
        );
    }
    if lower.contains("permission denied") || lower.contains("operation not permitted") {
        return provisioning_error(
            "PERMISSION_DENIED",
            "Synara does not have permission to write to the selected destination.",
        );
    }
    provisioning_error(
        "CLONE_FAILED",
        "The GitHub repository could not be cloned. Check the repository and Git configuration, then retry.",
    )
}

fn classify_promotion_failure(error: std::io::Error) -> WsErr {
    match error.kind() {
        std::io::ErrorKind::AlreadyExists => provisioning_error(
            "DESTINATION_CONFLICT",
            "The destination appeared while the repository was cloning. Choose another folder name or retry after removing it.",
        ),
        std::io::ErrorKind::PermissionDenied => provisioning_error(
            "PERMISSION_DENIED",
            "Synara does not have permission to move the cloned repository into the selected destination.",
        ),
        _ => provisioning_error(
            "CLONE_FAILED",
            "The cloned repository could not be moved into the selected destination. Retry or choose another folder.",
        ),
    }
}

fn provisioning_error(code: &'static str, message: &'static str) -> WsErr {
    WsErr(message.to_string(), Some(code))
}

fn provisioning_interrupted() -> WsErr {
    WsErr(
        "GitHub project provisioning was interrupted.".to_string(),
        Some("INTERRUPTED"),
    )
}

struct DestinationLockEntry {
    mutex: Mutex<()>,
    users: AtomicUsize,
}

static DESTINATION_LOCKS: LazyLock<Mutex<HashMap<String, Arc<DestinationLockEntry>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn destination_lock_entry(key: &str) -> Arc<DestinationLockEntry> {
    let mut locks = DESTINATION_LOCKS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(entry) = locks.get(key) {
        entry.users.fetch_add(1, Ordering::SeqCst);
        return entry.clone();
    }
    let entry = Arc::new(DestinationLockEntry {
        mutex: Mutex::new(()),
        users: AtomicUsize::new(1),
    });
    locks.insert(key.to_string(), entry.clone());
    entry
}

fn release_destination_lock(key: &str, entry: &Arc<DestinationLockEntry>) {
    let mut locks = DESTINATION_LOCKS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let previous_users = entry.users.fetch_sub(1, Ordering::SeqCst);
    if previous_users == 1
        && locks
            .get(key)
            .is_some_and(|current| Arc::ptr_eq(current, entry))
    {
        locks.remove(key);
    }
}

static CLONE_SLOTS: std::sync::LazyLock<(Mutex<usize>, Condvar)> =
    std::sync::LazyLock::new(|| (Mutex::new(0), Condvar::new()));

struct CloneSlot;

impl CloneSlot {
    fn acquire(cancellation: &ProvisionCancellation) -> Result<Self, WsErr> {
        let (lock, condvar) = &*CLONE_SLOTS;
        let mut used = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if cancellation.load(Ordering::SeqCst) {
                return Err(provisioning_interrupted());
            }
            if *used < CLONE_SLOTS_LIMIT {
                *used += 1;
                return Ok(Self);
            }
            let (guard, _) = condvar
                .wait_timeout(used, std::time::Duration::from_millis(100))
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            used = guard;
        }
    }
}

fn lock_destination_cancelable<'a>(
    lock: &'a Mutex<()>,
    cancellation: &ProvisionCancellation,
) -> Result<std::sync::MutexGuard<'a, ()>, WsErr> {
    loop {
        if cancellation.load(Ordering::SeqCst) {
            return Err(provisioning_interrupted());
        }
        match lock.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                return Ok(poisoned.into_inner());
            }
            Err(std::sync::TryLockError::WouldBlock) => {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    }
}

impl Drop for CloneSlot {
    fn drop(&mut self) {
        let (lock, condvar) = &*CLONE_SLOTS;
        if let Ok(mut used) = lock.lock() {
            *used = used.saturating_sub(1);
            condvar.notify_one();
        }
    }
}

fn str_req(payload: &Value, k: &str) -> Result<String, WsErr> {
    payload
        .get(k)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .ok_or_else(|| WsErr(format!("{k} is required"), Some("VALIDATION")))
}

fn string_req(payload: &Value, k: &str) -> Result<String, WsErr> {
    payload
        .get(k)
        .and_then(|v| v.as_str())
        .map(String::from)
        .ok_or_else(|| WsErr(format!("{k} is required"), Some("VALIDATION")))
}

fn bounded_str_req(payload: &Value, k: &str, max_utf16_len: usize) -> Result<String, WsErr> {
    let raw = payload
        .get(k)
        .and_then(|v| v.as_str())
        .ok_or_else(|| WsErr(format!("{k} is required"), Some("VALIDATION")))?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(WsErr(format!("{k} is required"), Some("VALIDATION")));
    }
    if trimmed.encode_utf16().count() > max_utf16_len {
        return Err(WsErr(
            format!("{k} must be at most {max_utf16_len} characters"),
            Some("VALIDATION"),
        ));
    }
    Ok(trimmed.to_string())
}

fn model_selection_error() -> WsErr {
    WsErr(
        "defaultModelSelection is invalid".to_string(),
        Some("VALIDATION"),
    )
}

fn infer_provider_from_instance_id(instance_id: &str) -> Option<&'static str> {
    if matches!(
        instance_id,
        "codex" | "claudeAgent" | "cursor" | "antigravity" | "grok" | "droid" | "opencode"
            | "pi" | "devin" | "omp"
    ) {
        return Some(match instance_id {
            "codex" => "codex",
            "claudeAgent" => "claudeAgent",
            "cursor" => "cursor",
            "antigravity" => "antigravity",
            "grok" => "grok",
            "droid" => "droid",
            "opencode" => "opencode",
            "pi" => "pi",
            "devin" => "devin",
            "omp" => "omp",
            _ => unreachable!(),
        });
    }
    let lower = instance_id.to_ascii_lowercase();
    if lower.starts_with("claude") {
        Some("claudeAgent")
    } else if lower.starts_with("codex") {
        Some("codex")
    } else if lower.starts_with("cursor") {
        Some("cursor")
    } else if lower.starts_with("antigravity") || lower.starts_with("gemini") {
        Some("antigravity")
    } else if lower.starts_with("grok") {
        Some("grok")
    } else if lower.starts_with("droid") {
        Some("droid")
    } else if lower.starts_with("kilo")
        || lower.starts_with("opencode")
        || lower.starts_with("open_code")
    {
        Some("opencode")
    } else if lower.starts_with("omp") {
        Some("omp")
    } else if lower.starts_with("pi") {
        Some("pi")
    } else if lower.starts_with("devin") {
        Some("devin")
    } else {
        None
    }
}

fn infer_provider_from_model(model: &str) -> &'static str {
    let lower = model.to_ascii_lowercase();
    if lower.contains("claude")
        || lower.contains("sonnet")
        || lower.contains("opus")
        || lower.contains("haiku")
    {
        "claudeAgent"
    } else if lower.contains("gemini") {
        "antigravity"
    } else if lower.contains("grok") {
        "grok"
    } else if lower.contains("devin") {
        "devin"
    } else if lower.contains("opencode") || lower.contains("open_code") || lower.contains("kilo") {
        "opencode"
    } else if lower.contains("cursor") {
        "cursor"
    } else if lower.starts_with("pi/") || lower.contains("/pi/") {
        "pi"
    } else {
        "codex"
    }
}

fn default_model_for_provider(provider: &str) -> &'static str {
    match provider {
        "codex" => "gpt-6-astra",
        "claudeAgent" => "claude-sonnet-5",
        "cursor" => "auto",
        "devin" => "adaptive",
        "antigravity" => "Gemini 3.5 Flash",
        "grok" => "grok-4.6",
        "droid" => "claude-opus-4-8",
        "opencode" => "openai/gpt-5",
        "pi" => "openai/gpt-5.5",
        _ => "",
    }
}

fn valid_provider_instance_id(value: &str) -> bool {
    value.chars().count() <= 64
        && value.chars().next().is_some_and(|ch| ch.is_ascii_alphabetic())
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
}

fn copy_trimmed_string_option(
    source: &Map<String, Value>,
    out: &mut Map<String, Value>,
    key: &str,
) -> Result<(), WsErr> {
    if let Some(value) = source.get(key) {
        let Some(text) = value.as_str() else {
            return Err(model_selection_error());
        };
        let text = text.trim();
        if text.is_empty() {
            return Err(model_selection_error());
        }
        out.insert(key.to_string(), json!(text));
    }
    Ok(())
}

fn copy_string_option(
    source: &Map<String, Value>,
    out: &mut Map<String, Value>,
    key: &str,
) -> Result<(), WsErr> {
    if let Some(value) = source.get(key) {
        let Some(text) = value.as_str() else {
            return Err(model_selection_error());
        };
        out.insert(key.to_string(), json!(text));
    }
    Ok(())
}

fn copy_bool_option(
    source: &Map<String, Value>,
    out: &mut Map<String, Value>,
    key: &str,
) -> Result<(), WsErr> {
    if let Some(value) = source.get(key) {
        let Some(flag) = value.as_bool() else {
            return Err(model_selection_error());
        };
        out.insert(key.to_string(), json!(flag));
    }
    Ok(())
}

fn copy_enum_option(
    source: &Map<String, Value>,
    out: &mut Map<String, Value>,
    key: &str,
    allowed: &[&str],
) -> Result<(), WsErr> {
    if let Some(value) = source.get(key) {
        let Some(text) = value.as_str() else {
            return Err(model_selection_error());
        };
        if !allowed.contains(&text) {
            return Err(model_selection_error());
        }
        out.insert(key.to_string(), json!(text));
    }
    Ok(())
}

fn normalized_model_options(provider: &str, raw: Option<&Value>) -> Result<Option<Value>, WsErr> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let Some(source) = raw.as_object() else {
        return Err(model_selection_error());
    };
    let mut out = Map::new();
    match provider {
        "codex" => {
            copy_trimmed_string_option(source, &mut out, "reasoningEffort")?;
            copy_bool_option(source, &mut out, "fastMode")?;
            copy_enum_option(source, &mut out, "serviceTier", &["ultrafast"])?;
        }
        "claudeAgent" => {
            copy_bool_option(source, &mut out, "thinking")?;
            copy_enum_option(
                source,
                &mut out,
                "effort",
                &["low", "medium", "high", "xhigh", "max", "ultrathink", "ultracode"],
            )?;
            copy_bool_option(source, &mut out, "fastMode")?;
            copy_string_option(source, &mut out, "autoCompactWindow")?;
            copy_string_option(source, &mut out, "contextWindow")?;
        }
        "cursor" => {
            copy_trimmed_string_option(source, &mut out, "reasoningEffort")?;
            copy_bool_option(source, &mut out, "fastMode")?;
            copy_bool_option(source, &mut out, "thinking")?;
            copy_string_option(source, &mut out, "contextWindow")?;
        }
        "devin" => {
            copy_trimmed_string_option(source, &mut out, "reasoningEffort")?;
            copy_bool_option(source, &mut out, "fastMode")?;
            copy_bool_option(source, &mut out, "thinking")?;
            copy_trimmed_string_option(source, &mut out, "contextWindow")?;
            copy_trimmed_string_option(source, &mut out, "modelVariant")?;
        }
        "antigravity" | "droid" => {
            copy_trimmed_string_option(source, &mut out, "reasoningEffort")?;
        }
        "grok" => {
            copy_enum_option(
                source,
                &mut out,
                "reasoningEffort",
                &["none", "low", "medium", "high", "xhigh"],
            )?;
        }
        "opencode" => {
            copy_trimmed_string_option(source, &mut out, "variant")?;
            copy_trimmed_string_option(source, &mut out, "agent")?;
        }
        "pi" => {
            copy_enum_option(
                source,
                &mut out,
                "thinkingLevel",
                &["off", "minimal", "low", "medium", "high", "xhigh", "max"],
            )?;
        }
        "omp" => {
            copy_enum_option(
                source,
                &mut out,
                "thinkingLevel",
                &["off", "auto", "minimal", "low", "medium", "high", "xhigh", "max"],
            )?;
        }
        _ => {}
    }
    Ok(Some(Value::Object(out)))
}

pub(crate) fn normalize_model_selection(raw: &Value) -> Result<Value, WsErr> {
    let Some(source) = raw.as_object() else {
        return Err(model_selection_error());
    };
    let provider_value = source.get("provider").and_then(Value::as_str);
    let instance_value = source.get("instanceId").and_then(Value::as_str);
    let model_value = source.get("model").and_then(Value::as_str);
    let provider = if let Some(provider) = provider_value.filter(|provider| {
        matches!(
            *provider,
            "codex" | "claudeAgent" | "cursor" | "antigravity" | "grok" | "droid"
                | "opencode" | "pi" | "devin" | "omp"
        )
    }) {
        provider
    } else if let Some(migrated) = provider_value.and_then(|provider| match provider {
        "gemini" => Some("antigravity"),
        "kilo" => Some("opencode"),
        _ => None,
    }) {
        migrated
    } else if let Some(provider) = instance_value.and_then(infer_provider_from_instance_id) {
        provider
    } else if let Some(model) = model_value {
        infer_provider_from_model(model)
    } else {
        "codex"
    };
    let model = model_value
        .filter(|model| !model.trim().is_empty())
        .map(str::trim)
        .unwrap_or_else(|| default_model_for_provider(provider));
    if model.is_empty() {
        return Err(model_selection_error());
    }
    let instance_id = instance_value
        .filter(|instance| !instance.trim().is_empty())
        .map(str::trim)
        .unwrap_or(provider);
    if !valid_provider_instance_id(instance_id) {
        return Err(model_selection_error());
    }
    let mut normalized = Map::new();
    normalized.insert("provider".to_string(), json!(provider));
    normalized.insert("instanceId".to_string(), json!(instance_id));
    normalized.insert("model".to_string(), json!(model));
    if let Some(options) = normalized_model_options(provider, source.get("options"))? {
        normalized.insert("options".to_string(), options);
    }
    if provider == "claudeAgent" {
        if let Some(value) = source.get("supportsAutoMode") {
            let Some(flag) = value.as_bool() else {
                return Err(model_selection_error());
            };
            normalized.insert("supportsAutoMode".to_string(), json!(flag));
        }
    }
    Ok(Value::Object(normalized))
}

fn parse_github_repository_input(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if crate::pull_requests::valid_repo(trimmed) {
        return Some(trimmed.to_string());
    }
    let lower = trimmed.to_ascii_lowercase();
    let prefix = "https://github.com/";
    if !lower.starts_with(prefix) {
        return None;
    }
    let rest = &trimmed[prefix.len()..];
    if rest.chars().any(char::is_whitespace) {
        return None;
    }
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    let rest_lower = rest.to_ascii_lowercase();
    let rest = if rest_lower.ends_with(".git") {
        &rest[..rest.len() - ".git".len()]
    } else {
        rest
    };
    let mut parts = rest.split('/');
    if let (Some(owner), Some(name), None) = (parts.next(), parts.next(), parts.next()) {
        let candidate = format!("{owner}/{name}");
        if crate::pull_requests::valid_repo(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn normalize_project_directory_name(value: &str) -> Option<String> {
    let normalized = value.trim();
    if normalized.is_empty()
        || normalized.len() > 255
        || normalized == "."
        || normalized == ".."
        || normalized.ends_with('.')
        || normalized.ends_with(' ')
        || normalized.chars().any(|c| {
            matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || c.is_control()
        })
    {
        return None;
    }
    let stem = normalized.split('.').next().unwrap_or(normalized);
    if matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    ) {
        return None;
    }
    Some(normalized.to_string())
}

fn is_absolute_upstream(input: &str) -> bool {
    if Path::new(input).is_absolute() {
        return true;
    }
    cfg!(target_os = "windows") && is_drive_rooted_without_drive(input)
}

fn is_drive_rooted_without_drive(input: &str) -> bool {
    let mut chars = input.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if first != '/' && first != '\\' {
        return false;
    }
    !matches!(chars.next(), Some('/') | Some('\\'))
}

fn current_drive() -> Option<String> {
    let current = std::env::current_dir().ok()?;
    let text = current.to_string_lossy();
    let bytes = text.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        Some(text[..2].to_string())
    } else {
        std::env::var("SystemDrive")
            .ok()
            .filter(|drive| drive.len() == 2 && drive.ends_with(':'))
    }
}

fn resolve_upstream_path(input: &str) -> PathBuf {
    if cfg!(target_os = "windows") && is_drive_rooted_without_drive(input) {
        if let Some(drive) = current_drive() {
            return std::path::absolute(format!("{drive}{input}"))
                .unwrap_or_else(|_| PathBuf::from(format!("{drive}{input}")));
        }
    }
    let absolute = std::path::absolute(input).unwrap_or_else(|_| PathBuf::from(input));
    // Unlike Node path.resolve, Unix absolute() retains parent components.
    #[cfg(unix)]
    let absolute = crate::path_utils::lexically_normalize_path(&absolute);
    absolute
}

fn home_dir() -> String {
    std::env::var("HOME")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| {
            std::env::var("USERPROFILE")
                .ok()
                .filter(|v| !v.trim().is_empty())
        })
        .unwrap_or_else(|| "~".to_string())
}

fn expand_home(input: &str) -> String {
    let trimmed = input.trim();
    if trimmed == "~" {
        return home_dir();
    }
    if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        return PathBuf::from(home_dir())
            .join(rest)
            .to_string_lossy()
            .to_string();
    }
    trimmed.to_string()
}

fn normalize_real_path(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    text.strip_prefix("\\\\?\\")
        .map(PathBuf::from)
        .unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destination_lock_entries_are_released_after_their_last_user() {
        let key = format!("test-lock-{}", crate::os_random::uuid_v4());
        let first = destination_lock_entry(&key);
        let second = destination_lock_entry(&key);
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(first.users.load(Ordering::SeqCst), 2);
        release_destination_lock(&key, &first);
        assert!(
            DESTINATION_LOCKS
                .lock()
                .expect("lock map")
                .contains_key(&key)
        );
        release_destination_lock(&key, &second);
        assert!(
            !DESTINATION_LOCKS
                .lock()
                .expect("lock map")
                .contains_key(&key)
        );
    }

    #[test]
    fn utf16_progress_truncation_counts_units_without_splitting_scalars() {
        assert_eq!(utf16_prefix("abcdef", 3), "abc");
        assert_eq!(utf16_prefix("a😀b", 3), "a😀");
        assert_eq!(utf16_prefix("a😀b", 2), "a");
        assert_eq!(utf16_suffix("abcdef", 3), "def");
        assert_eq!(utf16_suffix("a😀b", 2), "b");
    }

    #[test]
    fn cancelled_clone_slot_acquisition_returns_before_a_slot_is_available() {
        let cancellation = Arc::new(AtomicBool::new(true));
        let error = match CloneSlot::acquire(&cancellation) {
            Err(error) => error,
            Ok(_) => panic!("cancelled acquire should fail"),
        };
        assert_eq!(error.1, Some("INTERRUPTED"));
    }

    fn input_payload_with_model(default_model_selection: Value) -> Value {
        json!({
            "operationId": "operation",
            "repository": "owner/repository",
            "destinationParent": "C:/work",
            "directoryName": "repository",
            "commandId": "command",
            "projectId": "project",
            "newProjectSpaceId": null,
            "defaultModelSelection": default_model_selection,
            "createdAt": "2026-01-01T00:00:00.000Z",
        })
    }

    #[test]
    fn model_selection_normalizes_inference_defaults_and_options() {
        let normalized = normalize_model_selection(&json!({
            "instanceId": " claude_work ",
            "model": " sonnet-4 ",
            "options": {
                "effort": "max",
                "fastMode": true,
                "unknown": 12,
                "nested": {"x": 1}
            },
            "supportsAutoMode": true,
            "unknownTopLevel": "dropped"
        }))
        .expect("valid model selection");
        assert_eq!(
            normalized,
            json!({
                "provider": "claudeAgent",
                "instanceId": "claude_work",
                "model": "sonnet-4",
                "options": {"effort": "max", "fastMode": true},
                "supportsAutoMode": true
            })
        );
    }

    #[test]
    fn model_selection_migrates_legacy_provider_and_defaults_model() {
        let normalized = normalize_model_selection(&json!({
            "provider": "gemini",
            "instanceId": "work"
        }))
        .expect("legacy provider should migrate");
        assert_eq!(
            normalized,
            json!({
                "provider": "antigravity",
                "instanceId": "work",
                "model": "Gemini 3.5 Flash"
            })
        );
    }

    #[test]
    fn model_selection_rejects_invalid_instance_enum_and_option_types() {
        for raw in [
            json!({"provider":"claudeAgent","instanceId":"1bad","model":"sonnet"}),
            json!({"provider":"claudeAgent","model":"sonnet","options":{"effort":"extreme"}}),
            json!({"provider":"claudeAgent","model":"sonnet","options":{"fastMode":"yes"}}),
            json!({"provider":"omp"}),
            json!({"provider":"claudeAgent","model":"sonnet","supportsAutoMode":"yes"}),
        ] {
            assert!(
                normalize_model_selection(&raw).is_err(),
                "unexpectedly accepted {raw}"
            );
        }
    }

    #[test]
    fn provisioning_input_enforces_contract_bounds_but_accepts_empty_created_at() {
        let mut payload = input_payload_with_model(json!({"provider":"codex","model":" gpt-6-astra "}));
        payload["createdAt"] = json!("");
        let input = input_from_payload(&payload).expect("empty createdAt is contract-valid");
        assert_eq!(input.created_at, "");
        assert_eq!(
            input.default_model_selection,
            json!({"provider":"codex","instanceId":"codex","model":"gpt-6-astra"})
        );

        payload["operationId"] = json!("x".repeat(129));
        assert!(input_from_payload(&payload).is_err());
        payload["operationId"] = json!("x".repeat(128));
        assert!(input_from_payload(&payload).is_ok());
        payload.as_object_mut().expect("object").remove("newProjectSpaceId");
        assert!(input_from_payload(&payload).is_err());
    }
}
