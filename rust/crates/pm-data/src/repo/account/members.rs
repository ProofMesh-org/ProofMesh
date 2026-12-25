use super::*;

pub(super) async fn create_member_token(
    repo: &PgRepositories,
    params: &InsertPatParams,
    max_active: i64,
) -> Result<MemberPatRecord, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    let record = insert_pat(&mut tx, params, max_active).await?;
    tx.commit().await?;
    Ok(record)
}

pub(super) async fn insert_pat(
    conn: &mut PgConnection,
    params: &InsertPatParams,
    max_active: i64,
) -> Result<MemberPatRecord, DataError> {
    lock_member_pat(conn, &params.member_id).await?;
    let active_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM member_tokens \
         WHERE LOWER(member_id) = LOWER($1) \
           AND revoked_at IS NULL \
           AND (expires_at IS NULL OR expires_at > $2)",
    )
    .bind(&params.member_id)
    .bind(params.created_at)
    .fetch_one(&mut *conn)
    .await?;
    if active_count >= max_active {
        return Err(DataError::Conflict(format!(
            "active token limit reached (maximum {max_active})"
        )));
    }
    let roles_json = serde_json::to_string(&params.roles)
        .map_err(|e| DataError::Query(format!("serialize roles: {e}")))?;
    let row = sqlx::query(
        "INSERT INTO member_tokens \
         (token_id, token_hash, token_hint, member_id, role, roles, label, created_by, created_at, expires_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
         RETURNING token_id, token_hint, label, member_id, role, roles, \
                   created_at, expires_at, revoked_at, last_used_at",
    )
    .bind(&params.token_id)
    .bind(&params.token_hash)
    .bind(&params.token_hint)
    .bind(&params.member_id)
    .bind(&params.role)
    .bind(&roles_json)
    .bind(&params.label)
    .bind(&params.created_by)
    .bind(params.created_at)
    .bind(params.expires_at)
    .fetch_one(&mut *conn)
    .await?;
    decode_pat_row(&row, params.created_at)
}

pub(super) async fn list_member_tokens_for_member(
    repo: &PgRepositories,
    member_id: &str,
    now: f64,
) -> Result<Vec<MemberPatRecord>, DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    let rows = sqlx::query(
        "SELECT token_id, token_hint, label, member_id, role, roles, \
                created_at, expires_at, revoked_at, last_used_at \
         FROM member_tokens \
         WHERE LOWER(member_id) = LOWER($1) \
         ORDER BY created_at DESC, token_id",
    )
    .bind(member_id)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    rows.iter().map(|r| decode_pat_row(r, now)).collect()
}

pub(super) async fn list_member_tokens(
    repo: &PgRepositories,
    now: f64,
) -> Result<Vec<AdminMemberTokenRecord>, DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    let rows = sqlx::query(
        "SELECT token_id, token_hint, label, member_id, role, roles, \
                'draft-' || left(token_hash, 12) AS participant_worker_id, \
                created_at, expires_at, revoked_at, last_used_at \
         FROM member_tokens ORDER BY created_at DESC, token_id",
    )
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    rows.iter().map(|r| decode_token_row(r, now)).collect()
}

pub(super) async fn get_member_token(
    repo: &PgRepositories,
    token_id: &str,
    now: f64,
) -> Result<Option<AdminMemberTokenRecord>, DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    let row = sqlx::query(
        "SELECT token_id, token_hint, label, member_id, role, roles, \
                'draft-' || left(token_hash, 12) AS participant_worker_id, \
                created_at, expires_at, revoked_at, last_used_at \
         FROM member_tokens WHERE token_id = $1",
    )
    .bind(token_id)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    row.as_ref().map(|r| decode_token_row(r, now)).transpose()
}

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
    // Invalidate delegated credentials and release only their current exploration epoch.
    sqlx::query(
        "UPDATE exploration_grants SET handoff_until = LEAST(handoff_until, $1)
             WHERE parent_credential = (SELECT token_hash FROM member_tokens WHERE token_id = $2)",
    )
    .bind(now)
    .bind(token_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "WITH released AS (
            UPDATE explorations w
            SET status = CASE WHEN EXISTS (
                SELECT 1 FROM exploration_events e
                WHERE e.work_id = w.work_id AND e.kind = 'candidate'
                  AND e.event_id = (SELECT MAX(v.event_id) FROM exploration_events v
                                    WHERE v.work_id = w.work_id AND v.kind = 'candidate')
                  AND NOT EXISTS (
                      SELECT 1 FROM exploration_events r
                      WHERE r.work_id = w.work_id AND r.source_event = e.event_id
                        AND r.kind IN ('candidate_returned','candidate_rejected','adopted'))
                  AND NOT EXISTS (
                      SELECT 1 FROM pm_json_each(e.candidate,'$.ancestor_versions') frozen
                      LEFT JOIN nodes actual ON actual.node_id = frozen.key
                      WHERE actual.version::text IS DISTINCT FROM frozen.value
                         OR actual.status IN ('VERIFIED','PRUNED'))
                  AND NOT EXISTS (
                      SELECT 1 FROM nodes child
                      WHERE child.parent_node_id = pm_json_text(e.candidate,'$.target_node_id')
                        AND child.status != 'PRUNED'
                        AND child.node_id NOT IN (
                            SELECT value FROM pm_json_each(e.candidate,'$.keep_children')
                            WHERE value IS NOT NULL))
            ) THEN 'CANDIDATE' ELSE 'OPEN' END
            FROM exploration_grants g JOIN member_tokens m ON m.token_hash = g.parent_credential
            WHERE m.token_id = $2 AND w.work_id = g.work_id AND w.epoch = g.epoch
              AND w.status = 'LEASED'
            RETURNING w.work_id, w.epoch
        )
        INSERT INTO exploration_events(work_id, operator, agent, epoch, kind, content, created_at)
        SELECT work_id, 'host', 'host', epoch, 'revoked', 'Parent membership credential revoked', $1
        FROM released",
    )
    .bind(now)
    .bind(token_id)
    .execute(&mut *tx)
    .await?;
    let cleared_agents: Vec<String> = sqlx::query_scalar(
        "WITH locked AS MATERIALIZED (
             SELECT member_id, slot, agent_id FROM prover_instances
             WHERE member_id = $1 AND issuer_hash = $2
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
             UPDATE nodes SET status = 'OPEN', claimed_by = NULL, lease_expires_at = NULL,
                              initial_activity_deadline_at = NULL, session_deadline_at = NULL,
                              max_verify_attempts = NULL, token_budget = NULL, verify_attempts_used = 0
             WHERE node_id IN (SELECT node_id FROM locked)
             RETURNING node_id",
        )
        .bind(&record.member_id)
        .fetch_all(&mut *tx)
        .await?
    } else if !cleared_agents.is_empty() {
        sqlx::query_scalar(
            "WITH locked AS MATERIALIZED (
                 SELECT node_id FROM nodes
                 WHERE status = 'LEASED' AND claimed_by = ANY($1)
                 ORDER BY node_id ASC FOR UPDATE
             )
             UPDATE nodes SET status = 'OPEN', claimed_by = NULL, lease_expires_at = NULL,
                              initial_activity_deadline_at = NULL, session_deadline_at = NULL,
                              max_verify_attempts = NULL, token_budget = NULL, verify_attempts_used = 0
             WHERE node_id IN (SELECT node_id FROM locked)
             RETURNING node_id",
        )
        .bind(&cleared_agents)
        .fetch_all(&mut *tx)
        .await?
    } else {
        Vec::new()
    };
    crate::summary_changes::touch_node_summary_changes(&mut tx, &released_node_ids).await?;
    let sessions_revoked: u64 = if release_member_wide {
        sqlx::query(
            "WITH locked AS MATERIALIZED (
                 SELECT session_id FROM contribution_sessions
                 WHERE outcome = 'ACTIVE' AND member_key = $2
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
                 SELECT session_id FROM contribution_sessions
                 WHERE outcome = 'ACTIVE' AND member_key = $2 AND agent_id = ANY($3)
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

pub(super) async fn set_member_token_trusted(
    repo: &PgRepositories,
    token_id: &str,
    trusted: bool,
    now: f64,
) -> Result<AdminMemberTokenRecord, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    // Unlocked discovery so locks follow canonical order (`BLIND-J5-07`):
    // (1) github_members -> (2) pm_member_pat -> (3) member_tokens.
    let resolved_member: Option<String> =
        sqlx::query_scalar("SELECT member_id FROM member_tokens WHERE token_id = $1")
            .bind(token_id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(resolved_member) = resolved_member else {
        return Err(DataError::NotFound(token_id.to_string()));
    };
    let locked_member_row = if trusted {
        sqlx::query(
            "SELECT github_id, roles FROM github_members \
             WHERE LOWER(member_id) = LOWER($1) \
             ORDER BY github_id ASC FOR UPDATE",
        )
        .bind(&resolved_member)
        .fetch_optional(&mut *tx)
        .await?
    } else {
        None
    };
    lock_member_pat(&mut tx, &resolved_member).await?;
    let existing = sqlx::query(
        "SELECT token_id, token_hint, label, member_id, role, roles, \
                'draft-' || left(token_hash, 12) AS participant_worker_id, \
                created_at, expires_at, revoked_at, last_used_at \
         FROM member_tokens WHERE token_id = $1 FOR UPDATE",
    )
    .bind(token_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(existing) = existing else {
        return Err(DataError::NotFound(token_id.to_string()));
    };
    let current = decode_token_row(&existing, now)?;
    if !current.active {
        return Err(DataError::Conflict(
            "cannot change trust of an inactive token".into(),
        ));
    }
    if !current.roles.iter().any(|r| is_verifier_role(r)) {
        return Err(DataError::Conflict(
            "token does not include a verifier role".into(),
        ));
    }
    let target = if trusted {
        "trusted_verifier"
    } else {
        "draft_verifier"
    };
    let mapped: Vec<String> = current
        .roles
        .iter()
        .map(|r| {
            if is_verifier_role(r) {
                target.to_string()
            } else {
                r.clone()
            }
        })
        .collect();
    let (new_role, updated_roles) =
        validate_member_roles(&mapped, None).map_err(|e| DataError::Conflict(e.to_string()))?;
    let roles_json = serde_json::to_string(&updated_roles)
        .map_err(|e| DataError::Query(format!("serialize roles: {e}")))?;
    let row = sqlx::query(
        "UPDATE member_tokens SET role = $1, roles = $2 \
         WHERE token_id = $3 \
         RETURNING token_id, token_hint, label, member_id, role, roles, \
                   'draft-' || left(token_hash, 12) AS participant_worker_id, \
                   created_at, expires_at, revoked_at, last_used_at",
    )
    .bind(&new_role)
    .bind(&roles_json)
    .bind(token_id)
    .fetch_one(&mut *tx)
    .await?;
    if let Some(member_row) = locked_member_row {
        // Keep github_members.roles aligned so #1050 token/member role intersection
        // grants trusted_verifier instead of rejecting the promoted PAT with 401.
        let github_id: i64 = member_row.try_get("github_id")?;
        let raw_member_roles: String = member_row.try_get("roles")?;
        let member_roles: Vec<String> = serde_json::from_str(&raw_member_roles)
            .map_err(|e| DataError::Decode(format!("github_members.roles: {e}")))?;
        let member_role_set: std::collections::BTreeSet<String> =
            member_roles.iter().cloned().collect();
        if !member_roles.is_empty()
            && !pm_domain::member_allows_role(&member_role_set, "trusted_verifier")
        {
            let mut next_member_roles = member_roles;
            // Trusted membership includes draft access. Keeping both roles
            // would violate validate_member_roles and roll back the PAT update.
            next_member_roles.retain(|role| !is_verifier_role(role));
            next_member_roles.push("trusted_verifier".to_string());
            let (_, normalized) = validate_member_roles(&next_member_roles, None)
                .map_err(|e| DataError::Conflict(e.to_string()))?;
            let member_roles_json = serde_json::to_string(&normalized)
                .map_err(|e| DataError::Query(format!("serialize member roles: {e}")))?;
            sqlx::query("UPDATE github_members SET roles = $1 WHERE github_id = $2")
                .bind(&member_roles_json)
                .bind(github_id)
                .execute(&mut *tx)
                .await?;
        }
    }
    let record = decode_token_row(&row, now)?;
    tx.commit().await?;
    Ok(record)
}

/// 3-phase batched quarantine demotion following the canonical lock order
/// `(1) github_members (ORDER BY LOWER(member_id), github_id) -> (2) pm_member_pat ->
///  (3) member_tokens (ORDER BY token_id ASC)` (`T07 C-046`, `X02 SEAM-02`, `DEC-03` Option A).
///
/// Demotes ALL active `trusted_verifier` PATs AND `github_members.roles` for
/// every affected member (no multi-PAT `still_has_trusted` bypass).
pub(super) async fn demote_tokens_for_quarantined_worker(
    repo: &PgRepositories,
    worker_id: &str,
    member_id_hint: Option<&str>,
    now: f64,
) -> Result<usize, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;

    // Unlocked discovery: union owners of all PATs matching `worker_id`
    // (including already-revoked/expired PATs so revoking PAT-1 cannot shield
    // PAT-2) with the optional `member_id_hint` supplied by `pm-verifier-server`.
    let matched_lower: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT LOWER(member_id) FROM member_tokens \
         WHERE 'draft-' || left(token_hash, 12) = $1",
    )
    .bind(worker_id)
    .fetch_all(&mut *tx)
    .await?;

    let mut affected_lower = std::collections::BTreeSet::new();
    for m in matched_lower {
        if !m.is_empty() {
            affected_lower.insert(m);
        }
    }
    if let Some(hint) = member_id_hint.map(str::trim).filter(|s| !s.is_empty()) {
        affected_lower.insert(hint.to_ascii_lowercase());
    }
    if affected_lower.is_empty() {
        tx.commit().await?;
        return Ok(0);
    }
    let affected_vec: Vec<String> = affected_lower.iter().cloned().collect();

    // Phase 1: lock ALL affected `github_members` rows in canonical order.
    let member_rows = sqlx::query(
        "SELECT github_id, member_id, roles \
         FROM github_members \
         WHERE LOWER(member_id) = ANY($1) \
         ORDER BY LOWER(member_id) ASC, github_id ASC \
         FOR UPDATE",
    )
    .bind(&affected_vec)
    .fetch_all(&mut *tx)
    .await?;

    // Phase 2: acquire schema-scoped `pm_member_pat` locks in sorted order.
    for member_lower in &affected_lower {
        lock_member_pat(&mut tx, member_lower).await?;
    }

    // Phase 3: lock ALL `member_tokens` rows of affected members in `token_id ASC`
    // order and demote EVERY active `trusted_verifier` PAT to `draft_verifier`.
    let token_rows = sqlx::query(
        "SELECT token_id, token_hint, label, member_id, role, roles, \
                'draft-' || left(token_hash, 12) AS participant_worker_id, \
                created_at, expires_at, revoked_at, last_used_at \
         FROM member_tokens \
         WHERE LOWER(member_id) = ANY($1) \
         ORDER BY token_id ASC \
         FOR UPDATE",
    )
    .bind(&affected_vec)
    .fetch_all(&mut *tx)
    .await?;

    let mut demoted = 0usize;
    for row in &token_rows {
        let current = decode_token_row(row, now)?;
        if !current.active || !current.roles.iter().any(|r| r == "trusted_verifier") {
            continue;
        }
        let Some(token_id) = current.token_id.as_deref() else {
            continue;
        };
        let mapped: Vec<String> = current
            .roles
            .iter()
            .map(|r| {
                if is_verifier_role(r) {
                    "draft_verifier".to_string()
                } else {
                    r.clone()
                }
            })
            .collect();
        let (new_role, updated_roles) =
            validate_member_roles(&mapped, None).map_err(|e| DataError::Conflict(e.to_string()))?;
        let roles_json = serde_json::to_string(&updated_roles)
            .map_err(|e| DataError::Query(format!("serialize roles: {e}")))?;
        sqlx::query("UPDATE member_tokens SET role = $1, roles = $2 WHERE token_id = $3")
            .bind(&new_role)
            .bind(&roles_json)
            .bind(token_id)
            .execute(&mut *tx)
            .await?;
        demoted += 1;
    }

    // Unconditionally demote `github_members.roles` (`trusted_verifier` ->
    // `draft_verifier`) for every locked member row so a quarantined member
    // cannot self-mint a fresh `trusted_verifier` PAT.
    for member_row in &member_rows {
        let github_id: i64 = member_row.try_get("github_id")?;
        let member_id: String = member_row.try_get("member_id")?;
        let raw_member_roles: String = member_row.try_get("roles")?;
        let member_roles: Vec<String> = serde_json::from_str(&raw_member_roles)
            .map_err(|e| DataError::Decode(format!("github_members.roles: {e}")))?;
        if member_roles.iter().any(|role| role == "admin") {
            tracing::error!(
                target: "proofmesh.verifier",
                github_id,
                member_id = %member_id,
                "quarantined member holds implicit trusted_verifier via admin role; manual review required; relies on verifier QuarantineStore member_id block"
            );
        }
        if !member_roles.is_empty() && member_roles.iter().any(|role| role == "trusted_verifier") {
            let mut next_roles = member_roles;
            next_roles.retain(|role| !is_verifier_role(role));
            next_roles.push("draft_verifier".to_string());
            let (_, normalized) = validate_member_roles(&next_roles, None)
                .map_err(|e| DataError::Conflict(e.to_string()))?;
            let member_roles_json = serde_json::to_string(&normalized)
                .map_err(|e| DataError::Query(format!("serialize member roles: {e}")))?;
            sqlx::query("UPDATE github_members SET roles = $1 WHERE github_id = $2")
                .bind(&member_roles_json)
                .bind(github_id)
                .execute(&mut *tx)
                .await?;
        }
    }

    tx.commit().await?;
    Ok(demoted)
}
