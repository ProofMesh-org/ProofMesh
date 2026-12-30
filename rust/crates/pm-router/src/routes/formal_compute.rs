//! Direct PMEV callbacks only. The ordinary member PAT is a separate credential
//! and is never accepted as the coordinator's bearer token.

use super::{account::read_json_body, json_response};
use crate::extract::{bearer_token, direct_loopback};
use crate::{ApiError, AppState};
use axum::extract::{Request, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use pm_service::formal_compute::FormalComputeApi;
use serde_json::json;

const LIMIT: usize = 4096;
const WORKER_TOKEN: &str = "x-pmev-worker-token";

fn authorize<'a>(
    state: &'a AppState,
    request: &Request,
) -> Result<&'a dyn FormalComputeApi, ApiError> {
    let (Some(service), Some(expected)) = (
        state.formal_compute.as_deref(),
        state.verifier_quarantine_token(),
    ) else {
        return Err(ApiError::not_found("route_not_taken_over"));
    };
    let headers = request.headers();
    if !direct_loopback(request.extensions(), headers) {
        return Err(ApiError::forbidden("direct_loopback_required"));
    }
    if headers.get_all(header::AUTHORIZATION).iter().count() != 1
        || !bearer_token(headers)
            .is_some_and(|token| pm_service::account::constant_time_eq(expected, token))
    {
        return Err(ApiError::unauthorized("invalid_callback_token"));
    }
    Ok(service)
}

pub async fn permit(State(state): State<AppState>, mut request: Request) -> Response {
    let service = match authorize(&state, &request) {
        Ok(service) => service,
        Err(error) => return error.into_response(),
    };
    if request.headers().get_all(WORKER_TOKEN).iter().count() != 1 {
        return ApiError::unauthorized("invalid_worker_token").into_response();
    }
    let pat = request.headers_mut().remove(WORKER_TOKEN);
    let Some(pat) = pat.as_ref().and_then(|h| h.to_str().ok()) else {
        return ApiError::unauthorized("invalid_worker_token").into_response();
    };
    let body = match read_json_body(request, LIMIT).await {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    match service.permit(pat, body).await {
        Ok(permit) => json_response(&json!(permit)),
        Err(error) => ApiError::from(error).into_response(),
    }
}

pub async fn decide(State(state): State<AppState>, request: Request) -> Response {
    let service = match authorize(&state, &request) {
        Ok(service) => service,
        Err(error) => return error.into_response(),
    };
    if request.headers().contains_key(WORKER_TOKEN) {
        return ApiError::bad_request("unexpected_worker_token").into_response();
    }
    let body = match read_json_body(request, LIMIT).await {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    match service.decide(body).await {
        Ok(decision) => json_response(&json!(decision)),
        Err(error) => ApiError::from(error).into_response(),
    }
}
