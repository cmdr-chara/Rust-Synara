//! Short-lived OpenCode sessions. Prefer the SDK's synchronous message
//! endpoint and use native /api sessions on servers without that endpoint.
use super::*;
use crate::process_command::CliCancellationToken;
use crate::provider_instances::ResolvedInstance;
use reqwest::{Client, Method, StatusCode};
use std::time::Duration;

pub(crate) fn generate_text(
    directory: &std::path::Path,
    selection: &Value,
    prompt: &str,
    account: &ResolvedInstance,
    timeout: std::time::Duration,
    cancel: Option<CliCancellationToken>,
) -> Result<String, WsErr> {
    let (provider, model) = selection["model"]
        .as_str()
        .and_then(|slug| slug.split_once('/'))
        .filter(|(provider, model)| !provider.is_empty() && !model.is_empty())
        .ok_or_else(|| err("Expected an OpenCode provider/model selection"))?;
    let mut native_model = json!({"providerID":provider,"id":model});
    let mut message = json!({
        "model":{"providerID":provider,"modelID":model},
        "parts":[{"type":"text","text":prompt}]
    });
    if let Some(variant) = crate::textgen::model_selection_string_option(selection, "variant") {
        native_model["variant"] = json!(variant);
        message["variant"] = json!(variant);
    }
    let mut create = json!({
        "title":"Synara text generation", "model":native_model,
        "permission":[{"permission":"*","pattern":"*","action":"deny"}]
    });
    if let Some(agent) = crate::textgen::model_selection_string_option(selection, "agent") {
        create["agent"] = json!(agent);
        message["agent"] = json!(agent);
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| err("Unable to start OpenCode client"))?;
    let generate = |base: &str, password: Option<&str>, managed: bool| {
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| err("Unable to initialize OpenCode client"))?;
        let server = Server {
            client,
            base: base.trim_end_matches('/'),
            password,
        };
        runtime.block_on(server.run(directory, create, message, managed, timeout, cancel))
    };
    if let Some(base) = account.config["serverUrl"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let password = account.config["serverPassword"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| {
                crate::server_settings::opencode_server_password(&account.instance_id, base)
            });
        return generate(base, password.as_deref(), false);
    }
    let (child, port, password, _) =
        spawn_opencode_discovery_server(&directory.to_string_lossy(), Some(&account.instance_id))?;
    let result = generate(&format!("http://127.0.0.1:{port}"), Some(&password), true);
    crate::process_command::terminate_process_tree_id(child.id());
    finish_opencode_discovery_server(child, result)
}

struct Server<'a> {
    client: Client,
    base: &'a str,
    password: Option<&'a str>,
}

impl Server<'_> {
    fn request(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        let request = self.client.request(method, format!("{}{path}", self.base));
        if let Some(password) = self.password {
            request.basic_auth("opencode", Some(password))
        } else {
            request
        }
    }

    async fn run(
        &self,
        directory: &std::path::Path,
        create: Value,
        message: Value,
        managed: bool,
        timeout: Duration,
        cancel: Option<CliCancellationToken>,
    ) -> Result<String, WsErr> {
        let mut session = None;
        let cancelled = async {
            loop {
                if cancel
                    .as_ref()
                    .is_some_and(|token| token.load(Ordering::Acquire))
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        let result = tokio::select! {
            biased;
            _ = cancelled => Err(err("OpenCode generation cancelled")),
            _ = tokio::time::sleep(timeout) => Err(err("OpenCode generation timed out")),
            result = self.generate(directory, create, message, managed, &mut session) => result,
        };
        if let Some(path) = session {
            // A failed or interrupted prompt may still be running remotely.
            if result.is_err() {
                let stop = if path.starts_with("/api/") {
                    "interrupt"
                } else {
                    "abort"
                };
                let _ = self
                    .request(Method::POST, &format!("{path}/{stop}"))
                    .timeout(Duration::from_secs(2))
                    .send()
                    .await;
            }
            let _ = self
                .request(Method::DELETE, &path)
                .timeout(Duration::from_secs(2))
                .send()
                .await;
        }
        result
    }

    async fn generate(
        &self,
        directory: &std::path::Path,
        create: Value,
        message: Value,
        managed: bool,
        session: &mut Option<String>,
    ) -> Result<String, WsErr> {
        if managed {
            let ready = async {
                while self.request(Method::GET, "/api/info").send().await.is_err() {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            };
            tokio::time::timeout(Duration::from_secs(20), ready)
                .await
                .map_err(|_| err("OpenCode server did not start"))?;
        }
        let response = self
            .request(Method::POST, "/session")
            .json(&create)
            .send()
            .await
            .map_err(|_| err("OpenCode session creation failed"))?;
        let native = matches!(
            response.status(),
            StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
        );
        let (root, created) = if native {
            let params = json!({
                "location":{"directory":directory}, "title":create["title"],
                "permissions":[{"action":"*","resource":"*","effect":"deny"}]
            });
            ("/api/session", self.post("/api/session", &params).await?)
        } else {
            ("/session", read_response(response).await?)
        };
        let id = created["id"]
            .as_str()
            .or_else(|| created["data"]["id"].as_str())
            .filter(|s| {
                !s.is_empty()
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            })
            .ok_or_else(|| err("Missing OpenCode session"))?;
        let path = format!("{root}/{id}");
        *session = Some(path.clone());
        if native {
            if let Some(agent) = create.get("agent") {
                self.post(&format!("{path}/agent"), &json!({"agent":agent}))
                    .await?;
            }
            self.post(&format!("{path}/model"), &json!({"model":create["model"]}))
                .await?;
            self.post(
                &format!("{path}/prompt"),
                &json!({
                    "text":message["parts"][0]["text"],"files":[],"delivery":"steer"
                }),
            )
            .await?;
            loop {
                let response = self
                    .request(Method::GET, &format!("{path}/message"))
                    .send()
                    .await
                    .map_err(|_| err("OpenCode message request failed"))?;
                let page = read_response(response).await?;
                let rows = page["data"]
                    .as_array()
                    .or_else(|| page.as_array())
                    .ok_or_else(|| err("Invalid OpenCode messages"))?;
                if let Some(row) = rows
                    .iter()
                    .rev()
                    .find(|row| row["type"] == "assistant" || row["info"]["role"] == "assistant")
                {
                    let text = assistant_text(row)?;
                    if serde_json::from_str::<Value>(&text).is_ok()
                        || !row["time"]["completed"].is_null()
                    {
                        return Ok(text);
                    }
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
        let answer = self.post(&format!("{path}/message"), &message).await?;
        assistant_text(&answer)
    }

    async fn post(&self, path: &str, body: &Value) -> Result<Value, WsErr> {
        let response = self
            .request(Method::POST, path)
            .json(body)
            .send()
            .await
            .map_err(|_| err("OpenCode request failed"))?;
        read_response(response).await
    }
}

async fn read_response(response: reqwest::Response) -> Result<Value, WsErr> {
    let mut response = response
        .error_for_status()
        .map_err(|_| err("OpenCode request rejected"))?;
    let mut data = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| err("Incomplete OpenCode response"))?
    {
        if data.len() + chunk.len() > 1_000_000 {
            return Err(err("OpenCode generation exceeds the output limit"));
        }
        data.extend_from_slice(&chunk);
    }
    if data.is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_slice(&data).map_err(|_| err("Invalid OpenCode response"))
}

fn assistant_text(answer: &Value) -> Result<String, WsErr> {
    if !answer["info"]["error"].is_null() || !answer["error"].is_null() {
        return Err(err("OpenCode generation failed"));
    }
    Ok(answer["parts"]
        .as_array()
        .or_else(|| answer["content"].as_array())
        .into_iter()
        .flatten()
        .filter(|part| part["type"] == "text")
        .filter_map(|part| part["text"].as_str())
        .collect())
}
