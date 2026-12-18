use super::intent::Intent;
use crate::{commands, ShellState};
use chrono::Utc;
use serde_json::{json, Value};
use std::sync::mpsc::{channel, Receiver, Sender, TryRecvError};
use std::time::{Duration, Instant};

#[derive(Default)]
pub(crate) struct Setup {
    pub(super) restore_focus: bool,
    pending: Option<Request>,
    question: Option<Clarification>,
}

struct Clarification {
    message: String,
    question: &'static str,
    original: String,
}

struct Request {
    intent: Intent,
    origin: Origin,
    generation: Option<Generation>,
    working: bool,
}

struct Generation {
    reply: Receiver<Value>,
    // Dropping this sender interrupts the RPC and stops the provider.
    _cancel: Sender<()>,
    deadline: Instant,
}

pub(super) struct Origin {
    pub thread: Option<String>,
    pub project: String,
    pub model: Value,
    pub text: String,
    pub attachments: Vec<String>,
}

fn project_id(s: &ShellState) -> Option<&str> {
    if let Some(id) = &s.selected_thread {
        return s
            .threads
            .iter()
            .find(|t| t.id == *id)
            .map(|t| t.project_id.as_str());
    }
    s.draft_project().map(|p| p.id.as_str())
}

impl Origin {
    pub fn matches(&self, s: &ShellState) -> bool {
        self.thread == s.selected_thread
            && project_id(s) == Some(self.project.as_str())
            && self.text == s.prompt.text
            && self.attachments == s.attachments
    }
}

impl Setup {
    pub fn label(&self) -> Option<&str> {
        if self.pending.is_some() {
            Some("Preparing automation…")
        } else {
            self.question.as_ref().map(|c| c.question)
        }
    }
    pub fn cancel(s: &mut ShellState) {
        if let Some(conversation) = s.automation_setup.question.take() {
            let current = s.prompt.text.trim();
            let text = format!("{} {current}", conversation.original);
            s.prompt = rune::TextEdit::new(text.trim_end());
        }
        s.automation_setup.pending = None;
    }
}

pub(crate) fn intercept(s: &mut ShellState) -> bool {
    if s.automation_setup.pending.is_some() || s.automation_dialog_open {
        return true;
    }
    let text = s
        .automation_setup
        .question
        .as_ref()
        .map(|c| format!("/automation {} {}", c.message, s.prompt.text));
    let now = Utc::now();
    let Some(intent) = Intent::parse(text.as_deref().unwrap_or(&s.prompt.text), now) else {
        return false;
    };
    let Some(project) = project_id(s).and_then(|id| s.projects.iter().find(|p| p.id == id)) else {
        commands::push_error_toast(
            s,
            "Project required",
            "Choose a project for the automation.",
        );
        return true;
    };
    let cwd = project.root.clone();
    let project = project.id.clone();
    let model = commands::composer_selection(s, None);
    let generation = if intent.generate() {
        commands::shared_client().map(|client| {
            let payload = json!({
                "message":intent.message, "cwd":cwd, "defaultMode":intent.mode,
                "nowIso":now.to_rfc3339(), "textGenerationModelSelection":model,
            });
            let (send, reply) = channel();
            let (cancel, stop) = channel();
            std::thread::spawn(move || {
                let result =
                    client.call_cancellable("server.generateAutomationIntent", payload, &stop);
                let _ = send.send(result.ok().flatten().unwrap_or_default());
            });
            Generation {
                reply,
                _cancel: cancel,
                deadline: Instant::now() + Duration::from_millis(1500),
            }
        })
    } else {
        None
    };
    let origin = Origin {
        thread: s.selected_thread.clone(),
        project,
        model,
        text: s.prompt.text.clone(),
        attachments: s.attachments.clone(),
    };
    s.automation_setup.pending = Some(Request {
        intent,
        origin,
        generation,
        working: s.working,
    });
    s.composer_menu_highlighted_id = None;
    true
}

pub(crate) fn poll(s: &mut ShellState, tx: &mut rune::Tx) -> bool {
    if std::mem::take(&mut s.automation_setup.restore_focus) && s.surface == "chat" {
        tx.focus("prompt", false);
        return true;
    }
    let Some(request) = s.automation_setup.pending.as_ref() else {
        return false;
    };
    if !request.origin.matches(s)
        || (!request.working && s.working)
        || s.surface != "chat"
        || s.automation_dialog_open
    {
        s.automation_setup.pending = None;
        return true;
    }
    let generated = match &request.generation {
        Some(g) => match g.reply.try_recv() {
            Ok(value) => value,
            Err(TryRecvError::Empty) if Instant::now() < g.deadline => {
                tx.wake_after(Duration::from_millis(40));
                return false;
            }
            _ => Value::Null,
        },
        None => Value::Null,
    };
    let Some(request) = s.automation_setup.pending.take() else {
        return false;
    };
    let mut origin = request.origin;
    if commands::composer_selection(s, None) != origin.model {
        return true;
    }
    let message = request.intent.message.clone();
    let needs_task = request.intent.prompt.is_empty();
    let needs_schedule = request.intent.schedule.is_null();
    let bounded = request.intent.bounded();
    if let Some(mut draft) = request.intent.resolve(&generated) {
        if let Some(previous) = s.automation_setup.question.take() {
            // After a clarification Electron restores the whole request for
            // editing and always shows the draft before creating anything.
            origin.text = format!("{} {}", previous.original, origin.text);
            s.prompt = rune::TextEdit::new(&origin.text);
            draft["review"] = json!(true);
        }
        super::Form::from_composer(s, origin, draft, bounded);
        return true;
    }
    if s.working || !origin.attachments.is_empty() {
        commands::push_error_toast(
            s,
            "Automation needs a bit more detail",
            "Add what it should do and how often.",
        );
        return true;
    }
    let missing = |key: &str| {
        generated["missingFields"]
            .as_array()
            .is_some_and(|fields| fields.iter().any(|f| f == key))
    };
    let question = match (
        needs_task || missing("taskPrompt"),
        needs_schedule || missing("schedule"),
    ) {
        (true, true) => "What should the automation do, and how often?",
        (true, false) => "What should the automation do?",
        (false, true) => "When should the automation run?",
        _ => "What else should the automation do?",
    };
    if let Some(previous) = s.automation_setup.question.take() {
        origin.text = format!("{} {}", previous.original, origin.text);
    }
    s.automation_setup.question = Some(Clarification {
        message,
        question,
        original: origin.text,
    });
    s.prompt = Default::default();
    true
}
