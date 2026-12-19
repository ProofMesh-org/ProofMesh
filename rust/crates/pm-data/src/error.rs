use pm_domain::{CheckpointEvent, CheckpointOutcome, DomainError, CHECKPOINT_TARGET};
use serde_json::json;
use thiserror::Error;
/// Structured storage-layer error mapped into `DomainError` at the service boundary.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DataError {
    #[error("not found: {0}")]
    NotFound(String),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("GitHub login required")]
    InvalidGitHubSession,
    #[error("self-check instance retired")]
    SelfcheckRetired,
    #[error("pool timeout: {0}")]
    PoolTimeout(String),
    #[error("storage unavailable: {0}")]
    Unavailable(String),
    #[error("query failed: {0}")]
    Query(String),
    #[error("decode failed: {0}")]
    Decode(String),
}

impl DataError {
    pub fn into_domain(self) -> DomainError {
        match self {
            Self::InvalidGitHubSession => DomainError::Unauthorized("GitHub login required".into()),
            Self::SelfcheckRetired => DomainError::SelfcheckRetired,
            Self::NotFound(msg) => DomainError::NotFound(msg),
            Self::Conflict(msg) => DomainError::Conflict(msg),
            Self::PoolTimeout(msg) | Self::Unavailable(msg) => DomainError::ServiceUnavailable(msg),
            Self::Query(msg) | Self::Decode(msg) => DomainError::Internal(msg),
        }
    }
}

pub(crate) fn is_unavailable_sqlstate(code: Option<&str>) -> bool {
    matches!(
        code,
        Some("08000" | "08003" | "08006" | "53300" | "57014" | "57P01" | "57P02" | "57P03")
    )
}

impl From<sqlx::Error> for DataError {
    fn from(err: sqlx::Error) -> Self {
        use sqlx::Error::*;
        let message = err.to_string();
        if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO)
            && !matches!(err, RowNotFound)
        {
            let (outcome, pg_code, constraint, err_kind) = match &err {
                PoolTimedOut => (CheckpointOutcome::Timeout, None, None, "pool_timed_out"),
                PoolClosed => (CheckpointOutcome::Error, None, None, "pool_closed"),
                Io(_) => (CheckpointOutcome::Error, None, None, "io"),
                Tls(_) => (CheckpointOutcome::Error, None, None, "tls"),
                ColumnDecode { .. }
                | ColumnNotFound(_)
                | Decode(_)
                | ColumnIndexOutOfBounds { .. } => (CheckpointOutcome::Error, None, None, "decode"),
                Database(e) => {
                    let code = e.code().map(|c| c.into_owned());
                    let outcome = match code.as_deref() {
                        Some("40P01") => CheckpointOutcome::Deadlock,
                        Some("23505" | "40001") => CheckpointOutcome::Conflict,
                        Some("57014") => CheckpointOutcome::Timeout,
                        _ => CheckpointOutcome::Error,
                    };
                    (
                        outcome,
                        code,
                        e.constraint().map(str::to_string),
                        "database",
                    )
                }
                _ => (CheckpointOutcome::Error, None, None, "other"),
            };
            let is_summary_dup = pg_code.as_deref() == Some("23505")
                && constraint
                    .as_deref()
                    .is_some_and(|c| c.contains("node_summary_changes") || c.contains("summary"));
            let ev = CheckpointEvent::new("data", "pg_sre", "db.tx.error")
                .outcome(outcome)
                .pg_code(pg_code.as_deref())
                .error_code(Some(err_kind))
                .anomaly_if(pg_code.as_deref() == Some("40P01"), "pg_deadlock_40P01")
                .anomaly_if(
                    pg_code.as_deref() == Some("40001"),
                    "pg_serialization_40001",
                )
                .anomaly_if(pg_code.as_deref() == Some("23505"), "pg_unique_23505")
                .anomaly_if(is_summary_dup, "pg_unique_23505_summary")
                .anomaly_if(
                    pg_code.as_deref() == Some("57014"),
                    "pg_statement_timeout_57014",
                )
                .anomaly_if(pg_code.as_deref() == Some("22P02"), "pg_invalid_json_22P02")
                .anomaly_if(matches!(err, PoolTimedOut), "pg_pool_timeout")
                .detail_kv("constraint", json!(constraint))
                .detail_kv("message", json!(message));
            tracing::info!(
                target: CHECKPOINT_TARGET,
                checkpoint_json = %ev.to_json_line()
            );
        }
        match err {
            RowNotFound => Self::NotFound(message),
            PoolTimedOut => Self::PoolTimeout(message),
            PoolClosed | Io(_) | Tls(_) => Self::Unavailable(message),
            ColumnDecode { .. } | ColumnNotFound(_) | Decode(_) | ColumnIndexOutOfBounds { .. } => {
                Self::Decode(message)
            }
            Database(e) if matches!(e.code().as_deref(), Some("23505" | "40001" | "40P01")) => {
                Self::Conflict(message)
            }
            Database(e) if is_unavailable_sqlstate(e.code().as_deref()) => {
                Self::Unavailable(message)
            }
            _ => Self::Query(message),
        }
    }
}
