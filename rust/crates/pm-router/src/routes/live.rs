//! Live dashboard, model catalogue and broadcast feeds.

use axum::extract::{Request, State};
use axum::response::{IntoResponse, Response};
use pm_service::auth::ReadRoute;
use pm_service::live::LiveSnapshot;

use crate::error::ApiError;
use crate::extract::{credentials, now_seconds, parse_pairs, query_value};
use crate::routes::{conditional_response, json_response};
use crate::AppState;

/// `GET /api/cluster/live?public=1`
pub async fn cluster_live(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    let pairs = match parse_pairs(request.uri()) {
        Ok(pairs) => pairs,
        Err(error) => return error.into_response(),
    };
    let public = query_value(&pairs, "public") != Some("0");
    let credential = credentials(request.headers());
    let route = if public {
        ReadRoute::PublicLive
    } else {
        ReadRoute::PrivateLive
    };
    let auth = match state.service().authorize(credential, route, now).await {
        Ok(auth) => auth,
        Err(error) => return ApiError::from(error).into_response(),
    };
    match state
        .service()
        .cluster_live(
            &auth,
            now,
            public,
            state.host_started_at(),
            state.online_window_seconds(),
        )
        .await
    {
        Ok(snapshot) => snapshot_response(&snapshot, request.headers()),
        Err(error) => ApiError::from(error).into_response(),
    }
}

/// `GET /api/models/tiers`
pub async fn models_tiers(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    let pairs = match parse_pairs(request.uri()) {
        Ok(pairs) => pairs,
        Err(error) => return error.into_response(),
    };
    let model_id = query_value(&pairs, "model_id").filter(|value| !value.is_empty());
    let credential = credentials(request.headers());
    let auth = match state
        .service()
        .authorize(credential, ReadRoute::ModelTiers, now)
        .await
    {
        Ok(auth) => auth,
        Err(error) => return ApiError::from(error).into_response(),
    };
    match state.service().model_tiers(&auth, model_id) {
        Ok(payload) => json_response(&payload),
        Err(error) => ApiError::from(error).into_response(),
    }
}

/// `GET /api/site-notices`
pub async fn site_notices(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    let pairs = match parse_pairs(request.uri()) {
        Ok(pairs) => pairs,
        Err(error) => return error.into_response(),
    };
    let unread = query_value(&pairs, "unread");
    let after_id = query_value(&pairs, "after_id");
    let credential = credentials(request.headers());
    let auth = match state
        .service()
        .authorize(credential, ReadRoute::SiteNotices, now)
        .await
    {
        Ok(auth) => auth,
        Err(error) => return ApiError::from(error).into_response(),
    };
    match state
        .service()
        .site_notices(&auth, now, after_id, unread)
        .await
    {
        Ok(payload) => json_response(&payload),
        Err(error) => ApiError::from(error).into_response(),
    }
}

fn snapshot_response(snapshot: &LiveSnapshot, headers: &axum::http::HeaderMap) -> Response {
    conditional_response(&snapshot.payload, &snapshot.etag, headers)
}
