//! #726: Goldbach reflux congestion read route —
//! - `GET /api/goldbach/reflux-congestion` (takeover list, any authenticated role)
//!
//! Read-only mirror of the sync-health convention: the snapshot is written by
//! the background congestion loop and stored under the `reflux_congestion_snapshot`
//! runtime setting; this route only reads it back and never re-evaluates or
//! mutates state.
use axum::extract::{Request, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};

use pm_service::auth::ReadRoute;

use crate::error::ApiError;
use crate::extract::{credentials, now_seconds};
use crate::routes::json_response;
use crate::traffic::Query;
use crate::AppState;

/// `GET /api/goldbach/reflux-congestion` — the congestion takeover list.
pub async fn congestion(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    let auth = match authorize_reflux_congestion(&state, request.headers(), now).await {
        Ok(auth) => auth,
        Err(error) => return error.into_response(),
    };
    match state.service().reflux_congestion(&auth).await {
        Ok(payload) => state.traffic.apply(
            request.method(),
            &auth,
            Query::REFLUX_CONGESTION,
            json_response(&payload),
        ),
        Err(error) => ApiError::from(error).into_response(),
    }
}

/// Shared read authorization for the reflux-congestion route. Takes the header
/// map instead of the whole request: `Request<Body>` is `Send` but not `Sync`,
/// so holding `&Request` across an await would make the handler future non-Send.
async fn authorize_reflux_congestion(
    state: &AppState,
    headers: &HeaderMap,
    now: f64,
) -> Result<pm_service::auth::AuthContext, ApiError> {
    let credential = credentials(headers);
    state
        .service()
        .authorize(credential, ReadRoute::RefluxCongestion, now)
        .await
        .map_err(ApiError::from)
}
