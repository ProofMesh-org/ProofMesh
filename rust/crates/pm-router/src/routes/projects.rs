//! Opt-in project pilot. Never forward project bodies or member credentials
//! to the v3 fallback, including for unknown paths and disabled deployments.

mod extractors;
mod handlers;
mod listing;

use self::handlers::{
    bind, claim, create_project, create_work, delivery, dispatch_guard,
    force_release_dispatch_guard, knowledge_entry, project, record_knowledge, record_settlement,
    release_dispatch_guard, review, roster, submit, work,
};
use self::listing::{list_deliveries, list_knowledge, list_projects, list_work};
use crate::{
    traffic::{Principal, Query, Traffic},
    ApiError, AppState,
};
use axum::{
    extract::DefaultBodyLimit,
    http::{header, HeaderValue, Method},
    response::{IntoResponse, Response},
    routing::{get, post, put},
    Json, Router,
};
use pm_domain::{projects::ProjectAction, DomainError};
use pm_service::{auth::AuthContext, projects::ProjectApi};
use std::sync::Arc;

pub(crate) fn router(enabled: bool) -> Router<AppState> {
    let app = Router::new().fallback(|| async { ApiError::not_found("project_route_not_found") });
    if !enabled {
        return app;
    }
    app.route("/", get(list_projects).post(create_project))
        .route("/{project}", get(project))
        .route("/{project}/benches/{bench}", put(bind))
        .route("/{project}/work", get(list_work).post(create_work))
        .route("/{project}/work/{work}", get(work))
        .route("/{project}/work/{work}/claim", post(claim))
        .route(
            "/{project}/work/{work}/dispatch-guard",
            post(dispatch_guard),
        )
        .route(
            "/{project}/work/{work}/dispatch-guard/release",
            post(release_dispatch_guard),
        )
        .route(
            "/{project}/work/{work}/dispatch-guard/force-release",
            post(force_release_dispatch_guard),
        )
        .route("/{project}/work/{work}/deliveries", post(submit))
        .route("/{project}/deliveries", get(list_deliveries))
        .route("/{project}/deliveries/{delivery}", get(delivery))
        .route("/{project}/deliveries/{delivery}/review", post(review))
        .route(
            "/{project}/knowledge",
            get(list_knowledge).post(record_knowledge),
        )
        .route("/{project}/knowledge/{entry}", get(knowledge_entry))
        .route("/{project}/roster", get(roster))
        .route("/{project}/settlements", post(record_settlement))
        .layer(DefaultBodyLimit::max(128 * 1024))
}

struct Caller {
    auth: AuthContext,
    api: Arc<dyn ProjectApi>,
    method: Method,
    traffic: Arc<Traffic>,
    principal: Principal,
}

struct PlannerCaller(Caller);

struct AdminCaller(Caller);

struct Reader(Caller);

/// Host-admin-only GET extractor (used by `GET /{project}/roster` so only host
/// admins can resolve project member GitHub IDs/logins; `SEAM-05`).
struct AdminReader(Caller);

struct Input<T>(T);

fn public_error(error: DomainError) -> ApiError {
    match error {
        DomainError::Internal(_) => ApiError::internal("internal_error"),
        DomainError::ServiceUnavailable(code) if code == "host_maintenance" => {
            ApiError::service_unavailable("host_maintenance")
        }
        DomainError::ServiceUnavailable(_) => {
            ApiError::service_unavailable("project_service_unavailable")
        }
        other => other.into(),
    }
}

type Reply = Result<Response, ApiError>;

impl Caller {
    async fn run(self, project: &str, action: ProjectAction) -> Reply {
        if matches!(self.method, Method::GET | Method::HEAD) && action.is_read() {
            if let Some(response) =
                self.traffic
                    .preflight(&self.method, self.principal.clone(), Query::PROJECTS)
            {
                return Ok(response);
            }
        }
        let data = self
            .api
            .execute(&self.auth, project, action)
            .await
            .map_err(public_error)?;
        self.respond(data)
    }

    fn respond(self, data: serde_json::Value) -> Reply {
        let mut response = ([(header::CACHE_CONTROL, "no-store")], Json(data)).into_response();
        if matches!(self.method, Method::GET | Method::HEAD) {
            response.headers_mut().insert(
                header::VARY,
                HeaderValue::from_static("Authorization, Cookie"),
            );
            Ok(self
                .traffic
                .apply(&self.method, self.principal, Query::PROJECTS, response))
        } else {
            Ok(response)
        }
    }
}
