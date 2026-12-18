pub(crate) mod workspace;
pub(crate) mod imports;
use workspace::Mode;
use crate::feedback::open_feedback_dialog;
use crate::{
    Color, El, Kit, ShellState, col, el, motion, open_new_chat_landing, provider_glyph, row,
    text, type_,
};
use crate::preferences::{assign_theme_mode, color_scheme_for_theme_mode, save_theme_mode};
use crate::settings::{
    SettingsSearchEntry, ranked_settings_search_entries, select_settings_section,
    settings_search_entry_is_visible, settings_search_entry_target,
};
use crate::workspace_sidebar::thread_sidebar_visible;

pub(crate) fn sidebar_palette_is_browse_query(value: &str) -> bool {
    let value = value.trim_start();
    let windows_drive = value.len() >= 3
        && value.as_bytes()[0].is_ascii_alphabetic()
        && value.as_bytes()[1] == b':'
        && matches!(value.as_bytes()[2], b'/' | b'\\');
    let windows_unc = value.starts_with("\\\\");
    value.starts_with("./")
        || value.starts_with("../")
        || value.starts_with(".\\")
        || value.starts_with("..\\")
        || value.starts_with('/')
        || value.starts_with("~/")
        || (cfg!(target_os = "windows") && (value.starts_with("~\\") || windows_drive || windows_unc))
}

fn palette_preferred_separator(value: &str) -> char {
    if value.starts_with('/') && !value.contains('\\') {
        '/'
    } else {
        '\\'
    }
}

fn palette_last_separator(value: &str) -> Option<usize> {
    value
        .char_indices()
        .rev()
        .find(|(_, ch)| *ch == '/' || *ch == '\\')
        .map(|(index, _)| index)
}

fn palette_has_trailing_separator(value: &str) -> bool {
    value.ends_with('/') || value.ends_with('\\')
}

fn palette_trim_trailing_separators(value: &str) -> String {
    let trimmed = value.trim_end_matches(['/', '\\']);
    if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' {
        return format!("{trimmed}\\");
    }
    if trimmed.is_empty() {
        value.to_string()
    } else {
        trimmed.to_string()
    }
}

fn sidebar_palette_browse_leaf(value: &str) -> String {
    if palette_has_trailing_separator(value) {
        return String::new();
    }
    match palette_last_separator(value) {
        Some(index) => value[index + 1..].to_string(),
        None => value.to_string(),
    }
}

fn sidebar_palette_browse_parent(value: &str) -> Option<String> {
    let trimmed = palette_trim_trailing_separators(value.trim());
    if trimmed == "/" || trimmed == "\\" || (trimmed.len() == 3 && trimmed.as_bytes()[1] == b':') {
        return None;
    }
    let index = palette_last_separator(&trimmed)?;
    if index == 2 && trimmed.as_bytes()[1] == b':' {
        return Some(format!("{}\\", &trimmed[..2]));
    }
    if index == 0 {
        return Some(trimmed[..1].to_string());
    }
    Some(trimmed[..=index].to_string())
}

fn sidebar_palette_can_browse_up(value: &str) -> bool {
    palette_has_trailing_separator(value.trim()) && sidebar_palette_browse_parent(value.trim()).is_some()
}

fn sidebar_palette_normalize_project_path(value: &str) -> String {
    palette_trim_trailing_separators(value.trim())
}

static PALETTE_SYSTEM_ICON: rune::Icon = rune::Icon {
    name: "palette-system",
    view: 24.0,
    body: r#"<g><rect x="4.75" y="5.25" width="14.5" height="10.5" rx="1.75" stroke="currentColor" stroke-width="1.5"/><path d="M3.25 18.75H20.75" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"/></g>"#,
};
static PALETTE_SUN_ICON: rune::Icon = rune::Icon {
    name: "palette-sun",
    view: 24.0,
    body: r#"<g><circle cx="12" cy="12" r="4" stroke="currentColor" stroke-width="1.5"/><path d="M12 3.25V5M12 19V20.75M3.25 12H5M19 12H20.75M5.8 5.8L7.05 7.05M16.95 16.95L18.2 18.2M18.2 5.8L16.95 7.05M7.05 16.95L5.8 18.2" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"/></g>"#,
};
static PALETTE_MOON_ICON: rune::Icon = rune::Icon {
    name: "palette-moon",
    view: 24.0,
    body: r#"<path d="M15.6 3.9A8.7 8.7 0 1 0 20.1 15.6A7.2 7.2 0 0 1 15.6 3.9Z" stroke="currentColor" stroke-width="1.5" stroke-linejoin="round"/>"#,
};

fn palette_query_tokens(query: &str) -> Vec<String> {
    query
        .split_whitespace()
        .map(str::to_ascii_lowercase)
        .filter(|token| !token.is_empty())
        .collect()
}

fn palette_has_exact_token(query: &str, wanted: &str) -> bool {
    palette_query_tokens(query).iter().any(|token| token == wanted)
}

fn palette_has_token_prefix_of(query: &str, keyword: &str) -> bool {
    palette_query_tokens(query)
        .iter()
        .any(|token| token.len() >= 2 && keyword.starts_with(token))
}

fn palette_theme_command_modes(query: &str, resolved_dark: bool) -> Vec<&'static str> {
    let normalized = query.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return Vec::new();
    }
    if ["system", "auto", "automatic", "os"]
        .iter()
        .any(|token| palette_has_exact_token(&normalized, token))
    {
        return vec!["system"];
    }
    if palette_has_exact_token(&normalized, "light") {
        return vec!["light", "system"];
    }
    if palette_has_exact_token(&normalized, "dark") {
        return vec!["dark", "system"];
    }
    if palette_has_token_prefix_of(&normalized, "theme")
        || palette_has_token_prefix_of(&normalized, "appearance")
    {
        return vec![if resolved_dark { "light" } else { "dark" }, "system"];
    }
    Vec::new()
}

fn palette_theme_command_title(mode: &str) -> String {
    format!("Switch to {mode} theme")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SidebarPaletteTarget {
    Import(imports::Choice),
    View(workspace::View),
    Location(workspace::Location),
    Editor(&'static str),
    Fix(usize),
    BrowseUp,
    Folder(String),
    Action(&'static str),
    Settings(&'static SettingsSearchEntry),
    ThemeMode(&'static str),
    Thread(String),
    Project(String),
}

#[derive(Clone, Debug)]
struct SidebarPaletteRow {
    target: SidebarPaletteTarget,
    group: &'static str,
    title: String,
    meta: String,
    snippet: Option<String>,
    score: i32,
    recency: String,
}

fn palette_normalize(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

fn palette_score_text(label: &str, query: &str, exact: i32, prefix: i32, contains: i32) -> Option<i32> {
    if query.is_empty() {
        return Some(0);
    }
    let label = palette_normalize(label);
    if label == query {
        Some(exact)
    } else if label.starts_with(query) {
        Some(prefix)
    } else if label.contains(query) {
        Some(contains)
    } else {
        None
    }
}

fn palette_tokens_match(query: &str, fields: &[String]) -> bool {
    let tokens: Vec<&str> = query.split_whitespace().collect();
    tokens.len() > 1
        && tokens
            .iter()
            .all(|token| fields.iter().any(|field| field.contains(token)))
}

fn palette_snippet(text: &str, query: &str) -> Option<String> {
    let display = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if display.is_empty() {
        return None;
    }
    let lower = display.to_ascii_lowercase();
    let start = lower.find(query).unwrap_or(0);
    let prefix_chars = display[..start.min(display.len())]
        .chars()
        .count()
        .saturating_sub(28);
    let byte_start = display
        .char_indices()
        .map(|(index, _)| index)
        .nth(prefix_chars)
        .unwrap_or(0);
    let mut snippet: String = display[byte_start..].chars().take(88).collect();
    if byte_start > 0 {
        snippet = format!("…{snippet}");
    }
    if display[byte_start..].chars().count() > 88 {
        snippet.push('…');
    }
    Some(snippet)
}

struct SidebarPaletteActionDef {
    id: &'static str,
    label: &'static str,
    description: &'static str,
    keywords: &'static [&'static str],
    shortcut_command: Option<&'static str>,
    group: &'static str,
}

fn sidebar_palette_actions() -> &'static [SidebarPaletteActionDef] {
    &[
        SidebarPaletteActionDef {
            id: "new-chat",
            label: "New chat",
            description: "Open the new chat landing screen.",
            keywords: &["chat", "new", "home"],
            shortcut_command: Some("chat.newChat"),
            group: "quick",
        },
        SidebarPaletteActionDef {
            id: "import-thread",
            label: "Import thread from…",
            description: "Import a conversation from another provider.",
            keywords: &["import", "chat", "thread", "session"],
            shortcut_command: Some("sidebar.importThread"),
            group: "quick",
        },
        SidebarPaletteActionDef {
            id: "new-thread",
            label: "New thread",
            description: "Start a fresh thread in the current or most recently used project.",
            keywords: &["thread", "new", "project"],
            shortcut_command: Some("chat.new"),
            group: "quick",
        },
        SidebarPaletteActionDef {
            id: "add-project",
            label: "Add project",
            description: "Open a repository or folder in the sidebar.",
            keywords: &["folder", "repo", "repository", "open"],
            shortcut_command: Some("sidebar.addProject"),
            group: "quick",
        },
        SidebarPaletteActionDef {
            id: "go-inbox",
            label: "Go to Inbox",
            description: "Open Inbox.",
            keywords: &["Inbox", "go", "navigate"],
            shortcut_command: None,
            group: "quick",
        },
        SidebarPaletteActionDef {
            id: "go-mates",
            label: "Go to Mates",
            description: "Open Mates.",
            keywords: &["Mates", "go", "navigate"],
            shortcut_command: None,
            group: "quick",
        },
        SidebarPaletteActionDef {
            id: "go-tasks",
            label: "Go to Tasks",
            description: "Open Tasks.",
            keywords: &["Tasks", "go", "navigate"],
            shortcut_command: None,
            group: "quick",
        },
        SidebarPaletteActionDef {
            id: "go-automations",
            label: "Go to Automations",
            description: "Open Automations.",
            keywords: &["Automations", "go", "navigate"],
            shortcut_command: None,
            group: "quick",
        },
        SidebarPaletteActionDef {
            id: "feedback",
            label: "Feedback Synara",
            description: "Send feedback or report an issue to the Synara team.",
            keywords: &["feedback", "bug", "issue", "problem", "report", "support", "synara"],
            shortcut_command: None,
            group: "settings",
        },
        SidebarPaletteActionDef {
            id: "settings",
            label: "Settings",
            description: "Open app settings.",
            keywords: &["preferences", "config"],
            shortcut_command: None,
            group: "settings",
        },
        SidebarPaletteActionDef {
            id: "usage-settings",
            label: "Usage settings",
            description: "Open provider usage and remaining credits.",
            keywords: &["usage", "limits", "credits", "quota", "providers"],
            shortcut_command: Some("settings.usage"),
            group: "settings",
        },
    ]
}

fn sidebar_palette_action_score(action: &SidebarPaletteActionDef, query: &str) -> Option<i32> {
    if query.is_empty() {
        return Some(0);
    }
    let label = palette_normalize(action.label);
    let description = palette_normalize(action.description);
    let keywords: Vec<String> = action.keywords.iter().map(|keyword| palette_normalize(keyword)).collect();
    if label == query {
        return Some(140);
    }
    if label.starts_with(query) {
        return Some(120);
    }
    if keywords.iter().any(|keyword| keyword == query) {
        return Some(110);
    }
    if label.contains(query) {
        return Some(100);
    }
    if keywords.iter().any(|keyword| keyword.contains(query)) {
        return Some(90);
    }
    if description.contains(query) {
        return Some(70);
    }
    let mut fields = vec![label, description];
    fields.extend(keywords);
    if palette_tokens_match(query, &fields) {
        return Some(60);
    }
    None
}

fn sidebar_palette_shortcut_label(s: &ShellState, command: Option<&str>) -> String {
    let Some(command) = command else {
        return String::new();
    };
    crate::keybindings::label_for_command(&s.keybindings, command, &|_| true)
        .or_else(|| crate::keybindings::label_for_command(&s.default_keybindings, command, &|_| true))
        .unwrap_or_default()
}

fn sidebar_palette_rows(s: &ShellState) -> Vec<SidebarPaletteRow> {
    if s.workspace_palette.mode != Mode::General {
        return workspace::rows(s);
    }
    let raw_query = s.sidebar_palette_input.text.trim();
    let query = palette_normalize(&s.sidebar_palette_input.text);
    let mut rows = Vec::new();
    if !raw_query.is_empty() && sidebar_palette_is_browse_query(raw_query) {
        if sidebar_palette_can_browse_up(raw_query) {
            rows.push(SidebarPaletteRow {
                target: SidebarPaletteTarget::BrowseUp,
                group: "Folders",
                title: "..".into(),
                meta: String::new(),
                snippet: None,
                score: 1_000,
                recency: String::new(),
            });
        }
        for (name, full_path) in s.sidebar_palette_browse_entries.iter().take(12) {
            rows.push(SidebarPaletteRow {
                target: SidebarPaletteTarget::Folder(full_path.clone()),
                group: "Folders",
                title: name.clone(),
                meta: String::new(),
                snippet: None,
                score: 100,
                recency: String::new(),
            });
        }
        return rows;
    }
    let mut thread_candidates = Vec::new();
    for thread in s.threads.iter().filter(|thread| thread_sidebar_visible(thread)) {
        let project_name = s
            .projects
            .iter()
            .find(|project| project.id == thread.project_id)
            .map(|project| project.name.as_str())
            .unwrap_or("Unknown project");
        let mut score;
        let mut snippet = None;
        if query.is_empty() {
            score = Some(0);
        } else {
            score = palette_score_text(&thread.title, &query, 170, 145, 125);
            if score.is_none() {
                let server = s.sidebar_palette_server_matches.get(&thread.id);
                let message_text = server
                    .map(|(excerpt, _)| excerpt.as_str())
                    .unwrap_or(thread.preview.as_str());
                if let Some(message_score) = palette_score_text(message_text, &query, 165, 155, 145) {
                    score = Some(message_score);
                    snippet = palette_snippet(message_text, &query);
                } else if server.is_some() {
                    score = Some(132);
                    snippet = palette_snippet(message_text, &query);
                } else {
                    let normalized_message = palette_normalize(&thread.preview);
                    if palette_tokens_match(&query, &[normalized_message]) {
                        score = Some(132);
                        snippet = palette_snippet(&thread.preview, &query);
                    }
                }
            }
            if score.is_none() {
                score = palette_score_text(project_name, &query, 90, 80, 65);
            }
        }
        if let Some(score) = score {
            thread_candidates.push(SidebarPaletteRow {
                target: SidebarPaletteTarget::Thread(thread.id.clone()),
                group: if query.is_empty() { "Recent chats" } else { "Threads" },
                title: if thread.title.trim().is_empty() {
                    "Untitled thread".into()
                } else {
                    thread.title.clone()
                },
                meta: project_name.to_string(),
                snippet,
                score,
                recency: if thread.updated_at.is_empty() {
                    thread.created_at.clone()
                } else {
                    thread.updated_at.clone()
                },
            });
        }
    }
    thread_candidates.sort_by(|left, right| {
        right
            .score
            .cmp(&left.score)
            .then_with(|| right.recency.cmp(&left.recency))
            .then_with(|| left.title.len().cmp(&right.title.len()))
    });
    rows.extend(
        thread_candidates
            .into_iter()
            .take(if query.is_empty() { 3 } else { 8 }),
    );

    let mut action_candidates = Vec::new();
    for (index, action) in sidebar_palette_actions().iter().enumerate() {
        if let Some(score) = sidebar_palette_action_score(action, &query) {
            action_candidates.push((index, score, action));
        }
    }
    action_candidates.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
    rows.extend(
        action_candidates
            .into_iter()
            .map(|(_, score, action)| SidebarPaletteRow {
                target: SidebarPaletteTarget::Action(action.id),
                group: if query.is_empty() {
                    if action.group == "settings" { "Settings" } else { "Quick actions" }
                } else {
                    "Actions"
                },
                title: action.label.into(),
                meta: sidebar_palette_shortcut_label(s, action.shortcut_command),
                snippet: None,
                score,
                recency: String::new(),
            }),
    );

    if !query.is_empty() {
        rows.extend(
            ranked_settings_search_entries(&s.sidebar_palette_input.text)
                .into_iter()
                .filter(|entry| settings_search_entry_is_visible(s, entry))
                .map(|entry| SidebarPaletteRow {
                    target: SidebarPaletteTarget::Settings(entry),
                    group: "Settings",
                    title: entry.title.into(),
                    meta: entry.section_label.into(),
                    snippet: None,
                    score: 0,
                    recency: String::new(),
                }),
        );
    }

    if !query.is_empty() {
        let mut project_candidates = Vec::new();
        for project in &s.projects {
            let folder = std::path::Path::new(&project.root)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(project.root.as_str());
            let name_score = palette_score_text(&project.name, &query, 150, 130, 105);
            let folder_score = palette_score_text(folder, &query, 145, 120, 95);
            let root_score = if palette_normalize(&project.root).contains(&query) {
                Some(70)
            } else {
                None
            };
            let score = [name_score, folder_score, root_score]
                .into_iter()
                .flatten()
                .max();
            if let Some(score) = score {
                project_candidates.push((project, score));
            }
        }
        project_candidates.sort_by(|left, right| {
            right
                .1
                .cmp(&left.1)
                .then_with(|| left.0.name.cmp(&right.0.name))
        });
        rows.extend(project_candidates.into_iter().take(6).map(|(project, score)| {
            SidebarPaletteRow {
                target: SidebarPaletteTarget::Project(project.id.clone()),
                group: "Projects",
                title: if project.name.trim().is_empty() {
                    "Untitled project".into()
                } else {
                    project.name.clone()
                },
                meta: project.root.clone(),
                snippet: None,
                score,
                recency: String::new(),
            }
        }));
    }

    if !query.is_empty() {
        rows.extend(
            palette_theme_command_modes(&query, s.dark_theme)
                .into_iter()
                .map(|mode| SidebarPaletteRow {
                    target: SidebarPaletteTarget::ThemeMode(mode),
                    group: "Configure",
                    title: palette_theme_command_title(mode),
                    meta: String::new(),
                    snippet: None,
                    score: 0,
                    recency: String::new(),
                }),
        );
    }
    rows
}

pub(super) fn close_sidebar_palette(s: &mut ShellState) {
    s.workspace_palette = Default::default();
    s.sidebar_palette_open = false;
    s.sidebar_palette_input = rune::TextEdit::default();
    s.sidebar_palette_selected = 0;
    s.sidebar_palette_server_query.clear();
    s.sidebar_palette_server_matches.clear();
    s.sidebar_palette_browse_query.clear();
    s.sidebar_palette_browse_parent.clear();
    s.sidebar_palette_browse_entries.clear();
}

pub(super) fn open_sidebar_palette(s: &mut ShellState) {
    s.workspace_palette = Default::default();
    s.sidebar_hidden = false;
    s.sidebar_palette_open = true;
    s.sidebar_palette_input = rune::TextEdit::default();
    s.sidebar_palette_selected = 0;
    s.sidebar_palette_server_query.clear();
    s.sidebar_palette_server_matches.clear();
    s.sidebar_palette_browse_query.clear();
    s.sidebar_palette_browse_parent.clear();
    s.sidebar_palette_browse_entries.clear();
}

fn sidebar_palette_expand_home(value: &str) -> String {
    let home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_default();
    if home.is_empty() {
        return value.to_string();
    }
    if value == "~" {
        return home;
    }
    if let Some(rest) = value.strip_prefix("~/").or_else(|| value.strip_prefix("~\\")) {
        return std::path::Path::new(&home).join(rest).to_string_lossy().to_string();
    }
    value.to_string()
}

fn submit_sidebar_palette_browse_project(s: &mut ShellState) {
    let rows = sidebar_palette_rows(s);
    let selected = rows.get(s.sidebar_palette_selected.min(rows.len().saturating_sub(1)));
    submit_browse_path(s, selected.map(|row| &row.target));
}

fn submit_browse_path(s: &mut ShellState, target: Option<&SidebarPaletteTarget>) {
    let path = match target {
        Some(SidebarPaletteTarget::Folder(path)) => sidebar_palette_normalize_project_path(path),
        _ => sidebar_palette_expand_home(&sidebar_palette_normalize_project_path(
            &s.sidebar_palette_input.text,
        )),
    };
    if path.is_empty() || sidebar_palette_is_browse_query(&path) && !std::path::Path::new(&path).is_absolute() && !path.starts_with('~') {
        return;
    }
    if !std::path::Path::new(&path).exists() {
        let _ = std::fs::create_dir(&path);
    }
    close_sidebar_palette(s);
    crate::commands::send(crate::commands::ShellCommand::CreateProjectAtPath(path, s.active_space_id.clone()));
}

fn activate_sidebar_palette_target(s: &mut ShellState, target: SidebarPaletteTarget) {
    activate_sidebar_palette_target_inner(s, target, true);
}

fn activate_sidebar_palette_target_inner(
    s: &mut ShellState,
    target: SidebarPaletteTarget,
    persist_theme_mode: bool,
) {
    match target {
        SidebarPaletteTarget::BrowseUp => {
            if let Some(parent) = sidebar_palette_browse_parent(&s.sidebar_palette_input.text) {
                s.sidebar_palette_input = rune::TextEdit::new(&parent);
                s.sidebar_palette_selected = 0;
                crate::commands::signal_sidebar_palette_query_changed();
            }
            return;
        }
        SidebarPaletteTarget::Folder(path) => {
            let separator = palette_preferred_separator(&path);
            s.sidebar_palette_input = rune::TextEdit::new(&format!(
                "{}{separator}",
                sidebar_palette_normalize_project_path(&path)
            ));
            s.sidebar_palette_selected = 0;
            crate::commands::signal_sidebar_palette_query_changed();
            return;
        }
        _ => {}
    }
    let active_theme_command = matches!(
        &target,
        SidebarPaletteTarget::ThemeMode(mode) if s.theme_mode == *mode
    );
    if !active_theme_command {
        close_sidebar_palette(s);
    }
    match target {
        SidebarPaletteTarget::Import(_) | SidebarPaletteTarget::View(_) | SidebarPaletteTarget::Location(_)
        | SidebarPaletteTarget::Editor(_) | SidebarPaletteTarget::Fix(_)
        | SidebarPaletteTarget::BrowseUp | SidebarPaletteTarget::Folder(_) => {}
        SidebarPaletteTarget::ThemeMode(mode) => {
            if s.theme_mode != mode {
                assign_theme_mode(s, mode);
                if persist_theme_mode {
                    save_theme_mode(&s.theme_mode);
                }
            }
        }
        SidebarPaletteTarget::Thread(thread_id) => {
            crate::commands::send(crate::commands::ShellCommand::OpenThread(thread_id));
        }
        SidebarPaletteTarget::Project(project_id) => {
            let thread_id = s
                .threads
                .iter()
                .filter(|thread| thread.project_id == project_id && thread_sidebar_visible(thread))
                .max_by(|left, right| {
                    let left_time = if left.updated_at.is_empty() {
                        &left.created_at
                    } else {
                        &left.updated_at
                    };
                    let right_time = if right.updated_at.is_empty() {
                        &right.created_at
                    } else {
                        &right.updated_at
                    };
                    left_time.cmp(right_time)
                })
                .map(|thread| thread.id.clone());
            if let Some(thread_id) = thread_id {
                crate::commands::send(crate::commands::ShellCommand::OpenThread(thread_id));
            } else {
                open_new_chat_landing(s);
                s.draft_project_id = Some(project_id);
            }
        }
        SidebarPaletteTarget::Settings(entry) => {
            s.surface = "settings".into();
            select_settings_section(s, entry.section);
        }
        SidebarPaletteTarget::Action(action) => match action {
            "new-chat" => {
                open_new_chat_landing(s);
            }
            "new-thread" => {
                s.surface = "chat".into();
                crate::commands::send(crate::commands::ShellCommand::NewThread);
            }
            "add-project" => {
                crate::commands::send(crate::commands::ShellCommand::OpenProjectDialog);
            }
            "feedback" => {
                open_feedback_dialog(s);
            }
            "settings" => {
                s.surface = "settings".into();
                s.settings_section = "general".into();
            }
            "usage-settings" => {
                s.surface = "settings".into();
                s.settings_section = "usage".into();
            }
            "go-inbox" => {
                s.surface = "inbox".into();
                crate::commands::send(crate::commands::ShellCommand::FetchRecap);
            }
            "go-mates" => {
                s.surface = "mates".into();
            }
            "go-tasks" => {
                s.surface = "tasks".into();
                s.kanban_project_id = None;
                crate::commands::send(crate::commands::ShellCommand::FetchTodos);
            }
            "go-automations" => {
                s.surface = "automations".into();
                crate::commands::send(crate::commands::ShellCommand::FetchAutomations);
            }
            _ => {}
        },
    }
}

pub(super) fn activate_sidebar_palette_target_tx(
    s: &mut ShellState,
    tx: &mut rune::Tx,
    target: SidebarPaletteTarget,
) {
    if let SidebarPaletteTarget::Import(choice) = target {
        imports::activate(s, choice, tx);
        return;
    }
    if target == SidebarPaletteTarget::Action("import-thread") {
        imports::open(s, tx);
        return;
    }
    if s.workspace_palette.mode != Mode::General {
        workspace::activate(s, target, tx);
        return;
    }
    let settings_target = match &target {
        SidebarPaletteTarget::Settings(entry) => Some(settings_search_entry_target(entry)),
        _ => None,
    };
    let theme_scheme = match &target {
        SidebarPaletteTarget::ThemeMode(mode) if s.theme_mode != *mode => {
            Some(color_scheme_for_theme_mode(mode))
        }
        _ => None,
    };
    activate_sidebar_palette_target(s, target);
    if let Some(theme_scheme) = theme_scheme {
        tx.set_color_scheme(theme_scheme);
    }
    if let Some(settings_target) = settings_target {
        tx.scroll_key_to(settings_target, 96.0);
    }
}

pub(super) fn handle_palette_key(s: &mut ShellState, ev: &rune::KeyEvent, tx: &mut rune::Tx) -> bool {
    if !matches!(ev.key, rune::Key::Down | rune::Key::Up | rune::Key::Enter) {
        return false;
    }
    let rows = sidebar_palette_rows(s);
    let count = rows.len();
    match ev.key {
        rune::Key::Down if count > 0 => {
            s.sidebar_palette_selected = (s.sidebar_palette_selected + 1) % count;
        }
        rune::Key::Up if count > 0 => {
            s.sidebar_palette_selected = (s.sidebar_palette_selected + count - 1) % count;
        }
        rune::Key::Enter => {
            if s.workspace_palette.mode == Mode::Rename {
                workspace::rename(s,tx);
                return true;
            }
            let selected = rows.get(s.sidebar_palette_selected.min(count.saturating_sub(1)));
            let target = selected.map(|row| &row.target);
            let browsing = s.workspace_palette.mode == Mode::General && sidebar_palette_is_browse_query(s.sidebar_palette_input.text.trim());
            let submit_path = match target {
                Some(SidebarPaletteTarget::BrowseUp) => false,
                Some(SidebarPaletteTarget::Folder(_)) => ev.mods.cmd || ev.mods.ctrl,
                _ => true,
            };
            if browsing && submit_path {
                submit_browse_path(s, target);
            } else if let Some(target) = target {
                activate_sidebar_palette_target_tx(s, tx, target.clone());
            }
        }
        _ => return false,
    }
    if matches!(ev.key, rune::Key::Down | rune::Key::Up) {
        tx.scroll_into_view_in("sidebar-palette-list", format!("palette-row-{}",s.sidebar_palette_selected));
    }
    true
}

fn sidebar_palette_row_icon(
    target: &SidebarPaletteTarget,
    s: &ShellState,
    k: &Kit,
) -> El {
    match target {
        SidebarPaletteTarget::Thread(thread_id) => {
            let provider = s
                .threads
                .iter()
                .find(|thread| &thread.id == thread_id)
                .map(|thread| thread.provider.as_str())
                .unwrap_or("");
            rune::icon(provider_glyph(provider), 14.0)
                .color(k.c.text_muted)
                .into()
        }
        SidebarPaletteTarget::Import(_) | SidebarPaletteTarget::Location(_) | SidebarPaletteTarget::Editor(_) | SidebarPaletteTarget::Fix(_)
        | SidebarPaletteTarget::View(_) => rune::icon(&rune_theme_opencode::icons::CHEVRON_RIGHT,14.).color(k.c.text_muted).into(),
        SidebarPaletteTarget::Project(_) | SidebarPaletteTarget::Folder(_) | SidebarPaletteTarget::BrowseUp => {
            rune::icon(&rune_theme_opencode::icons::FOLDER, 14.0)
                .color(k.c.text_muted)
                .into()
        }
        SidebarPaletteTarget::Settings(_) => rune::icon(&rune_theme_opencode::icons::SETTINGS_GEAR, 14.0)
            .color(k.c.text_muted)
            .into(),
        SidebarPaletteTarget::ThemeMode(mode) => {
            let glyph = match *mode {
                "light" => &PALETTE_SUN_ICON,
                "dark" => &PALETTE_MOON_ICON,
                _ => &PALETTE_SYSTEM_ICON,
            };
            rune::icon(glyph, 14.0).color(k.c.text_muted).into()
        }
        SidebarPaletteTarget::Action(action) => {
            let glyph = match *action {
                "settings" | "usage-settings" => &rune_theme_opencode::icons::SETTINGS_GEAR,
                "add-project" => &rune_theme_opencode::icons::FOLDER,
                "new-chat" | "new-thread" => &rune_theme_opencode::icons::PLUS,
                _ => &rune_theme_opencode::icons::CHEVRON_RIGHT,
            };
            rune::icon(glyph, 14.0).color(k.c.text_muted).into()
        }
    }
}

pub(super) fn sidebar_palette_overlay(s: &ShellState, k: &Kit, win_w: f32, win_h: f32) -> El {
    if !s.sidebar_palette_open {
        return el().key("sidebar-palette-none").w(0.0).h(0.0).into();
    }
    let rows = sidebar_palette_rows(s);
    let browsing = s.workspace_palette.mode == Mode::General && sidebar_palette_is_browse_query(s.sidebar_palette_input.text.trim());
    let browse_leaf = sidebar_palette_browse_leaf(s.sidebar_palette_input.text.trim());
    let exact_browse_entry = !browse_leaf.is_empty()
        && s
            .sidebar_palette_browse_entries
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case(&browse_leaf));
    let will_create_folder = browsing
        && !browse_leaf.is_empty()
        && !exact_browse_entry
        && !palette_has_trailing_separator(s.sidebar_palette_input.text.trim());
    let selected = if rows.is_empty() {
        0
    } else {
        s.sidebar_palette_selected.min(rows.len() - 1)
    };
    let width = (win_w - 32.0).min(576.0).max(320.0);
    let mut group_count = 0usize;
    let mut previous_group = "";
    let mut content_height = 0.0f32;
    for row in &rows {
        if row.group != previous_group {
            group_count += 1;
            previous_group = row.group;
        }
        content_height += if row.snippet.is_some() { 46.0 } else { 30.0 };
    }
    content_height += group_count as f32 * 24.0 + 12.0;
    let list_height = if rows.is_empty() {
        36.0
    } else {
        content_height.clamp(0.0, 420.0)
    };

    let mut list = col().key("sidebar-palette-list")
        .w_full()
        .h(list_height)
        .scroll(rune::ScrollSpec::default())
        .px(6.0)
        .pb(8.0);
    let mut last_group = "";
    for (index, palette_row) in rows.iter().enumerate() {
        if palette_row.group != last_group {
            last_group = palette_row.group;
            list = list.child(
                row().key(format!("palette-group-{index}"))
                    .w_full()
                    .px(10.0)
                    .pt(8.0)
                    .pb(4.0)
                    .child(
                        text(palette_row.group.to_string())
                            .font(type_::ui_xs())
                            .color(k.c.text_muted),
                    ),
            );
        }
        let target = palette_row.target.clone();
        let title = palette_row.title.clone();
        let accessible_title = if matches!(target, SidebarPaletteTarget::Import(imports::Choice::Open(_))) {
            format!("Open imported chat {title}")
        } else {
            title.clone()
        };
        let meta = palette_row.meta.clone();
        let snippet = palette_row.snippet.clone();
        let is_selected = index == selected;
        let active_theme_mode = matches!(
            &palette_row.target,
            SidebarPaletteTarget::ThemeMode(mode) if s.theme_mode == *mode
        );
        let trailing_content: El = if active_theme_mode {
            el().key(format!("palette-active-theme-{index}"))
                .size(14.0, 14.0)
                .center()
                .child(rune::icon(&rune_theme_opencode::icons::CHECK, 12.0).color(k.c.text_muted))
                .into()
        } else {
            text(meta)
                .font(type_::ui_xs())
                .color(k.c.text_faint)
                .truncate()
                .into()
        };
        let text_color = if is_selected { k.c.text_base } else { k.c.text_base };
        let row_content = col().key(format!("palette-row-content-{index}"))
            .min_w(0.0)
            .grow(1.0)
            .child(
                row().key(format!("palette-row-main-{index}"))
                    .w_full()
                    .items_center()
                    .gap(12.0)
                    .child(
                        el().key(format!("palette-title-wrap-{index}"))
                            .min_w(0.0)
                            .shrink()
                            .child(
                                text(title.clone())
                                    .font(type_::body())
                                    .color(text_color)
                                    .truncate(),
                            ),
                    )
                    .child(el().key(format!("palette-main-spacer-{index}")).grow(1.0))
                    .child(trailing_content),
            )
            .child(if let Some(snippet) = snippet {
                text(snippet)
                    .font(type_::ui_xs())
                    .color(k.c.text_faint)
                    .truncate()
                    .into()
            } else {
                el().key(format!("palette-no-snippet-{index}")).h(0.0).into()
            });
        list = list.child(
            row().key(format!("palette-row-{index}"))
                .role("button")
                .label(accessible_title)
                .w_full()
                .min_h(if palette_row.snippet.is_some() { 46.0 } else { 30.0 })
                .px(10.0)
                .py(if palette_row.snippet.is_some() { 4.0 } else { 0.0 })
                .gap(12.0)
                .items_center()
                .radius(20.0)
                .fill(if is_selected {
                    if s.ui_dark_theme() {
                        crate::theme::c("#ffffff").alpha(0.10)
                    } else {
                        crate::theme::c("#000000").alpha(0.08)
                    }
                } else {
                    Color::TRANSPARENT
                })
                .hover_fill(if s.ui_dark_theme() {
                    crate::theme::c("#ffffff").alpha(0.06)
                } else {
                    crate::theme::c("#000000").alpha(0.05)
                })
                .child(sidebar_palette_row_icon(&palette_row.target, s, k))
                .child(row_content)
                .on_press_tx(move |s: &mut ShellState, tx: &mut rune::Tx| {
                    activate_sidebar_palette_target_tx(s, tx, target.clone());
                }),
        );
    }
    if rows.is_empty() {
        list = list.child(
            row().key("palette-no-results")
                .w_full()
                .px(10.0)
                .py(10.0)
                .child(
                    text(if s.workspace_palette.message.is_empty() { "No results".to_string() } else { s.workspace_palette.message.clone() })
                        .font(type_::body())
                        .color(k.c.text_muted),
                ),
        );
    }

    let input = rune::text_input(&s.sidebar_palette_input, rune::TextStyle::new(14.0, 400.0).lh(20.0))
        .key("sidebar-palette-input")
        .label(s.workspace_palette.mode.label())
        .placeholder(format!("{}…",s.workspace_palette.mode.label()), k.c.text_faint)
        .grow(1.0)
        .color(k.c.text_base)
        .caret(k.c.text_base, k.c.text_accent.alpha(0.3))
        .autofocus()
        .on_edit(|s: &mut ShellState| &mut s.sidebar_palette_input)
        .on_input_change(|s: &mut ShellState, _tx| {
            s.sidebar_palette_selected = 0;
            workspace::query_changed(s);
        });
    let add_button: El = if browsing {
        let has_highlighted_folder = rows
            .get(selected.min(rows.len().saturating_sub(1)))
            .map(|row| matches!(row.target, SidebarPaletteTarget::Folder(_)))
            .unwrap_or(false);
        let label = if will_create_folder { "Create & add" } else { "Add" };
        let shortcut = if has_highlighted_folder { "Ctrl+Enter" } else { "Enter" };
        el().key("sidebar-palette-add-project")
            .role("button")
            .label("Add project folder")
            .px(8.0)
            .py(3.0)
            .radius(7.0)
            .border(1.0, k.c.border_base)
            .fill(k.c.layer_02)
            .child(
                text(format!("{label}  {shortcut}"))
                    .font(type_::ui_xs())
                    .color(k.c.text_base),
            )
            .on_press(|s: &mut ShellState| submit_sidebar_palette_browse_project(s))
            .into()
    } else {
        el().key("sidebar-palette-no-add").w(0.0).h(0.0).into()
    };
    let card = motion::dialog_pop_motion(
        col().key("sidebar-palette-card")
            .w(width)
            .radius(16.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base)
            .shadow(8.0, 24.0, Color::BLACK.alpha(if s.ui_dark_theme() { 0.32 } else { 0.12 })),
    )
        .child(
            row().key("sidebar-palette-input-row")
                .w_full()
                .h(44.0)
                .px(14.0)
                .gap(8.0)
                .items_center()
                .child(input)
                .child(add_button),
        )
        .child(list);
    let x = ((win_w - width) * 0.5).max(16.0);
    let y = (win_h * 0.15).clamp(40.0, 140.0);
    el().key("sidebar-palette-layer")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .child(
            el().key("sidebar-palette-backdrop")
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .fill(Color::BLACK.alpha(if s.ui_dark_theme() { 0.60 } else { 0.38 }))
                .on_press(|s: &mut ShellState| close_sidebar_palette(s)),
        )
        .child(
            el().key("sidebar-palette-position")
                .pin(Some(x), Some(y), None, None)
                .child(card),
        )
        .into()
}

#[cfg(test)]
mod sidebar_palette_tests;
