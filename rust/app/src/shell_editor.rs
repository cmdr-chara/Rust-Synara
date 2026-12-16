//! shell.openInEditor — open a directory or positioned file in an external editor.
//! Keeps the same launch metadata and platform fallbacks as the upstream Open
//! service while using the Rust process boundary for executable resolution.

use serde_json::Value;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, PartialEq, Eq)]
enum LaunchStyle {
    DirectPath,
    Goto,
    LineColumn,
    TerminalWorkingDirectory,
}

struct WindowsStorePackage {
    package_name: &'static str,
    publisher_id: &'static str,
}

struct Editor {
    id: &'static str,
    commands: &'static [&'static str],
    mac_apps: &'static [&'static str],
    windows_uri_scheme: Option<&'static str>,
    windows_store_packages: &'static [WindowsStorePackage],
    launch_style: LaunchStyle,
}

const VSCODE_STORE_PACKAGE: WindowsStorePackage = WindowsStorePackage {
    package_name: "Microsoft.VisualStudioCode",
    publisher_id: "8wekyb3d8bbwe",
};

const EDITORS: &[Editor] = &[
    Editor {
        id: "cursor",
        commands: &["cursor"],
        mac_apps: &["Cursor"],
        windows_uri_scheme: None,
        windows_store_packages: &[],
        launch_style: LaunchStyle::Goto,
    },
    Editor {
        id: "trae",
        commands: &["trae"],
        mac_apps: &["Trae"],
        windows_uri_scheme: None,
        windows_store_packages: &[],
        launch_style: LaunchStyle::Goto,
    },
    Editor {
        id: "vscode",
        commands: &["code"],
        mac_apps: &["Visual Studio Code"],
        windows_uri_scheme: Some("vscode"),
        windows_store_packages: &[VSCODE_STORE_PACKAGE],
        launch_style: LaunchStyle::Goto,
    },
    Editor {
        id: "vscode-insiders",
        commands: &["code-insiders"],
        mac_apps: &["Visual Studio Code - Insiders"],
        windows_uri_scheme: Some("vscode-insiders"),
        windows_store_packages: &[],
        launch_style: LaunchStyle::Goto,
    },
    Editor {
        id: "vscodium",
        commands: &["codium"],
        mac_apps: &["VSCodium"],
        windows_uri_scheme: None,
        windows_store_packages: &[],
        launch_style: LaunchStyle::Goto,
    },
    Editor {
        id: "zed",
        commands: &["zed", "zeditor"],
        mac_apps: &["Zed"],
        windows_uri_scheme: None,
        windows_store_packages: &[],
        launch_style: LaunchStyle::DirectPath,
    },
    Editor {
        id: "windsurf",
        commands: &["windsurf"],
        mac_apps: &["Windsurf"],
        windows_uri_scheme: None,
        windows_store_packages: &[],
        launch_style: LaunchStyle::Goto,
    },
    Editor {
        id: "sublime",
        commands: &["subl"],
        mac_apps: &["Sublime Text"],
        windows_uri_scheme: None,
        windows_store_packages: &[],
        launch_style: LaunchStyle::DirectPath,
    },
    Editor {
        id: "antigravity",
        commands: &["agy"],
        mac_apps: &["Antigravity"],
        windows_uri_scheme: None,
        windows_store_packages: &[],
        launch_style: LaunchStyle::Goto,
    },
    Editor {
        id: "ghostty",
        commands: &["ghostty"],
        mac_apps: &["Ghostty"],
        windows_uri_scheme: None,
        windows_store_packages: &[],
        launch_style: LaunchStyle::TerminalWorkingDirectory,
    },
    Editor {
        id: "muxy",
        commands: &["muxy"],
        mac_apps: &["Muxy"],
        windows_uri_scheme: None,
        windows_store_packages: &[],
        launch_style: LaunchStyle::TerminalWorkingDirectory,
    },
    Editor {
        id: "terminal",
        commands: &[
            "wt",
            "gnome-terminal",
            "kgx",
            "konsole",
            "xfce4-terminal",
            "tilix",
            "terminator",
            "x-terminal-emulator",
            "kitty",
            "alacritty",
            "wezterm",
            "cmd",
            "powershell",
            "pwsh",
        ],
        mac_apps: &["Terminal"],
        windows_uri_scheme: None,
        windows_store_packages: &[],
        launch_style: LaunchStyle::TerminalWorkingDirectory,
    },
    Editor {
        id: "iterm",
        commands: &["iterm2"],
        mac_apps: &["iTerm"],
        windows_uri_scheme: None,
        windows_store_packages: &[],
        launch_style: LaunchStyle::TerminalWorkingDirectory,
    },
    Editor {
        id: "warp",
        commands: &["warp"],
        mac_apps: &["Warp"],
        windows_uri_scheme: None,
        windows_store_packages: &[],
        launch_style: LaunchStyle::TerminalWorkingDirectory,
    },
    Editor {
        id: "xcode",
        commands: &["xed"],
        mac_apps: &["Xcode"],
        windows_uri_scheme: None,
        windows_store_packages: &[],
        launch_style: LaunchStyle::DirectPath,
    },
    Editor {
        id: "idea",
        commands: &["idea", "idea64", "idea.sh", "intellij-idea"],
        mac_apps: &[
            "IntelliJ IDEA",
            "IntelliJ IDEA Ultimate",
            "IntelliJ IDEA Community Edition",
            "IntelliJ IDEA CE",
        ],
        windows_uri_scheme: None,
        windows_store_packages: &[],
        launch_style: LaunchStyle::LineColumn,
    },
    Editor {
        id: "webstorm",
        commands: &["webstorm", "wstorm", "webstorm64", "webstorm.sh"],
        mac_apps: &["WebStorm"],
        windows_uri_scheme: None,
        windows_store_packages: &[],
        launch_style: LaunchStyle::LineColumn,
    },
    Editor {
        id: "pycharm",
        commands: &[
            "pycharm",
            "charm",
            "pycharm64",
            "pycharm.sh",
            "pycharm-professional",
        ],
        mac_apps: &["PyCharm", "PyCharm Professional", "PyCharm CE"],
        windows_uri_scheme: None,
        windows_store_packages: &[],
        launch_style: LaunchStyle::LineColumn,
    },
    Editor {
        id: "phpstorm",
        commands: &["phpstorm", "pstorm", "phpstorm64", "phpstorm.sh"],
        mac_apps: &["PhpStorm"],
        windows_uri_scheme: None,
        windows_store_packages: &[],
        launch_style: LaunchStyle::LineColumn,
    },
    Editor {
        id: "goland",
        commands: &["goland", "goland64", "goland.sh"],
        mac_apps: &["GoLand"],
        windows_uri_scheme: None,
        windows_store_packages: &[],
        launch_style: LaunchStyle::LineColumn,
    },
    Editor {
        id: "clion",
        commands: &["clion", "clion64", "clion.sh"],
        mac_apps: &["CLion"],
        windows_uri_scheme: None,
        windows_store_packages: &[],
        launch_style: LaunchStyle::LineColumn,
    },
    Editor {
        id: "rider",
        commands: &["rider", "rider64", "rider.sh"],
        mac_apps: &["Rider"],
        windows_uri_scheme: None,
        windows_store_packages: &[],
        launch_style: LaunchStyle::LineColumn,
    },
    Editor {
        id: "rubymine",
        commands: &["rubymine", "mine", "rubymine64", "rubymine.sh"],
        mac_apps: &["RubyMine"],
        windows_uri_scheme: None,
        windows_store_packages: &[],
        launch_style: LaunchStyle::LineColumn,
    },
    Editor {
        id: "datagrip",
        commands: &["datagrip", "datagrip64", "datagrip.sh"],
        mac_apps: &["DataGrip"],
        windows_uri_scheme: None,
        windows_store_packages: &[],
        launch_style: LaunchStyle::LineColumn,
    },
    Editor {
        id: "rustrover",
        commands: &["rustrover", "rustrover64", "rustrover.sh"],
        mac_apps: &["RustRover"],
        windows_uri_scheme: None,
        windows_store_packages: &[],
        launch_style: LaunchStyle::LineColumn,
    },
    Editor {
        id: "android-studio",
        commands: &["studio", "android-studio", "studio.sh"],
        mac_apps: &["Android Studio"],
        windows_uri_scheme: None,
        windows_store_packages: &[],
        launch_style: LaunchStyle::LineColumn,
    },
    Editor {
        id: "file-manager",
        commands: &[],
        mac_apps: &[],
        windows_uri_scheme: None,
        windows_store_packages: &[],
        launch_style: LaunchStyle::DirectPath,
    },
    Editor {
        id: "system-default",
        commands: &[],
        mac_apps: &[],
        windows_uri_scheme: None,
        windows_store_packages: &[],
        launch_style: LaunchStyle::DirectPath,
    },
];

#[derive(Clone, Debug, PartialEq, Eq)]
struct EditorLaunch {
    command: String,
    args: Vec<String>,
}

fn on_path(cmd: &str) -> Option<String> {
    #[cfg(windows)]
    {
        return crate::process_command::resolve_executable_on_path(cmd)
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

fn parse_target_path_and_position(target: &str) -> Option<(String, String, Option<String>)> {
    let captures = regex::Regex::new(r"^(.*?):(\d+)(?::(\d+))?$")
        .unwrap()
        .captures(target)?;
    let path = captures.get(1)?.as_str();
    let line = captures.get(2)?.as_str();
    if path.is_empty() {
        return None;
    }
    Some((
        path.to_string(),
        line.to_string(),
        captures.get(3).map(|column| column.as_str().to_string()),
    ))
}

fn resolve_terminal_working_directory(target: &str) -> String {
    let target_path = parse_target_path_and_position(target)
        .map(|parsed| parsed.0)
        .unwrap_or_else(|| target.to_string());
    let path = Path::new(&target_path);
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_dir() => target_path,
        Ok(_) => path
            .parent()
            .map(|parent| parent.to_string_lossy().into_owned())
            .filter(|parent| !parent.is_empty())
            .unwrap_or(target_path),
        Err(_) => {
            if path.extension().is_some() {
                path.parent()
                    .map(|parent| parent.to_string_lossy().into_owned())
                    .filter(|parent| !parent.is_empty())
                    .unwrap_or(target_path)
            } else {
                target_path
            }
        }
    }
}

fn normalize_command_name(command: &str) -> String {
    let name = command
        .split(['/', '\\'])
        .next_back()
        .unwrap_or(command)
        .to_ascii_lowercase();
    for extension in [".bat", ".cmd", ".com", ".exe"] {
        if let Some(stem) = name.strip_suffix(extension) {
            return stem.to_string();
        }
    }
    name
}

fn quote_powershell_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn terminal_command_args(command: &str, working_directory: &str) -> Vec<String> {
    match normalize_command_name(command).as_str() {
        "wt" => vec!["-d".into(), working_directory.into()],
        "cmd" => vec![
            "/K".into(),
            "cd".into(),
            "/d".into(),
            working_directory.into(),
        ],
        "powershell" | "pwsh" => vec![
            "-NoExit".into(),
            "-Command".into(),
            format!(
                "Set-Location -LiteralPath {}",
                quote_powershell_literal(working_directory)
            ),
        ],
        "konsole" => vec!["--workdir".into(), working_directory.into()],
        "kitty" => vec!["--directory".into(), working_directory.into()],
        "wezterm" => vec!["start".into(), "--cwd".into(), working_directory.into()],
        "muxy" => vec![working_directory.into()],
        _ => vec![format!("--working-directory={working_directory}")],
    }
}

fn resolve_terminal_command_args(command: &str, target: &str) -> Vec<String> {
    terminal_command_args(command, &resolve_terminal_working_directory(target))
}

fn resolve_command_editor_args(editor: &Editor, target: &str, command: &str) -> Vec<String> {
    let parsed = parse_target_path_and_position(target);
    match editor.launch_style {
        LaunchStyle::DirectPath => vec![target.to_string()],
        LaunchStyle::Goto => {
            if parsed.is_some() {
                vec!["--goto".into(), target.into()]
            } else {
                vec![target.into()]
            }
        }
        LaunchStyle::LineColumn => {
            if let Some((path, line, column)) = parsed {
                let mut args = vec!["--line".into(), line];
                if let Some(column) = column {
                    args.push("--column".into());
                    args.push(column);
                }
                args.push(path);
                args
            } else {
                vec![target.into()]
            }
        }
        LaunchStyle::TerminalWorkingDirectory => resolve_terminal_command_args(command, target),
    }
}

fn windows_system_root() -> PathBuf {
    std::env::var_os("SystemRoot")
        .or_else(|| std::env::var_os("WINDIR"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
}

fn file_manager_command() -> String {
    if cfg!(windows) {
        "explorer".into()
    } else if cfg!(target_os = "macos") {
        "open".into()
    } else {
        "xdg-open".into()
    }
}

#[cfg(windows)]
fn windows_path_extensions() -> Vec<String> {
    let configured = std::env::var("PATHEXT").unwrap_or_default();
    let mut out = Vec::new();
    for ext in configured
        .split(';')
        .map(str::trim)
        .filter(|ext| !ext.is_empty())
    {
        let upper = ext.to_ascii_uppercase();
        let upper = if upper.starts_with('.') {
            upper
        } else {
            format!(".{upper}")
        };
        if !out.contains(&upper) {
            out.push(upper);
        }
    }
    if out.is_empty() {
        out.extend(
            [".COM", ".EXE", ".BAT", ".CMD"]
                .into_iter()
                .map(str::to_string),
        );
    }
    out
}

#[cfg(windows)]
fn windows_path_file_names() -> std::collections::HashSet<String> {
    let mut names = std::collections::HashSet::new();
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            if let Ok(entries) = std::fs::read_dir(dir) {
                for entry in entries.flatten() {
                    if entry
                        .file_type()
                        .map(|kind| kind.is_file())
                        .unwrap_or(false)
                    {
                        if let Some(name) = entry.file_name().to_str() {
                            names.insert(name.to_ascii_lowercase());
                        }
                    }
                }
            }
        }
    }
    names
}

#[cfg(windows)]
fn windows_command_in_scan(command: &str, file_names: &std::collections::HashSet<String>) -> bool {
    if command.contains('/') || command.contains('\\') {
        return Path::new(command).is_file();
    }
    let lower = command.to_ascii_lowercase();
    let extensions = windows_path_extensions();
    let exact_extension = Path::new(&lower)
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| format!(".{}", extension.to_ascii_uppercase()));
    if exact_extension
        .as_ref()
        .is_some_and(|extension| extensions.contains(extension))
        && file_names.contains(&lower)
    {
        return true;
    }
    extensions.iter().any(|extension| {
        let extension = extension.to_ascii_lowercase();
        !lower.ends_with(&extension) && file_names.contains(&format!("{lower}{extension}"))
    })
}

#[cfg(windows)]
fn editor_command_available(command: &str, file_names: &std::collections::HashSet<String>) -> bool {
    windows_command_in_scan(command, file_names)
}

#[cfg(not(windows))]
fn editor_command_available(command: &str, _file_names: &()) -> bool {
    on_path(command).is_some()
}

fn encode_uri_component(segment: &str) -> String {
    let mut out = String::new();
    for byte in segment.as_bytes() {
        let keep = byte.is_ascii_alphanumeric()
            || matches!(
                *byte,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            );
        if keep {
            out.push(*byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out.replace("%3A", ":")
}

fn encode_windows_editor_uri_path(target_path: &str) -> String {
    target_path
        .replace('\\', "/")
        .split('/')
        .map(encode_uri_component)
        .collect::<Vec<_>>()
        .join("/")
}

fn resolve_windows_editor_uri(scheme: &str, target: &str) -> String {
    let parsed = parse_target_path_and_position(target);
    let target_path = parsed
        .as_ref()
        .map(|parsed| parsed.0.clone())
        .unwrap_or_else(|| target.to_string());
    let encoded_path = encode_windows_editor_uri_path(&target_path);
    let file_path_separator = if encoded_path.starts_with("//") {
        ""
    } else {
        "/"
    };
    let directory_suffix = if parsed.is_none()
        && std::fs::metadata(&target_path)
            .map(|metadata| metadata.is_dir())
            .unwrap_or(false)
    {
        "/"
    } else {
        ""
    };
    let position_suffix = parsed
        .as_ref()
        .map(|(_, line, column)| {
            format!(
                ":{line}{}",
                column
                    .as_ref()
                    .map(|column| format!(":{column}"))
                    .unwrap_or_default()
            )
        })
        .unwrap_or_default();
    format!("{scheme}://file{file_path_separator}{encoded_path}{directory_suffix}{position_suffix}")
}

fn resolve_windows_editor_uri_launch(editor: &Editor, target: &str) -> Option<EditorLaunch> {
    if !cfg!(windows) {
        return None;
    }
    let scheme = editor.windows_uri_scheme?;
    Some(EditorLaunch {
        command: windows_system_root()
            .join("explorer.exe")
            .to_string_lossy()
            .into_owned(),
        args: vec![resolve_windows_editor_uri(scheme, target)],
    })
}

fn mac_application_bundle_exists(app_name: &str) -> bool {
    if !cfg!(target_os = "macos") {
        return false;
    }
    let bundle_name = if app_name.ends_with(".app") {
        app_name.to_string()
    } else {
        format!("{app_name}.app")
    };
    let mut candidates = Vec::new();
    if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(home);
        candidates.push(home.join("Applications").join(&bundle_name));
        candidates.push(
            home.join("Applications")
                .join("JetBrains Toolbox")
                .join(&bundle_name),
        );
    }
    for root in [
        Path::new("/Applications").to_path_buf(),
        Path::new("/Applications/Utilities").to_path_buf(),
        Path::new("/Applications/JetBrains Toolbox").to_path_buf(),
        Path::new("/System/Applications").to_path_buf(),
        Path::new("/System/Applications/Utilities").to_path_buf(),
    ] {
        candidates.push(root.join(&bundle_name));
    }
    candidates.iter().any(|candidate| candidate.is_dir())
}

fn resolve_available_mac_application(editor: &Editor) -> Option<&'static str> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    editor
        .mac_apps
        .iter()
        .copied()
        .find(|app_name| mac_application_bundle_exists(app_name))
}

fn resolve_mac_application_args(editor: &Editor, target: &str) -> Vec<String> {
    match editor.launch_style {
        LaunchStyle::TerminalWorkingDirectory => {
            if editor.id == "ghostty" {
                vec![
                    "--args".into(),
                    format!(
                        "--working-directory={}",
                        resolve_terminal_working_directory(target)
                    ),
                ]
            } else {
                vec![resolve_terminal_working_directory(target)]
            }
        }
        LaunchStyle::LineColumn => {
            let mut args = vec!["--args".into()];
            args.extend(resolve_command_editor_args(
                editor,
                target,
                editor.commands.first().copied().unwrap_or(editor.id),
            ));
            args
        }
        LaunchStyle::DirectPath | LaunchStyle::Goto => vec![target.into()],
    }
}

fn resolve_mac_open_args(editor: &Editor, app_name: &str, target: &str) -> Vec<String> {
    if editor.id == "ghostty" {
        return vec![
            "-a".into(),
            app_name.into(),
            resolve_terminal_working_directory(target),
        ];
    }
    let mut args = vec!["-a".into(), app_name.into()];
    args.extend(resolve_mac_application_args(editor, target));
    args
}

#[cfg(windows)]
fn windows_store_lookup_cache() -> &'static std::sync::Mutex<
    std::collections::HashMap<String, (Option<String>, std::time::Instant)>,
> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, (Option<String>, std::time::Instant)>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

#[cfg(windows)]
fn query_windows_store_package(script: String) -> Option<String> {
    use std::io::Read;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let mut child = Command::new("powershell.exe")
        .args(["-NoProfile", "-Command", script.as_str()])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(0x08000000)
        .spawn()
        .ok()?;
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if started.elapsed() < Duration::from_millis(1500) => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Err(_) => break None,
        }
    }?;
    if !status.success() {
        return None;
    }
    let mut stdout = String::new();
    child.stdout.take()?.read_to_string(&mut stdout).ok()?;
    stdout
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_string)
}

fn resolve_windows_store_package_install_location(editor: &Editor) -> Option<String> {
    #[cfg(not(windows))]
    {
        let _ = editor;
        return None;
    }
    #[cfg(windows)]
    {
        if editor.windows_store_packages.is_empty() {
            return None;
        }
        let families = editor
            .windows_store_packages
            .iter()
            .map(|package| {
                format!("{}_{}", package.package_name, package.publisher_id).to_ascii_lowercase()
            })
            .collect::<Vec<_>>()
            .join(",");
        let path = std::env::var("PATH").unwrap_or_default();
        let root = windows_system_root().to_string_lossy().into_owned();
        let cache_key = format!("{families}|{path}|{root}");
        if let Ok(cache) = windows_store_lookup_cache().lock() {
            if let Some((value, expires_at)) = cache.get(&cache_key) {
                if *expires_at > std::time::Instant::now() {
                    return value.clone();
                }
            }
        }
        let package_array = editor
            .windows_store_packages
            .iter()
            .map(|package| {
                format!(
                    "@{{ Name = {}; Family = {} }}",
                    quote_powershell_literal(package.package_name),
                    quote_powershell_literal(&format!(
                        "{}_{}",
                        package.package_name, package.publisher_id
                    )),
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        let script = format!(
            "$packages = @({}); foreach ($packageDef in $packages) {{ $package = Get-AppxPackage -Name $packageDef.Name -ErrorAction SilentlyContinue | Where-Object {{ $_.PackageFamilyName -ieq $packageDef.Family }} | Select-Object -First 1; if ($null -ne $package -and $package.InstallLocation) {{ Write-Output $package.InstallLocation; exit 0 }} }}; exit 1",
            package_array,
        );
        let result = query_windows_store_package(script);
        if let Ok(mut cache) = windows_store_lookup_cache().lock() {
            cache.insert(
                cache_key,
                (
                    result.clone(),
                    std::time::Instant::now() + std::time::Duration::from_secs(300),
                ),
            );
        }
        result
    }
}

/// `resolveAvailableEditors` — known editors with a command/app/installation,
/// plus the platform file manager. `system-default` stays opt-in like upstream.
pub fn available_editors() -> Vec<String> {
    let mut out = Vec::new();
    #[cfg(windows)]
    let path_scan = windows_path_file_names();
    #[cfg(not(windows))]
    let path_scan = ();
    for editor in EDITORS {
        if editor
            .commands
            .iter()
            .any(|command| editor_command_available(command, &path_scan))
            || resolve_available_mac_application(editor).is_some()
            || resolve_windows_store_package_install_location(editor).is_some()
        {
            out.push(editor.id.to_string());
            continue;
        }
        if editor.id == "file-manager" && on_path(&file_manager_command()).is_some() {
            out.push(editor.id.to_string());
        }
    }
    out
}

fn resolve_fallback_editor_command(editor: &Editor) -> Option<&'static str> {
    if editor.id == "terminal" {
        return Some(if cfg!(windows) {
            "cmd"
        } else {
            "x-terminal-emulator"
        });
    }
    editor.commands.first().copied()
}

fn resolve_file_manager_launch(target: &str) -> EditorLaunch {
    let command = file_manager_command();
    #[cfg(target_os = "macos")]
    let args = {
        let reveal = std::fs::metadata(target)
            .map(|metadata| !metadata.is_dir() || target.ends_with(".app"))
            .unwrap_or(false);
        if reveal {
            vec!["-R".into(), target.into()]
        } else {
            vec![target.into()]
        }
    };
    #[cfg(not(target_os = "macos"))]
    let args = vec![target.into()];
    EditorLaunch { command, args }
}

fn resolve_editor_launch(editor: &Editor, target: &str) -> Result<EditorLaunch, String> {
    #[cfg(target_os = "macos")]
    if editor.launch_style == LaunchStyle::TerminalWorkingDirectory {
        let implicit_fallback = matches!(editor.id, "ghostty" | "terminal");
        let app = resolve_available_mac_application(editor).or_else(|| {
            implicit_fallback
                .then(|| editor.mac_apps.first().copied())
                .flatten()
        });
        if let Some(app) = app {
            return Ok(EditorLaunch {
                command: "open".into(),
                args: resolve_mac_open_args(editor, app, target),
            });
        }
    }

    if let Some(command) = editor
        .commands
        .iter()
        .find_map(|command| on_path(command).map(|_| *command))
    {
        return Ok(EditorLaunch {
            command: command.to_string(),
            args: resolve_command_editor_args(editor, target, command),
        });
    }

    if let Some(launch) = resolve_windows_editor_uri_launch(editor, target) {
        return Ok(launch);
    }

    #[cfg(target_os = "macos")]
    if let Some(app) =
        resolve_available_mac_application(editor).or_else(|| editor.mac_apps.first().copied())
    {
        return Ok(EditorLaunch {
            command: "open".into(),
            args: resolve_mac_open_args(editor, app, target),
        });
    }

    if !editor.commands.is_empty() {
        let fallback = resolve_fallback_editor_command(editor)
            .ok_or_else(|| format!("Unsupported editor: {}", editor.id))?;
        return Ok(EditorLaunch {
            command: fallback.to_string(),
            args: resolve_command_editor_args(editor, target, fallback),
        });
    }

    if editor.id == "file-manager" {
        return Ok(resolve_file_manager_launch(target));
    }

    Err(format!("Unsupported editor: {}", editor.id))
}

fn spawn_detached(command: &str, args: &[String]) -> Result<(), String> {
    if on_path(command).is_none() {
        return Err(format!("Editor command not found: {command}"));
    }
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

fn editor_launches_equal(left: &EditorLaunch, right: &EditorLaunch) -> bool {
    left.command == right.command && left.args == right.args
}

fn launch_detached_with_editor_fallback(
    editor: &Editor,
    target: &str,
    launch: &EditorLaunch,
) -> Result<(), String> {
    match spawn_detached(&launch.command, &launch.args) {
        Ok(()) => Ok(()),
        Err(primary_error) => {
            let fallback = resolve_windows_editor_uri_launch(editor, target);
            match fallback {
                Some(fallback) if !editor_launches_equal(launch, &fallback) => {
                    spawn_detached(&fallback.command, &fallback.args)
                }
                _ => Err(primary_error),
            }
        }
    }
}

pub fn open_in_editor(payload: &Value) -> Result<Value, crate::todo::WsErr> {
    let editor_id = payload
        .get("editor")
        .and_then(|v| v.as_str())
        .unwrap_or("vscode");
    let target = payload.get("cwd").and_then(|v| v.as_str()).unwrap_or("");

    if target.is_empty() {
        return Err(crate::todo::err_pub("Missing required field: cwd"));
    }

    if editor_id == "system-default" {
        return spawn_detached(&file_manager_command(), &[target.to_string()])
            .map(|()| Value::Null)
            .map_err(crate::todo::err_pub);
    }

    let Some(editor) = EDITORS.iter().find(|editor| editor.id == editor_id) else {
        return Err(crate::todo::err_pub(format!(
            "Unsupported editor: {editor_id}"
        )));
    };

    let launch = resolve_editor_launch(editor, target).map_err(crate::todo::err_pub)?;
    launch_detached_with_editor_fallback(editor, target, &launch)
        .map(|()| Value::Null)
        .map_err(crate::todo::err_pub)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn editor(id: &str) -> &'static Editor {
        EDITORS.iter().find(|editor| editor.id == id).unwrap()
    }

    #[test]
    fn goto_editors_preserve_file_line_column_targets() {
        let target = r"C:\repo\src\main.rs:12:7";
        assert!(parse_target_path_and_position(target).is_some());
        assert_eq!(
            resolve_command_editor_args(editor("vscode"), target, "code"),
            vec!["--goto".to_string(), target.to_string()],
        );
        assert_eq!(
            resolve_command_editor_args(editor("vscode"), r"C:\repo", "code"),
            vec![r"C:\repo".to_string()],
        );
    }

    #[test]
    fn line_column_editors_split_position_from_path() {
        assert_eq!(
            resolve_command_editor_args(editor("idea"), r"C:\repo\src\main.rs:12:7", "idea"),
            vec![
                "--line".to_string(),
                "12".to_string(),
                "--column".to_string(),
                "7".to_string(),
                r"C:\repo\src\main.rs".to_string(),
            ],
        );
    }

    #[test]
    fn terminal_commands_receive_platform_specific_working_directory_args() {
        assert_eq!(
            terminal_command_args("wt", r"C:\repo"),
            vec!["-d", r"C:\repo"]
        );
        assert_eq!(
            terminal_command_args("cmd", r"C:\repo"),
            vec!["/K", "cd", "/d", r"C:\repo"]
        );
        assert_eq!(
            terminal_command_args("powershell", r"C:\repo with 'quote'"),
            vec![
                "-NoExit",
                "-Command",
                "Set-Location -LiteralPath 'C:\\repo with ''quote'''",
            ],
        );
        assert_eq!(
            terminal_command_args("wezterm", r"C:\repo"),
            vec!["start", "--cwd", r"C:\repo"],
        );
    }

    #[test]
    fn windows_editor_uri_matches_upstream_file_url_shape() {
        assert_eq!(
            resolve_windows_editor_uri("vscode", r"C:\repo\src\main file.rs:12:7"),
            "vscode://file/C:/repo/src/main%20file.rs:12:7",
        );
        assert_eq!(
            resolve_windows_editor_uri("vscode", r"\\server\share\src\main.rs:12"),
            "vscode://file//server/share/src/main.rs:12",
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_command_scan_respects_executable_extensions() {
        let names = ["wt.cmd", "idea.sh", "cursor.exe"]
            .into_iter()
            .map(str::to_string)
            .collect::<std::collections::HashSet<_>>();
        assert!(windows_command_in_scan("wt", &names));
        assert!(windows_command_in_scan("cursor", &names));
        assert!(!windows_command_in_scan("idea.sh", &names));
        assert!(!windows_command_in_scan("zed", &names));
    }

    #[test]
    fn editor_matrix_covers_upstream_ids() {
        let ids = EDITORS.iter().map(|editor| editor.id).collect::<Vec<_>>();
        for expected in [
            "cursor",
            "trae",
            "vscode",
            "vscode-insiders",
            "vscodium",
            "zed",
            "windsurf",
            "sublime",
            "antigravity",
            "ghostty",
            "muxy",
            "terminal",
            "iterm",
            "warp",
            "xcode",
            "idea",
            "webstorm",
            "pycharm",
            "phpstorm",
            "goland",
            "clion",
            "rider",
            "rubymine",
            "datagrip",
            "rustrover",
            "android-studio",
            "file-manager",
            "system-default",
        ] {
            assert!(ids.contains(&expected), "missing {expected}");
        }
    }
}
