//! Phase 4 HTTP route handlers for invites, Prover instances (`/api/me/agents/*`),
//! and admin control endpoints (`/api/admin/invites*`, `/api/admin/tokens*`,
//! `/api/admin/notices*`, `/api/admin/maintenance`).
//!
//! Strictly free of storage drivers and HTTP clients; delegates exclusively through
//! [`crate::AccountControlService`] and [`crate::ReadService`].

use axum::body::to_bytes;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, Method};
use axum::response::{IntoResponse, Response};
use pm_domain::{CreateInviteInput, ProverConfigureCommand, PublishNoticeInput, RedeemInviteInput};
use pm_service::auth::{AuthContext, ReadRoute};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::error::ApiError;
use crate::extract::{bearer_token, credentials, now_seconds, parse_pairs, query_value};
use crate::routes::json_response;
use crate::AppState;

const MAX_JSON_BODY_BYTES: usize = 64 * 1024;

async fn read_json_body<T: for<'de> Deserialize<'de>>(request: Request) -> Result<T, ApiError> {
    let bytes = to_bytes(request.into_body(), MAX_JSON_BODY_BYTES)
        .await
        .map_err(|e| {
            ApiError::payload_too_large("payload_too_large").with_message(e.to_string())
        })?;
    serde_json::from_slice(&bytes)
        .map_err(|e| ApiError::bad_request("invalid_json").with_message(e.to_string()))
}

async fn authorize_member(
    state: &AppState,
    headers: &HeaderMap,
    now: f64,
) -> Result<AuthContext, ApiError> {
    let creds = credentials(headers);
    let auth = state
        .service()
        .authorize(creds, ReadRoute::Tasks, now)
        .await
        .map_err(ApiError::from)?;
    if !auth.authenticated() || auth.member_id.is_none() {
        return Err(ApiError::unauthorized("authentication_required"));
    }
    Ok(auth)
}

async fn authorize_admin(
    state: &AppState,
    headers: &HeaderMap,
    now: f64,
) -> Result<AuthContext, ApiError> {
    let creds = credentials(headers);
    let auth = state
        .service()
        .authorize(creds, ReadRoute::Tasks, now)
        .await
        .map_err(ApiError::from)?;
    if !auth.authenticated() {
        return Err(ApiError::unauthorized("authentication_required"));
    }
    if auth.primary_role.as_deref() != Some("admin") && !auth.roles.contains("admin") {
        return Err(ApiError::forbidden("admin role required"));
    }
    Ok(auth)
}

fn ok_json<T: serde::Serialize>(value: &T) -> Response {
    match serde_json::to_value(value) {
        Ok(v) => json_response(&v),
        Err(e) => ApiError::internal("serialize_payload")
            .with_message(e.to_string())
            .into_response(),
    }
}

// ---------------------------------------------------------------------------
// POST /api/invites/redeem
// ---------------------------------------------------------------------------

pub async fn redeem_invite(State(state): State<AppState>, request: Request) -> Response {
    if request.method() != Method::POST {
        return crate::fallback::proxy(State(state), request).await;
    }
    let input: RedeemInviteInput = match read_json_body(request).await {
        Ok(v) => v,
        Err(err) => return err.into_response(),
    };
    match state
        .account_service()
        .redeem_invite(input, now_seconds())
        .await
    {
        Ok(token) => ok_json(&token),
        Err(err) => ApiError::from(err).into_response(),
    }
}

// ---------------------------------------------------------------------------
// GET / POST /api/me/agents
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct ProverConfigurePayload {
    count: Option<i32>,
    stop: Option<Vec<i32>>,
}

pub async fn me_agents(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    match *request.method() {
        Method::GET => {
            let auth = match authorize_member(&state, request.headers(), now).await {
                Ok(a) => a,
                Err(err) => return err.into_response(),
            };
            let pairs = match parse_pairs(request.uri()) {
                Ok(p) => p,
                Err(err) => return err.into_response(),
            };
            let activity = query_value(&pairs, "activity")
                .map(|v| matches!(v, "1" | "true" | "yes"))
                .unwrap_or(false);
            match state
                .account_service()
                .prover_snapshot(&auth, activity, now)
                .await
            {
                Ok(snap) => ok_json(&snap),
                Err(err) => ApiError::from(err).into_response(),
            }
        }
        Method::POST => {
            let auth = match authorize_member(&state, request.headers(), now).await {
                Ok(a) => a,
                Err(err) => return err.into_response(),
            };
            let body: ProverConfigurePayload = match read_json_body(request).await {
                Ok(v) => v,
                Err(err) => return err.into_response(),
            };
            let cmd = match (body.count, body.stop) {
                (Some(c), None) => ProverConfigureCommand::Count(c),
                (None, Some(s)) => ProverConfigureCommand::Stop(s),
                _ => {
                    return ApiError::bad_request("expected count or a list of slots to stop")
                        .into_response()
                }
            };
            match state
                .account_service()
                .prover_configure(&auth, cmd, now)
                .await
            {
                Ok(snap) => ok_json(&snap),
                Err(err) => ApiError::from(err).into_response(),
            }
        }
        _ => crate::fallback::proxy(State(state), request).await,
    }
}

#[derive(Deserialize)]
struct AttachPayload {
    slot: i32,
}

pub async fn me_agents_attach(State(state): State<AppState>, request: Request) -> Response {
    if request.method() != Method::POST {
        return crate::fallback::proxy(State(state), request).await;
    }
    let now = now_seconds();
    let auth = match authorize_member(&state, request.headers(), now).await {
        Ok(a) => a,
        Err(err) => return err.into_response(),
    };
    let issuer = bearer_token(request.headers())
        .or_else(|| crate::extract::session_cookie(request.headers()))
        .unwrap_or("")
        .to_string();
    let body: AttachPayload = match read_json_body(request).await {
        Ok(v) => v,
        Err(err) => return err.into_response(),
    };
    match state
        .account_service()
        .prover_attach(&auth, &issuer, body.slot, now)
        .await
    {
        Ok(res) => ok_json(&res),
        Err(err) => ApiError::from(err).into_response(),
    }
}

#[derive(Deserialize)]
struct RevokeAgentPayload {
    agent_id: String,
    access_id: String,
}

pub async fn me_agents_revoke(State(state): State<AppState>, request: Request) -> Response {
    if request.method() != Method::POST {
        return crate::fallback::proxy(State(state), request).await;
    }
    let now = now_seconds();
    let auth = match authorize_member(&state, request.headers(), now).await {
        Ok(a) => a,
        Err(err) => return err.into_response(),
    };
    let body: RevokeAgentPayload = match read_json_body(request).await {
        Ok(v) => v,
        Err(err) => return err.into_response(),
    };
    match state
        .account_service()
        .prover_revoke(&auth, &body.agent_id, &body.access_id, now)
        .await
    {
        Ok(()) => json_response(&json!({"ok": true})),
        Err(err) => ApiError::from(err).into_response(),
    }
}

pub async fn me_agents_heartbeat(State(state): State<AppState>, request: Request) -> Response {
    prover_pulse_handler(state, request, false).await
}

pub async fn me_agents_disconnect(State(state): State<AppState>, request: Request) -> Response {
    prover_pulse_handler(state, request, true).await
}

async fn prover_pulse_handler(state: AppState, request: Request, disconnect: bool) -> Response {
    if request.method() != Method::POST {
        return crate::fallback::proxy(State(state), request).await;
    }
    let Some(token) = bearer_token(request.headers()) else {
        return ApiError::unauthorized("missing_bearer_token").into_response();
    };
    match state
        .account_service()
        .prover_pulse(token, disconnect, now_seconds())
        .await
    {
        Ok(res) => ok_json(&res),
        Err(err) => ApiError::from(err).into_response(),
    }
}

// ---------------------------------------------------------------------------
// Admin control routes (/api/admin/invites*, /api/admin/tokens*, notices, maintenance)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct CreateInvitePayload {
    #[serde(default = "default_prover_role")]
    role: String,
    roles: Option<Vec<String>>,
    #[serde(default = "default_max_uses")]
    max_uses: i32,
    #[serde(default = "default_expires_hours")]
    expires_hours: Option<f64>,
    #[serde(default)]
    note: String,
}

fn default_prover_role() -> String {
    "prover".into()
}
fn default_max_uses() -> i32 {
    1
}
fn default_expires_hours() -> Option<f64> {
    Some(48.0)
}

pub async fn admin_invites(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    match *request.method() {
        Method::GET => {
            let auth = match authorize_admin(&state, request.headers(), now).await {
                Ok(a) => a,
                Err(err) => return err.into_response(),
            };
            match state.account_service().list_invites(&auth, now).await {
                Ok(items) => json_response(&json!({"invites": items})),
                Err(err) => ApiError::from(err).into_response(),
            }
        }
        Method::POST => {
            let auth = match authorize_admin(&state, request.headers(), now).await {
                Ok(a) => a,
                Err(err) => return err.into_response(),
            };
            let body: CreateInvitePayload = match read_json_body(request).await {
                Ok(v) => v,
                Err(err) => return err.into_response(),
            };
            let input = CreateInviteInput {
                role: body.role,
                roles: body.roles,
                max_uses: body.max_uses,
                expires_hours: body.expires_hours,
                note: body.note,
                created_by: auth.member_id.clone(),
            };
            match state
                .account_service()
                .create_invite(&auth, input, now)
                .await
            {
                Ok(created) => ok_json(&created),
                Err(err) => ApiError::from(err).into_response(),
            }
        }
        _ => crate::fallback::proxy(State(state), request).await,
    }
}

pub async fn admin_invite_revoke(
    State(state): State<AppState>,
    Path(invite_id): Path<String>,
    request: Request,
) -> Response {
    if request.method() != Method::POST {
        return crate::fallback::proxy(State(state), request).await;
    }
    let now = now_seconds();
    let auth = match authorize_admin(&state, request.headers(), now).await {
        Ok(a) => a,
        Err(err) => return err.into_response(),
    };
    match state
        .account_service()
        .revoke_invite(&auth, &invite_id, now)
        .await
    {
        Ok(invite) => ok_json(&invite),
        Err(err) => ApiError::from(err).into_response(),
    }
}

pub async fn admin_tokens(State(state): State<AppState>, request: Request) -> Response {
    if request.method() != Method::GET {
        return crate::fallback::proxy(State(state), request).await;
    }
    let now = now_seconds();
    let auth = match authorize_admin(&state, request.headers(), now).await {
        Ok(a) => a,
        Err(err) => return err.into_response(),
    };
    match state.account_service().list_member_tokens(&auth, now).await {
        Ok(tokens) => json_response(&json!({"tokens": tokens})),
        Err(err) => ApiError::from(err).into_response(),
    }
}

pub async fn admin_token_revoke(
    State(state): State<AppState>,
    Path(token_id): Path<String>,
    request: Request,
) -> Response {
    if request.method() != Method::POST {
        return crate::fallback::proxy(State(state), request).await;
    }
    let now = now_seconds();
    let auth = match authorize_admin(&state, request.headers(), now).await {
        Ok(a) => a,
        Err(err) => return err.into_response(),
    };
    match state
        .account_service()
        .revoke_member_token(&auth, &token_id, now)
        .await
    {
        Ok(token) => ok_json(&token),
        Err(err) => ApiError::from(err).into_response(),
    }
}

#[derive(Deserialize)]
struct TrustPayload {
    trusted: bool,
}

pub async fn admin_token_trust(
    State(state): State<AppState>,
    Path(token_id): Path<String>,
    request: Request,
) -> Response {
    if request.method() != Method::POST {
        return crate::fallback::proxy(State(state), request).await;
    }
    let now = now_seconds();
    let auth = match authorize_admin(&state, request.headers(), now).await {
        Ok(a) => a,
        Err(err) => return err.into_response(),
    };
    let body: TrustPayload = match read_json_body(request).await {
        Ok(v) => v,
        Err(err) => return err.into_response(),
    };
    match state
        .account_service()
        .set_member_token_trusted(&auth, &token_id, body.trusted, now)
        .await
    {
        Ok(token) => ok_json(&token),
        Err(err) => ApiError::from(err).into_response(),
    }
}

#[derive(Deserialize)]
struct PublishNoticePayload {
    request_key: String,
    body: String,
    #[serde(default = "default_audience")]
    audience: String,
    #[serde(default = "default_level")]
    level: String,
    #[serde(default)]
    public: bool,
    #[serde(default = "default_action")]
    action: String,
    task_id: Option<String>,
    starts_at: Option<f64>,
    expires_at: Option<f64>,
    deadline: Option<f64>,
}

fn default_audience() -> String {
    "agent".into()
}
fn default_level() -> String {
    "info".into()
}
fn default_action() -> String {
    "inform".into()
}

pub async fn admin_notices(State(state): State<AppState>, request: Request) -> Response {
    if request.method() != Method::POST {
        return crate::fallback::proxy(State(state), request).await;
    }
    let now = now_seconds();
    let auth = match authorize_admin(&state, request.headers(), now).await {
        Ok(a) => a,
        Err(err) => return err.into_response(),
    };
    let body: PublishNoticePayload = match read_json_body(request).await {
        Ok(v) => v,
        Err(err) => return err.into_response(),
    };
    let publisher = auth
        .member_id
        .clone()
        .unwrap_or_else(|| "admin".to_string());
    let input = PublishNoticeInput {
        publisher,
        request_key: body.request_key,
        body: body.body,
        audience: body.audience,
        level: body.level,
        public: body.public,
        action: body.action,
        task_id: body.task_id,
        starts_at: body.starts_at,
        expires_at: body.expires_at,
        deadline: body.deadline,
    };
    match state
        .account_service()
        .publish_notice(&auth, input, now)
        .await
    {
        Ok(notice) => ok_json(&notice),
        Err(err) => ApiError::from(err).into_response(),
    }
}

#[derive(Deserialize)]
struct RevokeNoticePayload {
    notice_id: i64,
}

pub async fn admin_notices_revoke(State(state): State<AppState>, request: Request) -> Response {
    if request.method() != Method::POST {
        return crate::fallback::proxy(State(state), request).await;
    }
    let now = now_seconds();
    let auth = match authorize_admin(&state, request.headers(), now).await {
        Ok(a) => a,
        Err(err) => return err.into_response(),
    };
    let body: RevokeNoticePayload = match read_json_body(request).await {
        Ok(v) => v,
        Err(err) => return err.into_response(),
    };
    match state
        .account_service()
        .revoke_notice(&auth, body.notice_id, now)
        .await
    {
        Ok(revoked) => json_response(&json!({"revoked": revoked})),
        Err(err) => ApiError::from(err).into_response(),
    }
}

#[derive(Deserialize)]
struct MaintenancePayload {
    enabled: bool,
}

pub async fn admin_maintenance(State(state): State<AppState>, request: Request) -> Response {
    if request.method() != Method::POST {
        return crate::fallback::proxy(State(state), request).await;
    }
    let now = now_seconds();
    let auth = match authorize_admin(&state, request.headers(), now).await {
        Ok(a) => a,
        Err(err) => return err.into_response(),
    };
    let body: MaintenancePayload = match read_json_body(request).await {
        Ok(v) => v,
        Err(err) => return err.into_response(),
    };
    match state
        .account_service()
        .set_maintenance(&auth, body.enabled, now)
        .await
    {
        Ok(m) => ok_json(&m),
        Err(err) => ApiError::from(err).into_response(),
    }
}

#[allow(dead_code)]
fn _unused_value(_: Value) {}
