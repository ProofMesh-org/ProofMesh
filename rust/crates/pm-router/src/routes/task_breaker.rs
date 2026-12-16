//! #726: Goldbach task-breaker read route —
//! - `GET /api/goldbach/task-breaker` (breaker snapshot + paused population,
//!   any authenticated role)
//!
//! Read-only mirror of the sync-health convention: the breaker snapshot is
//! written by the background loop and stored under the `task_breaker_snapshot`
//! runtime setting; the paused population is computed live. This route only
//! reads state and never re-evaluates or mutates anything.
use axum::extract::{Request, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};

use pm_service::auth::ReadRoute;

use crate::error::ApiError;
use crate::extract::{credentials, now_seconds};
use crate::routes::json_response;
use crate::traffic::Query;
use crate::AppState;

/// `GET /api/goldbach/task-breaker` — the breaker snapshot and paused population.
pub async fn snapshot(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    let auth = match authorize_task_breaker(&state, request.headers(), now).await {
        Ok(auth) => auth,
        Err(error) => return error.into_response(),
    };
    match state.service().task_breaker(&auth).await {
        Ok(payload) => state.traffic.apply(
            request.method(),
            &auth,
            Query::TASK_BREAKER,
            json_response(&payload),
        ),
        Err(error) => ApiError::from(error).into_response(),
    }
}

/// Shared read authorization for the task-breaker route. Takes the header map
/// instead of the whole request: `Request<Body>` is `Send` but not `Sync`, so
/// holding `&Request` across an await would make the handler future non-Send.
async fn authorize_task_breaker(
    state: &AppState,
    headers: &HeaderMap,
    now: f64,
) -> Result<pm_service::auth::AuthContext, ApiError> {
    let credential = credentials(headers);
    state
        .service()
        .authorize(credential, ReadRoute::TaskBreaker, now)
        .await
        .map_err(ApiError::from)
}
