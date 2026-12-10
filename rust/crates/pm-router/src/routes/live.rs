//! Cluster, model-tier and public site-notice read routes.

use axum::{
    http::{HeaderMap, StatusCode},
    response::Response,
};
use pm_domain::DomainError;
use pm_service::auth::AuthContext;

use crate::{
    extract::{ensure_only, one},
    middleware::{json_response, snapshot_response},
    ApiError, AppState,
};

pub(super) async fn cluster_live(
    state: &AppState,
    auth: &AuthContext,
    params: &[(String, Vec<String>)],
    now: f64,
    headers: &HeaderMap,
) -> Result<Response, ApiError> {
    ensure_only(params, &["public"])?;
    match one(params, "public")?.unwrap_or("1") {
        "0" | "1" => (),
        _ => return Err(DomainError::BadRequest("public must be 0 or 1".into()).into()),
    };
    // The query flag only decides whether an anonymous reader may enter; the
    // projection is public only for anonymous readers (verifier-only readers are
    // public by policy inside the service).
    let public = !auth.authenticated();
    let snapshot = state
        .service
        .cluster_live(
            auth,
            now,
            public,
            state.options.host_started_at,
            state.options.online_window_seconds,
        )
        .await?;
    Ok(snapshot_response(snapshot.payload, snapshot.etag, headers))
}

pub(super) fn model_tiers(
    state: &AppState,
    auth: &AuthContext,
    params: &[(String, Vec<String>)],
) -> Result<Response, ApiError> {
    ensure_only(params, &["model_id"])?;
    let body = state
        .service
        .model_tiers_for(auth, one(params, "model_id")?)?;
    Ok(json_response(StatusCode::OK, body))
}

pub(super) async fn site_notices(
    state: &AppState,
    auth: &AuthContext,
    params: &[(String, Vec<String>)],
    now: f64,
) -> Result<Response, ApiError> {
    ensure_only(params, &["after_id", "unread"])?;
    let after_id = one(params, "after_id")?;
    if after_id.is_some_and(|value| value.parse::<i64>().is_err()) {
        return Err(DomainError::BadRequest("invalid cursor".into()).into());
    }
    let unread = one(params, "unread")?;
    if unread.is_some_and(|value| !matches!(value, "0" | "1")) {
        return Err(DomainError::BadRequest("unread must be 0 or 1".into()).into());
    }
    let body = state
        .service
        .site_notices(auth, now, after_id, unread)
        .await?;
    Ok(json_response(StatusCode::OK, body))
}
