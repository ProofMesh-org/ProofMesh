use super::*;

pub(super) async fn prover_snapshot_raw(
    repo: &PgRepositories,
    member_id: &str,
    default_agent_id: &str,
    activity: bool,
    now: f64,
) -> Result<ProverSnapshotRaw, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    let instances = ensure_prover_slots(&mut tx, member_id, default_agent_id, false).await?;
    let prefix = format!("{member_id}:");
    let lease_rows = sqlx::query(
        "SELECT claimed_by, node_id FROM nodes \
             WHERE status = 'LEASED' AND lease_expires_at > $1 \
               AND (claimed_by = $2 OR strpos(claimed_by, $3) = 1)",
    )
    .bind(now)
    .bind(member_id)
    .bind(&prefix)
    .fetch_all(&mut *tx)
    .await?;
    let active_leases = lease_rows
        .iter()
        .map(|r| {
            Ok(ProverLeaseEntry {
                claimed_by: r.try_get("claimed_by")?,
                node_id: r.try_get("node_id")?,
            })
        })
        .collect::<Result<Vec<_>, DataError>>()?;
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
    let goldbach_points = if activity {
        let receipt: Option<String> = sqlx::query_scalar(
            "SELECT value FROM runtime_settings r JOIN github_members g
                 ON r.name = 'goldbach_points:user:' || g.github_id::text
                 WHERE g.member_id = $1",
        )
        .bind(member_id)
        .fetch_optional(&mut *tx)
        .await?;
        receipt.and_then(|value| serde_json::from_str(&value).ok())
    } else {
        None
    };
    tx.commit().await?;
    Ok(ProverSnapshotRaw {
        goldbach_points,
        instances,
        active_leases,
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
    match cmd {
        ProverConfigureCommand::Count(count) => {
            let target = *count as usize;
            let enabled: Vec<i32> = rows.iter().filter(|r| r.enabled).map(|r| r.slot).collect();
            if enabled.len() > target {
                for &slot in &enabled[target..] {
                    sqlx::query(
                        "UPDATE prover_instances SET enabled = 0 \
                             WHERE member_id = $1 AND slot = $2",
                    )
                    .bind(member_id)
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
                             WHERE member_id = $1 AND slot = $2",
                    )
                    .bind(member_id)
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
                    .bind(member_id)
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
                         WHERE member_id = $1 AND slot = $2",
                )
                .bind(member_id)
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
    issuer: ProverIssuer<'_>,
    slot: i32,
    default_agent_id: &str,
    new_session_hash: &str,
    now: f64,
) -> Result<String, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    // Take the device lock before the slot. A concurrent replacement
    // either fences this attach or commits first and invalidates the hash.
    let issuer_hash = match issuer {
        ProverIssuer::Other(hash) => hash,
        ProverIssuer::Device(hash) => {
            let active = sqlx::query("SELECT 1 FROM github_devices d JOIN github_members m USING(github_id)
                    WHERE d.token_hash=$1 AND m.member_id=$2 AND d.role IN ('prover','planner') FOR SHARE OF d")
                    .bind(hash).bind(member_id).fetch_optional(&mut *tx).await?;
            if active.is_none() {
                return Err(DataError::InvalidGitHubSession);
            }
            hash
        }
    };
    let rows = ensure_prover_slots(&mut tx, member_id, default_agent_id, true).await?;
    let row = rows
        .into_iter()
        .find(|r| r.slot == slot)
        .ok_or_else(|| DataError::Conflict("slot is not enabled".into()))?;
    if !row.enabled {
        return Err(DataError::Conflict("slot is not enabled".into()));
    }
    if row.session_hash.is_some()
        && row
            .last_seen_at
            .is_some_and(|seen| seen > now - PROVER_HEARTBEAT_TTL_SECS)
    {
        return Err(DataError::Conflict(
            "slot already has a connected Prover".into(),
        ));
    }
    release_prover_agent_tx(&mut tx, &row.agent_id, now).await?;
    sqlx::query(
        "UPDATE prover_instances SET session_hash = $1, issuer_hash = $2, last_seen_at = $3 \
             WHERE member_id = $4 AND slot = $5",
    )
    .bind(new_session_hash)
    .bind(issuer_hash)
    .bind(now)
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
        "SELECT session_hash FROM prover_instances WHERE member_id = $1 AND agent_id = $2",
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
             WHERE member_id = $1 AND agent_id = $2 FOR UPDATE",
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
             WHERE member_id = $1 AND agent_id = $2",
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
    let row = sqlx::query(
        "UPDATE prover_instances SET last_seen_at = $1 \
             WHERE session_hash = $2 AND last_seen_at > $3 \
             RETURNING enabled, agent_id",
    )
    .bind(now)
    .bind(session_hash)
    .bind(now - PROVER_HEARTBEAT_TTL_SECS)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Err(DataError::NotFound("Prover session expired".into()));
    };
    let enabled = row.try_get::<i32, _>("enabled")? != 0;
    let agent_id: String = row.try_get("agent_id")?;
    let held: Option<String> = sqlx::query(
        "SELECT node_id FROM nodes \
             WHERE status = 'LEASED' AND claimed_by = $1 AND lease_expires_at > $2 LIMIT 1",
    )
    .bind(&agent_id)
    .bind(now)
    .fetch_optional(&mut *tx)
    .await?
    .map(|r| r.try_get("node_id"))
    .transpose()?;
    let stop = disconnect || (!enabled && held.is_none());
    if stop {
        release_prover_agent_tx(&mut tx, &agent_id, now).await?;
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
