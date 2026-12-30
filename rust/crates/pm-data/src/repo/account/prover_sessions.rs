use super::*;

pub(super) async fn ensure_prover_slots(
    tx: &mut PgConnection,
    member_id: &str,
    default_agent_id: &str,
    for_update: bool,
) -> Result<Vec<ProverInstanceRow>, DataError> {
    if for_update {
        sqlx::query(
            "SELECT pg_advisory_xact_lock(
                 hashtext('pm_prover_slots'),
                 hashtext(current_schema() || ':' || lower($1))
             )",
        )
        .bind(member_id)
        .execute(&mut *tx)
        .await?;
    }
    let mut rows = fetch_prover_slots(tx, member_id, for_update).await?;
    if rows.is_empty() {
        sqlx::query(
            "INSERT INTO prover_instances(member_id, slot, agent_id) VALUES($1, 1, $2) \
             ON CONFLICT (member_id, slot) DO NOTHING",
        )
        .bind(member_id)
        .bind(default_agent_id)
        .execute(&mut *tx)
        .await?;
        rows = fetch_prover_slots(tx, member_id, for_update).await?;
    }
    Ok(rows)
}

pub(super) async fn fetch_prover_slots(
    tx: &mut PgConnection,
    member_id: &str,
    for_update: bool,
) -> Result<Vec<ProverInstanceRow>, DataError> {
    let sql = if for_update {
        "SELECT member_id, slot, agent_id, enabled, session_hash, issuer_hash, last_seen_at \
         FROM prover_instances WHERE LOWER(member_id) = LOWER($1) ORDER BY slot FOR UPDATE"
    } else {
        "SELECT member_id, slot, agent_id, enabled, session_hash, issuer_hash, last_seen_at \
         FROM prover_instances WHERE LOWER(member_id) = LOWER($1) ORDER BY slot"
    };
    let rows = sqlx::query(sql).bind(member_id).fetch_all(&mut *tx).await?;
    rows.iter()
        .map(|r| {
            Ok(ProverInstanceRow {
                member_id: r.try_get("member_id")?,
                slot: r.try_get("slot")?,
                agent_id: r.try_get("agent_id")?,
                enabled: r.try_get::<i32, _>("enabled")? != 0,
                session_hash: r.try_get("session_hash")?,
                issuer_hash: r.try_get("issuer_hash")?,
                last_seen_at: r.try_get("last_seen_at")?,
            })
        })
        .collect()
}

/// Lock the exact release set before sampling time. Both the lease cooldown
/// and the session end must reflect any wait for a concurrent node writer.
/// A member scope also covers legacy agents without a prover instance.
pub(super) async fn release_leased_nodes(
    tx: &mut PgConnection,
    member: Option<&str>,
    agent_ids: &[String],
    caller_now: Option<f64>,
) -> Result<(u64, f64), DataError> {
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT node_id FROM nodes
         WHERE status = 'LEASED' AND (claimed_by = ANY($1)
             OR ($2::text IS NOT NULL AND (claimed_by = $2 OR strpos(claimed_by, $2 || ':') = 1)))
         ORDER BY node_id FOR UPDATE",
    )
    .bind(agent_ids)
    .bind(member)
    .fetch_all(&mut *tx)
    .await?;
    let checked_at = match caller_now {
        Some(now) => crate::lease_clock::lease_now(tx, now).await?,
        None => crate::lease_clock::primary_now(tx).await?,
    };
    if !ids.is_empty() {
        sqlx::query(
            "UPDATE nodes SET status = 'OPEN', settlement_mode = NULL,
                              lease_released_at = LEAST(lease_expires_at, $2),
                              claimed_by = NULL, lease_started_at = NULL, lease_expires_at = NULL,
                              initial_activity_deadline_at = NULL, session_deadline_at = NULL,
                              max_verify_attempts = NULL, token_budget = NULL, verify_attempts_used = 0
             WHERE node_id = ANY($1)",
        )
        .bind(&ids)
        .bind(checked_at)
        .execute(tx)
        .await?;
    }
    Ok((ids.len() as u64, checked_at))
}

/// Release nodes (node_id ASC) before sessions (session_id ASC).
pub(super) async fn release_agents_nodes_then_sessions(
    tx: &mut PgConnection,
    agent_ids: &[String],
    caller_now: Option<f64>,
) -> Result<(u64, u64), DataError> {
    if agent_ids.is_empty() {
        return Ok((0, 0));
    }
    let (released, checked_at) = release_leased_nodes(tx, None, agent_ids, caller_now).await?;
    let sessions_res = sqlx::query(
        "WITH locked AS MATERIALIZED (
             SELECT session_id FROM contribution_sessions s
             WHERE NOT EXISTS (SELECT 1 FROM nodes n WHERE n.node_id = s.node_id
                 AND n.lease_epoch = s.lease_epoch AND n.status = 'VERIFYING')
             AND outcome = 'ACTIVE' AND agent_id = ANY($2)
             ORDER BY session_id ASC FOR UPDATE
         )
         UPDATE contribution_sessions
         SET outcome = 'RELEASED', ended_at = $1,
             active_seconds = GREATEST(0.0, last_activity_at - started_at)
         WHERE session_id IN (SELECT session_id FROM locked)",
    )
    .bind(checked_at)
    .bind(agent_ids)
    .execute(&mut *tx)
    .await?;
    Ok((released, sessions_res.rows_affected()))
}

pub(super) async fn release_prover_agent_tx(
    tx: &mut PgConnection,
    agent_id: &str,
    now: f64,
) -> Result<(), DataError> {
    let started = Instant::now();
    let ids = [agent_id.to_owned()];
    let (nodes_released, sessions_released) =
        release_agents_nodes_then_sessions(tx, &ids, Some(now)).await?;
    if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
        let ev = CheckpointEvent::new("data", "account_auth", "account.prover_or_revoke.done")
            .outcome(CheckpointOutcome::Ok)
            .elapsed_ms(started.elapsed().as_secs_f64() * 1000.0)
            .detail_kv("action", json!("release_prover_agent"))
            .detail_kv("agent_id", json!(agent_id))
            .detail_kv("sessions_released", json!(sessions_released))
            .detail_kv("nodes_released", json!(nodes_released));
        tracing::info!(
            target: CHECKPOINT_TARGET,
            checkpoint_json = %ev.to_json_line()
        );
    }
    Ok(())
}
