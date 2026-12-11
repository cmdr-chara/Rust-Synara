//! Native desktop notification dispatch.

#[cfg(target_os = "windows")]
pub fn desktop_notify(title: &str, body: &str) {
    use base64::Engine as _;
    use std::os::windows::process::CommandExt;

    fn ps_quote(value: &str) -> String {
        format!("'{}'", value.replace('\'', "''"))
    }

    // NotifyIcon balloon tips are the lowest-common-denominator native Windows
    // notification path that works for an unpackaged portable executable. The
    // helper process keeps the transient tray icon alive long enough for the
    // shell to display the balloon, then removes it.
    let script = format!(
        "Add-Type -AssemblyName System.Windows.Forms; \
         Add-Type -AssemblyName System.Drawing; \
         $n=New-Object System.Windows.Forms.NotifyIcon; \
         $n.Icon=[System.Drawing.SystemIcons]::Information; \
         $n.Visible=$true; \
         $n.BalloonTipTitle={}; \
         $n.BalloonTipText={}; \
         $n.ShowBalloonTip(5000); \
         Start-Sleep -Seconds 7; \
         $n.Dispose()",
        ps_quote(title),
        ps_quote(body)
    );
    let utf16: Vec<u8> = script
        .encode_utf16()
        .flat_map(|unit| unit.to_le_bytes())
        .collect();
    let encoded = base64::engine::general_purpose::STANDARD.encode(utf16);
    let mut command = std::process::Command::new("powershell.exe");
    command
        .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-EncodedCommand", &encoded])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    let _ = command.spawn();
}

/// Whether the foreground Windows window belongs to this shell process.
/// `App::on_focus` is kept as the cross-platform fallback, but querying the
/// foreground process avoids missing a degradation of window activation events
/// on Windows while the shell is behind another application.
#[cfg(target_os = "windows")]
pub fn window_in_foreground(_fallback: bool) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId,
    };
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd == 0 {
            return false;
        }
        let mut process_id = 0u32;
        GetWindowThreadProcessId(hwnd, &mut process_id);
        process_id == std::process::id()
    }
}

#[cfg(not(target_os = "windows"))]
pub fn window_in_foreground(fallback: bool) -> bool {
    fallback
}

#[cfg(not(target_os = "windows"))]
pub fn desktop_notify(_title: &str, _body: &str) {}
