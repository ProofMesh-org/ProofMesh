//! `GET /metrics` — Prometheus text exposition endpoint.
//!
//! Enforces the Python Host's admin-only credential policy (`401` anonymous,
//! `403` non-admin / instance token) and returns canonical `text/plain; version=0.0.4`.

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use pm_domain::PROMETHEUS_CONTENT_TYPE;
use pm_service::auth::ReadRoute;

use crate::error::ApiError;
use crate::extract::{credentials, now_seconds};
use crate::AppState;

pub async fn handler(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    let credential = credentials(request.headers());
    if let Err(error) = state
        .service()
        .authorize(credential, ReadRoute::Metrics, now)
        .await
    {
        return ApiError::from(error).into_response();
    }

    let Some(metrics) = state.metrics() else {
        return ApiError::service_unavailable("metrics_service_not_wired").into_response();
    };

    match metrics.render_metrics(now).await {
        Ok(mut body) => {
            state.traffic.append_metrics(&mut body);
            let mut response = Response::new(Body::from(body));
            *response.status_mut() = StatusCode::OK;
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static(PROMETHEUS_CONTENT_TYPE),
            );
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            response
        }
        Err(error) => ApiError::from(error).into_response(),
    }
}
