use super::{public_error, Caller, Reply};
use crate::{traffic::Query, ApiError, AppState};
use axum::{
    extract::{FromRequestParts, Path},
    http::request::Parts,
};
use pm_domain::projects::{ProjectAction, ProjectPage};
use pm_service::auth::ReadRoute;
use serde::Deserialize;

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

pub(super) struct Listing {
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

pub(super) async fn list_projects(list: Listing) -> Reply {
    if list.claimable.is_some()
        || list.pending.is_some()
        || list.kind.is_some()
        || list.tag.is_some()
        || list.q.is_some()
    {
        return Err(ApiError::bad_request("invalid_project_query"));
    }
    let c = list.caller;
    if let Some(response) = c
        .traffic
        .preflight(&c.method, c.principal.clone(), Query::PROJECTS)
    {
        return Ok(response);
    }
    let data = c
        .api
        .list_projects(&c.auth, list.page)
        .await
        .map_err(public_error)?;
    c.respond(data)
}

pub(super) async fn list_work(list: Listing, Path(p): Path<String>) -> Reply {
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

pub(super) async fn list_deliveries(list: Listing, Path(p): Path<String>) -> Reply {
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

pub(super) async fn list_knowledge(list: Listing, Path(p): Path<String>) -> Reply {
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
