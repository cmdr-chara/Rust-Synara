use super::{schedule, *};
use crate::{accounts, commands, state::StickyModelSelection};
use chrono::{DateTime, Local, NaiveDateTime, NaiveTime, SecondsFormat};
use rune::TextEdit;
#[path = "dialog.rs"]
pub(super) mod dialog;
use serde_json::{json, Value};

pub(crate) struct Form {
    origin: Option<setup::Origin>,
    promoted_thread: Option<String>,
    uncertain: bool,
    original: Value,
    name: TextEdit,
    prompt: TextEdit,
    project: String,
    model: Value,
    kind: String,
    time: TextEdit,
    once: TextEdit,
    zone: TextEdit,
    cron: TextEdit,
    amount: TextEdit,
    seconds: bool,
    day: usize,
    runtime: String,
    checkout: String,
    mode: String,
    target: String,
    iterations: TextEdit,
    stop_when: TextEdit,
    failures: Option<i64>,
    notifications: String,
    enabled: bool,
    acknowledged: std::collections::HashSet<&'static str>,
    picking: bool,
    saving: bool,
    error: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recurring_schedules_preserve_local_time_timezone_and_units() {
        let schedules = [
            json!({"type":"manual"}),
            json!({"type":"interval","everySeconds":3600}),
            json!({"type":"interval","everySeconds":45}),
            json!({"type":"interval","everySeconds":1200}),
            json!({"type":"weekly","dayOfWeek":0,"timeOfDay":"00:10","timezone":"Europe/Rome"}),
            json!({"type":"weekdays","timeOfDay":"13:59","timezone":"Europe/Berlin"}),
            json!({"type":"daily","timeOfDay":"09:00","timezone":"UTC"}),
            json!({"type":"cron","expression":"*/15 9-17 * * 1-5","timezone":"America/New_York"}),
            json!({"type":"once","runAt":"2032-01-02T06:30:20.000Z"}),
        ];
        for schedule in schedules {
            let form = Form::load(json!({"schedule":schedule}));
            assert_eq!(form.schedule().unwrap(), schedule);
        }
        let legacy = Form::load(json!({"schedule":{"type":"daily","timeOfDay":"09:00"}}));
        assert_eq!(legacy.schedule().unwrap()["timezone"], "UTC");
    }

    #[test]
    fn editing_only_a_title_preserves_unavailable_model_and_dedicated_thread() {
        let mut s = ShellState::default();
        s.projects.push(crate::state::ProjectRow {
            id: "p".into(),
            ..Default::default()
        });
        let mut form = Form::load(json!({
            "id":"auto", "name":"Old", "prompt":"Run", "projectId":"p",
            "modelSelection":{"provider":"claudeAgent","instanceId":"secondary","model":"sonnet","options":{"effort":"low"}},
            "targetThreadId":"first", "mode":"dedicated", "schedule":{"type":"manual"},
            "completionPolicy":{"type":"ai-evaluated","stopWhen":"Done","confidenceThreshold":0.9}
        }));
        form.name = TextEdit::new("Updated");
        let payload = form.payload(&s).unwrap();
        assert_eq!(payload["name"], "Updated");
        for key in [
            "modelSelection",
            "targetThreadId",
            "completionPolicy",
            "schedule",
        ] {
            assert!(payload.get(key).is_none(), "{key}");
        }
    }

    #[test]
    fn rejects_invalid_inputs_and_checks_lengths_as_utf16() {
        assert!(Form::validate_text(&"𐐀".repeat(80), "Go").is_ok());
        assert!(Form::validate_text(&"𐐀".repeat(81), "Go").is_err());
        assert!(Form::validate_text("Run", "   ").is_err());
        for schedule in [
            json!({"type":"weekly","timeOfDay":"25:00"}),
            json!({"type":"once","runAt":"invalid"}),
            json!({"type":"cron","expression":"* * *"}),
            json!({"type":"interval","everySeconds":0}),
        ] {
            let mut form = Form::load(json!({"schedule":schedule}));
            if form.kind == "once" {
                form.once = TextEdit::new("invalid");
            }
            assert!(form.schedule().is_err(), "{schedule}");
        }
    }
}

impl Default for Form {
    fn default() -> Self {
        Self::load(Value::Null)
    }
}

fn selection(model: &StickyModelSelection) -> Value {
    let mut value =
        json!({"provider":model.provider,"instanceId":model.instance_id,"model":model.slug});
    if let Some(options) = &model.options {
        value["options"] = options.clone();
    }
    value
}

fn project_default(s: &ShellState, project: &str) -> Value {
    if let Some(p) = s
        .projects
        .iter()
        .find(|p| p.id == project && p.default_model_selection["model"].is_string())
    {
        return p.default_model_selection.clone();
    }
    json!({"provider":"codex","model":"gpt-5-codex"})
}

fn instance(model: &Value) -> &str {
    model["instanceId"]
        .as_str()
        .or_else(|| model["provider"].as_str())
        .unwrap_or("")
}

fn same_model(a: &Value, b: &Value) -> bool {
    a["provider"] == b["provider"]
        && instance(a) == instance(b)
        && a["model"] == b["model"]
        && a["options"] == b["options"]
}

impl Form {
    pub(crate) fn dismiss(s: &mut ShellState) {
        if s.automation_form.saving || s.automation_form.picking {
            return;
        }
        s.automation_setup.restore_focus = s.automation_form.origin.as_ref()
            .is_some_and(|origin| origin.matches(s));
        s.automation_dialog_open = false;
    }

    fn load(d: Value) -> Self {
        let sch = &d["schedule"];
        let every = sch["everySeconds"].as_i64().unwrap_or(1800);
        let interval = if every == 3600 { 1800 } else { every };
        let seconds = every % 60 != 0;
        let kind = match sch["type"].as_str().unwrap_or("daily") {
            "interval" if every == 3600 => "hourly",
            "interval" => "custom",
            k => k,
        };
        let zone = sch["timezone"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| {
                if d.is_null() {
                    iana_time_zone::get_timezone().ok()
                } else {
                    None
                }
            })
            .unwrap_or_else(|| "UTC".into());
        let once = sch["runAt"]
            .as_str()
            .and_then(|v| DateTime::parse_from_rfc3339(v).ok())
            .map(|d| d.with_timezone(&Local))
            .unwrap_or_else(|| Local::now() + chrono::Duration::minutes(15));
        Self {
            origin: None,
            promoted_thread: None,
            uncertain: false,
            name: TextEdit::new(d["name"].as_str().unwrap_or_default()),
            prompt: TextEdit::new(d["prompt"].as_str().unwrap_or_default()),
            project: d["projectId"].as_str().unwrap_or_default().into(),
            model: d["modelSelection"].clone(),
            kind: kind.into(),
            time: TextEdit::new(sch["timeOfDay"].as_str().unwrap_or("09:00")),
            once: TextEdit::new(&once.format("%Y-%m-%d %H:%M:%S").to_string()),
            zone: TextEdit::new(&zone),
            cron: TextEdit::new(sch["expression"].as_str().unwrap_or("0 9 * * *")),
            amount: TextEdit::new(&(if seconds { interval } else { interval / 60 }).to_string()),
            seconds,
            day: sch["dayOfWeek"].as_u64().unwrap_or(1).min(6) as usize,
            runtime: d["runtimeMode"]
                .as_str()
                .unwrap_or("approval-required")
                .into(),
            checkout: d["worktreeMode"].as_str().unwrap_or("auto").into(),
            mode: d["mode"].as_str().unwrap_or("standalone").into(),
            target: d["targetThreadId"].as_str().unwrap_or_default().into(),
            iterations: TextEdit::new(
                &d["maxIterations"]
                    .as_i64()
                    .map(|v| v.to_string())
                    .unwrap_or_default(),
            ),
            stop_when: TextEdit::new(
                d["completionPolicy"]["stopWhen"]
                    .as_str()
                    .unwrap_or_default(),
            ),
            failures: d
                .get("stopAfterConsecutiveFailures")
                .map_or(Some(3), Value::as_i64),
            notifications: d["notificationPolicy"].as_str().unwrap_or("all").into(),
            enabled: d["enabled"].as_bool().unwrap_or(true),
            original: d,
            acknowledged: Default::default(),
            picking: false,
            saving: false,
            error: String::new(),
        }
    }

    pub(super) fn from_composer(
        s: &mut ShellState,
        origin: setup::Origin,
        draft: Value,
        bounded: bool,
    ) {
        let mut form = Self::load(draft.clone());
        form.original = Value::Null;
        if !draft["schedule"]["timezone"].is_string() {
            form.zone = Self::default().zone;
        }
        form.uncertain = draft["uncertain"] == true;
        form.model = origin.model.clone();
        form.project = origin.project.clone();
        form.target = origin.thread.clone().unwrap_or_default();
        form.origin = Some(origin);
        if bounded && form.mode == "heartbeat" {
            form.acknowledged.insert("fast-recurring-interval");
        }
        let automatic = draft["review"] == false && !form.needs_acknowledgement();
        s.automation_form = form;
        s.automation_dialog_open = true;
        if automatic && s.automation_form.payload(s).is_ok() {
            Self::submit(s);
        }
    }

    pub(super) fn open(s: &mut ShellState, id: Option<String>) {
        if s.automation_form.saving {
            return;
        }
        let mut form = if let Some(id) = id {
            let Some(row) = s.automations.iter().find(|r| r.id == id) else {
                return;
            };
            if row.definition["schedule"]["type"] == "project-event" {
                commands::push_error_toast(
                    s,
                    "Managed automation",
                    "Edit this automation in Project Coordinator.",
                );
                return;
            }
            Self::load(row.definition.clone())
        } else {
            let mut draft = Self::default();
            draft.project = s
                .projects
                .iter()
                .find(|p| s.project_in_space(p))
                .map(|p| p.id.clone())
                .unwrap_or_default();
            draft.model = project_default(s, &draft.project);
            draft
        };
        if form.original.is_null() && !form.available(s) {
            if let Some(model) = accounts::independent_draft_model(s) {
                form.model = selection(&model);
            }
        }
        s.automation_form = form;
        s.automation_dialog_open = true;
    }

    fn available(&self, s: &ShellState) -> bool {
        let p = self.model["provider"].as_str().unwrap_or_default();
        let slug = self.model["model"].as_str().unwrap_or_default();
        s.provider_account_options
            .iter()
            .any(|a| a.enabled && a.provider == p && a.instance_id == instance(&self.model))
            && s.models.iter().any(|m| m.provider == p && m.slug == slug)
            && accounts::provider_enabled(s, p)
            && crate::picker::model_available_for_instance(s, p, slug, instance(&self.model))
    }

    fn schedule(&self) -> Result<Value, &'static str> {
        let zone = self.zone.text.trim();
        let time = self.time.text.trim();
        if self.kind == "once" {
            let date = self.once.text.trim().replace('T', " ");
            let at = ["%Y-%m-%d %H:%M:%S", "%Y-%m-%d %H:%M"]
                .into_iter()
                .find_map(|fmt| NaiveDateTime::parse_from_str(&date, fmt).ok())
                .and_then(|v| v.and_local_timezone(Local).earliest())
                .ok_or("Pick a valid local run time.")?;
            return Ok(
                json!({"type":"once","runAt":at.to_utc().to_rfc3339_opts(SecondsFormat::Millis,true)}),
            );
        }
        if matches!(self.kind.as_str(), "daily" | "weekly" | "weekdays" | "cron") && zone.is_empty()
        {
            return Err("Add a timezone.");
        }
        if matches!(self.kind.as_str(), "daily" | "weekly" | "weekdays")
            && (time.len() != 5 || NaiveTime::parse_from_str(time, "%H:%M").is_err())
        {
            return Err("Set a valid time (HH:MM).");
        }
        if self.kind == "cron" {
            let fields = self.cron.text.split_whitespace();
            if fields.clone().count() != 5
                || !fields.into_iter().all(|field| {
                    field
                        .bytes()
                        .all(|c| c.is_ascii_digit() || b"*,/-".contains(&c))
                })
            {
                return Err("Use a five-field cron expression.");
            }
        }
        let amount = if self.kind == "custom" {
            self.amount
                .text
                .trim()
                .parse::<i32>()
                .ok()
                .filter(|n| *n > 0)
                .ok_or("Set a valid interval.")?
        } else {
            1
        };
        Ok(schedule::recurring(
            &self.kind,
            i64::from(amount),
            self.seconds,
            self.day as i64,
            time,
            zone,
            &self.cron.text,
        ))
    }

    fn blocking(id: &str) -> bool {
        matches!(
            id,
            "full-access"
                | "local-checkout"
                | "fast-recurring-interval"
                | "attachments-not-persisted"
        )
    }

    fn needs_acknowledgement(&self) -> bool {
        self.warnings()
            .iter()
            .any(|(id, _)| Self::blocking(id) && !self.acknowledged.contains(id))
    }

    fn warnings(&self) -> Vec<(&'static str, &'static str)> {
        let mut warnings = Vec::new();
        if self
            .origin
            .as_ref()
            .is_some_and(|o| !o.attachments.is_empty())
        {
            warnings.push(("attachments-not-persisted","Attachments, provider mentions, pasted context, and terminal snippets will not be replayed on scheduled runs."));
        }
        if self.kind == "manual" {
            warnings.push((
                "missing-schedule",
                "This automation only runs when you press Run now.",
            ));
        }
        if self.kind == "custom"
            && self.seconds
            && self.amount.text.trim().parse::<u32>().is_ok_and(|v| v < 60)
        {
            warnings.push((
                "fast-recurring-interval",
                "Intervals under one minute can create noisy unattended runs.",
            ));
        }
        if self.runtime == "full-access" {
            warnings.push((
                "full-access",
                "Scheduled full-access runs can make changes without per-step approval.",
            ));
        }
        if self.checkout == "local" {
            warnings.push((
                "local-checkout",
                "Runs may edit files in the active project checkout.",
            ));
        } else if self.checkout == "auto" && self.mode != "heartbeat" {
            warnings.push((
                "local-checkout",
                "If Synara cannot create a worktree, runs may fall back to editing the active project checkout.",
            ));
        }
        if self.mode != "heartbeat" && matches!(self.checkout.as_str(), "worktree" | "auto") {
            warnings.push((
                "worktree-cleanup",
                "Generated worktrees or branches are kept after archiving until you remove them.",
            ));
        }
        if self.uncertain {
            warnings.push((
                "generated-low-confidence",
                "Synara was not fully confident about the parsed automation fields.",
            ));
        }
        if markers::references_skill(&self.prompt.text) {
            warnings.push(("skill-reference","Skill tokens stay as prompt text unless the selected provider can resolve them at run time."));
        }
        warnings
    }

    pub(crate) fn validate_text(name: &str, prompt: &str) -> Result<(), &'static str> {
        let name = name.trim();
        let prompt = prompt.trim();
        if name.is_empty() || name.encode_utf16().count() > 160 {
            return Err("Enter a title of up to 160 characters.");
        }
        if prompt.is_empty() || prompt.encode_utf16().count() > 64000 {
            return Err("Enter a prompt of up to 64,000 characters.");
        }
        Ok(())
    }

    fn payload(&self, s: &ShellState) -> Result<Value, &'static str> {
        let name = self.name.text.trim();
        let prompt = self.prompt.text.trim();
        Self::validate_text(name, prompt)?;
        if !s.projects.iter().any(|p| p.id == self.project) {
            return Err("Pick a project.");
        }
        if self.mode == "dedicated"
            && self.original["mode"] == "dedicated"
            && self.model["provider"] != self.original["modelSelection"]["provider"]
            && s.automations.iter().any(|row| {
                self.original["id"] == row.id
                    && row.runs.iter().any(|run| {
                        matches!(
                            run.status.as_str(),
                            "pending" | "claimed" | "running" | "waiting-for-approval"
                        )
                    })
            })
        {
            return Err("A dedicated automation cannot change providers while a run is active.");
        }
        if !self.available(s) && !same_model(&self.model, &self.original["modelSelection"]) {
            return Err("Choose an available model.");
        }
        let target = if self.promotes_draft() {
            None
        } else if self.mode == "heartbeat" {
            if !s.threads.iter().any(|t| {
                t.id == self.target
                    && t.project_id == self.project
                    && t.archived_at.is_empty()
                    && t.deleted_at.is_empty()
            }) {
                return Err("Pick a target thread.");
            }
            Some(self.target.as_str())
        } else {
            None
        };
        let schedule = self.schedule()?;
        let limit = match self.iterations.text.trim() {
            "" => None,
            n => Some(
                n.parse::<i32>()
                    .ok()
                    .filter(|v| *v > 0)
                    .ok_or("Set a positive run limit.")?,
            ),
        };
        let risks: Vec<_> = self
            .warnings()
            .into_iter()
            .filter_map(|(id, _)| match id {
                "full-access" | "local-checkout" => Some(id),
                "fast-recurring-interval" => Some("fast-interval"),
                _ => None,
            })
            .collect();
        if self.enabled && risks.contains(&"fast-interval") && limit.unwrap_or(11) > 10 {
            return Err("Fast intervals require a limit of 10 runs or fewer.");
        }
        let stop = self.stop_when.text.trim();
        if stop.encode_utf16().count() > 2000 {
            return Err("Enter a stop condition of up to 2,000 characters.");
        }
        let policy = if stop.is_empty() {
            json!({"type":"none"})
        } else {
            json!({"type":"ai-evaluated","stopWhen":stop,"confidenceThreshold":0.8})
        };
        let mut payload = json!({"name":name,"prompt":prompt,"schedule":schedule,"enabled":self.enabled,
            "modelSelection":self.model,"runtimeMode":self.runtime,"worktreeMode":self.checkout,"mode":self.mode,
            "targetThreadId":target,"maxIterations":limit,"stopAfterConsecutiveFailures":self.failures,
            "notificationPolicy":self.notifications,"completionPolicy":policy,"acknowledgedRisks":risks});
        if self.original.is_null() {
            payload["projectId"] = json!(self.project);
            payload["interactionMode"] = json!("default");
            if let Some(origin) = &self.origin {
                if origin.project == self.project {
                    payload["sourceThreadId"] =
                        json!(origin.thread.as_ref().or(self.promoted_thread.as_ref()));
                }
            }
        } else {
            let original = &self.original;
            let fields = payload.as_object_mut().unwrap();
            fields.retain(|key, val| original.get(key) != Some(val));
            if self.mode == "dedicated" && original["mode"] == "dedicated" {
                fields.remove("targetThreadId");
            }
            if original["completionPolicy"]["stopWhen"]
                .as_str()
                .unwrap_or_default()
                == stop
            {
                fields.remove("completionPolicy");
            }
            payload["id"] = original["id"].clone();
        }
        Ok(payload)
    }

    fn promotes_draft(&self) -> bool {
        self.mode == "heartbeat"
            && self.target.is_empty()
            && self
                .origin
                .as_ref()
                .is_some_and(|o| o.thread.is_none() && o.project == self.project)
    }

    pub(crate) fn promoted(&mut self, thread: String) {
        self.promoted_thread = Some(thread.clone());
        self.target = thread;
    }

    fn submit(s: &mut ShellState) {
        let f = &s.automation_form;
        if f.saving || f.picking {
            return;
        }
        let payload = match f.payload(s) {
            Ok(p) => p,
            Err(message) => {
                s.automation_form.error = message.into();
                return;
            }
        };
        if f.needs_acknowledgement() {
            s.automation_form.error = "Acknowledge the automation warnings before saving.".into();
            return;
        }
        let promotion = f.promotes_draft().then(|| commands::DraftAutomation {
            options: commands::ThreadOptions {
                selection: f.model.clone(),
                runtime: s.runtime_mode.clone(),
                interaction: s.interaction_mode.clone(),
            },
            worktree: s
                .draft_project()
                .filter(|p| {
                    p.kind == "project" && p.id == f.project && s.draft_mode() == "worktree"
                })
                .map(|p| commands::DraftWorktree::new(s, &p.root)),
        });
        s.automation_form.saving = true;
        commands::send(commands::ShellCommand::SaveAutomation(payload, promotion));
    }

    pub(crate) fn finish(s: &mut ShellState, result: Result<Value, String>) {
        s.automation_form.saving = false;
        match result {
            Ok(definition) => {
                if s.automation_form
                    .origin
                    .as_ref()
                    .is_some_and(|o| o.matches(s))
                {
                    s.prompt = Default::default();
                    s.attachments.clear();
                    commands::push_error_toast(
                        s,
                        "Automation created",
                        definition["name"].as_str().unwrap_or_default(),
                    );
                }
                s.automation_dialog_open = false;
                s.automation_selected = definition["id"].as_str().map(str::to_owned);
                s.automation_edit_name =
                    TextEdit::new(definition["name"].as_str().unwrap_or_default());
                s.automation_edit_prompt =
                    TextEdit::new(definition["prompt"].as_str().unwrap_or_default());
                s.automation_form = Self::default();
            }
            Err(error) => {
                s.automation_form.error = error;
            }
        }
    }
}
