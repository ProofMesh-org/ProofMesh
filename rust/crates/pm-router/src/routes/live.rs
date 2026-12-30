//! Live dashboard, model catalogue and broadcast feeds.
//!
//! Credentials are checked before the query string so anonymous callers get
//! `401` even with a malformed query, matching the Python Host's ordering.

use crate::LiveResponse;
use axum::extract::{Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use pm_service::auth::ReadRoute;

use crate::error::ApiError;
use crate::extract::{credentials, now_seconds, parse_pairs, query_value, query_value_first};
use crate::middleware::ClientRequestId;
use crate::routes::{conditional_body, json_bytes, json_response};
use crate::traffic::{Principal, Query};
use crate::AppState;

/// `GET /api/cluster/live?public=1`
pub async fn cluster_live(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    let credential = credentials(request.headers());
    // `PublicLive` covers the anonymous dashboard check; a private request is
    // re-checked after the query is understood.
    let mut auth = match state
        .service()
        .authorize(credential, ReadRoute::PublicLive, now)
        .await
    {
        Ok(auth) => auth,
        Err(error) => return ApiError::from(error).into_response(),
    };
    let pairs = match parse_pairs(request.uri()) {
        Ok(pairs) => pairs,
        Err(error) => return error.into_response(),
    };
    // The query flag only decides whether an anonymous caller is allowed
    // through (Python `server.py:699`); the view follows the caller's identity
    // (`server.py:804`: `public_view or roles <= VERIFIER_ROLES`).
    let public_query = query_value(&pairs, "public") != Some("0");
    if !public_query && !auth.authenticated() {
        auth = match state
            .service()
            .authorize(credentials(request.headers()), ReadRoute::PrivateLive, now)
            .await
        {
            Ok(auth) => auth,
            Err(error) => return ApiError::from(error).into_response(),
        };
    }
    // Anonymous callers and verifier-only members see the redacted snapshot;
    // every other authenticated role keeps the private diagnostics.
    let public = !auth.authenticated() || auth.verifier_only();
    let sections = if query_value(&pairs, "view") == Some("online") {
        pm_service::live::LiveSections::Online
    } else {
        let omit = query_value(&pairs, "omit").unwrap_or_default();
        let includes = |section| !omit.split(',').any(|s| s == section);
        pm_service::live::LiveSections::Dashboard {
            tasks_summary: includes("tasks_summary"),
            leaderboards: includes("leaderboards"),
        }
    };
    let principal = Principal::for_request(
        &auth,
        request.extensions(),
        request.headers(),
        state.trust_proxy_hops,
    );
    if let Some(response) =
        state
            .traffic
            .preflight(request.method(), principal.clone(), Query::LIVE)
    {
        return response;
    }
    match state
        .service()
        .cluster_live(
            &auth,
            now,
            public,
            state.host_started_at(),
            state.online_window_seconds(),
            sections,
        )
        .await
    {
        Ok(snapshot) => {
            let mut response = snapshot_response(&snapshot, request.headers());
            // Verifier-only readers also get a redacted view, but it stays private.
            if public_query && public && !auth.authenticated() {
                cache_anonymous_live(&request, &mut response);
            }
            state
                .traffic
                .apply(request.method(), principal, Query::LIVE, response)
        }
        Err(error) => ApiError::from(error).into_response(),
    }
}

fn cache_anonymous_live(request: &Request, response: &mut Response) {
    // Raw credentials can fall back to anonymous access. Never share those
    // requests, error responses, or a correlation ID supplied by a caller.
    if request.headers().contains_key(header::AUTHORIZATION)
        || request.headers().contains_key(header::COOKIE)
        || request.extensions().get::<ClientRequestId>().is_some()
        || response.headers().contains_key(header::SET_COOKIE)
        || !matches!(response.status(), StatusCode::OK | StatusCode::NOT_MODIFIED)
    {
        return;
    }
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=3, stale-while-revalidate=10"),
    );
    response.headers_mut().insert(
        header::VARY,
        HeaderValue::from_static("Authorization, Cookie, X-Request-Id"),
    );
}

/// `GET /api/models/tiers`
pub async fn models_tiers(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    let credential = credentials(request.headers());
    let auth = match state
        .service()
        .authorize(credential, ReadRoute::ModelTiers, now)
        .await
    {
        Ok(auth) => auth,
        Err(error) => return ApiError::from(error).into_response(),
    };
    let pairs = match parse_pairs(request.uri()) {
        Ok(pairs) => pairs,
        Err(error) => return error.into_response(),
    };
    let model_id = query_value_first(&pairs, "model_id");
    match state.service().model_tiers(&auth, model_id) {
        Ok(payload) => json_response(&payload),
        Err(error) => ApiError::from(error).into_response(),
    }
}

/// `GET /api/site-notices`
pub async fn site_notices(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    let credential = credentials(request.headers());
    let auth = match state
        .service()
        .authorize(credential, ReadRoute::SiteNotices, now)
        .await
    {
        Ok(auth) => auth,
        Err(error) => return ApiError::from(error).into_response(),
    };
    let pairs = match parse_pairs(request.uri()) {
        Ok(pairs) => pairs,
        Err(error) => return error.into_response(),
    };
    let unread = query_value(&pairs, "unread");
    let after_id = query_value(&pairs, "after_id");
    match state
        .service()
        .site_notices(&auth, now, after_id, unread)
        .await
    {
        Ok(payload) => json_response(&payload),
        Err(error) => ApiError::from(error).into_response(),
    }
}

/// `GET /api/notices` — authenticated agent broadcast feed.
pub async fn agent_notices(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    let credential = credentials(request.headers());
    let auth = match state
        .service()
        .authorize(credential, ReadRoute::Notices, now)
        .await
    {
        Ok(auth) => auth,
        Err(error) => return ApiError::from(error).into_response(),
    };
    let pairs = match parse_pairs(request.uri()) {
        Ok(pairs) => pairs,
        Err(error) => return error.into_response(),
    };
    let unread = query_value(&pairs, "unread");
    let after_id = query_value(&pairs, "after_id");
    match state
        .service()
        .agent_notices(&auth, now, after_id, unread)
        .await
    {
        Ok(payload) => json_response(&payload),
        Err(error) => ApiError::from(error).into_response(),
    }
}

/// `GET /api/leaderboard` — the cross-task leaderboard (#416 E).
///
/// Retired contract: any authenticated role reads the board (the old route sat
/// in the authenticated dispatch without an extra role gate), and the payload
/// is role-independent.
pub async fn leaderboard(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    let auth = match state
        .service()
        .authorize(credentials(request.headers()), ReadRoute::Leaderboard, now)
        .await
    {
        Ok(auth) => auth,
        Err(error) => return ApiError::from(error).into_response(),
    };
    if let Some(response) = state
        .traffic
        .preflight(request.method(), &auth, Query::BOARD)
    {
        return response;
    }
    let points_board = match state.points() {
        Some(points) => points.leaderboard().await,
        None => None,
    };
    let native_board = state
        .service()
        .leaderboard(now, state.online_window_seconds())
        .await;
    let board = match (points_board, native_board) {
        (Some(points), Ok(native)) => Ok(pm_service::points::combine_leaderboards(points, &native)),
        (Some(points), Err(_)) => Ok(points),
        (None, native) => native,
    };
    match board {
        Ok(mut payload) => {
            state.service().redact_value(&mut payload);
            state.traffic.apply(
                request.method(),
                &auth,
                Query::BOARD,
                super::validated_json_response(&payload, request.headers()),
            )
        }
        Err(error) => ApiError::from(error).into_response(),
    }
}

/// `GET /api/verifiers` — authenticated verifier pool health summary (#1003).
pub async fn verifiers_pool(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    let auth = match state
        .service()
        .authorize(credentials(request.headers()), ReadRoute::Verifiers, now)
        .await
    {
        Ok(auth) => auth,
        Err(error) => return ApiError::from(error).into_response(),
    };
    if let Some(response) = state
        .traffic
        .preflight(request.method(), &auth, Query::VERIFIERS)
    {
        return response;
    }
    match state.service().cluster_verifiers(&auth, now).await {
        Ok(snapshot) => state.traffic.apply(
            request.method(),
            &auth,
            Query::VERIFIERS,
            snapshot_response(&snapshot, request.headers()),
        ),
        Err(error) => ApiError::from(error).into_response(),
    }
}

fn snapshot_response(snapshot: &LiveResponse, headers: &axum::http::HeaderMap) -> Response {
    conditional_body(&snapshot.etag, headers, || match snapshot.json_bytes() {
        Ok(bytes) => json_bytes(bytes),
        Err(error) => ApiError::from(error).into_response(),
    })
}
