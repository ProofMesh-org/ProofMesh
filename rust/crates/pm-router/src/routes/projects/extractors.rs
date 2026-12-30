use super::{public_error, AdminCaller, AdminReader, Caller, Input, PlannerCaller, Reader};
use crate::{credentials, now_seconds, routes::github, traffic::Principal, ApiError, AppState};
use axum::{
    extract::{FromRequest, FromRequestParts, Request},
    http::{request::Parts, StatusCode},
    Json,
};
use pm_service::auth::{AuthContext, ReadRoute};
use serde::de::DeserializeOwned;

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
        github::same_origin_headers(state, &parts.headers)?;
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

impl FromRequestParts<AppState> for AdminReader {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let caller = Caller::authenticated(parts, state, ReadRoute::Tasks).await?;
        if caller.auth.instance_enabled.is_some() || !caller.auth.is_host_admin() {
            return Err(ApiError::forbidden("admin_required"));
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
        github::same_origin_headers(state, &parts.headers)?;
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

    pub(super) async fn authenticated(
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
            principal: Principal::for_request(
                &auth,
                &parts.extensions,
                &parts.headers,
                state.trust_proxy_hops,
            ),
            auth,
            api,
            method: parts.method.clone(),
            traffic: state.traffic.clone(),
        })
    }
}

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
