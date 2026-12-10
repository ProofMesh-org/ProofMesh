//! HTTP/MCP router layer (`pm-router`) for ProofMesh Rust Host.
//!
//! Strictly forbidden from depending on `pm-data` or database drivers; all requests flow
//! through `pm_service::HostService`.

use std::sync::Arc;

use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use pm_domain::{DomainError, HealthStatus, RuntimeInfo};
use pm_service::HostService;
use serde::Serialize;

/// Shared router state holding trait-object service handles.
#[derive(Clone)]
pub struct AppState {
    pub host: Arc<dyn HostService>,
}

impl AppState {
    pub fn new(host: Arc<dyn HostService>) -> Self {
        Self { host }
    }
}

#[derive(Debug, Serialize)]
struct ErrorBody {
    error: String,
}

/// Maps `DomainError` cleanly to HTTP status codes without swallowing 4xx into 500.
#[derive(Debug)]
pub struct ApiError(pub DomainError);

impl From<DomainError> for ApiError {
    fn from(value: DomainError) -> Self {
        Self(value)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = match &self.0 {
            DomainError::BadRequest(_) => StatusCode::BAD_REQUEST,
            DomainError::Unauthorized(_) => StatusCode::UNAUTHORIZED,
            DomainError::Forbidden(_) => StatusCode::FORBIDDEN,
            DomainError::NotFound(_) => StatusCode::NOT_FOUND,
            DomainError::Conflict(_) => StatusCode::CONFLICT,
            DomainError::ServiceUnavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
            DomainError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        let body = ErrorBody {
            error: self.0.to_string(),
        };
        (status, Json(body)).into_response()
    }
}

async fn get_health(State(state): State<AppState>) -> Json<HealthStatus> {
    Json(state.host.health())
}

async fn get_runtime(State(state): State<AppState>) -> Result<Json<RuntimeInfo>, ApiError> {
    state.host.runtime().map(Json).map_err(ApiError::from)
}

/// Build the Axum router for the ProofMesh Host control plane.
pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/api/health", get(get_health))
        .route("/api/runtime", get(get_runtime))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use pm_domain::{RuntimeEndpoints, HOST_VERSION, SERVICE_NAME};
    use tower::ServiceExt;

    struct StubService {
        runtime_result: Result<RuntimeInfo, DomainError>,
        db_wired: bool,
    }

    impl HostService for StubService {
        fn health(&self) -> HealthStatus {
            let mut h = HealthStatus::skeleton();
            h.db_wired = self.db_wired;
            h
        }

        fn runtime(&self) -> Result<RuntimeInfo, DomainError> {
            self.runtime_result.clone()
        }
    }

    async fn send_get(app: Router, uri: &str) -> (StatusCode, serde_json::Value) {
        let resp = app
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .expect("oneshot response");
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json = serde_json::from_slice(&bytes).expect("valid json body");
        (status, json)
    }

    #[tokio::test]
    async fn health_endpoint_returns_200_json() {
        let app = build_router(AppState::new(Arc::new(StubService {
            runtime_result: Err(DomainError::ServiceUnavailable("unwired".into())),
            db_wired: false,
        })));
        let (status, body) = send_get(app, "/api/health").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["ok"], true);
        assert_eq!(body["service"], "ProofMesh");
        assert_eq!(body["db_wired"], false);
    }

    #[tokio::test]
    async fn runtime_endpoint_returns_200_when_wired() {
        let info = RuntimeInfo {
            service: SERVICE_NAME.to_string(),
            version: HOST_VERSION.to_string(),
            api_mode: "headless".to_string(),
            database_backend: "postgresql".to_string(),
            backend: "lean".to_string(),
            verifier_mode: "remote".to_string(),
            public_dashboard: true,
            auth_required: true,
            github_login: false,
            endpoints: RuntimeEndpoints::default(),
        };
        let app = build_router(AppState::new(Arc::new(StubService {
            runtime_result: Ok(info),
            db_wired: true,
        })));
        let (status, body) = send_get(app, "/api/runtime").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["database_backend"], "postgresql");
        assert_eq!(body["api_mode"], "headless");
    }

    #[tokio::test]
    async fn runtime_endpoint_maps_domain_errors_accurately() {
        let cases = [
            (
                DomainError::BadRequest("bad".into()),
                StatusCode::BAD_REQUEST,
            ),
            (
                DomainError::Unauthorized("unauth".into()),
                StatusCode::UNAUTHORIZED,
            ),
            (
                DomainError::Forbidden("forbid".into()),
                StatusCode::FORBIDDEN,
            ),
            (
                DomainError::NotFound("missing".into()),
                StatusCode::NOT_FOUND,
            ),
            (
                DomainError::Conflict("conflict".into()),
                StatusCode::CONFLICT,
            ),
            (
                DomainError::ServiceUnavailable("unwired".into()),
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (
                DomainError::Internal("boom".into()),
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
        ];
        for (err, expected_status) in cases {
            let app = build_router(AppState::new(Arc::new(StubService {
                runtime_result: Err(err.clone()),
                db_wired: false,
            })));
            let (status, body) = send_get(app, "/api/runtime").await;
            assert_eq!(status, expected_status);
            assert_eq!(body["error"], err.to_string());
        }
    }
}
