//! Data-access layer (`pm-data`) for ProofMesh Rust Host.
//!
//! Exposes storage-agnostic repository traits backed by PostgreSQL 16 (wired in `#314`)
//! and in-memory mocks for zero-DB unit testing in `pm-service`.

use pm_domain::{DomainError, RuntimeInfo};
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
}

impl DataError {
    pub fn into_domain(self) -> DomainError {
        match self {
            Self::NotFound(msg) => DomainError::NotFound(msg),
            Self::Conflict(msg) => DomainError::Conflict(msg),
            Self::PoolTimeout(msg) | Self::Unavailable(msg) => DomainError::ServiceUnavailable(msg),
            Self::Query(msg) => DomainError::Internal(msg),
        }
    }
}

/// Phase 0 system metadata repository trait; expanded in `#314` with PG 16 domain repositories.
pub trait SystemRepository: Send + Sync {
    /// Whether this repository is connected to a live backing store.
    fn is_wired(&self) -> bool;

    /// Fetch live runtime metadata from the configured store/host state.
    fn runtime_info(&self) -> Result<RuntimeInfo, DataError>;
}

/// Honest placeholder used by `pm-host` until `#314` wires PostgreSQL 16 pools.
#[derive(Debug, Default, Clone, Copy)]
pub struct UnwiredRepository;

impl SystemRepository for UnwiredRepository {
    fn is_wired(&self) -> bool {
        false
    }

    fn runtime_info(&self) -> Result<RuntimeInfo, DataError> {
        Err(DataError::Unavailable(
            "PostgreSQL runtime repository not yet wired (see #314)".to_string(),
        ))
    }
}

/// In-memory repository for fast unit tests in `pm-service` and `pm-router`.
#[derive(Debug, Clone)]
pub struct MockSystemRepository {
    info: RuntimeInfo,
}

impl MockSystemRepository {
    pub fn new(info: RuntimeInfo) -> Self {
        Self { info }
    }
}

impl SystemRepository for MockSystemRepository {
    fn is_wired(&self) -> bool {
        true
    }

    fn runtime_info(&self) -> Result<RuntimeInfo, DataError> {
        Ok(self.info.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pm_domain::{RuntimeEndpoints, HOST_VERSION, SERVICE_NAME};

    #[test]
    fn unwired_repository_reports_unavailable() {
        let repo = UnwiredRepository;
        assert!(!repo.is_wired());
        let err = repo.runtime_info().expect_err("unwired must fail");
        assert!(matches!(err, DataError::Unavailable(_)));
        assert!(matches!(
            err.into_domain(),
            DomainError::ServiceUnavailable(_)
        ));
    }

    #[test]
    fn mock_repository_returns_configured_runtime() {
        let info = RuntimeInfo {
            service: SERVICE_NAME.to_string(),
            version: HOST_VERSION.to_string(),
            api_mode: "headless".to_string(),
            database_backend: "postgresql".to_string(),
            backend: "lean".to_string(),
            verifier_mode: "remote".to_string(),
            public_dashboard: true,
            auth_required: true,
            github_login: false,
            endpoints: RuntimeEndpoints::default(),
        };
        let repo = MockSystemRepository::new(info.clone());
        assert!(repo.is_wired());
        assert_eq!(repo.runtime_info().expect("mock runtime"), info);
    }
}
