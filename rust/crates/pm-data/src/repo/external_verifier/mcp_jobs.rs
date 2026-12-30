//! PostgreSQL operations for legacy Lean `external_verification_jobs`
//! reservations, polling, completion, and atomic proof/decomposition settlement.

mod polling;
mod request;
mod reservation;

pub(super) use polling::{
    claim_replan_resend, external_job_clock_now, find_external_job_by_key, get_external_job,
    list_pending_external_jobs, touch_external_job,
};
pub(super) use request::{attach_external_job_request, replace_decomposition_plan};
pub(super) use reservation::{admit_replan, reserve_external_job};

use crate::repo::nodes::NodeWriteRepository;
use crate::{DataError, PgRepositories};
use pm_domain::{CommitDecompositionOutcome, CommitDecompositionRequest};

pub(super) async fn commit_mock_decomposition(
    repo: &PgRepositories,
    commit_req: &CommitDecompositionRequest,
) -> Result<CommitDecompositionOutcome, DataError> {
    NodeWriteRepository::commit_decomposition(repo, commit_req).await
}
