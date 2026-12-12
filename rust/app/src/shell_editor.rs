//! shell.openInEditor — open a directory in an external editor, detached.
//! Mirrors open.ts: prefer a PATH-resolvable editor command, then the macOS
//! application via `open -a`, then fail with the editor's own error message.

use serde_json::Value;

struct Editor {
    id: &'static str,
    commands: &'static [&'static str],
    mac_app: &'static str,
}

const EDITORS: &[Editor] = &[
    Editor {
        id: "cursor",
        commands: &["cursor"],
        mac_app: "Cursor",
    },
    Editor {
        id: "trae",
        commands: &["trae"],
        mac_app: "Trae",
    },
    Editor {
        id: "vscode",
        commands: &["code"],
        mac_app: "Visual Studio Code",
    },
];

fn on_path(cmd: &str) -> Option<String> {
    #[cfg(windows)]
    {
        return crate::acp_runner::resolve_executable_on_path(cmd)
            .map(|path| path.to_string_lossy().into_owned());
    }
    #[cfg(not(windows))]
    {
        let path = std::env::var_os("PATH")?;
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join(cmd);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if candidate.is_file()
                    && std::fs::metadata(&candidate)
                        .map(|m| m.permissions().mode() & 0o111 != 0)
                        .unwrap_or(false)
                {
                    return Some(candidate.to_string_lossy().into_owned());
                }
            }
            #[cfg(not(unix))]
            if candidate.is_file() {
                return Some(candidate.to_string_lossy().into_owned());
            }
        }
        None
    }
}

/// `resolveAvailableEditors` — ids of known editors found on PATH or installed
/// as macOS apps, plus `file-manager` on unix (`open`/`xdg-open` always exist).
pub fn available_editors() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for e in EDITORS {
        if e.commands.iter().any(|c| on_path(c).is_some())
            || (cfg!(target_os = "macos")
                && std::path::Path::new(&format!("/Applications/{}.app", e.mac_app)).exists())
        {
            out.push(e.id.to_string());
        }
    }
    #[cfg(any(unix, windows))]
    out.push("file-manager".to_string());
    out
}

fn spawn_detached(command: &str, args: &[String]) -> Result<(), String> {
    let mut process = crate::acp_runner::provider_process_command(command);
    process
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("failed to spawn detached process: {e}"))
}

fn target_has_position(target: &str) -> bool {
    regex::Regex::new(r"^(.*?):(\d+)(?::(\d+))?$")
        .unwrap()
        .is_match(target)
}

fn editor_command_args(target: &str) -> Vec<String> {
    // Cursor, Trae and VS Code all use upstream's `goto` launch style. Keeping
    // the position suffix in one argument lets the editor parse file:line:column.
    if target_has_position(target) {
        vec!["--goto".to_string(), target.to_string()]
    } else {
        vec![target.to_string()]
    }
}

fn system_open_command() -> &'static str {
    if cfg!(target_os = "windows") {
        "explorer.exe"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    }
}

pub fn open_in_editor(payload: &Value) -> Result<Value, crate::todo::WsErr> {
    let editor = payload
        .get("editor")
        .and_then(|v| v.as_str())
        .unwrap_or("vscode");
    let cwd = payload.get("cwd").and_then(|v| v.as_str()).unwrap_or("");

    if cwd.is_empty() {
        return Err(crate::todo::err_pub("Missing required field: cwd"));
    }

    if editor == "system-default" || editor == "file-manager" {
        return spawn_detached(system_open_command(), &[cwd.to_string()])
            .map(|()| Value::Null)
            .map_err(crate::todo::err_pub);
    }

    let Some(def) = EDITORS.iter().find(|e| e.id == editor) else {
        return Err(crate::todo::err_pub(format!(
            "Unsupported editor: {editor}"
        )));
    };

    for cmd in def.commands {
        if let Some(bin) = on_path(cmd) {
            // launchStyle "goto" with a bare directory opens the directory.
            return spawn_detached(&bin, &editor_command_args(cwd))
                .map(|()| Value::Null)
                .map_err(crate::todo::err_pub);
        }
    }

    #[cfg(target_os = "macos")]
    {
        if on_path("open").is_some() {
            return spawn_detached(
                "open",
                &["-a".to_string(), def.mac_app.to_string(), cwd.to_string()],
            )
            .map(|()| Value::Null)
            .map_err(crate::todo::err_pub);
        }
    }

    let first_cmd = def.commands.first().copied().unwrap_or("open");
    Err(crate::todo::err_pub(format!(
        "Editor command not found: {first_cmd}"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn goto_editors_preserve_file_line_column_targets() {
        assert!(target_has_position(r"C:\repo\src\main.rs:12:7"));
        assert!(target_has_position("/repo/src/main.rs:12"));
        assert!(!target_has_position(r"C:\repo\src\main.rs"));
        assert_eq!(
            editor_command_args(r"C:\repo\src\main.rs:12:7"),
            vec!["--goto".to_string(), r"C:\repo\src\main.rs:12:7".to_string()],
        );
        assert_eq!(
            editor_command_args(r"C:\repo"),
            vec![r"C:\repo".to_string()],
        );
    }
}
