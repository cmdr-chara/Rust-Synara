//! One catalog for portable skill settings and the mate editor. Composer
//! discovery has a different scope (the active provider and worktree).
use super::{
    col, provider_display_name, row, set_card, set_subhead, text, type_, El, Kit, ShellState,
};
use crate::{
    commands::{self, ShellCommand},
    state::ProviderSkillOption,
    ws_client::Client,
};
use rune::AppHandle;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

const ORIGINS: &[&str] = &[
    "synara",
    "codex",
    "claude",
    "cursor",
    "antigravity",
    "grok",
    "droid",
    "opencode",
    "pi",
    "devin",
    "omp",
    "agents",
    "project",
];

fn origin(skill: &ProviderSkillOption) -> &str {
    skill.scope.as_deref().unwrap_or("personal")
}

fn rank(scope: &str) -> usize {
    ORIGINS
        .iter()
        .position(|&v| v == scope)
        .unwrap_or(ORIGINS.len())
}

fn label(scope: &str) -> &str {
    match scope {
        "synara" => "Synara",
        "claude" => "Claude",
        "agents" => "Shared (.agents)",
        "project" => "Project",
        "personal" => "Personal",
        other if ORIGINS.contains(&other) => provider_display_name(other),
        other => other,
    }
}

pub(crate) struct Group {
    key: String,
    sources: Vec<ProviderSkillOption>,
}

impl Group {
    pub fn primary(&self) -> &ProviderSkillOption {
        &self.sources[0]
    }

    pub fn display(&self) -> &str {
        let skill = self.primary();
        skill.display_name.as_deref().unwrap_or(&skill.name)
    }

    fn section(&self) -> (usize, String) {
        if self.sources.len() > 1 {
            return (0, "Shared skills".into());
        }
        let scope = origin(self.primary());
        (1 + rank(scope), format!("From {}", label(scope)))
    }
}

fn groups(value: &Value) -> Vec<Group> {
    let mut by_name = BTreeMap::<String, Vec<ProviderSkillOption>>::new();
    for skill in crate::bridge::parse_provider_skills(value) {
        by_name
            .entry(skill.name.to_lowercase())
            .or_default()
            .push(skill);
    }
    let mut groups = Vec::new();
    for (key, mut sources) in by_name {
        sources.sort_by(|a, b| {
            rank(origin(a))
                .cmp(&rank(origin(b)))
                .then_with(|| a.path.cmp(&b.path))
        });
        groups.push(Group { key, sources });
    }
    groups.sort_by_cached_key(|group| group.display().to_lowercase());
    groups
}

#[derive(Default)]
pub(crate) struct Catalog {
    pub groups: Vec<Group>,
    pub folder: String,
    disabled: BTreeSet<String>,
    saving: BTreeSet<String>,
    loading: bool,
    failed: bool,
}

impl Catalog {
    pub fn status(&self) -> Option<&'static str> {
        if self.failed {
            Some("Could not scan skill folders.")
        } else if self.loading && self.groups.is_empty() {
            Some("Scanning skills…")
        } else if self.groups.is_empty() {
            Some("No skills available")
        } else {
            None
        }
    }

    pub fn count(&self) -> String {
        let active = self
            .groups
            .iter()
            .filter(|g| !self.disabled.contains(&g.key))
            .count();
        format!("{active} of {} enabled", self.groups.len())
    }
}

pub(crate) fn disabled_names(settings: &Value) -> BTreeSet<String> {
    settings["skills"]["disabled"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|v| v.trim().to_lowercase())
        .collect()
}

pub(crate) fn sync_disabled(s: &mut ShellState, names: BTreeSet<String>) {
    if names != s.skill_catalog.disabled {
        s.skill_catalog.disabled = names;
        s.model_skills.clear();
        s.model_skills_fetched_at.clear();
        s.plugin_library_cache.clear();
    }
}

pub(crate) fn refresh(s: &mut ShellState) {
    if !s.skill_catalog.loading {
        s.skill_catalog.loading = true;
        s.skill_catalog.failed = false;
        commands::send(ShellCommand::FetchSkillCatalog);
    }
}

pub(crate) fn fetch(client: Option<Arc<Client>>, handle: &AppHandle<ShellState>) {
    let result = client
        .as_ref()
        .and_then(|c| c.call("provider.listSkillsCatalog", json!({})))
        .map(|v| {
            (
                groups(&v),
                v["synaraSkillsDir"].as_str().unwrap_or_default().to_owned(),
            )
        });
    handle.update(move |s, _| {
        let catalog = &mut s.skill_catalog;
        catalog.loading = false;
        catalog.failed = result.is_none();
        if let Some((groups, folder)) = result {
            catalog.groups = groups;
            catalog.folder = folder;
        }
    });
}

// The command executor serializes these patches. Base each on the previous
// server write even if its settings notification has not reached the UI.
pub(crate) fn save(
    client: Option<Arc<Client>>,
    handle: &AppHandle<ShellState>,
    key: String,
    enabled: bool,
) {
    let update = || -> Result<_, String> {
        let client = client.ok_or("Server disconnected.")?;
        let settings = client
            .call_result("server.getSettings", json!({}))?
            .ok_or("Missing settings.")?;
        let mut disabled = disabled_names(&settings);
        if enabled {
            disabled.remove(&key);
        } else {
            disabled.insert(key.clone());
        }
        let saved = client
            .call_result(
                "server.updateSettings",
                json!({"skills":{"disabled":disabled}}),
            )?
            .ok_or("Missing updated settings.")?;
        Ok(disabled_names(&saved))
    };
    let result = update();
    handle.update(move |s, _| {
        s.skill_catalog.saving.remove(&key);
        match result {
            Ok(names) => sync_disabled(s, names),
            Err(error) => commands::push_error_toast(s, "Could not update skill", &error),
        }
    });
}

pub(super) fn sections(catalog: &Catalog, k: &Kit, scale: f32) -> El {
    let mut body = col().w_full();
    if let Some(status) = catalog.status() {
        body = body.child(text(status).font(type_::body()).color(k.c.text_muted));
    }
    if catalog.failed {
        body = body.child(
            crate::motion::text_button(
                "skills-refresh".into(),
                "Retry skill discovery",
                "Retry",
                k,
            )
            .on_press(refresh),
        );
    }
    let mut sections = BTreeMap::<_, Vec<El>>::new();
    for group in &catalog.groups {
        let skill = group.primary();
        let key = group.key.clone();
        let enabled = !catalog.disabled.contains(&key);
        let description = skill
            .short_description
            .as_ref()
            .or(skill.description.as_ref());
        let mut info = col().grow(1.).min_w(0.).gap(4.).child(
            text(group.display().to_owned())
                .font(type_::body())
                .color(k.c.text_base)
                .truncate(),
        );
        if let Some(description) = description {
            info = info.child(
                text(description.clone())
                    .font(type_::ui_sm())
                    .color(k.c.text_muted)
                    .wrap(),
            );
        }
        for source in &group.sources {
            info = info.child(
                text(format!("{} · {}", label(origin(source)), source.path))
                    .font(type_::mono_caption())
                    .color(k.c.text_muted)
                    .truncate(),
            );
        }
        let toggle = rune_kit::Switch::new(enabled)
            .label(format!("Enable the {} skill", group.display()))
            .hide_label()
            .on_toggle(move |s: &mut ShellState| {
                if s.skill_catalog.saving.insert(key.clone()) {
                    commands::send(ShellCommand::SetSkillEnabled(key.clone(), !enabled));
                }
            })
            .build(k)
            .disabled(catalog.saving.contains(&group.key));
        sections.entry(group.section()).or_default().push(
            row()
                .key(format!("skill-{}", group.key))
                .w_full()
                .gap(12.)
                .items_center()
                .child(info)
                .child(toggle)
                .into(),
        );
    }
    for ((_, title), rows) in sections {
        body = body.child(set_subhead(&title, k)).child(set_card(
            &format!("skills-{title}"),
            k,
            scale,
            rows,
        ));
    }
    body.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn skill_groups_choose_portable_copy_before_provider_copies() {
        let groups = groups(&json!({"skills":[
            {"name":"review","path":"/b","scope":"claude"},
            {"name":" Review ","path":"/c","scope":"synara"},
            {"name":"review","path":"/a","scope":"codex"},
            {"name":"design","path":"/d","scope":"codex"}
        ]}));
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].section().1, "From Codex");
        assert_eq!(groups[1].section().1, "Shared skills");
        assert_eq!(groups[1].primary().path, "/c");
    }
}
