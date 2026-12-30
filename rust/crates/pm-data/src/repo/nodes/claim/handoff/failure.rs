use super::super::sql::{
    CLOSE_SESSION_ON_FAILURE, COUNT_COUNTEREXAMPLES, EVICT_NEGATIVE_CACHE_OVER_CAP,
    HAS_ACTIVE_CHILD, INSERT_NEGATIVE_CACHE, RELEASE_NODE_ON_FAILURE,
    UPDATE_NODE_FALSE_CLAIM_KEEP_LEASE, UPDATE_SESSION_ON_FAILURE,
};
use super::{
    check_receipt_replay, compute_failure_transition, effective_failure_family,
    effective_total_tokens, insert_receipt, FailureTransition, ReceiptKey,
};
use crate::repo::nodes::member_quota::lease_now;
use crate::{DataError, PgRepositories};
use pm_domain::*;
use serde_json::json;
use sqlx::Row;
use std::time::Instant;

pub(crate) async fn report_failure(
    repo: &PgRepositories,
    req: &ReportFailureRequest,
) -> Result<ReportFailureOutcome, DataError> {
    let started = Instant::now();
    let evidence = if let Some(input) = &req.count_counterexample {
        let normalized = input
            .clone()
            .normalize(&req.failure_class, req.lease_epoch)
            .map_err(|err| DataError::InvalidInput(err.to_string()))?;
        let mut evidence = json!(normalized);
        evidence["disposition"] = json!("PENDING");
        // Link only the session actually closed by this report. The epoch is
        // checked against the locked lease before the evidence is inserted.
        if req.release {
            evidence["released_lease_epoch"] = json!(req.lease_epoch);
        }
        Some(evidence.to_string())
    } else {
        None
    };
    let mut tx = repo.pool.begin_read_write().await?;

    let row = sqlx::query(
        "SELECT status, version, lease_epoch, claimed_by, lease_expires_at,
                model_family, first_false_family, first_false_version
         FROM nodes WHERE node_id = $1 FOR UPDATE",
    )
    .bind(&req.node_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Err(DataError::NotFound(format!("node {}", req.node_id)));
    };

    let status: String = row.try_get("status")?;
    let version: i32 = row.try_get("version")?;
    let current_epoch: i32 = row.try_get("lease_epoch")?;
    let claimed_by: Option<String> = row.try_get("claimed_by")?;
    let lease_expires_at: Option<f64> = row.try_get("lease_expires_at")?;
    let node_model_family: Option<String> = row.try_get("model_family")?;
    let existing_first_false_family: Option<String> = row.try_get("first_false_family")?;
    let existing_first_false_version: Option<i32> = row.try_get("first_false_version")?;

    if let (Some(sub_id), Some(digest)) = (&req.submission_id, &req.request_digest) {
        let receipt_key = ReceiptKey {
            operation: "report_failure",
            member_id: &req.member_key,
            agent_id: &req.agent_id,
            node_id: &req.node_id,
            lease_epoch: req.lease_epoch.unwrap_or(current_epoch),
            submission_id: sub_id,
        };
        if let Some(cached_json) = check_receipt_replay(&mut tx, &receipt_key, digest).await? {
            let mut replayed: ReportFailureOutcome = serde_json::from_str(&cached_json)
                .map_err(|e| DataError::Decode(format!("corrupt failure receipt: {e}")))?;
            replayed.replayed = true;
            tx.commit().await?;
            return Ok(replayed);
        }
    }

    let checked_at = lease_now(&mut tx, req.now).await?;
    if status != "LEASED"
        || claimed_by.as_deref() != Some(req.agent_id.as_str())
        || !lease_expires_at.is_some_and(|exp| exp > checked_at)
        || req.lease_epoch.is_some_and(|e| e != current_epoch)
        || req.expected_version.is_some_and(|v| v != version)
    {
        return Err(DataError::Conflict(
            "stale, expired, or mismatched lease for report_failure".into(),
        ));
    }

    let (effective_family, transition) = if evidence.is_some() {
        let has_active_child: bool = sqlx::query_scalar(HAS_ACTIVE_CHILD)
            .bind(&req.node_id)
            .fetch_one(&mut *tx)
            .await?;
        if has_active_child {
            return Err(DataError::Conflict(
                "count counterexample requires a leaf node".into(),
            ));
        }
        // Serialize the quota check with writes, after replay and lease checks.
        let count: i64 = sqlx::query_scalar(COUNT_COUNTEREXAMPLES)
            .bind(&req.node_id)
            .bind(version)
            .fetch_one(&mut *tx)
            .await?;
        if count >= 32 {
            return Err(DataError::InvalidInput(
                "count counterexample record limit reached for this version".into(),
            ));
        }
        // Only the Planner may adjudicate this evidence. It cannot cast or
        // corroborate a family vote, or erase an existing ordinary vote.
        (
            effective_failure_family(&req.model_family, node_model_family.as_deref()),
            FailureTransition {
                next_status: if req.release { "OPEN" } else { "LEASED" },
                next_first_false_family: existing_first_false_family,
                next_first_false_version: existing_first_false_version,
                // An unrelated version bump must not credit unreviewed evidence.
                session_outcome: "FAILED",
                corroborated_false: false,
                update_false_claim_on_keep_lease: false,
            },
        )
    } else {
        compute_failure_transition(
            &req.failure_class,
            req.release,
            version,
            &req.model_family,
            node_model_family.as_deref(),
            existing_first_false_family.as_deref(),
            existing_first_false_version,
        )
    };
    let recorded_family = effective_family
        .as_deref()
        .unwrap_or(req.model_family.as_str());

    let failure_id: i64 = sqlx::query_scalar(INSERT_NEGATIVE_CACHE)
        .bind(&req.node_id)
        .bind(version)
        .bind(&req.failure_class)
        .bind(&req.strategy_fingerprint)
        .bind(&req.tried_approach)
        .bind(&req.lean_error_digest)
        .bind(&req.verifiable_fact)
        .bind(&req.recommended_action)
        .bind(&req.member_key)
        .bind(recorded_family)
        .bind(&req.compiler_fact)
        .bind(&req.compiler_digest)
        .bind(evidence.as_deref())
        .fetch_one(&mut *tx)
        .await?;

    if evidence.is_none() {
        sqlx::query(EVICT_NEGATIVE_CACHE_OVER_CAP)
            .bind(&req.node_id)
            .execute(&mut *tx)
            .await?;
    }

    let total_tokens =
        effective_total_tokens(req.input_tokens, req.output_tokens, req.total_tokens);
    if req.release {
        sqlx::query(RELEASE_NODE_ON_FAILURE)
            .bind(transition.next_status)
            .bind(&transition.next_first_false_family)
            .bind(transition.next_first_false_version)
            .bind(&req.node_id)
            .bind(current_epoch)
            .bind(version)
            .bind(checked_at)
            .execute(&mut *tx)
            .await?;
        sqlx::query(CLOSE_SESSION_ON_FAILURE)
            .bind(transition.session_outcome)
            .bind(checked_at)
            .bind(req.input_tokens.max(0))
            .bind(req.output_tokens.max(0))
            .bind(total_tokens)
            .bind(&req.node_id)
            .bind(current_epoch)
            .execute(&mut *tx)
            .await?;
    } else {
        if transition.update_false_claim_on_keep_lease {
            sqlx::query(UPDATE_NODE_FALSE_CLAIM_KEEP_LEASE)
                .bind(&transition.next_first_false_family)
                .bind(transition.next_first_false_version)
                .bind(&req.node_id)
                .bind(current_epoch)
                .bind(version)
                .execute(&mut *tx)
                .await?;
        }
        sqlx::query(UPDATE_SESSION_ON_FAILURE)
            .bind(checked_at)
            .bind(req.input_tokens.max(0))
            .bind(req.output_tokens.max(0))
            .bind(total_tokens)
            .bind(&req.node_id)
            .bind(current_epoch)
            .execute(&mut *tx)
            .await?;
    }

    let outcome = ReportFailureOutcome {
        failure_id,
        node_id: req.node_id.clone(),
        version,
        lease_epoch: current_epoch,
        status: transition.next_status.into(),
        released: req.release,
        replayed: false,
        counterexample_disposition: evidence.map(|_| "PENDING".to_string()),
    };

    if let (Some(sub_id), Some(digest)) = (&req.submission_id, &req.request_digest) {
        let encoded = serde_json::to_string(&outcome)
            .map_err(|e| DataError::Decode(format!("encode failure receipt: {e}")))?;
        let receipt_key = ReceiptKey {
            operation: "report_failure",
            member_id: &req.member_key,
            agent_id: &req.agent_id,
            node_id: &req.node_id,
            lease_epoch: current_epoch,
            submission_id: sub_id,
        };
        insert_receipt(&mut tx, &receipt_key, digest, &encoded).await?;
    }

    tx.commit().await?;
    if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
        let ev = CheckpointEvent::new("data", "prover_mcp", "mcp.checkpoint_or_fail.done")
            .outcome(CheckpointOutcome::Ok)
            .elapsed_ms(started.elapsed().as_secs_f64() * 1000.0)
            .node_id(Some(req.node_id.as_str()))
            .lease_epoch(Some(current_epoch))
            .submission_id(req.submission_id.as_deref())
            .member_id(Some(req.member_key.as_str()))
            .transition(Some(status.as_str()), Some(outcome.status.as_str()))
            .anomaly_if(
                req.failure_class == "STATEMENT_FALSE"
                    && req.count_counterexample.is_none()
                    && req.release
                    && transition.session_outcome != "FAILED_FALSE",
                "failed_false_missing",
            )
            .detail_kv("op", json!("report_failure"))
            .detail_kv("failure_class", json!(req.failure_class))
            .detail_kv("release", json!(req.release))
            .detail_kv("failure_id", json!(failure_id))
            .detail_kv(
                "session_outcome",
                json!(if req.release {
                    transition.session_outcome
                } else {
                    "ACTIVE"
                }),
            )
            .detail_kv("corroborated_false", json!(transition.corroborated_false));
        tracing::info!(
            target: CHECKPOINT_TARGET,
            checkpoint_json = %ev.to_json_line()
        );
    }
    Ok(outcome)
}
