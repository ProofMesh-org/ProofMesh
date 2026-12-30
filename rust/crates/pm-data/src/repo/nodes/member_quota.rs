use crate::DataError;

// Sample the primary in a separate statement *after* the serializing locks.
// Transaction/statement start time can predate a lock wait. Taking the maximum
// with a Host clock would let a fast replica free a still-occupied slot.
pub(in crate::repo) async fn lease_now(
    db: &mut sqlx::PgConnection,
    caller_now: f64,
) -> Result<f64, DataError> {
    #[cfg(debug_assertions)]
    if simulated_fixture_time(caller_now) {
        let fixture: bool =
            sqlx::query_scalar("SELECT current_schema() ~ '^pm_.*_[0-9a-f]{16,32}$'")
                .fetch_one(&mut *db)
                .await?;
        if fixture {
            return Ok(caller_now);
        }
    }
    #[cfg(not(debug_assertions))]
    let _ = caller_now;
    Ok(
        sqlx::query_scalar("SELECT extract(epoch FROM clock_timestamp())::float8")
            .fetch_one(db)
            .await?,
    )
}

// Integration tests link the library without cfg(test). Disposable PG fixtures
// replay historical requests (including a 36-hour storage window) or advance
// Tokio's virtual clock. Compare to the injecting process, never to PostgreSQL:
// a Host/primary clock offset must not itself select the simulated clock.
#[cfg(debug_assertions)]
fn simulated_fixture_time(caller_now: f64) -> bool {
    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    tokio::time::Instant::now().into_std() > Instant::now()
        || SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .is_ok_and(|now| now.as_secs_f64() - caller_now > 86_400.0)
}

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
) -> Result<f64, DataError> {
    let enabled = lock_claim_gates(db, member, agent_id, limit.is_some()).await?;
    let checked_at = lease_now(db, now).await?;
    check_instance_at(db, agent_id, enabled, checked_at).await?;
    if let Some(limit) = limit {
        check_limit_at(db, member, limit, checked_at).await?;
    }
    Ok(checked_at)
}

// Extensions and durable conversions already occupy a slot. Serialize them
// with both claim gates, then check that the lease is still live under the
// node lock. Running new-claim capacity checks would count their own slot.
// Retained-child transfers check capacity after releasing the parent lease.
pub(in crate::repo) async fn lock_claim_gates(
    db: &mut sqlx::PgConnection,
    member: &str,
    agent_id: &str,
    serialize_member: bool,
) -> Result<Option<i32>, DataError> {
    if serialize_member {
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
    let checked_at = lease_now(db, now).await?;
    check_instance_at(db, agent_id, inst_enabled, checked_at).await
}

async fn check_instance_at(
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
pub(super) async fn lock_member(
    db: &mut sqlx::PgConnection,
    member: &str,
) -> Result<(), DataError> {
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
    let checked_at = lease_now(db, now).await?;
    check_limit_at(db, member, limit, checked_at).await
}

async fn check_limit_at(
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
    SELECT 1 FROM proof_quota
    WHERE NOT released AND quota_until > $2
      AND left(split_part(claimed_by, ':', 1), 64) = left(split_part($1, ':', 1), 64)
      AND claimed_by = $1
)";

const COUNT_MEMBER_ACTIVE_LEASES: &str = "
SELECT COUNT(*)
FROM proof_quota
WHERE NOT released AND quota_until > $3
  AND left(split_part(claimed_by, ':', 1), 64) = left(split_part($1, ':', 1), 64)
  AND (claimed_by = $1 OR strpos(claimed_by, $2) = 1)";
