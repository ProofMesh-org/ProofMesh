use crate::DataError;

// Direct and SKIP LOCKED claims compete for both member quota and single-slot
// prover-instance exclusivity. Lock order is strictly:
//   github_members (S) -> pm_member_lease advisory lock (when limit is set)
//   -> prover_instances row (FOR UPDATE) -> nodes -> tasks (FOR SHARE)
//   -> contribution_sessions.
pub(super) async fn enforce_claim_gates(
    db: &mut sqlx::PgConnection,
    member: &str,
    agent_id: &str,
    limit: Option<i64>,
    now: f64,
) -> Result<(), DataError> {
    let enabled = lock_claim_gates(db, member, agent_id, limit).await?;
    check_locked_instance(db, agent_id, enabled, now).await?;
    if let Some(limit) = limit {
        check_locked_limit(db, member, limit, now).await?;
    }
    Ok(())
}

// Retained-child transfers need the same locks before touching nodes, but
// can only check capacity after releasing the parent lease.
pub(super) async fn lock_claim_gates(
    db: &mut sqlx::PgConnection,
    member: &str,
    agent_id: &str,
    limit: Option<i64>,
) -> Result<Option<i32>, DataError> {
    if limit.is_some() {
        lock_member(db, member).await?;
    }
    Ok(sqlx::query_scalar(LOCK_PROVER_INSTANCE)
        .bind(agent_id)
        .fetch_optional(db)
        .await?)
}

pub(super) async fn check_locked_instance(
    db: &mut sqlx::PgConnection,
    agent_id: &str,
    inst_enabled: Option<i32>,
    now: f64,
) -> Result<(), DataError> {
    let Some(enabled) = inst_enabled else {
        return Ok(());
    };
    if enabled == 0 {
        return Err(DataError::Conflict(
            "INSTANCE_STOPPING: Prover instance is stopping".into(),
        ));
    }
    let busy: bool = sqlx::query_scalar(INSTANCE_HAS_ACTIVE_LEASE)
        .bind(agent_id)
        .bind(now)
        .fetch_one(&mut *db)
        .await?;
    if busy {
        return Err(DataError::Conflict(
            "INSTANCE_BUSY: Prover instance already has a task".into(),
        ));
    }
    Ok(())
}

// Take the same member lock before node rows, including for a retained child.
// Check capacity only after its parent has released its lease in this transaction.
async fn lock_member(db: &mut sqlx::PgConnection, member: &str) -> Result<(), DataError> {
    sqlx::query(
        "SELECT pg_advisory_xact_lock(\
         hashtext('pm_member_lease'), hashtext(current_schema() || ':' || lower($1)))",
    )
    .bind(member)
    .execute(&mut *db)
    .await?;
    Ok(())
}

pub(super) async fn check_locked_limit(
    db: &mut sqlx::PgConnection,
    member: &str,
    limit: i64,
    now: f64,
) -> Result<(), DataError> {
    let prefix = format!("{member}:");
    let active_count: i64 = sqlx::query_scalar(COUNT_MEMBER_ACTIVE_LEASES)
        .bind(member)
        .bind(&prefix)
        .bind(now)
        .fetch_one(&mut *db)
        .await?;
    if active_count >= limit {
        return Err(DataError::Conflict(
            "LEASE_LIMIT_REACHED: active lease limit reached for member".into(),
        ));
    }
    Ok(())
}

const LOCK_PROVER_INSTANCE: &str =
    "SELECT enabled FROM prover_instances WHERE agent_id = $1 FOR UPDATE";

// Match the partial expression index in migration 0043. Both the full agent ID
// and every literal member prefix share this first component. Truncation or
// embedded colons can cause collisions, so the original checks remain decisive.
const INSTANCE_HAS_ACTIVE_LEASE: &str = "
SELECT EXISTS(
    SELECT 1 FROM nodes
    WHERE status = 'LEASED' AND lease_expires_at > $2
      AND left(split_part(claimed_by, ':', 1), 64) = left(split_part($1, ':', 1), 64)
      AND claimed_by = $1
)";

const COUNT_MEMBER_ACTIVE_LEASES: &str = "
SELECT COUNT(*)
FROM nodes
WHERE status = 'LEASED'
  AND lease_expires_at > $3
  AND left(split_part(claimed_by, ':', 1), 64) = left(split_part($1, ':', 1), 64)
  AND (claimed_by = $1 OR strpos(claimed_by, $2) = 1)";
