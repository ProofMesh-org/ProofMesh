//! `GET /api/health`.
//!
//! Mirrors the Python Host: anonymous readers get a `401` even when the public
//! dashboard is enabled, because the health payload carries member roles.

use axum::extract::{Request, State};
use axum::response::{IntoResponse, Response};
use pm_service::auth::ReadRoute;

use crate::error::ApiError;
use crate::extract::{credentials, now_seconds};
use crate::routes::json_response;
use crate::AppState;

pub async fn handler(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    let credential = credentials(request.headers());
    let auth = match state
        .service()
        .authorize(credential, ReadRoute::Health, now)
        .await
    {
        Ok(auth) => auth,
        Err(error) => return ApiError::from(error).into_response(),
    };
    match state.service().health(&auth).await {
        Ok(payload) => json_response(&payload),
        Err(error) => ApiError::from(error).into_response(),
    }
}
