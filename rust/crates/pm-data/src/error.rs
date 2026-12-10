use pm_domain::DomainError;
use thiserror::Error;
/// Structured storage-layer error mapped into `DomainError` at the service boundary.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DataError {
    #[error("not found: {0}")]
    NotFound(String),
    #[error("conflict: {0}")]
    Conflict(String),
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
            Self::NotFound(msg) => DomainError::NotFound(msg),
            Self::Conflict(msg) => DomainError::Conflict(msg),
            Self::PoolTimeout(msg) | Self::Unavailable(msg) => DomainError::ServiceUnavailable(msg),
            Self::Query(msg) | Self::Decode(msg) => DomainError::Internal(msg),
        }
    }
}

fn is_unavailable_sqlstate(code: Option<&str>) -> bool {
    matches!(
        code,
        Some("08000" | "08003" | "08006" | "53300" | "57014" | "57P01" | "57P02" | "57P03")
    )
}

impl From<sqlx::Error> for DataError {
    fn from(err: sqlx::Error) -> Self {
        use sqlx::Error::*;
        let message = err.to_string();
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
