//! Internal endpoints for multi-file Lean 4 Lake whole-task merges:
//! - `GET  /internal/multi-merge/tasks`
//! - `GET  /internal/multi-merge/tasks/{task_id}/export` (streaming NDJSON, O(1) RAM)
//! - `POST /internal/multi-merge/tasks/{task_id}/settle` (HMAC-SHA256 verified receipt)

use std::pin::Pin;
use std::task::{Context, Poll};

use axum::body::{to_bytes, Body, Bytes, HttpBody};
use axum::extract::{Path, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use http_body::Frame;
use http_body_util::combinators::UnsyncBoxBody;
use pm_domain::{DomainError, MultiMergeExportFrame, SignedMultiMergeReceipt};
use pm_service::verifier::MultiMergeService;
use serde_json::json;
use tokio::sync::mpsc;

use crate::error::ApiError;
use crate::extract::{parse_pairs, query_value};
use crate::routes::json_response;
use crate::AppState;

const SETTLE_JSON_LIMIT: usize = 256 * 1024;

fn authorize_multi_merge<'a>(
    state: &'a AppState,
    request: &Request,
) -> Result<&'a MultiMergeService, Response> {
    let Some(svc) = state.multi_merge() else {
        return Err(crate::route_not_taken_over());
    };
    let Some(token) = crate::bearer_token(request.headers()) else {
        return Err(ApiError::unauthorized("missing_bearer_token").into_response());
    };
    if !pm_service::account::constant_time_eq(svc.auth_token(), token) {
        return Err(ApiError::unauthorized("invalid_multi_merge_token").into_response());
    }
    Ok(svc)
}

/// `GET /internal/multi-merge/tasks` — list terminal `multi_file` Lean tasks
/// ready for whole-task Lake compilation and kernel audit.
pub async fn list_tasks(State(state): State<AppState>, request: Request) -> Response {
    let svc = match authorize_multi_merge(&state, &request) {
        Ok(svc) => svc,
        Err(resp) => return resp,
    };
    match svc.list_pending_tasks().await {
        Ok(tasks) => json_response(&json!({ "tasks": tasks })),
        Err(err) => ApiError::from(err).into_response(),
    }
}

struct NdjsonExportBody {
    rx: mpsc::Receiver<Result<MultiMergeExportFrame, DomainError>>,
}

impl HttpBody for NdjsonExportBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match self.rx.poll_recv(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Ready(Some(Ok(frame))) => match serde_json::to_vec(&frame) {
                Ok(mut bytes) => {
                    bytes.push(b'\n');
                    Poll::Ready(Some(Ok(Frame::data(Bytes::from(bytes)))))
                }
                Err(err) => Poll::Ready(Some(Err(std::io::Error::other(err.to_string())))),
            },
            Poll::Ready(Some(Err(err))) => {
                Poll::Ready(Some(Err(std::io::Error::other(err.to_string()))))
            }
        }
    }
}

/// `GET /internal/multi-merge/tasks/{task_id}/export` — O(1)-memory NDJSON stream
/// of the task header and all non-PRUNED proof nodes ordered by `seq`.
pub async fn export_task(
    State(state): State<AppState>,
    Path(task_id): Path<String>,
    request: Request,
) -> Response {
    let svc = match authorize_multi_merge(&state, &request) {
        Ok(svc) => svc,
        Err(resp) => return resp,
    };
    let pairs = match parse_pairs(request.uri()) {
        Ok(p) => p,
        Err(err) => return err.into_response(),
    };
    let expected_version = match query_value(&pairs, "merge_version") {
        None | Some("") => None,
        Some(raw) => match raw.parse::<i32>() {
            Ok(v) if v >= 0 => Some(v),
            _ => return ApiError::bad_request("invalid merge_version").into_response(),
        },
    };
    let rx = match svc.export_task_stream(&task_id, expected_version).await {
        Ok(rx) => rx,
        Err(err) => return ApiError::from(err).into_response(),
    };
    let body = Body::new(UnsyncBoxBody::new(NdjsonExportBody { rx }));
    let mut response = Response::new(body);
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/x-ndjson; charset=utf-8"),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// `POST /internal/multi-merge/tasks/{task_id}/settle` — verify HMAC-SHA256
/// receipt + recompute streaming manifest digest + settle task status atomically.
pub async fn settle_task(
    State(state): State<AppState>,
    Path(task_id): Path<String>,
    request: Request,
) -> Response {
    let svc = match authorize_multi_merge(&state, &request) {
        Ok(svc) => svc.clone(),
        Err(resp) => return resp,
    };
    let raw = match to_bytes(request.into_body(), SETTLE_JSON_LIMIT).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return ApiError::bad_request("request body too large or unreadable").into_response();
        }
    };
    let signed: SignedMultiMergeReceipt = match serde_json::from_slice(&raw) {
        Ok(v) => v,
        Err(err) => {
            return ApiError::bad_request(format!("invalid multi-merge receipt JSON: {err}"))
                .into_response();
        }
    };
    match svc.settle_task(&task_id, signed).await {
        Ok(res) => json_response(&json!(res)),
        Err(err) => ApiError::from(err).into_response(),
    }
}
