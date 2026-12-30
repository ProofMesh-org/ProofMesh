//! HTTP route handlers for Personal Access Tokens (`/api/me/tokens*`),
//! Prover instances (`/api/me/agents/*`), and admin control endpoints
//! (`/api/admin/tokens*`, `/api/admin/notices*`, `/api/admin/maintenance`,
//! `/api/admin/settings`, `/api/admin/overview`, `/api/admin/nodes/*`).
//!
//! Strictly free of storage drivers and HTTP clients; delegates exclusively through
//! [`crate::AccountControlService`] and [`crate::ReadService`].

use axum::body::to_bytes;
use axum::extract::{Path, Request, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use pm_domain::{CreatePatInput, ProverConfigureCommand, PublishNoticeInput};
use pm_service::auth::{AuthContext, ReadRoute};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::time::{Duration, Instant};

use crate::error::ApiError;
use crate::extract::{
    bearer_token, client_ip, credentials, direct_loopback, now_seconds, parse_pairs, query_value,
};
use crate::routes::json_response;
use crate::{AppState, SettingsControlService};

const ACCOUNT_JSON_LIMIT: usize = 4096;
pub(super) const ADMIN_JSON_LIMIT: usize = 64 * 1024;

/// Anonymous invite/join/device attempts per peer IP in a 60 s window.
pub(crate) const PEER_ATTEMPTS: usize = 20;
/// Requests without `ConnectInfo` (an embedding that skipped
/// `into_make_service_with_connect_info`) cannot be told apart, so they share
/// one looser bucket instead of throttling every such caller at the per-peer
/// limit (#1031). A warning is logged once when this happens.
pub(crate) const UNKNOWN_PEER_ATTEMPTS: usize = 120;
/// Hard cap on distinct peer IPs tracked concurrently in a 60 s window.
/// Unseen peers arriving while the table is full share an overflow bucket so
/// spoofed or IPv6 floods cannot grow memory unboundedly.
pub(crate) const MAX_TRACKED_PEERS: usize = 4096;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum AttemptKey {
    Peer(IpAddr),
    Unknown,
    Overflow,
}

#[derive(Default)]
pub(crate) struct InviteAttempts {
    attempts: VecDeque<(Instant, AttemptKey)>,
    counts: HashMap<AttemptKey, usize>,
    tracked_peers: usize,
}

impl InviteAttempts {
    pub(crate) fn allow(&mut self, ip: Option<IpAddr>, now: Instant) -> bool {
        while self
            .attempts
            .front()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) >= Duration::from_secs(60))
        {
            if let Some((_, expired)) = self.attempts.pop_front() {
                if let Some(count) = self.counts.get_mut(&expired) {
                    *count = count.saturating_sub(1);
                    if *count == 0 {
                        self.counts.remove(&expired);
                        if matches!(expired, AttemptKey::Peer(_)) {
                            self.tracked_peers = self.tracked_peers.saturating_sub(1);
                        }
                    }
                }
            }
        }
        let key = match ip {
            None => AttemptKey::Unknown,
            Some(addr) => {
                let peer = AttemptKey::Peer(addr);
                if self.counts.contains_key(&peer) || self.tracked_peers < MAX_TRACKED_PEERS {
                    peer
                } else {
                    AttemptKey::Overflow
                }
            }
        };
        let limit = match key {
            AttemptKey::Peer(_) | AttemptKey::Overflow => PEER_ATTEMPTS,
            AttemptKey::Unknown => UNKNOWN_PEER_ATTEMPTS,
        };
        let current = self.counts.get(&key).copied().unwrap_or(0);
        if current >= limit {
            return false;
        }
        if current == 0 && matches!(key, AttemptKey::Peer(_)) {
            self.tracked_peers += 1;
        }
        self.counts.insert(key, current + 1);
        self.attempts.push_back((now, key));
        true
    }

    #[cfg(test)]
    pub(crate) fn tracked_peer_count(&self) -> usize {
        self.tracked_peers
    }

    #[cfg(test)]
    pub(crate) fn bucket_count(&self) -> usize {
        self.counts.len()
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

async fn authorize_token_owner(
    state: &AppState,
    headers: &HeaderMap,
    now: f64,
) -> Result<AuthContext, ApiError> {
    let creds = credentials(headers);
    let auth = state
        .service()
        .authorize(creds, ReadRoute::Health, now)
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

fn ok_json<T: serde::Serialize>(value: &T) -> Response {
    no_store_json(StatusCode::OK, value)
}

fn no_store_json<T: serde::Serialize>(status: StatusCode, value: &T) -> Response {
    match serde_json::to_value(value) {
        Ok(v) => (status, [(header::CACHE_CONTROL, "no-store")], axum::Json(v)).into_response(),
        Err(e) => ApiError::internal("serialize_payload")
            .with_message(e.to_string())
            .into_response(),
    }
}

// ---------------------------------------------------------------------------
// Per-IP rate limiter & Personal Access Tokens (/api/me/tokens*)
// ---------------------------------------------------------------------------

/// Shared per-IP attempt limiter (20 per 60s) used by GitHub Web auth routes.
pub(crate) fn allow_attempt(state: &AppState, request: &Request) -> bool {
    let ip = client_ip(
        request.extensions(),
        request.headers(),
        state.trust_proxy_hops,
    );
    if ip.is_none() {
        static MISSING_PEER: std::sync::Once = std::sync::Once::new();
        MISSING_PEER.call_once(|| {
            tracing::warn!(
                "anonymous attempt limiter has no ConnectInfo; peers without an address share one bucket of {UNKNOWN_PEER_ATTEMPTS} attempts per minute"
            );
        });
    }
    state
        .invite_attempts
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .allow(ip, Instant::now())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreatePatPayload {
    #[serde(default)]
    label: String,
    roles: Option<Vec<String>>,
    expires_hours: Option<f64>,
}

pub async fn me_tokens(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    match *request.method() {
        Method::GET => {
            let auth = match authorize_member(&state, request.headers(), now).await {
                Ok(a) => a,
                Err(err) => return err.into_response(),
            };
            match state.account_service().list_own_pats(&auth, now).await {
                Ok(items) => no_store_json(StatusCode::OK, &items),
                Err(err) => ApiError::from(err).into_response(),
            }
        }
        Method::POST => {
            if let Err(err) = super::github::same_origin(&state, &request) {
                return err.into_response();
            }
            let auth = match authorize_member(&state, request.headers(), now).await {
                Ok(a) => a,
                Err(err) => return err.into_response(),
            };
            if auth.via_pat {
                return ApiError::forbidden("personal access token cannot mint another token")
                    .into_response();
            }
            let body: CreatePatPayload = match read_json_body(request, ACCOUNT_JSON_LIMIT).await {
                Ok(v) => v,
                Err(err) => return err.into_response(),
            };
            let input = CreatePatInput {
                label: body.label,
                roles: body.roles,
                expires_hours: body.expires_hours,
            };
            match state.account_service().create_pat(&auth, input, now).await {
                Ok(created) => no_store_json(StatusCode::CREATED, &created),
                Err(err) => ApiError::from(err).into_response(),
            }
        }
        _ => crate::route_not_taken_over(),
    }
}

pub async fn me_token_revoke(
    State(state): State<AppState>,
    Path(token_id): Path<String>,
    request: Request,
) -> Response {
    if request.method() != Method::POST || token_id.is_empty() {
        return crate::route_not_taken_over();
    }
    if let Err(err) = super::github::same_origin(&state, &request) {
        return err.into_response();
    }
    let now = now_seconds();
    let auth = match authorize_token_owner(&state, request.headers(), now).await {
        Ok(a) => a,
        Err(err) => return err.into_response(),
    };
    if let Err(err) = read_json_body::<Value>(request, ACCOUNT_JSON_LIMIT).await {
        return err.into_response();
    }
    match state
        .account_service()
        .revoke_own_pat(&auth, &token_id, now)
        .await
    {
        Ok(token) => no_store_json(StatusCode::OK, &token),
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
            if let Err(err) = super::github::same_origin(&state, &request) {
                return err.into_response();
            }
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
    if let Err(err) = super::github::same_origin(&state, &request) {
        return err.into_response();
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
        Ok(res) => no_store_json(StatusCode::CREATED, &res),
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
    if let Err(err) = super::github::same_origin(&state, &request) {
        return err.into_response();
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
// Admin control routes (/api/admin/tokens*, notices, maintenance, settings)
// ---------------------------------------------------------------------------

pub async fn admin_node(
    State(state): State<AppState>,
    Path(node_id): Path<String>,
    request: Request,
) -> Result<Response, ApiError> {
    if !matches!(*request.method(), Method::GET | Method::HEAD) || node_id.is_empty() {
        return Ok(crate::route_not_taken_over());
    }
    let auth = authorize_admin(&state, request.headers(), now_seconds()).await?;
    let detail = state.account_service().admin_node(&auth, &node_id).await?;
    Ok(no_store_json(StatusCode::OK, &detail))
}

pub async fn admin_node_contributor(
    State(state): State<AppState>,
    Path(node_id): Path<String>,
    request: Request,
) -> Result<Response, ApiError> {
    if request.method() != Method::POST || node_id.is_empty() {
        return Ok(crate::route_not_taken_over());
    }
    super::github::same_origin(&state, &request)?;
    let auth = authorize_admin(&state, request.headers(), now_seconds()).await?;
    let input = read_json_body(request, ADMIN_JSON_LIMIT).await?;
    let result = state
        .account_service()
        .correct_contributor(&auth, &node_id, input)
        .await?;
    Ok(no_store_json(StatusCode::OK, &result))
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
    if let Err(err) = super::github::same_origin(&state, &request) {
        return err.into_response();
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
    if let Err(err) = super::github::same_origin(&state, &request) {
        return err.into_response();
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
    if let Err(err) = super::github::same_origin(&state, &request) {
        return err.into_response();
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
    if let Err(err) = super::github::same_origin(&state, &request) {
        return err.into_response();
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
    if let Err(err) = super::github::same_origin(&state, &request) {
        return err.into_response();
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

pub(super) fn require_settings_service(
    state: &AppState,
) -> Result<&dyn SettingsControlService, ApiError> {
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScoringModePayload {
    scoring_mode: pm_service::points::ScoringMode,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum SettingsWrite {
    Cas(AdminSettingsPayload),
    Scoring(ScoringModePayload),
}

fn attach_scoring_setting(
    payload: &mut Value,
    points: &pm_service::points::PointsRuntime,
    setting: &pm_service::points::ScoringSetting,
) {
    payload["scoring_mode"] = json!(setting.value);
    payload["scoring_mode_version"] = json!(setting.version);
    payload["points_service_configured"] = json!(points.configured());
}

async fn set_scoring_mode(
    state: &AppState,
    expected: Option<i64>,
    value: Option<pm_service::points::ScoringMode>,
) -> Response {
    let Some(points) = state.points() else {
        return ApiError::service_unavailable("settings_service_not_wired").into_response();
    };
    match points.set(expected, value).await {
        Ok(setting) => {
            let mut result = json!(setting);
            attach_scoring_setting(&mut result, points, &setting);
            ok_json(&result)
        }
        Err(error) => ApiError::from(error).into_response(),
    }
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
                Ok(items) => {
                    let mut payload = json!(items);
                    if let Some(points) = state.points() {
                        match points.setting().await {
                            Ok(setting) => attach_scoring_setting(&mut payload, points, &setting),
                            Err(error) => return ApiError::from(error).into_response(),
                        }
                    }
                    ok_json(&payload)
                }
                Err(err) => ApiError::from(err).into_response(),
            }
        }
        Method::POST => {
            if let Err(err) = super::github::same_origin(&state, &request) {
                return err.into_response();
            }
            if let Err(err) = authorize_admin(&state, request.headers(), now_seconds()).await {
                return err.into_response();
            }
            let body: SettingsWrite = match read_json_body(request, ADMIN_JSON_LIMIT).await {
                Ok(v) => v,
                Err(err) => return err.into_response(),
            };
            let settings = match require_settings_service(&state) {
                Ok(service) => service,
                Err(err) => return err.into_response(),
            };
            let body = match body {
                SettingsWrite::Scoring(payload) => {
                    return set_scoring_mode(&state, None, Some(payload.scoring_mode)).await;
                }
                SettingsWrite::Cas(payload) => payload,
            };
            if body.key == pm_service::points::SCORING_MODE_KEY {
                let value = match serde_json::from_value(body.value) {
                    Ok(value) => value,
                    Err(_) => return ApiError::bad_request("invalid_scoring_mode").into_response(),
                };
                return set_scoring_mode(&state, Some(body.expected), value).await;
            }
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

/// `POST /api/admin/model-tiers/reload` — reload only model-tier overrides.
pub async fn admin_model_tiers_reload(State(state): State<AppState>, request: Request) -> Response {
    if request.method() != Method::POST {
        return crate::route_not_taken_over();
    }
    if let Err(err) = super::github::same_origin(&state, &request) {
        return err.into_response();
    }
    let now = now_seconds();
    let auth = match authorize_admin(&state, request.headers(), now).await {
        Ok(auth) => auth,
        Err(err) => return err.into_response(),
    };
    match state.account_service().reload_model_tiers(&auth).await {
        Ok(payload) => no_store_json(StatusCode::OK, &payload),
        Err(err) => ApiError::from(err).into_response(),
    }
}

#[derive(Deserialize)]
struct InternalQuarantinePayload {
    worker_id: String,
    #[serde(default)]
    member_id: Option<String>,
    #[serde(default)]
    reason: String,
    #[serde(default)]
    sample_request_id: Option<String>,
}

/// `POST /internal/verifiers/quarantine` — loopback-only callback invoked by
/// `pm-verifier-server` when a worker fails a negative canary check.
pub async fn internal_verifier_quarantine(
    State(state): State<AppState>,
    request: Request,
) -> Response {
    let Some(expected) = state.verifier_quarantine_token() else {
        return crate::route_not_taken_over();
    };
    if !direct_loopback(request.extensions(), request.headers()) {
        return ApiError::forbidden("direct loopback peer required").into_response();
    }
    let Some(token) = crate::bearer_token(request.headers()) else {
        return ApiError::unauthorized("missing_bearer_token").into_response();
    };
    if !pm_service::account::constant_time_eq(expected, token) {
        return ApiError::unauthorized("invalid_quarantine_token").into_response();
    }
    let body: InternalQuarantinePayload = match read_json_body(request, ADMIN_JSON_LIMIT).await {
        Ok(v) => v,
        Err(err) => return err.into_response(),
    };
    if !pm_service::verifier::client::is_valid_verifier_identifier(&body.worker_id) {
        return ApiError::bad_request("invalid_worker_id").into_response();
    }
    let member_id = match body.member_id.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(id) => {
            if id.len() > 64 || !id.bytes().all(|b| b.is_ascii_graphic()) {
                return ApiError::bad_request("invalid_member_id").into_response();
            }
            Some(id)
        }
    };
    let reason = if body.reason.trim().is_empty() {
        "CANARY_FALSE_PASS"
    } else {
        body.reason.trim()
    };
    let now = now_seconds();
    match state
        .account_service()
        .quarantine_verifier_worker(&body.worker_id, member_id, reason, now)
        .await
    {
        Ok(demoted) => {
            tracing::warn!(
                target: "proofmesh.verifier",
                worker_id = %body.worker_id,
                member_id = ?member_id,
                reason,
                sample_request_id = ?body.sample_request_id,
                demoted,
                "quarantined verifier worker demoted in Host"
            );
            json_response(&json!({
                "ok": true,
                "worker_id": body.worker_id,
                "demoted": demoted,
            }))
        }
        Err(err) => ApiError::from(err).into_response(),
    }
}

#[cfg(test)]
mod invite_attempt_tests {
    use super::{InviteAttempts, PEER_ATTEMPTS, UNKNOWN_PEER_ATTEMPTS};
    use std::time::{Duration, Instant};

    // #1031: callers without a peer address use their own, looser bucket and
    // never consume the per-peer budget (and vice versa).
    #[test]
    fn missing_peer_uses_a_separate_looser_bucket() {
        let mut attempts = InviteAttempts::default();
        let now = Instant::now();
        let peer = Some("192.0.2.7".parse().unwrap());
        for _ in 0..PEER_ATTEMPTS {
            assert!(attempts.allow(peer, now));
        }
        assert!(!attempts.allow(peer, now));
        for _ in 0..UNKNOWN_PEER_ATTEMPTS {
            assert!(attempts.allow(None, now));
        }
        assert!(!attempts.allow(None, now));
        assert!(attempts.allow(Some("192.0.2.8".parse().unwrap()), now));
        let later = now + Duration::from_secs(60);
        assert!(attempts.allow(None, later));
        assert!(attempts.allow(peer, later));
    }
}
