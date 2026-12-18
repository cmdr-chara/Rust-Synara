use super::{
    Connection, Map, OutEvent, Value, WsErr, commit_events, err, iso_now_ms, json, json_to_sql,
    open_state_rw, out_event, params, require_command_id, s, update_projection, uuid_v4,
};

// ---- dispatch command project workspace normalization ----

fn slugify_group_title(title: &str) -> String {
    let decomposed = icu_normalizer::DecomposingNormalizer::new_nfkd().normalize(title);
    let mut lowered = String::with_capacity(decomposed.len());
    for ch in decomposed.chars() {
        if ('\u{0300}'..='\u{036f}').contains(&ch) {
            continue;
        }
        lowered.extend(ch.to_lowercase());
    }
    let mut slug = String::new();
    let mut dash = false;
    for ch in lowered.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch);
            dash = false;
        } else if !dash && !slug.is_empty() {
            slug.push('-');
            dash = true;
        }
    }
    let trimmed = slug.trim_matches('-').chars().take(72).collect::<String>();
    let trimmed = trimmed.trim_end_matches('-');
    if trimmed.is_empty() {
        "group".to_string()
    } else {
        trimmed.to_string()
    }
}

fn list_group_workspace_roots(conn: &Connection) -> Result<Vec<(String, String)>, WsErr> {
    let mut stmt = conn
        .prepare(
            "SELECT project_id, workspace_root FROM projection_projects \
             WHERE kind = 'group' AND deleted_at IS NULL",
        )
        .map_err(|_| err("Failed to list hub workspace roots."))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|_| err("Failed to list hub workspace roots."))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|_| err("Failed to list hub workspace roots."))?);
    }
    Ok(out)
}

fn resolve_group_workspace_root(
    kind: Option<&str>,
    title: Option<&str>,
    workspace_root: &str,
    exclude_project_id: Option<&str>,
) -> Result<String, WsErr> {
    if kind != Some("group") {
        return Ok(workspace_root.to_string());
    }
    let (_, _, groups_root) = workspace_paths();
    let base_slug = slugify_group_title(
        title
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .unwrap_or(workspace_root),
    );
    let conn = open_state_rw()?;
    let mut taken_roots = Vec::new();
    let mut own_root: Option<String> = None;
    for (project_id, root) in list_group_workspace_roots(&conn)? {
        if exclude_project_id == Some(project_id.as_str()) {
            own_root = Some(root);
        } else {
            taken_roots.push(root);
        }
    }
    let own_dir_name = own_root
        .as_ref()
        .and_then(|root| std::path::Path::new(root).file_name())
        .map(|name| name.to_string_lossy().to_lowercase());
    let mut taken_dir_names = std::collections::HashSet::new();
    if let Ok(entries) = std::fs::read_dir(&groups_root) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_lowercase();
            if Some(&name) != own_dir_name.as_ref() {
                taken_dir_names.insert(name);
            }
        }
    }

    for suffix in 1usize.. {
        let slug = if suffix == 1 {
            base_slug.clone()
        } else {
            format!("{base_slug}-{suffix}")
        };
        let candidate = std::path::Path::new(&groups_root)
            .join(&slug)
            .to_string_lossy()
            .to_string();
        let claimed_by_project = taken_roots
            .iter()
            .any(|root| normalize_root(root) == normalize_root(&candidate));
        if !claimed_by_project && !taken_dir_names.contains(&slug.to_lowercase()) {
            return Ok(candidate);
        }
    }
    unreachable!()
}

pub(super) fn prepare_workspace_root_after_dispatch(
    command: &Map<String, Value>,
) -> Result<(), WsErr> {
    let command_type = command.get("type").and_then(Value::as_str);
    if command_type != Some("project.create") && command_type != Some("project.meta.update") {
        return Ok(());
    }
    if command
        .get("createWorkspaceRootIfMissing")
        .and_then(Value::as_bool)
        != Some(true)
    {
        return Ok(());
    }
    let Some(kind) = s(command, "kind") else {
        return Ok(());
    };
    let Some(workspace_root) = s(command, "workspaceRoot") else {
        return Ok(());
    };
    let (_, chat_root, studio_root, groups_root) =
        crate::server_lifecycle::canonical_workspace_roots();
    let (configured_root, prepare_when_equal) = match kind.as_str() {
        "chat" => (chat_root.to_string_lossy().to_string(), false),
        "studio" => (studio_root.to_string_lossy().to_string(), true),
        "group" => (groups_root.to_string_lossy().to_string(), false),
        _ => return Ok(()),
    };
    let is_within = root_within(&workspace_root, &configured_root);
    let is_equal = normalize_root(&workspace_root) == normalize_root(&configured_root);
    let should_prepare = if prepare_when_equal {
        is_within
    } else {
        is_within && !is_equal
    };
    if !should_prepare {
        return Ok(());
    }
    crate::workspace_scaffold::with_workspace_prepare_retry(|| match kind.as_str() {
        "chat" => crate::workspace_scaffold::prepare_chat_workspace_root(&workspace_root),
        "studio" => crate::workspace_scaffold::prepare_studio_workspace_root(&workspace_root),
        "group" => crate::workspace_scaffold::prepare_group_workspace_root(&workspace_root),
        _ => Ok(()),
    })
}

fn canonicalize_additional_project_folders(
    command: &Map<String, Value>,
    normalized: &mut Map<String, Value>,
) -> Result<(), WsErr> {
    let Some(folders) = command.get("additionalFolders").and_then(Value::as_array) else {
        return Ok(());
    };
    let mut canonical = Vec::with_capacity(folders.len());
    for folder in folders {
        if let Some(folder) = folder.as_str() {
            canonical.push(json!(
                crate::projects_provision::canonicalize_project_workspace_root(folder, false)?
            ));
        } else {
            canonical.push(folder.clone());
        }
    }
    normalized.insert("additionalFolders".into(), Value::Array(canonical));
    Ok(())
}

/// Project workspace commands entering through the public dispatch boundary are
/// canonical before validation or journaling. Managed workspace scaffolding runs
/// only after acceptance; turn-start attachment ids are normalized here.
fn to_safe_thread_attachment_segment(thread_id: &str) -> Option<String> {
    let lowered = thread_id.trim().to_lowercase();
    let mut sanitized = String::with_capacity(lowered.len());
    for ch in lowered.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            sanitized.push(ch);
        } else if !sanitized.ends_with('-') {
            sanitized.push('-');
        }
    }
    let trimmed = sanitized.trim_start_matches(['-', '_']);
    let truncated: String = trimmed.chars().take(80).collect();
    let segment = truncated.trim_end_matches(['-', '_']);
    if segment.is_empty() {
        None
    } else {
        Some(segment.to_string())
    }
}

fn create_attachment_id(thread_id: &str) -> Option<String> {
    to_safe_thread_attachment_segment(thread_id).map(|segment| format!("{segment}-{}", uuid_v4()))
}

fn normalize_turn_start_assistant_selection_attachments(
    command: &Map<String, Value>,
) -> Result<Option<Map<String, Value>>, WsErr> {
    if command.get("type").and_then(Value::as_str) != Some("thread.turn.start") {
        return Ok(None);
    }
    let Some(message) = command.get("message").and_then(Value::as_object) else {
        return Ok(None);
    };
    let Some(attachments) = message.get("attachments").and_then(Value::as_array) else {
        return Ok(None);
    };
    let thread_id = s(command, "threadId").unwrap_or_default();
    let mut normalized_attachments = Vec::with_capacity(attachments.len());
    for attachment in attachments {
        let is_assistant_selection = attachment
            .as_object()
            .and_then(|attachment| attachment.get("type"))
            .and_then(Value::as_str)
            == Some("assistant-selection");
        if !is_assistant_selection {
            normalized_attachments.push(attachment.clone());
            continue;
        }
        let attachment_object = attachment.as_object().cloned().unwrap_or_default();
        let attachment_id = create_attachment_id(&thread_id)
            .ok_or_else(|| err("Failed to create a safe attachment id."))?;
        normalized_attachments.push(json!({
            "type": "assistant-selection",
            "id": attachment_id,
            "assistantMessageId": attachment_object.get("assistantMessageId").cloned().unwrap_or(Value::Null),
            "text": attachment_object.get("text").cloned().unwrap_or(Value::Null),
        }));
    }
    let mut normalized_message = message.clone();
    normalized_message.insert("attachments".into(), Value::Array(normalized_attachments));
    let mut normalized = command.clone();
    normalized.insert("message".into(), Value::Object(normalized_message));
    Ok(Some(normalized))
}

pub(super) fn normalize_dispatch_command(
    command: &Map<String, Value>,
) -> Result<Option<Map<String, Value>>, WsErr> {
    if let Some(normalized) = normalize_project_command_workspace(command)? {
        return Ok(Some(normalized));
    }
    normalize_turn_start_assistant_selection_attachments(command)
}

fn normalize_project_command_workspace(
    command: &Map<String, Value>,
) -> Result<Option<Map<String, Value>>, WsErr> {
    let command_type = command.get("type").and_then(Value::as_str);
    let is_create = command_type == Some("project.create");
    let is_meta = command_type == Some("project.meta.update");
    if !is_create && !is_meta {
        return Ok(None);
    }
    if is_meta
        && !command.contains_key("workspaceRoot")
        && !command.contains_key("additionalFolders")
    {
        return Ok(None);
    }

    let mut normalized = command.clone();
    if let Some(workspace_root) = s(command, "workspaceRoot") {
        let create_if_missing = command
            .get("createWorkspaceRootIfMissing")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let kind = s(command, "kind");
        let title = s(command, "title");
        let project_id = s(command, "projectId");
        let requested_workspace_root = resolve_group_workspace_root(
            kind.as_deref(),
            title.as_deref(),
            &workspace_root,
            if is_meta { project_id.as_deref() } else { None },
        )?;
        let canonical = crate::projects_provision::canonicalize_project_workspace_root(
            &requested_workspace_root,
            create_if_missing,
        )?;
        normalized.insert("workspaceRoot".into(), json!(canonical));
        normalized.insert(
            "createWorkspaceRootIfMissing".into(),
            json!(create_if_missing),
        );
    }
    canonicalize_additional_project_folders(command, &mut normalized)?;
    Ok(Some(normalized))
}

// ---- project.create ----

const PLATFORM: &str = std::env::consts::OS;
const MAX_PINNED_PROJECTS: i64 = 3;

/// normalizeWorkspaceRootForComparison: separator + slash-run canonicalization,
/// trailing-slash strip, macOS /private{,/var,/tmp} alias folding, Windows lowercasing.
pub(crate) fn normalize_root_pub(value: &str) -> String {
    normalize_root(value)
}

fn normalize_root(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let fwd = trimmed.replace('\\', "/");
    let is_windows_drive_root = {
        let b = fwd.as_bytes();
        b.len() >= 3
            && b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && fwd[2..].chars().all(|c| c == '/')
    };
    let has_unc = fwd.starts_with("//");
    let prefix: &str = if has_unc {
        "//"
    } else if fwd.starts_with('/') {
        "/"
    } else {
        ""
    };
    let mut body = fwd[prefix.len()..].to_string();
    while body.contains("//") {
        body = body.replace("//", "/");
    }
    while body.ends_with('/') {
        body.pop();
    }
    let normalized = if !prefix.is_empty() {
        format!("{prefix}{body}")
    } else {
        body
    };
    let mut final_value = if is_windows_drive_root {
        format!("{}/", &fwd[..2])
    } else if normalized.is_empty() {
        prefix.to_string()
    } else {
        normalized
    };
    if PLATFORM == "macos"
        && (final_value.starts_with("/private/var/") || final_value.starts_with("/private/tmp/"))
    {
        final_value = final_value["/private".len()..].to_string();
    }
    // isLikelyWindowsWorkspaceRoot: on non-win32 platforms only true when the path
    // literally looks like a Windows path (drive letter or UNC).
    let looks_windows = {
        let t = trimmed;
        (t.len() >= 3
            && t.as_bytes()[1] == b':'
            && (t.as_bytes()[2] == b'\\' || t.as_bytes()[2] == b'/')
            && t.as_bytes()[0].is_ascii_alphabetic())
            || t.starts_with("\\\\")
            || t.starts_with("//")
    };
    if PLATFORM == "windows" || looks_windows {
        return final_value.to_lowercase();
    }
    final_value
}

pub(super) fn root_within(candidate: &str, ancestor: &str) -> bool {
    let c = normalize_root(candidate);
    let a = normalize_root(ancestor);
    if c.is_empty() || a.is_empty() {
        return false;
    }
    if c == a {
        return true;
    }
    let prefix = if a.ends_with('/') { a } else { format!("{a}/") };
    c.starts_with(&prefix)
}

fn is_absolute_folder_path(path: &str) -> bool {
    let t = path.trim();
    t.starts_with('/')
        || (t.len() >= 3
            && t.as_bytes()[0].is_ascii_alphabetic()
            && t.as_bytes()[1] == b':'
            && (t.as_bytes()[2] == b'\\' || t.as_bytes()[2] == b'/'))
        || t.starts_with("\\\\")
}

fn folder_name(path: &str) -> String {
    path.replace('\\', "/")
        .split('/')
        .filter(|p| !p.is_empty())
        .last()
        .unwrap_or(path)
        .to_string()
}

/// findProjectFolderProblem: absolute, distinct, and non-nested folder list.
fn find_project_folder_problem(paths: &[String]) -> Option<String> {
    if paths.is_empty() {
        return Some("Add at least one folder.".to_string());
    }
    for p in paths {
        if !is_absolute_folder_path(p) {
            return Some(format!("Use an absolute path: {p}"));
        }
    }
    for outer in 0..paths.len() {
        for inner in (outer + 1)..paths.len() {
            let left = &paths[outer];
            let right = &paths[inner];
            if normalize_root(left) == normalize_root(right) {
                return Some(format!(
                    "{} is already in this project.",
                    folder_name(right)
                ));
            }
            if root_within(right, left) {
                return Some(format!(
                    "{} is inside {}. Add only one of them.",
                    folder_name(right),
                    folder_name(left)
                ));
            }
            if root_within(left, right) {
                return Some(format!(
                    "{} is inside {}. Add only one of them.",
                    folder_name(left),
                    folder_name(right)
                ));
            }
        }
    }
    None
}

fn workspace_paths() -> (String, String, String) {
    let (home_dir, chat_root, _, groups_root) =
        crate::server_lifecycle::canonical_workspace_roots();
    (
        home_dir.to_string_lossy().to_string(),
        chat_root.to_string_lossy().to_string(),
        groups_root.to_string_lossy().to_string(),
    )
}

pub(super) fn is_legacy_home_row(title: &str, root: &str) -> bool {
    if title != "Home" {
        return false;
    }
    let (home_dir, chat_root, _) = workspace_paths();
    if home_dir.trim().is_empty() || chat_root.trim().is_empty() {
        return false;
    }
    normalize_root(root) == normalize_root(&chat_root)
        || normalize_root(root) == normalize_root(&home_dir)
}

struct ProjectRow {
    id: String,
    kind: Option<String>,
    title: String,
    workspace_root: String,
    is_pinned: bool,
    space_id: Option<String>,
}

fn active_projects_by_root(
    conn: &Connection,
    root: &str,
    kinds: &[&str],
) -> Result<Vec<ProjectRow>, WsErr> {
    let normalized = normalize_root(root);
    let mut st = conn
        .prepare(
            "SELECT project_id, kind, title, workspace_root, is_pinned, space_id \
             FROM projection_projects WHERE deleted_at IS NULL",
        )
        .map_err(|e| err(e.to_string()))?;
    let rows = st
        .query_map([], |r| {
            Ok(ProjectRow {
                id: r.get(0)?,
                kind: r.get(1)?,
                title: r.get(2)?,
                workspace_root: r.get(3)?,
                is_pinned: r.get::<_, i64>(4)? != 0,
                space_id: r.get(5)?,
            })
        })
        .map_err(|e| err(e.to_string()))?;
    let mut out = Vec::new();
    for row in rows {
        let row = row.map_err(|e| err(e.to_string()))?;
        let kind = row.kind.clone().unwrap_or_else(|| "project".to_string());
        if !kinds.contains(&kind.as_str()) {
            continue;
        }
        if normalize_root(&row.workspace_root) == normalized {
            out.push(row);
        }
    }
    Ok(out)
}

pub(super) fn project_event(
    agg_id: &str,
    event_type: &'static str,
    occurred_at: &str,
    payload: Value,
) -> OutEvent {
    let mut ev = out_event(event_type, agg_id, occurred_at, payload);
    ev.agg_kind = "project";
    ev
}

pub(crate) fn project_create(command: &Map<String, Value>) -> Result<Value, WsErr> {
    require_command_id(command)?;
    let project_id = s(command, "projectId").ok_or_else(|| err("missing projectId"))?;
    let title = s(command, "title").ok_or_else(|| err("missing title"))?;
    let workspace_root = s(command, "workspaceRoot").ok_or_else(|| err("missing workspaceRoot"))?;
    let created_at = s(command, "createdAt").ok_or_else(|| err("missing createdAt"))?;
    let next_kind = s(command, "kind").unwrap_or_else(|| "project".to_string());
    let additional_folders: Vec<String> = command
        .get("additionalFolders")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let is_pinned = command
        .get("isPinned")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let preserve = command
        .get("preserveExistingProject")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let space_id: Option<String> = command
        .get("spaceId")
        .and_then(Value::as_str)
        .map(String::from);
    let conn = open_state_rw()?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| err(e.to_string()))?;

    // requireProjectAbsent
    let exists: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM projection_projects WHERE project_id = ?1",
            params![project_id],
            |r| r.get(0),
        )
        .map_err(|e| err(e.to_string()))?;
    if exists > 0 {
        return Err(err(format!(
            "Project '{project_id}' already exists and cannot be created twice."
        )));
    }

    // requireValidProjectFolders
    if !additional_folders.is_empty() {
        if next_kind != "project" {
            return Err(err("Only ordinary projects can have additional folders."));
        }
        let mut paths = vec![workspace_root.clone()];
        paths.extend(additional_folders.iter().cloned());
        if let Some(problem) = find_project_folder_problem(&paths) {
            return Err(err(problem));
        }
    }

    let mut events: Vec<OutEvent> = Vec::new();
    let mut stale_ids: Vec<String> = Vec::new();

    if next_kind == "project" {
        // Group containers own their root exclusively; never retired here.
        if let Some(existing) =
            active_projects_by_root(&conn, &workspace_root, &["studio", "group"])?
                .into_iter()
                .next()
        {
            return Err(err(format!(
                "Project '{}' already uses workspace root '{}'.",
                existing.id, existing.workspace_root
            )));
        }
        for existing in active_projects_by_root(&conn, &workspace_root, &["project"])? {
            let live_threads: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM projection_threads \
                     WHERE project_id = ?1 AND deleted_at IS NULL",
                    params![existing.id],
                    |r| r.get(0),
                )
                .map_err(|e| err(e.to_string()))?;
            if live_threads > 0 || preserve {
                return Err(err(format!(
                    "Project '{}' already uses workspace root '{}'.",
                    existing.id, existing.workspace_root
                )));
            }
            stale_ids.push(existing.id.clone());
        }
        for stale_id in &stale_ids {
            events.push(project_event(
                stale_id,
                "project.deleted",
                &created_at,
                json!({"projectId": stale_id, "deletedAt": created_at}),
            ));
        }
    }
    if next_kind == "chat" {
        // Chat containers own the home root exclusively too — without this
        // guard every bootstrap or racing client inserts another "Home" row
        // (observed: 5 duplicate rows after a handful of restarts). Upstream
        // the same duplicate error drives the client's recovery path, which
        // extracts the existing project id and adopts it.
        for existing in active_projects_by_root(&conn, &workspace_root, &["chat"])? {
            return Err(err(format!(
                "Project '{}' already uses workspace root '{}'.",
                existing.id, existing.workspace_root
            )));
        }
    }
    if next_kind == "group" || next_kind == "studio" {
        // Cross-kind: a regular project already owning this root would break
        // workspace-root-to-project uniqueness.
        if let Some(existing) =
            active_projects_by_root(&conn, &workspace_root, &["project", "studio", "group"])?
                .into_iter()
                .next()
        {
            return Err(err(format!(
                "Project '{}' already uses workspace root '{}'.",
                existing.id, existing.workspace_root
            )));
        }
    }

    // validateProjectPinLimit
    if is_pinned && next_kind != "project" {
        return Err(err("Only projects can be pinned."));
    }
    if is_pinned {
        let mut st = conn
            .prepare(
                "SELECT project_id FROM projection_projects \
                 WHERE deleted_at IS NULL AND kind = 'project' AND is_pinned = 1",
            )
            .map_err(|e| err(e.to_string()))?;
        let pinned: Vec<String> = st
            .query_map([], |r| r.get(0))
            .map_err(|e| err(e.to_string()))?
            .collect::<Result<_, _>>()
            .map_err(|e| err(e.to_string()))?;
        let count = pinned
            .iter()
            .filter(|id| *id != &project_id && !stale_ids.contains(id))
            .count() as i64;
        if count >= MAX_PINNED_PROJECTS {
            return Err(err(format!(
                "Only {MAX_PINNED_PROJECTS} projects can be pinned at once."
            )));
        }
    }

    // Best-effort space filing: an unusable target degrades to Void.
    let creation_space_id: Option<String> = if next_kind == "project" && space_id.is_some() {
        let sid = space_id.clone().unwrap();
        let space_ok: bool = conn
            .query_row(
                "SELECT deleted_at IS NULL FROM projection_spaces WHERE space_id = ?1",
                params![sid],
                |r| r.get::<_, bool>(0),
            )
            .unwrap_or(false);
        if space_ok && !is_legacy_home_row(&title, &workspace_root) {
            Some(sid)
        } else {
            None
        }
    } else {
        None
    };

    let default_model = command
        .get("defaultModelSelection")
        .cloned()
        .unwrap_or(Value::Null);
    events.push(project_event(
        &project_id,
        "project.created",
        &created_at,
        json!({
            "projectId": project_id,
            "kind": next_kind,
            "title": title,
            "workspaceRoot": workspace_root,
            "defaultModelSelection": default_model,
            "scripts": [],
            "isPinned": is_pinned,
            "spaceId": creation_space_id,
            "additionalFolders": additional_folders,
            "createdAt": created_at,
            "updatedAt": created_at,
        }),
    ));

    let seq = commit_events(&conn, &events, command)?;

    // Projection writes: retire stale shells, insert the new row.
    for stale_id in &stale_ids {
        conn.execute(
            "UPDATE projection_projects SET deleted_at = ?2, updated_at = ?2 \
             WHERE project_id = ?1",
            params![stale_id, created_at],
        )
        .map_err(|e| err(e.to_string()))?;
    }
    conn.execute(
        "INSERT OR REPLACE INTO projection_projects \
         (project_id, kind, title, workspace_root, scripts_json, created_at, updated_at, \
          deleted_at, default_model_selection_json, is_pinned, space_id, additional_folders_json) \
         VALUES (?1, ?2, ?3, ?4, '[]', ?5, ?5, NULL, ?6, ?7, ?8, ?9)",
        params![
            project_id,
            next_kind,
            title,
            workspace_root,
            created_at,
            if default_model.is_null() {
                None
            } else {
                Some(default_model.to_string())
            },
            is_pinned as i64,
            creation_space_id,
            serde_json::to_string(&additional_folders).unwrap_or_else(|_| "[]".to_string()),
        ],
    )
    .map_err(|e| err(format!("project projection insert: {e}")))?;
    crate::pull_requests::invalidate_repository_inventories();
    crate::github_inbox::invalidate_gitlab_project_inventories();
    Ok(json!({ "sequence": seq }))
}

// ---- project.meta.update / project.delete ----

/// relocateProjectPath: rebase `value` from previousRoot onto nextRoot when it
/// points at or inside the old root; returns the input unchanged otherwise.
fn relocate_project_path(value: &str, previous_root: &str, next_root: &str) -> String {
    if !is_absolute_folder_path(value)
        || !is_absolute_folder_path(previous_root)
        || !is_absolute_folder_path(next_root)
    {
        return value.to_string();
    }
    let prev = normalize_root(previous_root);
    let cand = normalize_root(value);
    let relative = if cand == prev {
        String::new()
    } else {
        let prefix = format!("{prev}/");
        match cand.strip_prefix(&prefix) {
            Some(r) => r.to_string(),
            None => return value.to_string(),
        }
    };
    if relative.is_empty() {
        next_root.to_string()
    } else {
        format!("{}/{}", next_root.trim_end_matches('/'), relative)
    }
}

/// threadHasInFlightTurn on projection data: a live session or running turn.
pub(super) fn thread_has_in_flight(conn: &Connection, thread_id: &str) -> Result<bool, WsErr> {
    let session: Option<(Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT status, active_turn_id FROM projection_thread_sessions \
             WHERE thread_id = ?1",
            params![thread_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok();
    if let Some((status, active_turn)) = session {
        let status = status.unwrap_or_default();
        if status == "starting" || status == "running" {
            return Ok(true);
        }
        if status != "error" && active_turn.is_some() {
            return Ok(true);
        }
    }
    let running_turn: bool = conn
        .query_row(
            "SELECT COUNT(*) > 0 FROM projection_turns \
             WHERE thread_id = ?1 AND state = 'running'",
            params![thread_id],
            |r| r.get(0),
        )
        .unwrap_or(false);
    Ok(running_turn)
}

/// threadHasCheckpointRevertInProgress: latest checkpoint-revert lifecycle
/// activity is the started marker.
pub(super) fn thread_has_revert_in_progress(
    conn: &Connection,
    thread_id: &str,
) -> Result<bool, WsErr> {
    let kind: Option<String> = conn
        .query_row(
            "SELECT kind FROM projection_thread_activities \
             WHERE thread_id = ?1 \
               AND kind IN ('checkpoint.revert.started','checkpoint.revert.succeeded','checkpoint.revert.failed') \
             ORDER BY sequence DESC, created_at DESC, activity_id DESC LIMIT 1",
            params![thread_id],
            |r| r.get(0),
        )
        .ok();
    Ok(kind.as_deref() == Some("checkpoint.revert.started"))
}

pub(super) fn project_meta_update(command: &Map<String, Value>) -> Result<Value, WsErr> {
    require_command_id(command)?;
    let project_id = s(command, "projectId").ok_or_else(|| err("missing projectId"))?;
    let conn = open_state_rw()?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| err(e.to_string()))?;
    let existing: Option<ProjectRow> = conn
        .query_row(
            "SELECT project_id, kind, title, workspace_root, is_pinned, space_id \
             FROM projection_projects WHERE project_id = ?1",
            params![project_id],
            |r| {
                Ok(ProjectRow {
                    id: r.get(0)?,
                    kind: r.get(1)?,
                    title: r.get(2)?,
                    workspace_root: r.get(3)?,
                    is_pinned: r.get::<_, i64>(4)? != 0,
                    space_id: r.get(5)?,
                })
            },
        )
        .ok();
    let existing = existing.ok_or_else(|| {
        err(format!(
            "Project '{project_id}' does not exist for command 'project.meta.update'."
        ))
    })?;
    let deleted_at: Option<String> = conn
        .query_row(
            "SELECT deleted_at FROM projection_projects WHERE project_id = ?1",
            params![project_id],
            |r| r.get(0),
        )
        .map_err(|e| err(e.to_string()))?;
    let existing_kind = existing
        .kind
        .clone()
        .unwrap_or_else(|| "project".to_string());
    let next_kind = s(command, "kind").unwrap_or_else(|| existing_kind.clone());
    let has = |k: &str| command.contains_key(k);
    let cmd_space_present = has("spaceId");
    let cmd_space: Option<String> = command
        .get("spaceId")
        .and_then(|v| v.as_str().map(String::from));
    let requested_space: Option<Option<String>> = if cmd_space_present {
        Some(cmd_space.clone())
    } else if next_kind != "project" && existing.space_id.is_some() {
        Some(None)
    } else {
        None
    };
    let effective_space = requested_space
        .clone()
        .unwrap_or_else(|| existing.space_id.clone());
    let changed_space: Option<Option<String>> = match &requested_space {
        Some(rs) if rs != &existing.space_id => Some(rs.clone()),
        _ => None,
    };
    let has_other_metadata = has("kind")
        || has("title")
        || has("workspaceRoot")
        || has("defaultModelSelection")
        || has("scripts")
        || has("isPinned")
        || has("additionalFolders");

    let legacy = is_legacy_home_row(&existing.title, &existing.workspace_root);
    if has("title") && s(command, "title") != Some(existing.title.clone()) && legacy {
        return Err(err("The legacy Chats container cannot be renamed."));
    }
    if has("workspaceRoot")
        && s(command, "workspaceRoot")
            .map(|r| normalize_root(&r) != normalize_root(&existing.workspace_root))
            .unwrap_or(false)
        && legacy
    {
        return Err(err(
            "The legacy Chats container workspace root cannot be changed.",
        ));
    }
    if has("workspaceRoot") || has("additionalFolders") || has("kind") {
        let root = s(command, "workspaceRoot").unwrap_or_else(|| existing.workspace_root.clone());
        let folders: Vec<String> = command
            .get("additionalFolders")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_else(|| {
                conn.query_row(
                    "SELECT additional_folders_json FROM projection_projects WHERE project_id = ?1",
                    params![project_id],
                    |r| r.get::<_, String>(0),
                )
                .ok()
                .and_then(|j| serde_json::from_str::<Vec<String>>(&j).ok())
                .unwrap_or_default()
            });
        if !folders.is_empty() {
            if next_kind != "project" {
                return Err(err("Only ordinary projects can have additional folders."));
            }
            let mut paths = vec![root];
            paths.extend(folders);
            if let Some(problem) = find_project_folder_problem(&paths) {
                return Err(err(problem));
            }
        }
    }
    if effective_space.is_some() {
        let t = s(command, "title").unwrap_or_else(|| existing.title.clone());
        let r = s(command, "workspaceRoot").unwrap_or_else(|| existing.workspace_root.clone());
        if is_legacy_home_row(&t, &r) {
            return Err(err(
                "The Chats container is reachable from every space and cannot be assigned to one.",
            ));
        }
    }
    if cmd_space_present && cmd_space.is_some() {
        if deleted_at.is_some() {
            return Err(err("Deleted projects cannot be assigned to a space."));
        }
        if next_kind != "project" {
            return Err(err("Only ordinary projects can be assigned to a space."));
        }
        let sid = cmd_space.clone().unwrap();
        let space_ok: bool = conn
            .query_row(
                "SELECT deleted_at IS NULL FROM projection_spaces WHERE space_id = ?1",
                params![sid],
                |r| r.get(0),
            )
            .unwrap_or(false);
        if !space_ok {
            return Err(err(format!(
                "Space '{sid}' does not exist for command 'project.meta.update'."
            )));
        }
    }
    if requested_space.is_some() && changed_space.is_none() && !has_other_metadata {
        return Err(err("Project is already assigned to this space."));
    }
    let ownership_may_change = has("workspaceRoot") || (has("kind") && next_kind != existing_kind);
    if ownership_may_change && next_kind != "chat" {
        let root = s(command, "workspaceRoot").unwrap_or_else(|| existing.workspace_root.clone());
        if let Some(other) = active_projects_by_root(&conn, &root, &["project", "studio", "group"])?
            .into_iter()
            .find(|p| p.id != project_id)
        {
            return Err(err(format!(
                "Project '{}' already uses workspace root '{}'.",
                other.id, other.workspace_root
            )));
        }
    }
    // validateProjectPinLimit
    let cmd_pinned = command.get("isPinned").and_then(Value::as_bool);
    let next_pinned = cmd_pinned.unwrap_or(existing.is_pinned);
    if next_pinned && next_kind != "project" {
        return Err(err("Only projects can be pinned."));
    }
    if cmd_pinned == Some(true) {
        if deleted_at.is_some() {
            return Err(err(format!(
                "Deleted project '{project_id}' cannot be pinned."
            )));
        }
        if !existing.is_pinned {
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM projection_projects \
                     WHERE deleted_at IS NULL AND kind = 'project' AND is_pinned = 1 \
                       AND project_id != ?1",
                    params![project_id],
                    |r| r.get(0),
                )
                .map_err(|e| err(e.to_string()))?;
            if count >= MAX_PINNED_PROJECTS {
                return Err(err(format!(
                    "Only {MAX_PINNED_PROJECTS} projects can be pinned at once."
                )));
            }
        }
    }

    let occurred_at = iso_now_ms();
    let mut payload = Map::new();
    payload.insert("projectId".into(), json!(project_id));
    for (k, ev_key) in [
        ("kind", "kind"),
        ("title", "title"),
        ("workspaceRoot", "workspaceRoot"),
        ("defaultModelSelection", "defaultModelSelection"),
        ("scripts", "scripts"),
        ("isPinned", "isPinned"),
        ("additionalFolders", "additionalFolders"),
    ] {
        if let Some(v) = command.get(k) {
            payload.insert(ev_key.to_string(), v.clone());
        }
    }
    if let Some(cs) = &changed_space {
        payload.insert("spaceId".into(), json!(cs));
    }
    payload.insert("updatedAt".into(), json!(occurred_at));

    let mut events: Vec<OutEvent> = vec![project_event(
        &project_id,
        "project.meta-updated",
        &occurred_at,
        Value::Object(payload.clone()),
    )];

    // withProjectRelocationEvents: moving a real project relocates live threads'
    // working directories in the same committed batch.
    let mut relocations: Vec<(String, String)> = Vec::new();
    if let Some(new_root) = payload.get("workspaceRoot").and_then(Value::as_str) {
        let roots_differ = normalize_root(new_root) != normalize_root(&existing.workspace_root);
        let prev_is_project = existing_kind == "project";
        let next_is_project = payload
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or(&existing_kind)
            == "project";
        if roots_differ && prev_is_project && next_is_project {
            let mut st = conn
                .prepare(
                    "SELECT thread_id, working_directory, worktree_path, associated_worktree_path \
                     FROM projection_threads \
                     WHERE project_id = ?1 AND deleted_at IS NULL",
                )
                .map_err(|e| err(e.to_string()))?;
            let threads: Vec<(String, Option<String>, Option<String>, Option<String>)> = st
                .query_map(params![project_id], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })
                .map_err(|e| err(e.to_string()))?
                .collect::<Result<_, _>>()
                .map_err(|e| err(e.to_string()))?;
            for (tid, wd, wt, awt) in threads {
                if thread_has_in_flight(&conn, &tid)? || thread_has_revert_in_progress(&conn, &tid)?
                {
                    return Err(err(
                        "Stop active turns and wait for checkpoint restores before changing the project path.",
                    ));
                }
                for worktree in [wt.as_deref(), awt.as_deref()].into_iter().flatten() {
                    if relocate_project_path(worktree, &existing.workspace_root, new_root)
                        != worktree
                    {
                        return Err(err(
                            "This project has linked Git worktrees inside its old folder. Move and repair those worktrees separately before changing the project path.",
                        ));
                    }
                }
                if let Some(wd) = wd.as_deref() {
                    let relocated = relocate_project_path(wd, &existing.workspace_root, new_root);
                    if relocated != wd {
                        relocations.push((tid.clone(), relocated.clone()));
                        let mut ev = out_event(
                            "thread.meta-updated",
                            &tid,
                            &occurred_at,
                            json!({"threadId": tid, "workingDirectory": relocated, "updatedAt": occurred_at}),
                        );
                        ev.causation_event_id = Some(events[0].event_id.clone());
                        events.push(ev);
                    }
                }
            }
        }
    }

    let seq = commit_events(&conn, &events, command)?;

    // Projection write: apply the changed fields.
    let mut sets: Vec<(&str, Value)> = Vec::new();
    if let Some(v) = payload.get("kind") {
        sets.push(("kind", v.clone()));
    }
    if let Some(v) = payload.get("title") {
        sets.push(("title", v.clone()));
    }
    if let Some(v) = payload.get("workspaceRoot") {
        sets.push(("workspace_root", v.clone()));
    }
    if let Some(v) = payload.get("defaultModelSelection") {
        sets.push((
            "default_model_selection_json",
            if v.is_null() {
                Value::Null
            } else {
                json!(v.to_string())
            },
        ));
    }
    if let Some(v) = payload.get("scripts") {
        sets.push(("scripts_json", json!(v.to_string())));
    }
    if let Some(v) = payload.get("isPinned") {
        sets.push(("is_pinned", json!(v.as_bool().unwrap_or(false) as i64)));
    }
    if let Some(cs) = &changed_space {
        sets.push(("space_id", json!(cs)));
    }
    if let Some(v) = payload.get("additionalFolders") {
        sets.push(("additional_folders_json", json!(v.to_string())));
    }
    sets.push(("updated_at", json!(occurred_at)));
    let cols: Vec<String> = sets.iter().map(|(c, _)| c.to_string()).collect();
    let assignments: Vec<String> = cols
        .iter()
        .enumerate()
        .map(|(i, c)| format!("{c} = ?{}", i + 2))
        .collect();
    let mut params_vec: Vec<rusqlite::types::Value> =
        vec![rusqlite::types::Value::Text(project_id.clone())];
    for (_, v) in &sets {
        params_vec.push(json_to_sql(v));
    }
    conn.execute(
        &format!(
            "UPDATE projection_projects SET {} WHERE project_id = ?1",
            assignments.join(", ")
        ),
        rusqlite::params_from_iter(params_vec),
    )
    .map_err(|e| err(format!("project meta projection: {e}")))?;
    for (tid, wd) in relocations {
        update_projection(
            &conn,
            &tid,
            &[
                ("working_directory", json!(wd)),
                ("updated_at", json!(occurred_at)),
            ],
        )?;
    }
    crate::pull_requests::invalidate_repository_inventories();
    crate::github_inbox::invalidate_gitlab_project_inventories();
    Ok(json!({ "sequence": seq }))
}

pub(super) fn project_delete(command: &Map<String, Value>) -> Result<Value, WsErr> {
    require_command_id(command)?;
    let project_id = s(command, "projectId").ok_or_else(|| err("missing projectId"))?;
    let conn = open_state_rw()?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| err(e.to_string()))?;
    let exists: bool = conn
        .query_row(
            "SELECT COUNT(*) > 0 FROM projection_projects WHERE project_id = ?1",
            params![project_id],
            |r| r.get(0),
        )
        .unwrap_or(false);
    if !exists {
        return Err(err(format!(
            "Project '{project_id}' does not exist for command 'project.delete'."
        )));
    }
    let remaining: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM projection_threads \
             WHERE project_id = ?1 AND deleted_at IS NULL",
            params![project_id],
            |r| r.get(0),
        )
        .map_err(|e| err(e.to_string()))?;
    if remaining > 0 {
        return Err(err(format!(
            "Project '{project_id}' still has {remaining} thread{} and cannot be deleted.",
            if remaining == 1 { "" } else { "s" }
        )));
    }
    let occurred_at = iso_now_ms();
    let events = vec![project_event(
        &project_id,
        "project.deleted",
        &occurred_at,
        json!({"projectId": project_id, "deletedAt": occurred_at}),
    )];
    let seq = commit_events(&conn, &events, command)?;
    conn.execute(
        "UPDATE projection_projects SET deleted_at = ?2, updated_at = ?2 \
         WHERE project_id = ?1",
        params![project_id, occurred_at],
    )
    .map_err(|e| err(e.to_string()))?;
    crate::pull_requests::invalidate_repository_inventories();
    crate::github_inbox::invalidate_gitlab_project_inventories();
    Ok(json!({ "sequence": seq }))
}

#[cfg(test)]
mod workspace_tests;
