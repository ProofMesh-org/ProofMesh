use super::*;

pub(super) async fn create_invite(
    repo: &PgRepositories,
    params: &InsertInviteParams,
) -> Result<InviteRecord, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    let roles_json = serde_json::to_string(&params.roles)
        .map_err(|e| DataError::Query(format!("serialize roles: {e}")))?;
    let row = sqlx::query(
            "INSERT INTO invite_codes \
             (invite_id, code_hash, code_hint, role, roles, max_uses, expires_at, created_by, created_at, note) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
             RETURNING invite_id, code_hint, role, roles, max_uses, uses_count, expires_at, \
                       created_by, created_at, revoked_at, note",
        )
        .bind(&params.invite_id)
        .bind(&params.code_hash)
        .bind(&params.code_hint)
        .bind(&params.role)
        .bind(&roles_json)
        .bind(params.max_uses)
        .bind(params.expires_at)
        .bind(&params.created_by)
        .bind(params.created_at)
        .bind(&params.note)
        .fetch_one(&mut *tx)
        .await?;
    let record = decode_invite_row(&row, params.created_at)?;
    tx.commit().await?;
    Ok(record)
}
pub(super) async fn list_invites(
    repo: &PgRepositories,
    now: f64,
) -> Result<Vec<InviteRecord>, DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    let rows = sqlx::query(
        "SELECT invite_id, code_hint, role, roles, max_uses, uses_count, expires_at, \
                    created_by, created_at, revoked_at, note \
             FROM invite_codes ORDER BY created_at DESC, invite_id",
    )
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    rows.iter().map(|r| decode_invite_row(r, now)).collect()
}
pub(super) async fn revoke_invite(
    repo: &PgRepositories,
    invite_id: &str,
    now: f64,
) -> Result<InviteRecord, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    let row = sqlx::query(
        "UPDATE invite_codes SET revoked_at = COALESCE(revoked_at, $1) \
             WHERE invite_id = $2 \
             RETURNING invite_id, code_hint, role, roles, max_uses, uses_count, expires_at, \
                       created_by, created_at, revoked_at, note",
    )
    .bind(now)
    .bind(invite_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Err(DataError::NotFound(invite_id.to_string()));
    };
    let record = decode_invite_row(&row, now)?;
    tx.commit().await?;
    Ok(record)
}
pub(super) async fn join_github(
    repo: &PgRepositories,
    params: &GitHubJoinParams,
    reserved_members: &[String],
) -> Result<GitHubMembership, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    let session: Option<(i64, String)> = sqlx::query_as(
            "SELECT github_id,login FROM github_sessions WHERE session_hash=$1 AND expires_at>$2 FOR SHARE",
        )
        .bind(&params.session_hash)
        .bind(params.now)
        .fetch_optional(&mut *tx)
        .await?;
    let (uid, login) = session.ok_or(DataError::InvalidGitHubSession)?;
    // Two browser/device sessions can join simultaneously before a member row exists.
    lock_github_uid(&mut tx, uid).await?;
    let existing: Option<(String, String)> =
        sqlx::query_as("SELECT member_id,roles FROM github_members WHERE github_id=$1 FOR UPDATE")
            .bind(uid)
            .fetch_optional(&mut *tx)
            .await?;
    let member = &params.member_id;
    let current = if let Some((bound, raw)) = &existing {
        let roles = decode_roles_json(raw)?;
        if roles.is_empty() {
            return Err(DataError::NotFound("team membership was removed".into()));
        }
        if params.bind_only || bound != member {
            return Err(DataError::Conflict("GitHub account already bound".into()));
        }
        roles
    } else {
        if params.bind_only {
            sqlx::query("DELETE FROM github_requests WHERE github_id=$1")
                .bind(uid)
                .execute(&mut *tx)
                .await?;
        } else if sqlx::query("SELECT 1 FROM github_requests WHERE github_id=$1")
            .bind(uid)
            .fetch_optional(&mut *tx)
            .await?
            .is_some()
        {
            return Err(DataError::Conflict("pending legacy binding".into()));
        }
        // #515: first-time members start from the low-tier default grants;
        // bind_only joins derive their roles from the invitation and never
        // seed defaults.
        if params.bind_only {
            Vec::new()
        } else {
            DEFAULT_NEW_MEMBER_GRANTS
                .iter()
                .map(|role| role.to_string())
                .collect()
        }
    };
    let roles = if params.bind_only {
        let (role, raw): (String, String) = sqlx::query_as(
            "UPDATE invite_codes SET uses_count=uses_count+1 WHERE code_hash=$1
                 AND revoked_at IS NULL AND (expires_at IS NULL OR expires_at>$2)
                 AND uses_count<max_uses RETURNING role,roles",
        )
        .bind(&params.code_hash)
        .bind(params.now)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| DataError::NotFound("invalid, expired, or exhausted invite code".into()))?;
        binding_roles(&role, &decode_roles_json(&raw)?, &params.roles)?
    } else {
        extend_member_roles(&current, &params.roles)
    };
    // #515: a new member must always reach the INSERT below even when the
    // default grants already cover the requested roles; only an existing
    // member whose roles are unchanged short-circuits (idempotent re-login).
    if existing.is_some() && roles.iter().all(|r| current.contains(r)) {
        return Ok(GitHubMembership {
            member_id: member.clone(),
            roles,
        });
    }
    let adding_planner =
        roles.iter().any(|r| r == "planner") && !current.iter().any(|r| r == "planner");
    // Closed registration stays invite-only for first-time members too:
    // PROOFMESH_OPEN_REGISTRATION=0 is the private-Host opt-out, and the
    // automatic low-tier grant only bypasses the code on open-registration
    // Hosts. Planner keeps its invite gate for everyone.
    if !params.bind_only && (adding_planner || !params.open_registration) {
        let denied = || DataError::NotFound("valid invitation required for requested roles".into());
        let code = params.code_hash.as_ref().ok_or_else(denied)?;
        // Keep the same lock order as legacy redemption: invitation, then member name.
        let used = sqlx::query(
            "UPDATE invite_codes SET uses_count=uses_count+1 WHERE code_hash=$1
                 AND revoked_at IS NULL AND (expires_at IS NULL OR expires_at>$2)
                 AND uses_count<max_uses AND roles::jsonb=jsonb_build_array(role)
                 AND (role='planner' OR (role='prover' AND NOT $3))",
        )
        .bind(code)
        .bind(params.now)
        .bind(adding_planner)
        .execute(&mut *tx)
        .await?;
        if used.rows_affected() != 1 {
            return Err(denied());
        }
    }
    let encoded = json!(roles).to_string();
    let action = if existing.is_some() {
        sqlx::query("UPDATE github_members SET roles=$1 WHERE github_id=$2")
            .bind(encoded)
            .bind(uid)
            .execute(&mut *tx)
            .await?;
        if adding_planner {
            "grant_planner"
        } else {
            "add_roles"
        }
    } else {
        check_new_member(&mut tx, member, reserved_members).await?;
        let inserted = sqlx::query(
            "INSERT INTO github_members(github_id,login,member_id,roles,joined_at)
                 VALUES ($1,$2,$3,$4,$5) ON CONFLICT DO NOTHING",
        )
        .bind(uid)
        .bind(login)
        .bind(member)
        .bind(encoded)
        .bind(params.now)
        .execute(&mut *tx)
        .await?;
        if inserted.rows_affected() != 1 {
            return Err(DataError::Conflict(
                "member_id is already registered".into(),
            ));
        }
        "bind"
    };
    sqlx::query(
        "INSERT INTO github_audit(actor,action,github_id,member_id,at) VALUES($1,$2,$3,$4,$5)",
    )
    .bind(uid.to_string())
    .bind(action)
    .bind(uid)
    .bind(member)
    .bind(params.now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(GitHubMembership {
        member_id: member.clone(),
        roles,
    })
}
pub(super) async fn redeem_invite(
    repo: &PgRepositories,
    params: &RedeemInviteDbParams,
) -> Result<RedeemInviteDbResult, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    let legacy_enforced =
        sqlx::query("SELECT 1 FROM github_policy WHERE legacy_deadline IS NOT NULL LIMIT 1")
            .fetch_optional(&mut *tx)
            .await?
            .is_some();
    if legacy_enforced {
        return Err(DataError::Conflict(
            "use GitHub login to redeem this invitation".into(),
        ));
    }
    let invite_row = sqlx::query(
        "SELECT invite_id, role, roles, created_by FROM invite_codes \
             WHERE code_hash = $1 AND revoked_at IS NULL \
               AND (expires_at IS NULL OR expires_at > $2) AND uses_count < max_uses \
             FOR UPDATE",
    )
    .bind(&params.code_hash)
    .bind(params.now)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(invite_row) = invite_row else {
        return Err(DataError::NotFound(
            "invalid, expired, or exhausted invite code".into(),
        ));
    };
    let invite_id: String = invite_row.try_get("invite_id")?;
    let invite_role: String = invite_row.try_get("role")?;
    let invite_roles_raw: String = invite_row.try_get("roles")?;
    let invite_roles = decode_roles_json(&invite_roles_raw)?;
    let created_by: Option<String> = invite_row.try_get("created_by")?;

    if !matches!(invite_role.as_str(), "prover" | "planner")
        || invite_roles != vec![invite_role.clone()]
    {
        return Err(DataError::Conflict(
            "invite role is no longer available".into(),
        ));
    }
    let (issued_role, issued_roles) =
        resolve_redeemed_roles(&invite_role, params.requested_roles.as_deref())
            .map_err(|e| DataError::Conflict(e.to_string()))?;

    check_new_member(&mut tx, &params.member_id, &params.reserved_members).await?;

    let updated = sqlx::query(
        "UPDATE invite_codes SET uses_count = uses_count + 1 \
             WHERE invite_id = $1 AND uses_count < max_uses",
    )
    .bind(&invite_id)
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() == 0 {
        return Err(DataError::NotFound(
            "invalid, expired, or exhausted invite code".into(),
        ));
    }

    let issued_roles_json = serde_json::to_string(&issued_roles)
        .map_err(|e| DataError::Query(format!("serialize roles: {e}")))?;
    sqlx::query(
            "INSERT INTO member_tokens \
             (token_id, token_hash, token_hint, member_id, role, roles, invite_id, created_by, created_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
        )
        .bind(&params.token_id)
        .bind(&params.token_hash)
        .bind(&params.token_hint)
        .bind(&params.member_id)
        .bind(&issued_role)
        .bind(&issued_roles_json)
        .bind(&invite_id)
        .bind(&created_by)
        .bind(params.now)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(RedeemInviteDbResult {
        token_id: params.token_id.clone(),
        token_hint: params.token_hint.clone(),
        member_id: params.member_id.clone(),
        role: issued_role,
        roles: issued_roles,
        invite_id,
    })
}
pub(super) async fn list_member_tokens(
    repo: &PgRepositories,
    now: f64,
) -> Result<Vec<AdminMemberTokenRecord>, DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    let rows = sqlx::query(
        "SELECT token_id, token_hint, member_id, role, roles, invite_id, \
                    created_at, revoked_at, last_used_at \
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
        "SELECT token_id, token_hint, member_id, role, roles, invite_id, \
                    created_at, revoked_at, last_used_at \
             FROM member_tokens WHERE token_id = $1",
    )
    .bind(token_id)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    row.as_ref().map(|r| decode_token_row(r, now)).transpose()
}
pub(super) async fn revoke_member_token(
    repo: &PgRepositories,
    token_id: &str,
    now: f64,
) -> Result<AdminMemberTokenRecord, DataError> {
    let started = Instant::now();
    let mut tx = repo.pool.begin_read_write().await?;
    let row = sqlx::query(
        "UPDATE member_tokens SET revoked_at = COALESCE(revoked_at, $1) \
             WHERE token_id = $2 \
             RETURNING token_id, token_hint, member_id, role, roles, invite_id, \
                       created_at, revoked_at, last_used_at",
    )
    .bind(now)
    .bind(token_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Err(DataError::NotFound(token_id.to_string()));
    };
    let record = decode_token_row(&row, now)?;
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
    let cleared = sqlx::query(
        "WITH locked AS MATERIALIZED (
             SELECT member_id, slot FROM prover_instances
             WHERE member_id = $1
             ORDER BY slot ASC FOR UPDATE
         )
         UPDATE prover_instances p SET session_hash = NULL, issuer_hash = NULL
         FROM locked
         WHERE p.member_id = locked.member_id AND p.slot = locked.slot",
    )
    .bind(&record.member_id)
    .execute(&mut *tx)
    .await?;
    let released_node_ids: Vec<String> = sqlx::query_scalar(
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
    .await?;
    crate::summary_changes::touch_node_summary_changes(&mut tx, &released_node_ids).await?;
    let sessions = sqlx::query(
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
    .await?;
    tx.commit().await?;
    if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
        let ev = CheckpointEvent::new("data", "account_auth", "account.prover_or_revoke.done")
            .outcome(CheckpointOutcome::Ok)
            .elapsed_ms(started.elapsed().as_secs_f64() * 1000.0)
            .member_id(Some(record.member_id.as_str()))
            .detail_kv("sessions_revoked", json!(sessions.rows_affected()))
            .detail_kv("nodes_released", json!(released_node_ids.len() as u64))
            .detail_kv("action", json!("revoke_member_token"))
            .detail_kv("token_id", json!(token_id))
            .detail_kv("prover_instances_cleared", json!(cleared.rows_affected()));
        tracing::info!(
            target: CHECKPOINT_TARGET,
            checkpoint_json = %ev.to_json_line()
        );
    }
    Ok(record)
}
pub(super) async fn set_member_token_trusted(
    repo: &PgRepositories,
    token_id: &str,
    trusted: bool,
    now: f64,
) -> Result<AdminMemberTokenRecord, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    let existing = sqlx::query(
        "SELECT token_id, token_hint, member_id, role, roles, invite_id, \
                    created_at, revoked_at, last_used_at \
             FROM member_tokens WHERE token_id = $1 FOR UPDATE",
    )
    .bind(token_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(existing) = existing else {
        return Err(DataError::NotFound(token_id.to_string()));
    };
    let current = decode_token_row(&existing, now)?;
    if current.revoked_at.is_some() {
        return Err(DataError::Conflict(
            "cannot change trust of a revoked token".into(),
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
             RETURNING token_id, token_hint, member_id, role, roles, invite_id, \
                       created_at, revoked_at, last_used_at",
    )
    .bind(&new_role)
    .bind(&roles_json)
    .bind(token_id)
    .fetch_one(&mut *tx)
    .await?;
    let record = decode_token_row(&row, now)?;
    let trusted_flag = if trusted { 1_i32 } else { 0_i32 };
    sqlx::query("UPDATE verifier_workers SET trusted = $1 WHERE member_id = $2")
        .bind(trusted_flag)
        .bind(&record.member_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(record)
}
