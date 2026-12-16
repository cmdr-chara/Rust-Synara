//! `projects.resolveWorkspaceFileReferences` — map chat file references onto
//! real workspace-relative paths through the shared workspace index. Each
//! reference is POSIX-normalized and validated as workspace-relative, then
//! matched against indexed `file` entries by exact path or `/`-anchored suffix;
//! ambiguous or absent references stay unresolved.
//!
//! `projects.resolveOutOfRootFileReference` — retry a workspace-relative
//! reference against ancestors of the project root, bounded to the user's
//! home directory, returning the absolute path it resolves to.

use serde_json::{Value, json};
use std::path::{Path, PathBuf};

use crate::projects_search::index_entries;
use crate::todo::WsErr;

const PATH_MAX: usize = 2048;
const MAX_PATHS: usize = 128;

fn cwd_of(payload: &Value) -> Result<PathBuf, WsErr> {
    payload
        .get("cwd")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| WsErr("cwd is required".to_string(), Some("VALIDATION")))
}

/// Upstream bounds the ancestor walk with `config.homeDir` (the canonicalized
/// `os.homedir()`), so reuse the server's config home instead of re-deriving
/// it from the environment with a different precedence.
fn home_dir() -> PathBuf {
    PathBuf::from(crate::server_lifecycle::user_home_dir())
}

/// `toPosixPath`: convert the platform separator to `/`. On Unix the separator
/// is already `/`, so the call is an identity that leaves a literal backslash
/// in a filename untouched (matching upstream).
fn to_posix_path(input: &str) -> String {
    input.replace(std::path::MAIN_SEPARATOR, "/")
}

/// `path.posix.normalize`: collapse repeated/trailing separators and resolve
/// `.`/`..` segments. The safety check rejects those segments before this runs,
/// so the traversal branch is parity bookkeeping rather than a live path.
fn posix_normalize(input: &str) -> String {
    let absolute = input.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for segment in input.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                if matches!(parts.last(), Some(last) if *last != "..") {
                    parts.pop();
                } else if !absolute {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    if absolute {
        format!("/{joined}")
    } else if joined.is_empty() {
        ".".to_string()
    } else {
        joined
    }
}

/// `path.posix.basename`: last segment, ignoring trailing separators.
fn posix_basename(input: &str) -> &str {
    let trimmed = input.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(index) => &trimmed[index + 1..],
        None => trimmed,
    }
}

/// Clean-room `normalizedWorkspaceFileReference`: a safe workspace-relative
/// reference in POSIX form, or `None` when it is absolute, escapes with
/// `.`/`..`, or normalizes away to nothing.
fn normalized_workspace_file_reference(reference: &str) -> Option<String> {
    let trimmed = reference.trim();
    if !is_workspace_relative_path_safe(trimmed) {
        return None;
    }
    let normalized = posix_normalize(&to_posix_path(trimmed));
    let stripped = match normalized.strip_prefix("./") {
        Some(rest) => rest.trim_start_matches('/').to_string(),
        None => normalized,
    };
    if stripped.is_empty() || stripped == "." {
        None
    } else {
        Some(stripped)
    }
}

/// Resolve one reference against the workspace index: match `file` entries
/// whose basename equals the reference's basename and whose path is either the
/// exact normalized reference or a `/`-anchored suffix of it. Exactly one match
/// resolves; ambiguous or absent references return `null`. No filesystem probe
/// is made, so an unindexed (ignored/deleted) file never resolves.
fn resolve_reference(cwd: &Path, reference: &str) -> Option<String> {
    let normalized = normalized_workspace_file_reference(reference)?;
    let basename = posix_basename(&normalized);
    let suffix = format!("/{normalized}");
    let mut hit: Option<String> = None;
    for entry in index_entries(cwd) {
        if entry.kind != "file" {
            continue;
        }
        let candidate = to_posix_path(&entry.rel);
        if posix_basename(&candidate) != basename {
            continue;
        }
        if candidate != normalized && !candidate.ends_with(&suffix) {
            continue;
        }
        if hit.is_some() {
            return None;
        }
        hit = Some(candidate);
    }
    hit
}

pub fn resolve_workspace_file_references(payload: &Value) -> Result<Value, WsErr> {
    let cwd = cwd_of(payload)?;
    let paths = payload
        .get("relativePaths")
        .and_then(|v| v.as_array())
        .filter(|a| !a.is_empty() && a.len() <= MAX_PATHS)
        .ok_or_else(|| {
            WsErr(
                format!("relativePaths must be an array of 1..{MAX_PATHS} entries"),
                Some("VALIDATION"),
            )
        })?;
    let mut resolved: Vec<Value> = Vec::with_capacity(paths.len());
    for raw in paths {
        let rel = raw
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= PATH_MAX);
        match rel {
            Some(rel) => match resolve_reference(&cwd, rel) {
                Some(found) => resolved.push(json!(found)),
                None => resolved.push(Value::Null),
            },
            None => {
                return Err(WsErr(
                    format!(
                        "relativePaths entries must be non-empty strings of at most {PATH_MAX} characters"
                    ),
                    Some("VALIDATION"),
                ));
            }
        }
    }
    Ok(json!({ "relativePaths": resolved }))
}

const MAX_ANCESTOR_WALK_DEPTH: usize = 32;

/// Clean-room `isWorkspaceRelativePathSafe`: non-empty, not absolute
/// (POSIX `/`, Windows `X:\`/`X:/`, or a `\\server\share` UNC path), no
/// `.`/`..` segments.
fn is_workspace_relative_path_safe(value: &str) -> bool {
    let t = value.trim();
    if t.is_empty() || t.starts_with('/') || t.starts_with("\\\\") {
        return false;
    }
    let b = t.as_bytes();
    if b.len() >= 3 && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/') && b[0].is_ascii_alphabetic()
    {
        return false;
    }
    t.split(['/', '\\']).all(|seg| seg != ".." && seg != ".")
}

/// Clean-room `isContainedPath`: candidate equals root or sits under it.
fn is_contained_path(root: &Path, candidate: &Path) -> bool {
    candidate == root || candidate.starts_with(root)
}

fn realpath(p: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(p).ok()
}

/// `fs.stat` semantics: follow symlinks, and only ENOENT/ENOTDIR permit
/// ancestor relocation. A broken in-root symlink therefore counts as missing
/// (`stat` reports ENOENT) even though `lstat` would succeed, while
/// permission and symlink-loop failures stay with the original read.
fn in_root_path_is_missing(path: &Path) -> bool {
    match path.metadata() {
        Ok(_) => false,
        Err(e) => {
            e.kind() == std::io::ErrorKind::NotFound
                || e.kind() == std::io::ErrorKind::NotADirectory
        }
    }
}

/// `projects.resolveOutOfRootFileReference` — a chat reference that is missing
/// under the workspace root may be relative to an ancestor of the root
/// (agents emit paths like `Outbox/note.md` for a root inside a deeper dir).
/// Returns the canonical absolute path of the first ancestor match, or null.
/// Upstream semantics (apps/server/src/workspace/outOfRootFileReference.ts,
/// unflagged — readable source):
/// - unsafe reference (null bytes, absolute including UNC, `.`/`..`) → null
/// - missing root, or root outside the real home → null
/// - the in-root join existing as a `stat` target (file or dir, symlinks
///   followed) → null — this method only relocates references genuinely
///   missing under the root, so a broken symlink there still relocates
/// - ancestors of the root (nearest first, excluding the root itself) are
///   tried up to the home directory, depth-capped at 32
/// - the match must canonicalize to a regular file still inside home
pub fn resolve_out_of_root_file_reference(payload: &Value) -> Result<Value, WsErr> {
    let cwd = cwd_of(payload)?;
    let rel = payload
        .get("relativePath")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= PATH_MAX)
        .ok_or_else(|| {
            WsErr(
                "relativePath must be a non-empty string of at most 2048 characters".to_string(),
                Some("VALIDATION"),
            )
        })?;
    let null_result = || Ok(json!({ "fullPath": Value::Null }));
    if rel.contains('\0') || !is_workspace_relative_path_safe(rel) {
        return null_result();
    }
    let (Some(real_home), Some(real_root)) = (realpath(&home_dir()), realpath(&cwd)) else {
        return null_result();
    };
    if !is_contained_path(&real_home, &real_root) {
        return null_result();
    }
    let segments: Vec<&str> = rel.split(['/', '\\']).collect();
    let in_root = segments.iter().fold(real_root.clone(), |p, s| p.join(s));
    if !in_root_path_is_missing(&in_root) {
        return null_result();
    }
    let mut ancestor = real_root.parent().map(Path::to_path_buf);
    let mut depth = 0;
    while let Some(dir) = ancestor {
        if depth >= MAX_ANCESTOR_WALK_DEPTH || !is_contained_path(&real_home, &dir) {
            break;
        }
        let candidate = segments.iter().fold(dir.clone(), |p, s| p.join(s));
        if let Some(real_candidate) = realpath(&candidate) {
            if is_contained_path(&real_home, &real_candidate) && real_candidate.is_file() {
                // Node's `fs.realpath` never exposes the Win32 verbatim prefix.
                return Ok(json!({
                    "fullPath": crate::server_lifecycle::normalize_real_path(real_candidate)
                        .to_string_lossy()
                }));
            }
        }
        let parent = dir.parent().map(Path::to_path_buf);
        if parent.as_deref() == Some(dir.as_path()) {
            break;
        }
        ancestor = parent;
        depth += 1;
    }
    null_result()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_safety_matches_upstream() {
        for accepted in ["a.md", "dir/a.md", "dir\\a.md", "a..b/c", ".hidden/a"] {
            assert!(is_workspace_relative_path_safe(accepted), "{accepted}");
        }
        for rejected in [
            "../a.md",
            "..\\a.md",
            "Documents/./a.md",
            "Documents/..",
            "/etc/passwd",
            "C:\\a.md",
            "C:/a.md",
            "\\\\server\\share\\a.md",
            "   ",
        ] {
            assert!(!is_workspace_relative_path_safe(rejected), "{rejected}");
        }
    }

    #[test]
    fn in_root_missing_uses_stat_semantics() {
        let dir = std::env::temp_dir().join(format!(
            "synara-refs-stat-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let file = dir.join("real.md");
        std::fs::write(&file, "x").expect("write file");
        assert!(!in_root_path_is_missing(&file));
        assert!(in_root_path_is_missing(&dir.join("absent").join("note.md")));

        let link = dir.join("dangling.md");
        let target = dir.join("absent-target.md");
        #[cfg(windows)]
        let created = std::os::windows::fs::symlink_file(&target, &link);
        #[cfg(unix)]
        let created = std::os::unix::fs::symlink(&target, &link);
        if created.is_ok() {
            // `lstat` sees the link; upstream's `stat` reports ENOENT, so the
            // reference is relocatable.
            assert!(std::fs::symlink_metadata(&link).is_ok());
            assert!(in_root_path_is_missing(&link));
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn broken_in_root_symlink_relocates_like_upstream() {
        let base = std::env::temp_dir().join(format!(
            "synara-refs-e2e-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
        ));
        let root = base.join("Skills");
        let shared = root.join("shared");
        std::fs::create_dir_all(&shared).expect("create workspace root");
        let real_file = base.join("shared").join("note.md");
        std::fs::create_dir_all(real_file.parent().unwrap()).expect("create ancestor dir");
        std::fs::write(&real_file, "contents").expect("write ancestor file");

        let link = shared.join("note.md");
        let target = shared.join("absent-target.md");
        #[cfg(windows)]
        let created = std::os::windows::fs::symlink_file(&target, &link);
        #[cfg(unix)]
        let created = std::os::unix::fs::symlink(&target, &link);
        let (Some(real_home), Some(real_root), Some(real_base)) =
            (realpath(&home_dir()), realpath(&root), realpath(&base))
        else {
            std::fs::remove_dir_all(&base).ok();
            return;
        };
        // The handler bounds the walk to the real home directory; skip when
        // this host keeps its temp directory elsewhere.
        if created.is_err() || !is_contained_path(&real_home, &real_base) {
            std::fs::remove_dir_all(&base).ok();
            return;
        }

        let resolved = resolve_out_of_root_file_reference(&json!({
            "cwd": real_root.to_string_lossy(),
            "relativePath": "shared/note.md",
        }))
        .expect("handler result");
        let expected = crate::server_lifecycle::normalize_real_path(realpath(&real_file).unwrap());
        assert_eq!(
            resolved["fullPath"].as_str(),
            Some(expected.to_string_lossy().as_ref())
        );
        std::fs::remove_dir_all(&base).ok();
    }

    fn temp_workspace(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "synara-refs-{label}-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).expect("create temp workspace");
        dir
    }

    fn write_workspace_file(root: &Path, rel: &str) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent");
        }
        std::fs::write(path, "contents").expect("write file");
    }

    #[test]
    fn workspace_references_match_exact_and_unique_suffix() {
        let dir = temp_workspace("batch");
        write_workspace_file(&dir, "src/index.ts");
        write_workspace_file(&dir, "apps/web/src/unique.ts");
        write_workspace_file(&dir, "apps/server/src/shared.ts");
        write_workspace_file(&dir, "apps/web/src/shared.ts");

        let result = resolve_workspace_file_references(&json!({
            "cwd": dir.to_string_lossy(),
            "relativePaths": [
                "src/index.ts",
                "unique.ts",
                "shared.ts",
                "missing.ts",
                "../outside.ts",
            ],
        }))
        .expect("handler result");
        let paths = result["relativePaths"].as_array().expect("array");
        assert_eq!(paths[0], json!("src/index.ts"));
        assert_eq!(paths[1], json!("apps/web/src/unique.ts"));
        assert_eq!(paths[2], Value::Null);
        assert_eq!(paths[3], Value::Null);
        assert_eq!(paths[4], Value::Null);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn workspace_references_only_match_file_entries_in_posix_form() {
        let dir = temp_workspace("kind");
        std::fs::create_dir_all(dir.join("only")).expect("create dir");
        write_workspace_file(&dir, "only/file.md");

        let result = resolve_workspace_file_references(&json!({
            "cwd": dir.to_string_lossy(),
            "relativePaths": ["only", "only//file.md", "./only/file.md"],
        }))
        .expect("handler result");
        let paths = result["relativePaths"].as_array().expect("array");
        // A directory entry never resolves; duplicate separators normalize; a
        // leading "./" is unsafe and stays unresolved.
        assert_eq!(paths[0], Value::Null);
        assert_eq!(paths[1], json!("only/file.md"));
        assert_eq!(paths[2], Value::Null);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(windows)]
    #[test]
    fn workspace_references_normalize_windows_separators() {
        let dir = temp_workspace("winsep");
        write_workspace_file(&dir, "src/main.rs");

        let result = resolve_workspace_file_references(&json!({
            "cwd": dir.to_string_lossy(),
            "relativePaths": ["src\\main.rs"],
        }))
        .expect("handler result");
        assert_eq!(result["relativePaths"][0], json!("src/main.rs"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn workspace_references_drop_deleted_entries_after_rename() {
        let dir = temp_workspace("rename");
        let git_available = std::process::Command::new("git")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        write_workspace_file(&dir, "src/helper.ts");
        if git_available {
            let _ = std::process::Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(["init", "-q"])
                .status();
            let _ = std::process::Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(["add", "src/helper.ts"])
                .status();
        }
        std::fs::create_dir_all(dir.join("lib")).expect("create lib");
        std::fs::rename(dir.join("src/helper.ts"), dir.join("lib/helper.ts"))
            .expect("rename helper");

        let result = resolve_workspace_file_references(&json!({
            "cwd": dir.to_string_lossy(),
            "relativePaths": ["src/helper.ts", "helper.ts"],
        }))
        .expect("handler result");
        let paths = result["relativePaths"].as_array().expect("array");
        assert_eq!(paths[0], Value::Null);
        assert_eq!(paths[1], json!("lib/helper.ts"));
        std::fs::remove_dir_all(&dir).ok();
    }
}
