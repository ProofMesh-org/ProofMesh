use super::*;

async fn revoke_token_cascade(
    repo: &PgRepositories,
    token_id: &str,
    owner_member_id: Option<&str>,
    now: f64,
) -> Result<MemberPatRecord, DataError> {
    let started = Instant::now();
    let mut tx = repo.pool.begin_read_write().await?;
    // Unlocked lookup followed by `lock_member_pat` BEFORE `UPDATE member_tokens`
    // eliminates READ COMMITTED write-skew when revoking the last two active
    // prover PATs concurrently (`BLIND-J5-07`).
    let token_member: Option<String> =
        sqlx::query_scalar("SELECT member_id FROM member_tokens WHERE token_id = $1")
            .bind(token_id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(token_member) = token_member else {
        return Err(DataError::NotFound(token_id.to_string()));
    };
    if let Some(member) = owner_member_id {
        if !token_member.eq_ignore_ascii_case(member) {
            return Err(DataError::NotFound(token_id.to_string()));
        }
    }
    lock_member_pat(&mut tx, &token_member).await?;
    let row = match owner_member_id {
        Some(member) => {
            sqlx::query(
                "UPDATE member_tokens SET revoked_at = COALESCE(revoked_at, $1) \
                 WHERE token_id = $2 AND LOWER(member_id) = LOWER($3) \
                 RETURNING token_id, token_hash, token_hint, label, member_id, role, roles, \
                           created_at, expires_at, revoked_at, last_used_at",
            )
            .bind(now)
            .bind(token_id)
            .bind(member)
            .fetch_optional(&mut *tx)
            .await?
        }
        None => {
            sqlx::query(
                "UPDATE member_tokens SET revoked_at = COALESCE(revoked_at, $1) \
                 WHERE token_id = $2 \
                 RETURNING token_id, token_hash, token_hint, label, member_id, role, roles, \
                           created_at, expires_at, revoked_at, last_used_at",
            )
            .bind(now)
            .bind(token_id)
            .fetch_optional(&mut *tx)
            .await?
        }
    };
    let Some(row) = row else {
        return Err(DataError::NotFound(token_id.to_string()));
    };
    let token_hash: String = row.try_get("token_hash")?;
    let record = decode_pat_row(&row, now)?;
    let cleared_agents: Vec<String> = sqlx::query_scalar(
        "WITH locked AS MATERIALIZED (
             SELECT member_id, slot, agent_id FROM prover_instances
             WHERE LOWER(member_id) = LOWER($1) AND issuer_hash = $2
             ORDER BY slot ASC FOR UPDATE
         )
         UPDATE prover_instances p SET session_hash = NULL, issuer_hash = NULL
         FROM locked
         WHERE p.member_id = locked.member_id AND p.slot = locked.slot
         RETURNING p.agent_id",
    )
    .bind(&record.member_id)
    .bind(&token_hash)
    .fetch_all(&mut *tx)
    .await?;
    let has_prover_role = record.roles.iter().any(|r| {
        matches!(
            r.as_str(),
            "prover" | "planner" | "admin" | "member" | "maintainer"
        )
    });
    let other_active_prover_pats: i64 = if has_prover_role {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM member_tokens
             WHERE LOWER(member_id) = LOWER($1)
               AND token_id != $2
               AND revoked_at IS NULL
               AND (expires_at IS NULL OR expires_at > $3)
               AND (role IN ('prover', 'planner', 'admin', 'member', 'maintainer')
                    OR roles LIKE '%\"prover\"%'
                    OR roles LIKE '%\"planner\"%'
                    OR roles LIKE '%\"admin\"%'
                    OR roles LIKE '%\"member\"%'
                    OR roles LIKE '%\"maintainer\"%')",
        )
        .bind(&record.member_id)
        .bind(token_id)
        .bind(now)
        .fetch_one(&mut *tx)
        .await?
    } else {
        1
    };
    let release_member_wide = has_prover_role && other_active_prover_pats == 0;
    let released_node_ids: Vec<String> = if release_member_wide {
        sqlx::query_scalar(
            "WITH locked AS MATERIALIZED (
                 SELECT node_id FROM nodes
                 WHERE status = 'LEASED'
                   AND (claimed_by = $1 OR strpos(claimed_by, $1 || ':') = 1)
                 ORDER BY node_id ASC FOR UPDATE
             )
             UPDATE nodes SET status = 'OPEN', lease_released_at = LEAST(lease_expires_at, $2),
                              claimed_by = NULL, lease_started_at = NULL, lease_expires_at = NULL,
                              initial_activity_deadline_at = NULL, session_deadline_at = NULL,
                              max_verify_attempts = NULL, token_budget = NULL, verify_attempts_used = 0
             WHERE node_id IN (SELECT node_id FROM locked)
             RETURNING node_id",
        )
        .bind(&record.member_id)
        .bind(now)
        .fetch_all(&mut *tx)
        .await?
    } else if !cleared_agents.is_empty() {
        sqlx::query_scalar(
            "WITH locked AS MATERIALIZED (
                 SELECT node_id FROM nodes
                 WHERE status = 'LEASED' AND claimed_by = ANY($1)
                 ORDER BY node_id ASC FOR UPDATE
             )
             UPDATE nodes SET status = 'OPEN', lease_released_at = LEAST(lease_expires_at, $2),
                              claimed_by = NULL, lease_started_at = NULL, lease_expires_at = NULL,
                              initial_activity_deadline_at = NULL, session_deadline_at = NULL,
                              max_verify_attempts = NULL, token_budget = NULL, verify_attempts_used = 0
             WHERE node_id IN (SELECT node_id FROM locked)
             RETURNING node_id",
        )
        .bind(&cleared_agents)
        .bind(now)
        .fetch_all(&mut *tx)
        .await?
    } else {
        Vec::new()
    };
    let sessions_revoked: u64 = if release_member_wide {
        sqlx::query(
            "WITH locked AS MATERIALIZED (
                 SELECT session_id FROM contribution_sessions s
                 WHERE NOT EXISTS (SELECT 1 FROM nodes n WHERE n.node_id = s.node_id
                     AND n.lease_epoch = s.lease_epoch AND n.status = 'VERIFYING')
                 AND outcome = 'ACTIVE' AND member_key = $2
                 ORDER BY session_id ASC FOR UPDATE
             )
             UPDATE contribution_sessions
                 SET outcome = 'REVOKED', ended_at = $1,
                     active_seconds = GREATEST(0.0, last_activity_at - started_at)
             WHERE session_id IN (SELECT session_id FROM locked)",
        )
        .bind(now)
        .bind(&record.member_id)
        .execute(&mut *tx)
        .await?
        .rows_affected()
    } else if !cleared_agents.is_empty() {
        sqlx::query(
            "WITH locked AS MATERIALIZED (
                 SELECT session_id FROM contribution_sessions s
                 WHERE NOT EXISTS (SELECT 1 FROM nodes n WHERE n.node_id = s.node_id
                     AND n.lease_epoch = s.lease_epoch AND n.status = 'VERIFYING')
                 AND outcome = 'ACTIVE' AND member_key = $2 AND agent_id = ANY($3)
                 ORDER BY session_id ASC FOR UPDATE
             )
             UPDATE contribution_sessions
                 SET outcome = 'REVOKED', ended_at = $1,
                     active_seconds = GREATEST(0.0, last_activity_at - started_at)
             WHERE session_id IN (SELECT session_id FROM locked)",
        )
        .bind(now)
        .bind(&record.member_id)
        .bind(&cleared_agents)
        .execute(&mut *tx)
        .await?
        .rows_affected()
    } else {
        0
    };
    tx.commit().await?;
    if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
        let ev = CheckpointEvent::new("data", "account_auth", "account.prover_or_revoke.done")
            .outcome(CheckpointOutcome::Ok)
            .elapsed_ms(started.elapsed().as_secs_f64() * 1000.0)
            .member_id(Some(record.member_id.as_str()))
            .detail_kv("sessions_revoked", json!(sessions_revoked))
            .detail_kv("nodes_released", json!(released_node_ids.len() as u64))
            .detail_kv("action", json!("revoke_member_token"))
            .detail_kv("token_id", json!(token_id))
            .detail_kv(
                "prover_instances_cleared",
                json!(cleared_agents.len() as u64),
            );
        tracing::info!(
            target: CHECKPOINT_TARGET,
            checkpoint_json = %ev.to_json_line()
        );
    }
    Ok(record)
}

pub(super) async fn revoke_own_member_token(
    repo: &PgRepositories,
    member_id: &str,
    token_id: &str,
    now: f64,
) -> Result<MemberPatRecord, DataError> {
    revoke_token_cascade(repo, token_id, Some(member_id), now).await
}

pub(super) async fn revoke_member_token(
    repo: &PgRepositories,
    token_id: &str,
    now: f64,
) -> Result<AdminMemberTokenRecord, DataError> {
    let pat = revoke_token_cascade(repo, token_id, None, now).await?;
    Ok(AdminMemberTokenRecord {
        participant_worker_id: None,
        token_id: Some(pat.token_id),
        token_hint: pat.token_hint,
        label: pat.label,
        member_id: pat.member_id,
        role: pat.role,
        roles: pat.roles,
        created_at: Some(pat.created_at),
        expires_at: pat.expires_at,
        revoked_at: pat.revoked_at,
        last_used_at: pat.last_used_at,
        active: pat.active,
        source: "pat".into(),
    })
}
