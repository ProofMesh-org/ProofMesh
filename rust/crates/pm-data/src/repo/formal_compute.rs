//! Serializes restricted computation with PAT changes. Decisions never acquire
//! node locks. Settlement reads the immutable decision in the node transaction.
mod decision;
mod permit;
mod receipt;

use crate::{DataError, PgRepositories};
use async_trait::async_trait;
use pm_domain::{FormalDecision, FormalDecisionRequest, FormalPermit, FormalPermitRequest};
pub(super) use receipt::{verify_decision, verify_late};

/// The caller should treat a mismatched receipt as unconfirmed execution.
pub const FORMAL_RECEIPT_MISMATCH: &str = "missing or mismatched formal execution receipt";

#[async_trait]
pub trait FormalComputeRepository: Send + Sync {
    async fn formal_permit(
        &self,
        request: &FormalPermitRequest,
    ) -> Result<Option<FormalPermit>, DataError>;
    async fn formal_decide(
        &self,
        request: &FormalDecisionRequest,
    ) -> Result<Option<FormalDecision>, DataError>;
}

#[async_trait]
impl FormalComputeRepository for PgRepositories {
    async fn formal_permit(
        &self,
        request: &FormalPermitRequest,
    ) -> Result<Option<FormalPermit>, DataError> {
        permit::issue(self, request).await
    }

    async fn formal_decide(
        &self,
        request: &FormalDecisionRequest,
    ) -> Result<Option<FormalDecision>, DataError> {
        decision::decide(self, request).await
    }
}
