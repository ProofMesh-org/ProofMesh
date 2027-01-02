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
use crate::live_response::TaskPage;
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
    let task_page = match TaskPage::parse(&pairs) {
        Ok(page) => page,
        Err(error) => return error.into_response(),
    };
    let sections = if query_value(&pairs, "view") == Some("online") {
        pm_service::live::LiveSections::Online
    } else {
        let omit = query_value(&pairs, "omit").unwrap_or_default();
        let includes = |section| !omit.split(',').any(|s| s == section);
        let filters = pairs
            .iter()
            .filter(|(key, _)| {
                matches!(
                    key.as_str(),
                    "topic" | "include_internal" | "include_archived"
                )
            })
            .map(|(key, value)| (key.as_str(), value.as_str()));
        let catalogue = match pm_domain::TaskQuery::parse(filters) {
            Ok(query) => query.scope,
            Err(error) => return ApiError::from(error).into_response(),
        };
        pm_service::live::LiveSections::Dashboard {
            catalogue,
            tasks_summary: includes("tasks_summary"),
            leaderboards: task_page.is_none() && includes("leaderboards"),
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
            let mut response = if let Some(page) = task_page {
                match snapshot.task_page(page, public).await {
                    Ok(payload) => super::tasks::catalog_response(&payload, &auth, &request),
                    Err(error) => return ApiError::from(error).into_response(),
                }
            } else {
                snapshot_response(&snapshot, request.headers())
            };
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
        Ok(payload) => super::validated_json_response(&payload, request.headers()),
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
        Ok(payload) => super::validated_json_response(&payload, request.headers()),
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
    let pairs = match parse_pairs(request.uri()) {
        Ok(pairs) => pairs,
        Err(error) => return error.into_response(),
    };
    let historical_only = match query_value(&pairs, "scope") {
        None | Some("season") => false,
        Some("historical" | "legacy" | "all_time") => true,
        Some(_) => return ApiError::bad_request("invalid_leaderboard_scope").into_response(),
    };
    let member_filter = query_value(&pairs, "member").filter(|value| !value.trim().is_empty());
    let limit = match query_value(&pairs, "limit") {
        None => None,
        Some(raw) => match raw.trim().parse::<usize>() {
            Ok(n) if (1..=1000).contains(&n) => Some(n),
            _ => return ApiError::bad_request("invalid_leaderboard_limit").into_response(),
        },
    };
    if let Some(response) = state
        .traffic
        .preflight(request.method(), &auth, Query::BOARD)
    {
        return response;
    }
    let board = load_leaderboard(&state, now, historical_only, member_filter).await;
    match board {
        Ok(mut payload) => {
            if let Some(limit) = limit {
                if let Some(members) = payload
                    .get_mut("members")
                    .and_then(serde_json::Value::as_array_mut)
                {
                    let total = members.len();
                    members.truncate(limit);
                    payload["members_total"] = serde_json::json!(total);
                }
            }
            state.service().redact_value(&mut payload);
            if let Some(profiles) = state.profiles() {
                profiles.mark_public(&mut payload).await;
            }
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

fn extract_season_member(board: &serde_json::Value, target_member: &str) -> serde_json::Value {
    let needle = target_member.trim();
    let members = board["members"].as_array();
    let total = members.map_or(0, Vec::len);
    let summary = members.and_then(|rows| {
        rows.iter().enumerate().find_map(|(idx, row)| {
            let name = row["member"].as_str()?.trim();
            if !name.eq_ignore_ascii_case(needle) {
                return None;
            }
            let mut obj = row.as_object()?.clone();
            obj.insert("rank".to_string(), serde_json::json!(idx + 1));
            Some(serde_json::Value::Object(obj))
        })
    });
    let mut out = serde_json::json!({
        "scoring_source": board.get("scoring_source").cloned().unwrap_or_else(|| serde_json::json!("legacy")),
        "tasks_total": board.get("tasks_total").cloned().unwrap_or_else(|| serde_json::json!(0)),
        "tasks_merged": board.get("tasks_merged").cloned().unwrap_or_else(|| serde_json::json!(0)),
        "members_total": total,
        "member_summary": summary,
    });
    for key in [
        "historical_available",
        "historical_members_total",
        "reward_highlights",
        "scoring_formula",
    ] {
        if let Some(value) = board.get(key) {
            out[key] = value.clone();
        }
    }
    out
}

/// Share the season choice and native fallback with the profile rank.
pub(super) async fn load_leaderboard(
    state: &AppState,
    now: f64,
    historical_only: bool,
    member_filter: Option<&str>,
) -> Result<serde_json::Value, pm_domain::DomainError> {
    let points_fut = async {
        if historical_only {
            None
        } else {
            match state.points() {
                Some(points) => points.leaderboard().await,
                None => None,
            }
        }
    };
    let native_fut = state
        .service()
        .leaderboard(now, state.online_window_seconds());
    let (points_board, native_board) = tokio::join!(points_fut, native_fut);
    match (points_board, native_board, historical_only, member_filter) {
        (_, Ok(native), true, Some(target)) => Ok(pm_service::points::extract_historical_member(
            &native, target,
        )),
        (Some(points), Ok(native), false, Some(target)) => {
            let combined = pm_service::points::combine_leaderboards(points, &native);
            Ok(extract_season_member(&combined, target))
        }
        (Some(points), Err(_), false, Some(target)) => Ok(extract_season_member(&points, target)),
        (None, Ok(native), false, Some(target)) => Ok(extract_season_member(&native, target)),
        (Some(points), Ok(native), _, None) => {
            Ok(pm_service::points::combine_leaderboards(points, &native))
        }
        (Some(points), Err(_), _, None) => Ok(points),
        (None, native, _, None) => native,
        (_, Err(error), _, Some(_)) => Err(error),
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
