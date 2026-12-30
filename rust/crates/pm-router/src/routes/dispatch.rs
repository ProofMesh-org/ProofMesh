//! `GET /api/dispatch/queue` — the cross-task dispatch queue (#416 E).
//!
//! Retired contract: any authenticated role reads the queue (the old route sat
//! in the authenticated dispatch without an extra role gate); the query is a
//! strict whitelist and every bound is validated by `DispatchQuery::parse`.

use axum::extract::{Request, State};
use axum::response::{IntoResponse, Response};
use pm_domain::DomainError;
use pm_service::auth::ReadRoute;

use crate::error::ApiError;
use crate::extract::{credentials, now_seconds, parse_pairs, query_value};

use crate::traffic::Query;
use crate::AppState;

pub async fn queue(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    let credential = credentials(request.headers());
    let auth = match state
        .service()
        .authorize(credential, ReadRoute::DispatchQueue, now)
        .await
    {
        Ok(auth) => auth,
        Err(error) => return ApiError::from(error).into_response(),
    };
    let pairs = match parse_pairs(request.uri()) {
        Ok(pairs) => pairs,
        Err(error) => return error.into_response(),
    };
    let mut required_tags = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for (key, value) in &pairs {
        if key == "required_tags" {
            required_tags.push(value.clone());
            continue;
        }
        if !seen.insert(key)
            || !matches!(
                key.as_str(),
                "model_family" | "limit" | "model_id" | "ready_only"
            )
        {
            return ApiError::from(DomainError::BadRequest(
                "invalid dispatch queue query".into(),
            ))
            .into_response();
        }
    }
    let value = |key: &str| query_value(&pairs, key);
    let query = match pm_service::dispatch::DispatchQuery::parse(
        value("model_family"),
        required_tags,
        value("limit"),
        value("model_id"),
        value("ready_only"),
    ) {
        Ok(query) => query,
        Err(error) => return ApiError::from(error).into_response(),
    };
    if let Some(response) = state
        .traffic
        .preflight(request.method(), &auth, Query::QUEUE)
    {
        return response;
    }
    match state.service().dispatch_queue(&auth, now, &query).await {
        Ok(mut payload) => {
            let response =
                if super::tasks::add_reward_quotes(&state, &auth, &mut payload, now).await {
                    super::json_response(&payload)
                } else {
                    super::validated_json_response(&payload, request.headers())
                };
            state
                .traffic
                .apply(request.method(), &auth, Query::QUEUE, response)
        }
        Err(error) => ApiError::from(error).into_response(),
    }
}
