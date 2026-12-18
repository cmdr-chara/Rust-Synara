#[derive(Debug, PartialEq, Eq)]
enum PrDecision {
    Open,
    Create,
    CommitPushCreate,
    Unavailable(&'static str),
}

struct PrContext<'a> {
    branch: Option<&'a str>,
    default_branch: Option<&'a str>,
    is_default: bool,
    has_origin: bool,
    has_upstream: bool,
    upstream: Option<&'a str>,
    ahead: bool,
    behind: bool,
    dirty: bool,
    open: bool,
}

fn pr_base_branch<'a>(
    branch: &str,
    tracked: Option<&'a str>,
    default_branch: Option<&'a str>,
    configured: Option<&'a str>,
    upstream: bool,
) -> &'a str {
    if let Some(base) = configured.filter(|name| !name.is_empty()) {
        return base;
    }
    if let Some(name) = tracked
        .map(trim_branch)
        .filter(|name| upstream && !name.is_empty() && *name != branch)
    {
        return name;
    }
    default_branch.unwrap_or("main")
}

fn trim_branch(branch: &str) -> &str {
    branch.trim_matches(|ch: char| (ch.is_whitespace() && ch != '\u{85}') || ch == '\u{feff}')
}

fn pr_decision(context: Option<&PrContext<'_>>, busy: bool, include_changes: bool) -> PrDecision {
    use PrDecision::*;
    if busy {
        return Unavailable("Git action in progress.");
    }
    let Some(git) = context else {
        return Unavailable("Git status is unavailable.");
    };
    if git.open {
        return Open;
    }
    if git.branch.is_none() {
        return Unavailable("Detached HEAD: checkout a branch before creating a PR.");
    }
    if git.behind {
        return Unavailable(if git.ahead {
            "Branch has diverged from upstream. Rebase/merge first."
        } else {
            "Branch is behind upstream. Pull before creating a PR."
        });
    }
    if !git.has_upstream && !git.has_origin {
        return Unavailable("Add an \"origin\" remote before creating a PR.");
    }
    if include_changes && git.dirty {
        return CommitPushCreate;
    }
    let tracks_default = git.upstream.is_some_and(|tracked| {
        let tracked = trim_branch(tracked);
        match git.default_branch {
            Some(name) => tracked == name,
            None => matches!(tracked, "main" | "master"),
        }
    });
    if git.ahead
        || (!git.is_default && git.has_upstream && git.upstream.is_some() && !tracks_default)
    {
        return Create;
    }
    Unavailable("No branch changes to include in a PR.")
}

use super::*;

#[derive(Default, Clone, Copy, PartialEq, Eq)]
pub(super) enum Action {
    Commit,
    #[default]
    CommitPush,
    Push,
    Pr,
}

impl Action {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Commit => "Commit",
            Self::CommitPush => "Commit and push",
            Self::Push => "Push",
            Self::Pr => "Create PR",
        }
    }
}

#[derive(Default)]
pub(super) struct Dialog {
    pub action: Action,
    pub draft: bool,
    pub exclude_changes: bool,
    pub feature_branch: bool,
    pub status: Value,
    pub branches: Value,
    pub error: String,
}

impl Dialog {
    fn context(&self) -> Option<PrContext<'_>> {
        let branches = self.branches["branches"].as_array()?;
        let base = branches
            .iter()
            .find(|b| b["isDefault"] == true && b["isRemote"] != true)
            .and_then(|b| b["name"].as_str());
        let status = &self.status;
        let branch = status["branch"].as_str();
        Some(PrContext {
            branch,
            default_branch: base,
            is_default: branch.is_some()
                && (branch == base
                    || (base.is_none() && matches!(branch, Some("main" | "master")))),
            has_origin: self.branches["hasOriginRemote"] == true,
            has_upstream: status["hasUpstream"] == true,
            upstream: status["upstreamBranch"].as_str(),
            ahead: status["aheadCount"].as_u64().unwrap_or(0) > 0,
            behind: status["behindCount"].as_u64().unwrap_or(0) > 0,
            dirty: status["hasWorkingTreeChanges"] == true,
            open: status["pr"]["state"] == "open",
        })
    }

    fn decision(&self, busy: bool) -> PrDecision {
        pr_decision(self.context().as_ref(), busy, !self.exclude_changes)
    }

    fn operation(&self) -> Result<&'static str, &str> {
        match self.action {
            Action::Commit => Ok("commit"),
            Action::CommitPush => Ok("commit_push"),
            Action::Push => Ok("push"),
            Action::Pr if !self.error.is_empty() => Err(&self.error),
            Action::Pr if self.status.is_null() => Err("Reading branch status…"),
            Action::Pr => match self.decision(false) {
                PrDecision::Open => Ok("open_pr"),
                PrDecision::Create => Ok("create_pr"),
                PrDecision::CommitPushCreate => Ok("commit_push_pr"),
                PrDecision::Unavailable(hint) => Err(hint),
            },
        }
    }

    fn new_branch(&self) -> bool {
        match self.action {
            Action::Pr => self.context().is_some_and(|c| c.is_default),
            Action::Push => false,
            _ => self.feature_branch,
        }
    }
}

pub(super) fn open(s: &mut ShellState, action: Action, tx: &mut rune::Tx) {
    let Some(root) = crate::workspace_dock::explorer_root(s) else {
        return;
    };
    if s.dock_active != "diff" {
        command(s, "diff.toggle", tx);
    }
    let p = &mut s.diff;
    if p.root != root {
        p.message = Default::default();
    }
    p.root = root.clone();
    p.thread = s.selected_thread.clone().unwrap_or_default();
    p.commit_open = true;
    p.switch(Scope::WorkingTree);
    if p.pending.is_some() {
        return;
    }
    p.dialog = Dialog {
        action,
        ..Dialog::default()
    };
    if action == Action::Pr {
        p.dialog_request = p.dialog_request.wrapping_add(1);
        send(ShellCommand::PrStatus(p.dialog_request, root));
    } else if action != Action::Push {
        tx.focus("commit-message", false);
    }
}

pub(super) fn submit(s: &mut ShellState, tx: &mut rune::Tx) {
    let root = crate::workspace_dock::explorer_root(s);
    let panel = &mut s.diff;
    if panel.committing
        || !panel.commit_open
        || panel.root.is_empty()
        || root.as_ref() != Some(&panel.root)
    {
        return;
    }
    let request = if let Some(request) = &panel.pending {
        let mut payload = request.clone();
        payload["resume"] = json!(true);
        payload
    } else {
        let dialog = &panel.dialog;
        let Ok(action) = dialog.operation() else {
            return;
        };
        if action == "open_pr" {
            let url = dialog.status["pr"]["url"].as_str().unwrap_or_default();
            if url::Url::parse(url).is_ok_and(|u| u.scheme() == "https" && u.has_host()) {
                if let Err(e) = tx.open_url(url) {
                    crate::commands::push_error_toast(s, "Could not open PR", &e.to_string());
                }
            } else {
                crate::commands::push_error_toast(s, "Invalid PR link", "");
            }
            return;
        }
        if unavailable(panel, action) {
            return;
        }
        let mut payload = json!({
            "action":action,"cwd":panel.root,"actionId":uuid::Uuid::new_v4().to_string(),
            "featureBranch":dialog.new_branch(), "prDraft":dialog.draft,
            "allowDirtyWorkingTree":dialog.exclude_changes || action == "push",
        });
        if action.starts_with("commit") {
            payload["commitMessage"] = json!(panel.message.text.trim());
        }
        if let Some(branch) = dialog.status["branch"].as_str() {
            payload["expectedBranch"] = json!(branch);
        }
        payload
    };
    panel.pending = Some(request.clone());
    panel.committing = true;
    panel.progress.clear();
    send(ShellCommand::GitAction(request));
}

fn unavailable(p: &Panel, action: &str) -> bool {
    p.loading
        || !p.error.is_empty()
        || p.scope != Scope::WorkingTree
        || (p.patch.is_empty() && action.starts_with("commit"))
}

fn toggle(id: &str, name: &str, selected: bool, k: &Kit, edit: fn(&mut Dialog) -> &mut bool) -> El {
    let title = format!("{} {name}", if selected { "✓" } else { "○" });
    button(id, name, &title, k).on_press(move |s: &mut ShellState| {
        let flag = edit(&mut s.diff.dialog);
        *flag = !*flag;
    })
}

pub(super) fn form(p: &Panel, k: &Kit) -> El {
    let mut form = col().key("commit-form").gap(6.).px(10.).py(8.).w_full();
    let dialog = &p.dialog;
    let operation = dialog.operation();
    let mut title = dialog.action.label();
    if let Some(request) = &p.pending {
        form = form.child(
            text(request["cwd"].as_str().unwrap_or_default().to_string())
                .font(type_::body())
                .color(k.c.text_muted),
        );
        title = if p.committing {
            "Working…"
        } else {
            "Check action status"
        };
        if let Some(id) = p.generation.as_ref() {
            let payload = json!({"actionId":request["actionId"],"generationId":id});
            form = form.child(
                button(
                    "cancel-generation",
                    "Cancel generation",
                    "Cancel generation",
                    k,
                )
                .on_press(move |s: &mut ShellState| {
                    if s.diff.generation.as_deref() == payload["generationId"].as_str() {
                        send(ShellCommand::CancelGitGeneration(payload.clone()));
                    }
                }),
            );
        }
        if p.committing && !p.progress.is_empty() {
            title = &p.progress;
        }
    } else {
        let description = match operation {
            Ok("commit") => format!("Commit all changes in {}", p.root),
            Ok("commit_push") => format!(
                "Commit all changes in {} and push the current branch",
                p.root
            ),
            Ok("push") => format!("Push committed changes in {}", p.root),
            Ok("open_pr") => {
                title = "Open PR";
                dialog.status["pr"]["title"]
                    .as_str()
                    .unwrap_or("Pull request")
                    .to_owned()
            }
            Ok(_) => {
                let branch = dialog.status["branch"].as_str().unwrap_or_default();
                let base = pr_base_branch(
                    branch,
                    dialog.status["upstreamBranch"].as_str(),
                    dialog.context().and_then(|c| c.default_branch),
                    dialog.status["configuredPrBaseBranch"].as_str(),
                    dialog.status["hasUpstream"] == true,
                );
                let head = if dialog.new_branch() {
                    "New feature branch"
                } else {
                    branch
                };
                if operation == Ok("commit_push_pr") {
                    title = "Commit, push and create PR";
                }
                format!("{head} → {base}")
            }
            Err(message) => message.into(),
        };
        form = form.child(
            text(description)
                .font(type_::body())
                .wrap()
                .color(k.c.text_base),
        );
        if dialog.action == Action::Pr && operation != Ok("open_pr") {
            if dialog.status["hasWorkingTreeChanges"] == true {
                form = form.child(toggle(
                    "include",
                    "Include local changes",
                    !dialog.exclude_changes,
                    k,
                    |d| &mut d.exclude_changes,
                ));
            }
            if operation.is_ok() {
                form = form.child(toggle("draft", "Draft PR", dialog.draft, k, |d| {
                    &mut d.draft
                }));
            }
        }
        if operation.is_ok_and(|action| action.starts_with("commit")) {
            if dialog.action != Action::Pr {
                form = form.child(toggle(
                    "feature",
                    "Create feature branch",
                    dialog.feature_branch,
                    k,
                    |d| &mut d.feature_branch,
                ));
            }
            form = form.child(
                rune::text_input(&p.message, type_::body())
                    .key("commit-message")
                    .label("Commit message")
                    .single_line()
                    .h(30.)
                    .w_full()
                    .color(k.c.text_base)
                    .placeholder("Leave blank to generate a commit message", k.c.text_faint)
                    .on_edit(|s: &mut ShellState| &mut s.diff.message),
            );
        }
    }
    let disabled =
        p.committing || (p.pending.is_none() && !operation.is_ok_and(|a| !unavailable(p, a)));
    form.child(
        row()
            .key("commit-buttons")
            .gap(6.)
            .child(
                button(
                    "cancel",
                    if p.committing { "Hide" } else { "Cancel" },
                    if p.committing { "Hide" } else { "Cancel" },
                    k,
                )
                .on_press(|s: &mut ShellState| s.diff.commit_open = false),
            )
            .child(
                button("commit", title, title, k)
                    .disabled(disabled)
                    .on_press_tx(submit),
            ),
    )
}
