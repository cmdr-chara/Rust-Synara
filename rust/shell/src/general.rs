use crate::ShellState;
use crate::commands::{ShellCommand, send};
use serde_json::{Value, json};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Menu {
    Threads,
    Time,
}

impl Menu {
    pub fn title(self) -> &'static str {
        match self {
            Self::Threads => "New threads",
            Self::Time => "Time format",
        }
    }

    pub fn choices(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::Threads => &[("local", "Local"), ("worktree", "New worktree")],
            Self::Time => &[
                ("locale", "System default"),
                ("12-hour", "12-hour"),
                ("24-hour", "24-hour"),
            ],
        }
    }

    pub fn current(self, s: &ShellState) -> (&'static str, &'static str) {
        let value = match self {
            Self::Threads => s.general.default_mode,
            Self::Time => s.general.timestamp_format,
        };
        self.choices()
            .iter()
            .copied()
            .find(|&(key, _)| key == value)
            .unwrap_or(self.choices()[0])
    }

    pub fn select(self, s: &mut ShellState, value: &'static str) {
        s.general.menu = None;
        match self {
            Self::Threads => send(ShellCommand::UpdateGeneral(
                json!({"defaultThreadEnvMode":value}),
            )),
            Self::Time => {
                s.general.timestamp_format = value;
                crate::preferences::save_appearance_settings(s);
            }
        }
    }
}

pub const POWER: [(&str, &str); 3] = [("always", "On"), ("agent", "Agent"), ("off", "Off")];

pub fn set_power(index: usize) {
    send(ShellCommand::UpdateGeneral(
        json!({"keepAwakeMode": POWER[index].0}),
    ));
}

#[derive(Clone)]
pub struct General {
    pub menu: Option<Menu>,
    pub default_mode: &'static str,
    pub timestamp_format: &'static str,
    pub power_available: bool,
    pub power_index: usize,
    pub power_status: String,
}

impl Default for General {
    fn default() -> Self {
        Self {
            menu: None,
            default_mode: "local",
            timestamp_format: "locale",
            power_available: cfg!(target_os = "macos"),
            power_index: 2,
            power_status: "Off · Idle".into(),
        }
    }
}

impl General {
    pub fn apply_power(&mut self, state: &Value) {
        self.power_available = state["available"].as_bool().unwrap_or(false);
        self.power_index = POWER
            .iter()
            .position(|&(mode, _)| state["mode"] == mode)
            .unwrap_or(2);
        let activity = if state["active"] == true {
            "Active"
        } else {
            "Idle"
        };
        self.power_status = state["error"]
            .as_str()
            .map(String::from)
            .unwrap_or_else(|| format!("{} · {activity}", POWER[self.power_index].1));
    }

    pub fn restore_server_defaults(&self) {
        let mut patch = json!({});
        if self.default_mode != "local" {
            patch["defaultThreadEnvMode"] = json!("local");
        }
        if self.power_index != 2 {
            patch["keepAwakeMode"] = json!("off");
        }
        if patch != json!({}) {
            send(ShellCommand::UpdateGeneral(patch));
        }
    }
}

#[cfg(target_os = "macos")]
fn system_uses_twelve_hours() -> bool {
    use objc2_foundation::{NSDateFormatter, NSLocale, NSString};
    // The "j" skeleton follows the user's clock override as well as their locale.
    NSDateFormatter::dateFormatFromTemplate_options_locale(
        &NSString::from_str("j"),
        0,
        Some(&NSLocale::currentLocale()),
    )
    .is_some_and(|format| format.to_string().contains(['h', 'K']))
}

#[cfg(windows)]
fn system_uses_twelve_hours() -> bool {
    use windows_sys::Win32::Globalization::{GetLocaleInfoEx, LOCALE_ITIME};
    let mut value = [0u16; 2];
    // Null selects the user's locale. LOCALE_ITIME is a digit plus the NUL terminator.
    let len = unsafe { GetLocaleInfoEx(std::ptr::null(), LOCALE_ITIME, value.as_mut_ptr(), 2) };
    len == 2 && value[0] == u16::from(b'0')
}

#[cfg(target_os = "linux")]
fn system_uses_twelve_hours() -> bool {
    // A private locale avoids mutating the process-wide LC_TIME on the render thread.
    unsafe {
        let locale = libc::newlocale(libc::LC_TIME_MASK, c"".as_ptr(), std::ptr::null_mut());
        if locale.is_null() {
            return false;
        }
        let format = libc::nl_langinfo_l(libc::T_FMT, locale);
        let twelve = !format.is_null()
            && std::ffi::CStr::from_ptr(format)
                .to_bytes()
                .windows(2)
                .any(|part| matches!(part, b"%I" | b"%r" | b"%l"));
        libc::freelocale(locale);
        twelve
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn system_uses_twelve_hours() -> bool {
    false
}

impl General {
    pub fn clock(&self, time: chrono::NaiveTime) -> String {
        static SYSTEM_TWELVE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let twelve = match self.timestamp_format {
            "12-hour" => true,
            "24-hour" => false,
            _ => *SYSTEM_TWELVE.get_or_init(system_uses_twelve_hours),
        };
        time.format(if twelve { "%-I:%M %p" } else { "%H:%M" })
            .to_string()
    }

    pub fn message_time(&self, raw: &str) -> String {
        chrono::DateTime::parse_from_rfc3339(raw)
            .map(|dt| dt.with_timezone(&chrono::Local).time())
            .or_else(|_| {
                chrono::NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S%.f")
                    .map(|dt| dt.and_utc().with_timezone(&chrono::Local).time())
            })
            .map(|time| self.clock(time))
            .unwrap_or_default()
    }

    pub fn run_timestamp(&self, raw: Option<&str>) -> String {
        let Some(raw) = raw else { return "—".into() };
        let Ok(dt) = chrono::DateTime::parse_from_rfc3339(raw) else {
            return raw.to_string();
        };
        let local = dt.with_timezone(&chrono::Local);
        let time = self.clock(local.time());
        match (local.date_naive() - chrono::Local::now().date_naive()).num_days() {
            0 => format!("Today at {time}"),
            1 => format!("Tomorrow at {time}"),
            -1 => format!("Yesterday at {time}"),
            _ => format!("{}, {time}", local.format("%-d %b %Y")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::ProjectRow;

    #[test]
    fn new_draft_uses_current_default_without_overriding_explicit_workspace() {
        let mut state = ShellState::default();
        state.projects = ["first", "second"]
            .map(|id| ProjectRow {
                id: id.into(),
                kind: "project".into(),
                ..Default::default()
            })
            .to_vec();
        assert_eq!(state.draft_mode(), "local");
        state.general.default_mode = "worktree";
        assert_eq!(state.draft_mode(), "worktree");
        state.composer_thread_mode = Some("local");
        state.draft_project_id = Some("second".into());
        assert_eq!(state.draft_project().unwrap().id, "second");
        assert_eq!(state.draft_mode(), "local");
        state.projects.pop();
        assert!(state.draft_project().is_none());
        state.reset_draft_workspace();
        assert_eq!(state.draft_project().unwrap().id, "first");
        assert_eq!(state.draft_mode(), "worktree");
    }

    #[test]
    fn local_clock_renders_midnight_noon_and_equivalent_offsets() {
        let mut general = General {
            timestamp_format: "12-hour",
            ..General::default()
        };
        let noon = chrono::NaiveTime::from_hms_opt(12, 5, 0).unwrap();
        assert_eq!(general.clock(chrono::NaiveTime::MIN), "12:00 AM");
        assert_eq!(general.clock(noon), "12:05 PM");
        general.timestamp_format = "24-hour";
        assert_eq!(general.clock(chrono::NaiveTime::MIN), "00:00");
        assert_eq!(general.clock(noon), "12:05");
        let local = general.message_time("2026-01-01T09:30:00Z");
        assert!(!local.is_empty());
        assert_eq!(local, general.message_time("2026-01-01T11:30:00+02:00"));
        assert_eq!(local, general.message_time("2026-01-01T09:30:00"));
        assert_eq!(general.message_time("unknown"), "");
    }
}
