//! Session-scoped suggestions for the active chat. Only an empty, idle
//! composer can start or accept a request.
use crate::state::{MessageId, ShellState, turn_active};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq, Eq)]
struct Key {
    thread: String,
    instance: String,
    turn: String,
}

fn instance(selection: &Value) -> Option<&str> {
    selection["instanceId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| selection["provider"].as_str())
}

fn target(thread: &Value) -> Option<Key> {
    let turn = &thread["latestTurn"];
    let answer = turn["assistantMessageId"].as_str()?;
    let model = &thread["modelSelection"];
    let account = instance(model)?;
    let messages = thread["messages"].as_array()?;
    if turn["state"] != "completed"
        || matches!(
            thread["session"]["status"].as_str(),
            Some("starting" | "running")
        )
        || thread["hasPendingApprovals"] == true
        || thread["hasPendingUserInput"] == true
        || !thread["archivedAt"].is_null()
        || !thread["deletedAt"].is_null()
        || !turn["completedAt"].is_string()
        || !matches!(model["provider"].as_str(), Some("codex" | "claudeAgent" | "droid" | "cursor" | "opencode"))
        || thread["session"]["providerInstanceId"]
            .as_str()
            .is_some_and(|id| id != account)
        || messages.iter().any(|m| {
            m["streaming"] == true
                || (m["startsNewTurn"] == true && m["turnId"].is_null() && m["role"] == "user")
        })
        || !messages
            .iter()
            .any(|m| m["id"] == answer && m["role"] == "assistant")
    {
        return None;
    }
    Some(Key {
        thread: thread["id"].as_str()?.into(),
        instance: account.into(),
        turn: turn["turnId"].as_str()?.into(),
    })
}

struct Request {
    key: Key,
    due: Instant,
    attempt: usize,
    result: Option<Receiver<Value>>,
    // Dropping the sender interrupts the worker when eligibility changes.
    cancel: Option<std::sync::mpsc::Sender<()>>,
}

#[derive(Default)]
pub(crate) struct Predictions {
    target: Option<Key>,
    request: Option<Request>,
    ready: VecDeque<(Key, String)>,
    settled: VecDeque<Key>,
}

impl Predictions {
    pub(crate) fn sync(&mut self, thread: &Value) {
        self.target = target(thread);
        if self
            .request
            .as_ref()
            .is_some_and(|r| Some(&r.key) != self.target.as_ref())
        {
            self.request = None;
        }
    }

    fn settle(&mut self, key: Key) {
        self.ready.retain(|(id, _)| id != &key);
        self.settled.push_back(key);
        if self.settled.len() > 256 {
            self.settled.pop_front();
        }
    }
}

fn eligible(s: &ShellState) -> Option<&Key> {
    let key = s.predictions.target.as_ref()?;
    if s.selected_thread.as_ref() != Some(&key.thread)
        || s.surface != "chat"
        || s.settings_toggles.get("chats-suggestions") == Some(&false)
        || s.working
        || s.voice.is_some()
        || !s.prompt.text.is_empty()
        || s.prompt.is_composing()
        || !s.attachments.is_empty()
        || s.picker_open
        || s.runtime_menu_open
        || s.extras_menu_open
        || s.effort_bars_ladder_open
        || s.interactions.visible(s)
        || crate::design_canvas::chrome::chat_active(s)
        || crate::composer::active_composer_menu(s).is_some()
        || s.messages
            .iter()
            .any(|m| matches!(m.id, MessageId::Pending(_)))
    {
        return None;
    }
    let thread = s.threads.iter().find(|t| t.id == key.thread)?;
    if thread.has_pending_approval
        || thread.has_pending_user_input
        || thread.has_claude_cache_review
        || thread.has_usage_limit_recovery
        || !thread.parent_thread_id.is_empty()
        || !thread.sidechat_source_thread_id.is_empty()
        || !thread.archived_at.is_empty()
        || !thread.deleted_at.is_empty()
        || turn_active(&thread.turn_status)
        || turn_active(&thread.session_status)
        || instance(&thread.model_selection) != Some(key.instance.as_str())
    {
        return None;
    }
    Some(key)
}

pub(crate) fn visible(s: &ShellState) -> Option<&str> {
    let key = eligible(s)?;
    s.predictions
        .ready
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, text)| text.as_str())
}

pub(crate) fn accept(s: &mut ShellState, ev: &rune::KeyEvent) -> bool {
    if ev.key != rune::Key::Tab
        || ev.mods.shift
        || ev.mods.cmd
        || ev.mods.ctrl
        || ev.mods.alt
        || ev.mods.logo
    {
        return false;
    }
    insert(s)
}

pub(crate) fn insert(s: &mut ShellState) -> bool {
    let Some(text) = visible(s).map(str::to_owned) else {
        return false;
    };
    if let Some(key) = s.predictions.target.clone() {
        s.predictions.settle(key);
    }
    s.prompt.insert(&text);
    true
}

fn fetch(key: Key, cancel: Receiver<()>) -> Receiver<Value> {
    let (send, result) = channel();
    std::thread::spawn(move || {
        let Some(client) = crate::commands::shared_client() else {
            return;
        };
        let payload = json!({"threadId":key.thread,"expectedTurnId":key.turn,"expectedInstanceId":key.instance});
        let Some((id, rx)) = client.request("server.generateComposerPrediction", payload) else {
            return;
        };
        let deadline = Instant::now() + Duration::from_secs(22);
        while Instant::now() < deadline && cancel.try_recv() == Err(TryRecvError::Empty) {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(msg) if msg["_tag"] == "Exit" => {
                    let _ = send.send(msg["exit"]["value"].clone());
                    break;
                }
                Ok(_) | Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(_) => break,
            }
        }
        client.interrupt_stream(&id);
    });
    result
}

fn retry_delay(outcome: &str, attempt: usize) -> Option<u64> {
    if outcome == "none" || (outcome != "unavailable" && attempt >= 2) {
        return None;
    }
    [2, 5, 15].get(attempt.checked_sub(1)?).copied()
}

pub(crate) fn poll(s: &mut ShellState, tx: &mut rune::Tx) -> bool {
    let Some(key) = eligible(s) else {
        s.predictions.request = None;
        return false;
    };
    if s.predictions.settled.contains(key) || visible(s).is_some() {
        return false;
    }
    let now = Instant::now();
    let mut request = match s.predictions.request.as_ref() {
        Some(r) if r.key == *key => s.predictions.request.take().unwrap(),
        _ => Request {
            key: key.clone(),
            due: now + Duration::from_secs(1),
            attempt: 0,
            result: None,
            cancel: None,
        },
    };
    if now >= request.due {
        if request.result.is_none() {
            let (cancel, receiver) = channel();
            request.cancel = Some(cancel);
            request.result = Some(fetch(request.key.clone(), receiver));
            request.attempt += 1;
        }
        let response = match request.result.as_ref().unwrap().try_recv() {
            Ok(response) => Some(response),
            Err(TryRecvError::Disconnected) => Some(Value::Null),
            Err(TryRecvError::Empty) => None,
        };
        if let Some(response) = response {
            if let Some(text) = response["suggestion"].as_str().filter(|t| !t.is_empty()) {
                s.predictions
                    .ready
                    .push_back((request.key.clone(), text.to_string()));
                if s.predictions.ready.len() > 64 {
                    s.predictions.ready.pop_front();
                }
                return true;
            }
            let outcome = response["outcome"].as_str().unwrap_or_default();
            let Some(delay) = retry_delay(outcome, request.attempt) else {
                s.predictions.settle(request.key.clone());
                return false;
            };
            request.due = now + Duration::from_secs(delay);
            request.result = None;
        }
    }
    tx.wake_after(if request.result.is_some() {
        Duration::from_millis(50)
    } else {
        request.due.saturating_duration_since(now)
    });
    s.predictions.request = Some(request);
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detail() -> Value {
        json!({"id":"a","modelSelection":{"provider":"codex","instanceId":"work"},
            "messages":[{"role":"assistant","id":"answer"}],
            "latestTurn":{"state":"completed","completedAt":"now","turnId":"one","assistantMessageId":"answer"}})
    }

    #[test]
    fn changing_instance_or_turn_drops_pending_requests() {
        let mut detail = detail();
        let mut predictions = Predictions::default();
        predictions.sync(&detail);
        let (cancel, rx) = channel();
        predictions.request = Some(Request {
            key: predictions.target.clone().unwrap(),
            due: Instant::now(),
            attempt: 1,
            result: None,
            cancel: Some(cancel),
        });
        detail["latestTurn"]["turnId"] = json!("two");
        predictions.sync(&detail);
        assert_eq!(rx.try_recv(), Err(TryRecvError::Disconnected));
        assert_eq!(predictions.target.unwrap().turn, "two");
        detail["session"] = json!({"providerInstanceId":"different"});
        assert!(target(&detail).is_none());
        detail["session"] = json!({"providerInstanceId":"work"});
        detail["messages"][0]["streaming"] = json!(true);
        assert!(target(&detail).is_none());
    }

    #[test]
    fn clicking_the_suggestion_text_focuses_the_editor() {
        let detail = detail();
        let mut state = ShellState::default();
        state.tour_step = -1;
        state.onboarding_step = -1;
        state.surface = "chat".into();
        state.selected_thread = Some("a".into());
        state.threads = vec![crate::state::ThreadRow {
            id: "a".into(),
            model_selection: detail["modelSelection"].clone(),
            ..Default::default()
        }];
        state.predictions.sync(&detail);
        state
            .predictions
            .ready
            .push_back((target(&detail).unwrap(), "Run the checks".into()));
        let mut rt = rune::Runtime::new(
            state,
            crate::view,
            (1200.0, 800.0),
            rune::Env::new(true, 1.0),
        );
        rt.frame(0.0);
        assert!(rt.presented("prediction-tab").is_some());
        let [x, y, width, height] = rt.presented("prompt").unwrap().0;
        rt.pointer_down(x + width / 2., y + height / 2.);
        rt.pointer_up(x + width / 2., y + height / 2.);
        rt.frame(0.016);
        assert_eq!(rt.presented_focus_key(), Some("prompt"));
        assert!(rt.state.prompt.text.is_empty());
    }

    #[test]
    fn only_plain_tab_in_an_empty_idle_composer_accepts_once() {
        let detail = detail();
        let mut state = ShellState::default();
        state.surface = "chat".into();
        state.selected_thread = Some("a".into());
        state.threads = vec![crate::state::ThreadRow {
            id: "a".into(),
            model_selection: detail["modelSelection"].clone(),
            ..Default::default()
        }];
        state.predictions.sync(&detail);
        state
            .predictions
            .ready
            .push_back((target(&detail).unwrap(), "Check the build".into()));
        let tab = |mods| rune::KeyEvent {
            key: rune::Key::Tab,
            mods,
        };
        assert_eq!(visible(&state), Some("Check the build"));
        for mods in [
            rune::Mods {
                shift: true,
                ..Default::default()
            },
            rune::Mods {
                cmd: true,
                ..Default::default()
            },
            rune::Mods {
                alt: true,
                ..Default::default()
            },
            rune::Mods {
                ctrl: true,
                ..Default::default()
            },
            rune::Mods {
                logo: true,
                ..Default::default()
            },
        ] {
            assert!(!accept(&mut state, &tab(mods)));
        }
        let plain = tab(Default::default());
        state
            .prompt
            .ime(&rune::Ime::Preedit("あ".into(), None, vec![]));
        assert!(!accept(&mut state, &plain));
        state.prompt.cancel_composition();
        state.attachments.push("notes".into());
        assert!(!accept(&mut state, &plain));
        state.attachments.clear();
        state.threads[0].has_pending_approval = true;
        assert!(!accept(&mut state, &plain));
        state.threads[0].has_pending_approval = false;
        assert!(accept(&mut state, &plain));
        assert_eq!(state.prompt.text, "Check the build");
        state.prompt = Default::default();
        assert!(visible(&state).is_none());
        assert!(
            state
                .predictions
                .settled
                .contains(&target(&detail).unwrap())
        );
    }

    #[test]
    fn unavailable_context_and_failed_generation_have_different_retry_limits() {
        assert_eq!(
            (1..=4)
                .map(|n| retry_delay("unavailable", n))
                .collect::<Vec<_>>(),
            [Some(2), Some(5), Some(15), None]
        );
        assert_eq!(retry_delay("none", 1), None);
        assert_eq!(retry_delay("generation-unavailable", 1), Some(2));
        assert_eq!(retry_delay("generation-unavailable", 2), None);
    }
}
