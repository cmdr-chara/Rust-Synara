//! Synara-owned Computer consent gate, port of upstream
//! computer/ComputerApprovalGate.ts. Consent is scoped to one live turn,
//! never a provider-wide grant: acceptForSession is deliberately declined.
//! Routine and foreground (visible-use) consent are separate — background
//! input authorization never lets a task take the user's screen. Clipboard
//! reads take a separate one-call consent instead of the turn's task grant.
//! A desktop interruption revokes standing grants but declines and pending
//! prompts survive: an answer that arrives after the interruption IS the
//! re-auth.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

pub const COMPUTER_APPROVAL_QUEUE_FULL_CODE: &str = "approval_queue_full";
pub const COMPUTER_APPROVAL_QUEUE_GLOBAL_LIMIT: usize = 128;
pub const COMPUTER_APPROVAL_QUEUE_THREAD_LIMIT: usize = 8;
pub const COMPUTER_APPROVAL_EXPIRED_CODE: &str = "approval_expired";
pub const COMPUTER_APPROVAL_EXPIRED_EFFECT: &str = "not-dispatched";
pub const COMPUTER_APPROVAL_EXPIRED_MESSAGE: &str = "The computer approval expired without an answer; no input was sent. Request approval again only if the action is still needed.";
const COMPUTER_APPROVAL_QUEUE_FULL_THREAD_MESSAGE: &str = "Too many computer approvals are waiting for this chat; try again once an earlier prompt settles.";
const COMPUTER_APPROVAL_QUEUE_FULL_GLOBAL_MESSAGE: &str = "Too many computer approvals are waiting.";
const PROMPT_EXPIRY: std::time::Duration = std::time::Duration::from_secs(5 * 60);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Outcome {
    Accept,
    Decline,
    /// The prompt died before anyone answered — a newer turn replaced it, the
    /// thread ended, or the caller went away. Nothing was decided and a fresh
    /// prompt may be shown. Never report this as a user refusal.
    Cancel,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum QueueScope {
    Thread,
    Global,
}

impl QueueScope {
    pub fn message(self) -> &'static str {
        match self {
            Self::Thread => COMPUTER_APPROVAL_QUEUE_FULL_THREAD_MESSAGE,
            Self::Global => COMPUTER_APPROVAL_QUEUE_FULL_GLOBAL_MESSAGE,
        }
    }
}

/// Typed refusals from the gate: neither is a user decision and neither may
/// become a turn-long denial.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GateError {
    /// The published prompt sat unanswered for the full window. Retryable
    /// with nothing dispatched.
    Expired,
    /// The consent queue is full — a retryable refusal, never implicit denial.
    QueueFull(QueueScope),
}

impl GateError {
    pub fn code(self) -> &'static str {
        match self {
            Self::Expired => COMPUTER_APPROVAL_EXPIRED_CODE,
            Self::QueueFull(_) => COMPUTER_APPROVAL_QUEUE_FULL_CODE,
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::Expired => COMPUTER_APPROVAL_EXPIRED_MESSAGE,
            Self::QueueFull(scope) => scope.message(),
        }
    }
}

struct PendingApproval {
    thread_id: String,
    turn_id: Option<String>,
    settle: tokio::sync::oneshot::Sender<Outcome>,
}

type SharedOutcome = Result<Outcome, GateError>;

fn next_task_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone)]
struct TaskApproval {
    id: u64,
    turn_id: String,
    granted: Option<bool>,
    /// The in-flight prompt is shared by every concurrent caller of the same
    /// turn — the first publishes, followers await the same decision.
    pending: Option<tokio::sync::watch::Receiver<Option<SharedOutcome>>>,
}

pub struct ComputerApprovalGate {
    pending: Mutex<HashMap<String, PendingApproval>>,
    tasks: Mutex<HashMap<String, TaskApproval>>,
    foreground_tasks: Mutex<HashMap<String, TaskApproval>>,
}

pub fn gate() -> &'static ComputerApprovalGate {
    static GATE: OnceLock<ComputerApprovalGate> = OnceLock::new();
    GATE.get_or_init(|| ComputerApprovalGate {
        pending: Mutex::new(HashMap::new()),
        tasks: Mutex::new(HashMap::new()),
        foreground_tasks: Mutex::new(HashMap::new()),
    })
}

fn cancel_map_entries(
    tasks: &Mutex<HashMap<String, TaskApproval>>,
    thread_id: &str,
    turn_id: Option<&str>,
) {
    let mut guard = tasks.lock().unwrap_or_else(|e| e.into_inner());
    let remove = match (guard.get(thread_id), turn_id) {
        (Some(task), Some(turn)) => task.turn_id != turn,
        (Some(_), None) => true,
        (None, _) => false,
    };
    if remove {
        guard.remove(thread_id);
    }
}

async fn await_prompt(
    mut settle_rx: tokio::sync::oneshot::Receiver<Outcome>,
    publish: futures_util::future::BoxFuture<'static, ()>,
) -> Result<Outcome, GateError> {
    let mut publish = publish;
    let mut publish_pending = true;
    let expiry = tokio::time::sleep(PROMPT_EXPIRY);
    tokio::pin!(expiry);
    loop {
        tokio::select! {
            settled = &mut settle_rx => {
                return Ok(snap_outcome(settled));
            }
            _ = &mut expiry => {
                return Err(GateError::Expired);
            }
            _ = &mut publish, if publish_pending => {
                publish_pending = false;
            }
        }
    }
}

fn snap_outcome(settled: Result<Outcome, tokio::sync::oneshot::error::RecvError>) -> Outcome {
    match settled {
        Ok(outcome) => outcome,
        Err(_) => Outcome::Cancel,
    }
}

impl ComputerApprovalGate {
    /// Thread or turn terminal events discard pending prompts; restart and
    /// Stop take this path.
    pub fn cancel_thread(&self, thread_id: &str, turn_id: Option<&str>) {
        cancel_map_entries(&self.tasks, thread_id, turn_id);
        cancel_map_entries(&self.foreground_tasks, thread_id, turn_id);
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let ids: Vec<String> = pending
            .iter()
            .filter(|(_, p)| {
                p.thread_id == thread_id && (turn_id.is_none() || p.turn_id.as_deref() == turn_id)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            if let Some(p) = pending.remove(&id) {
                let _ = p.settle.send(Outcome::Cancel);
            }
        }
    }

    /// A desktop interruption (screen lock, sleep, session switch) revokes
    /// every standing grant: consent answered before the interruption must
    /// not silently authorize the post-interruption desktop.
    pub fn revoke_task_grants(&self) {
        for tasks in [&self.tasks, &self.foreground_tasks] {
            let mut guard = tasks.lock().unwrap_or_else(|e| e.into_inner());
            for task in guard.values_mut() {
                if task.granted == Some(true) {
                    task.granted = None;
                }
            }
        }
    }

    /// Whether the user approved visible use for this exact turn. Never prompts.
    pub fn has_foreground_grant(&self, thread_id: &str, turn_id: &str) -> bool {
        self.foreground_tasks
            .lock()
            .unwrap()
            .get(thread_id)
            .is_some_and(|task| task.turn_id == turn_id && task.granted == Some(true))
    }

    /// Settles a published prompt. acceptForSession is deliberately
    /// unavailable for this gate — it degrades to decline.
    pub fn respond(&self, thread_id: &str, request_id: &str, decision: &str) -> bool {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = pending.get(request_id) else {
            return false;
        };
        if entry.thread_id != thread_id {
            return false;
        }
        let entry = pending.remove(request_id).unwrap();
        let outcome = match decision {
            "accept" => Outcome::Accept,
            _ => Outcome::Decline,
        };
        let _ = entry.settle.send(outcome);
        true
    }

    fn reserve_pending(
        &self,
        thread_id: &str,
        turn_id: Option<String>,
    ) -> Result<(String, tokio::sync::oneshot::Receiver<Outcome>), GateError> {
        // A stuck turn must not starve every other chat: each thread gets a
        // small cap inside the shared one, and both refuse retryably so the
        // model waits instead of treating a full queue as a denial.
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let thread_pending = pending
            .values()
            .filter(|p| p.thread_id == thread_id)
            .count();
        if thread_pending >= COMPUTER_APPROVAL_QUEUE_THREAD_LIMIT {
            return Err(GateError::QueueFull(QueueScope::Thread));
        }
        if pending.len() >= COMPUTER_APPROVAL_QUEUE_GLOBAL_LIMIT {
            return Err(GateError::QueueFull(QueueScope::Global));
        }
        let request_id = format!("computer:{}", crate::orchestration_engine::uuid_v4());
        let (settle_tx, settle_rx) = tokio::sync::oneshot::channel::<Outcome>();
        pending.insert(
            request_id.clone(),
            PendingApproval {
                thread_id: thread_id.to_string(),
                turn_id,
                settle: settle_tx,
            },
        );
        Ok((request_id, settle_rx))
    }

    fn release_pending(&self, request_id: &str) {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(request_id);
    }

    /// One consent for the exact active turn. Grants stick for the turn;
    /// a new turn invalidates them. `publish` shows the consent card with the
    /// request id and is called at most once per turn-prompt.
    pub async fn request_task(
        &self,
        thread_id: &str,
        turn_id: &str,
        foreground: bool,
        publish: impl Fn(String) -> futures_util::future::BoxFuture<'static, ()> + Send + Sync,
    ) -> SharedOutcome {
        let tasks_map = if foreground {
            &self.foreground_tasks
        } else {
            &self.tasks
        };
        enum Action {
            Decided(Outcome),
            Wait(tokio::sync::watch::Receiver<Option<SharedOutcome>>),
            Publish,
        }
        let action = {
            let guard = tasks_map.lock().unwrap_or_else(|e| e.into_inner());
            match guard.get(thread_id) {
                Some(task) if task.turn_id == turn_id => {
                    if let Some(granted) = task.granted {
                        Action::Decided(if granted {
                            Outcome::Accept
                        } else {
                            Outcome::Decline
                        })
                    } else if let Some(rx) = &task.pending {
                        Action::Wait(rx.clone())
                    } else {
                        Action::Publish
                    }
                }
                _ => {
                    // A new turn ends every earlier turn's consent.
                    drop(guard);
                    self.cancel_stale_turns(thread_id, turn_id);
                    let mut guard = tasks_map.lock().unwrap_or_else(|e| e.into_inner());
                    guard.insert(
                        thread_id.to_string(),
                        TaskApproval {
                            id: next_task_id(),
                            turn_id: turn_id.to_string(),
                            granted: None,
                            pending: None,
                        },
                    );
                    Action::Publish
                }
            }
        };
        match action {
            Action::Decided(outcome) => Ok(outcome),
            Action::Wait(mut rx) => {
                // Followers await the shared prompt's decision.
                loop {
                    if let Some(result) = *rx.borrow() {
                        return result;
                    }
                    if rx.changed().await.is_err() {
                        return Ok(Outcome::Cancel);
                    }
                }
            }
            Action::Publish => {
                self.publish_prompt(tasks_map, thread_id, turn_id, publish)
                    .await
            }
        }
    }

    async fn publish_prompt(
        &self,
        tasks_map: &Mutex<HashMap<String, TaskApproval>>,
        thread_id: &str,
        turn_id: &str,
        publish: impl Fn(String) -> futures_util::future::BoxFuture<'static, ()> + Send + Sync,
    ) -> SharedOutcome {
        let (request_id, settle_rx) = self.reserve_pending(thread_id, Some(turn_id.to_string()))?;
        let (watch_tx, watch_rx) =
            tokio::sync::watch::channel::<Option<SharedOutcome>>(None);
        let task_id = {
            let mut guard = tasks_map.lock().unwrap_or_else(|e| e.into_inner());
            match guard.get_mut(thread_id) {
                Some(task) if task.turn_id == turn_id => {
                    task.pending = Some(watch_rx);
                    Some(task.id)
                }
                _ => None,
            }
        };
        let Some(task_id) = task_id else {
            self.release_pending(&request_id);
            let _ = watch_tx.send(Some(Ok(Outcome::Cancel)));
            return Ok(Outcome::Cancel);
        };
        let result = await_prompt(settle_rx, publish(request_id.clone())).await;
        self.release_pending(&request_id);
        let final_result = {
            let mut guard = tasks_map.lock().unwrap_or_else(|e| e.into_inner());
            match result {
                Ok(outcome) => {
                    let current = guard
                        .get_mut(thread_id)
                        .filter(|task| task.id == task_id && task.turn_id == turn_id);
                    match current {
                        Some(task) => {
                            if matches!(outcome, Outcome::Accept | Outcome::Decline) {
                                task.granted = Some(outcome == Outcome::Accept);
                            }
                            task.pending = None;
                            Ok(outcome)
                        }
                        // Stop, a newer turn, or a thread end removed the
                        // lease while the answer was in flight: the late
                        // decision cannot re-grant consent.
                        None => Ok(Outcome::Cancel),
                    }
                }
                Err(error) => {
                    if let Some(task) = guard
                        .get_mut(thread_id)
                        .filter(|task| task.id == task_id && task.turn_id == turn_id)
                    {
                        task.pending = None;
                    }
                    Err(error)
                }
            }
        };
        let _ = watch_tx.send(Some(final_result));
        final_result
    }

    /// One consent for a single call (clipboard read): no turn-long grant, no
    /// interaction with the routine task lease, and the same queue/expiry
    /// contract as a task prompt.
    pub async fn request(
        &self,
        thread_id: &str,
        turn_id: Option<&str>,
        publish: impl Fn(String) -> futures_util::future::BoxFuture<'static, ()> + Send + Sync,
    ) -> SharedOutcome {
        let (request_id, settle_rx) =
            self.reserve_pending(thread_id, turn_id.map(str::to_string))?;
        let result = await_prompt(settle_rx, publish(request_id.clone())).await;
        self.release_pending(&request_id);
        result
    }

    fn cancel_stale_turns(&self, thread_id: &str, turn_id: &str) {
        for tasks in [&self.tasks, &self.foreground_tasks] {
            let mut guard = tasks.lock().unwrap_or_else(|e| e.into_inner());
            if guard.get(thread_id).is_some_and(|t| t.turn_id != turn_id) {
                guard.remove(thread_id);
            }
        }
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let ids: Vec<String> = pending
            .iter()
            .filter(|(_, p)| p.thread_id == thread_id && p.turn_id.as_deref() != Some(turn_id))
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            if let Some(p) = pending.remove(&id) {
                let _ = p.settle.send(Outcome::Cancel);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn fresh_gate() -> ComputerApprovalGate {
        ComputerApprovalGate {
            pending: Mutex::new(HashMap::new()),
            tasks: Mutex::new(HashMap::new()),
            foreground_tasks: Mutex::new(HashMap::new()),
        }
    }

    fn pending_publish() -> impl Fn(String) -> futures_util::future::BoxFuture<'static, ()>
        + Send
        + Sync
    {
        |_id: String| {
            Box::pin(async {
                futures_util::future::pending::<()>().await;
            }) as futures_util::future::BoxFuture<'static, ()>
        }
    }

    #[tokio::test]
    async fn accept_sticks_for_the_turn() {
        let gate = fresh_gate();
        let publish =
            |_id: String| Box::pin(async move {}) as futures_util::future::BoxFuture<'static, ()>;
        let request = gate.request_task("t1", "turn1", false, publish);
        tokio::pin!(request);
        // Let the prompt publish, then answer it.
        tokio::select! {
            _ = &mut request => panic!("prompt resolved before any answer"),
            _ = tokio::time::sleep(std::time::Duration::from_millis(60)) => {}
        }
        let request_id = gate
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .next()
            .cloned()
            .unwrap();
        assert!(gate.respond("t1", &request_id, "accept"));
        let outcome = request.await;
        assert_eq!(outcome, Ok(Outcome::Accept));
        // Same turn, decided without prompting again.
        let outcome2 = gate
            .request_task("t1", "turn1", false, |_id| {
                Box::pin(async move {}) as futures_util::future::BoxFuture<'static, ()>
            })
            .await;
        assert_eq!(outcome2, Ok(Outcome::Accept));
    }

    #[tokio::test]
    async fn session_wide_acceptance_degrades_to_decline() {
        let gate = fresh_gate();
        let publish =
            |_id: String| Box::pin(async move {}) as futures_util::future::BoxFuture<'static, ()>;
        let request = gate.request_task("t2", "turn1", false, publish);
        tokio::pin!(request);
        tokio::select! {
            _ = &mut request => panic!("prompt resolved before any answer"),
            _ = tokio::time::sleep(std::time::Duration::from_millis(60)) => {}
        }
        let request_id = gate
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .next()
            .cloned()
            .unwrap();
        assert!(gate.respond("t2", &request_id, "acceptForSession"));
        assert_eq!(request.await, Ok(Outcome::Decline));
    }

    #[test]
    fn revoke_clears_grants_but_not_declines() {
        let gate = fresh_gate();
        gate.tasks.lock().unwrap_or_else(|e| e.into_inner()).insert(
            "t3".to_string(),
            TaskApproval {
                id: 1,
                turn_id: "turn1".to_string(),
                granted: Some(true),
                pending: None,
            },
        );
        gate.tasks.lock().unwrap_or_else(|e| e.into_inner()).insert(
            "t4".to_string(),
            TaskApproval {
                id: 2,
                turn_id: "turn1".to_string(),
                granted: Some(false),
                pending: None,
            },
        );
        gate.revoke_task_grants();
        assert_eq!(
            gate.tasks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get("t3")
                .unwrap()
                .granted,
            None
        );
        assert_eq!(
            gate.tasks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get("t4")
                .unwrap()
                .granted,
            Some(false)
        );
    }

    #[tokio::test]
    async fn stop_racing_accept_cannot_retain_consent() {
        let gate = fresh_gate();
        let outcome = gate
            .request_task("a", "turn", false, |id| {
                assert!(gate.respond("a", &id, "accept"));
                gate.cancel_thread("a", None);
                Box::pin(async move {}) as futures_util::future::BoxFuture<'static, ()>
            })
            .await;
        assert_eq!(outcome, Ok(Outcome::Cancel));
        assert!(!gate.has_foreground_grant("a", "turn"));
    }

    #[tokio::test]
    async fn per_thread_cap_is_retryable_and_other_threads_prompt() {
        let gate = Arc::new(fresh_gate());
        let mut tasks = Vec::new();
        for _ in 0..COMPUTER_APPROVAL_QUEUE_THREAD_LIMIT {
            let gate = Arc::clone(&gate);
            tasks.push(tokio::spawn(async move {
                gate.request("busy", Some("turn"), pending_publish())
                    .await
            }));
        }
        for _ in 0..100 {
            if gate
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len()
                == COMPUTER_APPROVAL_QUEUE_THREAD_LIMIT
            {
                break;
            }
            tokio::task::yield_now().await;
        }
        let refused = gate
            .request("busy", Some("turn"), pending_publish())
            .await;
        assert_eq!(
            refused,
            Err(GateError::QueueFull(QueueScope::Thread))
        );
        assert_eq!(
            GateError::QueueFull(QueueScope::Thread).message(),
            "Too many computer approvals are waiting for this chat; try again once an earlier prompt settles."
        );
        let other_gate = Arc::clone(&gate);
        let other = gate
            .request("other", Some("turn"), move |id| {
                let gate = Arc::clone(&other_gate);
                Box::pin(async move {
                    let _ = gate.respond("other", &id, "accept");
                }) as futures_util::future::BoxFuture<'static, ()>
            })
            .await;
        assert_eq!(other, Ok(Outcome::Accept));
        gate.cancel_thread("busy", None);
        for task in tasks {
            let _ = task.await;
        }
    }

    #[tokio::test]
    async fn clipboard_consent_is_per_call_not_the_task_grant() {
        let gate = fresh_gate();
        let task = gate
            .request_task("a", "turn-1", false, |id| {
                assert!(gate.respond("a", &id, "decline"));
                Box::pin(async move {}) as futures_util::future::BoxFuture<'static, ()>
            })
            .await;
        assert_eq!(task, Ok(Outcome::Decline));
        // A task decline does not suppress the clipboard prompt.
        let clipboard = gate
            .request("a", Some("turn-1"), |id| {
                assert!(gate.respond("a", &id, "accept"));
                Box::pin(async move {}) as futures_util::future::BoxFuture<'static, ()>
            })
            .await;
        assert_eq!(clipboard, Ok(Outcome::Accept));
        // And the task remains declined without another prompt.
        let task_again = gate
            .request_task("a", "turn-1", false, |_id| {
                Box::pin(async move {}) as futures_util::future::BoxFuture<'static, ()>
            })
            .await;
        assert_eq!(task_again, Ok(Outcome::Decline));
    }

    #[tokio::test]
    async fn cancel_releases_consent_whose_publish_never_resolves() {
        let gate = fresh_gate();
        let request = gate.request("stuck", Some("turn"), pending_publish());
        tokio::pin!(request);
        tokio::select! {
            _ = &mut request => panic!("resolved before cancellation"),
            _ = tokio::time::sleep(std::time::Duration::from_millis(20)) => {}
        }
        gate.cancel_thread("stuck", None);
        assert_eq!(request.await, Ok(Outcome::Cancel));
        // The slot was released: the thread can prompt again.
        let next = gate
            .request("stuck", Some("turn"), |_id| {
                Box::pin(async move {}) as futures_util::future::BoxFuture<'static, ()>
            });
        tokio::pin!(next);
        tokio::select! {
            _ = &mut next => panic!("resolved before cancellation"),
            _ = tokio::time::sleep(std::time::Duration::from_millis(20)) => {}
        }
        gate.cancel_thread("stuck", None);
        assert_eq!(next.await, Ok(Outcome::Cancel));
    }
}
