//! `GET /api/runtime` — public metadata with a validator.

use axum::extract::{Request, State};
use axum::response::{IntoResponse, Response};
use pm_domain::RuntimeInfo;
use serde_json::{json, Value};

use crate::error::ApiError;
use crate::extract::weak_etag;
use crate::routes::{conditional_response, endpoint_directory};
use crate::{AppState, RuntimeFlags};

/// Builds the `GET /api/runtime` payload with every field the Python Host
/// exposes, so a takeover does not drop keys the web client reads.
pub fn runtime_payload(runtime: RuntimeInfo, flags: RuntimeFlags) -> Value {
    json!({
        "service": runtime.service,
        "version": runtime.version,
        "api_mode": runtime.api_mode,
        "database_backend": runtime.database_backend,
        "backend": runtime.backend,
        "verifier_mode": runtime.verifier_mode,
        "metacognition": flags.metacognition,
        "public_dashboard": runtime.public_dashboard,
        "auth_required": runtime.auth_required,
        "github_login": runtime.github_login,
        "client_artifacts_hosted": flags.client_artifacts_hosted,
        "endpoints": endpoint_directory(),
    })
}

pub async fn handler(State(state): State<AppState>, request: Request) -> Response {
    let runtime = match state.service().runtime() {
        Ok(runtime) => runtime,
        Err(error) => return ApiError::from(error).into_response(),
    };
    let payload = runtime_payload(runtime, *state.runtime_flags());
    let body = match serde_json::to_vec(&payload) {
        Ok(body) => body,
        Err(error) => {
            return ApiError::internal("serialize_payload")
                .with_message(error.to_string())
                .into_response()
        }
    };
    conditional_response(&payload, &weak_etag(&body), request.headers())
}
