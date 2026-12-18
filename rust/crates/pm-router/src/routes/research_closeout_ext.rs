//! #725 B-batch E1 (#826, #833 §2.7): HTTP handlers for the extended closeout
//! ledger routes (all mounted under `RouteGroup::ResearchCloseout`).
//!
//! Every `POST` handler enforces `same_origin` and `application/json`; every
//! `GET` handler runs through `state.traffic.apply`.

use axum::extract::{Request, State};
use axum::response::{IntoResponse, Response};
use pm_domain::research_closeout_ext::{
    AcceptAuxTaskInput, AckInboxInput, AssignReviewerInput, CancelAuxTaskInput, ClaimAuxTaskInput,
    CreateAuxTaskInput, EscalateInboxInput, HandoffAuxTaskInput, IngestInboxInput,
    IssueContributionReceiptInput, ReleaseReviewerInput, RenewAuxTaskInput,
    ReverseContributionReceiptInput, SubmitAuxTaskInput, SubscriptionInput,
};
use pm_domain::research_reuse::ReactivationSuggestion;
use pm_service::auth::AuthContext;
use serde::de::DeserializeOwned;

use crate::error::ApiError;
use crate::extract::{now_seconds, parse_pairs, query_value};
use crate::routes::json_response;
use crate::routes::research_closeout::{
    authorize, bounded_query, parse_optional_i64, read_json, require_json_content_type,
};
use crate::traffic::Query;
use crate::AppState;

async fn parse_post<T: DeserializeOwned>(
    state: &AppState,
    request: Request,
    label: &str,
) -> Result<(AuthContext, f64, T), Response> {
    let now = now_seconds();
    let auth = authorize(state, request.headers(), now)
        .await
        .map_err(IntoResponse::into_response)?;
    super::github::same_origin(state, &request).map_err(IntoResponse::into_response)?;
    require_json_content_type(request.headers()).map_err(IntoResponse::into_response)?;
    let bytes = read_json(request.into_body())
        .await
        .map_err(IntoResponse::into_response)?;
    let input: T = serde_json::from_slice(&bytes)
        .map_err(|_| ApiError::bad_request(format!("invalid {label} body")).into_response())?;
    Ok((auth, now, input))
}

fn svc(
    state: &AppState,
) -> Result<&pm_service::research_closeout::ResearchCloseoutService, Response> {
    state
        .service()
        .research_closeout_service()
        .map_err(|e| ApiError::from(e).into_response())
}

fn reply(res: Result<serde_json::Value, pm_domain::DomainError>) -> Response {
    match res {
        Ok(payload) => json_response(&payload),
        Err(error) => ApiError::from(error).into_response(),
    }
}

fn reply_get(
    state: &AppState,
    method: &axum::http::Method,
    auth: &AuthContext,
    res: Result<serde_json::Value, pm_domain::DomainError>,
) -> Response {
    match res {
        Ok(payload) => state.traffic.apply(
            method,
            auth,
            Query::RESEARCH_CLOSEOUT_READ,
            json_response(&payload),
        ),
        Err(error) => ApiError::from(error).into_response(),
    }
}

pub async fn assign_reviewer(State(state): State<AppState>, request: Request) -> Response {
    let (auth, now, input): (_, _, AssignReviewerInput) =
        match parse_post(&state, request, "assign-reviewer").await {
            Ok(v) => v,
            Err(r) => return r,
        };
    let service = match svc(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    reply(service.assign_reviewer(&auth, &input, now).await)
}

pub async fn release_reviewer(State(state): State<AppState>, request: Request) -> Response {
    let (auth, now, input): (_, _, ReleaseReviewerInput) =
        match parse_post(&state, request, "release-reviewer").await {
            Ok(v) => v,
            Err(r) => return r,
        };
    let service = match svc(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    reply(service.release_reviewer(&auth, &input, now).await)
}

pub async fn list_review_queue(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    let auth = match authorize(&state, request.headers(), now).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let pairs = match parse_pairs(request.uri()) {
        Ok(p) => p,
        Err(e) => return e.into_response(),
    };
    if let Err(e) = bounded_query(&pairs, &["reviewer_member", "limit"]) {
        return e.into_response();
    }
    let limit = match parse_optional_i64(&pairs, "limit") {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };
    let service = match svc(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let res = service
        .list_review_queue(&auth, query_value(&pairs, "reviewer_member"), limit)
        .await;
    reply_get(&state, request.method(), &auth, res)
}

pub async fn issue_receipt(State(state): State<AppState>, request: Request) -> Response {
    let (auth, now, input): (_, _, IssueContributionReceiptInput) =
        match parse_post(&state, request, "contribution-receipt").await {
            Ok(v) => v,
            Err(r) => return r,
        };
    let service = match svc(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    reply(service.issue_contribution_receipt(&auth, &input, now).await)
}

pub async fn reverse_receipt(State(state): State<AppState>, request: Request) -> Response {
    let (auth, now, input): (_, _, ReverseContributionReceiptInput) =
        match parse_post(&state, request, "reverse-receipt").await {
            Ok(v) => v,
            Err(r) => return r,
        };
    let service = match svc(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    reply(
        service
            .reverse_contribution_receipt(&auth, &input, now)
            .await,
    )
}

pub async fn list_receipts(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    let auth = match authorize(&state, request.headers(), now).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let pairs = match parse_pairs(request.uri()) {
        Ok(p) => p,
        Err(e) => return e.into_response(),
    };
    if let Err(e) = bounded_query(
        &pairs,
        &["project_id", "task_id", "after_receipt_id", "limit"],
    ) {
        return e.into_response();
    }
    let limit = match parse_optional_i64(&pairs, "limit") {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };
    let service = match svc(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let res = service
        .list_contribution_receipts(
            &auth,
            query_value(&pairs, "project_id").unwrap_or_default(),
            query_value(&pairs, "task_id").unwrap_or_default(),
            query_value(&pairs, "after_receipt_id"),
            limit,
        )
        .await;
    reply_get(&state, request.method(), &auth, res)
}

pub async fn create_aux(State(state): State<AppState>, request: Request) -> Response {
    let (auth, now, input): (_, _, CreateAuxTaskInput) =
        match parse_post(&state, request, "create-aux").await {
            Ok(v) => v,
            Err(r) => return r,
        };
    let service = match svc(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    reply(service.create_aux_task(&auth, &input, now).await)
}

pub async fn list_aux(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    let auth = match authorize(&state, request.headers(), now).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let pairs = match parse_pairs(request.uri()) {
        Ok(p) => p,
        Err(e) => return e.into_response(),
    };
    if let Err(e) = bounded_query(&pairs, &["project_id", "task_id", "state", "limit"]) {
        return e.into_response();
    }
    let limit = match parse_optional_i64(&pairs, "limit") {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };
    let service = match svc(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let res = service
        .list_aux_tasks(
            &auth,
            query_value(&pairs, "project_id").unwrap_or_default(),
            query_value(&pairs, "task_id").unwrap_or_default(),
            query_value(&pairs, "state"),
            limit,
        )
        .await;
    reply_get(&state, request.method(), &auth, res)
}

pub async fn claim_aux(State(state): State<AppState>, request: Request) -> Response {
    let (auth, now, input): (_, _, ClaimAuxTaskInput) =
        match parse_post(&state, request, "claim-aux").await {
            Ok(v) => v,
            Err(r) => return r,
        };
    let service = match svc(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    reply(service.claim_aux_task(&auth, &input, now).await)
}

pub async fn renew_aux(State(state): State<AppState>, request: Request) -> Response {
    let (auth, now, input): (_, _, RenewAuxTaskInput) =
        match parse_post(&state, request, "renew-aux").await {
            Ok(v) => v,
            Err(r) => return r,
        };
    let service = match svc(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    reply(service.renew_aux_task(&auth, &input, now).await)
}

pub async fn handoff_aux(State(state): State<AppState>, request: Request) -> Response {
    let (auth, now, input): (_, _, HandoffAuxTaskInput) =
        match parse_post(&state, request, "handoff-aux").await {
            Ok(v) => v,
            Err(r) => return r,
        };
    let service = match svc(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    reply(service.handoff_aux_task(&auth, &input, now).await)
}

pub async fn submit_aux(State(state): State<AppState>, request: Request) -> Response {
    let (auth, now, input): (_, _, SubmitAuxTaskInput) =
        match parse_post(&state, request, "submit-aux").await {
            Ok(v) => v,
            Err(r) => return r,
        };
    let service = match svc(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    reply(service.submit_aux_task(&auth, &input, now).await)
}

pub async fn cancel_aux(State(state): State<AppState>, request: Request) -> Response {
    let (auth, now, input): (_, _, CancelAuxTaskInput) =
        match parse_post(&state, request, "cancel-aux").await {
            Ok(v) => v,
            Err(r) => return r,
        };
    let service = match svc(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    reply(service.cancel_aux_task(&auth, &input, now).await)
}

pub async fn accept_aux(State(state): State<AppState>, request: Request) -> Response {
    let (auth, now, input): (_, _, AcceptAuxTaskInput) =
        match parse_post(&state, request, "accept-aux").await {
            Ok(v) => v,
            Err(r) => return r,
        };
    let service = match svc(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    reply(service.accept_aux_task(&auth, &input, now).await)
}

pub async fn subscribe(State(state): State<AppState>, request: Request) -> Response {
    let (auth, now, input): (_, _, SubscriptionInput) =
        match parse_post(&state, request, "subscription").await {
            Ok(v) => v,
            Err(r) => return r,
        };
    let service = match svc(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    reply(service.subscribe_project(&auth, &input, now).await)
}

pub async fn unsubscribe(State(state): State<AppState>, request: Request) -> Response {
    let (auth, _now, input): (_, _, SubscriptionInput) =
        match parse_post(&state, request, "unsubscribe").await {
            Ok(v) => v,
            Err(r) => return r,
        };
    let service = match svc(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    reply(service.unsubscribe_project(&auth, &input).await)
}

pub async fn list_subscriptions(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    let auth = match authorize(&state, request.headers(), now).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let service = match svc(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    reply_get(
        &state,
        request.method(),
        &auth,
        service.list_subscriptions(&auth).await,
    )
}

pub async fn ingest_inbox(State(state): State<AppState>, request: Request) -> Response {
    let (auth, now, input): (_, _, IngestInboxInput) =
        match parse_post(&state, request, "inbox-ingest").await {
            Ok(v) => v,
            Err(r) => return r,
        };
    let service = match svc(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    reply(service.ingest_inbox(&auth, &input, now).await)
}

pub async fn list_inbox(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    let auth = match authorize(&state, request.headers(), now).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let pairs = match parse_pairs(request.uri()) {
        Ok(p) => p,
        Err(e) => return e.into_response(),
    };
    if let Err(e) = bounded_query(&pairs, &["instance_id", "after_inbox_id", "limit"]) {
        return e.into_response();
    }
    let after = match parse_optional_i64(&pairs, "after_inbox_id") {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };
    let limit = match parse_optional_i64(&pairs, "limit") {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };
    let service = match svc(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let res = service
        .list_inbox(
            &auth,
            query_value(&pairs, "instance_id").unwrap_or_default(),
            after,
            limit,
        )
        .await;
    reply_get(&state, request.method(), &auth, res)
}

pub async fn ack_inbox(State(state): State<AppState>, request: Request) -> Response {
    let (auth, now, input): (_, _, AckInboxInput) =
        match parse_post(&state, request, "inbox-ack").await {
            Ok(v) => v,
            Err(r) => return r,
        };
    let service = match svc(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    reply(service.ack_inbox(&auth, &input, now).await)
}

pub async fn escalate_inbox(State(state): State<AppState>, request: Request) -> Response {
    let (auth, now, input): (_, _, EscalateInboxInput) =
        match parse_post(&state, request, "inbox-escalate").await {
            Ok(v) => v,
            Err(r) => return r,
        };
    let service = match svc(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    reply(service.escalate_inbox(&auth, &input, now).await)
}

pub async fn upsert_reactivation(State(state): State<AppState>, request: Request) -> Response {
    let (auth, now, input): (_, _, ReactivationSuggestion) =
        match parse_post(&state, request, "reactivation").await {
            Ok(v) => v,
            Err(r) => return r,
        };
    let service = match svc(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    reply(service.upsert_reactivation(&auth, &input, now).await)
}

pub async fn list_reactivations(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    let auth = match authorize(&state, request.headers(), now).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let pairs = match parse_pairs(request.uri()) {
        Ok(p) => p,
        Err(e) => return e.into_response(),
    };
    if let Err(e) = bounded_query(
        &pairs,
        &["project_id", "task_id", "target_version", "limit"],
    ) {
        return e.into_response();
    }
    let tv = match parse_optional_i64(&pairs, "target_version") {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };
    let limit = match parse_optional_i64(&pairs, "limit") {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };
    let service = match svc(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let res = service
        .list_reactivations(
            &auth,
            query_value(&pairs, "project_id").unwrap_or_default(),
            query_value(&pairs, "task_id").unwrap_or_default(),
            tv,
            limit,
        )
        .await;
    reply_get(&state, request.method(), &auth, res)
}

pub async fn summary(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    let auth = match authorize(&state, request.headers(), now).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let pairs = match parse_pairs(request.uri()) {
        Ok(p) => p,
        Err(e) => return e.into_response(),
    };
    if let Err(e) = bounded_query(&pairs, &["project_id"]) {
        return e.into_response();
    }
    let service = match svc(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let res = service
        .cross_task_summary(&auth, query_value(&pairs, "project_id"))
        .await;
    reply_get(&state, request.method(), &auth, res)
}
