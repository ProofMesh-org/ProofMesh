//! Data-access layer (`pm-data`) for ProofMesh Rust Host.
//!
//! Exposes storage-agnostic repository traits backed by PostgreSQL 16 (wired in `#314`)
//! and in-memory mocks for zero-DB unit testing in `pm-service`.

use pm_domain::RuntimeInfo;

pub mod bench;
pub mod error;
pub mod event_outbox;
pub mod goldbach_intent;
pub mod goldbach_receipt;
pub mod goldbach_sync;
pub(crate) mod inventory;
pub mod migrate;
#[cfg(any(test, feature = "test-utils"))]
pub mod mock;
pub mod notify;
pub mod oauth;
pub mod pool;
mod quorum;
pub mod reclaim;
pub mod repo;
pub use bench::{validate_bench_schema_name, DbLoadConfig, DbLoadWorkload};
pub use error::DataError;
pub use migrate::{
    apply_schema_migrations, embedded_schema_bundle, ensure_migration_schema, load_schema_bundle,
    migration_checksum, MigrationError, SCHEMA_BUNDLE_FORMAT,
};
#[cfg(any(test, feature = "test-utils"))]
pub use mock::{
    MockAccountRepo, MockNodeWriteRepo, MockPlannerRepo, MockQueueRepo, MockRepo, MockVerifierRepo,
};
pub use notify::{queue_channel_for_schema, PgQueueNotifier, QUEUE_NOTIFY_CHANNEL};
pub use oauth::*;
pub use pool::{PgPoolConfig, PgPoolHandle};
pub use reclaim::LeaseReclaimer;
pub use repo::*;

pub mod goldbach_report;
pub mod problem_pass;
pub mod reflux_congestion;
pub mod score_ledger;
pub mod task_breaker;
pub use goldbach_report::{BatchIdentity, DistributionMember, DistributionPayload, ReportOutcome};
pub use goldbach_sync::scan::GoldbachSyncHealthRepository;
pub use reflux_congestion::RefluxCongestionRepository;
pub use score_ledger::{ScoreEventInput, ScoreEventSource, ScoreLedgerRepository};
pub use task_breaker::TaskBreakerRepository;

/// Synchronous host wiring and runtime metadata used by the service layer.
pub trait SystemRepository: Send + Sync {
    /// Whether this repository is connected to a live backing store.
    fn is_wired(&self) -> bool;

    /// Fetch live runtime metadata from the configured store/host state.
    fn runtime_info(&self) -> Result<RuntimeInfo, DataError>;
}

/// Placeholder for hosts running without a configured PostgreSQL repository.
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

/// In-memory repository for fast unit tests in `pm-service` and `pm-host`.
#[cfg(any(test, feature = "test-utils"))]
#[derive(Debug, Clone)]
pub struct MockSystemRepository {
    info: RuntimeInfo,
}

#[cfg(any(test, feature = "test-utils"))]
impl MockSystemRepository {
    pub fn new(info: RuntimeInfo) -> Self {
        Self { info }
    }
}

#[cfg(any(test, feature = "test-utils"))]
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
    use pm_domain::DomainError;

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
}
