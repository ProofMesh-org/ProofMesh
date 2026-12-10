//! Health and runtime metadata read routes.

use axum::{http::StatusCode, response::Response};
use pm_domain::DomainError;
use pm_service::auth::AuthContext;
use serde_json::Value;

use crate::{extract::ensure_only, middleware::json_response, ApiError, AppState};

pub(super) async fn health(
    state: &AppState,
    auth: &AuthContext,
    params: &[(String, Vec<String>)],
) -> Result<Response, ApiError> {
    ensure_only(params, &[])?;
    let body = state.service.health_for(auth).await?;
    Ok(json_response(StatusCode::OK, body))
}

pub(super) fn runtime(
    state: &AppState,
    params: &[(String, Vec<String>)],
) -> Result<Response, ApiError> {
    ensure_only(params, &[])?;
    let runtime = state.service.runtime()?;
    let body: Value =
        serde_json::to_value(runtime).map_err(|error| DomainError::Internal(error.to_string()))?;
    Ok(json_response(StatusCode::OK, body))
}
