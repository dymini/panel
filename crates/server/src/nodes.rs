//! Pick the [`NodeDriver`] for a server row.

use std::sync::Arc;

use dymini_panel_core::NodeDriver;
use uuid::Uuid;

use crate::error::ApiError;
use crate::routes::catalog::{conflict, not_found};
use crate::state::AppState;

pub async fn server_kind(state: &AppState, server_id: Uuid) -> Result<String, ApiError> {
    sqlx::query_scalar!(r#"SELECT kind FROM servers WHERE id = $1"#, server_id)
        .fetch_optional(&state.pool)
        .await
        .map_err(ApiError::database)?
        .ok_or_else(|| not_found("server not found"))
}

pub fn is_primary_kind(kind: &str) -> bool {
    matches!(kind, "local" | "primary")
}

/// True when `server_id` is the primary node that this running panel process sits on.
pub async fn is_self_server(state: &AppState, server_id: Uuid) -> Result<bool, ApiError> {
    let self_id = state.self_server_id().await.map_err(ApiError::database)?;
    Ok(self_id == Some(server_id))
}

/// Local primary uses the Docker socket. Remote servers use their agent session.
/// Peer primary nodes manage their own local Docker daemon via cluster reconciliation.
pub async fn driver_for(
    state: &AppState,
    server_id: Uuid,
) -> Result<Arc<dyn NodeDriver>, ApiError> {
    let kind = server_kind(state, server_id).await?;
    if is_primary_kind(&kind) {
        if is_self_server(state, server_id).await? {
            return Ok(state.local_driver.clone());
        }
        return Err(conflict(
            "peer_primary_node",
            "this server is a peer primary node; direct Docker actions run on that primary node or via active-active service replication",
        ));
    }
    state.agents.driver(server_id).ok_or_else(|| {
        conflict(
            "remote_unavailable",
            "the agent for this server is not connected",
        )
    })
}
