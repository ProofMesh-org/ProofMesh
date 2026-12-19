use crate::DataError;

// Direct and SKIP LOCKED claims compete for the same final slot.
pub(super) async fn enforce_member_limit(
    db: &mut sqlx::PgConnection,
    member: &str,
    limit: Option<i64>,
    now: f64,
) -> Result<(), DataError> {
    if let Some(limit) = limit {
        lock_member(db, member).await?;
        check_locked_limit(db, member, limit, now).await?;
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
         hashtext('pm_member_lease'), hashtext(current_schema() || ':' || $1))",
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

const COUNT_MEMBER_ACTIVE_LEASES: &str = "
SELECT COUNT(*)
FROM nodes
WHERE status = 'LEASED'
  AND lease_expires_at > $3
  AND (claimed_by = $1 OR strpos(claimed_by, $2) = 1)";
