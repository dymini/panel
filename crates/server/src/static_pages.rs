//! Public static-page origin. A static hostname never falls through to the panel.

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{header, Method, StatusCode};
use axum::response::{IntoResponse, Response};

use crate::state::AppState;

/// The proxy preserves Host. This origin has no panel routes, including when
/// an old proxy configuration outlives a deleted or renamed static hostname.
pub(crate) async fn serve(State(state): State<AppState>, request: Request) -> Response {
    let Some(host) = request
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<axum::http::uri::Authority>().ok())
        .map(|v| v.host().to_ascii_lowercase())
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let host_row: Option<(uuid::Uuid, String)> =
        match sqlx::query_as("SELECT id, mode FROM static_page_hosts WHERE host = $1")
            .bind(host)
            .fetch_optional(&state.pool)
            .await
        {
            Ok(row) => row,
            Err(error) => {
                tracing::error!(%error, "static hostname lookup failed");
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
        };
    let Some((host_id, mode)) = host_row else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if request.method() != Method::GET && request.method() != Method::HEAD {
        return (
            StatusCode::METHOD_NOT_ALLOWED,
            [(header::ALLOW, "GET, HEAD")],
        )
            .into_response();
    }
    let Some(slug) = page_slug(&mode, request.uri().path()) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let html: Option<String> =
        match sqlx::query_scalar("SELECT html FROM static_pages WHERE host_id = $1 AND slug = $2")
            .bind(host_id)
            .bind(slug)
            .fetch_optional(&state.pool)
            .await
        {
            Ok(html) => html,
            Err(error) => {
                tracing::error!(%error, "static page lookup failed");
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
        };
    match html {
        Some(html) => {
            let body = if request.method() == Method::HEAD {
                Body::empty()
            } else {
                Body::from(html)
            };
            (
                [
                    (header::CONTENT_TYPE, "text/html; charset=utf-8"),
                    (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                ],
                body,
            )
                .into_response()
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

fn page_slug<'a>(mode: &str, path: &'a str) -> Option<&'a str> {
    match mode {
        "dedicated" if path == "/" || path == "/index.html" => Some(""),
        "shared" => {
            let slug = path.strip_prefix('/')?;
            let slug = slug.strip_suffix('/').unwrap_or(slug);
            (!slug.is_empty() && !slug.contains('/')).then_some(slug)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::page_slug;

    #[test]
    fn paths_are_exact_and_never_reach_panel_or_other_slugs() {
        assert_eq!(page_slug("dedicated", "/"), Some(""));
        assert_eq!(page_slug("dedicated", "/index.html"), Some(""));
        assert_eq!(page_slug("dedicated", "/api/v1/system"), None);
        assert_eq!(page_slug("shared", "/first"), Some("first"));
        assert_eq!(page_slug("shared", "/first/"), Some("first"));
        for path in ["/", "/first/nested", "/first//", "/api/v1/system"] {
            assert_eq!(page_slug("shared", path), None);
        }
    }
}
