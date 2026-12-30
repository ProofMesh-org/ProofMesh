use super::{member_context, traffic_test_config, TrafficMode};
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use http_body_util::BodyExt;
use pm_domain::{
    projects::{ProjectAction, ProjectPage},
    DomainError, RuntimeEndpoints, RuntimeInfo, TaskQuery,
};
use pm_service::auth::{AuthContext, Credentials, ReadRoute};
use pm_service::live::LiveSnapshot;
use pm_service::projects::ProjectApi;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tower::ServiceExt;

pub(super) struct CountingReadService {
    pub(super) calls: Arc<AtomicUsize>,
}

fn read_auth(credentials: Credentials<'_>, route: ReadRoute) -> Result<AuthContext, DomainError> {
    let auth = match credentials {
        Credentials::Bearer("member") => member_context("Ada", "prover"),
        Credentials::Bearer("planner") => member_context("PlanA", "planner"),
        Credentials::Bearer("verifier") => member_context("Vera", "draft_verifier"),
        _ => AuthContext::default(),
    };
    auth.authorize(route)?;
    Ok(auth)
}

#[async_trait::async_trait]
impl crate::ReadService for CountingReadService {
    fn runtime(&self) -> Result<RuntimeInfo, DomainError> {
        Ok(RuntimeInfo {
            service: "test".into(),
            version: "test".into(),
            api_mode: "test".into(),
            database_backend: "test".into(),
            backend: "test".into(),
            verifier_mode: "test".into(),
            public_dashboard: true,
            auth_required: true,
            github_login: false,
            endpoints: RuntimeEndpoints::default(),
        })
    }

    async fn authorize(
        &self,
        credentials: Credentials<'_>,
        route: ReadRoute,
        _now: f64,
    ) -> Result<AuthContext, DomainError> {
        read_auth(credentials, route)
    }

    async fn health(&self, _auth: &AuthContext) -> Result<Value, DomainError> {
        Ok(json!({"ok": true}))
    }

    fn model_tiers(
        &self,
        _auth: &AuthContext,
        _model_id: Option<&str>,
    ) -> Result<Value, DomainError> {
        Ok(json!({}))
    }

    async fn cluster_live(
        &self,
        _auth: &AuthContext,
        _now: f64,
        _public: bool,
        _host_started_at: Option<f64>,
        _online_window_seconds: f64,
        _sections: pm_service::live::LiveSections,
    ) -> Result<crate::LiveResponse, DomainError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(LiveSnapshot {
            etag: crate::weak_etag(b"traffic-live"),
            payload: json!({"live": true}),
        }
        .into())
    }

    async fn leaderboard(
        &self,
        _now: f64,
        _online_window_seconds: f64,
    ) -> Result<Value, DomainError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(json!({"leaderboard": true}))
    }

    async fn cluster_verifiers(
        &self,
        _auth: &AuthContext,
        _now: f64,
    ) -> Result<crate::LiveResponse, DomainError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(LiveSnapshot {
            etag: crate::weak_etag(b"traffic-verifiers"),
            payload: json!({"verifiers": true}),
        }
        .into())
    }

    async fn site_notices(
        &self,
        _auth: &AuthContext,
        _now: f64,
        _after_id: Option<&str>,
        _unread: Option<&str>,
    ) -> Result<Value, DomainError> {
        Ok(json!({}))
    }

    async fn list_tasks(
        &self,
        _auth: &AuthContext,
        _now: f64,
        _query: TaskQuery,
    ) -> Result<Vec<Value>, DomainError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(vec![json!({"task_id": "T-1"})])
    }

    async fn task_tree(
        &self,
        _auth: &AuthContext,
        _now: f64,
        _task_id: &str,
        _query: &pm_domain::TaskTreeQuery,
    ) -> Result<Value, DomainError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(json!({"items":[]}))
    }

    async fn node_detail(
        &self,
        _auth: &AuthContext,
        _task_id: &str,
        _node_id: &str,
    ) -> Result<Value, DomainError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(json!({"node": true}))
    }

    async fn task_overview(
        &self,
        _auth: &AuthContext,
        _now: f64,
        task_id: &str,
    ) -> Result<Value, DomainError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(json!({"task_id": task_id}))
    }

    async fn dispatch_queue(
        &self,
        _auth: &AuthContext,
        _now: f64,
        _query: &pm_service::dispatch::DispatchQuery,
    ) -> Result<Value, DomainError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(json!({"queue": []}))
    }
}

pub(super) async fn call_router(
    app: &axum::Router,
    uri: &str,
    token: Option<&str>,
) -> (StatusCode, axum::http::HeaderMap) {
    let mut builder = Request::builder().uri(uri);
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let response = app
        .clone()
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap();
    (response.status(), response.headers().clone())
}

pub(super) async fn call_router_json(
    app: &axum::Router,
    uri: &str,
    token: Option<&str>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().uri(uri);
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let response = app
        .clone()
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&body).unwrap())
}

pub(super) fn read_app(
    routes: &[crate::RouteGroup],
    mode: TrafficMode,
) -> (axum::Router, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let service: Arc<dyn crate::ReadService> = Arc::new(CountingReadService {
        calls: calls.clone(),
    });
    let state = crate::AppState::new(service)
        .with_routes(routes.iter().copied().collect())
        .with_traffic(traffic_test_config(mode));
    (crate::build_router(state), calls)
}

pub(super) struct CountingProjectApi {
    pub(super) calls: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl ProjectApi for CountingProjectApi {
    async fn list_projects(
        &self,
        _auth: &AuthContext,
        _page: ProjectPage,
    ) -> Result<Value, DomainError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(json!({"projects": []}))
    }

    async fn execute(
        &self,
        _auth: &AuthContext,
        _project: &str,
        _action: ProjectAction,
    ) -> Result<Value, DomainError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(json!({}))
    }
}

pub(super) fn public_app(hops: usize) -> (axum::Router, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let state = crate::AppState::new(Arc::new(CountingReadService {
        calls: calls.clone(),
    }))
    .with_projects(Some(Arc::new(CountingProjectApi {
        calls: calls.clone(),
    })))
    .with_routes(
        [crate::RouteGroup::ClusterLive, crate::RouteGroup::Projects]
            .into_iter()
            .collect(),
    )
    .with_trust_proxy_hops(hops)
    .with_traffic(traffic_test_config(TrafficMode::Enforce));
    (crate::build_router(state), calls)
}

pub(super) const LIVE: &str = "/api/cluster/live?public=1";

pub(super) async fn public_read(
    app: &axum::Router,
    uri: &str,
    peer: &str,
    xff: &[&str],
) -> StatusCode {
    use axum::extract::ConnectInfo;
    use std::net::SocketAddr;
    let mut request = Request::builder()
        .uri(uri)
        .extension(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
    for value in xff {
        request = request.header("x-forwarded-for", *value);
    }
    app.clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap()
        .status()
}
