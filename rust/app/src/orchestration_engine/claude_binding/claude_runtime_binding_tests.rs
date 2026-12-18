use super::super::{
    handle, iso_now_ms, open_state_rw, set_test_provider_turns_suppressed, thread_create,
    uuid_v4,
};
use super::*;
use std::path::PathBuf;
use std::sync::MutexGuard;

const SECRET_A: &str = "sk-claude-binding-primary";
const SECRET_B: &str = "sk-claude-binding-changed";

fn configure_instance(instance_id: &str, config: &Value, secret: &str) {
    let mut instances = Map::new();
    instances.insert(
        instance_id.to_string(),
        json!({
            "driver": "claudeAgent",
            "enabled": true,
            "config": config,
            "environment": [
                {"name": "ANTHROPIC_API_KEY", "value": secret}
            ],
        }),
    );
    crate::server_settings::update_settings(&json!({
        "providerInstances": Value::Object(instances)
    }))
    .unwrap();
}

fn config_values(home: &std::path::Path, home_name: &str, config_name: &str) -> Value {
    json!({
        "homePath": home.join(home_name).to_string_lossy(),
        "configDir": home.join(config_name).to_string_lossy(),
        "secureStorageDir": home.join("secure-a").to_string_lossy(),
        "binaryPath": "claude",
    })
}

struct Fixture {
    _guard: MutexGuard<'static, ()>,
    home: PathBuf,
    previous_home: Option<String>,
    instance_id: String,
    thread_id: String,
    project_id: String,
    model_selection: Value,
    config_home: Value,
    config_dir: Value,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous_home = std::env::var("SYNARA_HOME").ok();
        let home = std::env::temp_dir().join(format!(
            "synara-claude-binding-{}-{tag}-{}",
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

        let instance_id = format!("claude_binding_{}", uuid_v4().replace('-', ""));
        let base_config = config_values(&home, "home-a", "config-a");
        configure_instance(&instance_id, &base_config, SECRET_A);

        let project_id = format!("project-{tag}-{}", uuid_v4());
        let thread_id = format!("thread-{tag}-{}", uuid_v4());
        let conn = open_state_rw().unwrap();
        conn.execute(
            "INSERT INTO projection_projects \
             (project_id, kind, title, workspace_root, scripts_json, created_at, updated_at) \
             VALUES (?1, 'project', 'Claude binding test', ?2, '[]', \
                     '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
            params![project_id, home.join("repo").to_string_lossy().to_string()],
        )
        .unwrap();
        drop(conn);

        let model_selection = json!({
            "provider": "claudeAgent",
            "instanceId": instance_id,
            "model": "claude-opus-5-5",
        });
        let mut command = Map::new();
        command.insert("type".into(), json!("thread.create"));
        command.insert("commandId".into(), json!(uuid_v4()));
        command.insert("threadId".into(), json!(thread_id));
        command.insert("projectId".into(), json!(project_id));
        command.insert("title".into(), json!("Claude binding test"));
        command.insert("createdAt".into(), json!("2026-01-01T00:00:01.000Z"));
        command.insert("modelSelection".into(), model_selection.clone());
        thread_create(&command).unwrap();

        Self {
            _guard: guard,
            home: home.clone(),
            previous_home,
            instance_id,
            thread_id,
            project_id,
            model_selection,
            config_home: config_values(&home, "home-b", "config-a"),
            config_dir: config_values(&home, "home-a", "config-b"),
        }
    }

    fn config_base(&self) -> Value {
        config_values(&self.home, "home-a", "config-a")
    }

    fn set_instance(&self, config: &Value, secret: &str) {
        configure_instance(&self.instance_id, config, secret);
    }

    fn conn(&self) -> Connection {
        open_state_rw().unwrap()
    }

    fn start_turn(&self) -> Result<Value, WsErr> {
        let command = json!({
            "type": "thread.turn.start",
            "commandId": uuid_v4(),
            "threadId": self.thread_id,
            "createdAt": iso_now_ms(),
            "runtimeMode": "full-access",
            "interactionMode": "default",
            "modelSelection": self.model_selection,
            "message": {
                "messageId": uuid_v4(),
                "role": "user",
                "text": "ordinary claude turn",
                "attachments": [],
            },
        });
        set_test_provider_turns_suppressed(true);
        let result = handle("orchestration.dispatchCommand", &command);
        set_test_provider_turns_suppressed(false);
        result
    }

    fn runtime_row(&self, conn: &Connection) -> (String, Option<String>, Option<String>, Value) {
        let (provider_name, instance_id, cursor_json, payload_json): (
            String,
            Option<String>,
            Option<String>,
            Option<String>,
        ) = conn
            .query_row(
                "SELECT provider_name, provider_instance_id, resume_cursor_json, runtime_payload_json \
                 FROM provider_session_runtime WHERE thread_id = ?1",
                params![self.thread_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        let payload = payload_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .unwrap_or(Value::Null);
        (provider_name, instance_id, cursor_json, payload)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let mut cleanup = Map::new();
        cleanup.insert(self.instance_id.clone(), Value::Null);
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
fn ordinary_claude_start_persists_launch_identity_without_secrets() {
    let fixture = Fixture::new("persist");
    let _ = fixture.project_id;
    fixture.start_turn().expect("ordinary claude turn start");

    let conn = fixture.conn();
    let (provider_name, instance_id, cursor_json, payload) = fixture.runtime_row(&conn);
    assert_eq!(provider_name, "claudeAgent");
    assert_eq!(instance_id.as_deref(), Some(fixture.instance_id.as_str()));
    assert_eq!(cursor_json, None);

    let settings = crate::server_settings::current();
    let instance = crate::provider_instances::resolve_instance(
        &settings,
        Some(&fixture.instance_id),
        Some("claudeAgent"),
    )
    .expect("configured claude instance");
    let base_env: Vec<(String, String)> = std::env::vars().collect();
    let home_dir = crate::server_lifecycle::canonical_workspace_roots()
        .0
        .to_string_lossy()
        .into_owned();
    let expected_identity =
        crate::usage_limit_binding::claude_continuation_identity_for_instance(
            crate::usage_limit_binding::current_platform(),
            &base_env,
            &home_dir,
            &instance,
        )
        .expect("claude identity");
    let options = crate::usage_limit_binding::claude_provider_start_options(&instance)
        .expect("claude start options");
    let expected_fingerprint =
        crate::usage_limit_binding::credentials_fingerprint_for_provider(
            "claudeAgent",
            Some(&options),
        )
        .expect("credentials fingerprint");

    assert_eq!(
        payload.get("continuationIdentity").and_then(Value::as_str),
        Some(expected_identity.as_str())
    );
    let persisted_environment = payload
        .pointer("/providerOptions/claudeAgent/environment")
        .and_then(Value::as_object);
    assert_eq!(
        persisted_environment,
        Some(&Map::new()),
        "runtime environment values must persist only as an empty redaction marker"
    );
    assert_eq!(
        payload
            .pointer("/providerOptions/claudeAgent/homePath")
            .and_then(Value::as_str),
        fixture.config_base().get("homePath").and_then(Value::as_str)
    );
    assert_eq!(
        payload
            .get("providerOptionsCredentialsFingerprint")
            .and_then(Value::as_str),
        Some(expected_fingerprint.as_str())
    );
    assert_eq!(
        payload.get("providerInstanceId").and_then(Value::as_str),
        Some(fixture.instance_id.as_str())
    );
    let serialized = payload.to_string();
    assert!(
        !serialized.contains(SECRET_A),
        "runtime payload must not contain credential values: {serialized}"
    );
}

#[test]
fn restarted_ordinary_claude_binding_reuses_only_compatible_storage() {
    let fixture = Fixture::new("compat");
    fixture.start_turn().expect("ordinary claude turn start");
    let now = iso_now_ms();
    let conn = fixture.conn();
    record_claude_session_cursor(
        &conn,
        &fixture.thread_id,
        "claude-native-ordinary-1",
        &now,
    )
    .unwrap();
    conn.execute(
        "UPDATE projection_thread_sessions SET provider_thread_id = ?2 WHERE thread_id = ?1",
        params![fixture.thread_id, "claude-native-ordinary-1"],
    )
    .unwrap();
    drop(conn);

    let expected_cursor = ClaudeRuntimeBinding::Authoritative(Some(
        "claude-native-ordinary-1".to_string(),
    ));
    let conn = fixture.conn();
    assert_eq!(
        synchronize_claude_launch_binding(
            &conn,
            &fixture.thread_id,
            Some(&fixture.model_selection),
            &iso_now_ms()
        )
        .unwrap(),
        expected_cursor
    );
    let (_, _, _, baseline_payload) = fixture.runtime_row(&conn);

    // Changed homePath affects the continuation-owning launch options.
    fixture.set_instance(&fixture.config_home, SECRET_A);
    let error = synchronize_claude_launch_binding(
        &conn,
        &fixture.thread_id,
        Some(&fixture.model_selection),
        &iso_now_ms(),
    )
    .expect_err("changed homePath must not reuse the native cursor");
    assert!(
        error.0.contains("native session storage is incompatible"),
        "unexpected error: {}",
        error.0
    );
    assert_eq!(fixture.runtime_row(&conn).3, baseline_payload);

    // Changed configDir affects both the storage identity and the launch.
    fixture.set_instance(&fixture.config_dir, SECRET_A);
    assert!(synchronize_claude_launch_binding(
        &conn,
        &fixture.thread_id,
        Some(&fixture.model_selection),
        &iso_now_ms(),
    )
    .is_err());

    // Changed credential environment affects only the fingerprint.
    fixture.set_instance(&fixture.config_base(), SECRET_B);
    let error = synchronize_claude_launch_binding(
        &conn,
        &fixture.thread_id,
        Some(&fixture.model_selection),
        &iso_now_ms(),
    )
    .expect_err("changed credentials must not reuse the native cursor");
    assert!(error.0.contains("native session storage is incompatible"));
    assert_eq!(fixture.runtime_row(&conn).3, baseline_payload);

    // Restoring the original launch makes the persisted cursor reusable
    // again after a restart.
    fixture.set_instance(&fixture.config_base(), SECRET_A);
    drop(conn);
    let restarted = fixture.conn();
    assert_eq!(
        synchronize_claude_launch_binding(
            &restarted,
            &fixture.thread_id,
            Some(&fixture.model_selection),
            &iso_now_ms()
        )
        .unwrap(),
        expected_cursor
    );
}
