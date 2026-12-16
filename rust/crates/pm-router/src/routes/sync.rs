//! #726: Goldbach sync-health read route —
//! - `GET /api/goldbach/sync-health` (discovery snapshot, any authenticated role)
//!
//! Read-only mirror of the patrol digest convention: the snapshot is written
//! by the background discovery loop and stored under the `goldbach_sync_health`
//! runtime setting; this route only reads it back and never contacts the
//! upstream or mutates state.
use axum::extract::{Request, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};

use pm_service::auth::ReadRoute;

use crate::error::ApiError;
use crate::extract::{credentials, now_seconds};
use crate::routes::json_response;
use crate::traffic::Query;
use crate::AppState;

/// `GET /api/goldbach/sync-health` — the discovery health snapshot.
pub async fn health(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    let auth = match authorize_sync_health(&state, request.headers(), now).await {
        Ok(auth) => auth,
        Err(error) => return error.into_response(),
    };
    match state.service().sync_health(&auth).await {
        Ok(payload) => state.traffic.apply(
            request.method(),
            &auth,
            Query::SYNC_HEALTH,
            json_response(&payload),
        ),
        Err(error) => ApiError::from(error).into_response(),
    }
}

/// Shared read authorization for the sync-health route. Takes the header map
/// instead of the whole request: `Request<Body>` is `Send` but not `Sync`, so
/// holding `&Request` across an await would make the handler future non-Send.
async fn authorize_sync_health(
    state: &AppState,
    headers: &HeaderMap,
    now: f64,
) -> Result<pm_service::auth::AuthContext, ApiError> {
    let credential = credentials(headers);
    state
        .service()
        .authorize(credential, ReadRoute::SyncHealth, now)
        .await
        .map_err(ApiError::from)
}
