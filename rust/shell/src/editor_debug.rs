use crate::commands::{push_error_toast, send, ShellCommand};
use crate::{col, el, row, text, type_, El, Kit, ShellState};
use serde_json::{json, Value};
use std::collections::BTreeSet;

#[derive(Default)]
pub(crate) struct Debugger {
    breaks: BTreeSet<(String, String, usize)>,
    launch: bool,
    program: rune::TextEdit,
    stop_on_entry: bool,
    root: String,
    session: Option<String>,
    paused: Option<(String, u64)>,
    busy: bool,
    polling: bool,
    after: u64,
    poll_at: f64,
    output: String,
}

impl Debugger {
    fn points(&self, root: &str, path: Option<&str>) -> Vec<Value> {
        self.breaks
            .iter()
            .filter(|(dir, file, _)| dir == root && path.is_none_or(|p| file == p))
            .map(|(_, file, line)| json!({"relativePath":file,"line":line}))
            .collect()
    }

    fn action(&mut self, action: &'static str, mut payload: Value) {
        if self.busy || self.session.is_none() {
            return;
        }
        payload["sessionId"] = json!(self.session);
        payload["action"] = json!(action);
        if let Some((connection, thread)) = &self.paused {
            payload["connectionId"] = json!(connection);
            payload["threadId"] = json!(thread);
        }
        self.busy = true;
        send(ShellCommand::Debug("editor.debug.action", payload));
    }

    fn start(&mut self) {
        if self.busy || self.session.is_some() || !self.launch {
            return;
        }
        let program = self.program.text.trim();
        if program.is_empty() {
            return;
        }
        self.busy = true;
        self.output.clear();
        let payload = json!({"cwd":self.root,"program":program,"request":"launch",
            "stopOnEntry":self.stop_on_entry,"breakpoints":self.points(&self.root,None)});
        send(ShellCommand::Debug("editor.debug.start", payload));
    }

    fn events(&mut self, value: &Value) {
        self.after = value["sequence"].as_u64().unwrap_or(self.after);
        for event in value["events"].as_array().into_iter().flatten() {
            let connection = event["connectionId"].as_str().unwrap_or_default();
            match event["event"].as_str().unwrap_or_default() {
                "stopped" => {
                    self.paused = event["threadId"]
                        .as_u64()
                        .map(|tid| (connection.to_string(), tid))
                }
                "continued" | "terminated" | "exited"
                    if self.paused.as_ref().is_some_and(|(id, _)| id == connection) =>
                {
                    self.paused = None
                }
                _ => {}
            }
            if let Some(message) = event["text"].as_str().filter(|t| !t.is_empty()) {
                self.output.push_str(message);
                if !message.ends_with('\n') {
                    self.output.push('\n');
                }
            }
        }
        if self.output.len() > 16384 {
            let start = self.output.ceil_char_boundary(self.output.len() - 16384);
            self.output.drain(..start);
        }
    }

    fn clear(&mut self) {
        self.session = None;
        self.paused = None;
        self.polling = false;
        self.after = 0;
        self.poll_at = 0.;
    }
}

pub(super) fn receive(
    s: &mut ShellState,
    method: &str,
    payload: Value,
    result: Result<Option<Value>, String>,
    tx: &mut rune::Tx,
) {
    let d = &mut s.debugger;
    if method != "editor.debug.start" && payload["sessionId"].as_str() != d.session.as_deref() {
        return;
    }
    let poll = method == "editor.debug.poll";
    if poll {
        d.polling = false;
    } else {
        d.busy = false;
    }
    let value = match result {
        Ok(Some(value)) => value,
        other => {
            let error = other.err().unwrap_or_else(|| "No debugger response".into());
            if poll {
                d.poll_at = tx.clock() + 3.;
                if error.contains("not available to this connection") {
                    d.clear();
                }
                if d.output.ends_with(&error) {
                    return;
                }
                d.output = error.clone();
            }
            push_error_toast(s, "Debugger", &error);
            return;
        }
    };
    if method == "editor.debug.start" {
        d.session = value["sessionId"].as_str().map(String::from);
        d.launch = false;
        d.poll_at = 0.;
    } else if poll {
        let previous = d.paused.clone();
        d.events(&value);
        if value["terminated"] == true {
            d.action("disconnect", json!({}));
        } else if previous != d.paused && d.paused.is_some() {
            d.action("stackTrace", json!({}));
        }
    } else {
        match payload["action"].as_str().unwrap_or_default() {
            "disconnect" => d.clear(),
            "continue" | "next" | "stepIn" | "stepOut" => d.paused = None,
            "stackTrace" => {
                let frame = &value["frames"][0];
                if let (Some(path), Some(line)) =
                    (frame["relativePath"].as_str(), frame["line"].as_u64())
                {
                    d.output.push_str(&format!("{path}:{line}\n"));
                    if d.root == s.explorer_file_root
                        && path == s.explorer_file_path
                        && s.dock_active == "explorer"
                    {
                        let loc = crate::palette::workspace::Location {
                            root: d.root.clone(),
                            path: path.into(),
                            line: line.saturating_sub(1) as usize,
                            span: None,
                        };
                        crate::palette::workspace::reveal(s, &loc, tx);
                    }
                }
            }
            _ => {}
        }
    }
}

pub(super) fn poll(s: &mut ShellState, clock: f64, tx: &mut rune::Tx) {
    let d = &mut s.debugger;
    let Some(session) = &d.session else {
        return;
    };
    if d.polling || d.busy {
        return;
    }
    if clock >= d.poll_at {
        d.polling = true;
        d.poll_at = clock + 0.35;
        send(ShellCommand::Debug(
            "editor.debug.poll",
            json!({"sessionId":session,"after":d.after}),
        ));
    } else {
        tx.wake_after(std::time::Duration::from_secs_f64(d.poll_at - clock));
    }
}

pub(super) fn command(s: &mut ShellState, cmd: &str, tx: &mut rune::Tx) -> bool {
    let d = &mut s.debugger;
    if cmd == "editor.debug.stop" {
        d.launch = false;
        d.action("disconnect", json!({}));
        return true;
    }
    if d.busy {
        return true;
    }
    if cmd == "editor.debug.toggleBreakpoint" {
        if s.dock_active != "explorer" || s.explorer_file_path.is_empty() || s.explorer_file_loading
        {
            return false;
        }
        let path = &s.explorer_file_path;
        let root = &s.explorer_file_root;
        let input = &s.explorer_file_input;
        let line = input.text[..input.focus].matches('\n').count() + 1;
        let point = (root.clone(), path.clone(), line);
        if !d.breaks.remove(&point) {
            d.breaks.insert(point);
        }
        if d.session.is_some() && d.root == *root {
            d.action(
                "setBreakpoints",
                json!({"relativePath":path,"breakpoints":d.points(root,Some(path))}),
            );
        }
        tx.focus("explorer-file-input", false);
        return true;
    }
    if d.session.is_some() {
        let action = match cmd {
            "editor.debug.start" => "continue",
            "editor.debug.stepInto" => "stepIn",
            "editor.debug.stepOut" => "stepOut",
            "editor.debug.stepOver" => "next",
            _ => return false,
        };
        if d.paused.is_some() {
            d.action(action, json!({}));
        }
        return true;
    }
    if cmd != "editor.debug.start" || s.dock_active != "explorer" || s.explorer_file_path.is_empty()
    {
        return false;
    }
    d.launch = true;
    d.root = s.explorer_file_root.clone();
    d.program = rune::TextEdit::new(s.explorer_file_path.clone());
    tx.focus("debug-program", false);
    true
}

pub(super) fn panel(s: &ShellState, k: &Kit) -> Option<El> {
    let d = &s.debugger;
    let mut view = col()
        .key("debug-panel")
        .w_full()
        .px(10.)
        .py(6.)
        .gap(6.)
        .fill(k.c.layer_01);
    let label = |title: &str| {
        text(title.to_string())
            .font(type_::body())
            .color(k.c.text_base)
    };
    let button = |id: &str, title: &str| {
        crate::motion::interactive_button(
            el().key(format!("debug-{id}"))
                .role("button")
                .label(title.to_owned())
                .px(6.)
                .py(4.)
                .radius(6.)
                .child(label(title)),
            k.c.layer_02,
        )
        .disabled(d.busy)
    };
    let points = d.points(&s.explorer_file_root, Some(&s.explorer_file_path));
    if !points.is_empty() {
        let lines = points
            .iter()
            .map(|p| p["line"].to_string())
            .collect::<Vec<_>>()
            .join(", ");
        view = view.child(label(&format!("Breakpoints on lines {lines}")));
    }
    if d.launch {
        let dirty = s.explorer_file_input.text != s.explorer_file_original
            || s.explorer_file_loading
            || s.explorer_file_saving;
        view = view
            .child(label("Debug a Node.js program"))
            .child(
                label("Runs the selected file on the server machine. Only start code you trust.")
                    .wrap(),
            )
            .child(
                rune::text_input(&d.program, type_::body())
                    .key("debug-program")
                    .label("Program")
                    .single_line()
                    .w_full()
                    .h(28.)
                    .color(k.c.text_base)
                    .on_edit(|s: &mut ShellState| &mut s.debugger.program),
            )
            .child(
                button(
                    "entry",
                    if d.stop_on_entry {
                        "Stop on entry: On"
                    } else {
                        "Stop on entry: Off"
                    },
                )
                .on_press(|s: &mut ShellState| {
                    s.debugger.stop_on_entry = !s.debugger.stop_on_entry
                }),
            )
            .child(
                row()
                    .key("debug-launch")
                    .gap(6.)
                    .child(
                        button("cancel", "Cancel")
                            .on_press(|s: &mut ShellState| s.debugger.launch = false),
                    )
                    .child(
                        button(
                            "start",
                            if d.busy {
                                "Starting debugger…"
                            } else {
                                "Start debugging"
                            },
                        )
                        .disabled(dirty || d.busy || d.program.text.trim().is_empty())
                        .on_press(|s: &mut ShellState| s.debugger.start()),
                    ),
            );
        if dirty {
            view = view.child(label("Save the file before starting the debugger."));
        }
    } else if d.session.is_some() {
        let mut tools = row().key("debug-tools").items_center().gap(4.);
        for (title, cmd) in [
            ("Continue", "editor.debug.start"),
            ("Step over", "editor.debug.stepOver"),
            ("Step into", "editor.debug.stepInto"),
            ("Step out", "editor.debug.stepOut"),
            ("Stop", "editor.debug.stop"),
        ] {
            if d.paused.is_some() || cmd == "editor.debug.stop" {
                tools = tools.child(button(cmd, title).on_press_tx(
                    move |s: &mut ShellState, tx| {
                        command(s, cmd, tx);
                    },
                ));
            }
        }
        view = view
            .child(label(if d.paused.is_some() {
                "Paused"
            } else {
                "Running"
            }))
            .child(tools);
    } else if points.is_empty() && d.output.is_empty() {
        return None;
    }
    if !d.output.is_empty() {
        view = view.child(
            col()
                .key("debug-output")
                .w_full()
                .h(84.)
                .scroll(rune::ScrollSpec::stick_bottom())
                .child(
                    text(d.output.clone())
                        .font(type_::mono_caption())
                        .color(k.c.text_base)
                        .wrap(),
                ),
        );
        if d.session.is_none() {
            view = view.child(
                button("clear", "Clear output")
                    .on_press(|s: &mut ShellState| s.debugger.output.clear()),
            );
        }
    }
    Some(view)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn debugger_keeps_target_and_zero_thread_until_that_target_resumes() {
        let mut d = Debugger::default();
        d.events(&json!({"sequence":3,"events":[{"event":"stopped","threadId":0,"connectionId":"child"},{"event":"continued","connectionId":"root"},{"event":"output","text":"ready"}]}));
        assert_eq!(d.paused, Some(("child".into(), 0)));
        assert_eq!(d.after, 3);
        d.events(&json!({"sequence":4,"events":[{"event":"continued","connectionId":"child"}]}));
        assert_eq!(d.paused, None);
    }
}
