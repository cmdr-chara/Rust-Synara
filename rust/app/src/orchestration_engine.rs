// Orchestration engine: native orchestration.dispatchCommand.
//
// Intercepted only when SYNARA_NO_UPSTREAM is set: in that mode the front door
// owns state.sqlite directly (the original server is not started, so there is
// no EXCLUSIVE lock), and commands are decided, appended to
// orchestration_events, receipted and projected in one transaction.
// Without the flag every command keeps relaying to the original server.

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};

use crate::todo::{WsErr, iso_from_ms, iso_now_ms, state_dir};

#[cfg(test)]
mod test_state;
#[cfg(test)]
pub(crate) use test_state::TestState;

mod claude_binding;
use claude_binding::incompatible_continuation_message;
pub(crate) use claude_binding::{
    ClaudeRuntimeBinding, record_claude_session_cursor, synchronize_claude_launch_binding,
};

mod claude_cache;
use claude_cache::{
    assess_claude_cache, cache_reviewed_interrupted_turn, claude_cache_followup,
    claude_cache_observation_for_thread, claude_cache_set, discard_claude_cache_held_intent,
};
pub use claude_cache::recover_claude_cache_reviews;

mod pending_interactions;
use pending_interactions::{
    PendingResponseClaimOutcome, claim_pending_interaction_response,
    settle_pending_interaction_from_activity, settle_pending_interactions_for_ended_turn,
};
pub(crate) use pending_interactions::{
    current_provider_lifecycle_generation, journal_claimed_interaction_response_failure,
    journal_pending_interaction_response_failure, project_pending_interaction_activity,
    provider_session_exited, provider_session_started, write_claimed_interaction_response,
};

mod projection_repair;
#[cfg(test)]
use projection_repair::replay_projection_event_with_command;
use projection_repair::{
    repair_state, replay_projection_event, replay_session_projection,
};

mod projects;
use projects::{
    is_legacy_home_row, normalize_dispatch_command, prepare_workspace_root_after_dispatch,
    project_delete, project_event, project_meta_update, root_within, thread_has_in_flight,
    thread_has_revert_in_progress,
};
pub(crate) use projects::{normalize_root_pub, project_create};

mod pull_requests;
#[cfg(unix)]
pub(crate) use pull_requests::{pr_is_visible, resolve_current_pr_link};
use pull_requests::pull_request_command;

mod spaces;
use spaces::{
    space_create, space_delete, space_meta_update, space_projects_assign, space_reorder,
};

mod startup_recovery;
use startup_recovery::plan_stale_pending_request_activity_command;
#[cfg(test)]
use startup_recovery::recover_orphaned_turns_at;
pub use startup_recovery::recover_orphaned_turns;

mod commands;
use commands::{
    claim_attachments_for_accepted_command, command_receipt_verdict, command_receipt_verdict_on,
    insert_invariant_rejected_receipt, normalize_command_attachments,
    reject_attachment_invariant_with_receipt, require_command_id, validate_attachment_claim_available,
};
#[cfg(test)]
use commands::ORCHESTRATION_COMMAND_FINGERPRINT_VERSION;
pub(crate) use commands::fingerprint_orchestration_command;

mod lineage;
use lineage::lineage_create;

mod messages;
#[cfg(test)]
use messages::{decode_json_string, load_message_text};
use messages::{
    assistant_message_event, messages_import,
    persisted_event_sequence, project_message_sent, settle_orphaned_streaming_messages,
};

mod quit_resume;
use quit_resume::prepare_quit_resume;
pub use quit_resume::{claim_resume_record, consume_quit_resume_record};

mod retention;
pub use retention::{archive_inactive_threads, fire_due_thread_snoozes, purge_deleted_threads};

mod rollback;
mod rollback_context;
#[cfg(test)]
use rollback::collect_retained_managed_attachment_ids;
use rollback::{
    apply_conversation_rollback_projection, checkpoint_revert,
    conversation_rollback, conversation_rollback_complete,
};

mod runtime_events;
pub(crate) use runtime_events::append_provider_runtime_event_ordered;
pub use runtime_events::persist_runtime_event;

mod sessions;
use sessions::{
    auto_runtime_issue, goal_continue, message_edit_resend, require_sidechat_live, session_row,
    session_set, session_set_recovery_on, session_stop, sidechat_expired,
    thread_model_selection,
};

mod thread_import;
use thread_import::import_thread;
pub(crate) use thread_import::copy_project_history;

mod titles;
pub(crate) use titles::regenerate_thread_title;

mod usage_limits;
use usage_limits::{
    dispatch_usage_limit_admission, latest_turn, plan_usage_limit_stop_fence,
    turn_interrupt_usage_limit_recovery, usage_limit_dispatch, usage_limit_dispatch_with_conn,
    usage_limit_recovery_binding_key, usage_limit_workspace_scope,
};
#[cfg(test)]
use usage_limits::{
    UsageLimitInterruptPlan, plan_usage_limit_interrupt, usage_limit_interrupt_requested_event,
};
pub(crate) use usage_limits::{
    dispatch_usage_limit_detection, provider_turn_ended, usage_limit_provider_turn_started,
};
pub use usage_limits::fire_due_usage_limit_recoveries;

fn err(message: impl Into<String>) -> WsErr {
    WsErr(message.into(), None)
}

pub(crate) const PERSISTED_EVENT_SCHEMA_VERSION_KEY: &str = "persistedEventSchemaVersion";
pub(crate) const CURRENT_PERSISTED_EVENT_SCHEMA_VERSION: i64 = 1;

/// Durable rows carry the schema version in metadata exactly like upstream;
/// the key is storage-only and is stripped again before events hit the wire.
pub(crate) fn persisted_metadata_json(metadata: Option<&Value>) -> String {
    let mut object = metadata
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    object.insert(
        PERSISTED_EVENT_SCHEMA_VERSION_KEY.to_string(),
        json!(CURRENT_PERSISTED_EVENT_SCHEMA_VERSION),
    );
    Value::Object(object).to_string()
}

pub(crate) fn wire_metadata_json(metadata_json: &str) -> Value {
    let mut metadata = serde_json::from_str::<Value>(metadata_json).unwrap_or(json!({}));
    if let Some(object) = metadata.as_object_mut() {
        object.remove(PERSISTED_EVENT_SCHEMA_VERSION_KEY);
    }
    metadata
}

#[cfg(test)]
mod persisted_metadata_tests {
    use super::*;

    #[test]
    fn persisted_metadata_merges_schema_version_and_wire_strips_it() {
        let source = json!({"providerTurnId":"turn-1"});
        let stored = persisted_metadata_json(Some(&source));
        let stored_value: Value = serde_json::from_str(&stored).unwrap();
        assert_eq!(
            stored_value.get(PERSISTED_EVENT_SCHEMA_VERSION_KEY),
            Some(&json!(CURRENT_PERSISTED_EVENT_SCHEMA_VERSION))
        );
        assert_eq!(wire_metadata_json(&stored), source);
    }

    #[test]
    fn v0_upcast_normalizes_legacy_thread_model_selection() {
        let payload = json!({
            "threadId":"thread-1",
            "provider":"gemini",
            "model":"gemini-3-flash-preview (High)",
            "modelOptions":{"gemini":{"temperature":0.2}}
        });
        let upcasted = payload_after_persisted_upcast("thread.created", &payload, "{}");
        assert_eq!(
            upcasted
                .get("modelSelection")
                .and_then(|v| v.get("provider")),
            Some(&json!("antigravity"))
        );
        assert_eq!(
            upcasted.get("modelSelection").and_then(|v| v.get("model")),
            Some(&json!("gemini-3-flash-preview"))
        );
        assert_eq!(
            upcasted
                .get("modelSelection")
                .and_then(|v| v.get("options"))
                .and_then(|v| v.get("reasoningEffort")),
            Some(&json!("high"))
        );
        assert!(upcasted.get("provider").is_none());
        assert!(upcasted.get("model").is_none());
        assert!(upcasted.get("modelOptions").is_none());
    }

    #[test]
    fn v1_rows_do_not_pass_through_v0_upcaster() {
        let payload = json!({"threadId":"thread-1"});
        let metadata = json!({PERSISTED_EVENT_SCHEMA_VERSION_KEY: 1}).to_string();
        assert_eq!(
            payload_after_persisted_upcast("thread.created", &payload, &metadata),
            payload
        );
    }

    #[test]
    fn commit_events_persists_schema_version_metadata() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE orchestration_events (
                event_id TEXT, aggregate_kind TEXT, stream_id TEXT, stream_version INTEGER,
                event_type TEXT, occurred_at TEXT, command_id TEXT, causation_event_id TEXT,
                correlation_id TEXT, actor_kind TEXT, payload_json TEXT, metadata_json TEXT
            );
            CREATE TABLE orchestration_command_receipts (
                command_id TEXT, aggregate_kind TEXT, aggregate_id TEXT, accepted_at TEXT,
                result_sequence INTEGER, status TEXT, error TEXT,
                fingerprint_version INTEGER, command_fingerprint TEXT
            );
            CREATE TABLE projection_state (
                projector TEXT PRIMARY KEY, last_applied_sequence INTEGER, updated_at TEXT
            );",
        )
        .unwrap();
        let event = out_event(
            "thread.session-set",
            "thread-1",
            "2026-01-01T00:00:00.000Z",
            json!({"threadId":"thread-1"}),
        );
        let command = json!({
            "type": "thread.session.set",
            "commandId": "command-1",
            "threadId": "thread-1"
        });
        commit_events(&conn, &[event], command.as_object().unwrap()).unwrap();
        for projector in crate::orchestration_snapshot::REQUIRED_SNAPSHOT_PROJECTORS {
            let cursor: i64 = conn
                .query_row(
                    "SELECT last_applied_sequence FROM projection_state WHERE projector = ?1",
                    params![*projector],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(cursor, 1, "projector {projector} must share the dispatch fence");
        }
        let receipt: (i64, String) = conn
            .query_row(
                "SELECT fingerprint_version, command_fingerprint FROM orchestration_command_receipts",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(receipt.0, ORCHESTRATION_COMMAND_FINGERPRINT_VERSION);
        assert_eq!(receipt.1.len(), 64);
        let metadata: String = conn
            .query_row(
                "SELECT metadata_json FROM orchestration_events",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let metadata: Value = serde_json::from_str(&metadata).unwrap();
        assert_eq!(
            metadata.get(PERSISTED_EVENT_SCHEMA_VERSION_KEY),
            Some(&json!(CURRENT_PERSISTED_EVENT_SCHEMA_VERSION))
        );
    }

    #[test]
    fn legacy_snapshot_cursor_repair_seeds_missing_shell_summary_cursor() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE projection_state (
                projector TEXT PRIMARY KEY, last_applied_sequence INTEGER, updated_at TEXT
            );",
        )
        .unwrap();
        // Fresh state stays empty so snapshotSequence legitimately reads 0.
        repair_legacy_snapshot_cursor_rows(&conn);
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM projection_state", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0);

        // Legacy native state stamped only projection.hot: repair seeds the
        // shell summary cursor at the same applied fence and timestamp.
        conn.execute(
            "INSERT INTO projection_state (projector, last_applied_sequence, updated_at) \
             VALUES ('projection.hot', 12, '2026-01-01T00:00:00.000Z')",
            [],
        )
        .unwrap();
        repair_legacy_snapshot_cursor_rows(&conn);
        let repaired: (i64, String) = conn
            .query_row(
                "SELECT last_applied_sequence, updated_at FROM projection_state \
                 WHERE projector = 'projection.thread-shell-summaries'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(repaired, (12, "2026-01-01T00:00:00.000Z".to_string()));

        // A present shell cursor is never overwritten by startup repair.
        conn.execute(
            "UPDATE projection_state SET last_applied_sequence = 4 \
             WHERE projector = 'projection.thread-shell-summaries'",
            [],
        )
        .unwrap();
        repair_legacy_snapshot_cursor_rows(&conn);
        let preserved: i64 = conn
            .query_row(
                "SELECT last_applied_sequence FROM projection_state \
                 WHERE projector = 'projection.thread-shell-summaries'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(preserved, 4);

        // Upstream bootstrap also self-heals a non-empty metadata-only table:
        // hot starts at zero instead of making the snapshot fence underivable.
        conn.execute_batch("DELETE FROM projection_state").unwrap();
        conn.execute(
            "INSERT INTO projection_state (projector, last_applied_sequence, updated_at) \
             VALUES ('shell.provider-events', 22, '2026-01-01T00:00:01.000Z')",
            [],
        )
        .unwrap();
        repair_legacy_snapshot_cursor_rows(&conn);
        let hot_zero: i64 = conn
            .query_row(
                "SELECT last_applied_sequence FROM projection_state WHERE projector = 'projection.hot'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let shell_zero: i64 = conn
            .query_row(
                "SELECT last_applied_sequence FROM projection_state \
                 WHERE projector = 'projection.thread-shell-summaries'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!((hot_zero, shell_zero), (0, 0));
    }

    #[test]
    fn devin_default_is_swe_21_max() {
        assert_eq!(
            default_model_selection_for_provider("devin"),
            json!({
                "provider": "devin",
                "instanceId": "devin",
                "model": "swe-2-1",
                "options": {"reasoningEffort": "max"},
            })
        );
    }

    #[test]
    fn provider_default_fills_only_missing_model() {
        let filled = model_selection_with_provider_default(&json!({"provider":"devin"}));
        assert_eq!(filled.get("model"), Some(&json!("swe-2-1")));
        assert_eq!(
            filled.pointer("/options/reasoningEffort"),
            Some(&json!("max"))
        );

        let explicit =
            model_selection_with_provider_default(&json!({"provider":"devin","model":"swe-1-7"}));
        assert_eq!(explicit.get("model"), Some(&json!("swe-1-7")));
        assert!(explicit.get("options").is_none());
    }
}

/// Operator-pinned model defaults by provider. Devin uses SWE 2.1 at Max
/// reasoning effort; Codex and Claude use the current CLI-backed defaults.
pub(crate) fn default_model_selection_for_provider(provider: &str) -> Value {
    match provider {
        "claudeAgent" => {
            json!({"provider": "claudeAgent", "instanceId": "claudeAgent", "model": "claude-opus-5-5"})
        }
        "devin" => json!({
            "provider": "devin",
            "instanceId": "devin",
            "model": "swe-2-1",
            "options": {"reasoningEffort": "max"},
        }),
        _ => json!({"provider": "codex", "instanceId": "codex", "model": "gpt-6.2-sol"}),
    }
}

pub(crate) fn model_selection_with_provider_default(selection: &Value) -> Value {
    let Some(object) = selection.as_object() else {
        return default_model_selection();
    };
    let provider = object
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("codex");
    let mut merged = selection.clone();
    if let Some(target) = merged.as_object_mut() {
        target
            .entry("provider".to_string())
            .or_insert_with(|| json!(provider));
        target
            .entry("instanceId".to_string())
            .or_insert_with(|| json!(provider));
        let missing_model = target
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .is_empty();
        if missing_model {
            let defaults = default_model_selection_for_provider(provider);
            if let Some(model) = defaults.get("model").cloned() {
                target.insert("model".to_string(), model);
            }
            if let Some(options) = defaults.get("options").cloned() {
                target.insert("options".to_string(), options);
            }
        }
    }
    merged
}

pub(crate) fn default_model_selection() -> Value {
    if crate::provider_cache::provider_cli_installed("codex", "codex") {
        default_model_selection_for_provider("codex")
    } else if crate::provider_cache::provider_cli_installed("claudeAgent", "claude") {
        default_model_selection_for_provider("claudeAgent")
    } else {
        default_model_selection_for_provider("codex")
    }
}

fn trimmed_string(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn upcasted_model_selection(payload: &Map<String, Value>, key: &str) -> Option<(String, Value)> {
    payload.get(key).map(|selection| {
        (
            key.to_string(),
            crate::migrations::model_selection_compat::normalize_persisted_model_selection(
                selection,
            ),
        )
    })
}

/// v0 -> v1 persisted-event payload normalization, mirroring upstream's
/// normalizeLegacyEventRow for the model-selection families. Rows already
/// stamped v1 must not pass through here.
pub(crate) fn upcast_v0_payload(event_type: &str, payload: &Value) -> Value {
    let Some(original) = payload.as_object() else {
        return payload.clone();
    };
    let mut normalized: Option<Map<String, Value>> = None;
    let mut next = |key: String, value: Value| {
        normalized
            .get_or_insert_with(|| original.clone())
            .insert(key, value);
    };

    let project_model_event =
        event_type == "project.created" || event_type == "project.meta-updated";
    let thread_model_event = matches!(
        event_type,
        "thread.created" | "thread.meta-updated" | "thread.turn-start-requested"
    );

    if project_model_event && original.contains_key("defaultModelSelection") {
        if !original
            .get("defaultModelSelection")
            .is_some_and(Value::is_null)
        {
            if let Some((key, value)) = upcasted_model_selection(original, "defaultModelSelection")
            {
                next(key, value);
            }
        }
    }
    if thread_model_event && original.contains_key("modelSelection") {
        if let Some((key, value)) = upcasted_model_selection(original, "modelSelection") {
            next(key, value);
        }
    }

    if project_model_event && !original.contains_key("defaultModelSelection") {
        let next_payload = normalized.get_or_insert_with(|| original.clone());
        let legacy_model = trimmed_string(original.get("defaultModel"));
        next_payload.insert(
            "defaultModelSelection".to_string(),
            legacy_model
                .map(|model| {
                    Value::Object(
                        crate::migrations::model_selection_compat::normalize_legacy_model_selection(
                            original.get("defaultProvider").unwrap_or(&Value::Null),
                            None,
                            model,
                            original.get("defaultModelOptions").unwrap_or(&Value::Null),
                        ),
                    )
                })
                .unwrap_or(Value::Null),
        );
        for key in ["defaultProvider", "defaultModel", "defaultModelOptions"] {
            next_payload.remove(key);
        }
        return Value::Object(next_payload.clone());
    }

    if thread_model_event && !original.contains_key("modelSelection") {
        let next_payload = normalized.get_or_insert_with(|| original.clone());
        let legacy_model =
            trimmed_string(original.get("model")).or(if event_type == "thread.created" {
                Some("gpt-5.5")
            } else {
                None
            });
        if let Some(model) = legacy_model {
            next_payload.insert(
                "modelSelection".to_string(),
                Value::Object(
                    crate::migrations::model_selection_compat::normalize_legacy_model_selection(
                        original.get("provider").unwrap_or(&Value::Null),
                        None,
                        model,
                        original.get("modelOptions").unwrap_or(&Value::Null),
                    ),
                ),
            );
        }
        for key in ["provider", "model", "modelOptions"] {
            next_payload.remove(key);
        }
        return Value::Object(next_payload.clone());
    }

    normalized.map_or_else(|| payload.clone(), Value::Object)
}

pub(crate) fn payload_after_persisted_upcast(
    event_type: &str,
    payload: &Value,
    metadata_json: &str,
) -> Value {
    let legacy = serde_json::from_str::<Value>(metadata_json)
        .ok()
        .and_then(|metadata| {
            metadata.as_object().map(|object| {
                object
                    .get(PERSISTED_EVENT_SCHEMA_VERSION_KEY)
                    .and_then(Value::as_i64)
                    .unwrap_or(0)
                    == 0
            })
        })
        .unwrap_or(false);
    if legacy {
        upcast_v0_payload(event_type, payload)
    } else {
        payload.clone()
    }
}

pub(crate) fn uuid_v4() -> String {
    crate::os_random::uuid_v4()
}

pub fn handles(tag: &str) -> bool {
    matches!(
        tag,
        "orchestration.dispatchCommand"
            | "orchestration.settleTurnDispatch"
            | "orchestration.prepareQuitResume"
            | "orchestration.reconcileProviderDelivery"
            | "orchestration.repairState"
            | "orchestration.regenerateThreadTitle"
            | "orchestration.importThread"
    ) && true
}

#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TestProviderSend {
    pub(crate) provider: String,
    pub(crate) thread_id: String,
    pub(crate) message_id: String,
    pub(crate) text: String,
}

#[cfg(test)]
thread_local! {
    static TEST_PROVIDER_TURNS_SUPPRESSED: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
    static TEST_PROVIDER_SEND_CAPTURE: std::cell::RefCell<Option<Vec<TestProviderSend>>> =
        const { std::cell::RefCell::new(None) };
    static TEST_PROVIDER_SEND_REJECTED: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub(crate) fn set_test_provider_turns_suppressed(suppressed: bool) {
    TEST_PROVIDER_TURNS_SUPPRESSED.with(|slot| slot.set(suppressed));
}

#[cfg(test)]
fn test_provider_turns_suppressed() -> bool {
    TEST_PROVIDER_TURNS_SUPPRESSED.with(|slot| slot.get())
}

#[cfg(not(test))]
fn test_provider_turns_suppressed() -> bool {
    false
}

#[cfg(test)]
pub(crate) fn begin_test_provider_send_capture() {
    TEST_PROVIDER_SEND_CAPTURE.with(|slot| *slot.borrow_mut() = Some(Vec::new()));
    TEST_PROVIDER_SEND_REJECTED.with(|slot| slot.set(false));
}

#[cfg(test)]
pub(crate) fn reset_test_provider_send_capture() {
    TEST_PROVIDER_SEND_CAPTURE.with(|slot| *slot.borrow_mut() = None);
    TEST_PROVIDER_SEND_REJECTED.with(|slot| slot.set(false));
}

#[cfg(test)]
pub(crate) fn take_test_provider_sends() -> Vec<TestProviderSend> {
    TEST_PROVIDER_SEND_CAPTURE.with(|slot| {
        slot.borrow_mut()
            .as_mut()
            .map(std::mem::take)
            .unwrap_or_default()
    })
}

#[cfg(test)]
pub(crate) fn set_test_provider_send_rejected(rejected: bool) {
    TEST_PROVIDER_SEND_REJECTED.with(|slot| slot.set(rejected));
}

#[cfg(test)]
fn test_provider_send_capture_active() -> bool {
    TEST_PROVIDER_SEND_CAPTURE.with(|slot| slot.borrow().is_some())
}

#[cfg(not(test))]
fn test_provider_send_capture_active() -> bool {
    false
}

#[cfg(test)]
fn capture_test_provider_send(
    provider: &str,
    thread_id: &str,
    message_id: &str,
    text: &str,
) -> Option<bool> {
    if !test_provider_send_capture_active() {
        return None;
    }
    let rejected = TEST_PROVIDER_SEND_REJECTED.with(|slot| slot.get());
    TEST_PROVIDER_SEND_CAPTURE.with(|slot| {
        if let Some(sends) = slot.borrow_mut().as_mut() {
            sends.push(TestProviderSend {
                provider: provider.to_string(),
                thread_id: thread_id.to_string(),
                message_id: message_id.to_string(),
                text: text.to_string(),
            });
        }
    });
    Some(!rejected)
}

#[cfg(not(test))]
fn capture_test_provider_send(
    _provider: &str,
    _thread_id: &str,
    _message_id: &str,
    _text: &str,
) -> Option<bool> {
    None
}

pub(crate) fn open_state_rw() -> Result<Connection, WsErr> {
    let db = PathBuf::from(state_dir()).join("state.sqlite");
    Connection::open(&db).map_err(|e| err(format!("could not open state.sqlite: {e}")))
}

/// Mirrors upstream projection bootstrap cursor repair for the required
/// snapshot projectors: a non-empty legacy cursor table with no hot rows gets
/// a zero hot fence, while legacy native state that stamped only
/// `projection.hot` gets `projection.thread-shell-summaries` at the same
/// fence. A fully empty table stays empty because a fresh database reads as
/// sequence zero without cursor rows.
fn repair_legacy_snapshot_cursor_rows(conn: &Connection) {
    let row_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM projection_state", [], |r| r.get(0))
        .unwrap_or(0);
    let hot_exists: i64 = conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM projection_state WHERE projector = 'projection.hot')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if row_count > 0 && hot_exists == 0 {
        let _ = conn.execute(
            "INSERT OR REPLACE INTO projection_state \
             (projector, last_applied_sequence, updated_at) \
             VALUES ('projection.hot', 0, ?1)",
            params![iso_now_ms()],
        );
    }
    let shell_exists: i64 = conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM projection_state \
             WHERE projector = 'projection.thread-shell-summaries')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if shell_exists != 0 {
        return;
    }
    let hot: Option<(i64, String)> = conn
        .query_row(
            "SELECT last_applied_sequence, updated_at FROM projection_state \
             WHERE projector = 'projection.hot'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok();
    let Some((sequence, updated_at)) = hot else {
        return;
    };
    let _ = conn.execute(
        "INSERT OR REPLACE INTO projection_state \
         (projector, last_applied_sequence, updated_at) \
         VALUES ('projection.thread-shell-summaries', ?1, ?2)",
        params![sequence, updated_at],
    );
}

pub fn initialize_snapshot_cursor_rows() {
    if let Ok(conn) = open_state_rw() {
        repair_legacy_snapshot_cursor_rows(&conn);
    }
}

fn s(command: &Map<String, Value>, key: &str) -> Option<String> {
    command.get(key).and_then(Value::as_str).map(str::to_string)
}

fn opt(command: &Map<String, Value>, key: &str) -> Value {
    command.get(key).cloned().unwrap_or(Value::Null)
}

fn is_group_container_kind(kind: &str) -> bool {
    kind == "group" || kind == "studio"
}

/// Dispatch one RPC with an explicit request-scoped managed-attachment
/// principal. Mirrors upstream OrchestrationEngine.dispatch({ attachmentPrincipal })
/// without leaking the identity into persisted commands or events.
pub(crate) fn handle_with_principal(
    tag: &str,
    payload: &Value,
    principal: crate::attachments_http::ManagedAttachmentPrincipal,
) -> Result<Value, WsErr> {
    crate::attachments_http::with_principal(principal, || handle(tag, payload))
}

pub fn handle(tag: &str, payload: &Value) -> Result<Value, WsErr> {
    if tag == "orchestration.prepareQuitResume" {
        return prepare_quit_resume(payload);
    }
    if tag == "orchestration.regenerateThreadTitle" {
        return regenerate_thread_title(payload, None);
    }
    if tag == "orchestration.importThread" {
        return import_thread(payload);
    }
    if tag == "orchestration.repairState" {
        return repair_state();
    }
    if tag == "orchestration.reconcileProviderDelivery" {
        return reconcile_provider_delivery(payload);
    }
    if tag == "orchestration.settleTurnDispatch" {
        let command = payload
            .get("command")
            .and_then(Value::as_object)
            .ok_or_else(|| err("orchestration.settleTurnDispatch expects a command object"))?;
        let normalized_command = normalize_dispatch_command(command)?;
        return settle_turn_dispatch(normalized_command.as_ref().unwrap_or(command));
    }
    let command = payload
        .as_object()
        .ok_or_else(|| err("orchestration.dispatchCommand expects a command object"))?;
    let command_type = command
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| err("orchestration.dispatchCommand payload is missing type"))?;
    let normalized_command = normalize_dispatch_command(command)?;
    let command = normalized_command.as_ref().unwrap_or(command);
    if let Some(replay) = command_receipt_verdict(command)? {
        return Ok(replay);
    }
    let result = match command_type {
        "thread.create" => thread_create(command),
        "thread.handoff.create" => lineage_create(command, true),
        "thread.fork.create" => lineage_create(command, false),
        "thread.archive" => thread_archive(command, true),
        "thread.unarchive" => thread_archive(command, false),
        "thread.delete" => thread_delete(command),
        "thread.runtime-mode.set" => thread_mode_set(command, "runtimeMode", "runtime_mode"),
        "thread.interaction-mode.set" => {
            thread_mode_set(command, "interactionMode", "interaction_mode")
        }
        "thread.meta.update" => thread_meta_update(command),
        "thread.turn.start" => thread_turn_start(command),
        "thread.turn.resume" => thread_turn_resume(command),
        "thread.turn.interrupt" => {
            if let Some(recovery_id) =
                command.get("usageLimitRecoveryId").and_then(Value::as_str)
            {
                // Upstream `decideOrchestrationCommand` intercepts a
                // recovery-scoped Stop before the ordinary interrupt path, so
                // it can cancel exactly the wait the user is looking at.
                turn_interrupt_usage_limit_recovery(command, recovery_id)
            } else {
                let command_id = s(command, "commandId").unwrap_or_default();
                let requested_turn_id = s(command, "turnId");
                let exact_mate_stop =
                    is_exact_mate_delegation_turn_stop(&command_id, requested_turn_id.as_deref());
                if let Some(t) = s(command, "threadId") {
                    let should_cancel = match open_state_rw() {
                        Ok(conn) => {
                            should_cancel_active_turn(&conn, &t, requested_turn_id.as_deref())
                        }
                        Err(_) => !exact_mate_stop && requested_turn_id.is_none(),
                    };
                    if should_cancel {
                        cancel_any_provider_turn(&t);
                    }
                }
                thread_simple(command, "thread.turn-interrupt-requested")
            }
        }
        "thread.task.stop" => thread_simple(command, "thread.task-stop-requested"),
        "thread.task.background" => thread_simple(command, "thread.task-background-requested"),
        "thread.approval.respond" => {
            let result = thread_simple(command, "thread.approval-response-requested")?;
            if let (Some(tid), Some(rid)) = (s(command, "threadId"), s(command, "requestId")) {
                let command_id = s(command, "commandId").unwrap_or_default();
                let conn = open_state_rw()?;
                let claimed: bool = conn
                    .query_row(
                        "SELECT COUNT(*) FROM projection_pending_interactions \
                         WHERE thread_id=?1 AND request_id=?2 \
                           AND interaction_kind='approval' \
                           AND status='responding' AND response_command_id=?3",
                        params![tid, rid, command_id],
                        |r| r.get::<_, i64>(0),
                    )
                    .map(|n| n > 0)
                    .unwrap_or(false);
                if claimed {
                    let decision = s(command, "decision").unwrap_or_default();
                    let _ = crate::computer_approval::gate().respond(&tid, &rid, decision.as_str());
                    // A cancel decision only resolves the single reverse
                    // permission request; the agent may continue the turn
                    // afterwards, while the UI promises the action stops it.
                    // Interrupt the exact persisted approval turn — never a
                    // replacement turn that started after the approval's turn
                    // already ended.
                    if decision == "cancel" {
                        let approval_turn: Option<String> = conn
                            .query_row(
                                "SELECT turn_id FROM projection_pending_interactions \
                                 WHERE thread_id=?1 AND request_id=?2 \
                                   AND interaction_kind='approval'",
                                params![tid, rid],
                                |r| r.get::<_, Option<String>>(0),
                            )
                            .ok()
                            .flatten();
                        let active_turn: Option<String> = conn
                            .query_row(
                                "SELECT active_turn_id FROM projection_thread_sessions \
                                 WHERE thread_id=?1",
                                params![tid],
                                |r| r.get::<_, Option<String>>(0),
                            )
                            .ok()
                            .flatten();
                        let exact = match (&approval_turn, &active_turn) {
                            (Some(a), Some(l)) => a == l,
                            // No live-turn information: the approval's turn is
                            // the only candidate, so cancelling cannot hit a
                            // replacement.
                            (Some(_), None) => true,
                            _ => false,
                        };
                        if exact {
                            cancel_any_provider_turn(&tid);
                        }
                    }
                }
            }
            Ok(result)
        }
        "thread.user-input.respond" => {
            thread_simple(command, "thread.user-input-response-requested")
        }
        "thread.activity.append" => thread_activity_append(command),
        "thread.pinned-message.add" => pinned_message(command, "add"),
        "thread.pinned-message.remove" => pinned_message(command, "remove"),
        "thread.pinned-message.done.set" => pinned_message(command, "done"),
        "thread.pinned-message.label.set" => pinned_message(command, "label"),
        "project.create" => project_create(command),
        "project.meta.update" => project_meta_update(command),
        "project.delete" => project_delete(command),
        "thread.checkpoint.revert" => checkpoint_revert(command),
        "thread.conversation.rollback" => conversation_rollback(command),
        "space.create" => space_create(command),
        "space.meta.update" => space_meta_update(command),
        "space.reorder" => space_reorder(command),
        "space.delete" => space_delete(command),
        "space.projects.assign" => space_projects_assign(command),
        "thread.message.edit-and-resend" => message_edit_resend(command),
        "thread.session.stop" => {
            if let Some(t) = s(command, "threadId") {
                cancel_any_provider_turn(&t);
            }
            let result = session_stop(command);
            if result.is_ok() {
                if let Some(t) = s(command, "threadId") {
                    drop_parked_provider_resources(&t);
                }
            }
            result
        }
        "thread.session.set" => session_set(command),
        "thread.goal.continue" => goal_continue(command),
        "thread.pull-request.link" | "thread.pull-request.unlink" | "thread.pull-request.sync" => {
            pull_request_command(command)
        }
        "thread.claude-cache.set" => claude_cache_set(command),
        "thread.claude-cache.compacted" => claude_cache_followup(command, true),
        "thread.claude-cache.respond" => claude_cache_followup(command, false),
        "thread.turn.dispatch-queued" => dispatch_queued(command),
        "thread.proposed-plan.upsert" => proposed_plan_upsert(command),
        "thread.turn.diff.complete" => turn_diff_complete(command),
        "thread.revert.complete" => revert_complete(command),
        "thread.conversation.rollback.complete" => conversation_rollback_complete(command),
        "thread.sidechat.activity.record" => sidechat_activity(command),
        "thread.sidechat.expire" => sidechat_expire(command),
        t if t.starts_with("thread.usage-limit.") => usage_limit_dispatch(command),
        "thread.messages.import" => messages_import(command),
        "thread.message.assistant.delta" => assistant_message_event(command, true),
        "thread.message.assistant.complete" => assistant_message_event(command, false),
        "thread.message.user.bind-turn" => user_bind_or_boundary(command, true),
        "thread.message.user.set-turn-boundary" => user_bind_or_boundary(command, false),
        other => Err(err(format!(
            "orchestration.dispatchCommand {other} is not ported yet (native engine slice)"
        ))),
    };
    if result.is_ok() {
        prepare_workspace_root_after_dispatch(command)?;
    }
    result
}

/// One event a decider emits; sequence and stream_version are assigned at commit.
struct OutEvent {
    event_id: String,
    event_type: &'static str,
    payload: Value,
    thread_id: String,
    agg_kind: &'static str,
    occurred_at: String,
    causation_event_id: Option<String>,
    metadata: Option<Value>,
}

static TRANSIENT_CLAUDE_ENVIRONMENTS: LazyLock<Mutex<HashMap<String, Value>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn transient_claude_environment_key(thread_id: &str, message_id: &str) -> String {
    format!("{thread_id}\u{1f}{message_id}")
}

/// Runtime-only counterpart of upstream
/// `restoreTransientOrchestrationEventProviderOptions`: the environment map
/// can contain account tokens, so only this process memory may carry the
/// unredacted value. Durable events keep the `{}` isolation marker instead.
pub(crate) fn store_transient_claude_environment(
    thread_id: &str,
    message_id: &str,
    environment: &Value,
) {
    if !environment.is_object() {
        return;
    }
    if let Ok(mut map) = TRANSIENT_CLAUDE_ENVIRONMENTS.lock() {
        map.insert(
            transient_claude_environment_key(thread_id, message_id),
            environment.clone(),
        );
    }
}

pub(crate) fn take_transient_claude_environment(
    thread_id: &str,
    message_id: &str,
) -> Option<Value> {
    TRANSIENT_CLAUDE_ENVIRONMENTS
        .lock()
        .ok()?
        .remove(&transient_claude_environment_key(thread_id, message_id))
}

pub(crate) fn peek_transient_claude_environment(
    thread_id: &str,
    message_id: &str,
) -> Option<Value> {
    TRANSIENT_CLAUDE_ENVIRONMENTS
        .lock()
        .ok()?
        .get(&transient_claude_environment_key(thread_id, message_id))
        .cloned()
}

/// Upstream providerOptionsSecurity: provider launch credentials must never
/// enter durable orchestration events. `environment` maps carry account
/// tokens and opencode `serverPassword` is a credential; both are stripped
/// before persistence. An explicit empty environment is preserved as an
/// isolation marker so replay does not inherit the server's ambient account.
pub(crate) fn sanitize_provider_options(value: &Value) -> Value {
    let Some(obj) = value.as_object() else {
        return value.clone();
    };
    const PROVIDER_KEYS: &[&str] = &[
        "codex",
        "claudeAgent",
        "cursor",
        "devin",
        "antigravity",
        "grok",
        "droid",
        "opencode",
        "pi",
        "omp",
        "copilot",
        "acp",
        "commandcode",
    ];
    let mut out = obj.clone();
    let mut changed = false;
    for key in PROVIDER_KEYS {
        let Some(raw) = out.get(*key).and_then(Value::as_object) else {
            continue;
        };
        let mut sanitized = raw.clone();
        let mut touched = false;
        if raw.contains_key("environment") {
            sanitized.insert("environment".into(), json!({}));
            touched = true;
        }
        if *key == "opencode" && raw.contains_key("serverPassword") {
            sanitized.remove("serverPassword");
            touched = true;
        }
        if touched {
            out.insert(key.to_string(), Value::Object(sanitized));
            changed = true;
        }
    }
    if changed {
        Value::Object(out)
    } else {
        value.clone()
    }
}

fn out_event(
    event_type: &'static str,
    thread_id: &str,
    occurred_at: &str,
    payload: Value,
) -> OutEvent {
    OutEvent {
        event_id: uuid_v4(),
        event_type,
        payload,
        thread_id: thread_id.to_string(),
        agg_kind: "thread",
        occurred_at: occurred_at.to_string(),
        causation_event_id: None,
        metadata: None,
    }
}

struct ThreadRow {
    project_id: String,
    archived_at: Option<String>,
    deleted_at: Option<String>,
    interaction_mode: String,
    runtime_mode: String,
    claude_cache_review: Option<String>,
    parent_thread_id: Option<String>,
    snoozed_until: Option<String>,
    snooze_reminder_at: Option<String>,
    latest_turn_id: Option<String>,
    latest_user_message_at: Option<String>,
    latest_human_message_at: Option<String>,
    updated_at: String,
    model_selection_json: Option<String>,
}

fn require_thread(conn: &Connection, thread_id: &str) -> Result<ThreadRow, WsErr> {
    conn.query_row(
        "SELECT project_id, archived_at, deleted_at, interaction_mode, runtime_mode, claude_cache_review_json, \
         parent_thread_id, snoozed_until, snooze_reminder_at, latest_turn_id, \
         latest_user_message_at, latest_human_message_at, updated_at, model_selection_json \
         FROM projection_threads WHERE thread_id = ?1",
        params![thread_id],
        |r| {
            Ok(ThreadRow {
                project_id: r.get(0)?,
                archived_at: r.get(1)?,
                deleted_at: r.get(2)?,
                interaction_mode: r.get(3)?,
                runtime_mode: r.get(4)?,
                claude_cache_review: r.get(5)?,
                parent_thread_id: r.get(6)?,
                snoozed_until: r.get(7)?,
                snooze_reminder_at: r.get(8)?,
                latest_turn_id: r.get(9)?,
                latest_user_message_at: r.get(10)?,
                latest_human_message_at: r.get(11)?,
                updated_at: r.get(12)?,
                model_selection_json: r.get(13)?,
            })
        },
    )
    .map_err(|_| err(format!("thread {thread_id} not found")))
}

/// Appends every event (incrementing stream_version per stream), writes the
/// command receipt against the final event's sequence, returns that sequence.
fn commit_events(
    conn: &Connection,
    events: &[OutEvent],
    command: &Map<String, Value>,
) -> Result<i64, WsErr> {
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| err(e.to_string()))?;
    if let Err(error) = claim_attachments_for_accepted_command(&tx, command) {
        let detail = error.0.clone();
        drop(tx);
        if detail.starts_with("Managed attachment claim was rejected:") {
            insert_invariant_rejected_receipt(conn, command, &detail);
        }
        return Err(error);
    }
    let sequence = append_events(&tx, events, command)?;
    tx.commit().map_err(|e| err(e.to_string()))?;
    crate::orchestration_reads::notify_domain_event();
    Ok(sequence)
}

fn append_events(
    tx: &rusqlite::Transaction<'_>,
    events: &[OutEvent],
    command: &Map<String, Value>,
) -> Result<i64, WsErr> {
    let command_id = s(command, "commandId").unwrap_or_default();
    let (fingerprint_version, command_fingerprint) = fingerprint_orchestration_command(command);
    let mut sequence = 0i64;
    for ev in events {
        let stream_version: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(stream_version), 0) + 1 \
                 FROM orchestration_events WHERE aggregate_kind = ?2 AND stream_id = ?1",
                params![ev.thread_id, ev.agg_kind],
                |r| r.get(0),
            )
            .map_err(|e| err(e.to_string()))?;
        tx.execute(
            "INSERT INTO orchestration_events \
             (event_id, aggregate_kind, stream_id, stream_version, event_type, occurred_at, \
              command_id, causation_event_id, correlation_id, actor_kind, payload_json, metadata_json) \
             VALUES (?1, ?10, ?2, ?3, ?4, ?5, ?6, ?7, ?6, 'client', ?8, ?9)",
            params![
                ev.event_id,
                ev.thread_id,
                stream_version,
                ev.event_type,
                ev.occurred_at,
                command_id,
                ev.causation_event_id,
                ev.payload.to_string(),
                persisted_metadata_json(ev.metadata.as_ref()),
                ev.agg_kind,
            ],
        )
        .map_err(|e| err(format!("append {} event: {e}", ev.event_type)))?;
        sequence = tx.last_insert_rowid();
    }
    let last = events
        .last()
        .ok_or_else(|| err("dispatch produced no events"))?;
    // Advance every required snapshot cursor together: the native engine
    // applies all projections in this one transaction, so both required
    // cursors share the applied fence (upstream advances `projection.hot` and
    // `projection.thread-shell-summaries` on the same live event).
    let stamped_at = iso_now_ms();
    for projector in crate::orchestration_snapshot::REQUIRED_SNAPSHOT_PROJECTORS {
        tx.execute(
            "INSERT OR REPLACE INTO projection_state \
             (projector, last_applied_sequence, updated_at) VALUES (?1, ?2, ?3)",
            params![*projector, sequence, stamped_at.as_str()],
        )
        .map_err(|e| err(format!("stamp projection cursor: {e}")))?;
    }
    tx.execute(
        "INSERT INTO orchestration_command_receipts \
         (command_id, aggregate_kind, aggregate_id, accepted_at, result_sequence, status, error, \
          fingerprint_version, command_fingerprint) \
         VALUES (?1, ?5, ?2, ?3, ?4, 'accepted', NULL, ?6, ?7)",
        params![
            command_id,
            last.thread_id,
            last.occurred_at,
            sequence,
            last.agg_kind,
            fingerprint_version,
            command_fingerprint
        ],
    )
    .map_err(|e| err(format!("write command receipt: {e}")))?;
    Ok(sequence)
}

/// UPDATE projection_threads SET col=?, ... WHERE thread_id=?
fn update_projection(
    conn: &Connection,
    thread_id: &str,
    sets: &[(&str, Value)],
) -> Result<(), WsErr> {
    if sets.is_empty() {
        return Ok(());
    }
    let assignments: Vec<String> = sets
        .iter()
        .enumerate()
        .map(|(i, (col, _))| format!("{col} = ?{}", i + 2))
        .collect();
    let sql = format!(
        "UPDATE projection_threads SET {} WHERE thread_id = ?1",
        assignments.join(", ")
    );
    let mut values: Vec<rusqlite::types::Value> = Vec::with_capacity(sets.len() + 1);
    values.push(rusqlite::types::Value::Text(thread_id.to_string()));
    for (_, v) in sets {
        values.push(json_to_sql(v));
    }
    let refs: Vec<&dyn rusqlite::ToSql> = values.iter().map(|v| v as _).collect();
    conn.execute(&sql, refs.as_slice())
        .map_err(|e| err(format!("update projection_threads: {e}")))?;
    Ok(())
}

fn json_to_sql(v: &Value) -> rusqlite::types::Value {
    match v {
        Value::Null => rusqlite::types::Value::Null,
        Value::Bool(b) => rusqlite::types::Value::Integer(*b as i64),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                rusqlite::types::Value::Integer(i)
            } else {
                rusqlite::types::Value::Real(n.as_f64().unwrap_or(0.0))
            }
        }
        Value::String(s) => rusqlite::types::Value::Text(s.clone()),
        other => rusqlite::types::Value::Text(other.to_string()),
    }
}

fn collect_subagent_descendants(conn: &Connection, root: &str) -> Vec<String> {
    let rows: Vec<(String, Option<String>)> = conn
        .prepare(
            "SELECT thread_id, parent_thread_id FROM projection_threads WHERE deleted_at IS NULL",
        )
        .and_then(|mut st| {
            st.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
            })
            .map(|it| it.filter_map(|x| x.ok()).collect())
        })
        .unwrap_or_default();
    let mut out = Vec::new();
    let mut queue = vec![root.to_string()];
    let mut seen = std::collections::HashSet::from([root.to_string()]);
    while let Some(parent) = queue.pop() {
        for (id, parent_id) in &rows {
            if parent_id.as_deref() == Some(parent.as_str()) && seen.insert(id.clone()) {
                queue.push(id.clone());
                out.push(id.clone());
            }
        }
    }
    out
}

fn thread_archive(command: &Map<String, Value>, archive: bool) -> Result<Value, WsErr> {
    require_command_id(command)?;
    let thread_id = s(command, "threadId").ok_or_else(|| err("missing threadId"))?;
    let conn = open_state_rw()?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| err(e.to_string()))?;
    let root = require_thread(&conn, &thread_id)?;
    if archive && root.archived_at.is_some() {
        return Err(err(format!("thread {thread_id} is already archived")));
    }
    if !archive && root.archived_at.is_none() {
        return Err(err(format!("thread {thread_id} is not archived")));
    }
    let occurred_at = iso_now_ms();
    // Descendants first (active ones), the commanded thread last.
    let mut ids: Vec<(String, ThreadRow)> = Vec::new();
    for id in collect_subagent_descendants(&conn, &thread_id) {
        let row = require_thread(&conn, &id)?;
        let include = if archive {
            row.deleted_at.is_none() && row.archived_at.is_none()
        } else {
            row.deleted_at.is_none() && row.archived_at.is_some()
        };
        if include {
            ids.push((id, row));
        }
    }
    ids.push((thread_id.clone(), require_thread(&conn, &thread_id)?));
    let mut events: Vec<OutEvent> = Vec::new();
    for (id, row) in &ids {
        if row.claude_cache_review.is_some() {
            events.push(out_event(
                "thread.claude-cache-set",
                id,
                &occurred_at,
                json!({"threadId": id, "review": null, "updatedAt": occurred_at}),
            ));
        }
        events.push(out_event(
            if archive {
                "thread.archived"
            } else {
                "thread.unarchived"
            },
            id,
            &occurred_at,
            if archive {
                json!({"threadId": id, "archivedAt": occurred_at, "updatedAt": occurred_at})
            } else {
                json!({"threadId": id, "updatedAt": occurred_at})
            },
        ));
    }
    let seq = commit_events(&conn, &events, command)?;
    if archive {
        cancel_any_provider_turn(&thread_id);
    }
    for (id, row) in &ids {
        let mut sets: Vec<(&str, Value)> = Vec::new();
        if row.claude_cache_review.is_some() {
            sets.push(("claude_cache_review_json", Value::Null));
            if let Some(raw) = &row.claude_cache_review {
                if let Ok(review) = serde_json::from_str::<Value>(raw) {
                    discard_claude_cache_held_intent(id, &review);
                }
            }
        }
        sets.push((
            "archived_at",
            if archive {
                json!(occurred_at)
            } else {
                Value::Null
            },
        ));
        sets.push(("updated_at", json!(occurred_at)));
        update_projection(&conn, id, &sets)?;
    }
    Ok(json!({ "sequence": seq }))
}

fn thread_delete(command: &Map<String, Value>) -> Result<Value, WsErr> {
    require_command_id(command)?;
    let thread_id = s(command, "threadId").ok_or_else(|| err("missing threadId"))?;
    let conn = open_state_rw()?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| err(e.to_string()))?;
    let row = require_thread(&conn, &thread_id)?;
    // Worktrees settings explicitly removes the checkout once all archived
    // chats have been deleted. Reject a chat restored since confirmation.
    let archived_worktree = s(command, "archivedWorktree");
    if let Some(path) = &archived_worktree {
        let linked: bool = conn.query_row(
            "SELECT archived_at IS NOT NULL AND deleted_at IS NULL AND
             (?2 = trim(worktree_path) OR ?2 = trim(associated_worktree_path))
             FROM projection_threads WHERE thread_id = ?1",
            params![thread_id, path],
            |row| row.get(0),
        ).unwrap_or(false);
        if !linked {
            return Err(err("The linked conversation changed. Review the worktree again."));
        }
    }
    let occurred_at = iso_now_ms();
    let mut events: Vec<OutEvent> = Vec::new();
    if row.claude_cache_review.is_some() {
        events.push(out_event(
            "thread.claude-cache-set",
            &thread_id,
            &occurred_at,
            json!({"threadId": thread_id, "review": null, "updatedAt": occurred_at}),
        ));
    }
    events.push(out_event(
        "thread.deleted",
        &thread_id,
        &occurred_at,
        json!({"threadId": thread_id, "deletedAt": occurred_at}),
    ));
    cancel_any_provider_turn(&thread_id);
    drop_parked_provider_resources(&thread_id);
    crate::commandcode_runner::drop_thread_resources(&thread_id);
    crate::terminal::close_thread_sessions(&thread_id);
    // Reclaim the managed worktree while the projection row still names it.
    // Dirty worktrees are left in place with their data, matching upstream:
    // deletion never force-destroys uncommitted work.
    let worktree_info: Option<(String, String)> = conn
        .query_row(
            "SELECT associated_worktree_path, (SELECT workspace_root FROM projection_projects WHERE project_id = projection_threads.project_id) FROM projection_threads WHERE thread_id = ?1",
            params![thread_id],
            |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?)),
        )
        .ok()
        .and_then(|(w, r)| w.zip(r));
    let seq = commit_events(&conn, &events, command)?;
    let mut sets: Vec<(&str, Value)> = vec![("deleted_at", json!(occurred_at))];
    if row.claude_cache_review.is_some() {
        sets.push(("claude_cache_review_json", Value::Null));
        if let Some(raw) = &row.claude_cache_review {
            if let Ok(review) = serde_json::from_str::<Value>(raw) {
                discard_claude_cache_held_intent(&thread_id, &review);
            }
        }
    }
    update_projection(&conn, &thread_id, &sets)?;
    crate::attachments_http::ensure_managed_schema(&conn);
    crate::attachments_http::mark_cleanup_by_thread(
        &conn,
        &thread_id,
        "thread-deleted",
        &occurred_at,
    )
    .map_err(|e| err(format!("mark managed attachment cleanup: {e}")))?;
    if let Some((worktree_path, repo_root)) = worktree_info.filter(|(path, _)| {
        archived_worktree.is_none()
            && crate::git_domain::is_managed_worktree_path_canonical(
                &crate::git_domain::worktrees_dir(), path,
            )
            && crate::git_domain::verify_worktree_owner(&conn, &thread_id, path).is_ok()
    }) {
        prune_managed_worktree_if_clean(&repo_root, &worktree_path);
    }
    Ok(json!({ "sequence": seq }))
}

/// Removal is never forced: a dirty worktree keeps its uncommitted work and
/// stays behind, exactly the upstream lifecycle cleanup rule. Managed
/// `synara/*` branches are reclaimed only when the removal succeeds.
fn prune_managed_worktree_if_clean(repo_root: &str, worktree_path: &str) {
    let dirty = std::process::Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(worktree_path)
        .output()
        .map(|out| !out.stdout.is_empty())
        .unwrap_or(true);
    if dirty {
        return;
    }
    let branch = std::process::Command::new("git")
        .args(["branch", "--show-current"])
        .current_dir(worktree_path)
        .output()
        .ok()
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .filter(|b| !b.is_empty());
    let detached = crate::git_pr::detach_worktree_links(worktree_path).is_ok();
    let removed = detached
        && std::process::Command::new("git")
            .args(["worktree", "remove", worktree_path])
            .current_dir(repo_root)
            .output()
            .map(|out| out.status.success())
            .unwrap_or(false);
    if removed {
        if let Some(branch) = branch {
            if branch.starts_with("synara/") {
                let _ = std::process::Command::new("git")
                    .args(["branch", "-D", &branch])
                    .current_dir(repo_root)
                    .output();
            }
        }
    }
}

fn thread_mode_set(
    command: &Map<String, Value>,
    field: &str,
    column: &str,
) -> Result<Value, WsErr> {
    require_command_id(command)?;
    let thread_id = s(command, "threadId").ok_or_else(|| err("missing threadId"))?;
    let value = s(command, field).ok_or_else(|| err(format!("missing {field}")))?;
    let conn = open_state_rw()?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| err(e.to_string()))?;
    let row = require_thread(&conn, &thread_id)?;
    let occurred_at = iso_now_ms();
    let event_type = if column == "runtime_mode" {
        "thread.runtime-mode-set"
    } else {
        "thread.interaction-mode-set"
    };
    let mut payload = Map::new();
    payload.insert("threadId".into(), json!(thread_id));
    if column == "interaction_mode" {
        payload.insert(
            "previousInteractionMode".into(),
            json!(row.interaction_mode),
        );
    }
    payload.insert(field.to_string(), json!(value));
    payload.insert("updatedAt".into(), json!(occurred_at));
    let events = vec![out_event(
        event_type,
        &thread_id,
        &occurred_at,
        Value::Object(payload),
    )];
    let seq = commit_events(&conn, &events, command)?;
    update_projection(
        &conn,
        &thread_id,
        &[(column, json!(value)), ("updated_at", json!(occurred_at))],
    )?;
    Ok(json!({ "sequence": seq }))
}

pub(crate) fn thread_meta_update(command: &Map<String, Value>) -> Result<Value, WsErr> {
    let command_id = require_command_id(command)?;
    let thread_id = s(command, "threadId").ok_or_else(|| err("missing threadId"))?;
    if command.get("providerHandoffStopsBackgroundTasks") == Some(&json!(true))
        && command.get("providerHandoff") != Some(&json!(true))
    {
        return Err(err(
            "Stopping background tasks is only allowed as part of a provider handoff.",
        ));
    }
    let conn = open_state_rw()?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| err(e.to_string()))?;
    let row = require_thread(&conn, &thread_id)?;
    // An ordinary model selection change must not silently leave a protected
    // Claude/Codex native continuation; explicit provider handoff is the
    // authorized abandonment path and clears/rebinds the cursor below.
    if command.get("providerHandoff") != Some(&json!(true))
        && let Some(selection) = command.get("modelSelection").filter(|value| value.is_object())
        && let Some(conflict) = crate::provider_resume::protected_continuation_conflict(
            &conn, &thread_id, selection,
        )
    {
        return Err(err(incompatible_continuation_message(
            &thread_id,
            &conflict.previous_provider,
            &conflict.previous_instance_id,
            &conflict.next_provider,
            &conflict.next_instance_id,
        )));
    }
    let occurred_at = iso_now_ms();
    let project_kind: String = conn
        .query_row(
            "SELECT kind FROM projection_projects WHERE project_id = ?1",
            params![row.project_id],
            |r| r.get(0),
        )
        .unwrap_or_else(|_| "project".to_string());
    let is_group = is_group_container_kind(&project_kind);

    let mut provider_handoff: Option<(Value, Value, bool, String)> = None;
    if command.get("providerHandoff") == Some(&json!(true)) {
        let Some(target) = command
            .get("modelSelection")
            .filter(|value| value.is_object())
            .cloned()
        else {
            return Err(err("A provider handoff needs a target model selection."));
        };
        let source: Value = conn
            .query_row(
                "SELECT model_selection_json FROM projection_threads WHERE thread_id = ?1",
                params![thread_id],
                |r| r.get::<_, String>(0),
            )
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or(json!({}));
        let endpoint = |selection: &Value| {
            let provider = selection
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let instance = selection
                .get("instanceId")
                .and_then(Value::as_str)
                .unwrap_or(provider.as_str())
                .to_string();
            (provider, instance)
        };
        let (source_provider, source_instance) = endpoint(&source);
        let (target_provider, target_instance) = endpoint(&target);
        if source_provider == target_provider && source_instance == target_instance {
            return Err(err(format!(
                "Thread '{thread_id}' already runs on '{target_instance}'."
            )));
        }
        let settings = crate::server_settings::current();
        let resolved_target = crate::provider_instances::resolve_instance(
            &settings,
            Some(target_instance.as_str()),
            Some(target_provider.as_str()),
        );
        let Some(resolved_target) = resolved_target else {
            return Err(err(format!(
                "Unknown provider instance '{target_instance}' for provider handoff."
            )));
        };
        if !resolved_target.enabled {
            return Err(err(format!(
                "Provider instance '{target_instance}' is disabled for provider handoff."
            )));
        }
        let session_running: bool = conn
            .query_row(
                "SELECT COUNT(1) FROM projection_thread_sessions WHERE thread_id = ?1 AND (active_turn_id IS NOT NULL OR status IN ('starting', 'running'))",
                params![thread_id],
                |r| r.get::<_, i64>(0),
            )
            .map(|count| count > 0)
            .unwrap_or(false);
        let provider_turn_live = crate::acp_runner::has_running_turn(&thread_id)
            || crate::codex_runner::has_running_turn(&thread_id)
            || crate::claude_runner::has_running_turn(&thread_id)
            || crate::opencode_runner::has_running_turn(&thread_id)
            || crate::pi_runner::has_running_turn(&thread_id)
            || crate::commandcode_runner::has_running_turn(&thread_id);
        if session_running || provider_turn_live {
            return Err(err(format!(
                "Thread '{thread_id}' still has a running turn."
            )));
        }
        let pending: i64 = conn
            .query_row(
                "SELECT COALESCE(pending_approval_count, 0) + COALESCE(pending_user_input_count, 0) FROM projection_threads WHERE thread_id = ?1",
                params![thread_id],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if pending > 0 {
            return Err(err(format!(
                "Thread '{thread_id}' is waiting for an approval or an answer."
            )));
        }
        let stop_background = command
            .get("providerHandoffStopsBackgroundTasks")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        provider_handoff = Some((source, target, stop_background, target_instance));
    }

    let mut ep = Map::new();
    ep.insert("threadId".into(), json!(thread_id));
    let mut sets: Vec<(&'static str, Value)> = Vec::new();
    let mut starts_with_message = false;
    let mut start_goal_text: Option<String> = None;
    if command.contains_key("goal")
        || command.contains_key("goalPaused")
        || command.get("goalAchieved") == Some(&json!(true))
    {
        let current_goal: Option<(Option<String>, Option<String>, Option<String>, Option<String>)> = conn
            .query_row(
                "SELECT goal, goal_started_at, goal_paused_at, goal_achievements_json FROM projection_threads WHERE thread_id = ?1",
                params![thread_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .ok();
        let (goal, started, paused, achievements_raw) =
            current_goal.unwrap_or((None, None, None, None));
        let active_goal = goal.unwrap_or_default().trim().to_string();
        let mut patch: Vec<(&'static str, &'static str, Value)> = Vec::new();
        if command.get("goalAchieved") == Some(&json!(true)) && !active_goal.is_empty() {
            let started_ms = started.as_deref().and_then(iso_ms);
            let paused_ms = paused.as_deref().and_then(iso_ms);
            let occurred_ms = iso_ms(&occurred_at);
            let end_ms = paused_ms.or(occurred_ms);
            let elapsed_ms = match (started_ms, end_ms) {
                (Some(start), Some(end)) => json!((end - start).max(0)),
                _ => Value::Null,
            };
            let achievement = json!({
                "goal": active_goal,
                "achievedAt": occurred_at,
                "elapsedMs": elapsed_ms,
                "turnId": row.latest_turn_id,
            });
            let mut achievements: Vec<Value> = achievements_raw
                .as_deref()
                .and_then(|raw| serde_json::from_str(raw).ok())
                .and_then(|value: Value| value.as_array().cloned())
                .unwrap_or_default();
            achievements.push(achievement);
            if achievements.len() > 20 {
                achievements = achievements.split_off(achievements.len() - 20);
            }
            patch.push(("goal", "goal", json!("")));
            patch.push(("goalStartedAt", "goal_started_at", Value::Null));
            patch.push(("goalPausedAt", "goal_paused_at", Value::Null));
            patch.push((
                "goalAchievements",
                "goal_achievements_json",
                json!(achievements),
            ));
        } else if let Some(next_goal) = command.get("goal").and_then(Value::as_str) {
            // Oversized objectives live on disk; the stored goal is the
            // resolvable reference, identical to the upstream normalization.
            let stored_goal: String = if next_goal.chars().count() > THREAD_GOAL_INLINE_MAX_CHARS {
                materialize_thread_goal(
                    thread_id.as_str(),
                    &command
                        .get("commandId")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown")
                        .to_string(),
                    next_goal,
                )
                .map(|path| goal_file_reference(&path))
                .unwrap_or_else(|| next_goal.to_string())
            } else {
                next_goal.to_string()
            };
            if next_goal.trim().is_empty() {
                patch.push(("goal", "goal", json!(next_goal)));
                patch.push(("goalStartedAt", "goal_started_at", Value::Null));
                patch.push(("goalPausedAt", "goal_paused_at", Value::Null));
            } else if active_goal.is_empty() {
                patch.push(("goal", "goal", json!(stored_goal)));
                patch.push(("goalStartedAt", "goal_started_at", json!(occurred_at)));
                patch.push(("goalPausedAt", "goal_paused_at", Value::Null));
                if command.get("goalStartBehavior").and_then(Value::as_str)
                    == Some("start-with-message")
                {
                    let session_inflight: bool = conn
                        .query_row(
                            "SELECT COUNT(1) FROM projection_thread_sessions WHERE thread_id = ?1 AND (active_turn_id IS NOT NULL OR status IN ('starting', 'running'))",
                            params![thread_id],
                            |r| r.get::<_, i64>(0),
                        )
                        .map(|count| count > 0)
                        .unwrap_or(false);
                    let provider_turn_live = crate::acp_runner::has_running_turn(&thread_id)
                        || crate::codex_runner::has_running_turn(&thread_id)
                        || crate::claude_runner::has_running_turn(&thread_id)
                        || crate::opencode_runner::has_running_turn(&thread_id)
                        || crate::pi_runner::has_running_turn(&thread_id)
                        || crate::commandcode_runner::has_running_turn(&thread_id);
                    let sidechat_expired: bool = conn
                        .query_row(
                            "SELECT sidechat_expired_at FROM projection_threads WHERE thread_id = ?1",
                            params![thread_id],
                            |r| r.get::<_, Option<String>>(0),
                        )
                        .ok()
                        .flatten()
                        .is_some();
                    let escaped_len = next_goal.trim().len() + "/goal ".len() + 3;
                    starts_with_message = row.archived_at.is_none()
                        && row.parent_thread_id.is_none()
                        && row.interaction_mode != "plan"
                        && !session_inflight
                        && !provider_turn_live
                        && !sidechat_expired
                        && escaped_len <= PROVIDER_SEND_TURN_MAX_INPUT_CHARS;
                    if starts_with_message {
                        start_goal_text = Some(next_goal.trim().to_string());
                    }
                }
            } else {
                patch.push(("goal", "goal", json!(next_goal)));
            }
        } else if command.contains_key("goalPaused") && !active_goal.is_empty() {
            let pause_requested = command
                .get("goalPaused")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if pause_requested && paused.is_none() {
                patch.push(("goalPausedAt", "goal_paused_at", json!(occurred_at)));
            } else if !pause_requested && let Some(paused_at) = paused.as_deref() {
                let rebased = match (
                    started.as_deref().and_then(iso_ms),
                    iso_ms(paused_at),
                    iso_ms(&occurred_at),
                ) {
                    (Some(started_ms), Some(paused_ms), Some(occurred_ms)) => {
                        iso_from_ms(occurred_ms - (paused_ms - started_ms).max(0))
                    }
                    _ => occurred_at.clone(),
                };
                patch.push(("goalStartedAt", "goal_started_at", json!(rebased)));
                patch.push(("goalPausedAt", "goal_paused_at", Value::Null));
            }
        }
        for (event_key, column, value) in patch {
            ep.insert(event_key.to_string(), value.clone());
            sets.push((column, value));
        }
    }
    if let Some(v) = command.get("goalStartBehavior") {
        ep.insert(
            "goalStartBehavior".into(),
            if starts_with_message {
                json!("defer")
            } else {
                v.clone()
            },
        );
    }
    let copy_field = |ep: &mut Map<String, Value>,
                      sets: &mut Vec<(&'static str, Value)>,
                      key: &'static str,
                      column: &'static str| {
        if let Some(v) = command.get(key) {
            ep.insert(key.to_string(), v.clone());
            sets.push((column, v.clone()));
        }
    };
    copy_field(&mut ep, &mut sets, "title", "title");
    copy_field(&mut ep, &mut sets, "parentThreadId", "parent_thread_id");
    copy_field(&mut ep, &mut sets, "subagentAgentId", "subagent_agent_id");
    copy_field(&mut ep, &mut sets, "subagentNickname", "subagent_nickname");
    copy_field(&mut ep, &mut sets, "subagentRole", "subagent_role");
    copy_field(&mut ep, &mut sets, "notes", "notes");
    if let Some(v) = command.get("modelSelection").filter(|v| v.is_object()) {
        ep.insert("modelSelection".into(), v.clone());
        sets.push(("model_selection_json", json!(v.to_string())));
    }
    if let Some((source, _, stop_background, _)) = provider_handoff.as_ref() {
        let mut handoff = Map::new();
        handoff.insert("sourceModelSelection".into(), source.clone());
        if *stop_background {
            handoff.insert("stopBackgroundTasks".into(), json!(true));
        }
        ep.insert("providerHandoff".into(), Value::Object(handoff));
        let handoff_metadata = json!({
            "sourceThreadId": thread_id,
            "sourceProvider": source.get("provider").cloned().unwrap_or(Value::Null),
            "importedAt": occurred_at,
            "bootstrapStatus": "completed",
        });
        ep.insert("handoff".into(), handoff_metadata.clone());
        sets.push(("handoff_json", handoff_metadata));
    }
    if let Some(v) = command.get("isPinned") {
        ep.insert("isPinned".into(), v.clone());
        sets.push(("is_pinned", v.clone()));
    }
    if let Some(v) = command.get("isSettled") {
        let settled = if v.as_bool().unwrap_or(false) {
            json!(occurred_at)
        } else {
            Value::Null
        };
        ep.insert("settledAt".into(), settled.clone());
        sets.push(("settled_at", settled));
    }
    if let Some(v) = command.get("snoozedUntil") {
        ep.insert("snoozedUntil".into(), v.clone());
        ep.insert("snoozeReminderAt".into(), Value::Null);
        sets.push(("snoozed_until", v.clone()));
        sets.push(("snooze_reminder_at", Value::Null));
    }
    if command.contains_key("expectedSnoozedUntil") {
        ep.insert("snoozeReminderAt".into(), json!(occurred_at));
        ep.insert("settledAt".into(), Value::Null);
        sets.push(("snooze_reminder_at", json!(occurred_at)));
        sets.push(("settled_at", Value::Null));
    }
    if let Some(v) = command.get("handoff") {
        ep.insert("handoff".into(), v.clone());
        sets.push(("handoff_json", v.clone()));
    }
    if let Some(v) = command.get("pinnedMessages") {
        ep.insert("pinnedMessages".into(), v.clone());
        sets.push(("pinned_messages_json", json!(v.to_string())));
    }
    // Workspace metadata patch (group/studio projects ignore worktree fields).
    let workspace_keys = [
        "envMode",
        "branch",
        "worktreePath",
        "workingDirectory",
        "associatedWorktreePath",
        "associatedWorktreeBranch",
        "associatedWorktreeRef",
    ];
    if workspace_keys.iter().any(|k| command.contains_key(*k)) {
        if is_group {
            // Group/studio containers cannot carry worktree state: any
            // workspace patch force-clears it, matching upstream.
            let working = if command.contains_key("workingDirectory") {
                opt(command, "workingDirectory")
            } else {
                opt(command, "worktreePath")
            };
            ep.insert("envMode".into(), json!("local"));
            ep.insert("branch".into(), Value::Null);
            ep.insert("worktreePath".into(), Value::Null);
            ep.insert("workingDirectory".into(), working.clone());
            sets.push(("env_mode", json!("local")));
            sets.push(("branch", Value::Null));
            sets.push(("worktree_path", Value::Null));
            sets.push(("working_directory", working));
        } else {
            // Partial-update semantics: only the keys the command actually
            // carries are patched, both in the journal payload and in the
            // projection. Absent keys must not be written as null, or an
            // unrelated patch would clear them (and poison journal
            // validation with explicit-null enum values).
            for (key, column) in [
                ("envMode", "env_mode"),
                ("branch", "branch"),
                ("worktreePath", "worktree_path"),
                ("workingDirectory", "working_directory"),
            ] {
                if command.contains_key(key) {
                    let value = opt(command, key);
                    ep.insert(key.into(), value.clone());
                    sets.push((column, value));
                }
            }
            if command.contains_key("branch") || command.contains_key("worktreePath") {
                let branch = opt(command, "branch");
                let worktree = opt(command, "worktreePath");
                let (ap, ab, ar) = derive_associated(command, &branch, &worktree);
                ep.insert("associatedWorktreePath".into(), ap.clone());
                ep.insert("associatedWorktreeBranch".into(), ab.clone());
                ep.insert("associatedWorktreeRef".into(), ar.clone());
                sets.push(("associated_worktree_path", ap));
                sets.push(("associated_worktree_branch", ab));
                sets.push(("associated_worktree_ref", ar));
            }
        }
    }
    ep.insert("updatedAt".into(), json!(occurred_at));
    sets.push(("updated_at", json!(occurred_at)));

    let mut events = vec![out_event(
        "thread.meta-updated",
        &thread_id,
        &occurred_at,
        Value::Object(ep),
    )];
    let handoff_activity = provider_handoff.as_ref().map(|(source, target, _, _)| {
        let text = |selection: &Value| {
            format!(
                "{} ({})",
                selection
                    .get("provider")
                    .and_then(Value::as_str)
                    .unwrap_or("provider"),
                selection
                    .get("model")
                    .and_then(Value::as_str)
                    .unwrap_or("default")
            )
        };
        json!({
            "id": format!("provider-handoff:{command_id}"),
            "tone": "info",
            "kind": "provider.handoff",
            "summary": format!("Handed off from {} to {}", text(source), text(target)),
            "createdAt": occurred_at,
            "payload": {
                "sourceProvider": source.get("provider").cloned().unwrap_or(Value::Null),
                "sourceModel": source.get("model").cloned().unwrap_or(Value::Null),
                "targetProvider": target.get("provider").cloned().unwrap_or(Value::Null),
                "targetModel": target.get("model").cloned().unwrap_or(Value::Null),
                "sourceModelSelection": source,
                "targetModelSelection": target,
            },
        })
    });
    if let Some(activity) = handoff_activity.as_ref() {
        events.push(out_event(
            "thread.activity-appended",
            &thread_id,
            &occurred_at,
            json!({"threadId": thread_id, "activity": activity}),
        ));
    }
    let seq = commit_events(&conn, &events, command)?;
    update_projection(&conn, &thread_id, &sets)?;
    if let (Some(activity), Some((_, target, stop_background, target_instance))) =
        (handoff_activity.as_ref(), provider_handoff.as_ref())
    {
        append_activity_projection(&conn, &thread_id, activity, seq + 1)?;
        if *stop_background {
            cancel_any_provider_turn(&thread_id);
        }
        let target_provider = target
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or("codex");
        let runtime_payload = json!({
            "providerInstanceId": target_instance,
            "modelSelection": target,
            "providerHandoffAt": occurred_at,
        });
        let _ = conn.execute(
            "INSERT INTO provider_session_runtime (thread_id, provider_name, adapter_key, status, last_seen_at, resume_cursor_json, provider_instance_id, runtime_payload_json) VALUES (?1, ?2, ?2, 'stopped', ?3, NULL, ?4, ?5) ON CONFLICT(thread_id) DO UPDATE SET provider_name = excluded.provider_name, adapter_key = excluded.adapter_key, status = 'stopped', last_seen_at = excluded.last_seen_at, resume_cursor_json = NULL, provider_instance_id = excluded.provider_instance_id, runtime_payload_json = excluded.runtime_payload_json",
            params![thread_id, target_provider, occurred_at, target_instance, runtime_payload.to_string()],
        );
        let _ = conn.execute(
            "INSERT OR REPLACE INTO projection_thread_sessions (thread_id, status, provider_name, provider_session_id, provider_thread_id, active_turn_id, last_error, updated_at, runtime_mode, provider_instance_id) VALUES (?1, 'stopped', ?2, NULL, NULL, NULL, NULL, ?3, COALESCE((SELECT runtime_mode FROM projection_thread_sessions WHERE thread_id = ?1), 'full-access'), ?4)",
            params![thread_id, target_provider, occurred_at, target_instance],
        );
    }
    if starts_with_message && let Some(goal) = start_goal_text {
        let lower = goal.to_lowercase();
        let needs_escape = goal.starts_with("--")
            || matches!(lower.as_str(), "clear" | "pause" | "resume" | "edit");
        let text = format!("/goal {}{}", if needs_escape { "-- " } else { "" }, goal);
        let turn_command = json!({
            "type": "thread.turn.start",
            "commandId": uuid_v4(),
            "threadId": thread_id,
            "createdAt": iso_now_ms(),
            "dispatchMode": "queue",
            "dispatchOrigin": "user",
            "message": {
                "messageId": format!("goal:{command_id}"),
                "text": text,
                "source": "native",
            },
        });
        thread_turn_start(turn_command.as_object().unwrap())?;
    }
    Ok(json!({ "sequence": seq }))
}

fn derive_associated(
    command: &Map<String, Value>,
    branch: &Value,
    worktree: &Value,
) -> (Value, Value, Value) {
    let path = if command.contains_key("associatedWorktreePath") {
        opt(command, "associatedWorktreePath")
    } else {
        worktree.clone()
    };
    let branch_v = if command.contains_key("associatedWorktreeBranch") {
        opt(command, "associatedWorktreeBranch")
    } else if !worktree.is_null() {
        branch.clone()
    } else {
        Value::Null
    };
    let ref_v = if command.contains_key("associatedWorktreeRef") {
        opt(command, "associatedWorktreeRef")
    } else if command.contains_key("associatedWorktreeBranch") {
        opt(command, "associatedWorktreeBranch")
    } else if !worktree.is_null() {
        branch.clone()
    } else {
        Value::Null
    };
    (path, branch_v, ref_v)
}

#[allow(clippy::type_complexity)]
fn resolve_workspace_fields(
    command: &Map<String, Value>,
    is_group: bool,
) -> (String, Value, Value, Value, Value, Value, Value, bool) {
    let env_mode = if is_group {
        "local".to_string()
    } else {
        s(command, "envMode").unwrap_or_else(|| "local".into())
    };
    let branch = if is_group {
        Value::Null
    } else {
        opt(command, "branch")
    };
    let worktree_path = if is_group {
        Value::Null
    } else {
        opt(command, "worktreePath")
    };
    let working_directory = if is_group {
        if command.contains_key("workingDirectory") {
            opt(command, "workingDirectory")
        } else {
            opt(command, "worktreePath")
        }
    } else {
        opt(command, "workingDirectory")
    };
    // deriveAssociatedWorktreeMetadata.
    let (associated_path, associated_branch, associated_ref) = if is_group {
        (Value::Null, Value::Null, Value::Null)
    } else {
        let path = if command.contains_key("associatedWorktreePath") {
            opt(command, "associatedWorktreePath")
        } else {
            worktree_path.clone()
        };
        let branch_v = if command.contains_key("associatedWorktreeBranch") {
            opt(command, "associatedWorktreeBranch")
        } else if !worktree_path.is_null() {
            branch.clone()
        } else {
            Value::Null
        };
        let ref_v = if command.contains_key("associatedWorktreeRef") {
            opt(command, "associatedWorktreeRef")
        } else if command.contains_key("associatedWorktreeBranch") {
            opt(command, "associatedWorktreeBranch")
        } else if !worktree_path.is_null() {
            branch.clone()
        } else {
            Value::Null
        };
        (path, branch_v, ref_v)
    };
    let create_branch_flow_completed = if is_group {
        false
    } else {
        command
            .get("createBranchFlowCompleted")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    };
    (
        env_mode,
        branch,
        worktree_path,
        working_directory,
        associated_path,
        associated_branch,
        associated_ref,
        create_branch_flow_completed,
    )
}

fn validate_selected_provider_instance_with_settings(
    settings: &Value,
    model_selection: &Value,
) -> Result<(), WsErr> {
    let provider = model_selection
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("codex");
    // resolveModelSelectionInstanceId upstream: a missing instance id is the
    // provider's default instance, not an unvalidated escape hatch.
    let instance_id = model_selection
        .get("instanceId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(provider);
    let Some(instance) = crate::provider_instances::resolve_instance(
        settings,
        Some(instance_id),
        Some(provider),
    ) else {
        return Err(err(format!(
            "Unknown provider instance '{instance_id}'."
        )));
    };
    if instance.driver != provider {
        return Err(err(format!(
            "Unknown provider instance '{instance_id}' for provider '{provider}'."
        )));
    }
    if !instance.enabled {
        return Err(err(format!(
            "Provider instance '{}' is disabled.",
            instance.instance_id
        )));
    }
    Ok(())
}

fn validate_selected_provider_instance(model_selection: &Value) -> Result<(), WsErr> {
    validate_selected_provider_instance_with_settings(
        &crate::server_settings::current(),
        model_selection,
    )
}

#[cfg(test)]
mod selected_provider_validation_tests {
    use super::*;

    #[test]
    fn missing_instance_id_still_uses_the_disabled_provider_default() {
        let settings = json!({"providers": {"codex": {"enabled": false}}});
        let error = validate_selected_provider_instance_with_settings(
            &settings,
            &json!({"provider": "codex", "model": "gpt-5.3-codex"}),
        )
        .expect_err("disabled default instance must reject");
        assert!(error.0.contains("disabled"));
    }

    #[test]
    fn legacy_codex_account_instance_validates_for_thread_creation() {
        let settings = json!({
            "providers": {
                "codex": {
                    "enabled": true,
                    "binaryPath": "codex",
                    "customModels": [],
                    "accounts": [{"id": "work", "label": "Work", "homePath": "", "shadowHomePath": ""}]
                }
            }
        });
        validate_selected_provider_instance_with_settings(
            &settings,
            &json!({"provider": "codex", "instanceId": "codex_work", "model": "gpt-5.3-codex"}),
        )
        .expect("derived legacy Codex account must validate");
    }
}

pub(crate) fn thread_create(command: &Map<String, Value>) -> Result<Value, WsErr> {
    thread_create_with(command, |_, _| Ok(()))
}

// Imported history and its origin must commit with the new thread.
fn thread_create_with(
    command: &Map<String, Value>,
    after_create: impl FnOnce(&rusqlite::Transaction<'_>, &str) -> Result<(), WsErr>,
) -> Result<Value, WsErr> {
    let command_id =
        s(command, "commandId").ok_or_else(|| err("thread.create missing commandId"))?;
    let thread_id = s(command, "threadId").ok_or_else(|| err("thread.create missing threadId"))?;
    let project_id =
        s(command, "projectId").ok_or_else(|| err("thread.create missing projectId"))?;
    let title = s(command, "title").ok_or_else(|| err("thread.create missing title"))?;
    let created_at =
        s(command, "createdAt").ok_or_else(|| err("thread.create missing createdAt"))?;

    let mut conn = open_state_rw()?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| err(e.to_string()))?;

    // requireProject: the project must exist and not be deleted.
    let project_kind: String = conn
        .query_row(
            "SELECT kind FROM projection_projects WHERE project_id = ?1 AND deleted_at IS NULL",
            params![project_id],
            |r| r.get(0),
        )
        .map_err(|_| err(format!("project {project_id} not found")))?;

    // requireThreadAbsent.
    let exists: bool = conn
        .query_row(
            "SELECT 1 FROM projection_threads WHERE thread_id = ?1",
            params![thread_id],
            |_| Ok(true),
        )
        .unwrap_or(false);
    if exists {
        return Err(err(format!("thread {thread_id} already exists")));
    }

    let is_group = is_group_container_kind(&project_kind);
    let interaction_mode = s(command, "interactionMode").unwrap_or_else(|| "default".into());
    let (
        env_mode,
        branch,
        worktree_path,
        working_directory,
        associated_path,
        associated_branch,
        associated_ref,
        create_branch_flow_completed,
    ) = resolve_workspace_fields(command, is_group);
    let is_pinned = command
        .get("isPinned")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let last_known_pr = opt(command, "lastKnownPr");
    let pull_requests = if last_known_pr.is_null() {
        json!([])
    } else {
        json!([{
            "pullRequest": last_known_pr,
            "source": "checkout",
            "linkedAt": created_at,
        }])
    };

    let mut ep = Map::new();
    let put = |ep: &mut Map<String, Value>, k: &str, v: Value| {
        ep.insert(k.to_string(), v);
    };
    if command.get("autoReview").and_then(Value::as_bool).unwrap_or(false) {
        ep.insert("autoReview".to_string(), json!(true));
    }
    if let Some(false) = command.get("methodology").and_then(Value::as_bool) {
        ep.insert("methodology".to_string(), json!(false));
    }
    put(&mut ep, "threadId", json!(thread_id));
    put(&mut ep, "projectId", json!(project_id));
    put(&mut ep, "title", json!(title));
    // Upstream ThreadCreatedPayload requires modelSelection as a real object
    // and runtimeMode as a RuntimeMode string; a null key fails schema decode
    // during replay on the upstream reader.
    let model_selection = command
        .get("modelSelection")
        .filter(|v| v.is_object())
        .map(model_selection_with_provider_default)
        .unwrap_or_else(|| default_model_selection());
    validate_selected_provider_instance(&model_selection)?;
    let runtime_mode = command
        .get("runtimeMode")
        .and_then(|v| v.as_str())
        .unwrap_or("full-access");
    put(&mut ep, "modelSelection", model_selection);
    put(&mut ep, "runtimeMode", json!(runtime_mode));
    put(&mut ep, "interactionMode", json!(interaction_mode));
    put(&mut ep, "envMode", json!(env_mode));
    put(&mut ep, "branch", branch.clone());
    put(&mut ep, "worktreePath", worktree_path.clone());
    put(&mut ep, "workingDirectory", working_directory.clone());
    put(&mut ep, "associatedWorktreePath", associated_path.clone());
    put(
        &mut ep,
        "associatedWorktreeBranch",
        associated_branch.clone(),
    );
    put(&mut ep, "associatedWorktreeRef", associated_ref.clone());
    put(
        &mut ep,
        "createBranchFlowCompleted",
        json!(create_branch_flow_completed),
    );
    put(&mut ep, "isPinned", json!(is_pinned));
    put(&mut ep, "parentThreadId", opt(command, "parentThreadId"));
    if let Some(cs) = s(command, "creationSource") {
        put(&mut ep, "creationSource", json!(cs));
        put(&mut ep, "sourceThreadId", opt(command, "sourceThreadId"));
        put(&mut ep, "sourceTurnId", opt(command, "sourceTurnId"));
        put(
            &mut ep,
            "gatewayOperationId",
            opt(command, "gatewayOperationId"),
        );
        put(
            &mut ep,
            "gatewayOperationIndex",
            opt(command, "gatewayOperationIndex"),
        );
    }
    put(&mut ep, "subagentAgentId", opt(command, "subagentAgentId"));
    put(
        &mut ep,
        "subagentNickname",
        opt(command, "subagentNickname"),
    );
    put(&mut ep, "subagentRole", opt(command, "subagentRole"));
    put(&mut ep, "forkSourceThreadId", Value::Null);
    let sidechat = opt(command, "sidechatContext");
    if !sidechat.is_null() {
        put(&mut ep, "sidechatContext", sidechat.clone());
        put(&mut ep, "sidechatLastActivityAt", json!(created_at));
        put(&mut ep, "sidechatExpiredAt", Value::Null);
    }
    put(&mut ep, "lastKnownPr", last_known_pr.clone());
    put(&mut ep, "pullRequests", pull_requests.clone());
    put(&mut ep, "handoff", Value::Null);
    put(&mut ep, "createdAt", json!(created_at));
    put(&mut ep, "updatedAt", json!(created_at));

    // Reserve the writer before reading stream_version. A deferred transaction
    // cannot upgrade a stale WAL snapshot when a parent turn writes concurrently.
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| err(e.to_string()))?;

    let stream_version: i64 = tx
        .query_row(
            "SELECT COALESCE(MAX(stream_version), 0) + 1 \
             FROM orchestration_events WHERE aggregate_kind = 'thread' AND stream_id = ?1",
            params![thread_id],
            |r| r.get(0),
        )
        .map_err(|e| err(e.to_string()))?;

    tx.execute(
        "INSERT INTO orchestration_events \
         (event_id, aggregate_kind, stream_id, stream_version, event_type, occurred_at, \
          command_id, causation_event_id, correlation_id, actor_kind, payload_json, metadata_json) \
         VALUES (?1, 'thread', ?2, ?3, 'thread.created', ?4, ?5, NULL, ?5, 'client', ?6, ?7)",
        params![
            uuid_v4(),
            thread_id,
            stream_version,
            created_at,
            command_id,
            Value::Object(ep.clone()).to_string(),
            persisted_metadata_json(None),
        ],
    )
    .map_err(|e| err(format!("append thread.created event: {e}")))?;
    let sequence = tx.last_insert_rowid();

    let (fingerprint_version, command_fingerprint) =
        fingerprint_orchestration_command(command);
    tx.execute(
        "INSERT INTO orchestration_command_receipts \
         (command_id, aggregate_kind, aggregate_id, accepted_at, result_sequence, status, error, \
          fingerprint_version, command_fingerprint) \
         VALUES (?1, 'thread', ?2, ?3, ?4, 'accepted', NULL, ?5, ?6)",
        params![
            command_id,
            thread_id,
            created_at,
            sequence,
            fingerprint_version,
            command_fingerprint
        ],
    )
    .map_err(|e| err(format!("write command receipt: {e}")))?;

    project_thread_created(&tx, &ep)?;
    after_create(&tx, &thread_id)?;

    tx.commit().map_err(|e| err(e.to_string()))?;
    crate::orchestration_reads::notify_domain_event();
    Ok(json!({ "sequence": sequence }))
}

const PROVIDER_SEND_TURN_MAX_INPUT_CHARS: usize = 120_000;
const PROVIDER_INPUT_SAFETY_MARGIN_CHARS: usize = 1_000;
const GATEWAY_COMPLETION_CONTEXT_MAX_CHARS: usize = 16_000;

fn provider_turn_dispatch_available() -> bool {
    test_provider_send_capture_active() || !test_provider_turns_suppressed()
}

fn provider_supports_runner(provider: &str) -> bool {
    crate::codex_runner::supports_provider(provider)
        || crate::claude_runner::supports_provider(provider)
        || crate::opencode_runner::supports_provider(provider)
        || crate::pi_runner::supports_provider(provider)
        || crate::commandcode_runner::supports_provider(provider)
        || crate::acp_runner::supports_provider(provider)
}

fn start_provider_turn(
    provider: &str,
    thread_id: String,
    message_id: String,
    text: String,
    cwd: String,
) -> bool {
    if let Some(accepted) = capture_test_provider_send(provider, &thread_id, &message_id, &text) {
        return accepted;
    }
    if test_provider_turns_suppressed() {
        return false;
    }
    if crate::codex_runner::supports_provider(provider) {
        crate::codex_runner::start_turn(thread_id, message_id, text, cwd);
        true
    } else if crate::claude_runner::supports_provider(provider) {
        crate::claude_runner::start_turn(thread_id, message_id, text, cwd);
        true
    } else if crate::opencode_runner::supports_provider(provider) {
        crate::opencode_runner::start_turn(thread_id, message_id, text, cwd);
        true
    } else if crate::pi_runner::supports_provider(provider) {
        crate::pi_runner::start_turn(thread_id, message_id, text, cwd);
        true
    } else if crate::commandcode_runner::supports_provider(provider) {
        crate::commandcode_runner::start_turn(thread_id, message_id, text, cwd);
        true
    } else if crate::acp_runner::supports_provider(provider) {
        crate::acp_runner::start_turn(provider.to_string(), thread_id, message_id, text, cwd);
        true
    } else {
        false
    }
}

fn completion_context_eligible(
    dispatch_origin: &str,
    message_id: &str,
    dispatch_mode: &str,
    review_target: Option<&Value>,
    message_text: &str,
) -> bool {
    if dispatch_mode == "steer" {
        return false;
    }
    if review_target.is_some() {
        return false;
    }
    if message_text.trim_start().starts_with('/') {
        return false;
    }
    dispatch_origin == "user"
        || crate::agent_gateway_synara::gateway_wake_operation_id(Some(message_id)).is_some()
}

fn completion_context_budget(thread_id: &str, message_id: &str, message_text: &str) -> usize {
    let message_units = crate::agent_gateway_synara::str_utf16_len(message_text);
    let message_bytes = message_text.len();
    let prompt = crate::bots::provider_prompt_text(thread_id, message_id, message_text);
    let prompt_overhead_units =
        crate::agent_gateway_synara::str_utf16_len(&prompt).saturating_sub(message_units);
    let prompt_overhead_bytes = prompt.len().saturating_sub(message_bytes);
    let unit_budget = PROVIDER_SEND_TURN_MAX_INPUT_CHARS
        .saturating_sub(message_units)
        .saturating_sub(prompt_overhead_units)
        .saturating_sub(PROVIDER_INPUT_SAFETY_MARGIN_CHARS);
    let byte_budget = PROVIDER_SEND_TURN_MAX_INPUT_CHARS
        .saturating_sub(message_bytes)
        .saturating_sub(prompt_overhead_bytes)
        .saturating_sub(PROVIDER_INPUT_SAFETY_MARGIN_CHARS);
    GATEWAY_COMPLETION_CONTEXT_MAX_CHARS.min(unit_budget.min(byte_budget))
}

fn append_completion_context(
    conn: &Connection,
    thread_id: &str,
    message_id: &str,
    message_text: &str,
    event_sequence: i64,
    dispatch_origin: &str,
    dispatch_mode: &str,
    review_target: Option<&Value>,
) -> (String, bool) {
    if !completion_context_eligible(
        dispatch_origin,
        message_id,
        dispatch_mode,
        review_target,
        message_text,
    ) {
        return (message_text.to_string(), false);
    }
    let budget = completion_context_budget(thread_id, message_id, message_text);
    if budget == 0 {
        return (message_text.to_string(), false);
    }
    let context = match crate::agent_gateway_synara::claim_completion_context(
        conn,
        thread_id,
        event_sequence,
        budget,
    ) {
        Ok(context) => context,
        Err(error) => {
            eprintln!(
                "orchestration: delegated completion context claim failed for {thread_id}: {error}"
            );
            return (message_text.to_string(), false);
        }
    };
    if context.is_empty() {
        return (message_text.to_string(), false);
    }
    (format!("{message_text}{context}"), true)
}

fn settle_send_completion_context(
    conn: &Connection,
    event_sequence: i64,
    accepted: bool,
) {
    if let Err(error) = crate::agent_gateway_synara::settle_completion_context(
        conn,
        event_sequence,
        accepted,
        || Ok(true),
    ) {
        eprintln!(
            "orchestration: delegated completion context settlement failed for sequence {event_sequence}: {error}"
        );
    }
}

fn project_thread_created(conn: &Connection, p: &Map<String, Value>) -> Result<(), WsErr> {
    let g = |k: &str| p.get(k).cloned().unwrap_or(Value::Null);
    let str_or_null = |v: &Value| -> Option<String> { v.as_str().map(str::to_string) };
    let thread_id = g("threadId").as_str().unwrap_or_default().to_string();
    let project_id = g("projectId").as_str().unwrap_or_default().to_string();
    let title = g("title").as_str().unwrap_or_default().to_string();
    let created_at = g("createdAt").as_str().unwrap_or_default().to_string();
    let last_known_pr = g("lastKnownPr");
    let pull_requests = g("pullRequests");
    let sidechat_context = g("sidechatContext");
    let sidechat_last_activity_at = g("sidechatLastActivityAt");
    let handoff = g("handoff");
    let sidechat_source = g("sidechatSourceThreadId");
    conn.execute(
        "INSERT INTO projection_threads (\
           thread_id, project_id, title, branch, worktree_path, latest_turn_id, \
           created_at, updated_at, deleted_at, runtime_mode, interaction_mode, \
           model_selection_json, handoff_json, env_mode, fork_source_thread_id, \
           associated_worktree_path, associated_worktree_branch, associated_worktree_ref, \
           archived_at, parent_thread_id, subagent_agent_id, subagent_nickname, subagent_role, \
           latest_user_message_at, pending_approval_count, pending_user_input_count, \
           has_actionable_proposed_plan, last_known_pr_json, create_branch_flow_completed, \
           sidechat_source_thread_id, is_pinned, pinned_messages_json, notes, \
           creation_source, source_thread_id, source_turn_id, gateway_operation_id, \
           gateway_operation_index, working_directory, settled_at, goal, goal_started_at, \
           goal_paused_at, goal_achievements_json, sidechat_last_activity_at, sidechat_expired_at, \
           claude_cache_review_json, latest_human_message_at, sidechat_context_json, \
           snoozed_until, snooze_reminder_at, fork_source_message_id, \
           usage_limit_recovery_source_json, usage_limit_recovery_json, \
           usage_limit_recovery_cancelled_at, usage_limit_recovery_cancelled_turn_id, \
           usage_limit_recovery_last_reset_at, pull_requests_json\
         ) VALUES (\
           ?1, ?2, ?3, ?4, ?5, NULL, ?6, ?6, NULL, ?7, ?8, ?9, ?30, ?10, ?31, \
           ?11, ?12, ?13, NULL, ?14, ?15, ?16, ?17, NULL, 0, 0, 0, ?18, ?19, \
           ?32, ?20, NULL, NULL, ?21, ?22, ?23, ?24, ?25, ?26, NULL, NULL, NULL, \
           NULL, NULL, ?27, NULL, NULL, NULL, ?28, NULL, NULL, ?33, NULL, NULL, NULL, NULL, NULL, ?29)",
        params![
            thread_id,
            project_id,
            title,
            str_or_null(&g("branch")),
            str_or_null(&g("worktreePath")),
            created_at,
            g("runtimeMode").as_str().unwrap_or("full-access"),
            g("interactionMode").as_str().unwrap_or("default"),
            g("modelSelection").to_string(),
            g("envMode").as_str().unwrap_or("local"),
            str_or_null(&g("associatedWorktreePath")),
            str_or_null(&g("associatedWorktreeBranch")),
            str_or_null(&g("associatedWorktreeRef")),
            g("parentThreadId").as_str(),
            g("subagentAgentId").as_str(),
            g("subagentNickname").as_str(),
            g("subagentRole").as_str(),
            if last_known_pr.is_null() { None } else { Some(last_known_pr.to_string()) },
            g("createBranchFlowCompleted").as_bool().unwrap_or(false) as i64,
            g("isPinned").as_bool().unwrap_or(false) as i64,
            g("creationSource").as_str(),
            g("sourceThreadId").as_str(),
            g("sourceTurnId").as_str(),
            g("gatewayOperationId").as_str(),
            g("gatewayOperationIndex").as_i64(),
            str_or_null(&g("workingDirectory")),
            if sidechat_last_activity_at.is_null() { None } else { Some(sidechat_last_activity_at.to_string().trim_matches('"').to_string()) },
            if sidechat_context.is_null() { None } else { Some(sidechat_context.to_string()) },
            if pull_requests.is_null() { "[]".to_string() } else { pull_requests.to_string() },
            if handoff.is_null() { None } else { Some(handoff.to_string()) },
            g("forkSourceThreadId").as_str(),
            str_or_null(&sidechat_source),
            g("forkSourceMessageId").as_str(),
        ],
    )
    .map_err(|e| err(format!("project thread: {e}")))?;
    if p.get("autoReview").and_then(Value::as_bool).unwrap_or(false) {
        conn.execute(
            "UPDATE projection_threads SET auto_review = 1 WHERE thread_id = ?1",
            params![thread_id],
        )
        .map_err(|e| err(format!("project auto_review: {e}")))?;
    }
    if let Some(false) = p.get("methodology").and_then(Value::as_bool) {
        conn.execute(
            "UPDATE projection_threads SET methodology = 0 WHERE thread_id = ?1",
            params![thread_id],
        )
        .map_err(|e| err(format!("project methodology: {e}")))?;
    }
    Ok(())
}

/// Upstream threadResumePreconditionViolation: the precondition holds only
/// while the thread's latest turn is exactly the recorded one. Checked inside
/// the serialized dispatch so concurrent writers cannot slip past it.
fn resume_precondition_violation(
    conn: &Connection,
    thread_id: &str,
    precondition: &Value,
) -> Result<Option<&'static str>, WsErr> {
    let recorded = precondition["recordedTurnId"].as_str();
    let at = precondition["recordedAt"].as_str().unwrap_or_default();
    let violation = conn.query_row(
        "SELECT CASE
           WHEN t.archived_at IS NOT NULL OR t.deleted_at IS NOT NULL OR
                p.project_id IS NULL OR p.deleted_at IS NOT NULL THEN 'unavailable'
           WHEN t.usage_limit_recovery_cancelled_turn_id =
                   COALESCE(?2, CASE WHEN v.requested_at >= ?3 THEN v.turn_id END)
             OR (t.usage_limit_recovery_cancelled_at >= ?3 AND
                 (t.usage_limit_recovery_cancelled_turn_id IS NULL OR
                  (?2 IS NULL AND t.usage_limit_recovery_cancelled_turn_id = v.turn_id))) THEN 'stopped'
           WHEN v.state = 'completed' AND
                (v.turn_id = ?2 OR v.completed_at IS NULL OR v.completed_at >= ?3) THEN 'completed'
           WHEN v.state <> 'completed' AND v.turn_id IS NOT ?2 AND
                (v.requested_at >= ?3 OR (?2 IS NOT NULL AND v.started_at >= ?3)) THEN 'replaced'
         END
         FROM projection_threads t
         LEFT JOIN projection_projects p ON p.project_id=t.project_id
         LEFT JOIN projection_turns v ON v.rowid=(
             SELECT rowid FROM projection_turns WHERE thread_id=t.thread_id
             AND turn_id IS NOT NULL AND turn_id<>'' ORDER BY requested_at DESC, turn_id DESC LIMIT 1)
         WHERE t.thread_id=?1",
        params![thread_id, recorded, at],
        |row| row.get::<_, Option<String>>(0),
    ).optional().map_err(|e| err(e.to_string()))?;
    Ok(match violation.as_ref().map(|reason| reason.as_deref()) {
        None | Some(Some("unavailable")) => Some("The conversation is no longer available."),
        Some(Some("stopped")) => Some("The turn was stopped."),
        Some(Some("completed")) => Some("The turn completed before it could be resumed."),
        Some(Some(_)) => Some("The thread moved on since the record."),
        Some(None) => None,
    })
}

fn current_epoch_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

fn projected_turn_state(state: &str) -> &'static str {
    match state {
        "error" => "error",
        "interrupted" => "interrupted",
        "completed" => "completed",
        _ => "running",
    }
}

fn projected_latest_turn_for_thread(
    conn: &Connection,
    thread_id: &str,
) -> Result<Option<(String, String)>, WsErr> {
    let row: Option<(Option<String>, String)> = conn
        .query_row(
            "SELECT turn_id, state FROM projection_turns \
             WHERE thread_id = ?1 AND turn_id IS NOT NULL AND turn_id <> '' \
             ORDER BY requested_at DESC, turn_id DESC LIMIT 1",
            params![thread_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(|e| err(format!("read latest turn: {e}")))?;
    Ok(row.and_then(|(turn_id, state)| {
        turn_id.map(|id| (id, projected_turn_state(&state).to_string()))
    }))
}

fn gateway_thread_has_in_flight(conn: &Connection, thread_id: &str) -> Result<bool, WsErr> {
    let session: Option<(Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT status, active_turn_id FROM projection_thread_sessions \
             WHERE thread_id = ?1",
            params![thread_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(|e| err(format!("read thread session: {e}")))?;
    if let Some((status, active_turn)) = session {
        let status = status.unwrap_or_default();
        if status == "starting" || status == "running" {
            return Ok(true);
        }
        if status != "error" && active_turn.is_some() {
            return Ok(true);
        }
    }
    Ok(projected_latest_turn_for_thread(conn, thread_id)?
        .is_some_and(|(_, state)| state == "running"))
}

fn gateway_completion_precondition_violation(
    conn: &Connection,
    thread_id: &str,
    row: &ThreadRow,
    precondition: &Value,
) -> Result<bool, WsErr> {
    let source_turn_id = precondition
        .get("sourceTurnId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let provider = precondition.get("provider").and_then(Value::as_str);
    let instance_id = precondition.get("instanceId").and_then(Value::as_str);
    let runtime_mode = precondition.get("runtimeMode").and_then(Value::as_str);
    let latest_user_message_at = precondition
        .get("latestUserMessageAt")
        .and_then(Value::as_str);
    let model_selection = row
        .model_selection_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .map(|value| {
            crate::migrations::model_selection_compat::normalize_persisted_model_selection(&value)
        });
    let model_provider = model_selection
        .as_ref()
        .and_then(|value| value.get("provider"))
        .and_then(Value::as_str);
    let model_instance_id = model_selection
        .as_ref()
        .and_then(|value| value.get("instanceId"))
        .and_then(Value::as_str);
    let cancelled_turn_id: Option<String> = conn
        .query_row(
            "SELECT usage_limit_recovery_cancelled_turn_id FROM projection_threads WHERE thread_id = ?1",
            params![thread_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| err(format!("read cancelled turn: {e}")))?
        .flatten();
    let claude_review = row.claude_cache_review.as_deref().is_some_and(|raw| {
        let trimmed = raw.trim();
        !trimmed.is_empty() && trimmed != "null"
    });
    let (pending_approvals, pending_user_inputs): (i64, i64) = conn
        .query_row(
            "SELECT COALESCE(pending_approval_count, 0), COALESCE(pending_user_input_count, 0) \
             FROM projection_threads WHERE thread_id = ?1",
            params![thread_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(|e| err(format!("read pending interaction counts: {e}")))?
        .unwrap_or((0, 0));
    let latest_turn = projected_latest_turn_for_thread(conn, thread_id)?;
    let violation = row.deleted_at.is_some()
        || row.archived_at.is_some()
        || row.snoozed_until.is_some()
        || cancelled_turn_id.as_deref() == Some(source_turn_id)
        || claude_review
        || pending_approvals > 0
        || pending_user_inputs > 0
        || gateway_thread_has_in_flight(conn, thread_id)?
        || latest_turn.as_ref().map(|(_, state)| state.as_str()) != Some("completed")
        || latest_turn.as_ref().map(|(turn_id, _)| turn_id.as_str()) != Some(source_turn_id)
        || model_provider != provider
        || model_instance_id != instance_id
        || Some(row.runtime_mode.as_str()) != runtime_mode
        || row.latest_user_message_at.as_deref() != latest_user_message_at;
    Ok(violation)
}

fn thread_turn_start(command: &Map<String, Value>) -> Result<Value, WsErr> {
    start_turn(command, None)
}

fn start_turn(command: &Map<String, Value>, mut edit: Option<sessions::Edit<'_>>) -> Result<Value, WsErr> {
    require_command_id(command)?;
    let thread_id = s(command, "threadId").ok_or_else(|| err("missing threadId"))?;
    // sourceProposedPlan: validate exactly like upstream — the plan must
    // exist on the source thread, and the source thread must share the
    // target project. Claude and Codex use the plan projection. Older ACP
    // threads may only have a turn.proposed.completed activity.
    let source_proposed_plan = command.get("sourceProposedPlan").cloned();
    if let Some(spp) = source_proposed_plan.as_ref().and_then(Value::as_object) {
        let src_thread = spp.get("threadId").and_then(Value::as_str).unwrap_or("");
        let plan_id = spp.get("planId").and_then(Value::as_str).unwrap_or("");
        let conn_v = open_state_rw()?;
        let src_project: Option<String> = conn_v
            .query_row(
                "SELECT project_id FROM projection_threads WHERE thread_id = ?1 AND deleted_at IS NULL",
                params![src_thread],
                |r| r.get(0),
            )
            .ok();
        if src_project.is_none() {
            return Err(err(format!(
                "Proposed plan '{plan_id}' does not exist on thread '{src_thread}'."
            )));
        }
        let plan_exists: bool = conn_v
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM projection_thread_proposed_plans \
                     WHERE thread_id = ?1 AND plan_id = ?2) OR EXISTS( \
                     SELECT 1 FROM projection_thread_activities \
                     WHERE thread_id = ?1 AND kind = 'turn.proposed.completed' \
                     AND json_extract(payload_json, '$.planId') = ?2)",
                params![src_thread, plan_id],
                |r| r.get::<_, i64>(0),
            )
            .map(|n| n > 0)
            .unwrap_or(false);
        if !plan_exists {
            return Err(err(format!(
                "Proposed plan '{plan_id}' does not exist on thread '{src_thread}'."
            )));
        }
        let target_project: Option<String> = conn_v
            .query_row(
                "SELECT project_id FROM projection_threads WHERE thread_id = ?1",
                params![s(command, "threadId").unwrap_or_default()],
                |r| r.get(0),
            )
            .ok();
        if src_project != target_project {
            return Err(err(format!(
                "Proposed plan '{plan_id}' belongs to thread '{src_thread}' in a different project."
            )));
        }
    }
    // Native reviews never carry prompt attachments (upstream rejects before
    // message acceptance so the caller can preserve the draft).
    if command.get("reviewTarget").is_some()
        && command
            .get("message")
            .and_then(|m| m.get("attachments"))
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
    {
        return Err(err("native review turns do not support attachments"));
    }
    // asyncUserInputResponse: upstream loads the referenced question message to
    // validate the answers, then steers the turn. With no provider runtime the
    // recorded response is best-effort: mark the question answered so the card
    // settles, then continue as a normal steer.
    let async_response = command.get("asyncUserInputResponse").cloned();
    let message = command
        .get("message")
        .and_then(Value::as_object)
        .ok_or_else(|| err("thread.turn.start missing message"))?;
    let message_id = s(message, "messageId").ok_or_else(|| err("missing message.messageId"))?;
    let text = s(message, "text").ok_or_else(|| err("missing message.text"))?;
    if text.len() > PROVIDER_SEND_TURN_MAX_INPUT_CHARS {
        return Err(err("the message exceeds the maximum message length"));
    }
    let created_at =
        s(command, "createdAt").ok_or_else(|| err("thread.turn.start missing createdAt"))?;
    let conn = open_state_rw()?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| err(e.to_string()))?;
    let row = require_thread(&conn, &thread_id)?;
    if let Some(precondition) = command
        .get("gatewayCompletionPrecondition")
        .filter(|value| value.is_object())
    {
        if gateway_completion_precondition_violation(&conn, &thread_id, &row, precondition)? {
            let detail = "The delegated wave no longer owns an idle creator thread.";
            insert_invariant_rejected_receipt(&conn, command, detail);
            return Err(err(detail));
        }
    }
    let normalized_attachments = match normalize_command_attachments(&conn, command, &thread_id) {
        Ok(value) => value,
        Err(error) => return Err(reject_attachment_invariant_with_receipt(&conn, command, error)),
    };
    if let Err(error) = validate_attachment_claim_available(&conn, command) {
        return Err(reject_attachment_invariant_with_receipt(&conn, command, error));
    }

    // Quit-resume continuations started as regular turns must satisfy the
    // same atomic precondition as thread.turn.resume, and they inherit the
    // thread's current modes rather than the planner's stale snapshot.
    let has_precondition = command.get("resumePrecondition").is_some();
    if let Some(precondition) = command.get("resumePrecondition") {
        if let Some(detail) = resume_precondition_violation(&conn, &thread_id, precondition)? {
            return Err(err(detail));
        }
    }

    let dispatch_mode = s(command, "dispatchMode").unwrap_or_else(|| "queue".into());
    let dispatch_origin = s(command, "dispatchOrigin").unwrap_or_else(|| "user".into());
    // A client may omit per-turn overrides; durable events still carry the
    // thread's current modes because replay validates them as authoritative.
    let runtime_mode = match opt(command, "runtimeMode") {
        Value::Null => json!(row.runtime_mode.clone()),
        value => value,
    };
    let interaction_mode = match opt(command, "interactionMode") {
        Value::Null => json!(row.interaction_mode.clone()),
        value => value,
    };
    let _ = has_precondition;
    if let Some(ms) = command.get("modelSelection").filter(|v| v.is_object()) {
        validate_selected_provider_instance(ms)?;
    } else if let Some(ms) = row
        .model_selection_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .filter(|value| value.is_object())
    {
        // Follow-ups often omit modelSelection. The durable thread selection is
        // still the provider account being reused and must stop once disabled.
        validate_selected_provider_instance(&ms)?;
    }
    let active_provider: Option<String> = command
        .get("modelSelection")
        .and_then(|m| m.get("provider"))
        .and_then(Value::as_str)
        .map(String::from)
        .or_else(|| {
            conn.query_row(
                "SELECT provider_name FROM projection_thread_sessions                  WHERE thread_id = ?1",
                params![thread_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .ok()
            .flatten()
        })
        .or_else(|| {
            conn.query_row(
                "SELECT json_extract(model_selection_json, '$.provider')                  FROM projection_threads WHERE thread_id = ?1",
                params![thread_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .ok()
            .flatten()
        });
    let provider_turn_live = crate::acp_runner::has_running_turn(&thread_id)
        || crate::codex_runner::has_running_turn(&thread_id)
        || crate::claude_runner::has_running_turn(&thread_id)
        || crate::opencode_runner::has_running_turn(&thread_id)
        || crate::pi_runner::has_running_turn(&thread_id)
        || crate::commandcode_runner::has_running_turn(&thread_id);
    // Upstream ProviderCommandReactor cold-cache preflight: only direct user
    // sends (never steers, queued work, agents, automations, or /compact) are
    // held when the live Claude cache evidence is both large and long idle.
    let claude_cache_hold_assessment: Option<Value> = if row.parent_thread_id.is_none()
        && row.claude_cache_review.is_none()
        && dispatch_mode != "steer"
        && dispatch_origin == "user"
        && active_provider.as_deref() == Some("claudeAgent")
        && !provider_turn_live
        && {
            let trimmed = text.trim();
            trimmed != "/compact"
                && !trimmed
                    .strip_prefix("/compact")
                    .is_some_and(|rest| rest.chars().next().is_some_and(char::is_whitespace))
        }
        && crate::server_settings::current()
            .pointer("/providers/claudeAgent/confirmColdCacheResume")
            .and_then(Value::as_bool)
            .unwrap_or(true)
    {
        let fallback_selection = row
            .model_selection_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .filter(|value| value.is_object());
        let selected_model = command
            .get("modelSelection")
            .filter(|value| value.is_object())
            .or(fallback_selection.as_ref())
            .and_then(|selection| selection.get("model"))
            .and_then(Value::as_str);
        claude_cache_observation_for_thread(&conn, &thread_id)
            .filter(|observation| {
                selected_model.is_none_or(|model| {
                    model.is_empty()
                        || observation
                            .get("model")
                            .and_then(Value::as_str)
                            .is_none_or(|observed| observed == model)
                })
            })
            .and_then(|observation| {
                let (state, _idle_seconds, requires_confirmation) =
                    assess_claude_cache(&observation, current_epoch_ms());
                if !requires_confirmation {
                    return None;
                }
                let mut assessed = observation.as_object().cloned().unwrap_or_default();
                assessed.insert("state".into(), json!(state));
                Some(Value::Object(assessed))
            })
    } else {
        None
    };
    // Codex app-server and Claude streaming-input both accept native mid-turn
    // input. Unsupported steers queue and interrupt the active turn instead
    // of spawning a parallel provider turn.
    let native_steer = dispatch_mode == "steer"
        && provider_turn_live
        && matches!(
            active_provider.as_deref(),
            Some("codex" | "claudeAgent" | "pi" | "opencode" | "devin" | "devinCloud")
        );
    let should_queue = row.parent_thread_id.is_none()
        && (row.claude_cache_review.is_some() || (provider_turn_live && !native_steer));
    if edit.is_some() && (should_queue || provider_turn_live || claude_cache_hold_assessment.is_some()) {
        return Err(err("Finish the current turn or cache review before editing."));
    }
    let starts_new_turn = !native_steer;
    let direct_turn_start = dispatch_mode != "steer"
        && !should_queue
        && row.parent_thread_id.is_none();
    let (usage_recovery_enabled, usage_recovery_epoch) = if direct_turn_start {
        crate::server_settings::usage_limit_recovery_policy()
    } else {
        (false, 0)
    };

    let mut events = edit.as_mut().map(|e| std::mem::take(&mut e.events)).unwrap_or_default();
    if direct_turn_start && !usage_recovery_enabled {
        let has_source = conn
            .query_row(
                "SELECT usage_limit_recovery_source_json FROM projection_threads WHERE thread_id = ?1",
                params![thread_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .ok()
            .flatten()
            .map(|raw| matches!(serde_json::from_str::<Value>(&raw), Ok(value) if !value.is_null()))
            .unwrap_or(false);
        if has_source {
            events.push(out_event(
                "thread.meta-updated",
                &thread_id,
                &created_at,
                json!({
                    "threadId": thread_id,
                    "usageLimitRecoverySource": null,
                    "updatedAt": created_at,
                }),
            ));
        }
    }
    if dispatch_origin == "user"
        && (row.snoozed_until.is_some() || row.snooze_reminder_at.is_some())
    {
        events.push(out_event(
            "thread.meta-updated",
            &thread_id,
            &created_at,
            json!({
                "threadId": thread_id,
                "snoozedUntil": null,
                "snoozeReminderAt": null,
                "updatedAt": created_at,
            }),
        ));
    }

    let mut mp = Map::new();
    mp.insert("threadId".into(), json!(thread_id));
    mp.insert("messageId".into(), json!(message_id));
    mp.insert("role".into(), json!("user"));
    mp.insert("text".into(), json!(text));
    let message_attachments = normalized_attachments
        .unwrap_or_else(|| message.get("attachments").cloned().unwrap_or(json!([])));
    mp.insert("attachments".into(), message_attachments.clone());
    if let Some(v) = message.get("skills") {
        mp.insert("skills".into(), v.clone());
    }
    if let Some(v) = message.get("mentions") {
        mp.insert("mentions".into(), v.clone());
    }
    mp.insert("dispatchMode".into(), json!(dispatch_mode));
    mp.insert("dispatchOrigin".into(), json!(dispatch_origin));
    mp.insert("startsNewTurn".into(), json!(starts_new_turn));
    mp.insert("turnId".into(), Value::Null);
    mp.insert("streaming".into(), json!(false));
    mp.insert("source".into(), json!("native"));
    mp.insert("createdAt".into(), json!(created_at));
    mp.insert("updatedAt".into(), json!(created_at));
    let mut async_answer_index: Option<usize> = None;
    if let Some(resp) = async_response.as_ref().and_then(Value::as_object) {
        if let Some(question_message_id) = s(resp, "messageId") {
            let answers = resp.get("answers").cloned().unwrap_or(json!([]));
            async_answer_index = Some(events.len());
            events.push(out_event(
                "thread.async-user-input-answered",
                &thread_id,
                &created_at,
                json!({
                    "threadId": thread_id,
                    "messageId": question_message_id,
                    "response": {
                        "messageId": message_id,
                        "answers": answers,
                    },
                }),
            ));
        }
    }
    let message_event = out_event(
        "thread.message-sent",
        &thread_id,
        &created_at,
        Value::Object(mp),
    );
    let message_event_id = message_event.event_id.clone();
    events.push(message_event);

    // A non-queued turn moves the session to 'starting' and applies the
    // turn's runtimeMode to the session row — upstream's starting
    // session-set. The ACP runner reads it back for session/set_mode and
    // re-emits it on its own session-set events; queued turns do the same
    // when dispatch-queued runs them.
    let start_provider: Option<String> = if should_queue || native_steer {
        None
    } else {
        active_provider.clone()
    };
    let selection = command.get("modelSelection").filter(|value| value.is_object()).cloned()
        .or_else(|| row.model_selection_json.as_deref().and_then(|raw| serde_json::from_str::<Value>(raw).ok()));
    let start_instance = selection.as_ref()
        .filter(|model| model["provider"].as_str() == start_provider.as_deref())
        .and_then(|model| model["instanceId"].as_str())
        .filter(|id| !id.is_empty())
        .or(start_provider.as_deref());
    let starting_ev = if should_queue {
        None
    } else {
        let mut ev = out_event(
            "thread.session-set",
            &thread_id,
            &created_at,
            json!({
                "threadId": thread_id,
                "session": {
                    "threadId": thread_id,
                    "status": "starting",
                    "providerName": start_provider.as_deref(),
                    "providerInstanceId": start_instance,
                    "runtimeMode": runtime_mode.clone(),
                    "activeTurnId": null,
                    "lastError": null,
                    "updatedAt": created_at,
                }
            }),
        );
        ev.causation_event_id = Some(message_event_id.clone());
        Some(ev)
    };

    let mut tp = Map::new();
    tp.insert("threadId".into(), json!(thread_id));
    tp.insert("messageId".into(), json!(message_id));
    if let Some(v) = command.get("modelSelection") {
        tp.insert("modelSelection".into(), v.clone());
    }
    if let Some(v) = command.get("providerOptions") {
        if let Some(environment) = v
            .pointer("/claudeAgent/environment")
            .filter(|environment| environment.is_object())
        {
            store_transient_claude_environment(&thread_id, &message_id, environment);
        }
        tp.insert("providerOptions".into(), sanitize_provider_options(v));
    }
    if let Some(v) = command.get("computerControlMode") {
        tp.insert("computerControlMode".into(), v.clone());
    }
    tp.insert(
        "assistantDeliveryMode".into(),
        command
            .get("assistantDeliveryMode")
            .cloned()
            .unwrap_or(json!("streaming")),
    );
    tp.insert("dispatchMode".into(), json!(dispatch_mode));
    tp.insert("dispatchOrigin".into(), json!(dispatch_origin));
    tp.insert("runtimeMode".into(), runtime_mode.clone());
    tp.insert("interactionMode".into(), interaction_mode.clone());
    if let Some(v) = command.get("sourceProposedPlan") {
        tp.insert("sourceProposedPlan".into(), v.clone());
    }
    if let Some(v) = command.get("reviewTarget") {
        tp.insert("reviewTarget".into(), v.clone());
    }
    tp.insert("createdAt".into(), json!(created_at));
    let mut turn_event = out_event(
        if should_queue {
            "thread.turn-queued"
        } else {
            "thread.turn-start-requested"
        },
        &thread_id,
        &created_at,
        Value::Object(tp),
    );
    turn_event.causation_event_id = starting_ev
        .as_ref()
        .map(|e| e.event_id.clone())
        .or(Some(message_event_id));
    if let Some(ev) = starting_ev {
        events.push(ev);
    }
    let interrupt_after_queue = should_queue
        && dispatch_mode == "steer"
        && row.claude_cache_review.is_none()
        && provider_turn_live;
    let queued_turn_event_id = turn_event.event_id.clone();
    let turn_event_index = events.len();
    events.push(turn_event);
    if interrupt_after_queue {
        let mut interrupt_ev = out_event(
            "thread.turn-interrupt-requested",
            &thread_id,
            &created_at,
            json!({
                "threadId": thread_id,
                "createdAt": created_at,
            }),
        );
        interrupt_ev.causation_event_id = Some(queued_turn_event_id.clone());
        events.push(interrupt_ev);
    }

    // Keep the receipt, rollback, and replacement message in one SQLite transaction.
    let tx = rusqlite::Transaction::new_unchecked(&conn, rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| err(e.to_string()))?;
    let receipt = edit.as_ref().map_or(command, |e| e.command);
    if let Some(replay) = command_receipt_verdict_on(&tx, receipt)? {
        return Ok(replay);
    }
    if thread_has_revert_in_progress(&tx, &thread_id)? {
        return Err(err("A checkpoint revert is in progress."));
    }
    if let Some(edit) = &edit {
        if thread_has_in_flight(&tx, &thread_id)? || sessions::revision(&tx, &thread_id)? != edit.revision {
            return Err(err("This conversation changed. Review the latest message before editing."));
        }
    } else if let Err(error) = claim_attachments_for_accepted_command(&tx, command) {
        drop(tx);
        return Err(reject_attachment_invariant_with_receipt(&conn, command, error));
    }
    let patch = match &edit {
        Some(edit) => rollback::edit_workspace(&tx, &thread_id, &edit.removed)?,
        None => None,
    };
    if start_provider.as_deref() == Some("claudeAgent") {
        synchronize_claude_launch_binding(&tx, &thread_id, selection.as_ref(), &iso_now_ms())?;
    }
    let seq = append_events(&tx, &events, receipt)?;
    if let Some(edit) = &edit {
        let rollback_seq = seq - events.len() as i64 + 2;
        rollback::prune_tail(&tx, &thread_id, &message_id, &edit.removed, rollback_seq, &created_at, true)?;
    }
    let turn_event_sequence =
        seq - (events.len() as i64 - 1 - turn_event_index as i64);
    let prior_context = if !should_queue && !native_steer && claude_cache_hold_assessment.is_none() {
        rollback_context::for_next_turn(&tx, &thread_id, &message_id, &text, turn_event_sequence)?
    } else {
        None
    };
    if let (Some(resp), Some(index)) = (
        async_response.as_ref().and_then(Value::as_object),
        async_answer_index,
    ) {
        if let Some(question_message_id) = s(resp, "messageId") {
            let answers = resp.get("answers").cloned().unwrap_or(json!([]));
            let response = json!({ "messageId": message_id, "answers": answers });
            let response_sequence = seq - (events.len() as i64 - 1 - index as i64);
            conn.execute(
                "UPDATE projection_thread_messages \
                 SET async_user_input_json = json_set(async_user_input_json, '$.response', json(?3), '$.responseSequence', ?4) \
                 WHERE thread_id=?1 AND message_id=?2 AND async_user_input_json IS NOT NULL",
                params![thread_id, question_message_id, response.to_string(), response_sequence],
            )
            .map_err(|e| err(format!("record async-user-input response sequence: {e}")))?;
        }
    }

    // --- projection: message row + thread shell fields ---------------------
    conn.execute(
        "INSERT OR REPLACE INTO projection_thread_messages \
         (message_id, thread_id, turn_id, role, text, is_streaming, created_at, updated_at, \
          attachments_json, source, skills_json, mentions_json, dispatch_mode, dispatch_origin, \
          starts_new_turn) \
         VALUES (?1, ?2, NULL, 'user', ?3, 0, ?4, ?4, ?5, 'native', ?6, ?7, ?8, ?9, ?10)",
        params![
            message_id,
            thread_id,
            text,
            created_at,
            message_attachments.to_string(),
            message.get("skills").map(|v| v.to_string()),
            message.get("mentions").map(|v| v.to_string()),
            dispatch_mode,
            dispatch_origin,
            starts_new_turn as i64,
        ],
    )
    .map_err(|e| err(format!("insert message: {e}")))?;

    let mut sets: Vec<(&'static str, Value)> = Vec::new();
    let created_v = json!(created_at);
    if row
        .latest_user_message_at
        .as_deref()
        .map_or(true, |v| v < created_at.as_str())
    {
        sets.push(("latest_user_message_at", created_v.clone()));
    }
    if dispatch_origin == "user"
        && row
            .latest_human_message_at
            .as_deref()
            .map_or(true, |v| v < created_at.as_str())
    {
        sets.push(("latest_human_message_at", created_v.clone()));
    }
    if row.updated_at.as_str() < created_at.as_str() {
        sets.push(("updated_at", created_v.clone()));
    }
    if dispatch_origin != "automation" {
        if !runtime_mode.is_null() {
            sets.push(("runtime_mode", runtime_mode.clone()));
        }
        if !interaction_mode.is_null() {
            sets.push(("interaction_mode", interaction_mode.clone()));
        }
    }
    // Fresh thread (no turn, no session): adopt the requested model selection.
    if (row.latest_turn_id.is_none() || edit.is_some())
        && let Some(ms) = command.get("modelSelection").filter(|v| v.is_object())
    {
        sets.push(("model_selection_json", json!(ms.to_string())));
    }
    if events.iter().any(|e| e.event_type == "thread.meta-updated") {
        sets.push(("snoozed_until", Value::Null));
        sets.push(("snooze_reminder_at", Value::Null));
    }
    update_projection(&conn, &thread_id, &sets)?;

    let reserve_turn = || -> Result<(), WsErr> {
        conn.execute(
            "DELETE FROM projection_turns \
             WHERE thread_id = ?1 AND turn_id IS NULL AND state = 'pending' \
               AND checkpoint_turn_count IS NULL",
            params![thread_id],
        )
        .map_err(|e| err(format!("clear pending turn: {e}")))?;
        conn.execute(
            "INSERT INTO projection_turns \
             (thread_id, turn_id, pending_message_id, source_proposed_plan_thread_id, \
              source_proposed_plan_id, assistant_message_id, state, requested_at, started_at, \
              completed_at, started_without_git_workspace, checkpoint_turn_count, checkpoint_ref, \
              checkpoint_status, checkpoint_files_json) \
             VALUES (?1, NULL, ?2, ?3, ?4, NULL, 'pending', ?5, NULL, NULL, 0, NULL, NULL, NULL, '[]')",
            params![
                thread_id,
                message_id,
                command
                    .get("sourceProposedPlan")
                    .and_then(|v| v.get("threadId"))
                    .and_then(Value::as_str),
                command
                    .get("sourceProposedPlan")
                    .and_then(|v| v.get("planId"))
                    .and_then(Value::as_str),
                created_at,
            ],
        )
        .map_err(|e| err(format!("insert pending turn: {e}")))?;
        conn.execute(
            "INSERT OR REPLACE INTO projection_thread_sessions \
             (thread_id, status, provider_name, provider_session_id, provider_thread_id, \
              active_turn_id, last_error, updated_at, runtime_mode, provider_instance_id) \
             VALUES (?1, 'starting', ?2, NULL, NULL, NULL, NULL, ?3, ?4, ?5)",
            params![
                thread_id,
                start_provider,
                created_at,
                runtime_mode.as_str().unwrap_or(&row.runtime_mode),
                start_instance,
            ],
        )
        .map_err(|e| err(e.to_string()))?;
        Ok(())
    };
    if edit.is_some() {
        reserve_turn()?;
    }
    if let Some(patch) = &patch {
        patch.apply(false)?;
    }
    if let Err(failure) = tx.commit() {
        if let Some(patch) = &patch {
            patch.apply(true).map_err(|recovery| err(format!(
                "Edit failed ({failure}). Failed to put back the original changes: {}", recovery.0
            )))?;
        }
        return Err(err(failure.to_string()));
    }
    if edit.is_some() {
        drop_parked_provider_resources(&thread_id);
    }
    crate::orchestration_reads::notify_domain_event();
    let mut cache_review_created = false;
    if let Some(assessment) = claude_cache_hold_assessment {
        let review_created_at = crate::todo::iso_now_ms();
        let review_id = format!(
            "claude-cache:{}:{}",
            queued_turn_event_id,
            uuid_v4()
        );
        let mut review = Map::new();
        review.insert("reviewId".into(), json!(review_id.clone()));
        review.insert("messageId".into(), json!(message_id));
        // The non-queued start request is the final journaled event in this
        // command, so commit_events' returned rowid is its source sequence.
        review.insert("sourceEventSequence".into(), json!(seq));
        review.insert("assessment".into(), assessment);
        review.insert("status".into(), json!("pending"));
        review.insert("requestedAt".into(), json!(created_at));
        if let Some(plan) = command.get("sourceProposedPlan") {
            review.insert("sourceProposedPlan".into(), plan.clone());
        }
        review.insert("createdAt".into(), json!(review_created_at));
        let existing_session = conn
            .query_row(
                "SELECT provider_session_id, provider_thread_id, provider_instance_id                  FROM projection_thread_sessions WHERE thread_id = ?1",
                params![thread_id],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .ok()
            .unwrap_or((None, None, None));
        let mut hold = Map::new();
        hold.insert("sourceEventSequence".into(), json!(seq));
        hold.insert(
            "session".into(),
            json!({
                "threadId": thread_id,
                "runtimeMode": runtime_mode.clone(),
                "providerName": active_provider.clone(),
                "providerSessionId": existing_session.0,
                "providerThreadId": existing_session.1,
                "providerInstanceId": existing_session.2,
                "status": "ready",
                "lastError": null,
                "activeTurnId": null,
                "updatedAt": review_created_at,
            }),
        );
        let mut hold_command = Map::new();
        hold_command.insert(
            "commandId".into(),
            json!(format!("server:claude-cache-hold:{review_id}")),
        );
        hold_command.insert("threadId".into(), json!(thread_id));
        hold_command.insert("review".into(), Value::Object(review));
        hold_command.insert("hold".into(), Value::Object(hold));
        hold_command.insert("createdAt".into(), json!(review_created_at));
        match claude_cache_set(&hold_command) {
            Ok(_) => cache_review_created = true,
            Err(error) => eprintln!(
                "orchestration: failed to hold Claude cache review for {thread_id}: {}",
                error.0
            ),
        }
    }

    if direct_turn_start && usage_recovery_enabled && !cache_review_created {
        dispatch_usage_limit_admission(
            &conn,
            &thread_id,
            &format!("ul-admit:{queued_turn_event_id}"),
            seq,
            usage_recovery_epoch,
            None,
        );
    }

    if interrupt_after_queue {
        cancel_any_provider_turn(&thread_id);
    }
    if native_steer {
        // A native steer rides the live turn, so bind its delivery mode to the
        // active tracker immediately: switching to streaming flushes any text
        // the buffered turn is still holding (upstream processDomainEvent).
        let steer_delivery_mode = command
            .get("assistantDeliveryMode")
            .and_then(Value::as_str)
            .unwrap_or("streaming");
        if let Err(error) = crate::acp_runner::apply_assistant_delivery_mode_for_steer(
            &conn,
            &thread_id,
            steer_delivery_mode,
        ) {
            eprintln!(
                "orchestration: steering delivery mode flush failed for {thread_id}: {}",
                error.0
            );
        }
        let delivered = match active_provider.as_deref() {
            Some("codex") => crate::codex_runner::steer_turn(&thread_id, &text),
            Some("pi") => crate::pi_runner::steer_turn(&thread_id, &text),
            Some("claudeAgent") => crate::claude_runner::steer_turn(&thread_id, &text),
            Some("opencode") => crate::opencode_runner::steer_turn(&thread_id, &text),
            Some("devin") | Some("devinCloud") => crate::acp_runner::steer_turn(&thread_id, &text),
            _ => false,
        };
        if !delivered {
            return Err(err(
                "failed to deliver steering message to the active provider turn",
            ));
        }
    }

    // Drive a real provider turn unless the message queued or rode the live turn.
    if !should_queue && !native_steer && !cache_review_created {
        if edit.is_none() {
            reserve_turn()?;
        }
        let provider = start_provider;
        if provider_turn_dispatch_available() {
            let (start_text, claimed) = append_completion_context(
                &conn,
                &thread_id,
                &message_id,
                &text,
                turn_event_sequence,
                &dispatch_origin,
                &dispatch_mode,
                command.get("reviewTarget"),
            );
            let start_text = match prior_context {
                Some(context) => rollback_context::wrap(&context, &start_text),
                None => start_text,
            };
            let accepted = if provider.as_deref().is_some_and(provider_supports_runner) {
                let cwd = crate::checkpointing::workspace(&conn, &thread_id);
                match (provider.as_deref(), cwd) {
                    (Some(pname), Some(cwd)) => start_provider_turn(
                        pname,
                        thread_id.clone(),
                        message_id.clone(),
                        start_text,
                        cwd,
                    ),
                    _ => false,
                }
            } else {
                false
            };
            if claimed {
                settle_send_completion_context(&conn, turn_event_sequence, accepted);
            }
        }
    }

    Ok(json!({ "sequence": seq }))
}

/// `thread.turn.resume`: hidden continuation after a restart, ported from
/// upstream quitResume planQuitResumeTurns. No chat message is written; the
/// provider receives only the continuation prompt. The optional
/// resumePrecondition (`recordedTurnId`) is enforced atomically here: the
/// resume is refused when the thread moved on since the record was written.
fn thread_turn_resume(command: &Map<String, Value>) -> Result<Value, WsErr> {
    let command_id = require_command_id(command)?;
    let thread_id = s(command, "threadId").ok_or_else(|| err("missing threadId"))?;
    let continuation = s(command, "continuationPrompt")
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| {
            "Synara was closed while this chat was still running. Continue where you left off."
                .into()
        });
    let created_at = s(command, "createdAt").unwrap_or_else(iso_now_ms);
    let conn = open_state_rw()?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| err(e.to_string()))?;
    let row = require_thread(&conn, &thread_id)?;
    if row.archived_at.is_some() {
        return Err(err(format!("Thread '{thread_id}' is archived.")));
    }
    if row.claude_cache_review.is_some() || cache_reviewed_interrupted_turn(&conn, &thread_id) {
        return Err(err(format!(
            "Thread '{thread_id}' has a pending Claude cache review."
        )));
    }
    let (recovery_raw, source_raw): (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT usage_limit_recovery_json, usage_limit_recovery_source_json \
             FROM projection_threads WHERE thread_id = ?1",
            params![thread_id],
            |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, Option<String>>(1)?,
                ))
            },
        )
        .ok()
        .unwrap_or((None, None));
    let recovery: Value = recovery_raw
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or(Value::Null);
    let recovery_resuming = recovery.get("state").and_then(Value::as_str) == Some("resuming");
    let recovery_id = recovery
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_string);
    let (usage_recovery_enabled, usage_recovery_epoch) =
        crate::server_settings::usage_limit_recovery_policy();
    if recovery_resuming
        && (!usage_recovery_enabled
            || !crate::usage_limit::policy_epoch_matches(
                &recovery.get("policyEpoch").cloned().unwrap_or(Value::Null),
                &json!(usage_recovery_epoch),
            ))
    {
        let mut cancel = Map::new();
        cancel.insert("type".into(), json!("thread.usage-limit.cancel"));
        cancel.insert(
            "commandId".into(),
            json!(format!("ul-cancel-delivery:{command_id}")),
        );
        cancel.insert("threadId".into(), json!(thread_id));
        if let Some(recovery_id) = recovery_id.clone() {
            cancel.insert("recoveryId".into(), json!(recovery_id));
        }
        cancel.insert("createdAt".into(), json!(iso_now_ms()));
        let _ = usage_limit_dispatch_with_conn(&conn, &cancel);
        return Err(err("The automatic continuation was cancelled before delivery."));
    }
    let has_source = source_raw
        .as_deref()
        .map(|raw| matches!(serde_json::from_str::<Value>(raw), Ok(value) if !value.is_null()))
        .unwrap_or(false);
    if thread_has_in_flight(&conn, &thread_id)? {
        return Err(err(format!(
            "Thread '{thread_id}' already has a turn in flight."
        )));
    }
    let provider_turn_live = crate::acp_runner::has_running_turn(&thread_id)
        || crate::codex_runner::has_running_turn(&thread_id)
        || crate::claude_runner::has_running_turn(&thread_id)
        || crate::opencode_runner::has_running_turn(&thread_id)
        || crate::pi_runner::has_running_turn(&thread_id)
        || crate::commandcode_runner::has_running_turn(&thread_id);
    if provider_turn_live {
        return Err(err(format!(
            "Thread '{thread_id}' already has a turn in flight."
        )));
    }
    // Precondition: the thread must not have moved on since the record.
    if let Some(precondition) = command.get("resumePrecondition") {
        if let Some(detail) = resume_precondition_violation(&conn, &thread_id, precondition)? {
            return Err(err(detail));
        }
    }
    let runtime_mode = s(command, "runtimeMode")
        .or_else(|| {
            conn.query_row(
                "SELECT runtime_mode FROM projection_threads WHERE thread_id = ?1",
                params![thread_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .ok()
            .flatten()
        })
        .unwrap_or_else(|| "full-access".into());
    let provider: Option<String> = conn
        .query_row(
            "SELECT provider_name FROM projection_thread_sessions WHERE thread_id = ?1",
            params![thread_id],
            |r| r.get::<_, Option<String>>(0),
        )
        .ok()
        .flatten()
        .or_else(|| {
            conn.query_row(
                "SELECT json_extract(model_selection_json, '$.provider') FROM projection_threads WHERE thread_id = ?1",
                params![thread_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .ok()
            .flatten()
        });
    let Some(provider) = provider else {
        return Err(err(format!(
            "Thread '{thread_id}' has no provider to resume with."
        )));
    };
    // Quota failover: the reactor restarts the turn on the configured
    // fallback provider instead of the dead one.
    let provider = s(command, "providerOverride")
        .filter(|p| !p.trim().is_empty())
        .unwrap_or(provider);
    let supported = crate::codex_runner::supports_provider(&provider)
        || crate::claude_runner::supports_provider(&provider)
        || crate::opencode_runner::supports_provider(&provider)
        || crate::pi_runner::supports_provider(&provider)
        || crate::commandcode_runner::supports_provider(&provider)
        || crate::acp_runner::supports_provider(&provider);
    if !supported {
        return Err(err(format!("Provider '{provider}' cannot resume turns.")));
    }
    let (working_directory, project_root) = usage_limit_workspace_scope(&conn, &thread_id);
    let Some(cwd) = working_directory.clone().or_else(|| project_root.clone()) else {
        return Err(err(format!(
            "Thread '{thread_id}' has no workspace to resume in."
        )));
    };
    if recovery_resuming {
        let (model_selection_raw, interaction_mode): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT model_selection_json, interaction_mode \
                 FROM projection_threads WHERE thread_id = ?1",
                params![thread_id],
                |r| {
                    Ok((
                        r.get::<_, Option<String>>(0)?,
                        r.get::<_, Option<String>>(1)?,
                    ))
                },
            )
            .unwrap_or((None, None));
        let model_selection: Value = model_selection_raw
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or(Value::Null);
        let actual_provider = model_selection.get("provider").and_then(Value::as_str);
        let actual_instance = model_selection
            .get("instanceId")
            .and_then(Value::as_str)
            .or(actual_provider);
        let actual_model = model_selection.get("model").and_then(Value::as_str);
        let expected_provider = recovery.get("provider").and_then(Value::as_str);
        let expected_instance = recovery.get("providerInstanceId").and_then(Value::as_str);
        let expected_model = recovery.get("model").and_then(Value::as_str);
        let expected_binding = recovery.get("bindingKey").and_then(Value::as_str);
        let model_matches = actual_provider == expected_provider
            && actual_instance == expected_instance
            && actual_model == expected_model
            && interaction_mode.as_deref() != Some("plan");
        let binding_matches = model_matches
            && expected_binding.is_some_and(|expected| {
                usage_limit_recovery_binding_key(
                    expected_provider.unwrap_or(""),
                    expected_instance.unwrap_or(""),
                    working_directory.as_deref(),
                    project_root.as_deref(),
                )
                .as_deref()
                    == Some(expected)
            });
        if !binding_matches {
            let mut cancel = Map::new();
            cancel.insert("type".into(), json!("thread.usage-limit.cancel"));
            cancel.insert(
                "commandId".into(),
                json!(format!("ul-cancel-delivery:{command_id}")),
            );
            cancel.insert("threadId".into(), json!(thread_id));
            if let Some(recovery_id) = recovery_id.clone() {
                cancel.insert("recoveryId".into(), json!(recovery_id));
            }
            cancel.insert("createdAt".into(), json!(iso_now_ms()));
            let _ = usage_limit_dispatch_with_conn(&conn, &cancel);
            return Err(err(
                "The automatic continuation was cancelled before delivery.",
            ));
        }
    }
    let message_id = format!("resume-{command_id}");
    let starting_ev = out_event(
        "thread.session-set",
        &thread_id,
        &created_at,
        json!({
            "threadId": thread_id,
            "session": {
                "threadId": thread_id,
                "status": "starting",
                "providerName": provider,
                "runtimeMode": runtime_mode,
                "activeTurnId": null,
                "lastError": null,
                "updatedAt": created_at,
            }
        }),
    );
    let mut turn_ev = out_event(
        "thread.turn-start-requested",
        &thread_id,
        &created_at,
        json!({
            "threadId": thread_id,
            "messageId": message_id,
            "dispatchMode": "queue",
            "dispatchOrigin": "quit-resume",
            "runtimeMode": runtime_mode,
            "resumePrecondition": command.get("resumePrecondition").cloned().unwrap_or(Value::Null),
            "hiddenContinuation": true,
            "createdAt": created_at,
        }),
    );
    turn_ev.causation_event_id = Some(starting_ev.event_id.clone());
    let mut events = Vec::new();
    if !usage_recovery_enabled && has_source {
        events.push(out_event(
            "thread.meta-updated",
            &thread_id,
            &created_at,
            json!({
                "threadId": thread_id,
                "usageLimitRecoverySource": null,
                "updatedAt": created_at,
            }),
        ));
    }
    events.push(starting_ev);
    events.push(turn_ev);
    if provider == "claudeAgent" {
        let selection = row
            .model_selection_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .filter(|value| value.is_object());
        synchronize_claude_launch_binding(
            &conn,
            &thread_id,
            selection.as_ref(),
            &iso_now_ms(),
        )?;
    }
    let seq = commit_events(&conn, &events, command)?;
    conn.execute(
        "INSERT OR REPLACE INTO projection_thread_sessions          (thread_id, status, provider_name, provider_session_id, provider_thread_id,           active_turn_id, last_error, updated_at, runtime_mode)          VALUES (?1, 'starting', ?2, NULL, NULL, NULL, NULL, ?3, ?4)",
        params![thread_id, provider, created_at, runtime_mode],
    )
    .map_err(|e| err(e.to_string()))?;
    if row.parent_thread_id.is_none() && usage_recovery_enabled {
        dispatch_usage_limit_admission(
            &conn,
            &thread_id,
            &format!("ul-admit-resume:{command_id}"),
            seq,
            usage_recovery_epoch,
            if recovery_resuming {
                recovery_id.as_deref()
            } else {
                None
            },
        );
    }
    if crate::codex_runner::supports_provider(&provider) {
        crate::codex_runner::start_turn(thread_id.clone(), message_id, continuation, cwd);
    } else if crate::claude_runner::supports_provider(&provider) {
        crate::claude_runner::start_turn(thread_id.clone(), message_id, continuation, cwd);
    } else if crate::opencode_runner::supports_provider(&provider) {
        crate::opencode_runner::start_turn(thread_id.clone(), message_id, continuation, cwd);
    } else if crate::pi_runner::supports_provider(&provider) {
        crate::pi_runner::start_turn(thread_id.clone(), message_id, continuation, cwd);
    } else if crate::commandcode_runner::supports_provider(&provider) {
        crate::commandcode_runner::start_turn(thread_id.clone(), message_id, continuation, cwd);
    } else {
        crate::acp_runner::start_turn(provider, thread_id.clone(), message_id, continuation, cwd);
    }
    let _ = row;
    Ok(json!({ "sequence": seq }))
}

/// crate-internal re-exports for the quota-failover reactor (kept narrow on
/// purpose: the reactor must not reach into engine internals beyond these).
pub fn open_state_rw_pub() -> Result<rusqlite::Connection, WsErr> {
    open_state_rw()
}

pub fn iso_now_ms_pub() -> String {
    iso_now_ms()
}

pub fn thread_turn_resume_pub(command: &Map<String, Value>) -> Result<Value, WsErr> {
    thread_turn_resume(command)
}

/// Oversized goals would blow up every provider turn (the persisted goal is
/// injected into each prompt), so past the inline threshold the full text is
/// materialized to a per-thread file and the stored goal becomes a short
/// "read this file" reference — one immutable file per command so a rejected
/// update can never overwrite a live reference.
const THREAD_GOAL_INLINE_MAX_CHARS: usize = 1_000;

fn sha256_hex(input: &str) -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    // Bounded lowercase segment; collision resistance here only needs to
    // separate ids inside one directory, not survive adversarial input.
    let mut h1 = DefaultHasher::new();
    input.hash(&mut h1);
    let mut h2 = DefaultHasher::new();
    (input.len(), input).hash(&mut h2);
    format!("{:016x}{:016x}", h1.finish(), h2.finish())
}

fn materialize_thread_goal(thread_id: &str, command_id: &str, goal: &str) -> Option<String> {
    let dir = std::path::PathBuf::from(crate::todo::state_dir())
        .join("thread-goals")
        .join(sha256_hex(thread_id));
    if std::fs::create_dir_all(&dir).is_err() {
        return None;
    }
    let file = dir.join(format!("goal-{}.md", sha256_hex(command_id)));
    std::fs::write(&file, goal).ok()?;
    Some(file.to_string_lossy().into_owned())
}

fn goal_file_reference(path: &str) -> String {
    format!("Read this file: {path}")
}

/// Upstream `commandInvariants.ts`: Delegation Stop uses the ordinary durable
/// interrupt event with a turn-bound target.
pub(crate) const MATE_DELEGATION_STOP_COMMAND_PREFIX: &str = "mates:exact-turn-stop:";

fn is_mate_delegation_stop_command(command_id: &str) -> bool {
    command_id.starts_with(MATE_DELEGATION_STOP_COMMAND_PREFIX)
}

fn is_exact_mate_delegation_turn_stop(command_id: &str, turn_id: Option<&str>) -> bool {
    turn_id.is_some() && is_mate_delegation_stop_command(command_id)
}

/// Upstream `interruptProviderTurn`: a turn-targeted interrupt only controls the
/// exact active provider turn. A stale or mismatched `turnId` is a safe no-op,
/// while a `thread.turn.interrupt` without `turnId` keeps cancelling the
/// thread's active turn as before.
fn should_cancel_active_turn(
    conn: &Connection,
    thread_id: &str,
    requested_turn_id: Option<&str>,
) -> bool {
    match requested_turn_id {
        None => true,
        Some(requested) => conn
            .query_row(
                "SELECT active_turn_id FROM projection_thread_sessions WHERE thread_id = ?1",
                params![thread_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .ok()
            .flatten()
            .is_some_and(|active| !active.is_empty() && active == requested),
    }
}

/// Upstream `decider.ts` `isDifferentUsageLimitStopTarget`: a targeted Stop
/// must not inherit goal-pause ownership from a newer admitted send. An
/// untargeted Stop, or one whose target is the live active turn or the
/// usage-limit recovery/source turn, keeps the ordinary behavior.
fn is_different_usage_limit_stop_target(
    conn: &Connection,
    thread_id: &str,
    turn_id: Option<&str>,
    recovery: &Value,
    source: &Value,
) -> bool {
    let Some(turn_id) = turn_id else {
        return false;
    };
    let active_turn_id: Option<String> = conn
        .query_row(
            "SELECT active_turn_id FROM projection_thread_sessions WHERE thread_id = ?1",
            params![thread_id],
            |r| r.get::<_, Option<String>>(0),
        )
        .ok()
        .flatten();
    if active_turn_id.as_deref() == Some(turn_id) {
        return false;
    }
    if recovery.is_object() {
        let target = if recovery.get("state").and_then(Value::as_str) == Some("resuming") {
            recovery.get("resumedTurnId").and_then(Value::as_str)
        } else {
            recovery.get("turnId").and_then(Value::as_str)
        };
        return target != Some(turn_id);
    }
    if source.is_object() {
        return source.get("admissionSequence").is_some()
            && source.get("turnId").and_then(Value::as_str) != Some(turn_id);
    }
    false
}

/// Upstream `decider.ts` `thread.turn.interrupt`: a delegation stop or a
/// targeted Stop aimed at a different usage-limit recovery target suppresses
/// the ordinary thread goal pause. While a goal is active and unpaused, an
/// ordinary Stop still pauses it before emitting the interrupt request.
fn turn_interrupt_goal_pause_at(
    conn: &Connection,
    thread_id: &str,
    command_id: &str,
    turn_id: Option<&str>,
) -> Result<Option<String>, WsErr> {
    if is_mate_delegation_stop_command(command_id) {
        return Ok(None);
    }
    let (goal, paused, recovery_raw, source_raw): (
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    ) = conn
        .query_row(
            "SELECT goal, goal_paused_at, usage_limit_recovery_json, \
                    usage_limit_recovery_source_json \
             FROM projection_threads WHERE thread_id = ?1",
            params![thread_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .map_err(|e| err(e.to_string()))?;
    if !goal.as_deref().is_some_and(|g| !g.trim().is_empty()) || paused.is_some() {
        return Ok(None);
    }
    let recovery: Value = recovery_raw
        .and_then(|j| serde_json::from_str(&j).ok())
        .unwrap_or(Value::Null);
    let source: Value = source_raw
        .and_then(|j| serde_json::from_str(&j).ok())
        .unwrap_or(Value::Null);
    if is_different_usage_limit_stop_target(conn, thread_id, turn_id, &recovery, &source) {
        return Ok(None);
    }
    Ok(Some(iso_now_ms()))
}

fn cancel_any_provider_turn(thread_id: &str) {
    crate::acp_runner::cancel_turn(thread_id);
    crate::codex_runner::cancel_turn(thread_id);
    crate::claude_runner::cancel_turn(thread_id);
    crate::opencode_runner::cancel_turn(thread_id);
    crate::pi_runner::cancel_turn(thread_id);
    crate::commandcode_runner::cancel_turn(thread_id);
}

fn drop_parked_provider_resources(thread_id: &str) {
    crate::acp_runner::drop_thread_resources(thread_id);
    crate::codex_runner::drop_thread_resources(thread_id);
    crate::claude_runner::drop_thread_resources(thread_id);
    crate::opencode_runner::drop_thread_resources(thread_id);
    crate::pi_runner::drop_thread_resources(thread_id);
}

pub(crate) const AUTO_REVIEW_MARKER: &str = "[auto-review]";

/// The adversarial review pass: spec-as-literal-contract at arbitrary scale,
/// post-failure state invariance in tests, mutant-killing test design.
/// Ends forbidding further questions so the pass runs autonomously.
pub(crate) fn auto_review_prompt() -> String {
    format!(
        "{AUTO_REVIEW_MARKER} Before considering this work finished, perform one adversarial review pass over everything you wrote in this thread, then fix what you find. This is part of the task, not an optional extra.

        1. Re-read every requirement, docstring and specification you were given as a literal contract. For each one ask: does my implementation honor it for EVERY input it names, including inputs of arbitrary scale? Requirements like exactness \"however large\" mean exactly that — test integers of thousands of digits, values at float precision boundaries, empty inputs, maximum sizes. If you convert strings to integers, check what happens beyond the interpreter's digit conversion limit and handle it. Wherever the spec demands exact results, do not rely on what float64 can represent exactly: use arbitrary-precision or exact representations for any value, comparison or arithmetic that inputs of arbitrary size can push beyond float precision.

        2. For every test that asserts an error is raised, also assert the operation left the system's state completely unchanged. A failing removal must not mutate the collection; a rejected operation must not partially apply.

        3. Review performance-critical paths structurally, not just by measurement: prefer iterative implementations over recursion plus memoization wherever inputs can be large or deeply nested, eliminate per-element work that a batch operation or better algorithm removes, and measure hot paths against every performance target in the spec with margin. A pass barely inside the time limit on this machine is a failure on a slower one.

        4. Ask for each behavior you implemented: which deliberately broken implementation (mutant) would survive my test suite? Write the test that kills it — especially mutated state after failures, stale cached values, methods that mutate their inputs, off-by-one quantities, wrong lookups.

        5. Re-verify every documented claim against the implementation as it now stands: re-run each command, example and output quoted in the documentation and confirm it reproduces exactly. Documentation that drifted from the implementation after your edits is a defect — update the docs, never leave them stale.

        6. Re-run the complete verification suite and report honestly what the review changed.

        Do not ask questions. Work autonomously until the review is complete and everything passes.",
    )
}

/// Auto-review fires only when the thread opted in, the latest turn finished
/// successfully, and the message it consumed was not itself a review —
/// otherwise every review would chain another one forever.
pub(crate) fn should_fire_auto_review(
    auto_review: bool,
    last_turn_state: Option<&str>,
    last_consumed_text: Option<&str>,
) -> bool {
    auto_review
        && last_turn_state == Some("completed")
        && !last_consumed_text
            .map(|t| t.starts_with(AUTO_REVIEW_MARKER))
            .unwrap_or(true)
}

/// After a provider turn completes, start the oldest queued user message
/// that no turn has consumed yet. Queued messages are recorded with
/// dispatch_mode 'queue'; consumption is proven by a projection_turns row
/// whose pending_message_id is the message. Recursive safety: the next
/// runner repeats the check when it completes, draining the queue one
/// turn at a time.
pub(crate) fn continue_queued_turn(thread_id: &str) {
    let Ok(conn) = open_state_rw() else {
        return;
    };
    let _ = conn.execute_batch("PRAGMA busy_timeout = 5000;");
    // Cache-review holds are durable user messages too, but they are not
    // ordinary queue entries: cancel must mean "never send", and compact must
    // release the message only through the review continuation. The immutable
    // review journal is the durable tombstone even after the row is cleared.
    let next: Option<(String, String, String, String)> = conn
        .query_row(
            "SELECT message_id, text, COALESCE(dispatch_origin, 'user'), \
                    COALESCE(dispatch_mode, 'queue') FROM projection_thread_messages \
             WHERE thread_id = ?1 AND role = 'user' AND dispatch_mode IN ('queue', 'steer') AND starts_new_turn = 1 \
             AND message_id NOT IN ( \
               SELECT COALESCE(pending_message_id, '') FROM projection_turns WHERE thread_id = ?1 \
             ) \
             AND message_id NOT IN ( \
               SELECT COALESCE(json_extract(payload_json, '$.review.messageId'), '') \
               FROM orchestration_events \
               WHERE stream_id = ?1 AND event_type = 'thread.claude-cache-set' \
             ) \
             ORDER BY created_at ASC LIMIT 1",
            params![thread_id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?)),
        )
        .ok();
    if next.is_none() {
        fire_auto_review(thread_id);
    }
    let Some((message_id, text, message_dispatch_origin, message_dispatch_mode)) = next else {
        return;
    };
    let provider: Option<String> = conn
        .query_row(
            "SELECT model_selection_json FROM projection_threads WHERE thread_id = ?1",
            params![thread_id],
            |r| r.get::<_, Option<String>>(0),
        )
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .and_then(|v| {
            v.get("provider")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        });
    let cwd = crate::checkpointing::workspace(&conn, &thread_id);
    let (Some(provider), Some(cwd)) = (provider, cwd) else {
        return;
    };
    if !provider_turn_dispatch_available() {
        return;
    }
    let (auto_resume, policy_epoch) = crate::server_settings::usage_limit_recovery_policy();
    let parent_thread_id: Option<String> = conn
        .query_row(
            "SELECT parent_thread_id FROM projection_threads WHERE thread_id = ?1",
            params![thread_id],
            |r| r.get(0),
        )
        .ok()
        .flatten();
    if auto_resume && parent_thread_id.is_none() {
        let admission_sequence: i64 = conn
            .query_row(
                "SELECT COALESCE((SELECT sequence FROM orchestration_events \
                                  WHERE stream_id = ?1 AND event_type = 'thread.turn-queued' \
                                    AND json_extract(payload_json, '$.messageId') = ?2 \
                                  ORDER BY sequence DESC LIMIT 1), \
                                 (SELECT COALESCE(MAX(sequence), 0) FROM orchestration_events \
                                  WHERE stream_id = ?1))",
                params![thread_id, message_id],
                |r| r.get(0),
            )
            .unwrap_or(0);
        dispatch_usage_limit_admission(
            &conn,
            thread_id,
            &format!("ul-admit-queued:{thread_id}:{message_id}"),
            admission_sequence,
            policy_epoch,
            None,
        );
    }
    let queued_event: Option<(i64, Value)> = conn
        .query_row(
            "SELECT sequence, payload_json FROM orchestration_events \
             WHERE stream_id = ?1 \
               AND event_type IN ('thread.turn-queued', 'thread.turn-start-requested') \
               AND json_extract(payload_json, '$.messageId') = ?2 \
             ORDER BY sequence DESC LIMIT 1",
            params![thread_id, message_id],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
        )
        .ok()
        .and_then(|(sequence, raw)| {
            serde_json::from_str::<Value>(&raw)
                .ok()
                .map(|payload| (sequence, payload))
        });
    let dispatch_origin = queued_event
        .as_ref()
        .and_then(|(_, payload)| payload.get("dispatchOrigin").and_then(Value::as_str))
        .map(str::to_string)
        .unwrap_or_else(|| message_dispatch_origin.clone());
    let dispatch_mode = queued_event
        .as_ref()
        .and_then(|(_, payload)| payload.get("dispatchMode").and_then(Value::as_str))
        .map(str::to_string)
        .unwrap_or_else(|| message_dispatch_mode.clone());
    let review_target = queued_event
        .as_ref()
        .and_then(|(_, payload)| payload.get("reviewTarget").cloned());
    let event_sequence = queued_event.as_ref().map(|(sequence, _)| *sequence);
    let (start_text, claimed) = match event_sequence {
        Some(event_sequence) => append_completion_context(
            &conn,
            thread_id,
            &message_id,
            &text,
            event_sequence,
            &dispatch_origin,
            &dispatch_mode,
            review_target.as_ref(),
        ),
        None => (text, false),
    };
    let accepted = if provider_supports_runner(&provider) {
        start_provider_turn(
            &provider,
            thread_id.to_string(),
            message_id.clone(),
            start_text,
            cwd,
        )
    } else {
        false
    };
    if let (Some(event_sequence), true) = (event_sequence, claimed) {
        settle_send_completion_context(&conn, event_sequence, accepted);
    }
}

/// When the queue is empty, threads that opted into auto-review get exactly
/// one adversarial review turn after a successful user turn. Dispatched through
/// the same internal path as /goal turns so it projects as a normal queued
/// user message. Returns the (message_id, text) pair so the caller can start
/// it through the standard provider dispatch.
fn fire_auto_review(thread_id: &str) -> Option<()> {
    let conn = open_state_rw().ok()?;
    let _ = conn.execute_batch("PRAGMA busy_timeout = 5000;");
    let auto_review: bool = conn
        .query_row(
            "SELECT auto_review FROM projection_threads WHERE thread_id = ?1",
            params![thread_id],
            |r| r.get::<_, i64>(0),
        )
        .map(|v| v != 0)
        .unwrap_or(false);
    let latest: Option<(String, Option<String>)> = conn
        .query_row(
            "SELECT state, pending_message_id FROM projection_turns WHERE thread_id = ?1 ORDER BY rowid DESC LIMIT 1",
            params![thread_id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
        )
        .ok();
    let (state, consumed_id) = latest?;
    let consumed_text: Option<String> = consumed_id.as_deref().and_then(|mid| {
        conn.query_row(
            "SELECT text FROM projection_thread_messages WHERE thread_id = ?1 AND message_id = ?2",
            params![thread_id, mid],
            |r| r.get::<_, String>(0),
        )
        .ok()
    });
    if !should_fire_auto_review(auto_review, Some(state.as_str()), consumed_text.as_deref()) {
        return None;
    }
    let text = auto_review_prompt();
    let message_id = format!("auto-review:{}", uuid_v4());
    let turn_command = json!({
        "type": "thread.turn.start",
        "commandId": uuid_v4(),
        "threadId": thread_id,
        "createdAt": iso_now_ms(),
        "dispatchMode": "queue",
        "dispatchOrigin": "auto-review",
        "message": {
            "messageId": message_id,
            "text": text,
            "source": "native",
        },
    });
    thread_turn_start(turn_command.as_object().unwrap()).ok()?;
    Some(())
}

/// Event-only commands: validate the thread exists, append one event whose
/// payload is the command's fields plus createdAt; no projection side effects.
fn thread_simple(command: &Map<String, Value>, event_type: &'static str) -> Result<Value, WsErr> {
    let command_id = require_command_id(command)?;
    let thread_id = s(command, "threadId").ok_or_else(|| err("missing threadId"))?;
    let created_at = s(command, "createdAt").ok_or_else(|| err("missing createdAt"))?;
    let conn = open_state_rw()?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| err(e.to_string()))?;
    require_thread(&conn, &thread_id)?;
    let mut payload = Map::new();
    payload.insert("threadId".into(), json!(thread_id));
    for (k, v) in command {
        if matches!(k.as_str(), "type" | "commandId" | "threadId" | "createdAt") {
            continue;
        }
        payload.insert(k.clone(), v.clone());
    }
    payload.insert("createdAt".into(), json!(created_at));
    let payload_value = Value::Object(payload);
    let mut ev = out_event(event_type, &thread_id, &created_at, payload_value.clone());
    if event_type == "thread.approval-response-requested"
        || event_type == "thread.user-input-response-requested"
    {
        if let Some(rid) = s(command, "requestId") {
            ev.metadata = Some(json!({ "requestId": rid }));
        }
    }
    // thread.turn.interrupt pauses an active goal before the interrupt request,
    // except for a delegation Stop or a targeted Stop aimed at a different
    // usage-limit recovery target.
    let mut events: Vec<OutEvent> = Vec::new();
    let requested_turn_id = s(command, "turnId");
    let now = iso_now_ms();
    let mut stop_fence = if event_type == "thread.turn-interrupt-requested" {
        plan_usage_limit_stop_fence(
            &conn,
            &thread_id,
            command_id,
            requested_turn_id.as_deref(),
            true,
            &now,
        )?
    } else {
        None
    };
    // A resumable quit interrupts the provider but must not mark this turn
    // as stopped by the user. Keep any earlier explicit cancellation intact.
    if let Some(fence) = &mut stop_fence {
        fence.preserve_cancellation = command_id.starts_with("quit-resume-interrupt:")
            && command.get("requestedBy").and_then(Value::as_str) != Some("user");
    }
    let mut separate_cancel = None;
    if event_type == "thread.turn-interrupt-requested"
        && let Some(pause_at) = turn_interrupt_goal_pause_at(
            &conn,
            &thread_id,
            command_id,
            requested_turn_id.as_deref(),
        )?
    {
        let mut pause_payload = Map::new();
        pause_payload.insert("threadId".into(), json!(thread_id));
        pause_payload.insert("goalPausedAt".into(), json!(pause_at));
        pause_payload.insert("updatedAt".into(), json!(pause_at));
        let mut sets: Vec<(&'static str, Value)> = vec![
            ("goal_paused_at", json!(pause_at)),
            ("updated_at", json!(pause_at)),
        ];
        if let Some(fence) = stop_fence.as_ref() {
            fence.clear_recovery(&mut pause_payload, &mut sets);
        }
        let pause = out_event(
            "thread.meta-updated",
            &thread_id,
            &pause_at,
            Value::Object(pause_payload),
        );
        events.push(pause.clone_shallow());
        ev.causation_event_id = Some(pause.event_id);
        update_projection(&conn, &thread_id, &sets)?;
    } else if let Some(fence) = stop_fence {
        let mut sets = Vec::new();
        separate_cancel = fence.apply_to_stop(&thread_id, &mut ev, &mut sets)?;
        update_projection(&conn, &thread_id, &sets)?;
    }
    events.push(ev);
    events.extend(separate_cancel);
    let seq = commit_events(&conn, &events, command)?;
    if event_type == "thread.approval-response-requested"
        || event_type == "thread.user-input-response-requested"
    {
        let interaction_kind = if event_type == "thread.approval-response-requested" {
            "approval"
        } else {
            "userInput"
        };
        if let Some(request_id) = payload_value
            .get("requestId")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            let lifecycle_generation = payload_value
                .get("lifecycleGeneration")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty());
            let decision = if event_type == "thread.approval-response-requested" {
                payload_value
                    .get("decision")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            } else {
                Some(
                    payload_value
                        .get("answers")
                        .cloned()
                        .unwrap_or_else(|| json!({}))
                        .to_string(),
                )
            };
            let outcome = claim_pending_interaction_response(
                &conn,
                &thread_id,
                interaction_kind,
                request_id,
                lifecycle_generation,
                command_id,
                decision.as_deref(),
                &created_at,
                &created_at,
            )?;
            if let PendingResponseClaimOutcome::Unclaimable {
                detail,
                settlement_status,
            } = outcome
            {
                journal_pending_interaction_response_failure(
                    &conn,
                    &thread_id,
                    interaction_kind,
                    request_id,
                    Some(command_id),
                    &detail,
                    Some(settlement_status),
                    lifecycle_generation,
                    &created_at,
                )?;
            }
        }
    }
    Ok(json!({ "sequence": seq }))
}

/// `thread.activity.append`: append a caller-supplied activity exactly once,
/// carrying requestId metadata when the payload names the interaction it belongs to.
fn thread_activity_append(command: &Map<String, Value>) -> Result<Value, WsErr> {
    let conn = open_state_rw()?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| err(e.to_string()))?;
    thread_activity_append_on(&conn, command)
}

fn thread_activity_append_on(
    conn: &Connection,
    command: &Map<String, Value>,
) -> Result<Value, WsErr> {
    if let Some(replay) = command_receipt_verdict_on(conn, command)? {
        return Ok(replay);
    }
    let thread_id = s(command, "threadId").ok_or_else(|| err("missing threadId"))?;
    let created_at = s(command, "createdAt").ok_or_else(|| err("missing createdAt"))?;
    let activity = command
        .get("activity")
        .filter(|v| v.is_object())
        .cloned()
        .ok_or_else(|| err("thread.activity.append missing activity"))?;
    for key in ["id", "tone", "kind", "summary", "createdAt"] {
        if activity.get(key).and_then(Value::as_str).is_none() {
            return Err(err(format!(
                "thread.activity.append activity missing {key}"
            )));
        }
    }
    if !matches!(
        activity.get("tone").and_then(Value::as_str),
        Some("info" | "tool" | "approval" | "error")
    ) {
        return Err(err("thread.activity.append activity has an invalid tone"));
    }
    let thread = require_thread(conn, &thread_id)?;
    if thread.deleted_at.is_some() {
        return Err(err(format!("thread {thread_id} not found")));
    }
    if command
        .get("requireUnarchived")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        && thread.archived_at.is_some()
    {
        return Err(err(format!(
            "Thread '{thread_id}' is already archived and cannot handle command 'thread.activity.append'."
        )));
    }
    let mut ev = out_event(
        "thread.activity-appended",
        &thread_id,
        &created_at,
        json!({
            "threadId": thread_id,
            "activity": activity,
        }),
    );
    if let Some(request_id) = activity
        .get("payload")
        .and_then(Value::as_object)
        .and_then(|payload| payload.get("requestId"))
        .and_then(Value::as_str)
    {
        ev.metadata = Some(json!({ "requestId": request_id }));
    }
    let events = vec![ev];
    let seq = commit_events(conn, &events, command)?;
    append_activity_projection(conn, &thread_id, &activity, seq)?;
    update_projection(conn, &thread_id, &[("updated_at", json!(created_at))])?;
    Ok(json!({ "sequence": seq }))
}

impl OutEvent {
    fn clone_shallow(&self) -> OutEvent {
        OutEvent {
            event_id: self.event_id.clone(),
            event_type: self.event_type,
            payload: self.payload.clone(),
            thread_id: self.thread_id.clone(),
            agg_kind: self.agg_kind,
            occurred_at: self.occurred_at.clone(),
            causation_event_id: None,
            metadata: None,
        }
    }
}

const PINNED_MESSAGES_MAX_COUNT: usize = 100;

fn pinned_message(command: &Map<String, Value>, op: &str) -> Result<Value, WsErr> {
    require_command_id(command)?;
    let thread_id = s(command, "threadId").ok_or_else(|| err("missing threadId"))?;
    let message_id = s(command, "messageId").ok_or_else(|| err("missing messageId"))?;
    let mut db = open_state_rw()?;
    db.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| err(e.to_string()))?;
    let conn = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| err(e.to_string()))?;
    require_thread(&conn, &thread_id)?;
    let pins_json: Option<String> = conn
        .query_row(
            "SELECT pinned_messages_json FROM projection_threads WHERE thread_id = ?1",
            params![thread_id],
            |r| r.get(0),
        )
        .map_err(|e| err(e.to_string()))?;
    let mut pins: Vec<Value> = pins_json
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|e| err(e.to_string()))?
        .unwrap_or_default();
    let occurred_at = iso_now_ms();
    let existing = pins
        .iter()
        .position(|p| p.get("messageId").and_then(Value::as_str) == Some(message_id.as_str()));

    let (event_type, payload) = match op {
        "add" => {
            if existing.is_none() && pins.len() >= PINNED_MESSAGES_MAX_COUNT {
                return Err(err(format!(
                    "thread {thread_id} already has the maximum of {PINNED_MESSAGES_MAX_COUNT} pinned messages"
                )));
            }
            let pin = existing
                .map(|i| pins[i].clone())
                .unwrap_or_else(|| {
                    json!({"messageId": message_id, "label": null, "done": false, "pinnedAt": occurred_at})
                });
            if existing.is_none() {
                pins.push(pin.clone());
            }
            (
                "thread.pinned-message-added",
                json!({"threadId": thread_id, "pin": pin, "updatedAt": occurred_at}),
            )
        }
        "remove" => {
            if let Some(i) = existing {
                pins.remove(i);
            }
            (
                "thread.pinned-message-removed",
                json!({"threadId": thread_id, "messageId": message_id, "updatedAt": occurred_at}),
            )
        }
        "done" => {
            let done = command.get("done").cloned().unwrap_or(Value::Null);
            if let Some(i) = existing {
                pins[i]["done"] = done.clone();
            }
            (
                "thread.pinned-message-done-set",
                json!({"threadId": thread_id, "messageId": message_id, "done": done, "updatedAt": occurred_at}),
            )
        }
        "label" => {
            let label = command.get("label").cloned().unwrap_or(Value::Null);
            if let Some(i) = existing {
                pins[i]["label"] = label.clone();
            }
            (
                "thread.pinned-message-label-set",
                json!({"threadId": thread_id, "messageId": message_id, "label": label, "updatedAt": occurred_at}),
            )
        }
        _ => unreachable!(),
    };
    let events = vec![out_event(event_type, &thread_id, &occurred_at, payload)];
    let seq = append_events(&conn, &events, command)?;
    update_projection(
        &conn,
        &thread_id,
        &[
            (
                "pinned_messages_json",
                json!(Value::Array(pins).to_string()),
            ),
            ("updated_at", json!(occurred_at)),
        ],
    )?;
    conn.commit().map_err(|e| err(e.to_string()))?;
    crate::orchestration_reads::notify_domain_event();
    Ok(json!({ "sequence": seq }))
}

// ---- activity projection ----

fn append_activity_projection(
    conn: &Connection,
    thread_id: &str,
    activity: &Value,
    event_sequence: i64,
) -> Result<(), WsErr> {
    let activity_id = activity
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let sequence = match activity.get("sequence").and_then(Value::as_i64) {
        Some(n) => n,
        None => event_sequence,
    };
    conn.execute(
        "INSERT OR REPLACE INTO projection_thread_activities \
         (activity_id, thread_id, turn_id, tone, kind, summary, payload_json, created_at, sequence) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            activity_id,
            thread_id,
            json_to_sql(&activity.get("turnId").cloned().unwrap_or(Value::Null)),
            json_to_sql(&activity.get("tone").cloned().unwrap_or(json!("info"))),
            json_to_sql(&activity.get("kind").cloned().unwrap_or(Value::Null)),
            json_to_sql(&activity.get("summary").cloned().unwrap_or(Value::Null)),
            activity.get("payload").cloned().unwrap_or(Value::Null).to_string(),
            json_to_sql(&activity.get("createdAt").cloned().unwrap_or(Value::Null)),
            sequence,
        ],
    )
    .map_err(|e| err(format!("activity projection: {e}")))?;
    settle_pending_interaction_from_activity(conn, thread_id, activity)?;
    Ok(())
}

fn revert_succeeded_activity(
    command_id: &str,
    thread_id: &str,
    turn_count: i64,
    created_at: &str,
    causation: &str,
) -> OutEvent {
    let mut ev = out_event(
        "thread.activity-appended",
        thread_id,
        created_at,
        json!({
            "threadId": thread_id,
            "activity": {
                "id": uuid_v4(),
                "tone": "info",
                "kind": "checkpoint.revert.succeeded",
                "summary": "Checkpoint revert completed",
                "payload": {"turnCount": turn_count},
                "turnId": null,
                "createdAt": created_at,
            }
        }),
    );
    ev.causation_event_id = Some(causation.to_string());
    let _ = command_id;
    ev
}

fn dispatch_queued(command: &Map<String, Value>) -> Result<Value, WsErr> {
    require_command_id(command)?;
    let thread_id = s(command, "threadId").ok_or_else(|| err("missing threadId"))?;
    let created_at = s(command, "createdAt").ok_or_else(|| err("missing createdAt"))?;
    let conn = open_state_rw()?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| err(e.to_string()))?;
    require_thread(&conn, &thread_id)?;
    require_sidechat_live(&conn, &thread_id)?;
    if thread_has_revert_in_progress(&conn, &thread_id)? {
        return Err(err(format!(
            "Thread '{thread_id}' already has a checkpoint revert in progress."
        )));
    }
    let runtime_mode = s(command, "runtimeMode").unwrap_or_else(|| "full-access".into());
    let model_sel = command
        .get("modelSelection")
        .cloned()
        .filter(|v| !v.is_null())
        .unwrap_or_else(|| thread_model_selection(&conn, &thread_id));
    if let Some(issue) = auto_runtime_issue(&runtime_mode, &model_sel) {
        return Err(err(issue));
    }
    let mut payload = Map::new();
    payload.insert("threadId".into(), json!(thread_id));
    if let Some(v) = command.get("messageId") {
        payload.insert("messageId".into(), v.clone());
    }
    for k in [
        "initialGoalStartedAt",
        "modelSelection",
        "providerOptions",
        "reviewTarget",
        "enableComputerControl",
        "computerControlMode",
        "computerControlGeneration",
        "sourceProposedPlan",
    ] {
        if let Some(v) = command.get(k) {
            let v = if k == "providerOptions" {
                sanitize_provider_options(v)
            } else {
                v.clone()
            };
            payload.insert(k.to_string(), v);
        }
    }
    payload.insert(
        "assistantDeliveryMode".into(),
        command
            .get("assistantDeliveryMode")
            .cloned()
            .unwrap_or(json!("queue")),
    );
    payload.insert(
        "dispatchMode".into(),
        command
            .get("dispatchMode")
            .cloned()
            .unwrap_or(json!("queue")),
    );
    payload.insert(
        "dispatchOrigin".into(),
        command
            .get("dispatchOrigin")
            .cloned()
            .unwrap_or(json!("user")),
    );
    payload.insert(
        "runtimeMode".into(),
        command.get("runtimeMode").cloned().unwrap_or(Value::Null),
    );
    payload.insert(
        "interactionMode".into(),
        command
            .get("interactionMode")
            .cloned()
            .unwrap_or(Value::Null),
    );
    payload.insert("createdAt".into(), json!(created_at));
    // Same starting session-set the immediate path emits: it applies the
    // turn's runtimeMode to the session row (the ACP runner reads it back
    // for session/set_mode and re-emits it on its own session-set events).
    let provider_for_start = model_sel
        .get("provider")
        .and_then(Value::as_str)
        .map(String::from)
        .or_else(|| {
            conn.query_row(
                "SELECT provider_name FROM projection_thread_sessions \
                 WHERE thread_id = ?1",
                params![thread_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .ok()
            .flatten()
        });
    let starting = out_event(
        "thread.session-set",
        &thread_id,
        &created_at,
        json!({
            "threadId": thread_id,
            "session": {
                "threadId": thread_id,
                "status": "starting",
                "providerName": provider_for_start,
                "runtimeMode": command.get("runtimeMode").cloned().unwrap_or(Value::Null),
                "activeTurnId": null,
                "lastError": null,
                "updatedAt": created_at,
            }
        }),
    );
    let requested_message_id = payload
        .get("messageId")
        .and_then(Value::as_str)
        .map(str::to_string);
    let mut requested = out_event(
        "thread.turn-start-requested",
        &thread_id,
        &created_at,
        Value::Object(payload),
    );
    requested.causation_event_id = Some(starting.event_id.clone());
    if provider_for_start.as_deref() == Some("claudeAgent") {
        synchronize_claude_launch_binding(&conn, &thread_id, Some(&model_sel), &iso_now_ms())?;
    }
    let events = vec![starting, requested];
    let seq = commit_events(&conn, &events, command)?;
    conn.execute(
        "INSERT OR REPLACE INTO projection_thread_sessions \
         (thread_id, status, provider_name, provider_session_id, provider_thread_id, \
          active_turn_id, last_error, updated_at, runtime_mode) \
         VALUES (?1, 'starting', ?2, NULL, NULL, NULL, NULL, ?3, ?4)",
        params![
            thread_id,
            provider_for_start,
            created_at,
            s(command, "runtimeMode").unwrap_or_else(|| "full-access".into())
        ],
    )
    .map_err(|e| err(e.to_string()))?;

    // Upstream projects every accepted turn start before provider launch. The
    // pending row preserves the requested user message even when the provider
    // binary is missing, so transcript hydration and queued-turn attribution do
    // not depend on runner startup succeeding.
    if let Some(message_id) = requested_message_id.as_deref() {
        conn.execute(
            "DELETE FROM projection_turns \
             WHERE thread_id = ?1 AND turn_id IS NULL AND state = 'pending' \
               AND checkpoint_turn_count IS NULL",
            params![thread_id],
        )
        .map_err(|e| err(format!("clear pending turn: {e}")))?;
        conn.execute(
            "INSERT INTO projection_turns \
             (thread_id, turn_id, pending_message_id, source_proposed_plan_thread_id, \
              source_proposed_plan_id, assistant_message_id, state, requested_at, started_at, \
              completed_at, started_without_git_workspace, checkpoint_turn_count, checkpoint_ref, \
              checkpoint_status, checkpoint_files_json) \
             VALUES (?1, NULL, ?2, ?3, ?4, NULL, 'pending', ?5, NULL, NULL, 0, NULL, NULL, NULL, '[]')",
            params![
                thread_id,
                message_id,
                command
                    .get("sourceProposedPlan")
                    .and_then(|v| v.get("threadId"))
                    .and_then(Value::as_str),
                command
                    .get("sourceProposedPlan")
                    .and_then(|v| v.get("planId"))
                    .and_then(Value::as_str),
                created_at,
            ],
        )
        .map_err(|e| err(format!("insert pending turn: {e}")))?;
    }

    // A queued provider turn starts the same runner once dispatched.
    let provider = provider_for_start;
    if provider_turn_dispatch_available() {
        let message = if let Some(message_id) = requested_message_id.as_deref() {
            conn.query_row(
                "SELECT message_id, text FROM projection_thread_messages \
                 WHERE thread_id = ?1 AND role = 'user' AND message_id = ?2",
                params![thread_id, message_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .ok()
            .or_else(|| {
                conn.query_row(
                    "SELECT message_id, text FROM projection_thread_messages \
                     WHERE thread_id = ?1 AND role = 'user' \
                     ORDER BY created_at DESC LIMIT 1",
                    params![thread_id],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                )
                .ok()
            })
        } else {
            conn.query_row(
                "SELECT message_id, text FROM projection_thread_messages \
                 WHERE thread_id = ?1 AND role = 'user' \
                 ORDER BY created_at DESC LIMIT 1",
                params![thread_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .ok()
        };
        let cwd = crate::checkpointing::workspace(&conn, &thread_id);
        if let Some((message_id, text)) = message {
            let dispatch_origin = command
                .get("dispatchOrigin")
                .and_then(Value::as_str)
                .unwrap_or("user");
            let dispatch_mode = command
                .get("dispatchMode")
                .and_then(Value::as_str)
                .unwrap_or("queue");
            let (start_text, claimed) = append_completion_context(
                &conn,
                &thread_id,
                &message_id,
                &text,
                seq,
                dispatch_origin,
                dispatch_mode,
                command.get("reviewTarget"),
            );
            let accepted = if let Some(pname) = provider
                .as_deref()
                .filter(|provider| provider_supports_runner(provider))
            {
                match cwd {
                    Some(cwd) => start_provider_turn(
                        pname,
                        thread_id.clone(),
                        message_id,
                        start_text,
                        cwd,
                    ),
                    None => false,
                }
            } else {
                false
            };
            if claimed {
                settle_send_completion_context(&conn, seq, accepted);
            }
        }
    }

    Ok(json!({ "sequence": seq }))
}

pub fn upsert_proposed_plan_projection(thread_id: &str, plan: &Value) -> Result<(), WsErr> {
    let conn = open_state_rw()?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| err(e.to_string()))?;
    write_proposed_plan_projection(&conn, thread_id, plan)
}

fn write_proposed_plan_projection(conn: &Connection, thread_id: &str, plan: &Value) -> Result<(), WsErr> {
    let plan_id = plan.get("id").and_then(Value::as_str).unwrap_or("");
    let markdown = plan
        .get("planMarkdown")
        .and_then(Value::as_str)
        .unwrap_or("");
    if plan_id.is_empty() || markdown.is_empty() {
        return Ok(());
    }
    let now = iso_now_ms();
    conn.execute(
        "INSERT OR REPLACE INTO projection_thread_proposed_plans \
         (plan_id, thread_id, turn_id, plan_markdown, implemented_at, implementation_thread_id, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, COALESCE((SELECT created_at FROM projection_thread_proposed_plans WHERE plan_id=?1), ?7), ?7)",
        params![
            plan_id,
            thread_id,
            plan.get("turnId").and_then(Value::as_str),
            markdown,
            plan.get("implementedAt").and_then(Value::as_str),
            plan.get("implementationThreadId").and_then(Value::as_str),
            now,
        ],
    )
    .map_err(|e| err(format!("upsert proposed plan: {e}")))?;
    let actionable: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM projection_thread_proposed_plans WHERE thread_id=?1 AND implemented_at IS NULL",
            params![thread_id],
            |r| r.get(0),
        )
        .unwrap_or(0);
    conn.execute(
        "UPDATE projection_threads SET has_actionable_proposed_plan=?2, updated_at=?3 WHERE thread_id=?1",
        params![thread_id, if actionable > 0 { 1 } else { 0 }, now],
    )
    .map_err(|e| err(format!("update proposed plan summary: {e}")))?;
    Ok(())
}

fn proposed_plan_upsert(command: &Map<String, Value>) -> Result<Value, WsErr> {
    require_command_id(command)?;
    let thread_id = s(command, "threadId").ok_or_else(|| err("missing threadId"))?;
    let created_at = s(command, "createdAt").ok_or_else(|| err("missing createdAt"))?;
    let conn = open_state_rw()?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| err(e.to_string()))?;
    require_thread(&conn, &thread_id)?;
    let proposed_plan = command.get("proposedPlan").cloned().unwrap_or(Value::Null);
    let events = vec![out_event(
        "thread.proposed-plan-upserted",
        &thread_id,
        &created_at,
        json!({
            "threadId": thread_id,
            "proposedPlan": proposed_plan,
        }),
    )];
    let seq = commit_events(&conn, &events, command)?;
    upsert_proposed_plan_projection(&thread_id, &proposed_plan)?;
    Ok(json!({ "sequence": seq }))
}

fn turn_diff_complete(command: &Map<String, Value>) -> Result<Value, WsErr> {
    let command_id = require_command_id(command)?;
    let thread_id = s(command, "threadId").ok_or_else(|| err("missing threadId"))?;
    let created_at = s(command, "createdAt").ok_or_else(|| err("missing createdAt"))?;
    let conn = open_state_rw()?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| err(e.to_string()))?;
    require_thread(&conn, &thread_id)?;
    let mut payload = Map::new();
    payload.insert("threadId".into(), json!(thread_id));
    for k in [
        "turnId",
        "checkpointTurnCount",
        "checkpointRef",
        "status",
        "files",
        "completedAt",
    ] {
        payload.insert(
            k.to_string(),
            command.get(k).cloned().unwrap_or(Value::Null),
        );
    }
    payload.insert(
        "assistantMessageId".into(),
        command
            .get("assistantMessageId")
            .cloned()
            .unwrap_or(Value::Null),
    );
    if command.get("preserveLatestTurn").and_then(Value::as_bool) == Some(true) {
        payload.insert("preserveLatestTurn".into(), json!(true));
    }
    let diff_ev = out_event(
        "thread.turn-diff-completed",
        &thread_id,
        &created_at,
        Value::Object(payload),
    );
    let mut events = vec![diff_ev];
    if let Some(turn_count) = command
        .get("checkpointRevertTurnCount")
        .and_then(Value::as_i64)
    {
        let succ = revert_succeeded_activity(
            command_id,
            &thread_id,
            turn_count,
            &created_at,
            &events[0].event_id.clone(),
        );
        events.push(succ);
    }
    let seq = commit_events(&conn, &events, command)?;
    if events.len() == 2 {
        let activity = events[1]
            .payload
            .get("activity")
            .cloned()
            .unwrap_or(Value::Null);
        append_activity_projection(&conn, &thread_id, &activity, seq)?;
    }
    Ok(json!({ "sequence": seq }))
}

fn revert_complete(command: &Map<String, Value>) -> Result<Value, WsErr> {
    let command_id = require_command_id(command)?;
    let thread_id = s(command, "threadId").ok_or_else(|| err("missing threadId"))?;
    let created_at = s(command, "createdAt").ok_or_else(|| err("missing createdAt"))?;
    let turn_count = command
        .get("turnCount")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let conn = open_state_rw()?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| err(e.to_string()))?;
    require_thread(&conn, &thread_id)?;
    let reverted = out_event(
        "thread.reverted",
        &thread_id,
        &created_at,
        json!({"threadId": thread_id, "turnCount": turn_count}),
    );
    let succ = revert_succeeded_activity(
        command_id,
        &thread_id,
        turn_count,
        &created_at,
        &reverted.event_id,
    );
    let tx = rusqlite::Transaction::new_unchecked(&conn, rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| err(e.to_string()))?;
    let mut events = vec![reverted];
    let tail = if s(command, "scope").as_deref() == Some("thread") {
        let (target, removed) = rollback::revert_tail(&tx, &thread_id, turn_count)?;
        events.push(rollback::rollback_event(&thread_id, &target, &removed, &created_at, false));
        Some((target, removed))
    } else {
        None
    };
    events.push(succ);
    let seq = append_events(&tx, &events, command)?;
    if let Some((message, removed)) = &tail {
        rollback::prune_tail(&tx, &thread_id, &message, &removed, seq - 1, &created_at, false)?;
    }
    append_activity_projection(&tx, &thread_id, &events.last().unwrap().payload["activity"], seq)?;
    tx.commit().map_err(|e| err(e.to_string()))?;
    if tail.is_some() {
        drop_parked_provider_resources(&thread_id);
    }
    crate::orchestration_reads::notify_domain_event();
    Ok(json!({ "sequence": seq }))
}

pub(crate) fn iso_ms(s: &str) -> Option<i64> {
    // "YYYY-MM-DDTHH:MM:SS.mmm(Z|+hh:mm)" → epoch ms; enough for comparisons.
    let b = s.as_bytes();
    if b.len() < 20 {
        return None;
    }
    let n = |a: usize, b: usize| -> Option<i64> { s.get(a..b)?.parse().ok() };
    let (y, mo, d) = (n(0, 4)?, n(5, 7)?, n(8, 10)?);
    let (h, mi, sec) = (n(11, 13)?, n(14, 16)?, n(17, 19)?);
    let mut ms = n(20, 23).unwrap_or(0);
    if !(19..b.len()).contains(&20) || b.get(19) != Some(&b'.') {
        ms = 0;
    }
    // days since epoch (civil)
    let days = {
        let y = if mo <= 2 { y - 1 } else { y };
        let era = if y >= 0 { y } else { y - 399 } / 400;
        let yoe = y - era * 400;
        let mp = (mo + 9) % 12;
        let doy = (153 * mp + 2) / 5 + d - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146097 + doe - 719468
    };
    let mut total = days * 86_400_000 + h * 3_600_000 + mi * 60_000 + sec * 1_000 + ms;
    if let Some(off) = s.rfind('+').or_else(|| s[19..].rfind('-').map(|i| i + 19)) {
        if let (Some(oh), Some(om)) = (s.get(off + 1..off + 3), s.get(off + 4..off + 6)) {
            if let (Ok(oh), Ok(om)) = (oh.parse::<i64>(), om.parse::<i64>()) {
                total -= (oh * 60 + om) * 60_000;
            }
        }
    }
    Some(total)
}

// ---- sidechat.* ----

fn thread_is_sidechat(conn: &Connection, thread_id: &str) -> bool {
    conn.query_row(
        "SELECT sidechat_source_thread_id IS NOT NULL OR sidechat_context_json IS NOT NULL \
         FROM projection_threads WHERE thread_id = ?1",
        params![thread_id],
        |r| r.get::<_, bool>(0),
    )
    .unwrap_or(false)
}

fn sidechat_activity(command: &Map<String, Value>) -> Result<Value, WsErr> {
    require_command_id(command)?;
    let thread_id = s(command, "threadId").ok_or_else(|| err("missing threadId"))?;
    let conn = open_state_rw()?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| err(e.to_string()))?;
    require_thread(&conn, &thread_id)?;
    if !thread_is_sidechat(&conn, &thread_id) {
        return Err(err(format!("Thread '{thread_id}' is not a side chat.")));
    }
    if sidechat_expired(&conn, &thread_id) {
        return Err(err(format!("Side chat '{thread_id}' already expired.")));
    }
    let activity_at = s(command, "activityAt").unwrap_or_else(iso_now_ms);
    let current: Option<String> = conn
        .query_row(
            "SELECT sidechat_last_activity_at FROM projection_threads WHERE thread_id = ?1",
            params![thread_id],
            |r| r.get(0),
        )
        .ok()
        .flatten();
    let last = match (&current, iso_ms(&activity_at)) {
        (Some(c), Some(a)) => {
            if iso_ms(c).map_or(true, |cm| a > cm) {
                activity_at.clone()
            } else {
                c.clone()
            }
        }
        (Some(c), None) => c.clone(),
        (None, _) => activity_at.clone(),
    };
    let events = vec![out_event(
        "thread.sidechat-activity-recorded",
        &thread_id,
        &last,
        json!({"threadId": thread_id, "lastActivityAt": last}),
    )];
    let seq = commit_events(&conn, &events, command)?;
    update_projection(
        &conn,
        &thread_id,
        &[
            ("sidechat_last_activity_at", json!(last)),
            ("updated_at", json!(iso_now_ms())),
        ],
    )?;
    Ok(json!({ "sequence": seq }))
}

fn sidechat_expire(command: &Map<String, Value>) -> Result<Value, WsErr> {
    require_command_id(command)?;
    let thread_id = s(command, "threadId").ok_or_else(|| err("missing threadId"))?;
    let conn = open_state_rw()?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| err(e.to_string()))?;
    let thread = require_thread(&conn, &thread_id)?;
    if !thread_is_sidechat(&conn, &thread_id) {
        return Err(err(format!("Thread '{thread_id}' is not a side chat.")));
    }
    if sidechat_expired(&conn, &thread_id) {
        return Err(err(format!("Side chat '{thread_id}' already expired.")));
    }
    let last_activity: Option<String> = conn
        .query_row(
            "SELECT sidechat_last_activity_at FROM projection_threads WHERE thread_id = ?1",
            params![thread_id],
            |r| r.get(0),
        )
        .ok()
        .flatten();
    let last = last_activity.unwrap_or_else(|| thread.updated_at.clone());
    let expected = s(command, "expectedLastActivityAt").unwrap_or_default();
    let instants_equal = match (iso_ms(&last), iso_ms(&expected)) {
        (Some(a), Some(b)) => a == b,
        _ => last == expected,
    };
    if !instants_equal {
        return Err(err(format!(
            "Side chat '{thread_id}' became active before expiry."
        )));
    }
    let latest_running = latest_turn(&conn, &thread_id)
        .map(|(_, st, _)| st == "running")
        .unwrap_or(false);
    let session = session_row(&conn, &thread_id);
    let session_live = session
        .as_ref()
        .map(|(st, _, _)| st == "starting" || st == "running")
        .unwrap_or(false);
    if latest_running || session_live {
        return Err(err(format!(
            "Side chat '{thread_id}' still has a running turn."
        )));
    }
    let (approvals, inputs): (i64, i64) = conn
        .query_row(
            "SELECT pending_approval_count, pending_user_input_count \
             FROM projection_threads WHERE thread_id = ?1",
            params![thread_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap_or((0, 0));
    if approvals > 0 || inputs > 0 {
        return Err(err(format!(
            "Side chat '{thread_id}' still has a pending interaction."
        )));
    }
    let expired_at = s(command, "expiredAt").unwrap_or_else(iso_now_ms);
    let events = vec![out_event(
        "thread.sidechat-expired",
        &thread_id,
        &expired_at,
        json!({
            "threadId": thread_id,
            "expectedLastActivityAt": expected,
            "expiredAt": expired_at,
        }),
    )];
    let seq = commit_events(&conn, &events, command)?;
    update_projection(
        &conn,
        &thread_id,
        &[
            ("sidechat_expired_at", json!(expired_at)),
            ("updated_at", json!(iso_now_ms())),
        ],
    )?;
    Ok(json!({ "sequence": seq }))
}

fn user_bind_or_boundary(command: &Map<String, Value>, bind: bool) -> Result<Value, WsErr> {
    require_command_id(command)?;
    let thread_id = s(command, "threadId").ok_or_else(|| err("missing threadId"))?;
    let created_at = s(command, "createdAt").ok_or_else(|| err("missing createdAt"))?;
    let message_id = s(command, "messageId").ok_or_else(|| err("missing messageId"))?;
    let conn = open_state_rw()?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| err(e.to_string()))?;
    require_thread(&conn, &thread_id)?;
    let msg: Option<(String, Option<String>, String, String, Option<String>, Option<String>, Option<String>, Option<String>, Option<i64>)> = conn
        .query_row(
            "SELECT role, turn_id, text, source, attachments_json, skills_json, mentions_json, dispatch_origin, starts_new_turn \
             FROM projection_thread_messages WHERE thread_id = ?1 AND message_id = ?2",
            params![thread_id, message_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?)),
        )
        .ok();
    let (role, cur_turn, text, source, attachments, skills, mentions, dispatch_origin, starts_new) =
        match msg {
            Some(m) => m,
            None => {
                return Err(err(format!(
                    "User message '{message_id}' does not exist on thread '{thread_id}'."
                )));
            }
        };
    if role != "user" {
        return Err(err(format!(
            "User message '{message_id}' does not exist on thread '{thread_id}'."
        )));
    }
    if bind {
        let cmd_turn = s(command, "turnId");
        if let (Some(cur), Some(new)) = (&cur_turn, &cmd_turn) {
            if cur != new {
                return Err(err(format!(
                    "User message '{message_id}' is already bound to turn '{cur}'."
                )));
            }
        }
    }
    let turn_id = if bind {
        s(command, "turnId").map_or(cur_turn.clone().map_or(Value::Null, |v| json!(v)), |v| {
            json!(v)
        })
    } else {
        cur_turn.clone().map_or(Value::Null, |v| json!(v))
    };
    let starts = if bind {
        starts_new.map(|v| v != 0)
    } else {
        command.get("startsNewTurn").and_then(Value::as_bool)
    };
    let mut payload = Map::new();
    payload.insert("threadId".into(), json!(thread_id));
    payload.insert("messageId".into(), json!(message_id));
    payload.insert("role".into(), json!("user"));
    payload.insert("text".into(), json!(text));
    if let Some(a) = attachments {
        if let Ok(v) = serde_json::from_str::<Value>(&a) {
            payload.insert("attachments".into(), v);
        }
    }
    for (k, v) in [("skills", skills), ("mentions", mentions)] {
        if let Some(j) = v {
            if let Ok(val) = serde_json::from_str::<Value>(&j) {
                payload.insert(k.to_string(), val);
            }
        }
    }
    if let Some(d) = dispatch_origin {
        payload.insert("dispatchOrigin".into(), json!(d));
    }
    if let Some(st) = starts {
        payload.insert("startsNewTurn".into(), json!(st));
    }
    payload.insert("turnId".into(), turn_id);
    payload.insert("streaming".into(), json!(false));
    payload.insert("source".into(), json!(source));
    let (created, updated): (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT created_at, updated_at FROM projection_thread_messages \
             WHERE thread_id = ?1 AND message_id = ?2",
            params![thread_id, message_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap_or((None, None));
    payload.insert(
        "createdAt".into(),
        created.map_or(Value::Null, |v| json!(v)),
    );
    payload.insert(
        "updatedAt".into(),
        updated.map_or(Value::Null, |v| json!(v)),
    );
    let events = vec![out_event(
        "thread.message-sent",
        &thread_id,
        &created_at,
        Value::Object(payload),
    )];
    let seq = commit_events(&conn, &events, command)?;
    for ev in &events {
        let event_sequence = persisted_event_sequence(&conn, &ev.event_id)?;
        project_message_sent(&conn, &thread_id, &ev.payload, event_sequence)?;
    }
    Ok(json!({ "sequence": seq }))
}

fn settle_turn_dispatch(command: &Map<String, Value>) -> Result<Value, WsErr> {
    let command_id = require_command_id(command)?;
    let conn = open_state_rw()?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| err(e.to_string()))?;

    let receipt: Option<(String, i64, Option<String>, Option<i64>, Option<String>)> = conn
        .query_row(
            "SELECT status, result_sequence, error, fingerprint_version, command_fingerprint \
             FROM orchestration_command_receipts WHERE command_id = ?1",
            params![command_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()
        .map_err(|e| err(e.to_string()))?;

    if let Some((status, result_sequence, error, fingerprint_version, stored_fingerprint)) = receipt {
        let (expected_version, expected_fingerprint) = fingerprint_orchestration_command(command);
        if fingerprint_version != Some(expected_version)
            || stored_fingerprint.as_deref() != Some(expected_fingerprint.as_str())
        {
            let detail = if fingerprint_version.is_none() || stored_fingerprint.is_none() {
                "The stored receipt predates verifiable command fingerprints; retry with a new command ID."
            } else {
                "The command ID is already bound to different command content."
            };
            return Err(err(detail));
        }
        if status == "accepted" {
            return Ok(json!({ "status": "accepted", "sequence": result_sequence }));
        }
        let detail = error.unwrap_or_else(|| "Previously rejected.".into());
        return Ok(json!({ "status": "rejected", "message": detail }));
    }

    let detail =
        "The connection was interrupted before this message was accepted. Please send it again.";
    let ctype = s(command, "type").unwrap_or_default();
    let (agg_kind, agg_id) = if ctype.starts_with("space.") {
        ("space", s(command, "spaceId").unwrap_or_default())
    } else if ctype.starts_with("project.") {
        ("project", s(command, "projectId").unwrap_or_default())
    } else {
        ("thread", s(command, "threadId").unwrap_or_default())
    };
    let snapshot_sequence: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(sequence), 0) FROM orchestration_events",
            [],
            |r| r.get(0),
        )
        .map_err(|e| err(e.to_string()))?;
    let (fingerprint_version, command_fingerprint) = fingerprint_orchestration_command(command);
    conn.execute(
        "INSERT INTO orchestration_command_receipts \
         (command_id, aggregate_kind, aggregate_id, accepted_at, result_sequence, status, error, \
          fingerprint_version, command_fingerprint) \
         VALUES (?1, ?2, ?3, ?4, ?5, 'rejected', ?6, ?7, ?8)",
        params![
            command_id,
            agg_kind,
            agg_id,
            iso_now_ms(),
            snapshot_sequence,
            detail,
            fingerprint_version,
            command_fingerprint
        ],
    )
    .map_err(|_| err("Failed to settle the original message."))?;
    Ok(json!({ "status": "rejected", "message": detail }))
}

/// `orchestration.reconcileProviderDelivery` (upstream
/// providerCommandReactor.reconcileDelivery, simplified): settle a dead or
/// uncertain provider-command-reactor delivery. `safe_retry` returns the
/// delivery to 'retry'; `accepted`/`abandon` mark it 'succeeded' and lift the
/// thread's quarantined error by clearing session.last_error and appending a
/// `thread.session-set` event with lastError null.
fn reconcile_provider_delivery(payload: &Value) -> Result<Value, WsErr> {
    let event_sequence = payload
        .get("eventSequence")
        .and_then(Value::as_i64)
        .ok_or_else(|| err("reconcileProviderDelivery expects eventSequence"))?;
    let thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .ok_or_else(|| err("reconcileProviderDelivery expects threadId"))?;
    let expected_state = payload
        .get("expectedState")
        .and_then(Value::as_str)
        .unwrap_or("dead");
    let outcome = payload
        .get("outcome")
        .and_then(Value::as_str)
        .unwrap_or("abandon");
    let note = payload.get("note").and_then(Value::as_str);
    if !matches!(expected_state, "dead" | "uncertain") {
        return Err(err("expectedState must be 'dead' or 'uncertain'"));
    }
    if !matches!(outcome, "accepted" | "safe_retry" | "abandon") {
        return Err(err("outcome must be accepted, safe_retry or abandon"));
    }

    let conn = open_state_rw()?;
    let (delivery_thread, delivery_state): (String, String) = conn
        .query_row(
            "SELECT thread_id, state FROM orchestration_event_deliveries \
             WHERE consumer_name = 'provider-command-reactor.v1' AND event_sequence = ?1",
            params![event_sequence],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(|_| {
            WsErr(
                "Provider delivery no longer matches the requested thread and blocking state."
                    .to_string(),
                Some("PROVIDER_DELIVERY_RECONCILIATION_CONFLICT"),
            )
        })?;
    if delivery_thread != thread_id || delivery_state != expected_state {
        return Err(WsErr(
            "Provider delivery no longer matches the requested thread and blocking state."
                .to_string(),
            Some("PROVIDER_DELIVERY_RECONCILIATION_CONFLICT"),
        ));
    }

    let reconciled_at = iso_now_ms();
    let new_state = if outcome == "safe_retry" {
        "retry"
    } else {
        "succeeded"
    };
    conn.execute(
        "INSERT INTO provider_delivery_reconciliations \
         (reconciliation_id, consumer_name, event_sequence, thread_id, previous_state, \
          outcome, reconciled_by, note, reconciled_at) \
         VALUES (?1, 'provider-command-reactor.v1', ?2, ?3, ?4, ?5, 'native:shell', ?6, ?7)",
        params![
            uuid_v4(),
            event_sequence,
            thread_id,
            expected_state,
            outcome,
            note,
            reconciled_at,
        ],
    )
    .map_err(|e| err(format!("write reconciliation: {e}")))?;
    conn.execute(
        "UPDATE orchestration_event_deliveries SET state = ?1, updated_at = ?2, \
         completed_at = CASE WHEN ?1 = 'succeeded' THEN ?2 ELSE completed_at END \
         WHERE consumer_name = 'provider-command-reactor.v1' AND event_sequence = ?3",
        params![new_state, reconciled_at, event_sequence],
    )
    .map_err(|e| err(format!("update delivery: {e}")))?;

    if outcome != "safe_retry" {
        // Lift the quarantine: clear the session error in the projection and
        // append a session-set event so replays and live snapshots agree.
        conn.execute(
            "UPDATE projection_thread_sessions SET last_error = NULL, updated_at = ?1 \
             WHERE thread_id = ?2",
            params![reconciled_at, thread_id],
        )
        .map_err(|e| err(format!("clear session error: {e}")))?;
        let session_row: Option<(String, Option<String>, Option<String>, String)> = conn
            .query_row(
                "SELECT status, active_turn_id, provider_name, runtime_mode \
                 FROM projection_thread_sessions WHERE thread_id = ?1",
                params![thread_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .ok();
        if let Some((status, active_turn_id, provider_name, runtime_mode)) = session_row {
            let event_payload = json!({
                "threadId": thread_id,
                "session": {
                    "status": status,
                    "activeTurnId": active_turn_id,
                    "providerName": provider_name,
                    "runtimeMode": runtime_mode,
                    "updatedAt": reconciled_at,
                    "threadId": thread_id,
                    "lastError": null,
                },
            });
            let stream_version: i64 = conn
                .query_row(
                    "SELECT COALESCE(MAX(stream_version), 0) + 1 \
                     FROM orchestration_events WHERE aggregate_kind = 'thread' AND stream_id = ?1",
                    params![thread_id],
                    |r| r.get(0),
                )
                .map_err(|e| err(e.to_string()))?;
            conn.execute(
                "INSERT INTO orchestration_events \
                 (event_id, aggregate_kind, stream_id, stream_version, event_type, occurred_at, \
                  command_id, causation_event_id, correlation_id, actor_kind, payload_json, metadata_json) \
                 VALUES (?1, 'thread', ?2, ?3, 'thread.session-set', ?4, NULL, NULL, NULL, 'client', ?5, ?6)",
                params![
                    uuid_v4(),
                    thread_id,
                    stream_version,
                    reconciled_at,
                    event_payload.to_string(),
                    persisted_metadata_json(None),
                ],
            )
            .map_err(|e| err(format!("append session-set event: {e}")))?;
        }
    }

    Ok(json!({
        "eventSequence": event_sequence,
        "threadId": thread_id,
        "outcome": outcome,
        "state": new_state,
        "reconciledAt": reconciled_at,
    }))
}

#[cfg(test)]
mod runtime_mode_tests {
    use super::*;

    #[test]
    fn devin_auto_is_supported_but_other_acp_providers_fail_closed() {
        for (provider, expected) in [
            ("devin", false),
            ("codex", false),
            ("claudeAgent", false),
            ("omp", true),
        ] {
            let issue = auto_runtime_issue(
                "auto",
                &json!({"provider": provider, "supportsAutoMode": true}),
            );
            assert_eq!(issue.is_some(), expected, "{provider}: {issue:?}");
        }
    }
}

#[cfg(test)]
mod auto_review_tests {
    use super::{should_fire_auto_review, AUTO_REVIEW_MARKER};

    #[test]
    fn fires_only_for_opted_in_completed_user_turns() {
        assert!(should_fire_auto_review(true, Some("completed"), Some("fix the parser")));
        assert!(!should_fire_auto_review(false, Some("completed"), Some("fix the parser")));
        assert!(!should_fire_auto_review(true, Some("failed"), Some("fix the parser")));
        assert!(!should_fire_auto_review(true, Some("cancelled"), Some("fix the parser")));
        assert!(!should_fire_auto_review(true, None, Some("fix the parser")));
    }

    #[test]
    fn never_chains_review_after_review() {
        let review_text = format!("{AUTO_REVIEW_MARKER} do the review");
        assert!(!should_fire_auto_review(true, Some("completed"), Some(&review_text)));
        // A missing consumed text (unresolvable message) also blocks firing.
        assert!(!should_fire_auto_review(true, Some("completed"), None));
    }
}

#[cfg(test)]
mod turn_interrupt_tests;

#[cfg(test)]
mod archive_cleanup_tests;

#[cfg(test)]
mod message_text_chunk_projection_tests;

#[cfg(test)]
mod protected_continuation_tests;
