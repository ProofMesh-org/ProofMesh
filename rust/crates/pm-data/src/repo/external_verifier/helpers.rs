mod context;
mod jobs;
mod settlement;

pub(in crate::repo) use context::load_decomposition_context_in_tx;
pub(super) use context::load_leaf_context_in_tx;
pub(super) use jobs::{
    decode_external_job, find_external_job_by_key_in_tx, find_external_job_for_req_in_tx,
    resolve_implicit_retry, RECONCILIATION_COLUMNS, SELECT_EXTERNAL_JOB_COLUMNS,
};
pub(super) use settlement::{record_external_verification_run, settle_decomposition};

use crate::{DataError, PgRepositories};
use pm_domain::{DecompositionVerificationContext, LeafVerificationContext};

pub(super) fn decode_str_vec(raw: &str) -> Result<Vec<String>, DataError> {
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_str::<Vec<String>>(raw)
        .map_err(|err| DataError::Decode(format!("invalid JSON string array: {err}")))
}

pub(super) async fn load_leaf_verification_context(
    repo: &PgRepositories,
    node_id: &str,
) -> Result<Option<LeafVerificationContext>, DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    let ctx = load_leaf_context_in_tx(&mut tx, node_id).await?;
    tx.commit().await?;
    Ok(ctx)
}

pub(super) async fn load_decomposition_verification_context(
    repo: &PgRepositories,
    node_id: &str,
    shared_child_ids: &[String],
) -> Result<Option<DecompositionVerificationContext>, DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    let context = load_decomposition_context_in_tx(&mut tx, node_id, shared_child_ids).await?;
    tx.commit().await?;
    Ok(context)
}
