use crate::commands::{ShellCommand, send};
use crate::{El, Kit, ShellState, col, el, row, text, type_};
use serde_json::{Value, json};

mod actions;
use actions::Action;

const PAGE_LINES: usize = 300;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Scope {
    #[default]
    WorkingTree,
    Staged,
    Unstaged,
    Conversation,
    Turn(u64),
}

impl Scope {
    fn label(self) -> String {
        match self {
            Self::WorkingTree => "Working tree".into(),
            Self::Staged => "Staged".into(),
            Self::Unstaged => "Unstaged".into(),
            Self::Conversation => "Conversation".into(),
            Self::Turn(turn) => format!("Turn {turn}"),
        }
    }

    fn request(self, root: &str, thread: &str, latest: u64, ignore: bool) -> (&'static str, Value) {
        match self {
            Self::Conversation => (
                "orchestration.getFullThreadDiff",
                json!({"threadId":thread,"toTurnCount":latest,"ignoreWhitespace":ignore}),
            ),
            Self::Turn(turn) => (
                "orchestration.getTurnDiff",
                json!({"threadId":thread,"fromTurnCount":turn.saturating_sub(1),"toTurnCount":turn,"ignoreWhitespace":ignore}),
            ),
            _ => {
                let scope = match self {
                    Self::Staged => "staged",
                    Self::Unstaged => "unstaged",
                    _ => "workingTree",
                };
                ("git.readWorkingTreeDiff", json!({"cwd":root,"scope":scope}))
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct Panel {
    root: String,
    thread: String,
    scope: Scope,
    turns: Vec<u64>,
    show_scopes: bool,
    show_whitespace: bool,
    request: u64,
    loading: bool,
    error: String,
    patch: String,
    truncated: bool,
    lines: Vec<usize>,
    changes: Vec<usize>,
    page: usize,
    selected: Option<usize>,
    refresh_at: f64,
    commit_open: bool,
    dialog: actions::Dialog,
    dialog_request: u64,
    summary: String,
    summary_request: u64,
    cancel_summary: Option<std::sync::mpsc::Sender<()>>,
    message: rune::TextEdit,
    committing: bool,
    progress: String,
    generation: Option<String>,
    pending: Option<Value>,
}

impl Panel {
    fn clear_summary(&mut self) {
        self.summary_request = self.summary_request.wrapping_add(1);
        self.cancel_summary = None;
        self.summary.clear();
    }

    fn index(&mut self, patch: String) {
        self.clear_summary();
        self.lines.clear();
        self.changes.clear();
        self.page = 0;
        self.selected = None;
        let mut offset = 0;
        let mut file = None;
        let mut has_hunk = false;
        for (i, line) in patch.split_inclusive('\n').enumerate() {
            self.lines.push(offset);
            offset += line.len();
            if line.starts_with("diff --git ") {
                if let Some(prev) = file.filter(|_| !has_hunk) {
                    self.changes.push(prev);
                }
                file = Some(i);
                has_hunk = false;
            }
            if line.starts_with("@@ ") || line.starts_with("@@@ ") {
                self.changes.push(i);
                has_hunk = true;
            }
        }
        if let Some(last) = file.filter(|_| !has_hunk) {
            self.changes.push(last);
        }
        self.patch = patch;
    }

    fn navigate(&mut self, backwards: bool) -> Option<usize> {
        let len = self.changes.len();
        if len == 0 {
            return None;
        }
        let index = match (self.selected, backwards) {
            (None, true) => len - 1,
            (None, false) => 0,
            (Some(i), true) => (i + len - 1) % len,
            (Some(i), false) => (i + 1) % len,
        };
        self.selected = Some(index);
        let line = self.changes[index];
        self.page = line / PAGE_LINES;
        Some(line)
    }

    fn fetch(&mut self) {
        self.request = self.request.wrapping_add(1);
        self.error.clear();
        if self.root.is_empty() {
            self.error = "Open a project to review changes.".into();
            self.loading = false;
            return;
        }
        self.loading = true;
        let (method, mut payload) = self.scope.request(
            &self.root,
            &self.thread,
            self.turns.last().copied().unwrap_or(0),
            !self.show_whitespace,
        );
        if self.commit_open && self.scope == Scope::WorkingTree {
            payload["includeBranch"] = json!(true);
        }
        send(ShellCommand::FetchDiff(self.request, method, payload));
    }

    fn switch(&mut self, scope: Scope) {
        self.scope = scope;
        self.show_scopes = false;
        self.index(String::new());
        self.truncated = false;
        self.fetch();
    }

    pub(crate) fn receive(&mut self, request: u64, result: Result<Option<Value>, String>) {
        if request != self.request {
            return;
        }
        self.loading = false;
        match result {
            Ok(Some(value)) => {
                if self.commit_open && self.dialog.action != Action::Pr {
                    if let Some(branch) = value["branch"].as_str() {
                        self.dialog.status["branch"] = json!(branch);
                    }
                }
                self.truncated = value["truncated"].as_bool().unwrap_or_default();
                let patch = value["patch"]
                    .as_str()
                    .or_else(|| value["diff"].as_str())
                    .unwrap_or_default();
                if patch != self.patch {
                    self.index(patch.to_string());
                }
            }
            Ok(None) => self.error = "Empty diff response".into(),
            Err(error) => self.error = error,
        }
    }
}

pub(super) fn checkpoints(s: &mut ShellState, detail: &Value) {
    let mut turns: Vec<_> = detail["thread"]["checkpoints"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| row["checkpointTurnCount"].as_u64())
        .filter(|n| *n > 0)
        .collect();
    turns.sort_unstable();
    turns.dedup();
    if turns != s.diff.turns {
        s.diff.turns = turns;
        if s.dock_active == "diff" && matches!(s.diff.scope, Scope::Conversation | Scope::Turn(_)) {
            if matches!(s.diff.scope,Scope::Turn(n) if !s.diff.turns.contains(&n)) {
                s.diff.switch(Scope::WorkingTree);
            } else {
                s.diff.fetch();
            }
        }
    }
}

pub(super) fn reset_thread(s: &mut ShellState) {
    s.diff.turns.clear();
    s.diff.refresh_at = 0.;
}

pub(super) fn poll(s: &mut ShellState, clock: f64, tx: &mut rune::Tx) -> bool {
    if s.dock_active != "diff" || s.surface != "chat" {
        s.diff.refresh_at = 0.;
        if s.diff.cancel_summary.is_some() {
            s.diff.clear_summary();
        }
        return false;
    }
    let thread = s.selected_thread.clone().unwrap_or_default();
    let root = crate::workspace_dock::explorer_root(s).unwrap_or_default();
    let panel = &mut s.diff;
    let changed = panel.root != root || panel.thread != thread;
    let due = clock >= panel.refresh_at;
    if changed || due {
        panel.refresh_at = clock + 10.;
        if changed {
            if panel.root != root {
                panel.message = Default::default();
                panel.commit_open = false;
            }
            panel.root = root;
            panel.thread = thread;
            panel.switch(Scope::WorkingTree);
        } else if !panel.loading {
            panel.fetch();
        }
    }
    tx.wake_after(std::time::Duration::from_secs_f64(
        (panel.refresh_at - clock).max(0.),
    ));
    changed || due
}

pub(super) fn command(s: &mut ShellState, command: &str, tx: &mut rune::Tx) -> bool {
    if s.surface != "chat" {
        return false;
    }
    if command == "git.commitAndPush" {
        actions::open(s, Action::CommitPush, tx);
        return true;
    }
    if command == "diff.toggle" {
        if s.dock_active != "diff" && s.dock_panes.iter().any(|p| p == "diff") {
            s.dock_chooser_open = false;
            s.dock_active = "diff".into();
        } else {
            crate::workspace_dock::toggle_dock_pane(s, "diff");
        }
        return true;
    }
    if s.dock_active != "diff" {
        return false;
    }
    if let Some(line) = s.diff.navigate(command == "diff.change.previous") {
        tx.scroll_into_view_in("diff-lines", format!("diff-line-{line}"));
    }
    true
}

fn button(id: &str, label: &str, title: &str, k: &Kit) -> El {
    crate::motion::text_button(format!("diff-{id}"), label, title, k)
}

pub(super) fn pr_status(
    s: &mut ShellState,
    id: u64,
    root: String,
    result: Result<(Value, Value), String>,
) {
    let panel = &mut s.diff;
    if panel.dialog_request != id
        || panel.root != root
        || !panel.commit_open
        || panel.dialog.action != Action::Pr
    {
        return;
    }
    match result {
        Ok((status, branches)) => {
            panel.dialog.status = status;
            panel.dialog.branches = branches;
        }
        Err(message) => panel.dialog.error = message,
    }
}

fn summarize(s: &mut ShellState) {
    let panel = &mut s.diff;
    panel.show_scopes = false;
    panel.clear_summary();
    let (_, payload) = panel.scope.request(&panel.root, &panel.thread, 0, false);
    let (cancel, rx) = std::sync::mpsc::channel();
    panel.cancel_summary = Some(cancel);
    send(ShellCommand::SummarizeDiff(
        panel.summary_request,
        payload,
        rx,
    ));
}

pub(super) fn summarized(s: &mut ShellState, id: u64, result: Result<Option<Value>, String>) {
    let panel = &mut s.diff;
    if panel.summary_request != id {
        return;
    }
    panel.cancel_summary = None;
    match result {
        Ok(Some(value)) if value["summary"].is_string() => {
            panel.summary = value["summary"].as_str().unwrap_or_default().to_owned()
        }
        Err(error) => crate::commands::push_error_toast(s, "Could not summarize changes", &error),
        _ => crate::commands::push_error_toast(s, "Could not summarize changes", "Empty response"),
    }
}

pub(super) fn progress(s: &mut ShellState, label: String, generation: Option<String>) {
    if s.diff.committing {
        s.diff.progress = label;
        s.diff.generation = generation;
    }
}

pub(super) fn committed(
    s: &mut ShellState,
    result: Result<Option<Value>, crate::ws_client::RpcFailure>,
) {
    use crate::ws_client::RpcFailure;
    let panel = &mut s.diff;
    panel.committing = false;
    panel.generation = None;
    let Some(payload) = panel.pending.take() else {
        return;
    };
    let same_root = payload["cwd"] == panel.root;
    if same_root {
        panel.fetch();
    }
    let label = match payload["action"].as_str() {
        Some("commit") => "Commit",
        Some("push") => "Push",
        Some("commit_push_pr" | "create_pr") => "Create PR",
        _ => "Commit and push",
    };
    match result {
        Ok(result) => {
            if same_root {
                panel.commit_open = false;
                if payload.get("commitMessage").is_some() {
                    panel.message = Default::default();
                }
            }
            let pr = result
                .as_ref()
                .and_then(|value| value.pointer("/pr/url"))
                .and_then(Value::as_str);
            crate::commands::push_error_toast(
                s,
                &format!("{label} complete"),
                pr.or_else(|| payload["cwd"].as_str()).unwrap_or_default(),
            );
        }
        Err(RpcFailure::Unconfirmed(message)) => {
            panel.pending = Some(payload);
            crate::commands::push_error_toast(s, "Git action unconfirmed", &message);
        }
        Err(RpcFailure::Rejected(message)) if message == "Generation cancelled." => {
            crate::commands::push_error_toast(s, "Generation cancelled", &label)
        }
        Err(RpcFailure::Rejected(message)) => {
            crate::commands::push_error_toast(s, &format!("{label} failed"), &message)
        }
    }
}

pub(super) fn panel(s: &ShellState, k: &Kit) -> El {
    let p = &s.diff;
    let position = p.selected.map_or(0, |i| i + 1);
    let mut header = row()
        .key("diff-toolbar")
        .w_full()
        .items_center()
        .gap(4.)
        .px(6.)
        .py(5.)
        .child(
            button("scope", "Choose diff scope", &p.scope.label(), k)
                .disabled(p.commit_open)
                .on_press(|s: &mut ShellState| s.diff.show_scopes = !s.diff.show_scopes),
        )
        .child(el().key("diff-gap").grow(1.))
        .child(
            text(format!("{position}/{}", p.changes.len()))
                .font(type_::ui_xs())
                .color(k.c.text_muted),
        );
    for (id, label, title, cmd) in [
        ("prev", "Previous change", "↑", "diff.change.previous"),
        ("next", "Next change", "↓", "diff.change.next"),
    ] {
        header = header.child(
            button(id, label, title, k)
                .disabled(p.changes.is_empty())
                .on_press_tx(move |s: &mut ShellState, tx| {
                    command(s, cmd, tx);
                }),
        );
    }
    header = header
        .child(
            button("copy", "Copy diff", "Copy", k)
                .disabled(p.patch.is_empty())
                .on_press_tx(|s: &mut ShellState, tx| tx.copy(s.diff.patch.clone())),
        )
        .child(
            button("refresh", "Refresh diff", "↻", k)
                .disabled(p.loading)
                .on_press(|s: &mut ShellState| s.diff.fetch()),
        );
    let mut view = col()
        .key("diff-view")
        .w_full()
        .grow(1.)
        .min_h(0.)
        .child(header);
    if p.commit_open {
        view = view.child(actions::form(p, k));
    }
    if p.show_scopes {
        let mut menu = col()
            .key("diff-scopes")
            .w_full()
            .grow(1.)
            .min_h(0.)
            .px(8.)
            .scroll(rune::ScrollSpec::default());
        let mut scopes = vec![Scope::WorkingTree, Scope::Staged, Scope::Unstaged];
        if !p.turns.is_empty() {
            scopes.push(Scope::Conversation);
            scopes.extend(p.turns.iter().rev().copied().map(Scope::Turn));
        }
        for scope in scopes {
            let label = scope.label();
            menu = menu.child(
                button(&format!("scope-{scope:?}"), &label, &label, k)
                    .on_press(move |s: &mut ShellState| s.diff.switch(scope)),
            );
        }
        for action in [Action::Commit, Action::CommitPush, Action::Push, Action::Pr] {
            let label = action.label();
            menu = menu.child(
                button(label, label, label, k)
                    .on_press_tx(move |s: &mut ShellState, tx| actions::open(s, action, tx)),
            );
        }
        if matches!(
            p.scope,
            Scope::Staged | Scope::Unstaged | Scope::WorkingTree
        ) {
            menu = menu.child(
                button("summarize", "Summarize diff", "Summarize diff", k)
                    .disabled(
                        p.loading
                            || p.truncated
                            || p.patch.is_empty()
                            || p.cancel_summary.is_some(),
                    )
                    .on_press(summarize),
            );
        }
        return view.child(menu);
    }
    if matches!(p.scope, Scope::Conversation | Scope::Turn(_)) {
        let action = if p.show_whitespace {
            "Ignore whitespace"
        } else {
            "Show whitespace changes"
        };
        view = view.child(button("whitespace", action, action, k).on_press(
            |s: &mut ShellState| {
                s.diff.show_whitespace = !s.diff.show_whitespace;
                s.diff.fetch();
            },
        ));
    }
    if p.cancel_summary.is_some() || !p.summary.is_empty() {
        let waiting = p.cancel_summary.is_some();
        let label = if waiting {
            "Cancel summary"
        } else {
            "Close summary"
        };
        let mut controls = row().key("summary-controls").gap(4.).child(
            button("dismiss-summary", label, label, k)
                .on_press(|s: &mut ShellState| s.diff.clear_summary()),
        );
        if !waiting {
            controls = controls.child(
                button("copy-summary", "Copy summary", "Copy summary", k)
                    .on_press_tx(|s: &mut ShellState, tx| tx.copy(s.diff.summary.clone())),
            );
            view = view.child(
                col()
                    .key("summary")
                    .h(140.)
                    .px(10.)
                    .w_full()
                    .scroll(rune::ScrollSpec::default())
                    .child(
                        text(p.summary.clone())
                            .wrap()
                            .font(type_::body())
                            .color(k.c.text_base),
                    ),
            );
        }
        view = view.child(controls);
    }
    if !p.error.is_empty() || p.patch.is_empty() {
        let message = if !p.error.is_empty() {
            p.error.clone()
        } else if p.loading {
            "Loading changes…".into()
        } else {
            "No changes".into()
        };
        return view.child(
            el().key("diff-message")
                .px(12.)
                .py(10.)
                .child(text(message).font(type_::body()).color(k.c.text_muted)),
        );
    }
    if p.truncated {
        view = view.child(
            text("Diff truncated")
                .font(type_::ui_xs())
                .color(k.c.text_muted),
        );
    }
    let mut lines = col()
        .key("diff-lines")
        .grow(1.)
        .min_h(0.)
        .w_full()
        .scroll(rune::ScrollSpec::default());
    let active = p.selected.map(|i| p.changes[i]);
    let wrap = s.settings_toggles.get("chats-diff-wrap") == Some(&true);
    for (i, &start) in p
        .lines
        .iter()
        .enumerate()
        .skip(p.page * PAGE_LINES)
        .take(PAGE_LINES)
    {
        let end = p.lines.get(i + 1).copied().unwrap_or(p.patch.len());
        let line = p.patch[start..end].trim_end_matches(['\r', '\n']);
        let tint = if Some(i) == active {
            k.c.text_accent.alpha(0.24)
        } else if line.starts_with('+') {
            crate::theme::c("#22a06b").alpha(0.16)
        } else if line.starts_with('-') {
            crate::theme::c("#e5484d").alpha(0.16)
        } else if line.starts_with("@@") || line.starts_with("diff --git") {
            k.c.layer_02
        } else {
            rune::Color::TRANSPARENT
        };
        let content = text(line.to_owned())
            .font(type_::mono_caption())
            .color(k.c.text_base);
        lines = lines.child(
            el().key(format!("diff-line-{i}"))
                .w_full()
                .px(8.)
                .py(1.)
                .fill(tint)
                .child(if wrap {
                    content.min_w(0.).wrap()
                } else {
                    content
                }),
        );
    }
    view = view.child(lines);
    let pages = p.lines.len().div_ceil(PAGE_LINES);
    if pages > 1 {
        let mut footer = row().key("diff-pages").items_center().gap(8.);
        for (title, page) in [
            ("Previous page", p.page.saturating_sub(1)),
            ("Next page", (p.page + 1).min(pages - 1)),
        ] {
            footer = footer.child(
                button(title, title, title, k)
                    .disabled(page == p.page)
                    .on_press_tx(move |s: &mut ShellState, tx| {
                        s.diff.page = page;
                        s.diff.selected = None;
                        tx.scroll_to("diff-lines", 0., 0.);
                    }),
            );
        }
        view = view.child(
            footer.child(
                text(format!("{} / {pages}", p.page + 1))
                    .font(type_::ui_xs())
                    .color(k.c.text_muted),
            ),
        );
    }
    view
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn navigation_includes_binary_changes_and_wraps() {
        let mut p = Panel::default();
        p.index("diff --git a/a b/a\n@@ -1 +1 @@\n-old\n+new\ndiff --git a/b b/b\nBinary files differ\ndiff --git a/c b/c\n@@ -1 +1 @@\n".into());
        assert_eq!(p.changes, [1, 4, 7]);
        assert_eq!(p.navigate(true), Some(7));
        assert_eq!(p.navigate(false), Some(1));
        p.receive(99, Ok(Some(json!({"patch":"stale"}))));
        assert_eq!(p.changes.len(), 3);
    }
    #[test]
    fn checkpoint_ranges_use_the_selected_turn() {
        let (tag, request) = Scope::Turn(4).request("", "t", 7, true);
        assert_eq!(tag, "orchestration.getTurnDiff");
        assert_eq!(request["fromTurnCount"], 3);
        assert_eq!(request["toTurnCount"], 4);
        let (tag, request) = Scope::Conversation.request("", "t", 7, false);
        assert_eq!(tag, "orchestration.getFullThreadDiff");
        assert_eq!(request["toTurnCount"], 7);
        assert_eq!(request["ignoreWhitespace"], false);
    }
}
