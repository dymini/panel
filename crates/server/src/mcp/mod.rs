//! MCP server and the OAuth login agents use to reach it.
//!
//! Every documented HTTP route becomes one tool unless [`skip_reason`] says it
//! cannot (browser login, webhooks, WebSockets, public downloads). A new route
//! is therefore controllable as soon as it is added to the OpenAPI table.

mod gate;
pub(crate) mod http;
pub(crate) mod permissions;
pub(crate) mod semantic;
pub(crate) mod tokens;
pub(crate) mod usage;

use utoipa::openapi::path::HttpMethod;

use crate::openapi::{self, Route};

pub use gate::middleware as gate;
pub use http::router;

pub const ACCESS_PREFIX: &str = "rdr_mca_";

/// Why a documented route is not an agent tool. `None` means it is a tool.
pub(crate) fn skip_reason(route: &Route) -> Option<&'static str> {
    if route.path.starts_with("/v2/{id}/blobs/uploads/") {
        return Some("binary upload session requires raw bytes and response headers; use the service image push tool");
    }
    if route.status == 101 {
        return Some("websocket");
    }
    match (method_name(&route.method), route.path) {
        ("POST", path) if path.starts_with("/api/v1/auth/passkeys/") || path.starts_with("/api/v1/me/passkeys/register/") => Some("browser WebAuthn ceremony; requires authenticator user verification and origin-bound challenge"),
        ("POST", "/api/v1/auth/mfa/email/send") => Some("browser sign-in factor delivery"),
        ("POST", "/api/v1/login" | "/api/v1/logout" | "/api/v1/setup") => Some("browser session"),
        ("GET", "/api/v1/setup/status") => Some("browser session"),
        (
            "POST",
            "/api/v1/access/login/email"
            | "/api/v1/access/login/email/verify"
            | "/api/v1/access/login/google"
            | "/api/v1/access/logout",
        ) => Some("browser session"),
        (
            "GET",
            "/api/v1/access/login/google/callback"
            | "/api/v1/access/me"
            | "/api/v1/access/apps"
            | "/api/v1/access/public"
            | "/api/v1/access/callback"
            | "/_dymini_panel/callback"
            | "/api/v1/edge/gate",
        ) => Some("browser session"),
        ("POST", "/api/v1/access/introspect") => Some("service credential"),
        ("POST", "/api/v1/agent/enroll") => Some("enrollment secret"),
        ("POST", "/api/v1/cluster/join") => Some("primary cluster join secret"),
        ("POST", "/api/v1/mcp/consent") => Some("browser approval"),
        ("GET", "/install-agent.sh" | "/install-primary.sh" | "/downloads/{file}") => {
            Some("public download")
        }
        _ if route.path.ends_with("/webhook") => Some("inbound webhook"),
        _ if route.path == "/mcp"
            || route.path.starts_with("/oauth/")
            || route.path.starts_with("/.well-known/") =>
        {
            Some("agent login")
        }
        _ => None,
    }
}

pub(crate) enum AgentAccess {
    /// Call is allowed when the grant has this scope.
    Allow { scope: String, tool: String },
    /// The path exists but agents must not call it, or it is not an API route.
    Deny,
    /// Login and the MCP endpoint itself. The handler checks the token.
    Pass,
}

pub(crate) fn agent_access(method: &str, path: &str) -> AgentAccess {
    if path == "/mcp" || path.starts_with("/oauth/") || path.starts_with("/.well-known/") {
        return AgentAccess::Pass;
    }
    for route in openapi::ROUTES {
        if method_name(&route.method) == method && path_matches(route.path, path) {
            return if skip_reason(route).is_some() {
                AgentAccess::Deny
            } else {
                AgentAccess::Allow {
                    scope: required_scope(route),
                    tool: openapi::operation_id(route),
                }
            };
        }
    }
    AgentAccess::Deny
}

pub(crate) struct Tool {
    pub name: String,
    pub description: String,
    pub scope: String,
    pub method: &'static str,
    pub path: &'static str,
    pub body_schema: Option<&'static str>,
}

pub(crate) fn tools() -> Vec<Tool> {
    openapi::ROUTES
        .iter()
        .filter(|route| skip_reason(route).is_none())
        .map(|route| {
            let scope = required_scope(route);
            Tool {
                name: openapi::operation_id(route),
                description: format!("{}. Requires scope {scope}.", route.summary),
                scope,
                method: method_name(&route.method),
                path: route.path,
                body_schema: route.request,
            }
        })
        .collect()
}

/// POST routes that only read: the handler enforces read-only execution, so
/// they need the read scope and stay available to read-only grants.
const READ_ONLY_POSTS: &[&str] = &[
    "/api/v1/services/{id}/db/query",
    "/api/v1/services/{id}/db/explain",
    "/api/v1/services/{id}/db/redis/query",
];

pub(crate) fn required_scope(route: &Route) -> String {
    let read_only_post =
        matches!(route.method, HttpMethod::Post) && READ_ONLY_POSTS.contains(&route.path);
    let kind = if is_write(&route.method) && !read_only_post {
        "write"
    } else {
        "read"
    };
    format!("{}:{kind}", route.tag)
}

fn method_name(method: &HttpMethod) -> &'static str {
    match method {
        HttpMethod::Get => "GET",
        HttpMethod::Post => "POST",
        HttpMethod::Put => "PUT",
        HttpMethod::Patch => "PATCH",
        HttpMethod::Delete => "DELETE",
        HttpMethod::Options => "OPTIONS",
        HttpMethod::Head => "HEAD",
        HttpMethod::Trace => "TRACE",
    }
}

fn is_write(method: &HttpMethod) -> bool {
    matches!(
        method,
        HttpMethod::Post | HttpMethod::Put | HttpMethod::Patch | HttpMethod::Delete
    )
}

fn path_matches(pattern: &str, path: &str) -> bool {
    let mut pattern = pattern.split('/');
    let mut path = path.split('/');
    loop {
        match (pattern.next(), path.next()) {
            (None, None) => return true,
            (Some(expected), Some(actual)) => {
                let placeholder =
                    expected.starts_with('{') && expected.ends_with('}') && expected.len() > 2;
                if placeholder {
                    if actual.is_empty() {
                        return false;
                    }
                } else if expected != actual {
                    return false;
                }
            }
            _ => return false,
        }
    }
}

pub(crate) async fn maintain(state: &crate::state::AppState) -> Result<(), crate::error::ApiError> {
    tokens::maintain(state).await?;
    usage::maintain(&state.pool).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_covers_every_documented_route() {
        let tools = tools();
        let mut names = std::collections::BTreeSet::new();
        for tool in &tools {
            assert!(
                names.insert(tool.name.clone()),
                "duplicate tool {}",
                tool.name
            );
            assert!(
                dymini_panel_core::scope_known(&tool.scope),
                "add {} to MCP_SCOPES and the full-control template",
                tool.scope
            );
        }
        let full = dymini_panel_core::scopes_for_template("full").unwrap();
        for route in openapi::ROUTES {
            let name = openapi::operation_id(route);
            let skipped = skip_reason(route);
            let listed = names.contains(&name);
            assert!(
                skipped.is_some() != listed,
                "{name} skipped={skipped:?} listed={listed}"
            );
            if listed {
                let scope = required_scope(route);
                assert!(
                    full.iter().any(|id| *id == scope),
                    "full control is missing {scope}"
                );
            }
        }
        assert!(tools.len() > 100, "only {} tools", tools.len());
        assert!(names.contains("get_v1_projects"));
        assert!(!names.contains("post_v1_login"));
    }
}
