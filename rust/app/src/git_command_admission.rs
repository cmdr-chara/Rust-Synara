use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use crate::todo::WsErr;

pub(crate) const GIT_READ_COMMAND_PERMITS: usize = 4;
pub(crate) const GIT_CHECKPOINT_COMMAND_PERMITS: usize = 2;
pub(crate) const GIT_LONG_COMMAND_PERMITS: usize = 2;
pub(crate) const GIT_COMMAND_MAX_QUEUED_PER_CLASS: usize = 128;
const GIT_COMMAND_ADMISSION_WARNING: Duration = Duration::from_secs(2);
pub(crate) const GIT_ADMISSION_QUEUE_FULL_DETAIL: &str =
    "Git command admission queue is full; try again after pending commands finish.";

const VALUE_TAKING_GLOBAL_OPTIONS: [&str; 6] = [
    "-c",
    "-C",
    "--git-dir",
    "--work-tree",
    "--namespace",
    "--config-env",
];
const LONG_SUBCOMMANDS: [&str; 5] = ["commit", "push", "pull", "fetch", "clone"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AdmissionClassKind {
    Read,
    Checkpoint,
    Long,
}

/// Extracts the exact Git subcommand, skipping global options that consume the
/// next argument as their value.
pub(crate) fn git_subcommand<'a, T: AsRef<str>>(args: &'a [T]) -> Option<&'a str> {
    let mut index = 0usize;
    while index < args.len() {
        let arg = args[index].as_ref();
        if VALUE_TAKING_GLOBAL_OPTIONS.contains(&arg) {
            index += 2;
            continue;
        }
        if !arg.starts_with('-') {
            return Some(arg);
        }
        index += 1;
    }
    None
}

pub(crate) fn classify_admission<T: AsRef<str>>(
    operation: &str,
    args: &[T],
    timeout_is_none: bool,
) -> AdmissionClassKind {
    let subcommand = git_subcommand(args);
    if timeout_is_none
        || subcommand.is_some_and(|subcommand| LONG_SUBCOMMANDS.contains(&subcommand))
    {
        AdmissionClassKind::Long
    } else if operation.starts_with("CheckpointStore.") {
        AdmissionClassKind::Checkpoint
    } else {
        AdmissionClassKind::Read
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TicketStatus {
    Queued,
    Running,
    Cancelled,
}

struct ClassState {
    running: usize,
    next_id: u64,
    queue: VecDeque<u64>,
    statuses: HashMap<u64, TicketStatus>,
}

struct AdmissionClass {
    permits: usize,
    state: Mutex<ClassState>,
    condvar: Condvar,
}

impl AdmissionClass {
    fn new(permits: usize) -> Arc<Self> {
        Arc::new(Self {
            permits,
            state: Mutex::new(ClassState {
                running: 0,
                next_id: 0,
                queue: VecDeque::new(),
                statuses: HashMap::new(),
            }),
            condvar: Condvar::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, ClassState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

fn release_running_locked(_class: &AdmissionClass, state: &mut ClassState) {
    state.running = state.running.saturating_sub(1);
    if let Some(next_id) = state.queue.pop_front() {
        state.statuses.insert(next_id, TicketStatus::Running);
        state.running += 1;
    }
}

pub(crate) struct AdmissionPermit {
    class: Arc<AdmissionClass>,
}

impl Drop for AdmissionPermit {
    fn drop(&mut self) {
        let mut state = self.class.lock();
        release_running_locked(&self.class, &mut state);
        drop(state);
        self.class.condvar.notify_all();
    }
}

struct TicketInner {
    class: Arc<AdmissionClass>,
    id: u64,
    operation: String,
}

impl Drop for TicketInner {
    fn drop(&mut self) {
        cancel_ticket(&self.class, self.id, false);
    }
}

#[derive(Clone)]
pub(crate) struct AdmissionTicket {
    inner: Arc<TicketInner>,
}

#[derive(Debug)]
pub(crate) struct AdmissionCancelled;

fn cancel_ticket(class: &Arc<AdmissionClass>, id: u64, keep_cancelled: bool) {
    let mut state = class.lock();
    match state.statuses.get(&id).copied() {
        Some(TicketStatus::Queued) => {
            if let Some(index) = state.queue.iter().position(|queued| *queued == id) {
                state.queue.remove(index);
            }
            if keep_cancelled {
                state.statuses.insert(id, TicketStatus::Cancelled);
            } else {
                state.statuses.remove(&id);
            }
            drop(state);
            class.condvar.notify_all();
        }
        Some(TicketStatus::Running) => {
            release_running_locked(class, &mut state);
            if keep_cancelled {
                state.statuses.insert(id, TicketStatus::Cancelled);
            } else {
                state.statuses.remove(&id);
            }
            drop(state);
            class.condvar.notify_all();
        }
        Some(TicketStatus::Cancelled) => {
            if !keep_cancelled {
                state.statuses.remove(&id);
            }
        }
        None => {}
    }
}

impl AdmissionTicket {
    #[allow(dead_code)]
    pub(crate) fn cancel(&self) {
        cancel_ticket(&self.inner.class, self.inner.id, true);
    }

    pub(crate) fn wait(&self) -> Result<AdmissionPermit, AdmissionCancelled> {
        let class = &self.inner.class;
        let id = self.inner.id;
        let mut state = class.lock();
        let mut warned = false;
        let warning_deadline = Instant::now() + GIT_COMMAND_ADMISSION_WARNING;
        loop {
            match state.statuses.get(&id).copied() {
                Some(TicketStatus::Running) => {
                    state.statuses.remove(&id);
                    return Ok(AdmissionPermit {
                        class: class.clone(),
                    });
                }
                Some(TicketStatus::Cancelled) | None => {
                    state.statuses.remove(&id);
                    return Err(AdmissionCancelled);
                }
                Some(TicketStatus::Queued) => {
                    if warned {
                        state = class
                            .condvar
                            .wait(state)
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        continue;
                    }
                    // Upstream forks a scoped two-second sleep that warns when a
                    // queued command is still waiting. A timed condvar wait is the
                    // Rust equivalent: it adds no thread and releases the queue
                    // lock exactly like the untimed wait.
                    let remaining = warning_deadline.saturating_duration_since(Instant::now());
                    let (next, timeout) = class
                        .condvar
                        .wait_timeout(state, remaining)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    state = next;
                    if timeout.timed_out()
                        && matches!(state.statuses.get(&id), Some(TicketStatus::Queued))
                    {
                        warned = true;
                        eprintln!(
                            "Git command admission waited over two seconds: {}",
                            self.inner.operation
                        );
                    }
                }
            }
        }
    }
}

#[derive(Debug)]
enum RegisterFailure {
    Busy,
    QueueFull,
}

pub(crate) struct GitCommandAdmission {
    read: Arc<AdmissionClass>,
    checkpoint: Arc<AdmissionClass>,
    long: Arc<AdmissionClass>,
}

impl GitCommandAdmission {
    pub(crate) fn new() -> Self {
        Self {
            read: AdmissionClass::new(GIT_READ_COMMAND_PERMITS),
            checkpoint: AdmissionClass::new(GIT_CHECKPOINT_COMMAND_PERMITS),
            long: AdmissionClass::new(GIT_LONG_COMMAND_PERMITS),
        }
    }

    fn class_for(&self, kind: AdmissionClassKind) -> &Arc<AdmissionClass> {
        match kind {
            AdmissionClassKind::Read => &self.read,
            AdmissionClassKind::Checkpoint => &self.checkpoint,
            AdmissionClassKind::Long => &self.long,
        }
    }

    fn immediate_limit(&self, kind: AdmissionClassKind, class: &AdmissionClass) -> usize {
        if kind == AdmissionClassKind::Long {
            class.permits.saturating_sub(1)
        } else {
            class.permits
        }
    }

    fn register(
        &self,
        kind: AdmissionClassKind,
        opportunistic: bool,
        operation: &str,
    ) -> Result<AdmissionTicket, RegisterFailure> {
        let class = self.class_for(kind).clone();
        let mut state = class.lock();
        let immediate_limit = self.immediate_limit(kind, &class);
        if opportunistic && (state.running >= immediate_limit || !state.queue.is_empty()) {
            return Err(RegisterFailure::Busy);
        }
        if state.queue.len() >= GIT_COMMAND_MAX_QUEUED_PER_CLASS {
            return Err(RegisterFailure::QueueFull);
        }
        let id = state.next_id;
        state.next_id = state.next_id.wrapping_add(1);
        let status = if state.running < class.permits {
            state.running += 1;
            TicketStatus::Running
        } else {
            state.queue.push_back(id);
            TicketStatus::Queued
        };
        state.statuses.insert(id, status);
        drop(state);
        Ok(AdmissionTicket {
            inner: Arc::new(TicketInner {
                class,
                id,
                operation: operation.to_string(),
            }),
        })
    }

    pub(crate) fn acquire<T: AsRef<str>>(
        &self,
        operation: &str,
        cwd: &str,
        args: &[T],
        timeout_is_none: bool,
    ) -> Result<AdmissionPermit, WsErr> {
        let kind = classify_admission(operation, args, timeout_is_none);
        match self.register(kind, false, operation) {
            Ok(ticket) => ticket.wait().map_err(|_| {
                WsErr(
                    format!("Git command admission was cancelled for {operation}."),
                    None,
                )
            }),
            Err(RegisterFailure::QueueFull) => {
                Err(WsErr(queue_full_error(operation, cwd), None))
            }
            Err(RegisterFailure::Busy) => unreachable!("blocking admission never bypasses"),
        }
    }

    pub(crate) fn try_acquire<T: AsRef<str>>(
        &self,
        operation: &str,
        cwd: &str,
        args: &[T],
        timeout_is_none: bool,
    ) -> Result<Option<AdmissionPermit>, WsErr> {
        let kind = classify_admission(operation, args, timeout_is_none);
        match self.register(kind, true, operation) {
            Ok(ticket) => ticket.wait().map(Some).map_err(|_| {
                WsErr(
                    format!("Git command admission was cancelled for {operation}."),
                    None,
                )
            }),
            Err(RegisterFailure::Busy) => Ok(None),
            Err(RegisterFailure::QueueFull) => {
                Err(WsErr(queue_full_error(operation, cwd), None))
            }
        }
    }

    #[cfg(test)]
    fn snapshot(&self, kind: AdmissionClassKind) -> (usize, usize, usize) {
        let class = self.class_for(kind);
        let state = class.lock();
        (state.running, state.queue.len(), state.statuses.len())
    }
}

#[cfg(test)]
pub(crate) fn global_snapshot(kind: AdmissionClassKind) -> (usize, usize, usize) {
    global_admission().snapshot(kind)
}

fn queue_full_error(operation: &str, cwd: &str) -> String {
    format!(
        "Git command failed in {operation}: git admission ({cwd}) - {GIT_ADMISSION_QUEUE_FULL_DETAIL}"
    )
}

static GLOBAL_ADMISSION: OnceLock<GitCommandAdmission> = OnceLock::new();

fn global_admission() -> &'static GitCommandAdmission {
    GLOBAL_ADMISSION.get_or_init(GitCommandAdmission::new)
}

pub(crate) fn acquire<T: AsRef<str>>(
    operation: &str,
    cwd: &str,
    args: &[T],
    timeout_is_none: bool,
) -> Result<AdmissionPermit, WsErr> {
    global_admission().acquire(operation, cwd, args, timeout_is_none)
}

pub(crate) fn try_acquire<T: AsRef<str>>(
    operation: &str,
    cwd: &str,
    args: &[T],
    timeout_is_none: bool,
) -> Result<Option<AdmissionPermit>, WsErr> {
    global_admission().try_acquire(operation, cwd, args, timeout_is_none)
}

#[cfg(test)]
mod admission_tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    fn ticket(admission: &GitCommandAdmission, kind: AdmissionClassKind) -> AdmissionTicket {
        admission.register(kind, false, "test").unwrap()
    }

    fn lease(admission: &GitCommandAdmission, kind: AdmissionClassKind) -> AdmissionPermit {
        ticket(admission, kind).wait().unwrap()
    }

    #[test]
    fn git_subcommand_skips_value_taking_global_options() {
        assert_eq!(git_subcommand(&["status"]), Some("status"));
        assert_eq!(
            git_subcommand(&[
                "-C",
                "/repo",
                "-c",
                "credential.helper=",
                "--git-dir",
                "/repo/.git",
                "--work-tree",
                "/repo",
                "--namespace",
                "ns",
                "--config-env",
                "core.editor=EDITOR",
                "commit",
                "-m",
                "msg"
            ]),
            Some("commit")
        );
        for flag in VALUE_TAKING_GLOBAL_OPTIONS {
            assert_eq!(
                git_subcommand(&[flag, "value", "fetch", "origin"]),
                Some("fetch")
            );
            assert_eq!(git_subcommand(&[flag, "value"]), None);
        }
        assert_eq!(git_subcommand(&["--git-dir=/repo/.git", "status"]), Some("status"));
        assert_eq!(git_subcommand(&["-C", "/repo"]), None);
        assert_eq!(git_subcommand(&["--version"] as &[&str]), None);
        assert_eq!(git_subcommand(&[] as &[&str]), None);
    }

    #[test]
    fn admission_class_selection_matches_upstream_rules() {
        assert_eq!(
            classify_admission("GitCore.statusDetails", &["status", "--porcelain"], false),
            AdmissionClassKind::Read
        );
        assert_eq!(
            classify_admission("GitCore.statusDetails", &["-C", "/repo", "status"], false),
            AdmissionClassKind::Read
        );
        for subcommand in LONG_SUBCOMMANDS {
            assert_eq!(
                classify_admission("GitCore.test", &[subcommand], false),
                AdmissionClassKind::Long,
                "{subcommand}"
            );
        }
        assert_eq!(
            classify_admission(
                "GitCore.test",
                &["-c", "credential.helper=", "fetch", "origin"],
                false
            ),
            AdmissionClassKind::Long
        );
        assert_eq!(
            classify_admission(
                "CheckpointStore.captureCheckpoint",
                &["add", "-A", "--", "."],
                false
            ),
            AdmissionClassKind::Checkpoint
        );
        assert_eq!(
            classify_admission(
                "CheckpointStore.resolveWorkingIndex",
                &["rev-parse", "--git-path", "index"],
                false
            ),
            AdmissionClassKind::Checkpoint
        );
        assert_eq!(
            classify_admission("GitCore.statusDetails", &["status"], true),
            AdmissionClassKind::Long
        );
        assert_eq!(
            classify_admission("CheckpointStore.captureCheckpoint", &["commit"], false),
            AdmissionClassKind::Long
        );
    }

    #[test]
    fn fifo_queue_hands_off_in_order_and_never_leaks_permits() {
        let admission = GitCommandAdmission::new();
        let holders: Vec<AdmissionPermit> = (0..GIT_READ_COMMAND_PERMITS)
            .map(|_| lease(&admission, AdmissionClassKind::Read))
            .collect();
        let queued = ["first", "second", "third"].map(|label| {
            let queued_ticket = ticket(&admission, AdmissionClassKind::Read);
            (label, queued_ticket)
        });
        assert_eq!(
            admission.snapshot(AdmissionClassKind::Read),
            (GIT_READ_COMMAND_PERMITS, 3, 3)
        );

        // Hold each permit in the channel until the test observes the handoff.
        // Otherwise the next waiter can advance before we inspect the queue.
        let (tx, rx) = mpsc::channel();
        let waiters: Vec<_> = queued
            .iter()
            .map(|(label, queued_ticket)| {
                let waiter = queued_ticket.clone();
                let label = *label;
                let sender = tx.clone();
                std::thread::spawn(move || {
                    let permit = waiter.wait().unwrap();
                    sender.send((label, permit)).unwrap();
                })
            })
            .collect();
        drop(tx);

        let mut held = holders.into_iter();
        drop(held.next().unwrap());

        assert_eq!(admission.snapshot(AdmissionClassKind::Read).0, GIT_READ_COMMAND_PERMITS);
        assert_eq!(
            admission.snapshot(AdmissionClassKind::Read).1,
            2,
            "FIFO head was promoted before ownership was transferred"
        );
        for expected in ["first", "second", "third"] {
            let (label, permit) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(label, expected, "FIFO order");
            drop(permit);
        }
        for waiter in waiters {
            waiter.join().unwrap();
        }
        drop(held);

        assert_eq!(admission.snapshot(AdmissionClassKind::Read), (0, 0, 0));
        assert!(admission
            .acquire("after", "/repo", &["status"], false)
            .is_ok());
        assert_eq!(admission.snapshot(AdmissionClassKind::Read), (0, 0, 0));
    }

    #[test]
    fn opportunistic_try_admission_never_enqueues_and_long_leaves_one_slot() {
        let admission = GitCommandAdmission::new();
        let mut held: Vec<AdmissionPermit> = (0..(GIT_READ_COMMAND_PERMITS - 1))
            .map(|_| lease(&admission, AdmissionClassKind::Read))
            .collect();
        let opportunistic = admission
            .try_acquire("GitCore.test.read", "/repo", &["status"], false)
            .unwrap()
            .expect("one read permit remains available");
        assert!(admission
            .try_acquire("GitCore.test.read", "/repo", &["status"], false)
            .unwrap()
            .is_none());
        assert_eq!(
            admission.snapshot(AdmissionClassKind::Read),
            (GIT_READ_COMMAND_PERMITS, 0, 0)
        );
        drop(opportunistic);
        drop(held.pop());
        let try_again = admission
            .try_acquire("GitCore.test.read", "/repo", &["status"], false)
            .unwrap()
            .expect("released read permit is immediately available");
        drop(try_again);
        drop(held);
        assert_eq!(admission.snapshot(AdmissionClassKind::Read), (0, 0, 0));

        let read_permits: Vec<AdmissionPermit> = (0..GIT_READ_COMMAND_PERMITS)
            .map(|_| lease(&admission, AdmissionClassKind::Read))
            .collect();
        assert_eq!(
            admission.snapshot(AdmissionClassKind::Read),
            (GIT_READ_COMMAND_PERMITS, 0, 0)
        );
        assert!(admission
            .try_acquire("GitCore.test.read", "/repo", &["status"], false)
            .unwrap()
            .is_none());
        assert_eq!(admission.snapshot(AdmissionClassKind::Read).1, 0);
        drop(read_permits);
        assert_eq!(admission.snapshot(AdmissionClassKind::Read), (0, 0, 0));

        let long_opportunistic = admission
            .try_acquire(
                "GitCore.fetchUpstreamRefForStatus",
                "/repo",
                &["fetch", "origin"],
                false,
            )
            .unwrap()
            .expect("long class starts empty");
        assert_eq!(admission.snapshot(AdmissionClassKind::Long), (1, 0, 0));
        assert!(admission
            .try_acquire(
                "GitCore.fetchUpstreamRefForStatus",
                "/repo",
                &["fetch", "origin"],
                false
            )
            .unwrap()
            .is_none());
        assert_eq!(admission.snapshot(AdmissionClassKind::Long).0, 1);
        let user_long = admission
            .acquire("user-commit", "/repo", &["commit", "-m", "test"], false)
            .unwrap();
        assert_eq!(admission.snapshot(AdmissionClassKind::Long).0, 2);
        assert!(admission
            .try_acquire(
                "GitCore.fetchUpstreamRefForStatus",
                "/repo",
                &["fetch", "origin"],
                false
            )
            .unwrap()
            .is_none());
        drop(user_long);
        drop(long_opportunistic);
        assert_eq!(admission.snapshot(AdmissionClassKind::Long), (0, 0, 0));
    }

    #[test]
    fn queue_cap_rejects_the_one_hundred_twenty_ninth_waiter_per_class() {
        let admission = GitCommandAdmission::new();
        let mut held = Vec::new();
        for _ in 0..GIT_CHECKPOINT_COMMAND_PERMITS {
            held.push(ticket(&admission, AdmissionClassKind::Checkpoint));
        }
        for _ in 0..GIT_COMMAND_MAX_QUEUED_PER_CLASS {
            held.push(ticket(&admission, AdmissionClassKind::Checkpoint));
        }
        assert_eq!(
            admission.snapshot(AdmissionClassKind::Checkpoint),
            (
                GIT_CHECKPOINT_COMMAND_PERMITS,
                GIT_COMMAND_MAX_QUEUED_PER_CLASS,
                GIT_CHECKPOINT_COMMAND_PERMITS + GIT_COMMAND_MAX_QUEUED_PER_CLASS
            )
        );
        let error = admission
            .acquire(
                "CheckpointStore.resolveHeadCommit",
                "/repo",
                &["rev-parse", "HEAD"],
                false,
            )
            .err()
            .expect("queue should reject the 129th waiter");
        assert!(
            error.0.contains(GIT_ADMISSION_QUEUE_FULL_DETAIL),
            "unexpected error: {}",
            error.0
        );
        // Opportunistic admission checks busy state first; it never enqueues.
        assert!(admission
            .try_acquire(
                "CheckpointStore.resolveHeadCommit",
                "/repo",
                &["rev-parse", "HEAD"],
                false
            )
            .unwrap()
            .is_none());
        assert_eq!(
            admission.snapshot(AdmissionClassKind::Checkpoint).1,
            GIT_COMMAND_MAX_QUEUED_PER_CLASS
        );
        // Saturated checkpoint capacity never blocks the independent read class.
        let read_permit = admission
            .acquire("GitCore.statusDetails", "/repo", &["status"], false)
            .unwrap();
        assert_eq!(
            admission.snapshot(AdmissionClassKind::Read),
            (1, 0, 0)
        );
        drop(read_permit);
        drop(held);
        assert_eq!(admission.snapshot(AdmissionClassKind::Checkpoint), (0, 0, 0));
    }

    #[test]
    fn cancellation_removes_queued_and_releases_granted_permits() {
        let admission = GitCommandAdmission::new();
        let holders: Vec<AdmissionPermit> = (0..GIT_READ_COMMAND_PERMITS)
            .map(|_| lease(&admission, AdmissionClassKind::Read))
            .collect();

        let queued_cancel = ticket(&admission, AdmissionClassKind::Read);
        let queued_keep = ticket(&admission, AdmissionClassKind::Read);
        assert_eq!(
            admission.snapshot(AdmissionClassKind::Read),
            (GIT_READ_COMMAND_PERMITS, 2, 2)
        );
        let waiter = queued_cancel.clone();
        let handle = std::thread::spawn(move || waiter.wait());
        queued_cancel.cancel();
        assert!(handle.join().unwrap().is_err());
        assert_eq!(
            admission.snapshot(AdmissionClassKind::Read),
            (GIT_READ_COMMAND_PERMITS, 1, 1)
        );
        drop(queued_cancel);
        assert_eq!(
            admission.snapshot(AdmissionClassKind::Read),
            (GIT_READ_COMMAND_PERMITS, 1, 1)
        );
        drop(holders);
        assert_eq!(admission.snapshot(AdmissionClassKind::Read), (1, 0, 1));
        drop(queued_keep);
        assert_eq!(admission.snapshot(AdmissionClassKind::Read), (0, 0, 0));

        let mut running_tickets: Vec<AdmissionTicket> = (0..GIT_READ_COMMAND_PERMITS)
            .map(|_| ticket(&admission, AdmissionClassKind::Read))
            .collect();
        let queued_ticket = ticket(&admission, AdmissionClassKind::Read);
        assert_eq!(
            admission.snapshot(AdmissionClassKind::Read),
            (GIT_READ_COMMAND_PERMITS, 1, GIT_READ_COMMAND_PERMITS + 1)
        );
        let granted_to_cancel = running_tickets.pop().unwrap();
        let queued_waiter = queued_ticket.clone();
        let handle = std::thread::spawn(move || queued_waiter.wait().map(drop));
        granted_to_cancel.cancel();
        assert_eq!(
            admission.snapshot(AdmissionClassKind::Read),
            (
                GIT_READ_COMMAND_PERMITS,
                0,
                GIT_READ_COMMAND_PERMITS + 1
            )
        );
        handle.join().unwrap().unwrap();
        assert_eq!(
            admission.snapshot(AdmissionClassKind::Read),
            (
                GIT_READ_COMMAND_PERMITS - 1,
                0,
                GIT_READ_COMMAND_PERMITS
            )
        );
        drop(granted_to_cancel);
        assert_eq!(
            admission.snapshot(AdmissionClassKind::Read),
            (
                GIT_READ_COMMAND_PERMITS - 1,
                0,
                GIT_READ_COMMAND_PERMITS - 1
            )
        );
        drop(running_tickets);
        drop(queued_ticket);
        assert_eq!(admission.snapshot(AdmissionClassKind::Read), (0, 0, 0));

        let permit = lease(&admission, AdmissionClassKind::Read);
        assert_eq!(admission.snapshot(AdmissionClassKind::Read).0, 1);
        drop(permit);
        assert_eq!(admission.snapshot(AdmissionClassKind::Read), (0, 0, 0));
    }

    #[test]
    fn blocking_acquire_wakes_when_holder_releases() {
        let admission = Arc::new(GitCommandAdmission::new());
        let holders: Vec<AdmissionPermit> = (0..GIT_READ_COMMAND_PERMITS)
            .map(|_| lease(&admission, AdmissionClassKind::Read))
            .collect();
        let queued = Arc::new(Mutex::new(0usize));
        let (tx, rx) = mpsc::channel();
        let thread_admission = admission.clone();
        let thread_queued = queued.clone();
        let handle = std::thread::spawn(move || {
            *thread_queued.lock().unwrap() = 1;
            let _permit = thread_admission
                .acquire("waiting", "/repo", &["status"], false)
                .unwrap();
            tx.send(()).unwrap();
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while *queued.lock().unwrap() == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        while admission.snapshot(AdmissionClassKind::Read).1 == 0
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(admission.snapshot(AdmissionClassKind::Read).1, 1);
        assert!(rx.try_recv().is_err());
        drop(holders);
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        handle.join().unwrap();
        assert_eq!(admission.snapshot(AdmissionClassKind::Read), (0, 0, 0));
    }

    #[test]
    fn checkpoint_class_serializes_apart_from_reads() {
        let admission = Arc::new(GitCommandAdmission::new());
        let checkpoint_holders: Vec<AdmissionPermit> = (0..GIT_CHECKPOINT_COMMAND_PERMITS)
            .map(|_| {
                admission
                    .acquire(
                        "CheckpointStore.captureCheckpoint",
                        "/repo",
                        &["add", "-A", "--", "."],
                        false,
                    )
                    .unwrap()
            })
            .collect();
        assert_eq!(
            admission.snapshot(AdmissionClassKind::Checkpoint),
            (GIT_CHECKPOINT_COMMAND_PERMITS, 0, 0)
        );

        // Reads have independent permits: checkpoint saturation never blocks them.
        let read = admission
            .acquire("GitCore.statusDetails", "/repo", &["status"], false)
            .unwrap();
        assert_eq!(admission.snapshot(AdmissionClassKind::Read), (1, 0, 0));
        assert_eq!(
            admission.snapshot(AdmissionClassKind::Checkpoint).1,
            0,
            "a read must not enter the checkpoint queue"
        );

        // The next checkpoint command queues in its own class behind the two holders.
        let queued_admission = admission.clone();
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _permit = queued_admission
                .acquire(
                    "CheckpointStore.writeTree",
                    "/repo",
                    &["write-tree"],
                    false,
                )
                .unwrap();
            tx.send(()).unwrap();
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while admission.snapshot(AdmissionClassKind::Checkpoint).1 == 0
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            admission.snapshot(AdmissionClassKind::Checkpoint),
            (GIT_CHECKPOINT_COMMAND_PERMITS, 1, 1)
        );
        assert_eq!(admission.snapshot(AdmissionClassKind::Read).1, 0);
        assert!(rx.try_recv().is_err());

        drop(checkpoint_holders);
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        handle.join().unwrap();
        assert_eq!(admission.snapshot(AdmissionClassKind::Checkpoint), (0, 0, 0));
        assert_eq!(admission.snapshot(AdmissionClassKind::Read), (1, 0, 0));
        drop(read);
        assert_eq!(admission.snapshot(AdmissionClassKind::Read), (0, 0, 0));
    }

    #[test]
    fn checkpoint_operations_only_enter_long_class_for_long_subcommands_or_no_timeout() {
        let admission = GitCommandAdmission::new();
        for subcommand in LONG_SUBCOMMANDS {
            let permit = admission
                .try_acquire("CheckpointStore.captureCheckpoint", "/repo", &[subcommand], false)
                .unwrap()
                .unwrap_or_else(|| panic!("{subcommand} should be admitted immediately"));
            assert_eq!(
                admission.snapshot(AdmissionClassKind::Long).0,
                1,
                "{subcommand} must use the long class"
            );
            assert_eq!(
                admission.snapshot(AdmissionClassKind::Checkpoint),
                (0, 0, 0),
                "{subcommand} must not consume checkpoint capacity"
            );
            drop(permit);
            assert_eq!(admission.snapshot(AdmissionClassKind::Long), (0, 0, 0));
        }

        // A finite-timeout checkpoint read stays in the checkpoint class even
        // though Rune carries no per-command timeout metadata.
        let permit = admission
            .acquire(
                "CheckpointStore.resolveCheckpointCommit",
                "/repo",
                &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
                false,
            )
            .unwrap();
        assert_eq!(admission.snapshot(AdmissionClassKind::Checkpoint).0, 1);
        assert_eq!(admission.snapshot(AdmissionClassKind::Long), (0, 0, 0));
        drop(permit);

        // Upstream's timeoutMs === null still forces the long class.
        let permit = admission
            .try_acquire(
                "CheckpointStore.readHeadReflog",
                "/repo",
                &["reflog", "show", "-n", "1", "HEAD"],
                true,
            )
            .unwrap()
            .expect("long class free");
        assert_eq!(admission.snapshot(AdmissionClassKind::Long).0, 1);
        assert_eq!(admission.snapshot(AdmissionClassKind::Checkpoint), (0, 0, 0));
        drop(permit);
    }
}
