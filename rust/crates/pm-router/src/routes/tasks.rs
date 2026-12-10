//! Authenticated task catalogue read route.

use axum::{http::StatusCode, response::Response};
use pm_domain::TaskQuery;
use pm_service::auth::AuthContext;
use serde_json::Value;

use crate::{middleware::json_response, ApiError, AppState};

pub(super) async fn list_tasks(
    state: &AppState,
    auth: &AuthContext,
    params: &[(String, Vec<String>)],
    now: f64,
) -> Result<Response, ApiError> {
    let pairs = params.iter().flat_map(|(key, values)| {
        values
            .iter()
            .map(move |value| (key.as_str(), value.as_str()))
    });
    let query = TaskQuery::parse(pairs)?;
    let tasks: Vec<Value> = state.service.list_tasks(auth, now, query).await?;
    Ok(json_response(StatusCode::OK, Value::Array(tasks)))
}
