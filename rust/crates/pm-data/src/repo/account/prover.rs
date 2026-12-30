use super::*;
use crate::lease_clock::lease_now;

pub(super) async fn prover_snapshot_raw(
    repo: &PgRepositories,
    member_id: &str,
    default_agent_id: &str,
    activity: bool,
    now: f64,
) -> Result<ProverSnapshotRaw, DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    let mut instances = fetch_prover_slots(&mut tx, member_id, false).await?;
    if instances.is_empty() {
        instances.push(ProverInstanceRow {
            member_id: member_id.to_string(),
            slot: 1,
            agent_id: default_agent_id.to_string(),
            enabled: true,
            session_hash: None,
            issuer_hash: None,
            last_seen_at: None,
        });
    }
    let prefix = format!("{member_id}:");
    let lease_rows = sqlx::query(
        "SELECT claimed_by, node_id, job_id IS NOT NULL AS verifying, released FROM proof_quota \
             WHERE quota_until > $1 \
               AND (claimed_by = $2 OR strpos(claimed_by, $3) = 1)",
    )
    .bind(now)
    .bind(member_id)
    .bind(&prefix)
    .fetch_all(&mut *tx)
    .await?;
    let mut active_leases = Vec::new();
    let mut verifying = Vec::new();
    for row in lease_rows {
        let entry = ProverLeaseEntry {
            claimed_by: row.try_get("claimed_by")?,
            node_id: row.try_get("node_id")?,
        };
        let occupied = !row.try_get::<bool, _>("released")?;
        if row.try_get("verifying")? {
            verifying.push(ProverVerificationEntry {
                claimed_by: entry.claimed_by.clone(),
                node_id: entry.node_id.clone(),
                quota_occupied: occupied,
            });
        }
        if occupied {
            active_leases.push(entry);
        }
    }
    let mut solved_last_hour = BTreeMap::new();
    if activity {
        let solved_rows = sqlx::query(
            "SELECT agent_id, COUNT(DISTINCT node_id) AS cnt \
                 FROM contribution_sessions \
                 WHERE member_key = $1 AND outcome = 'VERIFIED' \
                   AND ended_at > $2 AND ended_at <= $3 \
                 GROUP BY agent_id",
        )
        .bind(member_id)
        .bind(now - 3600.0)
        .bind(now)
        .fetch_all(&mut *tx)
        .await?;
        for r in solved_rows {
            let agent_id: String = r.try_get("agent_id")?;
            let cnt: i64 = r.try_get("cnt")?;
            solved_last_hour.insert(agent_id, cnt);
        }
    }
    tx.commit().await?;
    Ok(ProverSnapshotRaw {
        instances,
        active_leases,
        verifying,
        solved_last_hour,
    })
}
pub(super) async fn prover_configure(
    repo: &PgRepositories,
    member_id: &str,
    cmd: &ProverConfigureCommand,
    default_agent_id: &str,
    new_agent_ids: &[String],
) -> Result<(), DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    let rows = ensure_prover_slots(&mut tx, member_id, default_agent_id, true).await?;
    let canonical_member = rows
        .first()
        .map(|r| r.member_id.as_str())
        .unwrap_or(member_id);
    match cmd {
        ProverConfigureCommand::Count(count) => {
            let target = *count as usize;
            let enabled: Vec<i32> = rows.iter().filter(|r| r.enabled).map(|r| r.slot).collect();
            if enabled.len() > target {
                for &slot in &enabled[target..] {
                    sqlx::query(
                        "UPDATE prover_instances SET enabled = 0 \
                             WHERE LOWER(member_id) = LOWER($1) AND slot = $2",
                    )
                    .bind(canonical_member)
                    .bind(slot)
                    .execute(&mut *tx)
                    .await?;
                }
            } else {
                let need = target - enabled.len();
                let disabled: Vec<i32> =
                    rows.iter().filter(|r| !r.enabled).map(|r| r.slot).collect();
                for &slot in disabled.iter().take(need) {
                    sqlx::query(
                        "UPDATE prover_instances SET enabled = 1 \
                             WHERE LOWER(member_id) = LOWER($1) AND slot = $2",
                    )
                    .bind(canonical_member)
                    .bind(slot)
                    .execute(&mut *tx)
                    .await?;
                }
                let mut id_iter = new_agent_ids.iter();
                for slot in (rows.len() as i32 + 1)..=(*count) {
                    let agent_id = id_iter.next().ok_or_else(|| {
                        DataError::Query("insufficient pre-generated agent IDs".into())
                    })?;
                    sqlx::query(
                        "INSERT INTO prover_instances(member_id, slot, agent_id) \
                             VALUES($1, $2, $3)",
                    )
                    .bind(canonical_member)
                    .bind(slot)
                    .bind(agent_id)
                    .execute(&mut *tx)
                    .await?;
                }
            }
        }
        ProverConfigureCommand::Stop(slots) => {
            let existing: std::collections::BTreeSet<i32> = rows.iter().map(|r| r.slot).collect();
            if slots.iter().any(|s| !existing.contains(s)) {
                return Err(DataError::NotFound("unknown slot".into()));
            }
            for &slot in slots {
                sqlx::query(
                    "UPDATE prover_instances SET enabled = 0 \
                         WHERE LOWER(member_id) = LOWER($1) AND slot = $2",
                )
                .bind(canonical_member)
                .bind(slot)
                .execute(&mut *tx)
                .await?;
            }
        }
    }
    tx.commit().await?;
    Ok(())
}
pub(super) async fn prover_attach(
    repo: &PgRepositories,
    member_id: &str,
    issuer_hash: &str,
    slot: i32,
    default_agent_id: &str,
    new_session_hash: &str,
    now: f64,
) -> Result<String, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    let rows = ensure_prover_slots(&mut tx, member_id, default_agent_id, true).await?;
    let row = rows
        .into_iter()
        .find(|r| r.slot == slot)
        .ok_or_else(|| DataError::Conflict("slot is not enabled".into()))?;
    if !row.enabled {
        return Err(DataError::Conflict("slot is not enabled".into()));
    }
    let checked_at = lease_now(&mut tx, now).await?;
    if row.session_hash.is_some()
        && row
            .last_seen_at
            .is_some_and(|seen| seen > checked_at - PROVER_HEARTBEAT_TTL_SECS)
    {
        return Err(DataError::Conflict(
            "slot already has a connected Prover".into(),
        ));
    }
    release_prover_agent_tx(&mut tx, &row.agent_id, checked_at).await?;
    sqlx::query(
        "UPDATE prover_instances SET session_hash = $1, issuer_hash = $2, last_seen_at = $3 \
             WHERE LOWER(member_id) = LOWER($4) AND slot = $5",
    )
    .bind(new_session_hash)
    .bind(issuer_hash)
    .bind(checked_at)
    .bind(member_id)
    .bind(slot)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(row.agent_id)
}
pub(super) async fn prover_session_hash(
    repo: &PgRepositories,
    member_id: &str,
    agent_id: &str,
) -> Result<Option<Option<String>>, DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    let row = sqlx::query(
        "SELECT session_hash FROM prover_instances WHERE LOWER(member_id) = LOWER($1) AND agent_id = $2",
    )
    .bind(member_id)
    .bind(agent_id)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    match row {
        None => Ok(None),
        Some(r) => Ok(Some(r.try_get("session_hash")?)),
    }
}
pub(super) async fn prover_revoke(
    repo: &PgRepositories,
    member_id: &str,
    agent_id: &str,
    expected_session_hash: &str,
    now: f64,
) -> Result<(), DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    let row = sqlx::query(
        "SELECT session_hash FROM prover_instances \
             WHERE LOWER(member_id) = LOWER($1) AND agent_id = $2 FOR UPDATE",
    )
    .bind(member_id)
    .bind(agent_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Err(DataError::NotFound(agent_id.to_string()));
    };
    let current: Option<String> = row.try_get("session_hash")?;
    if current.as_deref() != Some(expected_session_hash) {
        return Err(DataError::Conflict("节点会话已变化，请刷新后重试".into()));
    }
    release_prover_agent_tx(&mut tx, agent_id, now).await?;
    sqlx::query(
        "UPDATE prover_instances SET enabled = 0, session_hash = NULL, issuer_hash = NULL \
             WHERE LOWER(member_id) = LOWER($1) AND agent_id = $2",
    )
    .bind(member_id)
    .bind(agent_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}
pub(super) async fn prover_pulse(
    repo: &PgRepositories,
    session_hash: &str,
    disconnect: bool,
    now: f64,
) -> Result<ProverPulseResult, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    // Sample after the slot lock: a pulse queued behind another writer
    // must neither revive an expired session nor move last_seen_at backwards.
    let row = sqlx::query(
        "SELECT enabled, agent_id, last_seen_at FROM prover_instances
         WHERE session_hash = $1 FOR UPDATE",
    )
    .bind(session_hash)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| DataError::NotFound("Prover session expired".into()))?;
    let checked_at = lease_now(&mut tx, now).await?;
    let last_seen: Option<f64> = row.try_get("last_seen_at")?;
    if !last_seen.is_some_and(|seen| seen > checked_at - PROVER_HEARTBEAT_TTL_SECS) {
        return Err(DataError::NotFound("Prover session expired".into()));
    }
    sqlx::query("UPDATE prover_instances SET last_seen_at = $1 WHERE session_hash = $2")
        .bind(checked_at)
        .bind(session_hash)
        .execute(&mut *tx)
        .await?;
    let enabled = row.try_get::<i32, _>("enabled")? != 0;
    let agent_id: String = row.try_get("agent_id")?;
    let held: Option<String> = sqlx::query(
        "SELECT node_id FROM proof_quota \
             WHERE NOT released AND claimed_by = $1 AND quota_until > $2 LIMIT 1",
    )
    .bind(&agent_id)
    .bind(checked_at)
    .fetch_optional(&mut *tx)
    .await?
    .map(|r| r.try_get("node_id"))
    .transpose()?;
    let stop = disconnect || (!enabled && held.is_none());
    if stop {
        release_prover_agent_tx(&mut tx, &agent_id, checked_at).await?;
        sqlx::query(
            "UPDATE prover_instances SET session_hash = NULL, issuer_hash = NULL \
                 WHERE session_hash = $1",
        )
        .bind(session_hash)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(ProverPulseResult {
        agent_id,
        broadcasts: None,
        stop,
        enabled,
        node_id: if stop { None } else { held },
    })
}
