use super::*;
use std::path::PathBuf;
use std::sync::MutexGuard;

fn instance_config(home: &std::path::Path, driver: &str, key: &str) -> Value {
    match driver {
        "claudeAgent" => json!({
            "homePath": home.join(format!("claude-home-{key}")).to_string_lossy(),
            "configDir": home.join(format!("claude-config-{key}")).to_string_lossy(),
            "secureStorageDir": home.join(format!("claude-secure-{key}")).to_string_lossy(),
            "binaryPath": "claude",
        }),
        "codex" => json!({
            "homePath": home.join(format!("codex-home-{key}")).to_string_lossy(),
            "shadowHomePath": home.join(format!("codex-shadow-{key}")).to_string_lossy(),
            "binaryPath": "codex",
        }),
        "opencode" => json!({
            "serverUrl": "http://127.0.0.1:1",
            "binaryPath": "opencode",
        }),
        "droid" => json!({
            "binaryPath": "droid",
        }),
        _ => json!({}),
    }
}

struct Fixture {
    _guard: MutexGuard<'static, ()>,
    home: PathBuf,
    previous_home: Option<String>,
    instances: HashMap<&'static str, String>,
    project_id: String,
}

impl Fixture {
    fn new(tag: &str, specs: &[(&'static str, &str)]) -> Self {
        let guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous_home = std::env::var("SYNARA_HOME").ok();
        let home = std::env::temp_dir().join(format!(
            "synara-protected-continuation-{}-{tag}-{}",
            std::process::id(),
            uuid_v4()
        ));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("userdata")).unwrap();
        std::fs::create_dir_all(home.join("repo")).unwrap();
        unsafe {
            std::env::set_var("SYNARA_HOME", &home);
        }
        crate::migrations::run_state_migrations()
            .map_err(|error| error.0)
            .unwrap();

        let mut instances = HashMap::new();
        let mut patch = Map::new();
        for (key, driver) in specs {
            let id = format!("pc_{driver}_{tag}_{key}_{}", uuid_v4().replace('-', ""));
            let config = instance_config(&home, driver, key);
            for field in [
                "homePath",
                "configDir",
                "secureStorageDir",
                "shadowHomePath",
            ] {
                if let Some(path) = config.get(field).and_then(Value::as_str) {
                    let _ = std::fs::create_dir_all(path);
                }
            }
            patch.insert(
                id.clone(),
                json!({
                    "driver": driver,
                    "displayName": format!("{driver} {key}"),
                    "enabled": true,
                    "config": config,
                }),
            );
            instances.insert(*key, id);
        }
        crate::server_settings::update_settings(&json!({
            "providerInstances": Value::Object(patch)
        }))
        .unwrap();

        let project_id = format!("project-{tag}-{}", uuid_v4());
        let conn = open_state_rw().unwrap();
        conn.execute(
            "INSERT INTO projection_projects \
             (project_id, kind, title, workspace_root, scripts_json, created_at, updated_at) \
             VALUES (?1, 'project', 'Protected continuation test', ?2, '[]', \
                     '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
            params![project_id, home.join("repo").to_string_lossy().to_string()],
        )
        .unwrap();
        drop(conn);
        Self {
            _guard: guard,
            home,
            previous_home,
            instances,
            project_id,
        }
    }

    fn instance(&self, key: &str) -> String {
        self.instances
            .get(key)
            .cloned()
            .expect("configured instance")
    }

    fn conn(&self) -> Connection {
        open_state_rw().unwrap()
    }

    fn create_thread(&self, tag: &str, model_selection: &Value) -> String {
        let thread_id = format!("thread-{tag}-{}", uuid_v4());
        let mut command = Map::new();
        command.insert("type".into(), json!("thread.create"));
        command.insert("commandId".into(), json!(uuid_v4()));
        command.insert("threadId".into(), json!(thread_id));
        command.insert("projectId".into(), json!(self.project_id));
        command.insert("title".into(), json!("Protected continuation test"));
        command.insert("createdAt".into(), json!("2026-01-01T00:00:01.000Z"));
        command.insert("modelSelection".into(), model_selection.clone());
        thread_create(&command).unwrap();
        thread_id
    }

    fn seed_claude_binding(&self, thread_id: &str, instance_id: &str, model: &str, cursor: &str) {
        let conn = self.conn();
        let selection = json!({
            "provider": "claudeAgent",
            "instanceId": instance_id,
            "model": model,
        });
        synchronize_claude_launch_binding(&conn, thread_id, Some(&selection), &iso_now_ms())
            .unwrap();
        record_claude_session_cursor(&conn, thread_id, cursor, &iso_now_ms()).unwrap();
    }

    fn seed_codex_binding(&self, thread_id: &str, instance_id: &str, model: &str, cursor: &str) {
        let settings = crate::server_settings::current();
        let instance = crate::provider_instances::resolve_instance(
            &settings,
            Some(instance_id),
            Some("codex"),
        )
        .expect("configured codex instance");
        let base_env: Vec<(String, String)> = std::env::vars().collect();
        let home_dir = crate::server_lifecycle::canonical_workspace_roots()
            .0
            .to_string_lossy()
            .into_owned();
        let identity = crate::usage_limit_binding::codex_continuation_identity_for_instance(
            crate::usage_limit_binding::current_platform(),
            &base_env,
            &home_dir,
            &instance,
        )
        .expect("codex continuation identity");
        let selection = json!({
            "provider": "codex",
            "instanceId": instance_id,
            "model": model,
        });
        let payload = json!({
            "providerInstanceId": instance_id,
            "modelSelection": selection,
            "continuationIdentity": identity,
        });
        let cursor = json!({ "threadId": cursor }).to_string();
        let conn = self.conn();
        conn.execute(
            "INSERT INTO provider_session_runtime \
             (thread_id, provider_name, adapter_key, status, last_seen_at, \
              resume_cursor_json, provider_instance_id, runtime_payload_json) \
             VALUES (?1, 'codex', 'codex', 'stopped', ?2, ?3, ?4, ?5) \
             ON CONFLICT(thread_id) DO UPDATE SET \
              provider_name = excluded.provider_name, \
              adapter_key = excluded.adapter_key, \
              status = excluded.status, \
              last_seen_at = excluded.last_seen_at, \
              resume_cursor_json = excluded.resume_cursor_json, \
              provider_instance_id = excluded.provider_instance_id, \
              runtime_payload_json = excluded.runtime_payload_json",
            params![
                thread_id,
                iso_now_ms(),
                cursor,
                instance_id,
                payload.to_string()
            ],
        )
        .unwrap();
    }

    fn seed_unprotected_binding(
        &self,
        thread_id: &str,
        provider: &str,
        instance_id: &str,
        cursor: &str,
    ) {
        let conn = self.conn();
        conn.execute(
            "INSERT INTO provider_session_runtime \
             (thread_id, provider_name, adapter_key, status, last_seen_at, \
              resume_cursor_json, provider_instance_id, runtime_payload_json) \
             VALUES (?1, ?2, ?2, 'stopped', ?3, ?4, ?5, ?6)",
            params![
                thread_id,
                provider,
                iso_now_ms(),
                json!({ "resume": cursor }).to_string(),
                instance_id,
                json!({
                    "providerInstanceId": instance_id,
                    "resume": cursor,
                })
                .to_string(),
            ],
        )
        .unwrap();
    }

    fn runtime_row(
        &self,
        conn: &Connection,
        thread_id: &str,
    ) -> (String, Option<String>, Option<String>, Option<String>) {
        conn.query_row(
            "SELECT provider_name, provider_instance_id, resume_cursor_json, \
                    runtime_payload_json \
             FROM provider_session_runtime WHERE thread_id = ?1",
            params![thread_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap()
    }

    fn model_selection(&self, conn: &Connection, thread_id: &str) -> Value {
        let raw: String = conn
            .query_row(
                "SELECT model_selection_json FROM projection_threads WHERE thread_id = ?1",
                params![thread_id],
                |row| row.get(0),
            )
            .unwrap();
        serde_json::from_str(&raw).unwrap()
    }

    fn event_count(&self, conn: &Connection, thread_id: &str) -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM orchestration_events \
             WHERE aggregate_kind = 'thread' AND stream_id = ?1",
            params![thread_id],
            |row| row.get(0),
        )
        .unwrap()
    }

    fn dispatch_meta_update(
        &self,
        thread_id: &str,
        model_selection: Value,
        provider_handoff: bool,
    ) -> Result<Value, WsErr> {
        let mut command = Map::new();
        command.insert("type".into(), json!("thread.meta.update"));
        command.insert("commandId".into(), json!(uuid_v4()));
        command.insert("threadId".into(), json!(thread_id));
        command.insert("modelSelection".into(), model_selection);
        if provider_handoff {
            command.insert("providerHandoff".into(), json!(true));
        }
        handle("orchestration.dispatchCommand", &Value::Object(command))
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let mut cleanup = Map::new();
        for id in self.instances.values() {
            cleanup.insert(id.clone(), Value::Null);
        }
        let _ = crate::server_settings::update_settings(&json!({
            "providerInstances": Value::Object(cleanup)
        }));
        unsafe {
            match &self.previous_home {
                Some(value) => std::env::set_var("SYNARA_HOME", value),
                None => std::env::remove_var("SYNARA_HOME"),
            }
        }
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

#[test]
fn ordinary_meta_update_rejects_cross_driver_change_without_cursor_loss() {
    let fixture = Fixture::new(
        "cross",
        &[("claude_a", "claudeAgent"), ("codex_a", "codex")],
    );
    let claude_id = fixture.instance("claude_a");
    let codex_id = fixture.instance("codex_a");
    let thread_id = fixture.create_thread(
        "cross",
        &json!({
            "provider": "claudeAgent",
            "instanceId": claude_id,
            "model": "claude-opus-5-5",
        }),
    );
    fixture.seed_claude_binding(
        &thread_id,
        &claude_id,
        "claude-opus-5-5",
        "claude-native-cursor-cross",
    );
    let conn = fixture.conn();
    let runtime_before = fixture.runtime_row(&conn, &thread_id);
    let selection_before = fixture.model_selection(&conn, &thread_id);
    let events_before = fixture.event_count(&conn, &thread_id);

    let error = fixture
        .dispatch_meta_update(
            &thread_id,
            json!({
                "provider": "codex",
                "instanceId": codex_id,
                "model": "gpt-6.2-sol",
            }),
            false,
        )
        .expect_err("cross-driver change from a protected continuation must reject");
    assert_eq!(
        error.0,
        format!(
            "Cannot continue thread '{thread_id}' from provider instance '{claude_id}' \
             (claudeAgent) with '{codex_id}' (codex) because their native session storage \
             is incompatible. Start a new thread or restore the original provider home."
        )
    );
    assert_eq!(fixture.runtime_row(&conn, &thread_id), runtime_before);
    assert!(
        runtime_before
            .2
            .as_deref()
            .is_some_and(|raw| raw.contains("claude-native-cursor-cross")),
        "durable native cursor must survive the rejected change"
    );
    assert_eq!(fixture.model_selection(&conn, &thread_id), selection_before);
    assert_eq!(fixture.event_count(&conn, &thread_id), events_before);
}

#[test]
fn ordinary_meta_update_rejects_incompatible_claude_instance_and_allows_same_instance() {
    let fixture = Fixture::new(
        "same-driver",
        &[("claude_a", "claudeAgent"), ("claude_b", "claudeAgent")],
    );
    let claude_a = fixture.instance("claude_a");
    let claude_b = fixture.instance("claude_b");
    let thread_id = fixture.create_thread(
        "same-driver",
        &json!({
            "provider": "claudeAgent",
            "instanceId": claude_a,
            "model": "claude-opus-5-5",
        }),
    );
    fixture.seed_claude_binding(
        &thread_id,
        &claude_a,
        "claude-opus-5-5",
        "claude-native-cursor-same-driver",
    );
    let conn = fixture.conn();
    let runtime_before = fixture.runtime_row(&conn, &thread_id);
    let selection_before = fixture.model_selection(&conn, &thread_id);
    let events_before = fixture.event_count(&conn, &thread_id);

    let error = fixture
        .dispatch_meta_update(
            &thread_id,
            json!({
                "provider": "claudeAgent",
                "instanceId": claude_b,
                "model": "claude-opus-5-5",
            }),
            false,
        )
        .expect_err("different Claude home/account must reject");
    assert_eq!(
        error.0,
        format!(
            "Cannot continue thread '{thread_id}' from provider instance '{claude_a}' \
             (claudeAgent) with '{claude_b}' (claudeAgent) because their native session \
             storage is incompatible. Start a new thread or restore the original provider home."
        )
    );
    assert_eq!(fixture.runtime_row(&conn, &thread_id), runtime_before);
    assert!(
        runtime_before
            .2
            .as_deref()
            .is_some_and(|raw| raw.contains("claude-native-cursor-same-driver"))
    );
    assert_eq!(fixture.model_selection(&conn, &thread_id), selection_before);
    assert_eq!(fixture.event_count(&conn, &thread_id), events_before);

    let compatible = fixture
        .dispatch_meta_update(
            &thread_id,
            json!({
                "provider": "claudeAgent",
                "instanceId": claude_a,
                "model": "claude-sonnet-4-6",
            }),
            false,
        )
        .expect("same-instance compatible launch change must succeed");
    assert!(compatible.get("sequence").is_some());
    assert_eq!(
        fixture
            .model_selection(&conn, &thread_id)
            .get("model")
            .and_then(Value::as_str),
        Some("claude-sonnet-4-6")
    );
    assert_eq!(fixture.runtime_row(&conn, &thread_id), runtime_before);
}

#[test]
fn ordinary_meta_update_rejects_codex_home_change_and_cross_driver() {
    let fixture = Fixture::new(
        "codex",
        &[
            ("codex_a", "codex"),
            ("codex_b", "codex"),
            ("claude_a", "claudeAgent"),
        ],
    );
    let codex_a = fixture.instance("codex_a");
    let codex_b = fixture.instance("codex_b");
    let claude_id = fixture.instance("claude_a");
    let thread_id = fixture.create_thread(
        "codex",
        &json!({
            "provider": "codex",
            "instanceId": codex_a,
            "model": "gpt-6.2-sol",
        }),
    );
    fixture.seed_codex_binding(&thread_id, &codex_a, "gpt-6.2-sol", "codex-native-cursor-1");
    let conn = fixture.conn();
    let runtime_before = fixture.runtime_row(&conn, &thread_id);
    let selection_before = fixture.model_selection(&conn, &thread_id);
    let events_before = fixture.event_count(&conn, &thread_id);

    let same_driver_error = fixture
        .dispatch_meta_update(
            &thread_id,
            json!({
                "provider": "codex",
                "instanceId": codex_b,
                "model": "gpt-6.2-sol",
            }),
            false,
        )
        .expect_err("different Codex home must reject");
    assert_eq!(
        same_driver_error.0,
        format!(
            "Cannot continue thread '{thread_id}' from provider instance '{codex_a}' \
             (codex) with '{codex_b}' (codex) because their native session storage is \
             incompatible. Start a new thread or restore the original provider home."
        )
    );
    assert_eq!(fixture.runtime_row(&conn, &thread_id), runtime_before);
    assert!(
        runtime_before
            .2
            .as_deref()
            .is_some_and(|raw| raw.contains("codex-native-cursor-1"))
    );
    assert_eq!(fixture.model_selection(&conn, &thread_id), selection_before);
    assert_eq!(fixture.event_count(&conn, &thread_id), events_before);

    let cross_driver_error = fixture
        .dispatch_meta_update(
            &thread_id,
            json!({
                "provider": "claudeAgent",
                "instanceId": claude_id,
                "model": "claude-opus-5-5",
            }),
            false,
        )
        .expect_err("cross-driver change from Codex must reject");
    assert_eq!(
        cross_driver_error.0,
        format!(
            "Cannot continue thread '{thread_id}' from provider instance '{codex_a}' \
             (codex) with '{claude_id}' (claudeAgent) because their native session storage \
             is incompatible. Start a new thread or restore the original provider home."
        )
    );
    assert_eq!(fixture.runtime_row(&conn, &thread_id), runtime_before);
    assert_eq!(fixture.event_count(&conn, &thread_id), events_before);

    let compatible = fixture
        .dispatch_meta_update(
            &thread_id,
            json!({
                "provider": "codex",
                "instanceId": codex_a,
                "model": "gpt-6.2-mini",
            }),
            false,
        )
        .expect("same Codex instance model change must succeed");
    assert!(compatible.get("sequence").is_some());
    assert_eq!(fixture.runtime_row(&conn, &thread_id), runtime_before);
}

#[test]
fn explicit_provider_handoff_abandons_protected_continuation() {
    let fixture = Fixture::new(
        "handoff",
        &[("claude_a", "claudeAgent"), ("codex_a", "codex")],
    );
    let claude_id = fixture.instance("claude_a");
    let codex_id = fixture.instance("codex_a");
    let thread_id = fixture.create_thread(
        "handoff",
        &json!({
            "provider": "claudeAgent",
            "instanceId": claude_id,
            "model": "claude-opus-5-5",
        }),
    );
    fixture.seed_claude_binding(
        &thread_id,
        &claude_id,
        "claude-opus-5-5",
        "claude-native-cursor-handoff",
    );
    let target = json!({
        "provider": "codex",
        "instanceId": codex_id,
        "model": "gpt-6.2-sol",
    });

    let result = fixture
        .dispatch_meta_update(&thread_id, target.clone(), true)
        .expect("explicit provider handoff must be accepted");
    assert!(result.get("sequence").is_some());

    let conn = fixture.conn();
    let runtime_after = fixture.runtime_row(&conn, &thread_id);
    assert_eq!(runtime_after.0, "codex");
    assert_eq!(runtime_after.1.as_deref(), Some(codex_id.as_str()));
    assert_eq!(runtime_after.2, None, "handoff clears the abandoned cursor");
    let payload: Value =
        serde_json::from_str(runtime_after.3.as_deref().expect("runtime payload")).unwrap();
    assert_eq!(
        payload.get("providerInstanceId").and_then(Value::as_str),
        Some(codex_id.as_str())
    );
    assert_eq!(payload.get("modelSelection"), Some(&target));
    assert!(
        payload
            .get("providerHandoffAt")
            .and_then(Value::as_str)
            .is_some()
    );
    assert_eq!(fixture.model_selection(&conn, &thread_id), target);
}

#[test]
fn unprotected_provider_meta_update_is_not_blocked() {
    let fixture = Fixture::new(
        "unprotected",
        &[("opencode_a", "opencode"), ("droid_a", "droid")],
    );
    let opencode_id = fixture.instance("opencode_a");
    let droid_id = fixture.instance("droid_a");
    let thread_id = fixture.create_thread(
        "unprotected",
        &json!({
            "provider": "opencode",
            "instanceId": opencode_id,
            "model": "opencode-default",
        }),
    );
    fixture.seed_unprotected_binding(&thread_id, "opencode", &opencode_id, "opencode-session-1");
    let conn = fixture.conn();
    let runtime_before = fixture.runtime_row(&conn, &thread_id);
    let target = json!({
        "provider": "droid",
        "instanceId": droid_id,
        "model": "droid-default",
    });

    let result = fixture
        .dispatch_meta_update(&thread_id, target.clone(), false)
        .expect("unprotected provider switch must not be blocked");
    assert!(result.get("sequence").is_some());
    assert_eq!(fixture.model_selection(&conn, &thread_id), target);
    assert_eq!(fixture.runtime_row(&conn, &thread_id), runtime_before);
}

fn legacy_claude_options(home: &std::path::Path, claude_home: &str, binary_path: &str) -> Value {
    json!({
        "claudeAgent": {
            "homePath": home.join(claude_home).to_string_lossy(),
            "binaryPath": binary_path,
        },
    })
}

fn rewrite_runtime_payload(fixture: &Fixture, thread_id: &str, options: &Value, identity: &str) {
    let conn = fixture.conn();
    let runtime = fixture.runtime_row(&conn, thread_id);
    let mut payload: Value = runtime
        .3
        .as_deref()
        .and_then(|raw| serde_json::from_str(raw).ok())
        .expect("seeded runtime payload");
    payload["providerOptions"] = crate::orchestration_engine::sanitize_provider_options(options);
    payload["continuationIdentity"] = json!(identity);
    if let Some(object) = payload.as_object_mut() {
        object.remove("providerOptionsCredentialsFingerprint");
    }
    conn.execute(
        "UPDATE provider_session_runtime SET runtime_payload_json = ?2 WHERE thread_id = ?1",
        params![thread_id, payload.to_string()],
    )
    .unwrap();
}

#[test]
fn ordinary_meta_update_allows_persisted_extra_provider_options_for_matching_instance() {
    let fixture = Fixture::new("legacy-extra", &[("claude_a", "claudeAgent")]);
    let claude_id = fixture.instance("claude_a");
    let thread_id = fixture.create_thread(
        "legacy-extra",
        &json!({
            "provider": "claudeAgent",
            "instanceId": claude_id,
            "model": "claude-opus-5-5",
        }),
    );
    fixture.seed_claude_binding(
        &thread_id,
        &claude_id,
        "claude-opus-5-5",
        "claude-native-cursor-legacy-extra",
    );

    // A legacy binding can carry launch options the current instance no
    // longer configures. Target resolution must seed from those persisted
    // options before comparing the launch.
    crate::server_settings::update_settings(&json!({
        "providerInstances": {
            claude_id.clone(): {
                "driver": "claudeAgent",
                "enabled": true,
                "config": {},
            },
        },
    }))
    .unwrap();

    let legacy_options =
        legacy_claude_options(&fixture.home, "legacy-claude-home", "/legacy/claude");
    let base_env: Vec<(String, String)> = std::env::vars().collect();
    let home_dir = crate::server_lifecycle::canonical_workspace_roots()
        .0
        .to_string_lossy()
        .into_owned();
    let identity = crate::usage_limit_binding::claude_continuation_identity(
        crate::usage_limit_binding::current_platform(),
        &base_env,
        &home_dir,
        Some(&legacy_options),
    );
    rewrite_runtime_payload(&fixture, &thread_id, &legacy_options, &identity);

    let result = fixture
        .dispatch_meta_update(
            &thread_id,
            json!({
                "provider": "claudeAgent",
                "instanceId": claude_id,
                "model": "claude-sonnet-4-6",
            }),
            false,
        )
        .expect("persisted extra options for the matching instance must remain compatible");
    assert!(result.get("sequence").is_some());
    assert_eq!(
        fixture
            .model_selection(&fixture.conn(), &thread_id)
            .get("model")
            .and_then(Value::as_str),
        Some("claude-sonnet-4-6")
    );
}

#[test]
fn ordinary_meta_update_respects_configured_option_override_over_persisted_launch() {
    let fixture = Fixture::new("configured-override", &[("claude_a", "claudeAgent")]);
    let claude_id = fixture.instance("claude_a");
    let thread_id = fixture.create_thread(
        "configured-override",
        &json!({
            "provider": "claudeAgent",
            "instanceId": claude_id,
            "model": "claude-opus-5-5",
        }),
    );
    fixture.seed_claude_binding(
        &thread_id,
        &claude_id,
        "claude-opus-5-5",
        "claude-native-cursor-override",
    );

    // The persisted launch is internally consistent but has no environment
    // or fingerprint, so a caller-priority merge would reuse it unchanged.
    let persisted_options =
        legacy_claude_options(&fixture.home, "persisted-claude-home", "/persisted/claude");
    let base_env: Vec<(String, String)> = std::env::vars().collect();
    let home_dir = crate::server_lifecycle::canonical_workspace_roots()
        .0
        .to_string_lossy()
        .into_owned();
    let persisted_identity = crate::usage_limit_binding::claude_continuation_identity(
        crate::usage_limit_binding::current_platform(),
        &base_env,
        &home_dir,
        Some(&persisted_options),
    );
    rewrite_runtime_payload(
        &fixture,
        &thread_id,
        &persisted_options,
        &persisted_identity,
    );

    // The configured instance now owns an overlapping homePath. Instance
    // precedence must override the persisted value and reject the change.
    let configured_home = fixture.home.join("configured-claude-home");
    std::fs::create_dir_all(&configured_home).unwrap();
    crate::server_settings::update_settings(&json!({
        "providerInstances": {
            claude_id.clone(): {
                "driver": "claudeAgent",
                "enabled": true,
                "config": {
                    "homePath": configured_home.to_string_lossy(),
                    "binaryPath": "claude",
                },
            },
        },
    }))
    .unwrap();

    let conn = fixture.conn();
    let runtime_before = fixture.runtime_row(&conn, &thread_id);
    let selection_before = fixture.model_selection(&conn, &thread_id);
    let events_before = fixture.event_count(&conn, &thread_id);
    let error = fixture
        .dispatch_meta_update(
            &thread_id,
            json!({
                "provider": "claudeAgent",
                "instanceId": claude_id,
                "model": "claude-sonnet-4-6",
            }),
            false,
        )
        .expect_err("configured option override must reject the persisted launch");
    assert_eq!(
        error.0,
        format!(
            "Cannot continue thread '{thread_id}' from provider instance '{claude_id}' \
             (claudeAgent) with '{claude_id}' (claudeAgent) because their native session \
             storage is incompatible. Start a new thread or restore the original provider home."
        )
    );
    assert_eq!(fixture.runtime_row(&conn, &thread_id), runtime_before);
    assert_eq!(fixture.model_selection(&conn, &thread_id), selection_before);
    assert_eq!(fixture.event_count(&conn, &thread_id), events_before);
}

#[test]
fn ordinary_meta_update_rejects_configured_codex_option_override_over_persisted_launch() {
    let fixture = Fixture::new("codex-configured-override", &[("codex_a", "codex")]);
    let codex_id = fixture.instance("codex_a");
    let thread_id = fixture.create_thread(
        "codex-configured-override",
        &json!({
            "provider": "codex",
            "instanceId": codex_id,
            "model": "gpt-6.2-sol",
        }),
    );
    fixture.seed_codex_binding(
        &thread_id,
        &codex_id,
        "gpt-6.2-sol",
        "codex-native-cursor-override",
    );

    let settings = crate::server_settings::current();
    let instance =
        crate::provider_instances::resolve_instance(&settings, Some(&codex_id), Some("codex"))
            .expect("configured codex instance");
    let persisted_options = crate::usage_limit_binding::codex_provider_start_options(&instance)
        .expect("persisted codex options");
    let base_env: Vec<(String, String)> = std::env::vars().collect();
    let home_dir = crate::server_lifecycle::canonical_workspace_roots()
        .0
        .to_string_lossy()
        .into_owned();
    let persisted_identity = crate::usage_limit_binding::codex_continuation_identity(
        crate::usage_limit_binding::current_platform(),
        &base_env,
        &home_dir,
        Some(&persisted_options),
        None,
    )
    .expect("codex identity");
    rewrite_runtime_payload(
        &fixture,
        &thread_id,
        &persisted_options,
        &persisted_identity,
    );

    let configured_home = fixture.home.join("configured-codex-home");
    std::fs::create_dir_all(&configured_home).unwrap();
    let shadow_home = fixture.home.join("codex-shadow-codex_a");
    crate::server_settings::update_settings(&json!({
        "providerInstances": {
            codex_id.clone(): {
                "driver": "codex",
                "enabled": true,
                "config": {
                    "homePath": configured_home.to_string_lossy(),
                    "shadowHomePath": shadow_home.to_string_lossy(),
                    "binaryPath": "codex",
                },
            },
        },
    }))
    .unwrap();

    let conn = fixture.conn();
    let runtime_before = fixture.runtime_row(&conn, &thread_id);
    let selection_before = fixture.model_selection(&conn, &thread_id);
    let events_before = fixture.event_count(&conn, &thread_id);
    let error = fixture
        .dispatch_meta_update(
            &thread_id,
            json!({
                "provider": "codex",
                "instanceId": codex_id,
                "model": "gpt-6.2-mini",
            }),
            false,
        )
        .expect_err("configured codex home override must reject the persisted launch");
    assert_eq!(
        error.0,
        format!(
            "Cannot continue thread '{thread_id}' from provider instance '{codex_id}' \
             (codex) with '{codex_id}' (codex) because their native session storage is \
             incompatible. Start a new thread or restore the original provider home."
        )
    );
    assert_eq!(fixture.runtime_row(&conn, &thread_id), runtime_before);
    assert_eq!(fixture.model_selection(&conn, &thread_id), selection_before);
    assert_eq!(fixture.event_count(&conn, &thread_id), events_before);
}

#[test]
fn ordinary_meta_update_rejects_configured_codex_environment_override() {
    let fixture = Fixture::new("codex-configured-env", &[("codex_a", "codex")]);
    let codex_id = fixture.instance("codex_a");
    let thread_id = fixture.create_thread(
        "codex-configured-env",
        &json!({
            "provider": "codex",
            "instanceId": codex_id,
            "model": "gpt-6.2-sol",
        }),
    );
    fixture.seed_codex_binding(
        &thread_id,
        &codex_id,
        "gpt-6.2-sol",
        "codex-native-cursor-environment",
    );

    let settings = crate::server_settings::current();
    let instance =
        crate::provider_instances::resolve_instance(&settings, Some(&codex_id), Some("codex"))
            .expect("configured codex instance");
    let persisted_options = crate::usage_limit_binding::codex_provider_start_options(&instance)
        .expect("persisted codex options");
    let base_env: Vec<(String, String)> = std::env::vars().collect();
    let home_dir = crate::server_lifecycle::canonical_workspace_roots()
        .0
        .to_string_lossy()
        .into_owned();
    let persisted_identity = crate::usage_limit_binding::codex_continuation_identity(
        crate::usage_limit_binding::current_platform(),
        &base_env,
        &home_dir,
        Some(&persisted_options),
        None,
    )
    .expect("codex identity");
    rewrite_runtime_payload(
        &fixture,
        &thread_id,
        &persisted_options,
        &persisted_identity,
    );

    let configured_home = fixture.home.join("codex-home-codex_a");
    let shadow_home = fixture.home.join("codex-shadow-codex_a");
    let configured_runtime = fixture.home.join("configured-runtime");
    std::fs::create_dir_all(&configured_runtime).unwrap();
    crate::server_settings::update_settings(&json!({
        "providerInstances": {
            codex_id.clone(): {
                "driver": "codex",
                "enabled": true,
                "config": {
                    "homePath": configured_home.to_string_lossy(),
                    "shadowHomePath": shadow_home.to_string_lossy(),
                    "binaryPath": "codex",
                },
                "environment": [{
                    "name": "SYNARA_HOME",
                    "value": configured_runtime.to_string_lossy(),
                }],
            },
        },
    }))
    .unwrap();

    let conn = fixture.conn();
    let runtime_before = fixture.runtime_row(&conn, &thread_id);
    let selection_before = fixture.model_selection(&conn, &thread_id);
    let events_before = fixture.event_count(&conn, &thread_id);
    let error = fixture
        .dispatch_meta_update(
            &thread_id,
            json!({
                "provider": "codex",
                "instanceId": codex_id,
                "model": "gpt-6.2-mini",
            }),
            false,
        )
        .expect_err("configured codex environment override must reject the persisted launch");
    assert_eq!(
        error.0,
        format!(
            "Cannot continue thread '{thread_id}' from provider instance '{codex_id}' \
             (codex) with '{codex_id}' (codex) because their native session storage is \
             incompatible. Start a new thread or restore the original provider home."
        )
    );
    assert_eq!(fixture.runtime_row(&conn, &thread_id), runtime_before);
    assert_eq!(fixture.model_selection(&conn, &thread_id), selection_before);
    assert_eq!(fixture.event_count(&conn, &thread_id), events_before);
}
