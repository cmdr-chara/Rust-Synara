use crate::{ShellState, state::StickyModelSelection};
use crate::commands::{ShellCommand, send};
use serde_json::{Value, json};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Menu {
    Threads,
    Time,
    TitleWords,
    ProjectOrder,
    ThreadOrder,
    SidebarOrder,
    WritingStyle,
}

impl Menu {
    pub fn title(self) -> &'static str {
        match self {
            Self::WritingStyle => "Source control writing style",
            Self::Threads => "New threads",
            Self::Time => "Time format",
            Self::TitleWords => "Max title words",
            Self::ProjectOrder | Self::SidebarOrder => "Project order",
            Self::ThreadOrder => "Thread order",
        }
    }

    pub fn choices(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::WritingStyle => &[
                ("repository", "Repository conventions"),
                ("conventional", "Conventional Commits"),
                ("custom", "Custom instructions"),
            ],
            Self::TitleWords => &[
                ("3", "3 words"), ("4", "4 words"), ("5", "5 words"),
                ("6", "6 words"), ("7", "7 words"), ("8", "8 words"),
            ],
            Self::ProjectOrder | Self::SidebarOrder => &[
                ("updated_at", "Recently active"),
                ("created_at", "Recently added"),
                ("manual", "Manual order"),
            ],
            Self::ThreadOrder => &[("updated_at", "Recently active"), ("created_at", "Newest first")],
            Self::Threads => &[("local", "Local"), ("worktree", "New worktree")],
            Self::Time => &[
                ("locale", "System default"),
                ("12-hour", "12-hour"),
                ("24-hour", "24-hour"),
            ],
        }
    }

    pub fn default_key(self) -> &'static str {
        match self {
            Self::TitleWords => "6",
            Self::ProjectOrder | Self::SidebarOrder => "manual",
            _ => self.choices()[0].0,
        }
    }

    pub fn read_key(self, value: Option<&str>) -> &'static str {
        self.choices().iter().map(|&(key, _)| key)
            .find(|&key| value == Some(key))
            .unwrap_or_else(|| self.default_key())
    }

    pub fn current(self, s: &ShellState) -> (&'static str, &'static str) {
        let value = match self {
            Self::WritingStyle => s.general.writing_style,
            Self::Threads => s.general.default_mode,
            Self::Time => s.general.timestamp_format,
            Self::TitleWords => s.general.title_words,
            Self::ProjectOrder | Self::SidebarOrder => s.general.project_order,
            Self::ThreadOrder => s.general.thread_order,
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
            Self::WritingStyle => {
                send(ShellCommand::UpdateGeneral(json!({"sourceControlWritingStyle":value})));
            }
            Self::TitleWords => {
                if let Ok(words @ 3..=8) = value.parse::<u8>() {
                    send(ShellCommand::UpdateGeneral(json!({"threadTitleMaxWords": words})));
                }
            }
            Self::ProjectOrder | Self::SidebarOrder | Self::ThreadOrder => {
                if self == Self::ThreadOrder {
                    s.general.thread_order = value;
                } else {
                    s.general.project_order = value;
                }
                s.sidebar_order.held.clear();
                crate::preferences::save_appearance_settings(s);
            }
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

pub const SIDECHAT_EXPIRY: [&str; 3] = ["1h", "24h", "never"];

pub fn follow_up_mode(behavior: &str, active: bool, opposite: bool) -> &str {
    if !active {
        return "queue";
    }
    if !opposite {
        return behavior;
    }
    if behavior == "queue" { "steer" } else { "queue" }
}

pub fn git_model(value: &Value) -> StickyModelSelection {
    let provider = value["provider"].as_str().unwrap_or("codex");
    StickyModelSelection {
        provider: provider.into(),
        instance_id: value["instanceId"].as_str().unwrap_or(provider).into(),
        slug: value["model"].as_str().unwrap_or("gpt-6-luna").into(),
        options: None,
    }
}

pub fn select_git_model(s: &mut ShellState, model: &StickyModelSelection) {
    s.general.git_model_open = false;
    send(ShellCommand::UpdateGeneral(json!({"textGenerationModelSelection":{
        "provider": model.provider, "instanceId": model.instance_id,
        "model": model.slug, "options": null
    }})));
}

pub fn reset_git_model(s: &mut ShellState) {
    select_git_model(s, &git_model(&Value::Null));
}

#[derive(Clone)]
pub struct General {
    pub git_model: StickyModelSelection,
    pub git_model_open: bool,
    pub writing_style: &'static str,
    pub instructions: rune::TextEdit,
    pub instructions_due: Option<f64>,
    pub title_words: &'static str,
    pub project_order: &'static str,
    pub thread_order: &'static str,
    pub follow_up: &'static str,
    pub voice_enter: &'static str,
    pub sidechat_expiry: usize,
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
            git_model: git_model(&Value::Null),
            git_model_open: false,
            writing_style: "repository",
            instructions: Default::default(),
            instructions_due: None,
            title_words: Menu::TitleWords.default_key(),
            project_order: Menu::ProjectOrder.default_key(),
            thread_order: Menu::ThreadOrder.default_key(),
            follow_up: "queue",
            voice_enter: "stop",
            sidechat_expiry: 0,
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

    pub fn git_model_changed(&self) -> bool {
        self.git_model != git_model(&Value::Null)
    }

    pub fn writing_changed(&self) -> bool {
        self.writing_style != "repository" || !self.instructions.text.is_empty()
    }

    pub fn reset_writing(&mut self) {
        self.instructions = Default::default();
        self.instructions_due = None;
        send(ShellCommand::UpdateGeneral(json!({
            "sourceControlWritingStyle": "repository",
            "sourceControlCustomInstructions": ""
        })));
    }

    pub fn poll_instructions(s: &mut ShellState, tx: &mut rune::Tx) {
        let Some(due) = s.general.instructions_due else { return };
        if s.surface == "settings" && s.settings_section == "models"
            && s.general.writing_style == "custom" && tx.focused() == Some("git-instructions")
            && due > tx.clock()
        {
            tx.wake_after(std::time::Duration::from_secs_f64(due - tx.clock()));
            return;
        }
        s.general.instructions_due = None;
        send(ShellCommand::UpdateGeneral(json!({
            "sourceControlCustomInstructions": s.general.instructions.text
        })));
    }

    pub fn restore_server_defaults(&self) {
        let mut patch = json!({});
        if self.title_words != "6" {
            patch["threadTitleMaxWords"] = json!(6);
        }
        if self.sidechat_expiry != 0 {
            patch["sidechatExpiry"] = json!("1h");
        }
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
    fn opposite_follow_up_only_overrides_an_active_turn() {
        for behavior in ["queue", "steer"] {
            assert_eq!(follow_up_mode(behavior, false, true), "queue");
            assert_eq!(follow_up_mode(behavior, false, false), "queue");
            assert_eq!(follow_up_mode(behavior, true, false), behavior);
        }
        assert_eq!(follow_up_mode("queue", true, true), "steer");
        assert_eq!(follow_up_mode("steer", true, true), "queue");
    }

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
