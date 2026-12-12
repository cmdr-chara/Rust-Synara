//! `filesystem.browse` — directory listing for path pickers and the search
//! palette. `{partialPath, cwd?}` in, `{parentPath, entries[]}` out; callers
//! filter hidden files and match a leaf prefix themselves, so the server
//! returns every entry in the directory.

use serde_json::{Value, json};
use std::path::{Path, PathBuf};

use crate::todo::WsErr;

const PATH_MAX: usize = 512;

fn path_arg<'a>(payload: &'a Value, key: &str) -> Result<Option<&'a str>, WsErr> {
    match payload.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let s = s.trim();
            if s.is_empty() || s.len() > PATH_MAX {
                return Err(WsErr(
                    format!("{key} must be a non-empty path of at most {PATH_MAX} characters"),
                    Some("VALIDATION"),
                ));
            }
            Ok(Some(s))
        }
        Some(_) => Err(WsErr(format!("{key} must be a string"), Some("VALIDATION"))),
    }
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

fn expand(path: &str, cwd: Option<&str>) -> PathBuf {
    let tilde_windows = cfg!(target_os = "windows") && path.starts_with("~\\");
    let expanded = if let Some(rest) = path.strip_prefix("~/") {
        home_dir().join(rest)
    } else if tilde_windows {
        home_dir().join(&path[2..])
    } else if path == "~" {
        home_dir()
    } else {
        PathBuf::from(path)
    };
    if expanded.is_absolute() {
        expanded
    } else {
        match cwd {
            Some(dir) => Path::new(dir).join(expanded),
            None => home_dir().join(expanded),
        }
    }
}

fn list(dir: &Path, prefix: &str, show_hidden: bool) -> Result<Value, WsErr> {
    let read = std::fs::read_dir(dir).map_err(|e| {
        WsErr(
            format!("Cannot browse {}: {e}", dir.display()),
            Some("FS_BROWSE_FAILED"),
        )
    })?;
    let lower_prefix = prefix.to_lowercase();
    let mut entries: Vec<Value> = Vec::new();
    for item in read.flatten() {
        let name = item.file_name().to_string_lossy().to_string();
        if name.is_empty()
            || !name.to_lowercase().starts_with(&lower_prefix)
            || (!show_hidden && name.starts_with('.'))
        {
            continue;
        }
        let Ok(file_type) = item.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        entries.push(json!({
            "name": name,
            "fullPath": item.path().to_string_lossy(),
        }));
    }
    entries.sort_by(|a, b| {
        a["name"]
            .as_str()
            .unwrap_or("")
            .cmp(b["name"].as_str().unwrap_or(""))
    });
    Ok(json!({
        "parentPath": dir.to_string_lossy(),
        "entries": entries,
    }))
}

pub fn browse(payload: &Value) -> Result<Value, WsErr> {
    let partial = path_arg(payload, "partialPath")?
        .ok_or_else(|| WsErr("partialPath is required".to_string(), Some("VALIDATION")))?;
    let cwd = path_arg(payload, "cwd")?;
    let resolved = expand(partial, cwd);
    let ends_with_separator = partial.ends_with(['/', '\\']) || partial == "~";
    let (parent, prefix) = if ends_with_separator {
        (resolved, String::new())
    } else {
        let prefix = resolved
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default();
        let parent = resolved.parent().map(Path::to_path_buf).unwrap_or(resolved);
        (parent, prefix)
    };
    if parent.is_dir() {
        return list(&parent, &prefix, prefix.starts_with('.') || ends_with_separator);
    }
    Err(WsErr(
        format!("No such directory: {partial}"),
        Some("FS_BROWSE_FAILED"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_browse_root() -> PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("synara-fs-browse-{}-{}", std::process::id(), unique));
        std::fs::create_dir_all(root.join("alpha")).unwrap();
        std::fs::create_dir_all(root.join("beta")).unwrap();
        std::fs::create_dir_all(root.join(".hidden")).unwrap();
        std::fs::write(root.join("alpha-file"), "not a directory").unwrap();
        root
    }

    #[test]
    fn browse_lists_only_directories_for_a_trailing_separator() {
        let root = temp_browse_root();
        let partial = format!("{}{}", root.display(), std::path::MAIN_SEPARATOR);
        let value = browse(&json!({ "partialPath": partial })).unwrap();
        let names: Vec<&str> = value["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"alpha"));
        assert!(names.contains(&"beta"));
        assert!(names.contains(&".hidden"));
        assert!(!names.contains(&"alpha-file"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn browse_filters_the_typed_leaf_prefix_case_insensitively() {
        let root = temp_browse_root();
        let partial = format!("{}{}A", root.display(), std::path::MAIN_SEPARATOR);
        let value = browse(&json!({ "partialPath": partial })).unwrap();
        let names: Vec<&str> = value["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["alpha"]);
        let _ = std::fs::remove_dir_all(root);
    }
}
