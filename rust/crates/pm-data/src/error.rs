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
    #[error("{0}")]
    TooManyRequests(String),
    #[error(
        "RECLAIM_COOLDOWN: this member can reclaim after {0} seconds or claim another node now"
    )]
    ReclaimCooldown(u64),
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("forbidden: {0}")]
    Forbidden(String),
    #[error("GitHub login required")]
    InvalidGitHubSession,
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
            Self::NotFound(msg) => DomainError::NotFound(msg),
            Self::Conflict(msg) => DomainError::Conflict(msg),
            Self::TooManyRequests(msg) => DomainError::TooManyRequests(msg),
            Self::ReclaimCooldown(_) => DomainError::Conflict(self.to_string()),
            Self::InvalidInput(msg) => DomainError::BadRequest(msg),
            Self::Forbidden(msg) => DomainError::Forbidden(msg),
            Self::PoolTimeout(msg) | Self::Unavailable(msg) => DomainError::ServiceUnavailable(msg),
            Self::Query(msg) | Self::Decode(msg) => DomainError::Internal(msg),
        }
    }
}

pub(crate) fn is_unavailable_sqlstate(code: Option<&str>) -> bool {
    matches!(
        code,
        Some(
            "08000" | "08003" | "08006" | "40P01" | "53300" | "57014" | "57P01" | "57P02" | "57P03"
        )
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
        // The wire-facing DataError strings must stay stable and free of
        // database internals (SQL text, table/constraint/index names). Raw sqlx
        // details are already captured above via the checkpoint log, so map
        // every sqlx-originated error to a fixed message here (#807).
        match err {
            RowNotFound => Self::NotFound("not found".into()),
            PoolTimedOut => Self::PoolTimeout("pool timeout".into()),
            PoolClosed | Io(_) | Tls(_) => Self::Unavailable("storage unavailable".into()),
            ColumnDecode { .. } | ColumnNotFound(_) | Decode(_) | ColumnIndexOutOfBounds { .. } => {
                Self::Decode("decode failed".into())
            }
            Database(e) if matches!(e.code().as_deref(), Some("23505" | "40001")) => {
                Self::Conflict("conflict".into())
            }
            Database(e) if is_unavailable_sqlstate(e.code().as_deref()) => {
                Self::Unavailable("storage unavailable".into())
            }
            _ => Self::Query("query failed".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::borrow::Cow;
    use std::fmt;

    #[derive(Debug)]
    struct FakeDbError {
        code: &'static str,
        message: &'static str,
        constraint: &'static str,
    }

    impl fmt::Display for FakeDbError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "{}", self.message)
        }
    }

    impl std::error::Error for FakeDbError {}

    impl sqlx::error::DatabaseError for FakeDbError {
        fn kind(&self) -> sqlx::error::ErrorKind {
            sqlx::error::ErrorKind::UniqueViolation
        }

        fn code(&self) -> Option<Cow<'_, str>> {
            Some(Cow::Borrowed(self.code))
        }

        fn message(&self) -> &str {
            self.message
        }

        fn constraint(&self) -> Option<&str> {
            Some(self.constraint)
        }

        fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
            self
        }

        fn as_error_mut(&mut self) -> &mut (dyn std::error::Error + Send + Sync + 'static) {
            self
        }

        fn into_error(self: Box<Self>) -> Box<dyn std::error::Error + Send + Sync + 'static> {
            self
        }
    }

    fn db_error(
        code: &'static str,
        message: &'static str,
        constraint: &'static str,
    ) -> sqlx::Error {
        sqlx::Error::Database(Box::new(FakeDbError {
            code,
            message,
            constraint,
        }))
    }

    #[test]
    fn sqlx_errors_map_to_stable_messages_without_database_internals() {
        let unique = DataError::from(db_error(
            "23505",
            "duplicate key value violates unique constraint \"tasks_pkey\"",
            "tasks_pkey",
        ));
        assert_eq!(unique, DataError::Conflict("conflict".into()));
        assert!(!unique.to_string().contains("duplicate key"));
        assert!(!unique.to_string().contains("tasks_pkey"));

        let syntax = DataError::from(db_error("42601", "syntax error at or near", ""));
        assert_eq!(syntax, DataError::Query("query failed".into()));
        assert!(matches!(
            syntax.into_domain(),
            DomainError::Internal(ref m) if m == "query failed"
        ));

        let missing = DataError::from(sqlx::Error::RowNotFound);
        assert_eq!(missing, DataError::NotFound("not found".into()));
    }

    #[test]
    fn deadlock_is_retryable_without_exposing_database_details() {
        let deadlock = DataError::from(db_error("40P01", "deadlock detected", "nodes_pkey"));
        assert_eq!(
            deadlock,
            DataError::Unavailable("storage unavailable".into())
        );
        assert_eq!(
            deadlock.into_domain(),
            DomainError::ServiceUnavailable("storage unavailable".into())
        );
    }

    #[test]
    fn error_mapping() {
        use DataError::*;
        let msg = || "detail".to_string();
        for (err, expected) in [
            (NotFound(msg()), DomainError::NotFound(msg())),
            (Conflict(msg()), DomainError::Conflict(msg())),
            (InvalidInput(msg()), DomainError::BadRequest(msg())),
            (Forbidden(msg()), DomainError::Forbidden(msg())),
            (PoolTimeout(msg()), DomainError::ServiceUnavailable(msg())),
            (Unavailable(msg()), DomainError::ServiceUnavailable(msg())),
            (Query(msg()), DomainError::Internal(msg())),
            (Decode(msg()), DomainError::Internal(msg())),
        ] {
            assert_eq!(err.into_domain(), expected);
        }
    }
}
