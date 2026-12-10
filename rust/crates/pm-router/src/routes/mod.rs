//! Route selection, authorization and fallback dispatch.

mod health;
mod live;
mod tasks;

use std::{sync::Arc, time::Instant};

use axum::{
    body::Body,
    extract::State,
    http::{HeaderMap, Method, Request},
    response::{IntoResponse, Response},
};
use pm_domain::DomainError;
use pm_service::auth::ReadRoute;

use crate::{
    extract::{credentials, now_seconds, parse_query, raw_public_zero},
    ApiError, AppState, Fallback, RouteKey,
};

pub(super) async fn dispatch(
    State(state): State<AppState>,
    mut request: Request<Body>,
) -> Response {
    let started_at = Instant::now();
    let request_id = crate::middleware::new_request_id();
    crate::middleware::attach_request_id(request.headers_mut(), &request_id);
    let method = request.method().as_str().to_owned();
    let path = request.uri().path().to_owned();
    let route = route_for_request(&request).filter(|key| state.options.routes.contains(*key));

    let (mut response, rust_owned, no_fallback) = if let Some(key) = route {
        let query = request.uri().query().unwrap_or("").to_owned();
        let headers = request.headers().clone();
        let result = crate::middleware::with_timeout(
            state.options.request_timeout,
            handle(&state, key, &query, &headers),
        )
        .await;
        let response = match result {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => error.into_response(),
            Err(_) => ApiError(DomainError::ServiceUnavailable(
                "Phase 1 request timed out".into(),
            ))
            .into_response(),
        };
        (response, true, false)
    } else {
        let no_fallback = state.options.fallback.is_none();
        let response = fallback_or_503(state.options.fallback.as_ref(), request).await;
        (response, false, no_fallback)
    };

    crate::middleware::secure_headers(response.headers_mut(), &request_id);
    if no_fallback
        || (rust_owned
            && !response
                .headers()
                .contains_key(axum::http::header::CACHE_CONTROL))
    {
        crate::middleware::set_no_store(response.headers_mut());
    }
    crate::middleware::log_request(&request_id, &method, &path, response.status(), started_at);
    response
}

fn route_for_request(request: &Request<Body>) -> Option<RouteKey> {
    if request.method() != Method::GET {
        return None;
    }
    match request.uri().path() {
        "/api/health" => Some(RouteKey::Health),
        "/api/runtime" => Some(RouteKey::Runtime),
        "/api/cluster/live" => Some(RouteKey::Live),
        "/api/models/tiers" => Some(RouteKey::Tiers),
        "/api/site-notices" => Some(RouteKey::Notices),
        "/api/tasks" => Some(RouteKey::Tasks),
        _ => None,
    }
}

async fn fallback_or_503(fallback: Option<&Arc<dyn Fallback>>, request: Request<Body>) -> Response {
    if let Some(fallback) = fallback {
        fallback.call(request).await
    } else {
        ApiError(DomainError::ServiceUnavailable(
            "Python Host fallback is not configured".into(),
        ))
        .into_response()
    }
}

async fn handle(
    state: &AppState,
    key: RouteKey,
    query: &str,
    headers: &HeaderMap,
) -> Result<Response, ApiError> {
    let now = now_seconds();
    let bearer = credentials(headers, state.options.github_cookie_auth);
    let route = match key {
        RouteKey::Health => ReadRoute::Health,
        RouteKey::Runtime => ReadRoute::Runtime,
        RouteKey::Live => {
            if raw_public_zero(query) {
                ReadRoute::PrivateLive
            } else {
                ReadRoute::PublicLive
            }
        }
        RouteKey::Tiers => ReadRoute::ModelTiers,
        RouteKey::Notices => ReadRoute::SiteNotices,
        RouteKey::Tasks => ReadRoute::Tasks,
        RouteKey::None => unreachable!(),
    };
    let auth = state
        .service
        .authorize(bearer.as_deref(), route, now)
        .await?;
    let params = parse_query(query)?;

    match key {
        RouteKey::Health => health::health(state, &auth, &params).await,
        RouteKey::Runtime => health::runtime(state, &params),
        RouteKey::Live => live::cluster_live(state, &auth, &params, now, headers).await,
        RouteKey::Tiers => live::model_tiers(state, &auth, &params),
        RouteKey::Notices => live::site_notices(state, &auth, &params, now).await,
        RouteKey::Tasks => tasks::list_tasks(state, &auth, &params, now).await,
        RouteKey::None => unreachable!(),
    }
}
