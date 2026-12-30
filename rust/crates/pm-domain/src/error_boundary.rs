//! Shared client-facing error boundary across HTTP (`pm-router`) and MCP
//! (`pm-service::mcp`) (#876 / #881).
//!
//! Ensures both protocols map [`DomainError`] identically and never leak raw
//! SQL diagnostics, credentials/DSN secrets, or host filesystem paths to
//! clients while preserving validated business error messages.

use crate::{contains_proofmesh_secret, DomainError};

/// Protocol-independent client error classification derived from [`DomainError`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientErrorKind {
    BadRequest,
    Unauthorized,
    Forbidden,
    NotFound,
    Conflict,
    TooManyRequests,
    ServiceUnavailable,
    Internal,
}

impl ClientErrorKind {
    /// Stable generic machine-readable fallback code used whenever an error
    /// message is redacted before leaving the server boundary.
    pub const fn fallback_code(self) -> &'static str {
        match self {
            Self::BadRequest => "bad_request",
            Self::Unauthorized => "unauthorized",
            Self::Forbidden => "forbidden",
            Self::NotFound => "not_found",
            Self::Conflict => "conflict",
            Self::TooManyRequests => "too_many_requests",
            Self::ServiceUnavailable => "service_unavailable",
            Self::Internal => "internal_error",
        }
    }
}

/// Sanitized client projection of a [`DomainError`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientErrorProjection {
    pub kind: ClientErrorKind,
    pub client_message: String,
    /// True when the original message was withheld from the client and should
    /// be logged server-side (redacted) with the active `request_id`.
    pub redacted_for_client: bool,
}

/// Returns true when `message` appears to embed SQL internals, credentials /
/// database DSNs, or host filesystem paths that must never be returned to
/// external HTTP or MCP callers.
pub fn contains_unsafe_client_error_detail(message: &str) -> bool {
    if contains_proofmesh_secret(message) {
        return true;
    }
    let lower = message.to_ascii_lowercase();
    if contains_bearer_credential(&lower) {
        return true;
    }
    const UNSAFE_SUBSTRINGS: &[&str] = &[
        // Credentials & database DSNs
        "postgres://",
        "postgresql://",
        "pm_web_",
        "pm_setup_",
        "pm_recovery_",
        "pm_device_",
        "pm_dev_",
        "pm_agent_",
        "pm_inst_",
        "pmt_",
        "pmi_",
        "pmx_",
        "ghp_",
        "gho_",
        "github_pat_",
        "password=",
        // SQL / PostgreSQL / driver internals
        "sqlstate",
        "sqlx",
        "duplicate key value",
        "violates unique constraint",
        "violates foreign key",
        "violates check constraint",
        "violates not-null constraint",
        "syntax error at or near",
        "error returned from database",
        "relation \"",
        "pg_catalog",
        "insert into ",
        "delete from ",
        "select * from ",
        " from pg_",
        // Host filesystem paths (Unix & Windows)
        "/etc/",
        "/var/",
        "/home/",
        "/root/",
        "/usr/",
        "/opt/",
        "/tmp/",
        "/users/",
        "c:\\",
        "d:\\",
    ];
    UNSAFE_SUBSTRINGS
        .iter()
        .any(|needle| lower.contains(needle))
}

fn contains_bearer_credential(lower: &str) -> bool {
    let mut rest = lower;
    while let Some(idx) = rest.find("bearer ") {
        let after = &rest[idx + "bearer ".len()..];
        let token = after
            .split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';' | ')' | '}'))
            .next()
            .unwrap_or("");
        if token.len() >= 12
            && token
                .bytes()
                .any(|b| b.is_ascii_digit() || matches!(b, b'_' | b'-' | b'.'))
        {
            return true;
        }
        rest = after;
    }
    false
}

/// Projects any [`DomainError`] to its shared HTTP/MCP client-safe form.
///
/// - [`DomainError::Internal`] always collapses to `"internal_error"` with
///   `redacted_for_client = true`.
/// - Other variants keep their validated business text unless
///   [`contains_unsafe_client_error_detail`] detects SQL, credential, or host
///   path leakage, in which case they collapse to their stable fallback code
///   with `redacted_for_client = true`.
pub fn project_client_error(err: &DomainError) -> ClientErrorProjection {
    match err {
        DomainError::Internal(_) => ClientErrorProjection {
            kind: ClientErrorKind::Internal,
            client_message: ClientErrorKind::Internal.fallback_code().to_string(),
            redacted_for_client: true,
        },
        DomainError::BadRequest(msg) => project_message(ClientErrorKind::BadRequest, msg),
        DomainError::Unauthorized(msg) => project_message(ClientErrorKind::Unauthorized, msg),
        DomainError::Forbidden(msg) => project_message(ClientErrorKind::Forbidden, msg),
        DomainError::NotFound(msg) => project_message(ClientErrorKind::NotFound, msg),
        DomainError::Conflict(msg) => project_message(ClientErrorKind::Conflict, msg),
        DomainError::TooManyRequests(msg) => {
            project_message(ClientErrorKind::TooManyRequests, msg)
        }
        DomainError::ServiceUnavailable(msg) => {
            project_message(ClientErrorKind::ServiceUnavailable, msg)
        }
    }
}

fn project_message(kind: ClientErrorKind, msg: &str) -> ClientErrorProjection {
    if contains_unsafe_client_error_detail(msg) {
        ClientErrorProjection {
            kind,
            client_message: kind.fallback_code().to_string(),
            redacted_for_client: true,
        }
    } else {
        ClientErrorProjection {
            kind,
            client_message: msg.to_string(),
            redacted_for_client: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn internal_errors_always_collapse_to_internal_error() {
        let proj = project_client_error(&DomainError::Internal("ordinary detail".into()));
        assert_eq!(proj.kind, ClientErrorKind::Internal);
        assert_eq!(proj.client_message, "internal_error");
        assert!(proj.redacted_for_client);
    }

    #[test]
    fn business_errors_with_sql_credentials_or_paths_are_redacted() {
        let cases = [
            (
                DomainError::Conflict(
                    "duplicate key value violates unique constraint \"tasks_pkey\"".into(),
                ),
                ClientErrorKind::Conflict,
                "conflict",
            ),
            (
                DomainError::ServiceUnavailable(
                    "failed connecting to postgres://pm:supersecret@db.internal/pm".into(),
                ),
                ClientErrorKind::ServiceUnavailable,
                "service_unavailable",
            ),
            (
                DomainError::BadRequest("invalid file /etc/proofmesh/server.env".into()),
                ClientErrorKind::BadRequest,
                "bad_request",
            ),
            (
                DomainError::Forbidden("token pm_web_1234567890abcdef rejected".into()),
                ClientErrorKind::Forbidden,
                "forbidden",
            ),
            (
                DomainError::Forbidden("session pm_agent_short rejected".into()),
                ClientErrorKind::Forbidden,
                "forbidden",
            ),
            (
                DomainError::NotFound("missing C:\\Users\\ops\\secret.json".into()),
                ClientErrorKind::NotFound,
                "not_found",
            ),
            (
                DomainError::Unauthorized("Bearer abcdefgh12345678 expired".into()),
                ClientErrorKind::Unauthorized,
                "unauthorized",
            ),
        ];
        for (err, expected_kind, expected_code) in cases {
            let proj = project_client_error(&err);
            assert_eq!(proj.kind, expected_kind);
            assert_eq!(proj.client_message, expected_code);
            assert!(proj.redacted_for_client, "expected redaction for {err:?}");
        }
    }

    #[test]
    fn clean_business_errors_pass_through_unchanged() {
        let cases = [
            DomainError::BadRequest("expected_tags requires a tag update".into()),
            DomainError::Conflict("stale lease".into()),
            DomainError::NotFound("verification job not found".into()),
            DomainError::Forbidden("planner role required".into()),
            DomainError::Unauthorized("bearer token required".into()),
            DomainError::ServiceUnavailable("host_maintenance".into()),
        ];
        for err in cases {
            let expected = err.to_string();
            let proj = project_client_error(&err);
            assert_eq!(proj.client_message, expected);
            assert!(
                !proj.redacted_for_client,
                "unexpected redaction for {err:?}"
            );
        }
    }
}
