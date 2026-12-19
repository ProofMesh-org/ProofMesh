//! `GET /api/research/projects` — read-only, server-controlled #725 project
//! catalogue (1B). Authorization reuses the task read policy; the response
//! contains no claimable count and is safe to cache-bypass on every view.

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
    if let Err(error) = state
        .service()
        .authorize(credential, ReadRoute::Tasks, now)
        .await
    {
        return ApiError::from(error).into_response();
    }
    json_response(&state.research_projects().public_view())
}
