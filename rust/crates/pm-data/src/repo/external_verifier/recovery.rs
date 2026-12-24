//! Admin recovery of a frozen external proof submission. The source is never
//! reopened. A new epoch with no agent owner fences ordinary prover writes.
use super::*;
use crate::repo::nodes::{INSERT_CONTRIBUTION_SESSION, PAUSED_TAG};
use sha2::{Digest, Sha256};

type Tx<'a> = sqlx::Transaction<'a, sqlx::Postgres>;

fn conflict(reason: &str) -> DataError {
    DataError::Conflict(reason.into())
}

// Keep the graph inputs pinned across the asynchronous verifier round trip.
// Only lease fields changed by our own reservation are excluded.
fn fingerprint(mut ctx: LeafVerificationContext, payload: &Value) -> Result<String, DataError> {
    ctx.status.clear();
    ctx.lease_epoch = 0;
    ctx.lease_expires_at = None;
    let bytes =
        serde_json::to_vec(&(ctx, payload)).map_err(|e| DataError::Decode(e.to_string()))?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

async fn lock_context(
    tx: &mut Tx<'_>,
    node: &str,
    task: &str,
    member: &str,
) -> Result<LeafVerificationContext, DataError> {
    if crate::repo::account::member_removed(tx, member).await? {
        return Err(conflict("author_removed"));
    }
    // Lock target + dependencies in canonical order, then task. Recheck the
    // actual dependency list in case it changed while waiting for a lock.
    let ids = sqlx::query_scalar::<_, String>(
        "SELECT jsonb_array_elements_text(depends_on::jsonb) FROM nodes WHERE node_id = $1",
    )
    .bind(node)
    .fetch_all(&mut **tx)
    .await?;
    let rows = sqlx::query(
        "SELECT node_id, status, dispatch_paused, verified_body IS NOT NULL AS proved
         FROM nodes WHERE task_id = $1 AND (node_id = $2 OR node_id = ANY($3))
         ORDER BY node_id FOR UPDATE",
    )
    .bind(task)
    .bind(node)
    .bind(&ids)
    .fetch_all(&mut **tx)
    .await?;
    for row in rows {
        if row.try_get::<String, _>("node_id")? == node {
            if row.try_get::<i32, _>("dispatch_paused")? != 0 || row.try_get::<bool, _>("proved")? {
                return Err(conflict("node_unavailable"));
            }
        } else if !matches!(row.try_get::<&str, _>("status")?, "VERIFIED" | "DECOMPOSED") {
            return Err(conflict("dependencies_not_ready"));
        }
    }
    let active: Option<bool> = sqlx::query_scalar(
        "SELECT status = 'ACTIVE' AND dispatch_enabled = 1 AND NOT (tags::jsonb ? $2)
         FROM tasks WHERE task_id = $1 FOR UPDATE",
    )
    .bind(task)
    .bind(PAUSED_TAG)
    .fetch_optional(&mut **tx)
    .await?;
    if active != Some(true) {
        return Err(conflict("task_unavailable"));
    }
    let ctx = load_leaf_context_in_tx(tx, node)
        .await?
        .ok_or_else(|| conflict("node_missing"))?;
    let current: String = sqlx::query_scalar("SELECT depends_on FROM nodes WHERE node_id=$1")
        .bind(node)
        .fetch_one(&mut **tx)
        .await?;
    if ctx.task_id != task
        || ids != decode_str_vec(&current)?
        || ids.contains(&ctx.node_id)
        || ctx.deps.len() != ids.len()
    {
        return Err(conflict("dependencies_changed"));
    }
    let has_children: bool = sqlx::query_scalar(
        "SELECT EXISTS(
          SELECT 1 FROM nodes WHERE parent_node_id=$1 AND status <> 'PRUNED'
          UNION ALL SELECT 1 FROM node_edges e JOIN nodes n
            ON n.task_id=e.task_id AND n.node_id=e.child_id
          WHERE e.parent_id=$1 AND n.status <> 'PRUNED')",
    )
    .bind(node)
    .fetch_one(&mut **tx)
    .await?;
    if has_children {
        return Err(conflict("not_leaf"));
    }
    Ok(ctx)
}

async fn author_session(
    tx: &mut Tx<'_>,
    job: &ExternalVerificationJobRecord,
    epoch: i32,
) -> Result<sqlx::postgres::PgRow, DataError> {
    let mut rows = sqlx::query(
        "SELECT model_id, model_family, harness, harness_version FROM contribution_sessions
         WHERE task_id=$1 AND node_id=$2 AND node_version=$3 AND lease_epoch=$4
           AND agent_id=$5 AND member_key=$6 AND ended_at IS NOT NULL AND outcome NOT IN ('ACTIVE','VERIFIED','DECOMPOSED')
         LIMIT 2 FOR SHARE",
    )
    .bind(&job.task_id)
    .bind(&job.node_id)
    .bind(job.node_version)
    .bind(epoch)
    .bind(&job.agent_id)
    .bind(&job.member_id)
    .fetch_all(&mut **tx)
    .await?;
    if rows.len() != 1 {
        return Err(conflict("author_session_mismatch"));
    }
    Ok(rows.remove(0))
}

impl PgRepositories {
    pub async fn reserve_recovery_job(
        &self,
        source: &ExternalVerificationJobRecord,
        ctx: &LeafVerificationContext,
        req: &CreateExternalVerificationJobRequest,
        operator: &str,
        execute: bool,
    ) -> Result<(), DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let sql = format!(
            "SELECT {SELECT_EXTERNAL_JOB_COLUMNS} FROM external_verification_jobs
                           WHERE job_id=$1 FOR UPDATE"
        );
        let row = sqlx::query(&sql)
            .bind(&source.job_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| conflict("source_missing"))?;
        if &decode_external_job(&row)? != source
            || source.operation != "submit_proof"
            || source.pending
            || source.status != "DONE"
            || source.verifier_target != "trusted"
        {
            return Err(conflict("source_changed"));
        }
        if req.operation != source.operation
            || req.verifier_target != source.verifier_target
            || req.agent_id != source.agent_id
            || req.member_id != source.member_id
            || req.authenticated_member != source.authenticated_member
            || req.instance_session != source.instance_session
            || req.request_digest != source.request_digest
            || req.payload_json != source.payload_json
            || req.node_id != source.node_id
            || req.task_id != source.task_id
            || req.node_version != source.node_version
            || req.node_version != ctx.node_version
            || ctx.lease_epoch.checked_add(1) != Some(req.lease_epoch)
            || !req.explicit_submission
            || operator.trim().is_empty()
        {
            return Err(conflict("recovery_input_mismatch"));
        }
        let locked = lock_context(&mut tx, &req.node_id, &req.task_id, &req.member_id).await?;
        if locked != *ctx
            || ctx.status != "OPEN"
            || ctx.claimed_by.is_some()
            || ctx.lease_expires_at.is_some()
        {
            return Err(conflict("node_not_open"));
        }
        let envelope: Value = serde_json::from_str(&source.verifier_request_json)
            .map_err(|_| conflict("invalid_source_request"))?;
        let content = envelope["content_sha256"]
            .as_str()
            .ok_or_else(|| conflict("invalid_source_request"))?;
        // Another original job for this same proof may have been selected
        // by a previous batch. Only the latest failed recovery can continue.
        let duplicate: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM external_verification_jobs WHERE node_id=$1
              AND (pending OR (lease_epoch > $2 AND operation='submit_proof' AND node_version=$3
                  AND CASE WHEN pg_input_is_valid(payload_json, 'jsonb')
                      THEN payload_json::jsonb #>> '{recovery,content_sha256}' =
                           $4 END)))
             OR EXISTS(SELECT 1 FROM contribution_sessions WHERE node_id=$1
               AND (outcome='ACTIVE' OR (node_version=$3 AND outcome='VERIFIED')))",
        )
        .bind(&source.node_id)
        .bind(source.lease_epoch)
        .bind(source.node_version)
        .bind(content)
        .fetch_one(&mut *tx)
        .await?;
        if duplicate {
            return Err(conflict("already_recovered_or_busy"));
        }
        let mut payload: Value =
            serde_json::from_str(&source.payload_json).map_err(|_| conflict("invalid_payload"))?;
        let epoch = payload["recovery"]["author_epoch"]
            .as_i64()
            .and_then(|n| i32::try_from(n).ok())
            .unwrap_or(source.lease_epoch);
        author_session(&mut tx, source, epoch).await?;
        if !execute {
            return Ok(tx.rollback().await?);
        }
        let expires = req.now + req.lease_ttl_seconds.max(60.0);
        payload
            .as_object_mut()
            .ok_or_else(|| conflict("invalid_payload"))?
            .remove("recovery");
        payload["recovery"] = json!({
            "content_sha256": content,
            "lease_expires_at": expires,
            "source_job_id": source.job_id, "operator": operator, "author_epoch": epoch,
            "context_sha256": fingerprint(locked, &payload)?,
        });
        let mut req = req.clone();
        req.payload_json = payload.to_string();
        if insert_reserved_job(&mut tx, &req).await?.is_none() {
            return Err(conflict("duplicate_submission"));
        }
        sqlx::query(
            "UPDATE nodes SET status='LEASED', lease_epoch=$2, lease_expires_at=$3
             WHERE node_id=$1",
        )
        .bind(&req.node_id)
        .bind(req.lease_epoch)
        .bind(expires)
        .execute(&mut *tx)
        .await?;
        crate::summary_changes::touch_node_summary_change(&mut tx, &req.node_id, &req.task_id)
            .await?;
        tx.commit().await?;
        Ok(())
    }
}

pub(super) async fn release(
    tx: &mut Tx<'_>,
    job: &ExternalVerificationJobRecord,
) -> Result<(), DataError> {
    if job.operation != "submit_proof" || !job.payload_json.contains("\"recovery\"") {
        return Ok(());
    }
    let update = sqlx::query(
        "UPDATE nodes SET status='OPEN', lease_expires_at=NULL
         WHERE node_id=$1 AND lease_epoch=$2 AND status='LEASED' AND claimed_by IS NULL",
    )
    .bind(&job.node_id)
    .bind(job.lease_epoch)
    .execute(&mut **tx)
    .await?;
    if update.rows_affected() == 1 {
        crate::summary_changes::touch_node_summary_change(tx, &job.node_id, &job.task_id).await?;
    }
    Ok(())
}

pub(super) async fn prepare_commit(
    tx: &mut Tx<'_>,
    job: &ExternalVerificationJobRecord,
    req: &CommitVerifiedProofRequest,
    started: std::time::Instant,
) -> Result<(), DataError> {
    if !job.payload_json.contains("\"recovery\"") {
        return Ok(());
    }
    let mut payload: Value =
        serde_json::from_str(&job.payload_json).map_err(|_| conflict("invalid_payload"))?;
    let Some(meta) = payload
        .as_object_mut()
        .and_then(|obj| obj.remove("recovery"))
    else {
        return Ok(());
    };
    if req.agent_id != job.agent_id
        || req.member_key != job.member_id
        || req.node_id != job.node_id
        || req.lease_epoch != job.lease_epoch
        || req.expected_version != job.node_version
        || req.submission_id.as_ref() != Some(&job.submission_id)
        || req.request_digest.as_ref() != Some(&job.request_digest)
        || payload["proof_body"] != req.proof_body
        || payload["helpers"] != req.helpers
        || payload["imports"] != json!(req.imports)
        || payload["tokens"] != json!([req.input_tokens, req.output_tokens, req.total_tokens])
    {
        return Err(conflict("recovery_input_changed"));
    }
    let ctx = lock_context(tx, &job.node_id, &job.task_id, &job.member_id).await?;
    if ctx.status != "LEASED"
        || ctx.claimed_by.is_some()
        || ctx.lease_epoch != job.lease_epoch
        || !ctx
            .lease_expires_at
            .is_some_and(|exp| exp > req.now + started.elapsed().as_secs_f64())
        || meta["context_sha256"] != fingerprint(ctx, &payload)?
    {
        return Err(conflict("recovery_context_changed"));
    }
    let epoch = meta["author_epoch"]
        .as_i64()
        .and_then(|n| i32::try_from(n).ok())
        .ok_or_else(|| conflict("author_session_mismatch"))?;
    // An existing receipt would make the normal commit return a replay
    // without closing our new session. Never transfer the lease in that case.
    let used: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM submission_receipts WHERE node_id=$1 AND lease_epoch=$2)
           OR EXISTS(SELECT 1 FROM contribution_sessions WHERE node_id=$1 AND lease_epoch=$2)",
    )
    .bind(&job.node_id)
    .bind(job.lease_epoch)
    .fetch_one(&mut **tx)
    .await?;
    if used {
        return Err(conflict("recovery_epoch_used"));
    }
    let author = author_session(tx, job, epoch).await?;
    let model: String = author.try_get("model_id")?;
    let family: String = author.try_get("model_family")?;
    let harness: String = author.try_get("harness")?;
    let version: String = author.try_get("harness_version")?;
    // This transfer and the normal proof commit share a savepoint. No client
    // ever sees an active author lease. Recovery adds zero prover wall time.
    sqlx::query(
        "UPDATE nodes SET claimed_by=$2, model_id=$3, model_family=$4, harness=$5,
                 harness_version=$6 WHERE node_id=$1",
    )
    .bind(&job.node_id)
    .bind(&job.agent_id)
    .bind(&model)
    .bind(&family)
    .bind(&harness)
    .bind(&version)
    .execute(&mut **tx)
    .await?;
    sqlx::query(INSERT_CONTRIBUTION_SESSION)
        .bind(&job.task_id)
        .bind(&job.node_id)
        .bind(job.node_version)
        .bind(job.lease_epoch)
        .bind(&job.agent_id)
        .bind(&job.member_id)
        .bind(model)
        .bind(family)
        .bind(harness)
        .bind(version)
        .bind(req.now)
        .execute(&mut **tx)
        .await?;
    Ok(())
}
