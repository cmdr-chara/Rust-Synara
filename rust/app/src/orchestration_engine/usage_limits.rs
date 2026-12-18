use super::{
    Connection, Map, OutEvent, Value, WsErr, cancel_any_provider_turn, commit_events, err,
    is_different_usage_limit_stop_target, is_mate_delegation_stop_command, iso_from_ms, iso_ms,
    iso_now_ms, json, open_state_rw, out_event, params, replay_projection_event,
    require_command_id, require_thread, root_within, s, settle_pending_interactions_for_ended_turn,
    should_cancel_active_turn, thread_has_in_flight, thread_has_revert_in_progress,
    thread_turn_resume, turn_interrupt_goal_pause_at, update_projection, uuid_v4,
};

/// Scheduler half of the usage-limit recovery flow: upstream's reactor
/// watches recovery rows and fires `thread.usage-limit.resume` once the
/// reset timestamp passes; here a background loop does the same scan every
/// minute. After the recovery transitions to `resuming`, the hidden
/// continuation restart goes through `thread.turn.resume` so the provider
/// turn actually starts again.
///
/// Settings gates apply before deadlines, mirroring upstream
/// UsageLimitRecoveryReactor: waiting/resuming episodes are cancelled while
/// `autoResumeAfterUsageLimits` is off or their policy epoch no longer matches
/// the current server-owned epoch.
#[derive(Debug, PartialEq, Eq)]
enum UsageRecoveryAction {
    Cancel {
        thread_id: String,
        recovery_id: Option<String>,
    },
    Resume {
        thread_id: String,
        recovery_id: String,
        epoch: i64,
    },
}

fn plan_usage_limit_recovery_pass(
    rows: &[(String, String)],
    auto_resume: bool,
    policy_epoch: i64,
    now_ms: i64,
) -> Vec<UsageRecoveryAction> {
    let epoch_value = json!(policy_epoch);
    let mut actions = Vec::new();
    for (thread_id, raw) in rows {
        let Ok(recovery) = serde_json::from_str::<Value>(raw) else {
            continue;
        };
        if recovery.is_null() {
            continue;
        }
        let recovery_id = recovery
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_string);
        let recovery_epoch = recovery.get("policyEpoch").cloned().unwrap_or(Value::Null);
        if !auto_resume || !crate::usage_limit::policy_epoch_matches(&recovery_epoch, &epoch_value)
        {
            actions.push(UsageRecoveryAction::Cancel {
                thread_id: thread_id.clone(),
                recovery_id,
            });
            continue;
        }
        if recovery.get("state").and_then(Value::as_str) != Some("waiting") {
            continue;
        }
        let Some(reset_at) = recovery.get("resetAt").and_then(Value::as_str) else {
            continue;
        };
        let Some(reset_ms) = iso_ms(reset_at) else {
            continue;
        };
        if reset_ms > now_ms {
            continue;
        }
        let Some(recovery_id) = recovery_id else {
            continue;
        };
        actions.push(UsageRecoveryAction::Resume {
            thread_id: thread_id.clone(),
            recovery_id,
            epoch: policy_epoch,
        });
    }
    actions
}

pub fn fire_due_usage_limit_recoveries() -> usize {
    let Ok(conn) = open_state_rw() else { return 0 };
    let rows: Vec<(String, String)> = conn
        .prepare("SELECT thread_id, usage_limit_recovery_json FROM projection_threads                   WHERE usage_limit_recovery_json IS NOT NULL AND usage_limit_recovery_json != 'null'")
        .and_then(|mut st| {
            Ok(st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                .filter_map(|row| row.ok())
                .collect::<Vec<_>>())
        })
        .unwrap_or_default();
    drop(conn);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let (auto_resume, policy_epoch) = crate::server_settings::usage_limit_recovery_policy();
    let actions = plan_usage_limit_recovery_pass(&rows, auto_resume, policy_epoch, now_ms);
    let mut fired = 0usize;
    for action in actions {
        match action {
            UsageRecoveryAction::Cancel {
                thread_id,
                recovery_id,
            } => {
                let now = iso_now_ms();
                let mut cancel_cmd = Map::new();
                cancel_cmd.insert("type".into(), json!("thread.usage-limit.cancel"));
                cancel_cmd.insert(
                    "commandId".into(),
                    json!(format!("ul-cancel:{}", uuid_v4())),
                );
                cancel_cmd.insert("threadId".into(), json!(thread_id));
                if let Some(recovery_id) = recovery_id {
                    cancel_cmd.insert("recoveryId".into(), json!(recovery_id));
                }
                cancel_cmd.insert("createdAt".into(), json!(now));
                let _ = usage_limit_dispatch(&cancel_cmd);
            }
            UsageRecoveryAction::Resume {
                thread_id,
                recovery_id,
                epoch,
            } => {
                let now = iso_now_ms();
                let mut resume_cmd = Map::new();
                resume_cmd.insert("type".into(), json!("thread.usage-limit.resume"));
                resume_cmd.insert(
                    "commandId".into(),
                    json!(format!("ul-resume:{recovery_id}")),
                );
                resume_cmd.insert("threadId".into(), json!(thread_id));
                resume_cmd.insert("recoveryId".into(), json!(recovery_id));
                resume_cmd.insert("policyEpoch".into(), json!(epoch));
                resume_cmd.insert("createdAt".into(), json!(now));
                if usage_limit_dispatch(&resume_cmd).is_err() {
                    continue;
                }
                let recovery_id = match action_recovery_id(&resume_cmd) {
                    Some(value) => value,
                    None => continue,
                };
                let mut turn_cmd = Map::new();
                turn_cmd.insert("type".into(), json!("thread.turn.resume"));
                turn_cmd.insert("commandId".into(), json!(format!("ul-turn:{recovery_id}")));
                turn_cmd.insert("threadId".into(), json!(thread_id));
                turn_cmd.insert(
                    "continuationPrompt".into(),
                    json!("The usage limit reset. Continue where you left off."),
                );
                turn_cmd.insert("createdAt".into(), json!(now));
                if thread_turn_resume(&turn_cmd).is_ok() {
                    fired += 1;
                }
            }
        }
    }
    fired
}

fn action_recovery_id(command: &Map<String, Value>) -> Option<String> {
    command
        .get("recoveryId")
        .and_then(Value::as_str)
        .map(str::to_string)
}

// ---- thread.usage-limit.* ----

#[derive(Default)]
struct UsageCtx {
    recovery: Value,
    recovery_source: Value,
    cancelled_at: Option<String>,
    cancelled_turn_id: Option<String>,
    last_reset_at: Option<String>,
    goal: Option<String>,
    goal_started_at: Option<String>,
    goal_paused_at: Option<String>,
    archived_at: Option<String>,
    settled_at: Option<String>,
    parent_thread_id: Option<String>,
    interaction_mode: String,
    model_selection: Value,
    latest_turn_id: Option<String>,
    session_active_turn_id: Option<String>,
    session_status: Option<String>,
    snoozed_until: Option<String>,
    sidechat_expired: bool,
    claude_cache_review: Option<String>,
    pending_approvals: i64,
    pending_inputs: i64,
}

fn usage_ctx(conn: &Connection, thread_id: &str) -> Result<UsageCtx, WsErr> {
    let row = conn
        .query_row(
            "SELECT usage_limit_recovery_json, usage_limit_recovery_source_json, \
                    usage_limit_recovery_cancelled_at, usage_limit_recovery_cancelled_turn_id, \
                    usage_limit_recovery_last_reset_at, goal, goal_started_at, goal_paused_at, \
                    archived_at, settled_at, parent_thread_id, interaction_mode, \
                    model_selection_json, latest_turn_id, sidechat_expired_at, \
                    claude_cache_review_json, pending_approval_count, pending_user_input_count, \
                    snoozed_until \
             FROM projection_threads WHERE thread_id = ?1",
            params![thread_id],
            |r| {
                Ok(UsageCtx {
                    recovery: r
                        .get::<_, Option<String>>(0)?
                        .and_then(|j| serde_json::from_str(&j).ok())
                        .unwrap_or(Value::Null),
                    recovery_source: r
                        .get::<_, Option<String>>(1)?
                        .and_then(|j| serde_json::from_str(&j).ok())
                        .unwrap_or(Value::Null),
                    cancelled_at: r.get(2)?,
                    cancelled_turn_id: r.get(3)?,
                    last_reset_at: r.get(4)?,
                    goal: r.get(5)?,
                    goal_started_at: r.get(6)?,
                    goal_paused_at: r.get(7)?,
                    archived_at: r.get(8)?,
                    settled_at: r.get(9)?,
                    parent_thread_id: r.get(10)?,
                    interaction_mode: r.get::<_, Option<String>>(11)?.unwrap_or_default(),
                    model_selection: r
                        .get::<_, Option<String>>(12)?
                        .and_then(|j| serde_json::from_str(&j).ok())
                        .unwrap_or(Value::Null),
                    latest_turn_id: r.get(13)?,
                    session_active_turn_id: None,
                    session_status: None,
                    snoozed_until: r.get(18)?,
                    sidechat_expired: r.get::<_, Option<String>>(14)?.is_some(),
                    claude_cache_review: r.get(15)?,
                    pending_approvals: r.get(16)?,
                    pending_inputs: r.get(17)?,
                })
            },
        )
        .map_err(|e| err(format!("Thread '{thread_id}' does not exist: {e}")))?;
    Ok(row)
}

fn usage_ctx_session(conn: &Connection, thread_id: &str, ctx: &mut UsageCtx) {
    if let Some((status, active)) = conn
        .query_row(
            "SELECT status, active_turn_id FROM projection_thread_sessions WHERE thread_id = ?1",
            params![thread_id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
        )
        .ok()
    {
        ctx.session_status = Some(status);
        ctx.session_active_turn_id = active;
    }
}

pub(super) fn latest_turn(conn: &Connection, thread_id: &str) -> Option<(String, String, String)> {
    // Upstream `getLatestTurnRowByThread`: newest bound turn by
    // `(requested_at DESC, turn_id DESC)`. Unbound pending turns (NULL/empty
    // turn_id) never surface as `latestTurn`.
    conn.query_row(
        "SELECT turn_id, COALESCE(state, ''), COALESCE(requested_at, '') \
         FROM projection_turns \
         WHERE thread_id = ?1 AND turn_id IS NOT NULL AND turn_id <> '' \
         ORDER BY COALESCE(requested_at, '') DESC, turn_id DESC LIMIT 1",
        params![thread_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .ok()
}

pub(super) fn dispatch_usage_limit_admission(
    conn: &Connection,
    thread_id: &str,
    command_id: &str,
    admission_sequence: i64,
    policy_epoch: i64,
    recovery_id: Option<&str>,
) {
    let mut admit = Map::new();
    admit.insert("type".into(), json!("thread.usage-limit.admit"));
    admit.insert("commandId".into(), json!(command_id));
    admit.insert("threadId".into(), json!(thread_id));
    admit.insert("admissionSequence".into(), json!(admission_sequence));
    admit.insert("policyEpoch".into(), json!(policy_epoch));
    if let Some(recovery_id) = recovery_id {
        admit.insert("recoveryId".into(), json!(recovery_id));
    }
    admit.insert("createdAt".into(), json!(iso_now_ms()));
    let _ = usage_limit_dispatch_with_conn(conn, &admit);
}

/// Upstream `OrchestrationEventStore.hasThreadStopAfter`: a Stop event (or a
/// turn-targeted interrupt that is untargeted or matches the turn) recorded
/// strictly after `sequence_exclusive`. A Stop committed after admission must
/// fence that accepted turn before it can arm a later usage-limit wait.
fn has_thread_stop_after(
    conn: &Connection,
    thread_id: &str,
    sequence_exclusive: i64,
    turn_id: Option<&str>,
) -> bool {
    let result = match turn_id {
        Some(turn_id) => conn.query_row(
            "SELECT EXISTS (
                SELECT 1 FROM orchestration_events
                 WHERE aggregate_kind = 'thread'
                   AND stream_id = ?1
                   AND sequence > ?2
                   AND (
                     event_type = 'thread.session-stop-requested'
                     OR (
                       event_type = 'thread.turn-interrupt-requested'
                       AND (
                         json_extract(payload_json, '$.turnId') IS NULL
                         OR json_extract(payload_json, '$.turnId') = ?3
                       )
                     )
                   )
             )",
            params![thread_id, sequence_exclusive, turn_id],
            |row| row.get::<_, i64>(0),
        ),
        None => conn.query_row(
            "SELECT EXISTS (
                SELECT 1 FROM orchestration_events
                 WHERE aggregate_kind = 'thread'
                   AND stream_id = ?1
                   AND sequence > ?2
                   AND event_type IN (
                     'thread.session-stop-requested',
                     'thread.turn-interrupt-requested'
                   )
             )",
            params![thread_id, sequence_exclusive],
            |row| row.get::<_, i64>(0),
        ),
    };
    result.map(|value| value != 0).unwrap_or(false)
}

/// Opaque, non-secret fingerprint for the launch scope that owns a recovery
/// wait, ported from upstream `providerUsageRecoveryBindingKey`: native account
/// identity, resolved executable and launch config/environment feed one hash.
pub(super) fn usage_limit_recovery_binding_key(
    provider: &str,
    instance_id: &str,
    working_directory: Option<&str>,
    project_root: Option<&str>,
) -> Option<String> {
    crate::usage_limit_binding::usage_limit_recovery_binding_key(
        provider,
        instance_id,
        working_directory,
        project_root,
    )
}

/// Resolve the thread working directory and project root used by the provider
/// launch identity binding, matching upstream `resolveThreadWorkspaceCwd`.
pub(super) fn usage_limit_workspace_scope(
    conn: &Connection,
    thread_id: &str,
) -> (Option<String>, Option<String>) {
    let full = conn.query_row(
        "SELECT p.workspace_root, t.working_directory, t.worktree_path, t.env_mode \
         FROM projection_threads t \
         JOIN projection_projects p ON p.project_id = t.project_id \
         WHERE t.thread_id = ?1",
        params![thread_id],
        |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        },
    );
    if let Ok((workspace_root, working_directory, worktree_path, env_mode)) = full {
        let project_root = workspace_root
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let working_directory = working_directory
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let worktree_path = worktree_path
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let mode = if worktree_path.is_some() {
            "worktree"
        } else {
            env_mode.as_deref().unwrap_or("local")
        };
        let working = if mode == "worktree" {
            if let (Some(worktree), Some(working)) = (&worktree_path, &working_directory) {
                let has_parent = working
                    .replace('\\', "/")
                    .split('/')
                    .any(|part| part == "..");
                if !has_parent && root_within(working, worktree) {
                    Some(working.clone())
                } else {
                    Some(worktree.clone())
                }
            } else {
                worktree_path.clone()
            }
        } else {
            working_directory.or(project_root.clone())
        };
        return (working, project_root);
    }
    let workspace_root = conn
        .query_row(
            "SELECT p.workspace_root FROM projection_projects p \
             JOIN projection_threads t ON t.project_id = p.project_id \
             WHERE t.thread_id = ?1",
            params![thread_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .ok()
        .flatten()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    (workspace_root.clone(), workspace_root)
}

/// Dispatch one engine-owned usage-limit lifecycle command on an existing
/// connection. Deterministic command ids keep retried boundaries idempotent:
/// an already accepted receipt short-circuits instead of colliding on the
/// receipts primary key.
fn dispatch_usage_limit_lifecycle(
    conn: &Connection,
    command_id: &str,
    command_type: &str,
    thread_id: &str,
    fields: &[(&str, Value)],
) -> bool {
    let already_accepted: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM orchestration_command_receipts WHERE command_id = ?1)",
            params![command_id],
            |row| row.get::<_, i64>(0),
        )
        .map(|value| value != 0)
        .unwrap_or(false);
    if already_accepted {
        return true;
    }
    let mut command = Map::new();
    command.insert("type".into(), json!(command_type));
    command.insert("commandId".into(), json!(command_id));
    command.insert("threadId".into(), json!(thread_id));
    command.insert("createdAt".into(), json!(iso_now_ms()));
    for (key, value) in fields {
        command.insert((*key).into(), value.clone());
    }
    usage_limit_dispatch_with_conn(conn, &command).is_ok()
}

enum UsageLimitTurnStart {
    Continue,
    Fenced,
}

fn usage_limit_provider_turn_started_inner(
    conn: &Connection,
    thread_id: &str,
    turn_id: &str,
    auto_resume: bool,
    policy_epoch: i64,
) -> UsageLimitTurnStart {
    usage_limit_provider_turn_started_inner_with_binding(
        conn,
        thread_id,
        turn_id,
        auto_resume,
        policy_epoch,
        usage_limit_recovery_binding_key,
    )
}

fn usage_limit_provider_turn_started_inner_with_binding<F>(
    conn: &Connection,
    thread_id: &str,
    turn_id: &str,
    auto_resume: bool,
    policy_epoch: i64,
    resolve_binding: F,
) -> UsageLimitTurnStart
where
    F: Fn(&str, &str, Option<&str>, Option<&str>) -> Option<String>,
{
    let mut ctx = match usage_ctx(conn, thread_id) {
        Ok(ctx) => ctx,
        Err(_) => return UsageLimitTurnStart::Continue,
    };
    usage_ctx_session(conn, thread_id, &mut ctx);
    let (provider_name, runtime_mode): (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT \
               (SELECT provider_name FROM projection_thread_sessions WHERE thread_id = ?1), \
               (SELECT runtime_mode FROM projection_thread_sessions WHERE thread_id = ?1)",
            params![thread_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap_or((None, None));
    let (working_directory, project_root) = usage_limit_workspace_scope(conn, thread_id);
    let provider = provider_name
        .clone()
        .or_else(|| {
            ctx.model_selection
                .get("provider")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_default();
    let instance_id = ctx
        .model_selection
        .get("instanceId")
        .and_then(Value::as_str)
        .unwrap_or(provider.as_str())
        .to_string();
    let recovery_resuming = ctx.recovery.get("state").and_then(Value::as_str) == Some("resuming");
    let recovery_id = ctx
        .recovery
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_string);
    let admission_sequence = ctx
        .recovery_source
        .get("admissionSequence")
        .and_then(Value::as_i64)
        .filter(|sequence| *sequence >= 0);
    let cancelled_for_turn = ctx.cancelled_turn_id.as_deref() == Some(turn_id);
    let stop_after = admission_sequence
        .map(|sequence| has_thread_stop_after(conn, thread_id, sequence, Some(turn_id)))
        .unwrap_or(false);

    if cancelled_for_turn || stop_after {
        let (command_recovery_id, source_turn_id) = if recovery_resuming {
            (
                recovery_id
                    .clone()
                    .unwrap_or_else(|| format!("normal:{}", admission_sequence.unwrap_or(0))),
                ctx.recovery
                    .get("turnId")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| latest_turn(conn, thread_id).map(|(id, ..)| id))
                    .unwrap_or_else(|| turn_id.to_string()),
            )
        } else {
            (
                format!("normal:{}", admission_sequence.unwrap_or(0)),
                latest_turn(conn, thread_id)
                    .map(|(id, ..)| id)
                    .unwrap_or_else(|| turn_id.to_string()),
            )
        };
        let _ = dispatch_usage_limit_lifecycle(
            conn,
            &format!("ul-cancel-turn:{thread_id}:{turn_id}"),
            "thread.usage-limit.cancel-turn",
            thread_id,
            &[
                ("recoveryId", json!(command_recovery_id)),
                ("sourceTurnId", json!(source_turn_id)),
                ("turnId", json!(turn_id)),
            ],
        );
        let _ = settle_usage_limit_fenced_turn(
            conn,
            thread_id,
            turn_id,
            &provider,
            runtime_mode.as_deref().unwrap_or("full-access"),
        );
        return UsageLimitTurnStart::Fenced;
    }

    if auto_resume
        && let Some(sequence) = admission_sequence
        && ctx.recovery_source.get("turnId").and_then(Value::as_str) != Some(turn_id)
        && crate::usage_limit::policy_epoch_matches(
            &ctx.recovery_source
                .get("policyEpoch")
                .cloned()
                .unwrap_or(Value::Null),
            &json!(policy_epoch),
        )
        && let Some(expected_binding) = ctx
            .recovery_source
            .get("bindingKey")
            .and_then(Value::as_str)
            .filter(|binding| !binding.is_empty())
    {
        // Freeze the admitted source against the exact native turn before
        // resolving its provider binding. A failed resolution leaves the
        // source at "pending", which the schedule decider keeps manual.
        let _ = dispatch_usage_limit_lifecycle(
            conn,
            &format!("ul-source-pending:{thread_id}:{turn_id}"),
            "thread.usage-limit.source",
            thread_id,
            &[
                ("expectedBindingKey", json!(expected_binding)),
                (
                    "source",
                    json!({
                        "turnId": turn_id,
                        "admissionSequence": sequence,
                        "bindingKey": "pending",
                        "policyEpoch": policy_epoch,
                    }),
                ),
            ],
        );
        if let Some(binding_key) = resolve_binding(
            &provider,
            &instance_id,
            working_directory.as_deref(),
            project_root.as_deref(),
        ) {
            let _ = dispatch_usage_limit_lifecycle(
                conn,
                &format!("ul-source:{thread_id}:{turn_id}"),
                "thread.usage-limit.source",
                thread_id,
                &[
                    ("expectedBindingKey", json!("pending")),
                    (
                        "source",
                        json!({
                            "turnId": turn_id,
                            "admissionSequence": sequence,
                            "bindingKey": binding_key,
                            "policyEpoch": policy_epoch,
                        }),
                    ),
                ],
            );
        }
    }

    if recovery_resuming && let Some(recovery_id) = recovery_id {
        let _ = dispatch_usage_limit_lifecycle(
            conn,
            &format!("ul-started:{thread_id}:{turn_id}"),
            "thread.usage-limit.started",
            thread_id,
            &[
                ("recoveryId", json!(recovery_id)),
                ("turnId", json!(turn_id)),
            ],
        );
    }
    UsageLimitTurnStart::Continue
}

/// True when the provider turn continues normally after the lifecycle seam.
/// A fenced turn emits `thread.usage-limit.cancel-turn`, settles interrupted
/// state and returns false so the runner never spawns provider work for it.
pub(crate) fn usage_limit_provider_turn_started(
    conn: &Connection,
    thread_id: &str,
    turn_id: &str,
) -> bool {
    let (auto_resume, policy_epoch) = crate::server_settings::usage_limit_recovery_policy();
    matches!(
        usage_limit_provider_turn_started_inner(
            conn,
            thread_id,
            turn_id,
            auto_resume,
            policy_epoch,
        ),
        UsageLimitTurnStart::Continue
    )
}

fn settle_usage_limit_fenced_turn(
    conn: &Connection,
    thread_id: &str,
    turn_id: &str,
    provider: &str,
    runtime_mode: &str,
) -> Result<(), WsErr> {
    crate::acp_runner::set_turn_state(conn, thread_id, turn_id, "interrupted", true)?;
    crate::acp_runner::set_session(conn, thread_id, "interrupted", Some(""), None, None)?;
    crate::acp_runner::session_set_event(
        conn,
        thread_id,
        &json!({
            "threadId": thread_id,
            "status": "interrupted",
            "providerName": provider,
            "activeTurnId": null,
            "runtimeMode": runtime_mode,
            "lastError": null,
            "updatedAt": iso_now_ms(),
        }),
    )
}

/// Shared provider-runner terminal hook. Runners publish the turn's terminal
/// activity and session projection first, then call this once: settle the
/// interactions whose provider callback just died, then run the usage-limit
/// lifecycle for the finished turn.
pub(crate) fn provider_turn_ended(conn: &Connection, thread_id: &str, turn_id: &str, state: &str) {
    settle_pending_interactions_for_ended_turn(conn, thread_id, turn_id, &iso_now_ms());
    usage_limit_provider_turn_ended(conn, thread_id, turn_id, state);
}

/// Emit the terminal usage-limit lifecycle command for a finished provider
/// turn. A completed resumed turn finishes (clears) the owned recovery wait;
/// an interrupted/failed resumed turn settles that wait with the same cancel
/// command upstream's terminal session-set cancellation decides. Any recovery
/// that no longer matches the turn (or was already replaced by a new wait) is
/// left untouched, so completion clears finished state exactly once.
fn usage_limit_provider_turn_ended(conn: &Connection, thread_id: &str, turn_id: &str, state: &str) {
    let Ok(ctx) = usage_ctx(conn, thread_id) else {
        return;
    };
    if ctx.recovery.get("state").and_then(Value::as_str) != Some("resuming") {
        return;
    }
    if let Some(existing) = ctx.recovery.get("resumedTurnId").and_then(Value::as_str) {
        if existing != turn_id {
            return;
        }
    }
    let Some(recovery_id) = ctx.recovery.get("id").and_then(Value::as_str) else {
        return;
    };
    if state == "completed" {
        let _ = dispatch_usage_limit_lifecycle(
            conn,
            &format!("ul-finish:{thread_id}:{turn_id}"),
            "thread.usage-limit.finish",
            thread_id,
            &[
                ("recoveryId", json!(recovery_id)),
                ("turnId", json!(turn_id)),
            ],
        );
    } else {
        let _ = dispatch_usage_limit_lifecycle(
            conn,
            &format!("ul-cancel:{thread_id}:{turn_id}"),
            "thread.usage-limit.cancel",
            thread_id,
            &[("recoveryId", json!(recovery_id))],
        );
    }
}

/// Provider-runner detection may only arm a wait when the current turn was
/// admitted under the current policy epoch. Returns the binding key the live
/// source was frozen with so the runner can replace it with the terminal
/// detection source without clobbering a concurrent source update.
fn usage_limit_detection_source_binding(
    conn: &Connection,
    thread_id: &str,
    turn_id: &str,
    epoch: i64,
) -> Option<String> {
    let (source_raw, cancelled_turn_id): (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT usage_limit_recovery_source_json, \
                    usage_limit_recovery_cancelled_turn_id \
             FROM projection_threads WHERE thread_id = ?1",
            params![thread_id],
            |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, Option<String>>(1)?,
                ))
            },
        )
        .ok()?;
    if cancelled_turn_id.as_deref() == Some(turn_id) {
        return None;
    }
    let source: Value = source_raw.and_then(|raw| serde_json::from_str(&raw).ok())?;
    let source = source.as_object()?;
    let admission_sequence = source
        .get("admissionSequence")
        .and_then(Value::as_i64)
        .filter(|sequence| *sequence >= 0)?;
    if has_thread_stop_after(conn, thread_id, admission_sequence, Some(turn_id)) {
        return None;
    }
    let source_turn_id = source.get("turnId").and_then(Value::as_str)?;
    if source_turn_id != turn_id && !source_turn_id.starts_with("pending:") {
        return None;
    }
    let binding = source
        .get("bindingKey")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|binding| !binding.is_empty() && *binding != "pending")?;
    let source_epoch = source.get("policyEpoch")?;
    if !crate::usage_limit::policy_epoch_matches(source_epoch, &json!(epoch)) {
        return None;
    }
    Some(binding.to_string())
}

/// Shared terminal detection dispatch: freeze the detection source under the
/// binding the turn start established, then schedule the waiting recovery with
/// that same binding so `thread.usage-limit.schedule` accepts it.
pub(crate) fn dispatch_usage_limit_detection(
    conn: &Connection,
    thread_id: &str,
    turn_id: &str,
    reset_at: &str,
    fallback_provider: &str,
) -> bool {
    let (auto_resume, policy_epoch) = crate::server_settings::usage_limit_recovery_policy();
    dispatch_usage_limit_detection_with_policy(
        conn,
        thread_id,
        turn_id,
        reset_at,
        fallback_provider,
        auto_resume,
        policy_epoch,
    )
}

fn dispatch_usage_limit_detection_with_policy(
    conn: &Connection,
    thread_id: &str,
    turn_id: &str,
    reset_at: &str,
    fallback_provider: &str,
    auto_resume: bool,
    policy_epoch: i64,
) -> bool {
    if !auto_resume {
        return false;
    }
    let Some(binding_key) =
        usage_limit_detection_source_binding(conn, thread_id, turn_id, policy_epoch)
    else {
        return false;
    };
    let admission_sequence: Option<i64> = conn
        .query_row(
            "SELECT json_extract(usage_limit_recovery_source_json, '$.admissionSequence') \
             FROM projection_threads WHERE thread_id = ?1",
            params![thread_id],
            |row| row.get::<_, Option<i64>>(0),
        )
        .ok()
        .flatten();
    let model_sel: Value = conn
        .query_row(
            "SELECT model_selection_json FROM projection_threads WHERE thread_id = ?1",
            params![thread_id],
            |r| r.get::<_, Option<String>>(0),
        )
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or(Value::Null);
    let provider = model_sel
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or(fallback_provider);
    let provider_instance = model_sel
        .get("instanceId")
        .and_then(Value::as_str)
        .unwrap_or(provider);
    let mut source_object = Map::new();
    source_object.insert("turnId".into(), json!(turn_id));
    source_object.insert("bindingKey".into(), json!(binding_key));
    source_object.insert("policyEpoch".into(), json!(policy_epoch));
    if let Some(sequence) = admission_sequence {
        source_object.insert("admissionSequence".into(), json!(sequence));
    }
    if !dispatch_usage_limit_lifecycle(
        conn,
        &format!("ul-source:{turn_id}"),
        "thread.usage-limit.source",
        thread_id,
        &[
            ("expectedBindingKey", json!(binding_key)),
            ("source", Value::Object(source_object)),
        ],
    ) {
        return false;
    }
    dispatch_usage_limit_lifecycle(
        conn,
        &format!("ul-schedule:{turn_id}"),
        "thread.usage-limit.schedule",
        thread_id,
        &[(
            "recovery",
            json!({
                "id": format!("ul-{turn_id}"),
                "turnId": turn_id,
                "bindingKey": binding_key,
                "policyEpoch": policy_epoch,
                "resetAt": reset_at,
                "provider": provider,
                "providerInstanceId": provider_instance,
                "model": model_sel.get("model").cloned().unwrap_or(Value::Null),
            }),
        )],
    )
}

/// Upstream `decideOrchestrationCommand` intercept for a `thread.turn.interrupt`
/// that names a usage-limit recovery episode. The marker ties the Stop to the
/// wait the user is actually looking at: it cancels that episode without
/// touching a replacement wait or a different turn.
#[derive(Debug, PartialEq)]
pub(super) enum UsageLimitInterruptPlan {
    /// The live wait belongs to another episode. Accept a metadata-only no-op
    /// so the command receipt stays durable while the replacement wait stands.
    Noop,
    /// Cancel the owned episode. `stop_turn_id` is set when the ordinary
    /// interrupt must additionally target the recorded resumed turn.
    Cancel {
        patch: Map<String, Value>,
        stop_turn_id: Option<String>,
    },
}

pub(super) fn plan_usage_limit_interrupt(
    recovery: &Value,
    recovery_id: &str,
    goal: Option<&str>,
    goal_paused_at: Option<&str>,
    now: &str,
) -> UsageLimitInterruptPlan {
    if recovery.get("id").and_then(Value::as_str) != Some(recovery_id) {
        return UsageLimitInterruptPlan::Noop;
    }
    let resumed_turn_id = recovery.get("resumedTurnId").and_then(Value::as_str);
    let cancelled_turn_id =
        resumed_turn_id.or_else(|| recovery.get("turnId").and_then(Value::as_str));
    let mut patch = Map::new();
    patch.insert("usageLimitRecovery".into(), Value::Null);
    patch.insert("usageLimitRecoverySource".into(), Value::Null);
    patch.insert("usageLimitRecoveryCancelledAt".into(), json!(now));
    patch.insert(
        "usageLimitRecoveryCancelledTurnId".into(),
        cancelled_turn_id.map_or(Value::Null, |turn| json!(turn)),
    );
    let goal_active = goal.is_some_and(|g| !g.trim().is_empty());
    if goal_active && goal_paused_at.is_none() {
        patch.insert("goalPausedAt".into(), json!(now));
    }
    // Upstream returns the cancel alone unless the episode is actively
    // resuming a recorded turn; only then does the ordinary interrupt follow.
    let stop_turn_id = if recovery.get("state").and_then(Value::as_str) == Some("resuming") {
        resumed_turn_id.map(str::to_string)
    } else {
        None
    };
    UsageLimitInterruptPlan::Cancel {
        patch,
        stop_turn_id,
    }
}

/// Build the `thread.turn-interrupt-requested` event the upstream decider emits
/// for the resumed turn, without leaking the recovery marker into the payload.
pub(super) fn usage_limit_interrupt_requested_event(
    command: &Map<String, Value>,
    thread_id: &str,
    created_at: &str,
    turn_id: &str,
) -> OutEvent {
    let mut payload = Map::new();
    payload.insert("threadId".into(), json!(thread_id));
    payload.insert("turnId".into(), json!(turn_id));
    if let Some(requested_by) = command.get("requestedBy") {
        payload.insert("requestedBy".into(), requested_by.clone());
    }
    payload.insert("createdAt".into(), json!(created_at));
    out_event(
        "thread.turn-interrupt-requested",
        thread_id,
        created_at,
        Value::Object(payload),
    )
}

/// Upstream `decideOrchestrationCommand` recovery cancellation path. A foreign
/// recovery id is an accepted no-op that preserves the replacement wait; an
/// owned id clears the wait/bookkeeping and, while resuming, also emits the
/// ordinary interrupt targeted at the recorded resumed turn.
pub(super) fn turn_interrupt_usage_limit_recovery(
    command: &Map<String, Value>,
    recovery_id: &str,
) -> Result<Value, WsErr> {
    let command_id = require_command_id(command)?;
    let thread_id = s(command, "threadId").ok_or_else(|| err("missing threadId"))?;
    let created_at = s(command, "createdAt").ok_or_else(|| err("missing createdAt"))?;
    let conn = open_state_rw()?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| err(e.to_string()))?;
    require_thread(&conn, &thread_id)?;
    let mut ctx = usage_ctx(&conn, &thread_id)?;
    usage_ctx_session(&conn, &thread_id, &mut ctx);
    let occurred_at = iso_now_ms();
    match plan_usage_limit_interrupt(
        &ctx.recovery,
        recovery_id,
        ctx.goal.as_deref(),
        ctx.goal_paused_at.as_deref(),
        &occurred_at,
    ) {
        UsageLimitInterruptPlan::Noop => {
            let meta = usage_limit_meta_event(&thread_id, &occurred_at, &Map::new());
            let seq = commit_events(&conn, &[meta], command)?;
            update_projection(&conn, &thread_id, &[("updated_at", json!(occurred_at))])?;
            Ok(json!({ "sequence": seq }))
        }
        UsageLimitInterruptPlan::Cancel {
            patch,
            stop_turn_id,
        } => {
            let cancelled_turn_id = patch
                .get("usageLimitRecoveryCancelledTurnId")
                .cloned()
                .unwrap_or(Value::Null);
            let mut goal_paused_at = patch.get("goalPausedAt").cloned();
            let mut events = vec![usage_limit_meta_event(&thread_id, &occurred_at, &patch)];
            if let Some(resumed_turn_id) = stop_turn_id {
                // Keep the ordinary exact-turn guard: only cancel the provider
                // when the recorded resumed turn is the live active turn.
                if should_cancel_active_turn(&conn, &thread_id, Some(&resumed_turn_id)) {
                    cancel_any_provider_turn(&thread_id);
                }
                let mut interrupt = usage_limit_interrupt_requested_event(
                    command,
                    &thread_id,
                    &created_at,
                    &resumed_turn_id,
                );
                // Upstream's plain interrupt decision re-evaluates the goal
                // pause against the pre-command projection and links the
                // interrupt to that pause event.
                if let Some(pause_at) = turn_interrupt_goal_pause_at(
                    &conn,
                    &thread_id,
                    command_id,
                    Some(&resumed_turn_id),
                )? {
                    let pause = out_event(
                        "thread.meta-updated",
                        &thread_id,
                        &pause_at,
                        json!({
                            "threadId": thread_id,
                            "goalPausedAt": pause_at,
                            "updatedAt": pause_at,
                        }),
                    );
                    interrupt.causation_event_id = Some(pause.event_id.clone());
                    goal_paused_at = Some(json!(pause_at));
                    events.push(pause);
                }
                events.push(interrupt);
            }
            let mut sets = vec![
                ("usage_limit_recovery_json", Value::Null),
                ("usage_limit_recovery_source_json", Value::Null),
                (
                    "usage_limit_recovery_cancelled_at",
                    json!(occurred_at.clone()),
                ),
                ("usage_limit_recovery_cancelled_turn_id", cancelled_turn_id),
                ("updated_at", json!(occurred_at)),
            ];
            if let Some(pause) = goal_paused_at {
                sets.push(("goal_paused_at", pause));
            }
            let seq = commit_events(&conn, &events, command)?;
            update_projection(&conn, &thread_id, &sets)?;
            Ok(json!({ "sequence": seq }))
        }
    }
}

pub(super) struct UsageLimitStopFence {
    pub(super) preserve_cancellation: bool,
    recovery_present: bool,
    cancelled_at: String,
    cancelled_turn_id: Option<String>,
}

impl UsageLimitStopFence {
    // Keep the wire event and the SQLite projection in sync. A stop without
    // a recovery still records which turn must not arm a later recovery.
    fn record_cancellation(
        &self,
        fields: &mut Map<String, Value>,
        sets: &mut Vec<(&'static str, Value)>,
    ) {
        if self.preserve_cancellation {
            return;
        }
        let at = json!(self.cancelled_at);
        let turn = json!(self.cancelled_turn_id);
        fields.insert("usageLimitRecoveryCancelledAt".into(), at.clone());
        fields.insert("usageLimitRecoveryCancelledTurnId".into(), turn.clone());
        sets.push(("usage_limit_recovery_cancelled_at", at));
        sets.push(("usage_limit_recovery_cancelled_turn_id", turn));
    }

    pub(super) fn clear_recovery(
        &self,
        fields: &mut Map<String, Value>,
        sets: &mut Vec<(&'static str, Value)>,
    ) {
        fields.insert("usageLimitRecovery".into(), Value::Null);
        sets.push(("usage_limit_recovery_json", Value::Null));
        self.record_cancellation(fields, sets);
    }

    // The caller owns event order. Session stops prepend the metadata event,
    // whereas turn interrupts append it after the interrupt request.
    pub(super) fn apply_to_stop(
        &self,
        thread_id: &str,
        stop: &mut OutEvent,
        sets: &mut Vec<(&'static str, Value)>,
    ) -> Result<Option<OutEvent>, WsErr> {
        if self.recovery_present {
            let mut patch = Map::new();
            self.clear_recovery(&mut patch, sets);
            sets.push(("updated_at", json!(self.cancelled_at)));
            return Ok(Some(usage_limit_meta_event(
                thread_id,
                &self.cancelled_at,
                &patch,
            )));
        }
        let fields = stop
            .payload
            .as_object_mut()
            .ok_or_else(|| err("interrupt payload must be an object"))?;
        self.record_cancellation(fields, sets);
        Ok(None)
    }
}

/// Upstream's generic `thread.turn.interrupt` / `thread.session.stop`
/// cancellation fence: every Stop that is not explicitly aimed elsewhere
/// clears an owned recovery wait and records which turn was cancelled so a
/// later quota refusal of that same turn cannot arm recovery.
pub(super) fn plan_usage_limit_stop_fence(
    conn: &Connection,
    thread_id: &str,
    command_id: &str,
    requested_turn_id: Option<&str>,
    is_interrupt: bool,
    now: &str,
) -> Result<Option<UsageLimitStopFence>, WsErr> {
    let mut ctx = usage_ctx(conn, thread_id)?;
    usage_ctx_session(conn, thread_id, &mut ctx);
    if is_interrupt
        && (is_mate_delegation_stop_command(command_id)
            || is_different_usage_limit_stop_target(
                conn,
                thread_id,
                requested_turn_id,
                &ctx.recovery,
                &ctx.recovery_source,
            ))
    {
        return Ok(None);
    }
    let latest = latest_turn(conn, thread_id).map(|(id, ..)| id);
    let cancelled_turn_id = requested_turn_id
        .map(str::to_string)
        .or_else(|| ctx.session_active_turn_id.clone())
        .or(latest)
        .or_else(|| ctx.latest_turn_id.clone());
    Ok(Some(UsageLimitStopFence {
        preserve_cancellation: false,
        recovery_present: ctx.recovery.is_object(),
        cancelled_at: now.to_string(),
        cancelled_turn_id,
    }))
}

fn usage_limit_meta_event(
    thread_id: &str,
    occurred_at: &str,
    patch: &Map<String, Value>,
) -> OutEvent {
    let mut payload = Map::new();
    payload.insert("threadId".into(), json!(thread_id));
    payload.insert("updatedAt".into(), json!(occurred_at));
    for (k, v) in patch {
        payload.insert(k.clone(), v.clone());
    }
    out_event(
        "thread.meta-updated",
        thread_id,
        occurred_at,
        Value::Object(payload),
    )
}

fn usage_required_trimmed_string<'a>(
    value: Option<&'a Value>,
    path: &str,
) -> Result<&'a str, WsErr> {
    match value {
        Some(Value::String(value)) if !value.trim().is_empty() => Ok(value.trim()),
        _ => Err(err(format!("{path} must be a non-empty string"))),
    }
}

fn usage_optional_trimmed_string<'a>(
    value: Option<&'a Value>,
    path: &str,
) -> Result<Option<&'a str>, WsErr> {
    match value {
        None => Ok(None),
        Some(Value::String(value)) if !value.trim().is_empty() => Ok(Some(value.trim())),
        _ => Err(err(format!("{path} must be a non-empty string"))),
    }
}

fn usage_required_string<'a>(value: Option<&'a Value>, path: &str) -> Result<&'a str, WsErr> {
    match value {
        Some(Value::String(value)) => Ok(value.as_str()),
        _ => Err(err(format!("{path} must be a string"))),
    }
}

fn usage_optional_string<'a>(
    value: Option<&'a Value>,
    path: &str,
) -> Result<Option<&'a str>, WsErr> {
    match value {
        None => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.as_str())),
        _ => Err(err(format!("{path} must be a string"))),
    }
}

fn usage_nonnegative_int(value: Option<&Value>, path: &str) -> Result<i64, WsErr> {
    value
        .and_then(Value::as_i64)
        .filter(|value| *value >= 0)
        .ok_or_else(|| err(format!("{path} must be a non-negative integer")))
}

fn parse_usage_limit_source(value: Option<&Value>, command_type: &str) -> Result<Value, WsErr> {
    let Some(Value::Object(source)) = value else {
        return Err(err(format!("{command_type}: source must be an object")));
    };
    let path = |field: &str| format!("{command_type}: source.{field}");
    let turn_id = usage_required_trimmed_string(source.get("turnId"), &path("turnId"))?.to_string();
    let binding_key =
        usage_required_trimmed_string(source.get("bindingKey"), &path("bindingKey"))?.to_string();
    let policy_epoch = usage_nonnegative_int(source.get("policyEpoch"), &path("policyEpoch"))?;
    let mut normalized = Map::new();
    normalized.insert("turnId".into(), json!(turn_id));
    normalized.insert("bindingKey".into(), json!(binding_key));
    normalized.insert("policyEpoch".into(), json!(policy_epoch));
    if let Some(sequence) = source.get("admissionSequence") {
        let sequence = usage_nonnegative_int(Some(sequence), &path("admissionSequence"))?;
        normalized.insert("admissionSequence".into(), json!(sequence));
    }
    Ok(Value::Object(normalized))
}

enum UsageLimitCommand {
    Admit {
        recovery_id: Option<String>,
        admission_sequence: i64,
        policy_epoch: i64,
    },
    Source {
        expected_binding_key: Option<String>,
        source: Value,
    },
    Started {
        recovery_id: String,
        turn_id: String,
    },
    Finish {
        recovery_id: String,
        turn_id: String,
    },
    CancelTurn {
        recovery_id: String,
        source_turn_id: String,
        turn_id: String,
    },
    Other,
}

fn parse_usage_limit_command(
    command_type: &str,
    command: &Map<String, Value>,
) -> Result<UsageLimitCommand, WsErr> {
    usage_required_trimmed_string(command.get("commandId"), "commandId")?;
    usage_required_trimmed_string(command.get("threadId"), "threadId")?;
    usage_required_string(command.get("createdAt"), "createdAt")?;
    let field_path = |field: &str| format!("{command_type}: {field}");
    match command_type {
        "thread.usage-limit.admit" => Ok(UsageLimitCommand::Admit {
            recovery_id: usage_optional_trimmed_string(
                command.get("recoveryId"),
                &field_path("recoveryId"),
            )?
            .map(str::to_string),
            admission_sequence: usage_nonnegative_int(
                command.get("admissionSequence"),
                &field_path("admissionSequence"),
            )?,
            policy_epoch: usage_nonnegative_int(
                command.get("policyEpoch"),
                &field_path("policyEpoch"),
            )?,
        }),
        "thread.usage-limit.source" => Ok(UsageLimitCommand::Source {
            expected_binding_key: usage_optional_string(
                command.get("expectedBindingKey"),
                &field_path("expectedBindingKey"),
            )?
            .map(str::to_string),
            source: parse_usage_limit_source(command.get("source"), command_type)?,
        }),
        "thread.usage-limit.started" => Ok(UsageLimitCommand::Started {
            recovery_id: usage_required_trimmed_string(
                command.get("recoveryId"),
                &field_path("recoveryId"),
            )?
            .to_string(),
            turn_id: usage_required_trimmed_string(command.get("turnId"), &field_path("turnId"))?
                .to_string(),
        }),
        "thread.usage-limit.finish" => Ok(UsageLimitCommand::Finish {
            recovery_id: usage_required_trimmed_string(
                command.get("recoveryId"),
                &field_path("recoveryId"),
            )?
            .to_string(),
            turn_id: usage_required_trimmed_string(command.get("turnId"), &field_path("turnId"))?
                .to_string(),
        }),
        "thread.usage-limit.cancel-turn" => Ok(UsageLimitCommand::CancelTurn {
            recovery_id: usage_required_trimmed_string(
                command.get("recoveryId"),
                &field_path("recoveryId"),
            )?
            .to_string(),
            source_turn_id: usage_required_trimmed_string(
                command.get("sourceTurnId"),
                &field_path("sourceTurnId"),
            )?
            .to_string(),
            turn_id: usage_required_trimmed_string(command.get("turnId"), &field_path("turnId"))?
                .to_string(),
        }),
        _ => Ok(UsageLimitCommand::Other),
    }
}

fn usage_recovery_matches_resumed_turn(ctx: &UsageCtx, recovery_id: &str, turn_id: &str) -> bool {
    !ctx.recovery.is_null()
        && ctx.recovery.get("id").and_then(Value::as_str) == Some(recovery_id)
        && ctx.recovery.get("state").and_then(Value::as_str) == Some("resuming")
        && match ctx.recovery.get("resumedTurnId") {
            None => true,
            Some(value) => value.as_str() == Some(turn_id),
        }
}

pub(super) fn usage_limit_dispatch(command: &Map<String, Value>) -> Result<Value, WsErr> {
    let conn = open_state_rw()?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| err(e.to_string()))?;
    usage_limit_dispatch_with_conn(&conn, command)
}

pub(super) fn usage_limit_dispatch_with_conn(
    conn: &Connection,
    command: &Map<String, Value>,
) -> Result<Value, WsErr> {
    let created_at = s(command, "createdAt").unwrap_or_else(iso_now_ms);
    let command_type = s(command, "type").unwrap_or_default();
    let parsed = parse_usage_limit_command(&command_type, command)?;
    let thread_id = s(command, "threadId").ok_or_else(|| err("missing threadId"))?;
    require_thread(conn, &thread_id)?;
    let mut ctx = usage_ctx(conn, &thread_id)?;
    usage_ctx_session(conn, &thread_id, &mut ctx);
    let occurred_at = iso_now_ms();
    let gv = |v: &Value, k: &str| v.get(k).cloned().unwrap_or(Value::Null);
    let gc = |k: &str| command.get(k).cloned().unwrap_or(Value::Null);
    let gs = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(String::from);
    let mut patch = Map::new();
    let mut extra_events: Vec<OutEvent> = Vec::new();

    match parsed {
        UsageLimitCommand::Admit {
            recovery_id,
            admission_sequence,
            policy_epoch,
        } => {
            let stale_episode = recovery_id.as_deref().is_some_and(|rid| {
                ctx.recovery.get("id").and_then(Value::as_str) != Some(rid)
                    || ctx.recovery.get("state").and_then(Value::as_str) != Some("resuming")
                    || !crate::usage_limit::policy_epoch_matches(
                        &gv(&ctx.recovery, "policyEpoch"),
                        &json!(policy_epoch),
                    )
            });
            if !stale_episode {
                let current = ctx
                    .recovery_source
                    .get("admissionSequence")
                    .and_then(Value::as_i64);
                if current.map_or(true, |current| current <= admission_sequence) {
                    patch.insert(
                        "usageLimitRecoverySource".into(),
                        json!({
                            "turnId": format!("pending:{admission_sequence}"),
                            "bindingKey": "admission",
                            "admissionSequence": admission_sequence,
                            "policyEpoch": policy_epoch,
                        }),
                    );
                }
            }
        }
        UsageLimitCommand::Source {
            expected_binding_key,
            source,
        } => {
            let active_turn_matches = source
                .get("turnId")
                .and_then(Value::as_str)
                .is_some_and(|turn_id| ctx.session_active_turn_id.as_deref() == Some(turn_id));
            let binding_matches = expected_binding_key.as_deref().is_none_or(|expected| {
                ctx.recovery_source
                    .get("bindingKey")
                    .and_then(Value::as_str)
                    == Some(expected)
            });
            if active_turn_matches && binding_matches {
                patch.insert("usageLimitRecoverySource".into(), source);
            }
        }
        UsageLimitCommand::Started {
            recovery_id,
            turn_id,
        } => {
            if usage_recovery_matches_resumed_turn(&ctx, &recovery_id, &turn_id) {
                let mut next = ctx.recovery.clone();
                next["resumedTurnId"] = json!(turn_id);
                patch.insert("usageLimitRecovery".into(), next);
            }
        }
        UsageLimitCommand::Finish {
            recovery_id,
            turn_id,
        } => {
            if usage_recovery_matches_resumed_turn(&ctx, &recovery_id, &turn_id) {
                patch.insert("usageLimitRecovery".into(), Value::Null);
            }
        }
        UsageLimitCommand::CancelTurn {
            recovery_id,
            source_turn_id,
            turn_id,
        } => {
            let lt = latest_turn(conn, &thread_id);
            let latest_id = lt.as_ref().map(|(id, ..)| id.as_str());
            let matches_turn = latest_id == Some(source_turn_id.as_str())
                || latest_id == Some(turn_id.as_str())
                || ctx.session_active_turn_id.as_deref() == Some(turn_id.as_str());
            if matches_turn {
                patch.insert(
                    "usageLimitRecoveryCancelledAt".into(),
                    json!(occurred_at.as_str()),
                );
                patch.insert(
                    "usageLimitRecoveryCancelledTurnId".into(),
                    json!(turn_id.as_str()),
                );
                let rec_match = !ctx.recovery.is_null()
                    && (ctx.recovery.get("id").and_then(Value::as_str)
                        == Some(recovery_id.as_str())
                        || ctx.recovery.get("turnId").and_then(Value::as_str)
                            == Some(turn_id.as_str())
                        || ctx.recovery.get("resumedTurnId").and_then(Value::as_str)
                            == Some(turn_id.as_str()));
                if rec_match {
                    patch.insert("usageLimitRecovery".into(), Value::Null);
                    let goal_active = ctx
                        .goal
                        .as_deref()
                        .is_some_and(|goal| !goal.trim().is_empty());
                    let owned_pause = ctx.recovery.get("goalPausedAt").is_some();
                    if owned_pause && ctx.goal_paused_at.is_none() && goal_active {
                        patch.insert("goalPausedAt".into(), json!(occurred_at.as_str()));
                    }
                }
            }
        }
        UsageLimitCommand::Other => match command_type.as_str() {
            "thread.usage-limit.defer" => {
                let paused_at = ctx
                    .goal
                    .as_deref()
                    .map(|g| g.trim())
                    .filter(|g| !g.is_empty())
                    .map(|_| occurred_at.clone());
                if gs(&ctx.recovery, "id") == s(command, "recoveryId")
                    && gs(&ctx.recovery, "state").as_deref() == Some("resuming")
                    && ctx.recovery.get("resumedTurnId").is_none()
                {
                    let mut next = ctx.recovery.clone();
                    next["state"] = json!("waiting");
                    if let Some(pa) = &paused_at {
                        next["goalStartedAt"] = ctx
                            .goal_started_at
                            .clone()
                            .map_or(Value::Null, |v| json!(v));
                        next["goalPausedAt"] = json!(pa);
                    }
                    patch.insert("usageLimitRecovery".into(), next);
                    if let Some(pa) = paused_at {
                        patch.insert("goalPausedAt".into(), json!(pa));
                    }
                }
            }
            "thread.usage-limit.cancel" => {
                let matches = command
                    .get("recoveryId")
                    .map_or(true, |rid| gv(&ctx.recovery, "id") == *rid);
                if matches {
                    patch.insert("usageLimitRecovery".into(), Value::Null);
                    patch.insert("usageLimitRecoverySource".into(), Value::Null);
                    patch.insert("usageLimitRecoveryCancelledAt".into(), json!(iso_now_ms()));
                    let lt = latest_turn(&conn, &thread_id);
                    let cancelled_turn = ctx
                        .session_active_turn_id
                        .clone()
                        .or_else(|| lt.as_ref().map(|(id, ..)| id.clone()));
                    patch.insert(
                        "usageLimitRecoveryCancelledTurnId".into(),
                        cancelled_turn.map_or(Value::Null, |v| json!(v)),
                    );
                    let goal_active = ctx
                        .goal
                        .as_deref()
                        .map(|g| !g.trim().is_empty())
                        .unwrap_or(false);
                    if ctx.recovery.get("goalPausedAt").is_some()
                        && ctx.goal_paused_at.is_none()
                        && goal_active
                    {
                        patch.insert("goalPausedAt".into(), json!(iso_now_ms()));
                    }
                }
            }
            "thread.usage-limit.schedule" => {
                let recovery = gc("recovery");
                let lt = latest_turn(&conn, &thread_id);
                let reset_ms = recovery
                    .get("resetAt")
                    .and_then(Value::as_str)
                    .and_then(iso_ms);
                let cancelled = ctx.cancelled_turn_id.as_deref()
                    == recovery.get("turnId").and_then(Value::as_str)
                    || (ctx.cancelled_turn_id.is_none()
                        && ctx.cancelled_at.is_some()
                        && lt.as_ref().map_or(false, |(_, _, req)| {
                            req.as_str() <= ctx.cancelled_at.as_deref().unwrap_or("")
                        }));
                let source = &ctx.recovery_source;
                let model = &ctx.model_selection;
                let goal_active = ctx
                    .goal
                    .as_deref()
                    .map(|g| !g.trim().is_empty())
                    .unwrap_or(false);
                let reject = source.is_null()
                    || gs(source, "bindingKey").as_deref() == Some("pending")
                    || gv(source, "turnId") != gv(&recovery, "turnId")
                    || gv(source, "bindingKey") != gv(&recovery, "bindingKey")
                    || !crate::usage_limit::policy_epoch_matches(
                        &gv(source, "policyEpoch"),
                        &gv(&recovery, "policyEpoch"),
                    )
                    || lt.is_none()
                    || lt.as_ref().map(|(id, ..)| id.as_str())
                        != recovery.get("turnId").and_then(Value::as_str)
                    || lt.as_ref().map(|(_, st, _)| st.as_str()) != Some("error")
                    || cancelled
                    || ctx.archived_at.is_some()
                    || ctx.settled_at.is_some()
                    || ctx.parent_thread_id.is_some()
                    || ctx.interaction_mode == "plan"
                    || ctx.sidechat_expired
                    || ctx.claude_cache_review.is_some()
                    || reset_ms.is_none()
                    || reset_ms.unwrap() <= iso_ms(&created_at).unwrap_or(0)
                    || (ctx.last_reset_at.is_some()
                        && reset_ms.unwrap()
                            <= iso_ms(ctx.last_reset_at.as_deref().unwrap_or("")).unwrap_or(0))
                    || gs(model, "provider") != gs(&recovery, "provider")
                    || gs(model, "instanceId")
                        .unwrap_or_else(|| gs(model, "provider").unwrap_or_default())
                        != gs(&recovery, "providerInstanceId").unwrap_or_default()
                    || gs(model, "model") != gs(&recovery, "model")
                    || (goal_active && ctx.goal_paused_at.is_some());
                if !reject {
                    let paused_at = goal_active.then(|| occurred_at.clone());
                    let mut next = recovery.clone();
                    next["state"] = json!("waiting");
                    if let Some(pa) = &paused_at {
                        next["goalStartedAt"] = ctx
                            .goal_started_at
                            .clone()
                            .map_or(Value::Null, |v| json!(v));
                        next["goalPausedAt"] = json!(pa);
                    }
                    patch.insert("usageLimitRecovery".into(), next);
                    if let Some(pa) = paused_at {
                        patch.insert("goalPausedAt".into(), json!(pa));
                    }
                }
            }
            "thread.usage-limit.resume" => {
                let recovery = ctx.recovery.clone();
                let rid_ok = !recovery.is_null()
                    && gs(&recovery, "id") == s(command, "recoveryId")
                    && gs(&recovery, "state").as_deref() != Some("resuming");
                if !rid_ok {
                    // emit meta-updated with empty patch
                } else {
                    let lt = latest_turn(&conn, &thread_id);
                    let model = &ctx.model_selection;
                    let rec_paused = recovery.get("goalPausedAt").and_then(Value::as_str);
                    let goal_mismatch = rec_paused.is_some()
                        && (ctx.goal_paused_at.as_deref() != rec_paused
                            || ctx.goal_started_at != gs(&recovery, "goalStartedAt"));
                    let stale = !crate::usage_limit::policy_epoch_matches(
                        &gv(&recovery, "policyEpoch"),
                        &gc("policyEpoch"),
                    ) || ctx.archived_at.is_some()
                        || ctx.settled_at.is_some()
                        || ctx.parent_thread_id.is_some()
                        || ctx.sidechat_expired
                        || lt.as_ref().map(|(id, ..)| id.as_str())
                            != recovery.get("turnId").and_then(Value::as_str)
                        || lt.as_ref().map(|(_, st, _)| st.as_str()) != Some("error")
                        || gs(model, "provider") != gs(&recovery, "provider")
                        || gs(model, "instanceId")
                            .unwrap_or_else(|| gs(model, "provider").unwrap_or_default())
                            != gs(&recovery, "providerInstanceId").unwrap_or_default()
                        || gs(model, "model") != gs(&recovery, "model")
                        || goal_mismatch;
                    if stale {
                        patch.insert("usageLimitRecovery".into(), Value::Null);
                    } else {
                        let now_ms = iso_ms(&iso_now_ms()).unwrap_or(0);
                        let not_ready = recovery
                            .get("resetAt")
                            .and_then(Value::as_str)
                            .and_then(iso_ms)
                            .map_or(false, |r| r > now_ms)
                            || thread_has_in_flight(&conn, &thread_id)?
                            || ctx.pending_approvals > 0
                            || ctx.pending_inputs > 0
                            || ctx.claude_cache_review.is_some()
                            || thread_has_revert_in_progress(&conn, &thread_id)?
                            || ctx.interaction_mode == "plan"
                            || ctx
                                .snoozed_until
                                .as_deref()
                                .and_then(iso_ms)
                                .map_or(false, |s| s > now_ms);
                        if not_ready {
                            return Err(err("Usage-limit recovery is not ready."));
                        }
                        // goalPatch for goalPaused=false
                        let mut goal_patch = Map::new();
                        if rec_paused.is_some() {
                            let goal_active = ctx
                                .goal
                                .as_deref()
                                .map(|g| !g.trim().is_empty())
                                .unwrap_or(false);
                            if goal_active && ctx.goal_paused_at.is_some() {
                                let started_ms =
                                    ctx.goal_started_at.as_deref().and_then(iso_ms).unwrap_or(0);
                                let paused_ms =
                                    ctx.goal_paused_at.as_deref().and_then(iso_ms).unwrap_or(0);
                                let occurred_ms = iso_ms(&occurred_at).unwrap_or(0);
                                let rebased = if started_ms > 0 && paused_ms > 0 {
                                    occurred_ms - (paused_ms - started_ms).max(0)
                                } else {
                                    occurred_ms
                                };
                                goal_patch
                                    .insert("goalStartedAt".into(), json!(iso_from_ms(rebased)));
                                goal_patch.insert("goalPausedAt".into(), Value::Null);
                            }
                        }
                        let mut next_recovery = recovery.clone();
                        next_recovery["state"] = json!("resuming");
                        patch.insert("usageLimitRecovery".into(), next_recovery.clone());
                        patch.insert(
                            "usageLimitRecoveryLastResetAt".into(),
                            gv(&recovery, "resetAt"),
                        );
                        for (k, v) in &goal_patch {
                            patch.insert(k.clone(), v.clone());
                        }
                        let goal_started =
                            goal_patch.get("goalStartedAt").cloned().unwrap_or_else(|| {
                                ctx.goal_started_at
                                    .clone()
                                    .map_or(Value::Null, |v| json!(v))
                            });
                        let mut cont = out_event(
                            "thread.goal-continuation-requested",
                            &thread_id,
                            &created_at,
                            json!({
                                "threadId": thread_id,
                                "goalStartedAt": goal_started,
                                "trigger": "turn-completed",
                                "sourceTurnId": gv(&recovery, "turnId"),
                                "usageLimitRecovery": next_recovery,
                                "createdAt": created_at,
                            }),
                        );
                        cont.causation_event_id = None;
                        extra_events.push(cont);
                    }
                }
            }
            _ => {
                return Err(err(format!(
                    "unsupported usage-limit command {command_type}"
                )));
            }
        },
    }

    let meta = usage_limit_meta_event(&thread_id, &occurred_at, &patch);
    let meta_payload = meta.payload.clone();
    let causation = meta.event_id.clone();
    for ev in &mut extra_events {
        if ev.causation_event_id.is_none() {
            ev.causation_event_id = Some(causation.clone());
        }
    }
    let mut events = vec![meta];
    events.extend(extra_events);
    let seq = commit_events(conn, &events, command)?;
    replay_projection_event(
        conn,
        "thread.meta-updated",
        &thread_id,
        &meta_payload,
        seq,
        &occurred_at,
    )?;
    Ok(json!({ "sequence": seq }))
}

#[cfg(test)]
mod usage_limit_lifecycle_tests;

#[cfg(test)]
mod usage_limit_stop_command_tests;

#[cfg(test)]
mod usage_limit_command_tests;
