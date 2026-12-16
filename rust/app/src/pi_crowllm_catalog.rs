//! CrowLLM catalog integration for the Pi coding agent.
//!
//! CrowLLM is an OpenAI-compatible model gateway rather than a coding-agent
//! process. Pi already has a custom-provider composition point, so Synara
//! publishes CrowLLM's public model catalog into `<agentDir>/models.json` as a
//! `crowllm` provider. The API key itself is never written: the generated
//! provider references `$CROWLLM_API_KEY`, while a key stored by Pi's own auth
//! flow or a user-edited `apiKey` remains authoritative.

use serde_json::{Value, json};
use std::sync::{LazyLock, Mutex};

const CROWLLM_MODELS_URL: &str = "https://crowllm.com/v1/models";
const CROWLLM_BASE_URL: &str = "https://crowllm.com/v1";
const CROWLLM_PROVIDER: &str = "crowllm";
const CROWLLM_API_KEY_REF: &str = "$CROWLLM_API_KEY";
const CROWLLM_MODELS_STORE_FILE: &str = "models-store.json";
const CROWLLM_CATALOG_TTL_MS: i64 = 60_000;

struct CrowllmCache {
    models: Vec<Value>,
    fetched_at_ms: i64,
}

static CROWLLM_CATALOG: LazyLock<Mutex<Option<CrowllmCache>>> =
    LazyLock::new(|| Mutex::new(None));

fn valid_model_id(id: &str) -> bool {
    !id.is_empty()
        && id.trim() == id
        && id.chars().all(|ch| !ch.is_control() && !ch.is_whitespace())
}

fn endpoint_types(value: &Value) -> Vec<&str> {
    value
        .get("supported_endpoint_types")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
}

/// Convert CrowLLM's public OpenAI-style catalog row into Pi's custom model
/// shape. Pi supplies the custom-model defaults (128k context, 16k max output,
/// zero cost) for omitted optional metadata, so no unmeasured limits or prices
/// are invented here.
pub(crate) fn parse_crowllm_models(catalog: &Value) -> Vec<Value> {
    let mut seen = std::collections::HashSet::new();
    let mut models = Vec::new();
    let Some(rows) = catalog.get("data").and_then(Value::as_array) else {
        return models;
    };
    for row in rows {
        let Some(id) = row.get("id").and_then(Value::as_str) else {
            continue;
        };
        if !valid_model_id(id) || !seen.insert(id.to_string()) {
            continue;
        }
        let endpoints = endpoint_types(row);
        let api = if endpoints.contains(&"openai") {
            "openai-completions"
        } else if endpoints.contains(&"openai-response") {
            "openai-responses"
        } else {
            continue;
        };
        let lower = id.to_ascii_lowercase();
        let reasoning = lower.contains("thinking");
        models.push(json!({
            "id": id,
            "name": id,
            "api": api,
            "baseUrl": CROWLLM_BASE_URL,
            "reasoning": reasoning,
            "input": ["text"],
        }));
    }
    models
}

fn crowllm_store_entries(store: Option<&Value>) -> Vec<Value> {
    store
        .and_then(|store| store.pointer("/crowllm/models"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn is_published_entry(model: &Value, published: &[Value]) -> bool {
    published.iter().any(|entry| entry == model)
}

fn persist_crowllm_models_store(agent_dir: &std::path::Path, models: &[Value]) {
    let path = agent_dir.join(CROWLLM_MODELS_STORE_FILE);
    let mut root = match crate::pi_opencode_catalog::read_models_store(agent_dir) {
        Some(root) => root,
        None if path.exists() => return,
        None => json!({}),
    };
    let Some(root) = root.as_object_mut() else {
        return;
    };
    let now = crate::pi_opencode_catalog::now_ms();
    root.insert(
        CROWLLM_PROVIDER.to_string(),
        json!({
            "models": models,
            "checkedAt": now,
            "lastModified": now,
        }),
    );
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let serialized = serde_json::to_string_pretty(&root).unwrap_or_default();
    let _ = crate::pi_opencode_catalog::write_atomic(
        &path,
        &serialized,
        CROWLLM_MODELS_STORE_FILE,
    );
}

fn crowllm_models_provider_api_key(agent_dir: &std::path::Path) -> Option<String> {
    crate::pi_opencode_catalog::read_models_json(agent_dir)
        .pointer("/providers/crowllm/apiKey")
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn crowllm_stored_credential_present(
    credential: &Value,
    env_value: &dyn Fn(&str) -> Option<String>,
) -> bool {
    if !crate::pi_opencode_catalog::credential_is_truthy(credential) {
        return false;
    }
    if credential.get("type").and_then(Value::as_str) == Some("oauth") {
        return false;
    }
    match credential.get("key") {
        Some(Value::String(raw)) => {
            crate::pi_opencode_catalog::auth_key_resolves(raw, credential, env_value, None)
        }
        Some(value) => crate::pi_opencode_catalog::credential_is_truthy(value),
        None => false,
    }
}

fn crowllm_configured_auth_present(
    agent_dir: &std::path::Path,
    env_value: &dyn Fn(&str) -> Option<String>,
) -> bool {
    let stored = crate::pi_opencode_catalog::read_stored_auth(agent_dir, CROWLLM_PROVIDER);
    if matches!(
        stored,
        crate::pi_opencode_catalog::StoredAuthRead::Invalid
    ) {
        return false;
    }
    if env_value("CROWLLM_API_KEY").is_some_and(|value| !value.trim().is_empty()) {
        return true;
    }
    if let crate::pi_opencode_catalog::StoredAuthRead::Credential(credential) = &stored {
        if crowllm_stored_credential_present(credential, env_value) {
            return true;
        }
    }
    crowllm_models_provider_api_key(agent_dir).is_some_and(|api_key| {
        crate::pi_opencode_catalog::configured_provider_api_key_present(&api_key, env_value)
    })
}

/// Merge fetched catalog entries into models.json. User-authored model rows
/// and credentials always win; rows exactly equal to the previous generated
/// catalog are replaced or removed when CrowLLM retires them.
fn write_crowllm_catalog(agent_dir: &std::path::Path, models: &[Value]) -> bool {
    let models_path = agent_dir.join("models.json");
    let existing = crate::pi_opencode_catalog::read_models_json(agent_dir);
    if existing
        .pointer("/providers/crowllm/baseUrl")
        .and_then(Value::as_str)
        .is_some_and(|base_url| base_url != CROWLLM_BASE_URL)
    {
        return false;
    }

    let store = crate::pi_opencode_catalog::read_models_store(agent_dir);
    let published = crowllm_store_entries(store.as_ref());
    let mut root = if existing.is_object() {
        existing.clone()
    } else {
        json!({})
    };
    let providers = root
        .as_object_mut()
        .unwrap()
        .entry("providers".to_string())
        .or_insert_with(|| json!({}));
    if !providers.is_object() {
        *providers = json!({});
    }
    let crowllm = providers
        .as_object_mut()
        .unwrap()
        .entry(CROWLLM_PROVIDER.to_string())
        .or_insert_with(|| json!({}));
    if !crowllm.is_object() {
        *crowllm = json!({});
    }
    let crowllm = crowllm.as_object_mut().unwrap();
    if !crowllm.contains_key("name") {
        crowllm.insert("name".to_string(), json!("CrowLLM"));
    }
    if !crowllm.contains_key("apiKey") {
        crowllm.insert("apiKey".to_string(), json!(CROWLLM_API_KEY_REF));
    }
    if !crowllm.contains_key("baseUrl") {
        crowllm.insert("baseUrl".to_string(), json!(CROWLLM_BASE_URL));
    }
    if !crowllm.contains_key("api") {
        crowllm.insert("api".to_string(), json!("openai-completions"));
    }

    let mut merged: Vec<Value> = crowllm
        .get("models")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter(|model| !is_published_entry(model, &published))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let user_ids: std::collections::HashSet<String> = merged
        .iter()
        .filter_map(|model| model.get("id").and_then(Value::as_str).map(str::to_string))
        .collect();
    for model in models {
        let dominated = model
            .get("id")
            .and_then(Value::as_str)
            .map(|id| user_ids.contains(id))
            .unwrap_or(false);
        if !dominated {
            merged.push(model.clone());
        }
    }
    crowllm.insert("models".to_string(), Value::Array(merged));

    if let Some(parent) = models_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let serialized = serde_json::to_string_pretty(&root).unwrap_or_default();
    if crate::pi_opencode_catalog::write_atomic(&models_path, &serialized, "models.json").is_err() {
        return false;
    }
    persist_crowllm_models_store(agent_dir, models);
    true
}

fn cached_or_fetched_models() -> Option<Vec<Value>> {
    let cached = CROWLLM_CATALOG.lock().ok().and_then(|cache| {
        cache
            .as_ref()
            .map(|cache| (cache.models.clone(), crate::pi_opencode_catalog::now_ms() - cache.fetched_at_ms))
    });
    if let Some((models, age)) = cached {
        if age < CROWLLM_CATALOG_TTL_MS {
            return Some(models);
        }
    }
    let catalog = crate::pi_opencode_catalog::fetch_json(CROWLLM_MODELS_URL).ok()?;
    let models = parse_crowllm_models(&catalog);
    if models.is_empty() {
        return None;
    }
    if let Ok(mut cache) = CROWLLM_CATALOG.lock() {
        *cache = Some(CrowllmCache {
            models: models.clone(),
            fetched_at_ms: crate::pi_opencode_catalog::now_ms(),
        });
    }
    Some(models)
}

/// Refresh the generated catalog for one effective Pi agent directory. Network
/// and schema failures are deliberately silent, like the other public model
/// catalogs: an existing generated catalog remains usable offline.
pub(crate) fn refresh_pi_crowllm_catalog_for_environment(
    agent_dir: &std::path::Path,
    environment: &[(String, String)],
) {
    if environment
        .iter()
        .any(|(key, _)| key.eq_ignore_ascii_case("PI_OFFLINE"))
    {
        return;
    }
    let env_value = |name: &str| {
        environment
            .iter()
            .rev()
            .find(|(key, _)| {
                if cfg!(windows) {
                    key.eq_ignore_ascii_case(name)
                } else {
                    key == name
                }
            })
            .map(|(_, value)| value.clone())
    };
    if !crowllm_configured_auth_present(agent_dir, &env_value) {
        return;
    }
    let Some(models) = cached_or_fetched_models() else {
        return;
    };
    let _ = write_crowllm_catalog(agent_dir, &models);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pi-crowllm-test-{name}-{}-{}",
            std::process::id(),
            crate::pi_opencode_catalog::now_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn catalog_rows() -> Value {
        json!({"data": [
            {"id":"deepseek-v4.1-flash-1214","owned_by":"DeepSeek","supported_endpoint_types":["openai","openai-response"]},
            {"id":"deepseek-v4.1-flash-1214-thinking","owned_by":"DeepSeek","supported_endpoint_types":["openai-response"]},
            {"id":"bad spaces","supported_endpoint_types":["openai"]},
            {"id":"gemini-only","supported_endpoint_types":["gemini"]},
            {"id":"deepseek-v4.1-flash-1214","supported_endpoint_types":["openai"]}
        ]})
    }

    #[test]
    fn crowllm_catalog_parsing_filters_endpoints_and_invalid_rows() {
        let models = parse_crowllm_models(&catalog_rows());
        assert_eq!(models.len(), 2);
        assert_eq!(models[0]["id"], "deepseek-v4.1-flash-1214");
        assert_eq!(models[0]["api"], "openai-completions");
        assert_eq!(models[0]["baseUrl"], CROWLLM_BASE_URL);
        assert_eq!(models[0]["reasoning"], false);
        assert_eq!(models[1]["api"], "openai-responses");
        assert_eq!(models[1]["reasoning"], true);
    }

    #[test]
    fn crowllm_write_preserves_user_rows_and_retires_generated_rows() {
        let dir = test_dir("merge");
        let models = parse_crowllm_models(&catalog_rows());
        assert!(write_crowllm_catalog(&dir, &models));
        let first = crate::pi_opencode_catalog::read_models_json(&dir);
        let generated = first.pointer("/providers/crowllm/models/0").unwrap().clone();

        let mut edited = first.clone();
        edited.pointer_mut("/providers/crowllm/models/1/name").unwrap().clone_from(&json!("user edited"));
        edited
            .pointer_mut("/providers/crowllm/models")
            .unwrap()
            .as_array_mut()
            .unwrap()
            .push(json!({"id":"custom-local","api":"openai-completions"}));
        std::fs::write(dir.join("models.json"), edited.to_string()).unwrap();

        let replacement = vec![json!({
            "id":"new-crow","api":"openai-completions","baseUrl":CROWLLM_BASE_URL,
            "name":"new-crow","reasoning":false,"input":["text"]
        })];
        assert!(write_crowllm_catalog(&dir, &replacement));
        let after = crate::pi_opencode_catalog::read_models_json(&dir);
        let rows = after.pointer("/providers/crowllm/models").unwrap().as_array().unwrap();
        let ids: Vec<&str> = rows.iter().filter_map(|row| row["id"].as_str()).collect();
        assert!(ids.contains(&"deepseek-v4.1-flash-1214-thinking"));
        assert!(ids.contains(&"custom-local"));
        assert!(ids.contains(&"new-crow"));
        assert!(!ids.contains(&"deepseek-v4.1-flash-1214"));
        assert!(!rows.iter().any(|row| *row == generated));
        assert_eq!(after.pointer("/providers/crowllm/apiKey").unwrap(), CROWLLM_API_KEY_REF);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn crowllm_auth_gate_accepts_env_models_key_and_stored_key() {
        let env_present = |name: &str| (name == "CROWLLM_API_KEY").then(|| "key".to_string());
        let absent = |_name: &str| None;
        let dir = test_dir("auth");
        assert!(!crowllm_configured_auth_present(&dir, &absent));
        assert!(crowllm_configured_auth_present(&dir, &env_present));

        std::fs::write(
            dir.join("models.json"),
            r#"{"providers":{"crowllm":{"apiKey":"literal-key"}}}"#,
        )
        .unwrap();
        assert!(crowllm_configured_auth_present(&dir, &absent));

        std::fs::remove_file(dir.join("models.json")).unwrap();
        std::fs::write(
            dir.join("auth.json"),
            r#"{"crowllm":{"type":"api_key","key":"stored-key"}}"#,
        )
        .unwrap();
        assert!(crowllm_configured_auth_present(&dir, &absent));
        std::fs::write(
            dir.join("auth.json"),
            r#"{"crowllm":{"type":"oauth","key":"stored-key"}}"#,
        )
        .unwrap();
        assert!(!crowllm_configured_auth_present(&dir, &absent));

        // A malformed auth.json fails closed and blocks env/models fallback.
        std::fs::write(
            dir.join("models.json"),
            r#"{"providers":{"crowllm":{"apiKey":"literal-key"}}}"#,
        )
        .unwrap();
        std::fs::write(dir.join("auth.json"), r#"{"crowllm":"#).unwrap();
        assert!(!crowllm_configured_auth_present(&dir, &env_present));
        assert!(!crowllm_configured_auth_present(&dir, &absent));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn crowllm_write_leaves_foreign_provider_route_untouched() {
        let dir = test_dir("foreign");
        let original = r#"{"providers":{"crowllm":{"baseUrl":"https://proxy.example/v1","models":[{"id":"mine","api":"openai-completions"}]}}}"#;
        std::fs::write(dir.join("models.json"), original).unwrap();
        let models = parse_crowllm_models(&catalog_rows());
        assert!(!write_crowllm_catalog(&dir, &models));
        assert_eq!(std::fs::read_to_string(dir.join("models.json")).unwrap(), original);
        let _ = std::fs::remove_dir_all(dir);
    }
}
