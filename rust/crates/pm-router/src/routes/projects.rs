//! Opt-in project pilot. Never forward project bodies or member credentials
//! to the v3 fallback, including for unknown paths and disabled deployments.
use crate::{
    credentials, now_seconds,
    traffic::{Query, Traffic},
    ApiError, AppState,
};
use axum::{
    extract::{DefaultBodyLimit, FromRequest, FromRequestParts, Path, Request},
    http::{header, request::Parts, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post, put},
    Json, Router,
};
use pm_domain::{
    projects::{
        Binding, Claim, DispatchGuard, NewKnowledgeEntry, NewWork, ProjectAction, ProjectPage,
        ProjectVisibility, Review, SettlementEvent, Submission,
    },
    DomainError,
};
use pm_service::{
    auth::{AuthContext, ReadRoute},
    projects::ProjectApi,
};
use serde::{de::DeserializeOwned, Deserialize};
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
}

struct PlannerCaller(Caller);

struct AdminCaller(Caller);

struct Reader(Caller);

/// Authenticated named-member GET extractor (used by `GET /{project}/roster`
/// so anonymous callers never observe linked member GitHub IDs/logins even on
/// `visibility='public'` projects; `SEAM-05`).
struct MemberReader(Caller);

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

impl FromRequestParts<AppState> for Caller {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        Caller::from_write_parts(parts, state, false).await
    }
}

impl FromRequestParts<AppState> for PlannerCaller {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        Caller::from_write_parts(parts, state, true).await.map(Self)
    }
}

impl FromRequestParts<AppState> for AdminCaller {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let auth = Caller::authorize(parts, state, ReadRoute::Tasks).await?;
        super::github::same_origin_headers(state, &parts.headers)?;
        let caller = Caller::from_auth(parts, state, auth)?;
        if caller.auth.instance_enabled.is_some() || !caller.auth.is_host_admin() {
            return Err(ApiError::forbidden("admin_required"));
        }
        if parts.uri.query().is_some() {
            return Err(ApiError::bad_request("unexpected_query"));
        }
        Ok(Self(caller))
    }
}

impl FromRequestParts<AppState> for Reader {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let caller = Caller::authenticated(parts, state, ReadRoute::ProjectsRead).await?;
        if parts.uri.query().is_some() {
            return Err(ApiError::bad_request("unexpected_query"));
        }
        Ok(Self(caller))
    }
}

impl FromRequestParts<AppState> for MemberReader {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let caller = Caller::authenticated(parts, state, ReadRoute::Tasks).await?;
        if caller.auth.member_id.as_deref().is_none_or(str::is_empty) {
            return Err(ApiError::forbidden("named_member_required"));
        }
        if parts.uri.query().is_some() {
            return Err(ApiError::bad_request("unexpected_query"));
        }
        Ok(Self(caller))
    }
}

impl Caller {
    async fn from_write_parts(
        parts: &mut Parts,
        state: &AppState,
        require_planner: bool,
    ) -> Result<Self, ApiError> {
        let auth = Self::authorize(parts, state, ReadRoute::Tasks).await?;
        super::github::same_origin_headers(state, &parts.headers)?;
        let caller = Self::from_auth(parts, state, auth)?;
        if caller.auth.member_id.as_deref().is_none_or(str::is_empty) {
            return Err(ApiError::forbidden("named_member_required"));
        }
        if require_planner {
            caller.auth.to_planner_actor().map_err(public_error)?;
        }
        if parts.uri.query().is_some() {
            return Err(ApiError::bad_request("unexpected_query"));
        }
        Ok(caller)
    }

    async fn authenticated(
        parts: &Parts,
        state: &AppState,
        route: ReadRoute,
    ) -> Result<Self, ApiError> {
        let auth = Self::authorize(parts, state, route).await?;
        Self::from_auth(parts, state, auth)
    }

    async fn authorize(
        parts: &Parts,
        state: &AppState,
        route: ReadRoute,
    ) -> Result<AuthContext, ApiError> {
        state
            .service()
            .authorize(credentials(&parts.headers), route, now_seconds())
            .await
            .map_err(public_error)
    }

    fn from_auth(parts: &Parts, state: &AppState, auth: AuthContext) -> Result<Self, ApiError> {
        let api = state
            .projects
            .clone()
            .ok_or_else(|| ApiError::service_unavailable("project_service_unavailable"))?;
        Ok(Self {
            auth,
            api,
            method: parts.method.clone(),
            traffic: state.traffic.clone(),
        })
    }
}

struct Input<T>(T);

impl<T: DeserializeOwned> FromRequest<AppState> for Input<T> {
    type Rejection = ApiError;
    async fn from_request(req: Request, state: &AppState) -> Result<Self, ApiError> {
        Json::<T>::from_request(req, state)
            .await
            .map(|Json(body)| Self(body))
            .map_err(|err| match err.status() {
                StatusCode::PAYLOAD_TOO_LARGE => {
                    ApiError::payload_too_large("project_body_too_large")
                }
                StatusCode::UNSUPPORTED_MEDIA_TYPE => ApiError::new(err.status(), "expected_json"),
                _ => ApiError::bad_request("invalid_project_json"),
            })
    }
}

type Reply = Result<Response, ApiError>;

impl Caller {
    async fn run(self, project: &str, action: ProjectAction) -> Reply {
        if matches!(self.method, Method::GET | Method::HEAD) && action.is_read() {
            if let Some(response) =
                self.traffic
                    .preflight(&self.method, &self.auth, Query::PROJECTS)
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
                .apply(&self.method, &self.auth, Query::PROJECTS, response))
        } else {
            Ok(response)
        }
    }
}

// Only the four collection reads accept a query. Detail reads use Reader and
// writes continue to use the strict Caller extractor, even on a shared route.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    limit: Option<u16>,
    after: Option<String>,
    claimable: Option<bool>,
    pending: Option<bool>,
    kind: Option<String>,
    tag: Option<String>,
    q: Option<String>,
}

struct Listing {
    caller: Caller,
    page: ProjectPage,
    claimable: Option<bool>,
    pending: Option<bool>,
    kind: Option<String>,
    tag: Option<String>,
    q: Option<String>,
}

impl FromRequestParts<AppState> for Listing {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let caller = Caller::authenticated(parts, state, ReadRoute::ProjectsRead).await?;
        let axum::extract::Query(q) =
            axum::extract::Query::<ListQuery>::try_from_uri(&parts.uri)
                .map_err(|_| ApiError::bad_request("invalid_project_query"))?;
        let page = ProjectPage::new(q.limit.unwrap_or(20), q.after).map_err(public_error)?;
        Ok(Listing {
            caller,
            page,
            claimable: q.claimable,
            pending: q.pending,
            kind: q.kind,
            tag: q.tag,
            q: q.q,
        })
    }
}

async fn list_projects(list: Listing) -> Reply {
    if list.claimable.is_some()
        || list.pending.is_some()
        || list.kind.is_some()
        || list.tag.is_some()
        || list.q.is_some()
    {
        return Err(ApiError::bad_request("invalid_project_query"));
    }
    let c = list.caller;
    if let Some(response) = c.traffic.preflight(&c.method, &c.auth, Query::PROJECTS) {
        return Ok(response);
    }
    let data = c
        .api
        .list_projects(&c.auth, list.page)
        .await
        .map_err(public_error)?;
    c.respond(data)
}

async fn list_work(list: Listing, Path(p): Path<String>) -> Reply {
    if list.pending.is_some() || list.kind.is_some() || list.tag.is_some() || list.q.is_some() {
        return Err(ApiError::bad_request("invalid_project_query"));
    }
    list.caller
        .run(
            &p,
            ProjectAction::ListWork {
                page: list.page,
                claimable_only: list.claimable.unwrap_or(false),
            },
        )
        .await
}

async fn list_deliveries(list: Listing, Path(p): Path<String>) -> Reply {
    if list.claimable.is_some() || list.kind.is_some() || list.tag.is_some() || list.q.is_some() {
        return Err(ApiError::bad_request("invalid_project_query"));
    }
    list.caller
        .run(
            &p,
            ProjectAction::ListDeliveries {
                page: list.page,
                pending_only: list.pending.unwrap_or(false),
            },
        )
        .await
}

async fn list_knowledge(list: Listing, Path(p): Path<String>) -> Reply {
    if list.claimable.is_some() || list.pending.is_some() {
        return Err(ApiError::bad_request("invalid_project_query"));
    }
    list.caller
        .run(
            &p,
            ProjectAction::ListKnowledge {
                page: list.page,
                kind: list.kind,
                tag: list.tag,
                query: list.q,
            },
        )
        .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateProject {
    project_id: String,
    title: String,
    #[serde(default)]
    members: Vec<String>,
    #[serde(default)]
    visibility: ProjectVisibility,
}

async fn create_project(
    PlannerCaller(c): PlannerCaller,
    Input(input): Input<CreateProject>,
) -> Reply {
    c.run(
        &input.project_id,
        ProjectAction::Create {
            title: input.title,
            members: input.members,
            visibility: input.visibility,
        },
    )
    .await
}
async fn project(Reader(c): Reader, Path(p): Path<String>) -> Reply {
    c.run(&p, ProjectAction::Inspect).await
}
async fn bind(
    PlannerCaller(c): PlannerCaller,
    Path((p, b)): Path<(String, String)>,
    Input(input): Input<Binding>,
) -> Reply {
    c.run(&p, ProjectAction::Bind(b, input)).await
}
async fn create_work(
    PlannerCaller(c): PlannerCaller,
    Path(p): Path<String>,
    Input(input): Input<NewWork>,
) -> Reply {
    c.run(&p, ProjectAction::CreateWork(input)).await
}
async fn work(Reader(c): Reader, Path((p, w)): Path<(String, String)>) -> Reply {
    c.run(&p, ProjectAction::Work(w)).await
}
async fn claim(
    c: Caller,
    Path((p, w)): Path<(String, String)>,
    Input(input): Input<Claim>,
) -> Reply {
    c.run(&p, ProjectAction::Claim(w, input)).await
}
async fn dispatch_guard(
    c: Caller,
    Path((p, w)): Path<(String, String)>,
    Input(input): Input<DispatchGuard>,
) -> Reply {
    c.run(&p, ProjectAction::DispatchGuard(w, input)).await
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReleaseGuard {
    guard_id: String,
}
async fn release_dispatch_guard(
    c: Caller,
    Path((p, w)): Path<(String, String)>,
    Input(input): Input<ReleaseGuard>,
) -> Reply {
    c.run(&p, ProjectAction::ReleaseDispatchGuard(w, input.guard_id))
        .await
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ForceReleaseGuard {
    #[serde(default)]
    guard_id: Option<String>,
    reason: String,
}
async fn force_release_dispatch_guard(
    AdminCaller(c): AdminCaller,
    Path((p, w)): Path<(String, String)>,
    Input(input): Input<ForceReleaseGuard>,
) -> Reply {
    c.run(
        &p,
        ProjectAction::ForceReleaseDispatchGuard {
            work_id: w,
            guard_id: input.guard_id,
            reason: input.reason,
        },
    )
    .await
}
async fn submit(
    c: Caller,
    Path((p, w)): Path<(String, String)>,
    Input(input): Input<Submission>,
) -> Reply {
    c.run(&p, ProjectAction::Submit(w, input)).await
}
async fn delivery(Reader(c): Reader, Path((p, d)): Path<(String, String)>) -> Reply {
    c.run(&p, ProjectAction::Delivery(d)).await
}
async fn review(
    PlannerCaller(c): PlannerCaller,
    Path((p, d)): Path<(String, String)>,
    Input(input): Input<Review>,
) -> Reply {
    c.run(&p, ProjectAction::Review(d, input)).await
}

async fn knowledge_entry(Reader(c): Reader, Path((p, entry)): Path<(String, String)>) -> Reply {
    c.run(&p, ProjectAction::Knowledge(entry)).await
}

async fn record_knowledge(
    PlannerCaller(c): PlannerCaller,
    Path(p): Path<String>,
    Input(input): Input<NewKnowledgeEntry>,
) -> Reply {
    c.run(&p, ProjectAction::RecordKnowledge(input)).await
}

async fn roster(MemberReader(c): MemberReader, Path(p): Path<String>) -> Reply {
    c.run(&p, ProjectAction::Roster).await
}

async fn record_settlement(
    c: Caller,
    Path(p): Path<String>,
    Input(input): Input<SettlementEvent>,
) -> Reply {
    c.run(&p, ProjectAction::RecordSettlement(input)).await
}
