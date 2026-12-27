//! Compact, task-oriented MCP tools that wrap the panel's HTTP API.
//!
//! These tools reduce context size (18 tools instead of 200+ raw routes), accept
//! human-friendly service paths (`project/env/name` or UUID), and always dispatch
//! through the panel router with the caller's bearer token so `mcp::gate` enforces
//! the exact same scopes as raw tools.

use serde_json::{json, Value};
use uuid::Uuid;

use crate::auth::AuthUser;
use crate::state::AppState;

/// Metadata for one semantic MCP tool.
pub(crate) struct SemanticTool {
    pub name: &'static str,
    pub description: &'static str,
    /// Scope required to advertise and record this tool.
    pub scope: &'static str,
    pub input_schema: fn() -> Value,
}

#[cfg(test)]
pub(crate) fn all() -> &'static [SemanticTool] {
    &TOOLS
}

pub(crate) fn find(name: &str) -> Option<&'static SemanticTool> {
    TOOLS.iter().find(|t| t.name == name)
}

pub(crate) fn visible_to(user: &AuthUser, tool: &SemanticTool) -> bool {
    // Allow when the caller has the tool's primary scope directly.
    if user.scopes.iter().any(|s| s == tool.scope) {
        return true;
    }
    // For `service_deploy`, also show when the caller can deploy via R2 images (`source:write`).
    if tool.name == "service_deploy" && user.scopes.iter().any(|s| s == "source:write") {
        return true;
    }
    false
}

pub(crate) fn list_json(user: &AuthUser) -> Vec<Value> {
    TOOLS
        .iter()
        .filter(|tool| visible_to(user, tool))
        .map(|tool| {
            json!({
                "name": tool.name,
                "description": tool.description,
                "inputSchema": (tool.input_schema)(),
            })
        })
        .collect()
}

fn service_prop() -> Value {
    json!({
        "type": "string",
        "description": "Service id (UUID), name, project/name, or project/env/name."
    })
}

fn schema_service_list() -> Value {
    json!({
        "type": "object",
        "properties": {
            "project": {"type": "string", "description": "Optional project name filter."},
            "environment": {"type": "string", "description": "Optional environment name filter."},
            "kind": {"type": "string", "description": "Optional kind: application, compose, or database."},
            "query": {"type": "string", "description": "Optional substring filter."}
        },
        "additionalProperties": false
    })
}

fn schema_service_inspect() -> Value {
    json!({
        "type": "object",
        "properties": { "service": service_prop() },
        "required": ["service"],
        "additionalProperties": false
    })
}

fn schema_service_deploy() -> Value {
    json!({
        "type": "object",
        "properties": {
            "service": service_prop(),
            "tag": {"type": "string", "description": "R2 image tag to deploy."},
            "image": {"type": "string", "description": "Full registry image ref (for application services)."},
            "source": {"type": "string", "enum": ["auto", "r2", "registry", "git", "stack"], "description": "Deploy source (default: auto)."},
            "health_path": {"type": "string"},
            "health_port": {"type": "integer"},
            "health_timeout_secs": {"type": "integer"}
        },
        "required": ["service"],
        "additionalProperties": false
    })
}

fn schema_service_rollback() -> Value {
    json!({
        "type": "object",
        "properties": {
            "service": service_prop(),
            "deployment_id": {"type": "string", "description": "Previous succeeded deployment UUID to roll back to."},
            "tag": {"type": "string", "description": "Previous R2 image tag to deploy (for Dymini Panel Image services)."}
        },
        "required": ["service"],
        "additionalProperties": false
    })
}

fn schema_service_only() -> Value {
    json!({
        "type": "object",
        "properties": { "service": service_prop() },
        "required": ["service"],
        "additionalProperties": false
    })
}

fn schema_service_logs() -> Value {
    json!({
        "type": "object",
        "properties": {
            "service": service_prop(),
            "limit": {"type": "integer", "description": "Max log lines (1-1000, default 100)."},
            "since": {"type": "string", "description": "RFC3339 timestamp."},
            "since_deploy": {"type": "boolean", "description": "Only return logs since the latest deployment started."},
            "container": {"type": "string", "description": "Filter by compose service name or container name."},
            "source": {"type": "string", "enum": ["app", "panel", "proxy", "cache", "agent", "system"]},
            "level": {"type": "string", "description": "Comma-separated: trace, debug, info, warn, error."},
            "q": {"type": "string", "description": "Case-insensitive message substring filter."},
            "exclude_health": {"type": "boolean", "description": "Hide noisy 2xx /health proxy access logs."}
        },
        "required": ["service"],
        "additionalProperties": false
    })
}

fn schema_service_env() -> Value {
    json!({
        "type": "object",
        "properties": {
            "service": service_prop(),
            "action": {"type": "string", "enum": ["list", "set", "unset", "diff", "verify"]},
            "key": {"type": "string", "description": "Env key (for set, unset, verify)."},
            "value": {"type": "string", "description": "Env value (for set, verify)."},
            "is_build_secret": {"type": "boolean", "description": "Whether this is a build secret (default false)."},
            "keys": {"type": "array", "items": {"type": "string"}, "description": "Expected key names to compare against the server (for diff)."}
        },
        "required": ["service", "action"],
        "additionalProperties": false
    })
}

fn schema_service_images() -> Value {
    json!({
        "type": "object",
        "properties": {
            "service": service_prop(),
            "action": {"type": "string", "enum": ["list", "deploy", "remove"], "description": "Default: list."},
            "tag": {"type": "string", "description": "Tag for deploy or remove."},
            "r2_only": {"type": "boolean", "description": "Free R2 object while keeping history (for remove)."}
        },
        "required": ["service"],
        "additionalProperties": false
    })
}

fn schema_cache_purge() -> Value {
    json!({
        "type": "object",
        "properties": {
            "service": service_prop(),
            "all": {"type": "boolean"},
            "paths": {"type": "array", "items": {"type": "string"}},
            "prefix": {"type": "string"},
            "domain_id": {"type": "string"}
        },
        "required": ["service"],
        "additionalProperties": false
    })
}

fn schema_db_overview() -> Value {
    json!({
        "type": "object",
        "properties": {
            "service": service_prop(),
            "database": {"type": "string", "description": "Optional logical database name for Postgres."}
        },
        "required": ["service"],
        "additionalProperties": false
    })
}

fn schema_db_query() -> Value {
    json!({
        "type": "object",
        "properties": {
            "service": service_prop(),
            "engine": {"type": "string", "enum": ["sql", "redis"], "description": "Default: sql."},
            "sql": {"type": "string", "description": "Single read-only SQL statement."},
            "command": {"type": "string", "description": "Read-only Redis command."},
            "args": {"type": "array", "items": {"type": "string"}},
            "database": {"type": "string"}
        },
        "required": ["service"],
        "additionalProperties": false
    })
}

fn schema_db_execute() -> Value {
    json!({
        "type": "object",
        "properties": {
            "service": service_prop(),
            "engine": {"type": "string", "enum": ["sql", "redis"], "description": "Default: sql."},
            "sql": {"type": "string", "description": "SQL statement to execute (requires agent_access=read_write)."},
            "command": {"type": "string", "description": "Redis command to execute."},
            "args": {"type": "array", "items": {"type": "string"}},
            "confirm_destructive": {"type": "boolean"},
            "database": {"type": "string"}
        },
        "required": ["service"],
        "additionalProperties": false
    })
}

fn schema_stack_status() -> Value {
    json!({
        "type": "object",
        "properties": {
            "service": service_prop(),
            "include_logs": {"type": "boolean"},
            "log_service": {"type": "string", "description": "Optional compose component name for logs."},
            "tail": {"type": "integer"}
        },
        "required": ["service"],
        "additionalProperties": false
    })
}

fn schema_image_store_status() -> Value {
    json!({
        "type": "object",
        "properties": {
            "check": {"type": "boolean", "description": "Run a live write/read/delete probe against R2."}
        },
        "additionalProperties": false
    })
}

fn schema_empty() -> Value {
    json!({
        "type": "object",
        "properties": {},
        "additionalProperties": false
    })
}

fn schema_docs_search() -> Value {
    json!({
        "type": "object",
        "properties": {
            "q": {"type": "string", "description": "Search query."},
            "limit": {"type": "integer", "description": "Max results (default 5)."}
        },
        "required": ["q"],
        "additionalProperties": false
    })
}

fn schema_docs_read() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": {"type": "string", "description": "Guide name (e.g. cli, mcp, logs, backups, stacks)."}
        },
        "required": ["name"],
        "additionalProperties": false
    })
}

const TOOLS: [SemanticTool; 18] = [
    SemanticTool {
        name: "service_list",
        description: "List services across projects and environments with optional project/environment/kind/query filters.",
        scope: "catalog:read",
        input_schema: schema_service_list,
    },
    SemanticTool {
        name: "service_inspect",
        description: "Inspect one service (UUID or project/env/name): current image, domains, compose containers, redacted env keys, and recent deployments.",
        scope: "catalog:read",
        input_schema: schema_service_inspect,
    },
    SemanticTool {
        name: "service_deploy",
        description: "Deploy a service (UUID or project/env/name) from R2 image tag, registry image, Git build, or compose stack.",
        scope: "edge:write",
        input_schema: schema_service_deploy,
    },
    SemanticTool {
        name: "service_rollback",
        description: "Roll back a service to a previous R2 image tag or succeeded deployment ID.",
        scope: "edge:write",
        input_schema: schema_service_rollback,
    },
    SemanticTool {
        name: "service_restart",
        description: "Restart a service (UUID or project/env/name).",
        scope: "databases:write",
        input_schema: schema_service_only,
    },
    SemanticTool {
        name: "service_logs",
        description: "Read service logs (UUID or project/env/name) with container, since_deploy, exclude_health, source, level, and grep filters.",
        scope: "logs:read",
        input_schema: schema_service_logs,
    },
    SemanticTool {
        name: "service_env",
        description: "Safely manage service environment variables (list redacted keys, single-key set/unset, diff against expected keys, or verify value). Never returns secret values.",
        scope: "catalog:read",
        input_schema: schema_service_env,
    },
    SemanticTool {
        name: "service_images",
        description: "List, deploy, or remove Dymini Panel Image versions for a service (UUID or project/env/name).",
        scope: "source:read",
        input_schema: schema_service_images,
    },
    SemanticTool {
        name: "service_deployments",
        description: "List recent deployments and logs for a service (UUID or project/env/name).",
        scope: "edge:read",
        input_schema: schema_service_only,
    },
    SemanticTool {
        name: "cache_purge",
        description: "Purge HTTP cache for a service (UUID or project/env/name) by all, paths, or prefix.",
        scope: "cache:write",
        input_schema: schema_cache_purge,
    },
    SemanticTool {
        name: "db_overview",
        description: "Get health overview and insights for a managed database service (UUID or project/env/name).",
        scope: "databases:read",
        input_schema: schema_db_overview,
    },
    SemanticTool {
        name: "db_query",
        description: "Run one read-only SQL query or Redis read command against a managed database.",
        scope: "databases:read",
        input_schema: schema_db_query,
    },
    SemanticTool {
        name: "db_execute",
        description: "Run a write SQL statement or Redis command (requires agent_access=read_write; destructive statements need confirm_destructive=true).",
        scope: "databases:write",
        input_schema: schema_db_execute,
    },
    SemanticTool {
        name: "stack_status",
        description: "Inspect a Compose stack's services, missing env variables, warnings, and optional component logs.",
        scope: "stacks:read",
        input_schema: schema_stack_status,
    },
    SemanticTool {
        name: "image_store_status",
        description: "Show Dymini Panel Image store overview and optionally run a live R2 bucket check.",
        scope: "source:read",
        input_schema: schema_image_store_status,
    },
    SemanticTool {
        name: "server_list",
        description: "List panel servers with status, OS, CPU/RAM, and agent/Docker versions.",
        scope: "catalog:read",
        input_schema: schema_empty,
    },
    SemanticTool {
        name: "docs_search",
        description: "Search Dymini Panel's built-in documentation matching this panel version.",
        scope: "system:read",
        input_schema: schema_docs_search,
    },
    SemanticTool {
        name: "docs_read",
        description: "Read one built-in Dymini Panel documentation guide as Markdown.",
        scope: "system:read",
        input_schema: schema_docs_read,
    },
];

#[derive(sqlx::FromRow)]
struct ServiceLookupRow {
    id: Uuid,
    name: String,
    kind: String,
    project_name: String,
    environment_name: String,
}

impl ServiceLookupRow {
    fn path(&self) -> String {
        format!(
            "{}/{}/{}",
            self.project_name, self.environment_name, self.name
        )
    }
}

/// Resolve a service by UUID, name, `project/name`, or `project/environment/name`.
pub(crate) async fn resolve_service(
    state: &AppState,
    spec: &str,
) -> Result<(Uuid, String, String), String> {
    let spec = spec.trim();
    if spec.is_empty() {
        return Err("service must not be empty".to_owned());
    }
    let rows: Vec<ServiceLookupRow> = sqlx::query_as(
        r#"
        SELECT s.id, s.name, s.kind,
               p.name AS project_name, e.name AS environment_name
        FROM services s
        JOIN environments e ON e.id = s.environment_id
        JOIN projects p ON p.id = e.project_id
        ORDER BY p.name, e.name, s.name
        "#,
    )
    .fetch_all(&state.pool)
    .await
    .map_err(|_| "could not look up services".to_owned())?;

    let parts: Vec<&str> = spec.split('/').collect();
    let matches: Vec<&ServiceLookupRow> = rows
        .iter()
        .filter(|s| match parts.as_slice() {
            [one] => s.id.to_string() == *one || s.name == *one,
            [project, name] => s.project_name == *project && s.name == *name,
            [project, env, name] => {
                s.project_name == *project && s.environment_name == *env && s.name == *name
            }
            _ => false,
        })
        .collect();
    match matches.as_slice() {
        [one] => Ok((one.id, one.kind.clone(), one.path())),
        [] => Err(format!(
            "no service matches '{spec}'; call service_list to see available services"
        )),
        many => Err(format!(
            "'{spec}' matches {} services ({}); use project/env/name or UUID",
            many.len(),
            many.iter().map(|s| s.path()).collect::<Vec<_>>().join(", ")
        )),
    }
}

/// Planned HTTP call produced from a semantic tool invocation.
pub(crate) enum Dispatch {
    Http {
        method: &'static str,
        path: String,
        body: Option<Value>,
    },
    /// Already computed response (e.g. filtered `service_list` or `service_env` diff).
    Direct(axum::http::StatusCode, Value),
}

fn req_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("missing required string argument '{key}'"))
}

fn percent(value: &str) -> String {
    percent_encoding::utf8_percent_encode(value, percent_encoding::NON_ALPHANUMERIC).to_string()
}

fn push_query(pairs: &mut Vec<String>, key: &str, value: &str) {
    pairs.push(format!("{}={}", percent(key), percent(value)));
}

pub(crate) async fn plan(
    state: &AppState,
    user: &AuthUser,
    token: &str,
    name: &str,
    args: &Value,
) -> Result<Dispatch, String> {
    let require_service = |spec: &str| {
        let can_read = user.scopes.iter().any(|s| s == "catalog:read") || !user.via_mcp;
        let spec = spec.to_owned();
        async move {
            if !can_read {
                // Allow direct UUID resolution even without catalog:read; block name enumeration.
                if Uuid::parse_str(spec.trim()).is_err() {
                    return Err("this approval does not include catalog:read to resolve service names; pass the service UUID".to_owned());
                }
            }
            resolve_service(state, &spec).await
        }
    };
    match name {
        "service_list" => {
            let (status, value) =
                super::http::internal_json(state, token, "GET", "/api/v1/services", None).await?;
            if status.as_u16() >= 400 {
                return Ok(Dispatch::Direct(
                    status,
                    json!({"status": status.as_u16(), "error": value}),
                ));
            }
            let project = args
                .get("project")
                .and_then(Value::as_str)
                .map(str::to_ascii_lowercase);
            let env = args
                .get("environment")
                .and_then(Value::as_str)
                .map(str::to_ascii_lowercase);
            let kind = args
                .get("kind")
                .and_then(Value::as_str)
                .map(str::to_ascii_lowercase);
            let q = args
                .get("query")
                .and_then(Value::as_str)
                .map(str::to_ascii_lowercase);
            let items: Vec<Value> = value
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|item| {
                    project.as_deref().is_none_or(|p| {
                        item["project_name"]
                            .as_str()
                            .unwrap_or_default()
                            .to_ascii_lowercase()
                            == p
                    }) && env.as_deref().is_none_or(|e| {
                        item["environment_name"]
                            .as_str()
                            .unwrap_or_default()
                            .to_ascii_lowercase()
                            == e
                    }) && kind.as_deref().is_none_or(|k| {
                        item["kind"]
                            .as_str()
                            .unwrap_or_default()
                            .to_ascii_lowercase()
                            == k
                    }) && q.as_deref().is_none_or(|needle| {
                        let hay = format!(
                            "{}/{}/{}",
                            item["project_name"].as_str().unwrap_or_default(),
                            item["environment_name"].as_str().unwrap_or_default(),
                            item["name"].as_str().unwrap_or_default()
                        )
                        .to_ascii_lowercase();
                        hay.contains(needle)
                    })
                })
                .collect();
            Ok(Dispatch::Direct(
                axum::http::StatusCode::OK,
                json!({ "services": items }),
            ))
        }
        "service_inspect" => {
            let (id, _, _) = require_service(req_str(args, "service")?).await?;
            Ok(Dispatch::Http {
                method: "GET",
                path: format!("/api/v1/services/{id}/inspect"),
                body: None,
            })
        }
        "service_deploy" => {
            let (id, kind, _) = require_service(req_str(args, "service")?).await?;
            let source = args.get("source").and_then(Value::as_str).unwrap_or("auto");
            let tag = args.get("tag").and_then(Value::as_str);
            let image = args.get("image").and_then(Value::as_str);
            let chosen = match source {
                "auto" => {
                    if tag.is_some() {
                        "r2"
                    } else if image.is_some() {
                        "registry"
                    } else if kind == "compose" {
                        "stack"
                    } else {
                        "r2"
                    }
                }
                other => other,
            };
            match chosen {
                "r2" => Ok(Dispatch::Http {
                    method: "POST",
                    path: format!("/api/v1/services/{id}/images/deploy"),
                    body: Some(json!({ "tag": tag })),
                }),
                "stack" => Ok(Dispatch::Http {
                    method: "POST",
                    path: format!("/api/v1/services/{id}/stack/up"),
                    body: Some(json!({})),
                }),
                "git" => Ok(Dispatch::Http {
                    method: "POST",
                    path: format!("/api/v1/services/{id}/build"),
                    body: Some(json!({})),
                }),
                "registry" => {
                    let mut body = json!({ "image": image });
                    for k in ["health_path", "health_port", "health_timeout_secs"] {
                        if let Some(v) = args.get(k) {
                            body[k] = v.clone();
                        }
                    }
                    Ok(Dispatch::Http {
                        method: "POST",
                        path: format!("/api/v1/services/{id}/deploy"),
                        body: Some(body),
                    })
                }
                other => Err(format!("unknown deploy source '{other}'")),
            }
        }
        "service_rollback" => {
            let (id, _, _) = require_service(req_str(args, "service")?).await?;
            if let Some(tag) = args
                .get("tag")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                return Ok(Dispatch::Http {
                    method: "POST",
                    path: format!("/api/v1/services/{id}/images/deploy"),
                    body: Some(json!({ "tag": tag })),
                });
            }
            let deployment_id = req_str(args, "deployment_id")?;
            Ok(Dispatch::Http {
                method: "POST",
                path: format!("/api/v1/services/{id}/rollback"),
                body: Some(json!({ "deployment_id": deployment_id })),
            })
        }
        "service_restart" => {
            let (id, _, _) = require_service(req_str(args, "service")?).await?;
            Ok(Dispatch::Http {
                method: "POST",
                path: format!("/api/v1/services/{id}/restart"),
                body: Some(json!({})),
            })
        }
        "service_logs" => {
            let (id, _, _) = require_service(req_str(args, "service")?).await?;
            let mut pairs = Vec::new();
            push_query(&mut pairs, "service_id", &id.to_string());
            let limit = args
                .get("limit")
                .and_then(Value::as_i64)
                .unwrap_or(100)
                .clamp(1, 1000);
            push_query(&mut pairs, "limit", &limit.to_string());
            for key in ["since", "container", "source", "level", "q"] {
                if let Some(v) = args
                    .get(key)
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    push_query(&mut pairs, key, v);
                }
            }
            for flag in ["since_deploy", "exclude_health"] {
                if args.get(flag).and_then(Value::as_bool) == Some(true) {
                    push_query(&mut pairs, flag, "true");
                }
            }
            Ok(Dispatch::Http {
                method: "GET",
                path: format!("/api/v1/logs?{}", pairs.join("&")),
                body: None,
            })
        }
        "service_env" => {
            let (id, _, svc_path) = require_service(req_str(args, "service")?).await?;
            let action = req_str(args, "action")?;
            let is_build_secret = args
                .get("is_build_secret")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            match action {
                "list" => Ok(Dispatch::Http {
                    method: "GET",
                    path: format!("/api/v1/services/{id}/env"),
                    body: None,
                }),
                "set" => {
                    let key = req_str(args, "key")?;
                    let value = args
                        .get("value")
                        .and_then(Value::as_str)
                        .ok_or_else(|| "missing required string argument 'value'".to_owned())?;
                    Ok(Dispatch::Http {
                        method: "PUT",
                        path: format!("/api/v1/services/{id}/env"),
                        body: Some(json!({
                            "key": key,
                            "value": value,
                            "is_build_secret": is_build_secret,
                        })),
                    })
                }
                "unset" => {
                    let key = req_str(args, "key")?;
                    Ok(Dispatch::Http {
                        method: "DELETE",
                        path: format!("/api/v1/services/{id}/env/{}", percent(key)),
                        body: None,
                    })
                }
                "verify" => {
                    let key = req_str(args, "key")?;
                    let value = args
                        .get("value")
                        .and_then(Value::as_str)
                        .ok_or_else(|| "missing required string argument 'value'".to_owned())?;
                    Ok(Dispatch::Http {
                        method: "POST",
                        path: format!("/api/v1/services/{id}/env/{}/verify", percent(key)),
                        body: Some(json!({
                            "value": value,
                            "is_build_secret": is_build_secret,
                        })),
                    })
                }
                "diff" => {
                    let expected: Vec<String> = args
                        .get("keys")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|v| v.as_str().map(|s| s.trim().to_owned()))
                                .filter(|s| !s.is_empty())
                                .collect()
                        })
                        .ok_or_else(|| "missing required array argument 'keys'".to_owned())?;
                    let (status, val) = super::http::internal_json(
                        state,
                        token,
                        "GET",
                        &format!("/api/v1/services/{id}/env"),
                        None,
                    )
                    .await?;
                    if status.as_u16() >= 400 {
                        return Ok(Dispatch::Direct(
                            status,
                            json!({"status": status.as_u16(), "error": val}),
                        ));
                    }
                    let mut present = std::collections::BTreeMap::new();
                    for row in val.as_array().into_iter().flatten() {
                        if row["is_build_secret"].as_bool().unwrap_or(false) == is_build_secret {
                            if let Some(k) = row["key"].as_str() {
                                present.insert(k.to_owned(), row["length"].as_i64().unwrap_or(0));
                            }
                        }
                    }
                    let expected_set: std::collections::BTreeSet<&str> =
                        expected.iter().map(String::as_str).collect();
                    let mut missing = Vec::new();
                    let mut empty = Vec::new();
                    let mut ok = Vec::new();
                    for key in &expected_set {
                        match present.get(*key) {
                            None => missing.push((*key).to_owned()),
                            Some(0) => empty.push((*key).to_owned()),
                            Some(_) => ok.push((*key).to_owned()),
                        }
                    }
                    let extra: Vec<String> = present
                        .keys()
                        .filter(|k| !expected_set.contains(k.as_str()))
                        .cloned()
                        .collect();
                    Ok(Dispatch::Direct(
                        axum::http::StatusCode::OK,
                        json!({
                            "service": svc_path,
                            "service_id": id,
                            "missing": missing,
                            "empty": empty,
                            "ok": ok,
                            "extra": extra,
                        }),
                    ))
                }
                other => Err(format!("unknown env action '{other}'")),
            }
        }
        "service_images" => {
            let (id, _, _) = require_service(req_str(args, "service")?).await?;
            let action = args.get("action").and_then(Value::as_str).unwrap_or("list");
            match action {
                "list" => Ok(Dispatch::Http {
                    method: "GET",
                    path: format!("/api/v1/services/{id}/images"),
                    body: None,
                }),
                "deploy" => Ok(Dispatch::Http {
                    method: "POST",
                    path: format!("/api/v1/services/{id}/images/deploy"),
                    body: Some(json!({ "tag": args.get("tag").and_then(Value::as_str) })),
                }),
                "remove" => {
                    let tag = req_str(args, "tag")?;
                    let (status, list) = super::http::internal_json(
                        state,
                        token,
                        "GET",
                        &format!("/api/v1/services/{id}/images"),
                        None,
                    )
                    .await?;
                    if status.as_u16() >= 400 {
                        return Ok(Dispatch::Direct(
                            status,
                            json!({"status": status.as_u16(), "error": list}),
                        ));
                    }
                    let image_id = list
                        .as_array()
                        .and_then(|arr| arr.iter().find(|r| r["tag"].as_str() == Some(tag)))
                        .and_then(|r| r["id"].as_str())
                        .ok_or_else(|| format!("image tag '{tag}' not found"))?;
                    let r2_only = args
                        .get("r2_only")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let suffix = if r2_only { "?r2_only=true" } else { "" };
                    Ok(Dispatch::Http {
                        method: "DELETE",
                        path: format!("/api/v1/services/{id}/images/{}{suffix}", percent(image_id)),
                        body: None,
                    })
                }
                other => Err(format!("unknown images action '{other}'")),
            }
        }
        "service_deployments" => {
            let (id, _, _) = require_service(req_str(args, "service")?).await?;
            Ok(Dispatch::Http {
                method: "GET",
                path: format!("/api/v1/services/{id}/deployments"),
                body: None,
            })
        }
        "cache_purge" => {
            let (id, _, _) = require_service(req_str(args, "service")?).await?;
            Ok(Dispatch::Http {
                method: "POST",
                path: format!("/api/v1/services/{id}/cache/purge"),
                body: Some(json!({
                    "all": args.get("all").and_then(Value::as_bool).unwrap_or(false),
                    "paths": args.get("paths"),
                    "prefix": args.get("prefix"),
                    "domain_id": args.get("domain_id"),
                })),
            })
        }
        "db_overview" => {
            let (id, _, _) = require_service(req_str(args, "service")?).await?;
            let db_q = args
                .get("database")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|d| format!("?database={}", percent(d)))
                .unwrap_or_default();
            Ok(Dispatch::Http {
                method: "GET",
                path: format!("/api/v1/services/{id}/db/overview{db_q}"),
                body: None,
            })
        }
        "db_query" => {
            let (id, _, _) = require_service(req_str(args, "service")?).await?;
            let engine = args.get("engine").and_then(Value::as_str).unwrap_or("sql");
            let db_q = args
                .get("database")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|d| format!("?database={}", percent(d)))
                .unwrap_or_default();
            if engine == "redis" {
                Ok(Dispatch::Http {
                    method: "POST",
                    path: format!("/api/v1/services/{id}/db/redis/query"),
                    body: Some(json!({
                        "command": req_str(args, "command")?,
                        "args": args.get("args").cloned().unwrap_or_else(|| json!([])),
                    })),
                })
            } else {
                Ok(Dispatch::Http {
                    method: "POST",
                    path: format!("/api/v1/services/{id}/db/query{db_q}"),
                    body: Some(json!({ "sql": req_str(args, "sql")? })),
                })
            }
        }
        "db_execute" => {
            let (id, _, _) = require_service(req_str(args, "service")?).await?;
            let engine = args.get("engine").and_then(Value::as_str).unwrap_or("sql");
            let db_q = args
                .get("database")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|d| format!("?database={}", percent(d)))
                .unwrap_or_default();
            let confirm = args
                .get("confirm_destructive")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if engine == "redis" {
                Ok(Dispatch::Http {
                    method: "POST",
                    path: format!("/api/v1/services/{id}/db/redis/execute"),
                    body: Some(json!({
                        "command": req_str(args, "command")?,
                        "args": args.get("args").cloned().unwrap_or_else(|| json!([])),
                        "confirm_destructive": confirm,
                    })),
                })
            } else {
                Ok(Dispatch::Http {
                    method: "POST",
                    path: format!("/api/v1/services/{id}/db/execute{db_q}"),
                    body: Some(json!({
                        "sql": req_str(args, "sql")?,
                        "confirm_destructive": confirm,
                    })),
                })
            }
        }
        "stack_status" => {
            let (id, _, _) = require_service(req_str(args, "service")?).await?;
            if args.get("include_logs").and_then(Value::as_bool) == Some(true) {
                let mut pairs = Vec::new();
                if let Some(svc) = args
                    .get("log_service")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    push_query(&mut pairs, "service", svc);
                }
                if let Some(tail) = args.get("tail").and_then(Value::as_i64) {
                    push_query(&mut pairs, "tail", &tail.to_string());
                }
                let q = if pairs.is_empty() {
                    String::new()
                } else {
                    format!("?{}", pairs.join("&"))
                };
                return Ok(Dispatch::Http {
                    method: "GET",
                    path: format!("/api/v1/services/{id}/stack/logs{q}"),
                    body: None,
                });
            }
            Ok(Dispatch::Http {
                method: "GET",
                path: format!("/api/v1/services/{id}/stack"),
                body: None,
            })
        }
        "image_store_status" => {
            if args.get("check").and_then(Value::as_bool) == Some(true) {
                Ok(Dispatch::Http {
                    method: "POST",
                    path: "/api/v1/image-store/test".to_owned(),
                    body: Some(json!({})),
                })
            } else {
                Ok(Dispatch::Http {
                    method: "GET",
                    path: "/api/v1/image-store/overview".to_owned(),
                    body: None,
                })
            }
        }
        "server_list" => Ok(Dispatch::Http {
            method: "GET",
            path: "/api/v1/servers".to_owned(),
            body: None,
        }),
        "docs_search" => {
            let mut pairs = Vec::new();
            push_query(&mut pairs, "q", req_str(args, "q")?);
            let limit = args
                .get("limit")
                .and_then(Value::as_i64)
                .unwrap_or(5)
                .clamp(1, 20);
            push_query(&mut pairs, "limit", &limit.to_string());
            Ok(Dispatch::Http {
                method: "GET",
                path: format!("/api/v1/docs/search?{}", pairs.join("&")),
                body: None,
            })
        }
        "docs_read" => {
            let doc_name = req_str(args, "name")?;
            Ok(Dispatch::Http {
                method: "GET",
                path: format!("/api/v1/docs/{}", percent(doc_name)),
                body: None,
            })
        }
        _ => Err("unknown tool".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_user(template: &str) -> AuthUser {
        AuthUser {
            mcp: Some(crate::auth::McpAuthority {
                grant_id: None,
                client_id: None,
                template: Some(template.to_owned()),
                allowed_tools: Vec::new(),
            }),
            id: Uuid::nil(),
            email: "agent@example.com".into(),
            display_name: "Agent".into(),
            role: "admin".into(),
            totp_enabled: false,
            is_owner: false,
            csrf_token: None,
            scopes: dymini_panel_core::scopes_for_template(template)
                .unwrap()
                .into_iter()
                .map(str::to_owned)
                .collect(),
            via_token: true,
            via_mcp: true,
        }
    }

    #[test]
    fn semantic_tools_are_unique_and_use_known_scopes() {
        let mut seen = std::collections::BTreeSet::new();
        for tool in all() {
            assert!(seen.insert(tool.name), "duplicate {}", tool.name);
            assert!(
                dymini_panel_core::scope_known(tool.scope),
                "unknown scope {} on {}",
                tool.scope,
                tool.name
            );
            let schema = (tool.input_schema)();
            assert_eq!(schema["type"], "object", "schema for {}", tool.name);
        }
        assert!(all().len() <= 25, "keep semantic surface compact");
    }

    #[test]
    fn agent_deploy_sees_compact_safe_semantic_subset() {
        let user = fake_user("agent-deploy");
        let names: Vec<String> = list_json(&user)
            .into_iter()
            .filter_map(|t| t["name"].as_str().map(str::to_owned))
            .collect();
        for expected in [
            "service_list",
            "service_inspect",
            "service_deploy",
            "service_logs",
            "service_env",
            "service_images",
            "service_deployments",
            "cache_purge",
            "db_overview",
            "db_query",
            "stack_status",
            "image_store_status",
            "server_list",
            "docs_search",
            "docs_read",
        ] {
            assert!(names.iter().any(|n| n == expected), "missing {expected}");
        }
        assert!(!names.iter().any(|n| n == "service_rollback"));
        assert!(!names.iter().any(|n| n == "service_restart"));
        assert!(!names.iter().any(|n| n == "db_execute"));
    }
}
