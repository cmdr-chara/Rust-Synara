use super::*;
use crate::state::ThreadRow;

fn thread(id: &str) -> ThreadRow {
    ThreadRow {
        id: id.into(),
        title: id.into(),
        ..Default::default()
    }
}

#[test]
fn rows_prioritize_requests_and_count_all_unseen_results() {
    let mut s = ShellState::default();
    s.threads = vec![
        ThreadRow {
            completed_ms: Some(1),
            ..thread("finished")
        },
        ThreadRow {
            reminder_ms: Some(2),
            ..thread("reminder")
        },
        ThreadRow {
            has_pending_approval: true,
            archived_at: "yesterday".into(),
            ..thread("archive")
        },
        ThreadRow {
            has_pending_approval: true,
            parent_thread_id: "first".into(),
            ..thread("child")
        },
        ThreadRow {
            has_pending_user_input: true,
            snoozed_until: Some(chrono::Local::now()),
            ..thread("later")
        },
        ThreadRow {
            has_pending_approval: true,
            session_status: "error".into(),
            completed_ms: Some(3),
            turn_status: "error".into(),
            ..thread("failed")
        },
        ThreadRow {
            has_actionable_proposed_plan: true,
            interaction_mode: "plan".into(),
            completed_ms: Some(2),
            ..thread("plan")
        },
        ThreadRow {
            has_actionable_proposed_plan: true,
            session_status: "running".into(),
            turn_status: "running".into(),
            ..thread("busy")
        },
        ThreadRow {
            has_pending_user_input: true,
            ..thread("input")
        },
        ThreadRow {
            has_pending_approval: true,
            ..thread("approval")
        },
    ];
    let panel = projection::snapshot(&s);
    assert_eq!(panel["lead"], "needs-you");
    assert_eq!(panel["count"], 3);
    assert_eq!(panel["working"], 1);
    assert_eq!(panel["failed"], 1);
    assert_eq!(panel["done"], 2);
    let rows: Vec<_> = panel["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["threadId"].as_str().unwrap())
        .collect();
    assert_eq!(rows, ["approval", "input", "plan", "busy"]);
    s.thread_visits.insert("reminder".into(), 2);
    assert_eq!(projection::snapshot(&s)["done"], 1);
}

#[test]
fn rendered_chat_keeps_recent_messages_and_tool_details_within_desktop_limits() {
    let messages = (0..130)
        .map(|index| json!({"role":"user","text":format!("line {index}")}))
        .collect::<Vec<_>>();
    let mut detail = json!({"thread":{"messages": messages}});
    let s = ShellState::default();
    let t = thread("first");
    let render = |v: &Value| projection::Chat::from_detail(&s, &t, v, None);
    let panel = render(&detail).render();
    assert_eq!(panel["items"].as_array().unwrap().len(), 120);
    assert_eq!(panel["items"][0]["text"], "line 10");
    assert_eq!(panel["items"][119]["text"], "line 129");
    detail["thread"]["messages"] = json!(vec![json!({"text":"𐐷".repeat(2500)}); 20]);
    let panel = render(&detail).render();
    assert_eq!(panel["items"].as_array().unwrap().len(), 12);
    let message = panel["items"][0]["text"].as_str().unwrap();
    assert!(message.ends_with('…'));
    assert!(message.encode_utf16().count() <= 4000);
    assert_eq!(label("  one\n  two ", 7), "one two");
    assert_eq!(chat_text("one\ntwo", 6), "one\nt…");
    let mut chat = render(&json!({"thread":{"activities":[{
        "kind":"command_execution","payload":{
            "toolCallId":"one","toolName":"Shell","input":{"command":"echo hello"},
            "detail":"a".repeat(9000),"status":"completed"
        }
    }]}}));
    assert_eq!(chat.render()["items"][0]["open"], false);
    chat.toggle("tool-one", true);
    let open = chat.render();
    assert_eq!(open["items"][0]["open"], true);
    assert_eq!(open["items"][1]["kind"], "detail");
    let body = open["items"][1]["text"].as_str().unwrap();
    assert!(body.starts_with("echo hello\n"));
    assert_eq!(body.encode_utf16().count(), 8000);
    chat.toggle("tool-one", false);
    assert_eq!(chat.render()["items"].as_array().unwrap().len(), 1);
}

#[test]
fn approval_token_cannot_cross_threads_or_lifecycle_generations() {
    let mut interactions = Interactions::default();
    let request = |generation: &str| {
        json!({
            "id":"one",
            "pendingInteractions":[{"status":"pending","requestId":"r","interactionKind":"approval","lifecycleGeneration":generation}],
            "activities":[{"kind":"approval.requested","payload":{"requestId":"r","lifecycleGeneration":generation}}]
        })
    };
    interactions.sync(&request("a"));
    let token = interactions.island_card().unwrap()["requestId"].clone();
    let mut event = json!({"threadId":"two","requestId":token,"decision":"accept"});
    assert!(interactions.island_response(&event).is_none());
    event["threadId"] = json!("one");
    interactions.sync(&request("b"));
    assert!(interactions.island_response(&event).is_none());
    event["requestId"] = interactions.island_card().unwrap()["requestId"].clone();
    assert_eq!(
        interactions.island_response(&event).unwrap()["lifecycleGeneration"],
        "b"
    );
    assert!(interactions.island_response(&event).is_none());
}

#[test]
fn billing_requires_granted_access_on_the_signed_in_account() {
    let mut s = ShellState::default();
    assert!(entitled(&s, false));
    assert!(!entitled(&s, true));
    s.account_state = "signed-in".into();
    assert!(!entitled(&s, true));
    s.billing_access = "granted".into();
    assert!(entitled(&s, true));
    s.account_state = "signed-out".into();
    assert!(!entitled(&s, true));
}
