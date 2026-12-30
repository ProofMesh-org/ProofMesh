//! Admin model directory API, delegated through the runtime settings service.

use axum::extract::{Path, Request, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;

use crate::error::ApiError;
use crate::extract::now_seconds;
use crate::routes::json_response;
use crate::AppState;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelTierPayload {
    tier: String,
    aliases: Vec<String>,
}

/// `GET /api/admin/model-tiers`: global catalog only (member rules are excluded).
pub async fn admin_model_tiers(State(state): State<AppState>, request: Request) -> Response {
    if let Err(error) =
        super::account::authorize_admin(&state, request.headers(), now_seconds()).await
    {
        return error.into_response();
    }
    match super::account::require_settings_service(&state) {
        Ok(service) => json_response(&service.admin_model_tiers()),
        Err(error) => error.into_response(),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteCondition {
    version: String,
}

/// Whole-row replacement and deletion share the admin and origin checks.
pub async fn admin_model_tier(
    State(state): State<AppState>,
    Path(model_id): Path<String>,
    request: Request,
) -> Result<Response, ApiError> {
    let delete = match *request.method() {
        // A literal /reload route would shadow the model named "reload".
        Method::POST if model_id == "reload" => {
            return Ok(super::account::admin_model_tiers_reload(State(state), request).await);
        }
        Method::PUT => false,
        Method::DELETE => true,
        _ => return Ok(crate::route_not_taken_over()),
    };
    super::github::same_origin(&state, &request)?;
    let auth = super::account::authorize_admin(&state, request.headers(), now_seconds()).await?;
    let service = super::account::require_settings_service(&state)?;
    let actor = auth.member_id.as_deref().unwrap_or("host");
    let version = axum::extract::Query::<WriteCondition>::try_from_uri(request.uri())
        .map_err(|_| ApiError::bad_request("version_required"))?
        .0
        .version;
    if delete {
        service.delete_model_tier(actor, model_id, version).await?;
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    let body: ModelTierPayload =
        super::account::read_json_body(request, super::account::ADMIN_JSON_LIMIT).await?;
    let saved = service
        .put_model_tier(actor, model_id, body.tier, body.aliases, version)
        .await?;
    Ok(json_response(&saved))
}
