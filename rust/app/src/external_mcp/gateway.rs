use super::{Connection, INVALID, Result, Value, db, json, params, tasks, todo};
use crate::automation_target::external_catalog;
use std::collections::BTreeSet;

pub(super) struct Grant {
    pub id: String,
    pub hash: String,
    name: String,
    scope: String,
    capabilities: BTreeSet<String>,
    projects: Vec<Value>,
    rate: i64,
    pub capacity: Option<i64>,
}

impl Grant {
    pub fn load(conn: &Connection, id: &str, hash: &str) -> Result<Self> {
        let mut grant = conn.query_row(
            "SELECT name,project_scope,capabilities_json,rate_limit_per_minute,concurrency_limit
             FROM external_mcp_integrations WHERE integration_id=?1 AND credential_hash=?2
             AND revoked_at IS NULL AND expires_at>?3 AND paired_at IS NOT NULL
             AND audience='synara.external-mcp'",
            params![id,hash,todo::iso_now_ms()],|row|Ok(Self{
                id:id.into(),hash:hash.into(),name:row.get(0)?,scope:row.get(1)?,
                capabilities: serde_json::from_str(&row.get::<_,String>(2)?).unwrap_or_default(),
                rate:row.get(3)?,capacity:row.get(4)?,projects:Vec::new(),
            })).map_err(|_|INVALID)?;
        let mut query=conn.prepare(
            "SELECT project_id,title,workspace_root FROM projection_projects WHERE deleted_at IS NULL AND
             (?1='all' OR project_id IN (SELECT project_id FROM external_mcp_integration_projects
             WHERE integration_id=?2)) ORDER BY created_at, project_id").map_err(|e|e.to_string())?;
        grant.projects=query.query_map(params![grant.scope,id],|r|Ok(json!({
            "projectId":r.get::<_,String>(0)?,"title":r.get::<_,String>(1)?,"path":r.get::<_,String>(2)?
        }))).and_then(|rows|rows.collect()).map_err(|e|e.to_string())?;
        Ok(grant)
    }

    pub fn require(&self, scope: &str) -> Result<()> {
        if self.capabilities.contains(scope) {
            Ok(())
        } else {
            Err(format!("Permission required: {scope}."))
        }
    }

    pub fn project(&self, id: &str) -> Result<()> {
        if self.projects.iter().any(|p| p["projectId"] == id) {
            Ok(())
        } else {
            Err("Project access denied.".into())
        }
    }

    fn admit(&self, conn: &Connection) -> Result<()> {
        let now = todo::iso_now_ms();
        let tx =
            rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
                .map_err(|e| e.to_string())?;
        let window: i64 = tx
            .query_row("SELECT unixepoch()/60", [], |r| r.get(0))
            .map_err(|e| e.to_string())?;
        let n=tx.execute(
            "INSERT INTO external_mcp_rate_windows(integration_id,window_id,admitted_count,rejected_count,updated_at)
             VALUES(?1,?4,1,0,?2) ON CONFLICT(integration_id) DO UPDATE SET
             admitted_count=CASE WHEN window_id=excluded.window_id THEN admitted_count+1 ELSE 1 END,
             rejected_count=CASE WHEN window_id=excluded.window_id THEN rejected_count ELSE 0 END,
             rejection_audit_id=CASE WHEN window_id=excluded.window_id THEN rejection_audit_id END,
             window_id=excluded.window_id,updated_at=excluded.updated_at
             WHERE window_id!=excluded.window_id OR admitted_count<?3",
            params![self.id,now,self.rate,window]).map_err(|e|e.to_string())?;
        if n == 0 {
            tx.execute("UPDATE external_mcp_rate_windows SET rejected_count=rejected_count+1,
                rejection_audit_id=coalesce(rejection_audit_id,?2), updated_at=?3 WHERE integration_id=?1",
                params![self.id,crate::os_random::uuid_v4(),now]).map_err(|e|e.to_string())?;
            tx.execute("INSERT INTO external_mcp_audit_log(audit_id,integration_id,tool,outcome,detail,created_at)
                SELECT rejection_audit_id,integration_id,'tools/call','rate_limited',cast(rejected_count AS TEXT),?2
                FROM external_mcp_rate_windows WHERE integration_id=?1
                ON CONFLICT(audit_id) DO UPDATE SET detail=excluded.detail",
                params![self.id,now]).map_err(|e|e.to_string())?;
            tx.commit().map_err(|e| e.to_string())?;
            return Err("Call limit exceeded. Try again next minute.".into());
        }
        tx.commit().map_err(|e| e.to_string())
    }

    fn description(&self) -> Value {
        json!({
            "integration":{"integrationId":self.id,"name":self.name,"capabilities":self.capabilities},
            "defaults":{"environment":"worktree","runtimeMode":"approval-required"},
            "limits":{"oneTaskPerRequest":true,"maxPromptChars":100000,"maxWaitMs":60000,
                "callsPerMinute":self.rate,"concurrentAgentTasks":self.capacity}
        })
    }

    fn capabilities(&self, project_id: &Value) -> Result<Value> {
        let cwd = self
            .projects
            .iter()
            .find(|p| p["projectId"] == *project_id)
            .and_then(|p| p["path"].as_str())
            .ok_or("Project access denied.")?;
        let providers = external_catalog::providers(Some(cwd));
        let mut response = self.description();
        let mut targets = json!({});
        for catalog in &providers {
            if let Some(name) = catalog["provider"].as_str() {
                targets[name] = external_catalog::target_construction(catalog);
            }
        }
        response["providers"] = Value::Array(providers);
        response["targetConstruction"] = targets;
        Ok(response)
    }

    fn overview(&self, conn: &Connection) -> Result<Value> {
        let mut projects = self.projects.clone();
        let mut stmt = conn
            .prepare(
                "SELECT t.thread_id,t.title,coalesce(p.state,'idle'),t.updated_at,
             count(*) OVER (),sum(CASE WHEN p.state='running' THEN 1 ELSE 0 END) OVER ()
             FROM projection_threads t LEFT JOIN projection_turns p
             ON p.thread_id=t.thread_id AND p.turn_id=t.latest_turn_id
             WHERE t.project_id=?1 AND t.archived_at IS NULL AND t.deleted_at IS NULL
             ORDER BY t.updated_at DESC LIMIT 5",
            )
            .map_err(|e| e.to_string())?;
        for p in &mut projects {
            let mut recent = vec![];
            let mut totals = json!({"total":0,"active":0});
            let mut rows = stmt
                .query([p["projectId"].as_str().unwrap_or_default()])
                .map_err(|e| e.to_string())?;
            while let Some(row) = rows.next().map_err(|e| e.to_string())? {
                totals = json!({"total":row.get::<_,i64>(4).unwrap_or_default(),"active":row.get::<_,i64>(5).unwrap_or_default()});
                if self.capabilities.contains("tasks:read-project") {
                    recent.push(json!({"threadId":row.get::<_,String>(0).ok(),"title":row.get::<_,String>(1).ok(),
                        "state":row.get::<_,String>(2).ok(),"updatedAt":row.get::<_,String>(3).ok()}));
                }
            }
            p["threads"] = totals;
            if self.capabilities.contains("tasks:read-project") {
                p["recentThreads"] = json!(recent);
            }
        }
        let mut response = self.description();
        response["integration"]["projectScope"] = json!(self.scope);
        response["projects"] = Value::Array(projects);
        response["providers"] = Value::Array(external_catalog::providers(None));
        let mut next = vec![
            "Call synara_capabilities with a projectId to list the exact provider/model targets available to this integration.",
        ];
        for (scope, hint) in [
            ("tasks:create", "Create work with synara_create_task."),
            (
                "tasks:wait",
                "Follow permitted work with synara_wait_for_task.",
            ),
            (
                "tasks:read",
                "Read permitted task results with synara_read_task.",
            ),
        ] {
            if self.capabilities.contains(scope) {
                next.push(hint);
            }
        }
        response["nextSteps"] = json!(next);
        Ok(response)
    }
}

struct Tool {
    name: &'static str,
    scope: &'static str,
    description: &'static str,
    required: &'static [&'static str],
    optional: &'static [&'static str],
}

const TOOLS: &[Tool] = &[
    Tool {
        name: "synara_overview",
        scope: "projects:read",
        description: "Discover allowed projects, permissions and provider availability.",
        required: &[],
        optional: &[],
    },
    Tool {
        name: "synara_capabilities",
        scope: "projects:read",
        description: "List provider instances and models for a project.",
        required: &["projectId"],
        optional: &[],
    },
    Tool {
        name: "synara_list_allowed_projects",
        scope: "projects:read",
        description: "List allowed projects.",
        required: &[],
        optional: &[],
    },
    Tool {
        name: "synara_create_task",
        scope: "tasks:create",
        description: "Create one task per stable requestId. Defaults to a worktree with approval required.",
        required: &["requestId", "projectId", "provider", "model", "prompt"],
        optional: &[
            "instanceId",
            "options",
            "title",
            "environment",
            "runtimeMode",
            "baseRef",
            "enableComputerControl",
        ],
    },
    Tool {
        name: "synara_wait_for_task",
        scope: "tasks:wait",
        description: "Wait for one task to settle.",
        required: &["threadId"],
        optional: &["runId", "timeoutMs"],
    },
    Tool {
        name: "synara_read_task",
        scope: "tasks:read",
        description: "Read a task transcript.",
        required: &["threadId"],
        optional: &[
            "cursor",
            "messageLimit",
            "maxMessageChars",
            "messageIndex",
            "messageOffsetChars",
            "messageId",
            "messageVersion",
        ],
    },
    Tool {
        name: "synara_send_message",
        scope: "tasks:message",
        description: "Queue a follow-up on a permitted task.",
        required: &["threadId", "message"],
        optional: &["requestId"],
    },
];

impl Tool {
    fn definition(&self) -> Value {
        let mut props = json!({});
        for &field in self.required.iter().chain(self.optional) {
            props[field] = match field {
                "options" => json!({"type":"object"}),
                "enableComputerControl" => json!({"type":"boolean"}),
                "environment" => json!({"type":"string","enum":["worktree","local"]}),
                "runtimeMode" => {
                    json!({"type":"string","enum":["approval-required","full-access"]})
                }
                "runId" => json!({"type":["string","null"]}),
                "timeoutMs" => json!({"type":"integer","minimum":0,"maximum":60000}),
                "messageLimit" => json!({"type":"integer","minimum":1,"maximum":100}),
                "maxMessageChars" => json!({"type":"integer","minimum":50,"maximum":10000}),
                "messageIndex" | "messageOffsetChars" => json!({"type":"integer","minimum":0}),
                _ => json!({"type":"string"}),
            };
        }
        json!({"name":self.name,"description":self.description,"inputSchema":{"type":"object","required":self.required,"properties":props,"additionalProperties":false}})
    }

    fn call(&self, conn: &Connection, grant: &Grant, args: &Value) -> Result<Value> {
        grant.require(self.scope)?;
        let fields = args.as_object().ok_or("Expected an arguments object.")?;
        for &name in self.required {
            if args[name].as_str().is_none_or(|s| s.trim().is_empty()) {
                return Err(format!("Missing {name}."));
            }
        }
        for (name, value) in fields {
            if !self.required.contains(&name.as_str()) && !self.optional.contains(&name.as_str()) {
                return Err(format!("Unexpected argument: {name}"));
            }
            let valid = match name.as_str() {
                "options" => value.is_object(),
                "enableComputerControl" => value.is_boolean(),
                "runId" => value.is_null() || value.as_str().is_some_and(|s| !s.trim().is_empty()),
                "cursor" => value.is_string(),
                "timeoutMs" => value.as_u64().is_some_and(|n| n <= 60000),
                "maxMessageChars" => value.as_u64().is_some_and(|n| (50..=10000).contains(&n)),
                "messageLimit" => value.as_u64().is_some_and(|n| (1..=100).contains(&n)),
                "messageIndex" | "messageOffsetChars" => {
                    value.as_u64().is_some_and(|n| n < i64::MAX as u64)
                }
                "environment" => value == "worktree" || value == "local",
                "runtimeMode" => value == "approval-required" || value == "full-access",
                _ => value.as_str().is_some_and(|s| {
                    !s.trim().is_empty()
                        && s.encode_utf16().count()
                            <= match name.as_str() {
                                "title" => 240,
                                "requestId" => 256,
                                _ => 100000,
                            }
                }),
            };
            if !valid {
                return Err(format!("Invalid {name}."));
            }
        }
        if let Some(project) = args["projectId"].as_str() {
            grant.project(project)?;
        }
        match self.name {
            "synara_overview" => grant.overview(conn),
            "synara_list_allowed_projects" => {
                let projects: Vec<_> = grant
                    .projects
                    .iter()
                    .map(|p| json!({"projectId":p["projectId"],"title":p["title"]}))
                    .collect();
                Ok(json!({"projects":projects}))
            }
            "synara_capabilities" => grant.capabilities(&args["projectId"]),
            "synara_create_task" => tasks::create(conn, grant, args),
            _ => tasks::existing(conn, grant, self.name, args),
        }
    }
}

fn invoke(conn: &Connection, grant: &Grant, input: &Value) -> Result<Value> {
    grant.admit(conn)?;
    let tool = TOOLS
        .iter()
        .find(|t| t.name == input["name"])
        .ok_or("Unknown tool.")?;
    let empty = json!({});
    let args = input.get("arguments").unwrap_or(&empty);
    let result = tool.call(conn, grant, args);
    let ids = result
        .as_ref()
        .ok()
        .and_then(|v| v.get("threadIds"))
        .map(Value::to_string)
        .unwrap_or_else(|| "[]".into());
    conn.execute(
        "INSERT INTO external_mcp_audit_log(audit_id,integration_id,tool,request_id,project_id,runtime_mode,environment,outcome,created_task_ids_json,created_at)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
        params![crate::os_random::uuid_v4(),grant.id,tool.name,args["requestId"].as_str(),args["projectId"].as_str(),args["runtimeMode"].as_str(),args["environment"].as_str(),
            if result.is_ok() {"success"} else {"error"},ids,todo::iso_now_ms()]).map_err(|e|e.to_string())?;
    let current = Grant::load(conn, &grant.id, &grant.hash)?;
    if current.capabilities != grant.capabilities || current.projects != grant.projects {
        return Err("Access changed during the request.".into());
    }
    result
}

pub(super) fn respond(id: &str, hash: &str, msg: &Value) -> Result<Value> {
    let conn = db()?;
    let grant = Grant::load(&conn, id, hash)?;
    conn.execute("UPDATE external_mcp_integrations SET last_used_at=?2 WHERE integration_id=?1 AND credential_hash=?3",params![id,todo::iso_now_ms(),hash]).map_err(|e|e.to_string())?;
    let result = match msg["method"].as_str() {
        Some("initialize") => {
            json!({"protocolVersion":msg["params"]["protocolVersion"].as_str().unwrap_or("2025-03-26"),
            "capabilities":{"tools":{"listChanged":false}},"serverInfo":{"name":"synara-external","version":"1.0.0"},
            "instructions":"Call synara_overview first. Use synara_capabilities to choose an exact provider and model."})
        }
        Some("ping") => json!({}),
        Some("tools/list") => {
            json!({"tools":TOOLS.iter().filter(|t|grant.capabilities.contains(t.scope)).map(Tool::definition).collect::<Vec<_>>()})
        }
        Some("tools/call") => match invoke(&conn, &grant, &msg["params"]) {
            Ok(v) => json!({"content":[{"type":"text","text":v.to_string()}]}),
            Err(e) => json!({"isError":true,"content":[{"type":"text","text":e}]}),
        },
        _ => {
            return Ok(
                json!({"jsonrpc":"2.0","id":msg["id"],"error":{"code":-32601,"message":"Method not found"}}),
            );
        }
    };
    Ok(json!({"jsonrpc":"2.0","id":msg["id"],"result":result}))
}
