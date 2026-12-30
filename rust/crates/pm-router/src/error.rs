//! HTTP error surface for `pm-router`.
//!
//! Every failure leaving the router carries an explicit status code and a stable
//! machine-readable `error` code. Client-side failures (4xx) must never be
//! reported as 5xx.

use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use pm_domain::DomainError;
use serde::Serialize;

/// API error carrying the wire status code and a stable error code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiError {
    status: StatusCode,
    code: String,
    message: Option<String>,
}

#[derive(Debug, Serialize)]
struct ErrorBody<'a> {
    error: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<&'a str>,
}

impl ApiError {
    pub fn new(status: StatusCode, code: impl Into<String>) -> Self {
        Self {
            status,
            code: code.into(),
            message: None,
        }
    }

    pub fn with_message(mut self, message: impl Into<String>) -> Self {
        self.message = Some(message.into());
        self
    }

    pub fn status(&self) -> StatusCode {
        self.status
    }

    pub fn code(&self) -> &str {
        &self.code
    }

    pub fn bad_request(code: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, code)
    }

    /// Request understood but the payload fails the contract (`422`).
    pub fn unprocessable(code: impl Into<String>) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, code)
    }

    pub fn unauthorized(code: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, code)
    }

    pub fn forbidden(code: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, code)
    }

    pub fn not_found(code: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, code)
    }

    pub fn conflict(code: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, code)
    }

    pub fn too_many_requests(code: impl Into<String>) -> Self {
        Self::new(StatusCode::TOO_MANY_REQUESTS, code)
    }

    pub fn payload_too_large(code: impl Into<String>) -> Self {
        Self::new(StatusCode::PAYLOAD_TOO_LARGE, code)
    }

    pub fn not_implemented(code: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_IMPLEMENTED, code)
    }

    pub fn service_unavailable(code: impl Into<String>) -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, code)
    }

    pub fn bad_gateway(code: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_GATEWAY, code)
    }

    pub fn internal(code: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, code)
    }
}

impl From<DomainError> for ApiError {
    fn from(value: DomainError) -> Self {
        let projection = pm_domain::project_client_error(&value);
        let status = match projection.kind {
            pm_domain::ClientErrorKind::BadRequest => StatusCode::BAD_REQUEST,
            pm_domain::ClientErrorKind::Unauthorized => StatusCode::UNAUTHORIZED,
            pm_domain::ClientErrorKind::Forbidden => StatusCode::FORBIDDEN,
            pm_domain::ClientErrorKind::NotFound => StatusCode::NOT_FOUND,
            pm_domain::ClientErrorKind::Conflict => StatusCode::CONFLICT,
            pm_domain::ClientErrorKind::TooManyRequests => StatusCode::TOO_MANY_REQUESTS,
            pm_domain::ClientErrorKind::ServiceUnavailable => StatusCode::SERVICE_UNAVAILABLE,
            pm_domain::ClientErrorKind::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        };
        if projection.redacted_for_client {
            // Internal/SQL/credential/path details stay in the structured server
            // log (carrying request_id via the active `pm_req` span) while the
            // client only receives a stable machine-readable code (#807 / #876).
            tracing::error!(
                target: "proofmesh.api",
                kind = ?projection.kind,
                error = %pm_domain::redact_checkpoint_text(&value.to_string()),
                "sanitized API error"
            );
        }
        for (structured_code, _) in pm_domain::PMEV_STRUCTURED_ERROR_CODES {
            if let Some(rest) = projection.client_message.strip_prefix(structured_code) {
                let detail = pm_domain::clean_pmev_structured_detail(rest);
                let err = Self::new(status, structured_code);
                return if detail.is_empty() {
                    err
                } else {
                    err.with_message(detail)
                };
            }
        }
        Self::new(status, projection.client_message)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = ErrorBody {
            error: &self.code,
            message: self.message.as_deref(),
        };
        let mut response = Json(body).into_response();
        *response.status_mut() = self.status;
        response.headers_mut().insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/json; charset=utf-8"),
        );
        response.headers_mut().insert(
            axum::http::header::CACHE_CONTROL,
            axum::http::HeaderValue::from_static("no-store"),
        );
        if self.status == axum::http::StatusCode::UNAUTHORIZED {
            response.headers_mut().insert(
                axum::http::header::WWW_AUTHENTICATE,
                axum::http::HeaderValue::from_static("Bearer"),
            );
        }
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn domain_errors_map_to_exact_status_codes() {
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
        for (error, expected) in cases {
            assert_eq!(ApiError::from(error).status(), expected);
        }
    }

    #[test]
    fn unprocessable_errors_are_422_not_500() {
        assert_eq!(
            ApiError::unprocessable("bad_body").status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(ApiError::unprocessable("bad_body").code(), "bad_body");
    }

    #[tokio::test]
    async fn error_bodies_carry_cache_control_and_the_optional_message() {
        use http_body_util::BodyExt;

        let response = ApiError::unauthorized("unauthorized")
            .with_message("token expired")
            .into_response();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(response.headers().get("cache-control").unwrap(), "no-store");
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        let payload: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(payload["error"], "unauthorized");
        assert_eq!(payload["message"], "token expired");
    }

    #[tokio::test]
    async fn error_bodies_omit_the_message_when_absent() {
        use http_body_util::BodyExt;

        let response = ApiError::not_found("route_not_taken_over").into_response();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        let payload: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(payload["error"], "route_not_taken_over");
        assert!(payload.get("message").is_none());
    }
}

#[cfg(test)]
mod error_sanitization_tests {
    use super::*;

    #[test]
    fn internal_errors_return_stable_code_without_details() {
        let api = ApiError::from(DomainError::Internal(
            "error returned from database: duplicate key value violates unique constraint \"tasks_pkey\""
                .into(),
        ));
        assert_eq!(api.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(api.code(), "internal_error");
        assert!(!api.code().contains("duplicate key"));
        assert!(!api.code().contains("constraint"));
    }

    #[test]
    fn validated_business_conflict_and_not_found_messages_pass_through() {
        let conflict = ApiError::from(DomainError::Conflict("stale lease".into()));
        assert_eq!(conflict.status(), StatusCode::CONFLICT);
        assert_eq!(conflict.code(), "stale lease");

        let missing = ApiError::from(DomainError::NotFound("task t1".into()));
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        assert_eq!(missing.code(), "task t1");
    }

    #[test]
    fn non_internal_errors_redact_sql_credentials_and_host_paths() {
        let sql_conflict = ApiError::from(DomainError::Conflict(
            "SQLSTATE 23505 duplicate key value violates unique constraint \"tasks_pkey\"".into(),
        ));
        assert_eq!(sql_conflict.status(), StatusCode::CONFLICT);
        assert_eq!(sql_conflict.code(), "conflict");

        let dsn_err = ApiError::from(DomainError::ServiceUnavailable(
            "connect failed for postgresql://pm:secret@10.0.0.5/proofmesh".into(),
        ));
        assert_eq!(dsn_err.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(dsn_err.code(), "service_unavailable");

        let path_err = ApiError::from(DomainError::BadRequest(
            "failed reading /etc/proofmesh/server.env".into(),
        ));
        assert_eq!(path_err.status(), StatusCode::BAD_REQUEST);
        assert_eq!(path_err.code(), "bad_request");

        let token_err = ApiError::from(DomainError::Forbidden(
            "rejected pm_web_0123456789abcdef".into(),
        ));
        assert_eq!(token_err.status(), StatusCode::FORBIDDEN);
        assert_eq!(token_err.code(), "forbidden");
    }

    #[tokio::test]
    async fn pmev_structured_error_codes_preserve_wire_code_and_strip_uncommitted_marker() {
        use http_body_util::BodyExt;

        let unavail = ApiError::from(pm_domain::format_pmev_unavailable_error(
            "beta_dag upstream unavailable",
            true,
        ));
        assert_eq!(unavail.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(unavail.code(), "pmev_grayscale_unavailable");
        let resp = unavail.into_response();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["error"], "pmev_grayscale_unavailable");
        assert_eq!(json["message"], "beta_dag upstream unavailable");

        let def_budget = ApiError::from(DomainError::BadRequest(
            "definitions_budget_exceeded: total definitions source exceeds 2 MiB".into(),
        ));
        assert_eq!(def_budget.status(), StatusCode::BAD_REQUEST);
        assert_eq!(def_budget.code(), "definitions_budget_exceeded");

        let manifest_rej = ApiError::from(DomainError::BadRequest(
            "manifest_rejected: module GrayWork.Defs is outside Mode-M".into(),
        ));
        assert_eq!(manifest_rej.status(), StatusCode::BAD_REQUEST);
        assert_eq!(manifest_rej.code(), "manifest_rejected");
    }
}
