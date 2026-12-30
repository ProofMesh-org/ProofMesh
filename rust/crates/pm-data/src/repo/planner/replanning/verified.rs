use super::super::helpers::map_sqlx;
use crate::repo::nodes::{check_receipt_replay, insert_receipt, ReceiptKey};
use pm_domain::DomainError;
use sha2::{Digest, Sha256};
use sqlx::PgConnection;

/// The target itself may finish without a version bump. For descendants,
/// track accepted work and structural changes, not ordinary lease renewals.
/// Read from the preflight snapshot or recheck under the admission and graph locks.
pub(crate) async fn affected_work(
    db: &mut PgConnection,
    target: &str,
    prune_ids: &[String],
) -> Result<Option<String>, DomainError> {
    let rows: Vec<(String, i32, i32, String, i32)> = sqlx::query_as(
        r#"SELECT node_id, version, replan_count,
                  CASE WHEN status IN ('VERIFIED', 'DECOMPOSED') THEN status ELSE 'OPEN' END,
                  CASE WHEN status = 'VERIFIED' THEN lease_epoch ELSE 0 END
           FROM nodes
           WHERE (node_id = $2 AND status = 'VERIFIED')
              OR (node_id = ANY($1) AND status <> 'PRUNED'
                  AND (status IN ('VERIFIED', 'DECOMPOSED') OR replan_count > 0))
           ORDER BY node_id COLLATE "C""#,
    )
    .bind(prune_ids)
    .bind(target)
    .fetch_all(db)
    .await
    .map_err(map_sqlx)?;
    if rows.is_empty() {
        return Ok(None);
    }
    let bytes = serde_json::to_vec(&rows)
        .map_err(|error| DomainError::Internal(format!("encode affected proofs: {error}")))?;
    Ok(Some(format!("{:x}", Sha256::digest(bytes))))
}

/// Reverification may use another job (e.g. a different verifier scope or
/// Planner/Admin role). The original plan must still protect the same work.
/// This marker is neither an execution result nor a claim on an operation ID.
pub(crate) async fn bind_execution(
    db: &mut PgConnection,
    req: &pm_domain::CreateExternalVerificationJobRequest,
    plan: &pm_domain::ReplanPreflightRequest,
    operation_id: Option<&str>,
    target_status: &str,
    affected: Option<&str>,
) -> Result<(), crate::DataError> {
    use crate::DataError;
    // Older hosts omitted both the operation ID and the pruning baseline.
    // A keyed retry can therefore miss the old job even for identical inputs.
    // Compare plans under the node lock, independently of verifier scope or role.
    // A completed verification can still be waiting for the graph write.
    // A keyed retry without expected_version can cross a node version. A
    // leaf can also finish decomposing without a version change or any
    // verified children. The old context still identifies that transition.
    if (affected.is_some() || target_status == "DECOMPOSED")
        && sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (
                SELECT 1 FROM external_verification_jobs
                WHERE task_id=$1 AND node_id=$2
                  AND (node_version=$3 OR ($6 AND node_version < $3))
                  AND operation='replan_node' AND lease_epoch=0
                  AND authenticated_member IS NOT DISTINCT FROM $4
                  AND NOT (payload_json::jsonb ?| ARRAY['operation_id','affected_work'])
                  AND payload_json::jsonb->'input' = $5::text::jsonb->'input'
                  AND ($7 OR payload_json::jsonb->>'context_digest'
                             IS DISTINCT FROM $5::text::jsonb->>'context_digest')
            )",
        )
        .bind(&req.task_id)
        .bind(&req.node_id)
        .bind(req.node_version)
        .bind(&req.authenticated_member)
        .bind(&req.payload_json)
        .bind(operation_id.is_some() && plan.expected_version.is_none())
        .bind(affected.is_some())
        .fetch_one(&mut *db)
        .await?
    {
        return Err(DataError::Conflict(
            "legacy replan has no baseline for affected verified proofs. Inspect the task and submit a revised plan with a fresh operation_id.".into(),
        ));
    }
    // Without an ID each new target version admits a new operation (#1419).
    let version = operation_id.is_none().then_some(req.node_version);
    let bytes = serde_json::to_vec(&(plan, operation_id, version))
        .map_err(|e| DataError::InvalidInput(format!("encode replan intent: {e}")))?;
    let identity = format!("{:x}", Sha256::digest(bytes));
    let key = ReceiptKey {
        operation: "replan_prune",
        member_id: req.authenticated_member.as_deref().unwrap_or_default(),
        agent_id: if req.authenticated_member.is_some() {
            "member"
        } else {
            "host"
        },
        node_id: &req.node_id,
        lease_epoch: 0,
        submission_id: &identity,
    };
    let digest = format!(
        "{}:{}:{}",
        req.node_version,
        target_status == "DECOMPOSED",
        affected.unwrap_or("empty")
    );
    insert_receipt(db, &key, &digest, "{}").await?;
    match check_receipt_replay(db, &key, &digest).await {
        Ok(Some(_)) => Ok(()),
        Ok(None) | Err(DataError::Conflict(_)) => Err(DataError::Conflict(
            "replan version or affected verified proofs changed. Inspect the task and revise the plan or use a fresh operation_id.".into(),
        )),
        Err(error) => Err(error),
    }
}

// Approval can span multiple requests and verifier polls. The proposal is
// immutable. Save the affected work atomically with insertion,
// including an empty set, to catch later edits under the same target version.
fn proposal_key<'a>(target: &'a str, proposal: &'a str) -> ReceiptKey<'a> {
    ReceiptKey {
        operation: "replan_proposal_prune",
        member_id: "",
        agent_id: "host",
        node_id: target,
        lease_epoch: 0,
        submission_id: proposal,
    }
}

pub(super) async fn remember_proposal(
    db: &mut PgConnection,
    target: &str,
    proposal: &str,
    target_status: &str,
    snapshot: Option<&str>,
) -> Result<(), DomainError> {
    let key = proposal_key(target, proposal);
    let digest = proposal_digest(target_status, snapshot);
    insert_receipt(db, &key, &digest, "{}")
        .await
        .map_err(crate::DataError::into_domain)?;
    check_proposal(db, target, proposal, target_status, snapshot).await
}

fn proposal_digest(target_status: &str, snapshot: Option<&str>) -> String {
    // Refinement using only shared edges may change the target without new children.
    format!(
        "{}:{}",
        target_status == "DECOMPOSED",
        snapshot.unwrap_or("empty")
    )
}

pub(super) async fn check_proposal(
    db: &mut PgConnection,
    target: &str,
    proposal: &str,
    target_status: &str,
    snapshot: Option<&str>,
) -> Result<(), DomainError> {
    let digest = proposal_digest(target_status, snapshot);
    match check_receipt_replay(db, &proposal_key(target, proposal), &digest).await {
        Ok(Some(_)) => Ok(()),
        Ok(None) if snapshot.is_none() => Ok(()),
        Ok(None) | Err(crate::DataError::Conflict(_)) => Err(DomainError::Conflict(
            "the proposal no longer matches the affected plan or verified proofs; inspect the task and submit a revised proposal".into()
        )),
        Err(error) => Err(error.into_domain()),
    }
}
