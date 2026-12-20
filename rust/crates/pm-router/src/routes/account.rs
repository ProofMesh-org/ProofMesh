//! Phase 4 HTTP route handlers for invites, Prover instances (`/api/me/agents/*`),
//! and admin control endpoints (`/api/admin/invites*`, `/api/admin/tokens*`,
//! `/api/admin/notices*`, `/api/admin/maintenance`, `/api/admin/settings`).
//!
//! Strictly free of storage drivers and HTTP clients; delegates exclusively through
//! [`crate::AccountControlService`] and [`crate::ReadService`].

use axum::body::to_bytes;
use axum::extract::{ConnectInfo, Path, Request, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use pm_domain::{CreateInviteInput, ProverConfigureCommand, PublishNoticeInput, RedeemInviteInput};
use pm_service::auth::{AuthContext, ReadRoute};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use crate::error::ApiError;
use crate::extract::{bearer_token, credentials, now_seconds, parse_pairs, query_value};
use crate::routes::json_response;
use crate::{AppState, SettingsControlService};

const ACCOUNT_JSON_LIMIT: usize = 4096;
const ADMIN_JSON_LIMIT: usize = 64 * 1024;

#[derive(Default)]
pub(crate) struct InviteAttempts {
    attempts: VecDeque<(Instant, Option<IpAddr>)>,
    counts: HashMap<Option<IpAddr>, usize>,
}

impl InviteAttempts {
    fn allow(&mut self, ip: Option<IpAddr>, now: Instant) -> bool {
        while self
            .attempts
            .front()
            .is_some_and(|(at, _)| now.duration_since(*at) >= Duration::from_secs(60))
        {
            let (_, expired) = self.attempts.pop_front().expect("expired attempt");
            let count = self
                .counts
                .get_mut(&expired)
                .expect("count for expired attempt");
            *count -= 1;
            if *count == 0 {
                self.counts.remove(&expired);
            }
        }
        let count = self.counts.entry(ip).or_default();
        if *count >= 20 {
            return false;
        }
        *count += 1;
        self.attempts.push_back((now, ip));
        true
    }
}

pub(super) async fn read_json_body<T: for<'de> Deserialize<'de>>(
    request: Request,
    limit: usize,
) -> Result<T, ApiError> {
    let content_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next());
    if !content_type.is_some_and(|value| value.trim().eq_ignore_ascii_case("application/json")) {
        return Err(ApiError::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "expected application/json",
        ));
    }
    let bytes = to_bytes(request.into_body(), limit)
        .await
        .map_err(|_| ApiError::payload_too_large("payload_too_large"))?;
    serde_json::from_slice(&bytes).map_err(|_| ApiError::bad_request("invalid_json"))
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
    if auth.member_id.is_none() {
        return Err(ApiError::forbidden(
            "a named Prover member token is required",
        ));
    }
    Ok(auth)
}

pub(super) async fn authorize_admin(
    state: &AppState,
    headers: &HeaderMap,
    now: f64,
) -> Result<AuthContext, ApiError> {
    let creds = credentials(headers);
    let auth = state
        .service()
        .authorize(creds, ReadRoute::Notices, now)
        .await
        .map_err(ApiError::from)?;
    if !auth.authenticated() {
        return Err(ApiError::unauthorized("authentication_required"));
    }
    if !auth.is_host_admin() {
        return Err(ApiError::forbidden("admin role required"));
    }
    Ok(auth)
}

fn status_json<T: serde::Serialize>(status: StatusCode, value: &T) -> Response {
    match serde_json::to_value(value) {
        Ok(v) => (status, axum::Json(v)).into_response(),
        Err(e) => ApiError::internal("serialize_payload")
            .with_message(e.to_string())
            .into_response(),
    }
}

fn ok_json<T: serde::Serialize>(value: &T) -> Response {
    status_json(StatusCode::OK, value)
}

// ---------------------------------------------------------------------------
// POST /api/invites/redeem
// ---------------------------------------------------------------------------

/// Shared per-IP attempt limiter (20 per 60s) used by `/api/invites/redeem`
/// and the GitHub auth routes (old `server.py:1039` puts both on the same
/// `allow_invite_attempt` gate).
pub(crate) fn allow_attempt(state: &AppState, request: &Request) -> bool {
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip().to_canonical());
    let ip = if state.trust_proxy_hops > 0 && peer.is_some_and(|ip| ip.is_loopback()) {
        request
            .headers()
            .get_all("x-forwarded-for")
            .iter()
            .rev()
            .flat_map(|value| value.to_str().unwrap_or_default().rsplit(','))
            .nth(state.trust_proxy_hops - 1)
            .and_then(|value| value.trim().parse::<IpAddr>().ok())
            .map(|ip| ip.to_canonical())
            .or(peer)
    } else {
        peer
    };
    state
        .invite_attempts
        .lock()
        .expect("invite attempt limiter")
        .allow(ip, Instant::now())
}

// An unbound GitHub cookie cannot access the member-only runtime endpoint.
pub async fn join_policy(State(state): State<AppState>) -> Response {
    ok_json(&json!({"open_registration": state.runtime_flags().open_registration}))
}

pub async fn join_github(State(state): State<AppState>, request: Request) -> Response {
    if !allow_attempt(&state, &request) {
        return ApiError::new(StatusCode::TOO_MANY_REQUESTS, "too many join attempts")
            .into_response();
    }
    let pm_service::auth::Credentials::Bearer(secret) = credentials(request.headers()) else {
        return ApiError::new(StatusCode::UNAUTHORIZED, "GitHub login required").into_response();
    };
    let secret = secret.to_owned();
    let input = match read_json_body(request, ACCOUNT_JSON_LIMIT).await {
        Ok(v) => v,
        Err(err) => return err.into_response(),
    };
    let open = state.runtime_flags().open_registration == Some(true);
    match state
        .account_service()
        .join_github(&secret, input, open, now_seconds())
        .await
    {
        Ok(member) => status_json(StatusCode::OK, &member),
        Err(err) => ApiError::from(err).into_response(),
    }
}

pub async fn redeem_invite(State(state): State<AppState>, request: Request) -> Response {
    if request.method() != Method::POST {
        return crate::route_not_taken_over();
    }
    if !allow_attempt(&state, &request) {
        return ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "too many invite attempts; try again later",
        )
        .into_response();
    }
    let input: RedeemInviteInput = match read_json_body(request, ACCOUNT_JSON_LIMIT).await {
        Ok(v) => v,
        Err(err) => return err.into_response(),
    };
    match state
        .account_service()
        .redeem_invite(input, now_seconds())
        .await
    {
        Ok(token) => status_json(StatusCode::CREATED, &token),
        Err(err) => ApiError::from(err).into_response(),
    }
}

// ---------------------------------------------------------------------------
// GET / POST /api/me/agents
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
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
            let body: ProverConfigurePayload =
                match read_json_body(request, ACCOUNT_JSON_LIMIT).await {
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
        _ => crate::route_not_taken_over(),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AttachPayload {
    slot: i32,
}

pub async fn me_agents_attach(State(state): State<AppState>, request: Request) -> Response {
    if request.method() != Method::POST {
        return crate::route_not_taken_over();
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
    let body: AttachPayload = match read_json_body(request, ACCOUNT_JSON_LIMIT).await {
        Ok(v) => v,
        Err(err) => return err.into_response(),
    };
    match state
        .account_service()
        .prover_attach(&auth, &issuer, body.slot, now)
        .await
    {
        Ok(res) => status_json(StatusCode::CREATED, &res),
        Err(err) => ApiError::from(err).into_response(),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RevokeAgentPayload {
    agent_id: String,
    access_id: String,
}

pub async fn me_agents_revoke(State(state): State<AppState>, request: Request) -> Response {
    if request.method() != Method::POST {
        return crate::route_not_taken_over();
    }
    let now = now_seconds();
    let auth = match authorize_member(&state, request.headers(), now).await {
        Ok(a) => a,
        Err(err) => return err.into_response(),
    };
    let body: RevokeAgentPayload = match read_json_body(request, ACCOUNT_JSON_LIMIT).await {
        Ok(v) => v,
        Err(err) => return err.into_response(),
    };
    match state
        .account_service()
        .prover_revoke(&auth, &body.agent_id, &body.access_id, now)
        .await
    {
        Ok(snapshot) => ok_json(&snapshot),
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
        return crate::route_not_taken_over();
    }
    let Some(token) = bearer_token(request.headers()).map(str::to_owned) else {
        return ApiError::unauthorized("missing_bearer_token").into_response();
    };
    match read_json_body::<Value>(request, ACCOUNT_JSON_LIMIT).await {
        Ok(Value::Object(body)) if body.is_empty() => {}
        Ok(_) => return ApiError::bad_request("expected an empty object").into_response(),
        Err(err) => return err.into_response(),
    }
    match state
        .account_service()
        .prover_pulse(&token, disconnect, now_seconds())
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
#[serde(deny_unknown_fields)]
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
                Ok(items) => ok_json(&items),
                Err(err) => ApiError::from(err).into_response(),
            }
        }
        Method::POST => {
            let auth = match authorize_admin(&state, request.headers(), now).await {
                Ok(a) => a,
                Err(err) => return err.into_response(),
            };
            let body: CreateInvitePayload = match read_json_body(request, ADMIN_JSON_LIMIT).await {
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
                Ok(created) => {
                    // The service generates a URL-safe invite code and a fixed role.
                    let url = format!(
                        "/join#invite?code={}&scope={}",
                        created.code, created.invite.role
                    );
                    let mut response = json!(created);
                    response["url"] = json!(url);
                    status_json(StatusCode::CREATED, &response)
                }
                Err(err) => ApiError::from(err).into_response(),
            }
        }
        _ => crate::route_not_taken_over(),
    }
}

pub async fn admin_invite_revoke(
    State(state): State<AppState>,
    Path(invite_id): Path<String>,
    request: Request,
) -> Response {
    if request.method() != Method::POST || invite_id.is_empty() {
        return crate::route_not_taken_over();
    }
    let now = now_seconds();
    let auth = match authorize_admin(&state, request.headers(), now).await {
        Ok(a) => a,
        Err(err) => return err.into_response(),
    };
    if let Err(err) = read_json_body::<Value>(request, ADMIN_JSON_LIMIT).await {
        return err.into_response();
    }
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
        return crate::route_not_taken_over();
    }
    let now = now_seconds();
    let auth = match authorize_admin(&state, request.headers(), now).await {
        Ok(a) => a,
        Err(err) => return err.into_response(),
    };
    match state.account_service().list_member_tokens(&auth, now).await {
        Ok(tokens) => ok_json(&tokens),
        Err(err) => ApiError::from(err).into_response(),
    }
}

pub async fn admin_token_revoke(
    State(state): State<AppState>,
    Path(token_id): Path<String>,
    request: Request,
) -> Response {
    if request.method() != Method::POST || token_id.is_empty() {
        return crate::route_not_taken_over();
    }
    let now = now_seconds();
    let auth = match authorize_admin(&state, request.headers(), now).await {
        Ok(a) => a,
        Err(err) => return err.into_response(),
    };
    if let Err(err) = read_json_body::<Value>(request, ADMIN_JSON_LIMIT).await {
        return err.into_response();
    }
    match state
        .account_service()
        .revoke_member_token(&auth, &token_id, now)
        .await
    {
        Ok(token) => ok_json(&token),
        Err(err) => ApiError::from(err).into_response(),
    }
}

pub async fn promote_github_verifier(State(state): State<AppState>, request: Request) -> Response {
    if request.method() != Method::POST {
        return crate::route_not_taken_over();
    }
    let now = now_seconds();
    let auth = match authorize_admin(&state, request.headers(), now).await {
        Ok(a) => a,
        Err(err) => return err.into_response(),
    };
    let input = match read_json_body(request, ACCOUNT_JSON_LIMIT).await {
        Ok(input) => input,
        Err(err) => return err.into_response(),
    };
    match state
        .account_service()
        .promote_github_verifier(&auth, &input, now)
        .await
    {
        Ok(count) => ok_json(&json!({"promoted_devices": count})),
        Err(err) => ApiError::from(err).into_response(),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TrustPayload {
    trusted: bool,
}

pub async fn admin_token_trust(
    State(state): State<AppState>,
    Path(token_id): Path<String>,
    request: Request,
) -> Response {
    if request.method() != Method::POST || token_id.is_empty() {
        return crate::route_not_taken_over();
    }
    let now = now_seconds();
    let auth = match authorize_admin(&state, request.headers(), now).await {
        Ok(a) => a,
        Err(err) => return err.into_response(),
    };
    let body: TrustPayload = match read_json_body(request, ADMIN_JSON_LIMIT).await {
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
#[serde(deny_unknown_fields)]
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
        return crate::route_not_taken_over();
    }
    let now = now_seconds();
    let auth = match authorize_admin(&state, request.headers(), now).await {
        Ok(a) => a,
        Err(err) => return err.into_response(),
    };
    let body: PublishNoticePayload = match read_json_body(request, ADMIN_JSON_LIMIT).await {
        Ok(v) => v,
        Err(err) => return err.into_response(),
    };
    let publisher = auth.member_id.clone().unwrap_or_else(|| "host".to_string());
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
#[serde(deny_unknown_fields)]
struct RevokeNoticePayload {
    notice_id: i64,
}

pub async fn admin_notices_revoke(State(state): State<AppState>, request: Request) -> Response {
    if request.method() != Method::POST {
        return crate::route_not_taken_over();
    }
    let now = now_seconds();
    let auth = match authorize_admin(&state, request.headers(), now).await {
        Ok(a) => a,
        Err(err) => return err.into_response(),
    };
    let body: RevokeNoticePayload = match read_json_body(request, ADMIN_JSON_LIMIT).await {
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
#[serde(deny_unknown_fields)]
struct MaintenancePayload {
    enabled: bool,
}

pub async fn admin_maintenance(State(state): State<AppState>, request: Request) -> Response {
    if request.method() != Method::POST {
        return crate::route_not_taken_over();
    }
    let now = now_seconds();
    let auth = match authorize_admin(&state, request.headers(), now).await {
        Ok(a) => a,
        Err(err) => return err.into_response(),
    };
    let body: MaintenancePayload = match read_json_body(request, ADMIN_JSON_LIMIT).await {
        Ok(v) => v,
        Err(err) => return err.into_response(),
    };
    // Hold the in-process admin lock across the database write and the cache
    // update: two concurrent toggles can no longer interleave commit/cache
    // order and leave the cache disagreeing with the persisted switch.
    let _admin_guard = state.lock_maintenance_admin().await;
    match state
        .account_service()
        .set_maintenance(&auth, body.enabled, now)
        .await
    {
        Ok(m) => {
            // Make the new switch value visible to the gate immediately.
            state.remember_maintenance(m.enabled);
            ok_json(&m)
        }
        Err(err) => ApiError::from(err).into_response(),
    }
}

// ---------------------------------------------------------------------------
// GET/POST /api/admin/settings (#416 B admin runtime-settings surface)
// ---------------------------------------------------------------------------

fn require_settings_service(state: &AppState) -> Result<&dyn SettingsControlService, ApiError> {
    state
        .settings()
        .ok_or_else(|| ApiError::service_unavailable("settings_service_not_wired"))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AdminSettingsPayload {
    key: String,
    expected: i64,
    value: Value,
}

/// Read or update operator controls. JSON null restores the process startup value.
pub async fn admin_settings(State(state): State<AppState>, request: Request) -> Response {
    match *request.method() {
        Method::GET => {
            if let Err(err) = authorize_admin(&state, request.headers(), now_seconds()).await {
                return err.into_response();
            }
            let settings = match require_settings_service(&state) {
                Ok(service) => service,
                Err(err) => return err.into_response(),
            };
            match settings.list_settings().await {
                Ok(items) => ok_json(&items),
                Err(err) => ApiError::from(err).into_response(),
            }
        }
        Method::POST => {
            if let Err(err) = authorize_admin(&state, request.headers(), now_seconds()).await {
                return err.into_response();
            }
            let body: AdminSettingsPayload = match read_json_body(request, ADMIN_JSON_LIMIT).await {
                Ok(v) => v,
                Err(err) => return err.into_response(),
            };
            let settings = match require_settings_service(&state) {
                Ok(service) => service,
                Err(err) => return err.into_response(),
            };
            match settings.set(&body.key, body.expected, &body.value).await {
                Ok(record) => ok_json(&record),
                Err(err) => ApiError::from(err).into_response(),
            }
        }
        _ => crate::route_not_taken_over(),
    }
}

/// `GET /api/admin/overview` — aggregated read-only admin console snapshot (#1003).
pub async fn admin_overview(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    let auth = match authorize_admin(&state, request.headers(), now).await {
        Ok(auth) => auth,
        Err(err) => return err.into_response(),
    };
    match state
        .account_service()
        .admin_overview(
            &auth,
            now,
            state.host_started_at(),
            state.online_window_seconds(),
        )
        .await
    {
        Ok(payload) => json_response(&payload),
        Err(err) => ApiError::from(err).into_response(),
    }
}
