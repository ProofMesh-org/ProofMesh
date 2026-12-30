use super::*;

pub(in super::super) async fn review_count_counterexample(
    repo: &PgRepositories,
    actor: &PlannerActor,
    req: &ReviewCountCounterexampleRequest,
) -> Result<ReviewCountCounterexampleResult, DomainError> {
    let node_id = req.node_id.trim();
    if node_id.is_empty() {
        return Err(DomainError::BadRequest("node_id is required".into()));
    }
    let failure_id = req.failure_id;
    if failure_id <= 0 {
        return Err(DomainError::BadRequest(
            "failure_id must be a positive integer".into(),
        ));
    }
    let note = req.review_note.trim();
    if note.is_empty() || note.len() > 2048 {
        return Err(DomainError::BadRequest(
            "review_note must be non-empty and at most 2048 bytes".into(),
        ));
    }
    let reviewer = actor.member_id.as_deref().unwrap_or(actor.role.as_str());
    let mut tx = repo
        .pool
        .begin_read_write()
        .await
        .map_err(DataError::into_domain)?;
    let node = sqlx::query("SELECT task_id,version,status FROM nodes WHERE node_id=$1 FOR UPDATE")
        .bind(node_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx)?
        .ok_or_else(|| DomainError::NotFound(node_id.into()))?;
    authorize_locked_targets(&mut tx, actor, std::slice::from_ref(&node)).await?;
    let version: i32 = node.try_get("version").map_err(map_sqlx)?;
    let status: String = node.try_get("status").map_err(map_sqlx)?;
    let raw: String = sqlx::query_scalar("SELECT count_counterexample FROM negative_cache WHERE id=$1 AND node_id=$2 AND version=$3 AND count_counterexample IS NOT NULL FOR UPDATE")
        .bind(failure_id).bind(node_id).bind(version).fetch_optional(&mut *tx).await.map_err(map_sqlx)?
        .ok_or_else(|| DomainError::Conflict("counterexample is not for the current active node version".into()))?;
    let now = crate::lease_clock::lease_now(&mut tx, req.now)
        .await
        .map_err(DataError::into_domain)?;
    let mut evidence: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|e| DomainError::Internal(format!("invalid counterexample: {e}")))?;
    let disposition = if req.confirm {
        "CONFIRMED"
    } else {
        "DISMISSED"
    };
    let was_pending = {
        let prior = evidence
            .get("disposition")
            .and_then(|v| v.as_str())
            .unwrap_or("PENDING");
        if prior != "PENDING" && prior != disposition {
            return Err(DomainError::Conflict(
                "counterexample was already reviewed".into(),
            ));
        }
        prior == "PENDING"
    };
    if was_pending && req.confirm {
        if !matches!(status.as_str(), "OPEN" | "LEASED" | "NEEDS_REPLAN") {
            return Err(DomainError::Conflict(
                "confirmation requires an unresolved leaf".into(),
            ));
        }
        // A retained lease or legacy report has no closed session to promote.
        // Never infer one from the current claimant or the member alone.
        if let Some(epoch) = evidence["released_lease_epoch"]
            .as_i64()
            .and_then(|v| i32::try_from(v).ok())
            .filter(|&v| v > 0)
        {
            sqlx::query(
                "UPDATE contribution_sessions s SET outcome='FAILED_FALSE'
                 FROM negative_cache f
                 WHERE f.id=$1 AND s.node_id=f.node_id AND s.node_version=f.version
                   AND s.member_key=f.member_key AND s.lease_epoch=$2 AND s.outcome='FAILED'",
            )
            .bind(failure_id)
            .bind(epoch)
            .execute(&mut *tx)
            .await
            .map_err(map_sqlx)?;
        }
        if status == "LEASED" {
            sqlx::query(
                "UPDATE contribution_sessions
                 SET outcome = 'FORCE_RELEASED', ended_at = $1,
                     active_seconds = GREATEST(0.0, last_activity_at - started_at)
                 WHERE node_id = $2 AND outcome = 'ACTIVE'",
            )
            .bind(now)
            .bind(node_id)
            .execute(&mut *tx)
            .await
            .map_err(map_sqlx)?;
        }
        sqlx::query(
            "UPDATE nodes SET status='NEEDS_REPLAN',
             lease_released_at=CASE WHEN status='LEASED' THEN LEAST(lease_expires_at, $2) ELSE lease_released_at END,
             claimed_by=NULL,lease_started_at=NULL,lease_expires_at=NULL,\
             initial_activity_deadline_at=NULL,session_deadline_at=NULL,\
             max_verify_attempts=NULL,token_budget=NULL,verify_attempts_used=0 \
             WHERE node_id=$1",
        )
        .bind(node_id)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx)?;
    }
    if was_pending {
        evidence["disposition"] = serde_json::json!(disposition);
        evidence["review_note"] = serde_json::json!(note);
        evidence["reviewed_by"] = serde_json::json!(reviewer);
        evidence["reviewed_at"] = serde_json::json!(now);
        sqlx::query("UPDATE negative_cache SET count_counterexample=$1 WHERE id=$2")
            .bind(evidence.to_string())
            .bind(failure_id)
            .execute(&mut *tx)
            .await
            .map_err(map_sqlx)?;
    }
    tx.commit().await.map_err(map_sqlx)?;
    let resulting_status = if was_pending && req.confirm {
        "NEEDS_REPLAN"
    } else {
        status.as_str()
    };
    Ok(ReviewCountCounterexampleResult {
        node_id: node_id.to_string(),
        version,
        failure_id,
        disposition: disposition.into(),
        status: resulting_status.into(),
    })
}
