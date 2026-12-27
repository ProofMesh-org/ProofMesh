use super::*;

pub(crate) async fn member_removed(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    member_id: &str,
) -> Result<bool, DataError> {
    let roles_json: Option<String> = sqlx::query_scalar(
        "SELECT roles FROM github_members WHERE LOWER(member_id) = LOWER($1) FOR SHARE",
    )
    .bind(member_id)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(raw) = roles_json else {
        return Ok(false);
    };
    let parsed: Vec<String> =
        serde_json::from_str(&raw).map_err(|e| DataError::Decode(e.to_string()))?;
    Ok(parsed.is_empty())
}

pub(super) async fn github_activity(
    repo: &PgRepositories,
    member: &str,
    now: f64,
) -> Result<(serde_json::Value, Vec<serde_json::Value>), DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    let mut work = json!({});
    let predicates = [
        (
            "solved",
            "status='VERIFIED' AND (contributor=$1 OR starts_with(contributor,$1 || ':'))",
        ),
        (
            "active",
            "status='LEASED' AND lease_expires_at>$2 AND (claimed_by=$1 OR starts_with(claimed_by,$1 || ':'))",
        ),
    ];
    for (key, predicate) in predicates {
        let sql = format!(
            "SELECT task_id,node_id,count(*) OVER() FROM nodes
                WHERE {predicate} ORDER BY task_id,node_id LIMIT 20"
        );
        let mut query = sqlx::query_as::<_, (String, String, i64)>(&sql).bind(member);
        if key == "active" {
            query = query.bind(now);
        }
        let rows = query.fetch_all(&mut *tx).await?;
        let nodes = rows
            .iter()
            .map(|(task, node, _)| json!({"task_id":task,"node_id":node}))
            .collect::<Vec<_>>();
        work[key] = json!({"total":rows.first().map_or(0,|r|r.2),"nodes":nodes});
    }
    // Built-in verifier worker tables were retired in migration 0026 (#985 / #1018).
    let workers = vec![];
    tx.commit().await?;
    Ok((work, workers))
}

pub(super) async fn member_internal_credits(
    repo: &PgRepositories,
    member: &str,
) -> Result<Option<serde_json::Value>, DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    let row: Option<(f64, f64, i64)> = sqlx::query_as(
        "WITH totals AS (
             SELECT LOWER(member_id) AS member_key,
                    SUM(points) AS score
             FROM internal_score_events
             GROUP BY LOWER(member_id)
         ),
         ranked AS (
             SELECT member_key,
                    score,
                    SUM(GREATEST(score, 0.0)) OVER () AS positive_total,
                    DENSE_RANK() OVER (ORDER BY score DESC) AS rank
             FROM totals
         )
         SELECT score,
                CASE WHEN positive_total > 0.0 AND score > 0.0
                     THEN (score * 100.0) / positive_total
                     ELSE 0.0
                END AS share_pct,
                rank
         FROM ranked
         WHERE member_key = LOWER($1)",
    )
    .bind(member)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(row.map(|(score, share_pct, rank)| {
        json!({
            "internal": {
                "score": score,
                "share_pct": share_pct,
                "rank": rank,
            }
        })
    }))
}

pub(super) async fn manage_github(
    repo: &PgRepositories,
    action: GitHubManagement,
    now: f64,
) -> Result<serde_json::Value, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    match action {
        GitHubManagement::List => {}
        GitHubManagement::Search { query, offset, uid } => {
            // Literal substrings, including the displayed @login and #id forms.
            // Count admins across the entire team, independent of this page.
            let page = sqlx::query_scalar(
                "WITH matches AS (
                     SELECT github_id, login, member_id, roles, joined_at
                     FROM github_members
                     WHERE ($3::bigint IS NULL OR github_id = $3)
                       AND ($1 = '' OR strpos(lower(member_id), lower($1)) > 0
                           OR strpos('@' || lower(login), lower($1)) > 0
                           OR strpos('#' || github_id::text, $1) > 0)
                 )
                 SELECT jsonb_build_object(
                     'members', ARRAY(SELECT to_jsonb(m) FROM (
                         SELECT * FROM matches ORDER BY github_id LIMIT 20 OFFSET $2
                     ) m),
                     'total', (SELECT count(*) FROM matches),
                     'admin_count', (SELECT count(*) FROM github_members WHERE roles::jsonb ? 'admin')
                 )",
            )
            .bind(query)
            .bind(offset)
            .bind(uid)
            .fetch_one(&mut *tx)
            .await?;
            tx.commit().await?;
            return Ok(page);
        }
        GitHubManagement::Membership {
            uid,
            roles,
            expected_roles,
        } => {
            let removed = roles.as_deref().is_none_or(<[_]>::is_empty);
            // Canonical lock order (`SEAM-02`, `BLIND-J5-07`):
            // pm_github_members_admin -> github_members -> pm_member_pat ->
            // member_tokens (ORDER BY token_id ASC) -> prover_instances -> nodes -> contribution_sessions.
            sqlx::query(
                "SELECT pg_advisory_xact_lock(
                     hashtext('pm_github_members_admin'),
                     hashtext(current_schema())
                 )",
            )
            .execute(&mut *tx)
            .await?;
            let (member, current_roles_json): (String, String) = sqlx::query_as(
                "SELECT member_id, roles FROM github_members WHERE github_id = $1 FOR UPDATE",
            )
            .bind(uid)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| DataError::NotFound("not found".into()))?;
            let mut current_roles: Vec<String> = decode_roles_json(&current_roles_json)?
                .into_iter()
                .map(|r| pm_domain::normalize_role_token(&r).to_string())
                .collect();
            current_roles.sort();
            current_roles.dedup();
            if let Some(mut expected) = expected_roles {
                for r in &mut expected {
                    *r = pm_domain::normalize_role_token(r).to_string();
                }
                expected.sort();
                expected.dedup();
                if current_roles != expected {
                    return Err(DataError::Conflict(
                        "github member roles changed concurrently; reload and retry".into(),
                    ));
                }
            }
            // Protect the last active GitHub admin from removal or demotion so OAuth web
            // operators cannot lock themselves out of /admin (static Host env tokens stay
            // independent break-glass credentials outside github_members).
            let was_admin = current_roles.iter().any(|r| r == "admin");
            let will_be_admin = roles
                .as_deref()
                .is_some_and(|rs| rs.iter().any(|r| r == "admin"));
            if was_admin && !will_be_admin {
                let other_admins: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM github_members
                     WHERE github_id <> $1
                       AND EXISTS (
                           SELECT 1 FROM jsonb_array_elements_text(
                               CASE WHEN jsonb_typeof(pm_json_extract_jsonb(roles, '$')) = 'array'
                                    THEN pm_json_extract_jsonb(roles, '$')
                                    ELSE '[]'::jsonb
                               END
                           ) AS r WHERE r = 'admin'
                       )",
                )
                .bind(uid)
                .fetch_one(&mut *tx)
                .await?;
                if other_admins == 0 {
                    return Err(DataError::Conflict(
                        "cannot remove or demote the last active admin".into(),
                    ));
                }
            }
            sqlx::query("UPDATE github_members SET roles=$1 WHERE github_id=$2")
                .bind(json!(roles.as_deref().unwrap_or_default()).to_string())
                .bind(uid)
                .execute(&mut *tx)
                .await?;
            // Invalidate sessions strictly AFTER CAS and last-admin validation so
            // a 409 Conflict never revokes an active session (`SEAM-02`).
            if removed {
                sqlx::query("DELETE FROM github_sessions WHERE github_id=$1")
                    .bind(uid)
                    .execute(&mut *tx)
                    .await?;
            }
            lock_member_pat(&mut tx, &member).await?;
            if removed {
                sqlx::query(
                    "WITH locked AS MATERIALIZED (
                         SELECT token_id FROM member_tokens
                         WHERE LOWER(member_id) = LOWER($2) AND revoked_at IS NULL
                         ORDER BY token_id ASC FOR UPDATE
                     )
                     UPDATE member_tokens SET revoked_at = COALESCE(revoked_at, $1)
                     WHERE token_id IN (SELECT token_id FROM locked)",
                )
                .bind(now)
                .bind(&member)
                .execute(&mut *tx)
                .await?;
            } else {
                // Revoke any active PAT carrying roles no longer authorized after a role downgrade (#1050).
                let allowed_set =
                    pm_domain::normalize_role_set(roles.as_deref().unwrap_or_default());
                let active_pats: Vec<(String, String)> = sqlx::query_as(
                    "SELECT token_id, roles FROM member_tokens
                     WHERE LOWER(member_id) = LOWER($1) AND revoked_at IS NULL
                     ORDER BY token_id ASC FOR UPDATE",
                )
                .bind(&member)
                .fetch_all(&mut *tx)
                .await?;
                let mut to_revoke = Vec::new();
                for (token_id, roles_json) in active_pats {
                    let pat_roles = decode_roles_json(&roles_json)?;
                    if pat_roles.is_empty()
                        || !pat_roles
                            .iter()
                            .all(|r| pm_domain::member_allows_role(&allowed_set, r))
                    {
                        to_revoke.push(token_id);
                    }
                }
                if !to_revoke.is_empty() {
                    sqlx::query(
                        "UPDATE member_tokens SET revoked_at = COALESCE(revoked_at, $1)
                         WHERE token_id = ANY($2) AND revoked_at IS NULL",
                    )
                    .bind(now)
                    .bind(&to_revoke)
                    .execute(&mut *tx)
                    .await?;
                }
            }
            // Canonical lock order: prover_instances (member_id ASC, slot ASC) ->
            // nodes (node_id ASC) -> contribution_sessions (session_id ASC).
            let agents: Vec<String> = sqlx::query_scalar(
                "SELECT agent_id FROM prover_instances
                 WHERE LOWER(member_id) = LOWER($1)
                 ORDER BY member_id ASC, slot ASC FOR UPDATE",
            )
            .bind(&member)
            .fetch_all(&mut *tx)
            .await?;
            if !agents.is_empty() {
                sqlx::query(
                    "UPDATE prover_instances
                     SET session_hash = NULL, issuer_hash = NULL
                     WHERE agent_id = ANY($1)",
                )
                .bind(&agents)
                .execute(&mut *tx)
                .await?;
            }
            if removed {
                sqlx::query(
                    "WITH locked AS MATERIALIZED (
                         SELECT node_id FROM nodes
                         WHERE status = 'LEASED' AND (
                             claimed_by = $1
                             OR strpos(claimed_by, $1 || ':') = 1
                             OR claimed_by = ANY($2)
                         )
                         ORDER BY node_id ASC FOR UPDATE
                     )
                     UPDATE nodes SET status = 'OPEN', lease_released_at = LEAST(lease_expires_at, $3),
                                      claimed_by = NULL, lease_expires_at = NULL,
                                      initial_activity_deadline_at = NULL, session_deadline_at = NULL,
                                      max_verify_attempts = NULL, token_budget = NULL, verify_attempts_used = 0
                     WHERE node_id IN (SELECT node_id FROM locked)",
                )
                .bind(&member)
                .bind(&agents)
                .bind(now)
                .execute(&mut *tx)
                .await?;
                sqlx::query(
                    "WITH locked AS MATERIALIZED (
                         SELECT session_id FROM contribution_sessions
                         WHERE outcome = 'ACTIVE' AND (
                             member_key = $1 OR agent_id = ANY($2)
                         )
                         ORDER BY session_id ASC FOR UPDATE
                     )
                     UPDATE contribution_sessions
                     SET outcome = 'RELEASED', ended_at = $3,
                         active_seconds = GREATEST(0.0, last_activity_at - started_at)
                     WHERE session_id IN (SELECT session_id FROM locked)",
                )
                .bind(&member)
                .bind(&agents)
                .bind(now)
                .execute(&mut *tx)
                .await?;
            } else {
                release_agents_nodes_then_sessions(&mut tx, &agents, now).await?;
            }
        }
    }
    let view: serde_json::Value = sqlx::query_scalar(
        "SELECT jsonb_build_object(
             'member_search', true,
             'deadline', NULL,
             'members', ARRAY(SELECT to_jsonb(m) FROM (
                 SELECT github_id, login, member_id,
                        CASE WHEN jsonb_typeof(pm_json_extract_jsonb(roles, '$')) = 'array'
                             THEN pm_json_extract_jsonb(roles, '$')
                             ELSE '[]'::jsonb
                        END AS roles,
                        joined_at
                 FROM github_members ORDER BY github_id LIMIT 1000
             ) m),
             'requests', '[]'::jsonb,
             'audit', '[]'::jsonb,
             'legacy', '[]'::jsonb
         )",
    )
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(view)
}

pub(super) async fn create_github_flow(
    repo: &PgRepositories,
    state_hash: &str,
    verifier: &str,
    now: f64,
    expires_at: f64,
) -> Result<(), DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    sqlx::query("DELETE FROM github_flows WHERE expires_at <= $1")
        .bind(now)
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO github_flows(state_hash, verifier, expires_at) VALUES($1, $2, $3)")
        .bind(state_hash)
        .bind(verifier)
        .bind(expires_at)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

pub(super) async fn consume_github_flow(
    repo: &PgRepositories,
    state_hash: &str,
    now: f64,
) -> Result<Option<String>, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    let row = sqlx::query(
        "DELETE FROM github_flows WHERE state_hash = $1 AND expires_at > $2 \
             RETURNING verifier",
    )
    .bind(state_hash)
    .bind(now)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    row.map(|r| r.try_get("verifier").map_err(DataError::from))
        .transpose()
}

const MAX_PENDING_DEVICE_FLOWS: i64 = 1024;

pub(super) async fn create_github_device_flow(
    repo: &PgRepositories,
    handle_hash: &str,
    record: &PendingDeviceFlowRecord,
    now: f64,
) -> Result<(), DataError> {
    let roles_json = serde_json::to_string(&record.roles)
        .map_err(|e| DataError::Decode(format!("serialize device roles: {e}")))?;
    let poll_interval = i64::try_from(record.poll_interval)
        .map_err(|_| DataError::InvalidInput("invalid device poll_interval".into()))?;
    let mut tx = repo.pool.begin_read_write().await?;
    sqlx::query("DELETE FROM github_device_flows WHERE expires_at <= $1")
        .bind(now)
        .execute(&mut *tx)
        .await?;
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM github_device_flows")
        .fetch_one(&mut *tx)
        .await?;
    if count >= MAX_PENDING_DEVICE_FLOWS {
        return Err(DataError::Unavailable("too many pending devices".into()));
    }
    sqlx::query(
        "INSERT INTO github_device_flows(\
             handle_hash, device_code, roles_json, expires_at, next_poll_at, poll_interval\
         ) VALUES($1, $2, $3, $4, $5, $6)",
    )
    .bind(handle_hash)
    .bind(&record.device_code)
    .bind(&roles_json)
    .bind(record.expires_at)
    .bind(record.next_poll_at)
    .bind(poll_interval)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

pub(super) async fn take_github_device_flow(
    repo: &PgRepositories,
    handle_hash: &str,
    now: f64,
) -> Result<Option<PendingDeviceFlowRecord>, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    let row = sqlx::query(
        "DELETE FROM github_device_flows \
         WHERE handle_hash = $1 AND expires_at > $2 \
         RETURNING device_code, roles_json, expires_at, next_poll_at, poll_interval",
    )
    .bind(handle_hash)
    .bind(now)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    row.map(|r| {
        let roles_raw: String = r.try_get("roles_json")?;
        let roles: Vec<String> = serde_json::from_str(&roles_raw)
            .map_err(|e| DataError::Decode(format!("invalid device roles JSON: {e}")))?;
        let poll_interval_i64: i64 = r.try_get("poll_interval")?;
        let poll_interval = u64::try_from(poll_interval_i64).map_err(|_| {
            DataError::Decode(format!("invalid poll_interval: {poll_interval_i64}"))
        })?;
        Ok(PendingDeviceFlowRecord {
            device_code: r.try_get("device_code")?,
            roles,
            expires_at: r.try_get("expires_at")?,
            next_poll_at: r.try_get("next_poll_at")?,
            poll_interval,
        })
    })
    .transpose()
}

pub(super) async fn restore_github_device_flow(
    repo: &PgRepositories,
    handle_hash: &str,
    record: &PendingDeviceFlowRecord,
) -> Result<(), DataError> {
    let roles_json = serde_json::to_string(&record.roles)
        .map_err(|e| DataError::Decode(format!("serialize device roles: {e}")))?;
    let poll_interval = i64::try_from(record.poll_interval)
        .map_err(|_| DataError::InvalidInput("invalid device poll_interval".into()))?;
    let mut tx = repo.pool.begin_read_write().await?;
    sqlx::query(
        "INSERT INTO github_device_flows(\
             handle_hash, device_code, roles_json, expires_at, next_poll_at, poll_interval\
         ) VALUES($1, $2, $3, $4, $5, $6) \
         ON CONFLICT (handle_hash) DO UPDATE \
             SET next_poll_at = EXCLUDED.next_poll_at, \
                 poll_interval = EXCLUDED.poll_interval",
    )
    .bind(handle_hash)
    .bind(&record.device_code)
    .bind(&roles_json)
    .bind(record.expires_at)
    .bind(record.next_poll_at)
    .bind(poll_interval)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn create_github_session(
    repo: &PgRepositories,
    session_hash: &str,
    github_id: i64,
    login: &str,
    reserved_members: &[String],
    open_registration: bool,
    now: f64,
    expires_at: f64,
) -> Result<(), DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    sqlx::query("DELETE FROM github_sessions WHERE expires_at <= $1")
        .bind(now)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO github_sessions(session_hash, github_id, login, expires_at) \
             VALUES($1, $2, $3, $4)",
    )
    .bind(session_hash)
    .bind(github_id)
    .bind(login)
    .bind(expires_at)
    .execute(&mut *tx)
    .await?;
    provision_github_member(
        &mut tx,
        github_id,
        login,
        reserved_members,
        open_registration,
        now,
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

pub(super) async fn provision_github_member(
    conn: &mut PgConnection,
    github_id: i64,
    login: &str,
    reserved_members: &[String],
    open_registration: bool,
    now: f64,
) -> Result<(), DataError> {
    // Atomically provision a minimal member row on first GitHub login under lock
    // when open registration is enabled. Existing rows always refresh their login
    // handle without overwriting custom roles or re-enabling admin-removed rows.
    lock_github_uid(conn, github_id).await?;
    let existing: Option<String> =
        sqlx::query_scalar("SELECT member_id FROM github_members WHERE github_id = $1 FOR UPDATE")
            .bind(github_id)
            .fetch_optional(&mut *conn)
            .await?;
    if existing.is_some() {
        sqlx::query("UPDATE github_members SET login = $1 WHERE github_id = $2")
            .bind(login)
            .bind(github_id)
            .execute(&mut *conn)
            .await?;
    } else if open_registration {
        let primary = validate_member_id(login)
            .ok()
            .filter(|id| !contains_proofmesh_secret(id));
        let fallback = format!("gh-{github_id}");
        let mut chosen = None;
        if let Some(candidate) = primary {
            if is_member_id_available(conn, &candidate, reserved_members).await? {
                chosen = Some(candidate);
            }
        }
        if chosen.is_none() && is_member_id_available(conn, &fallback, reserved_members).await? {
            chosen = Some(fallback);
        }
        if let Some(member_id) = chosen {
            let mut roles: Vec<&str> = DEFAULT_NEW_MEMBER_GRANTS.to_vec();
            roles.sort_unstable();
            sqlx::query(
                "INSERT INTO github_members(github_id, login, member_id, roles, joined_at) \
                 VALUES($1, $2, $3, $4, $5) ON CONFLICT DO NOTHING",
            )
            .bind(github_id)
            .bind(login)
            .bind(&member_id)
            .bind(json!(roles).to_string())
            .bind(now)
            .execute(&mut *conn)
            .await?;
        }
    }
    Ok(())
}

pub(super) async fn delete_github_session(
    repo: &PgRepositories,
    session_hash: &str,
) -> Result<bool, DataError> {
    let started = Instant::now();
    let mut tx = repo.pool.begin_read_write().await?;
    let res = sqlx::query("DELETE FROM github_sessions WHERE session_hash = $1")
        .bind(session_hash)
        .execute(&mut *tx)
        .await?;
    let deleted = res.rows_affected() > 0;
    let mut cleared_agents = Vec::new();
    let (mut nodes_released, mut sessions_released) = (0_u64, 0_u64);
    if deleted {
        // Canonical lock order: prover_instances (member_id ASC, slot ASC) ->
        // nodes (node_id ASC) -> contribution_sessions (session_id ASC).
        // Only run when a real `github_sessions` row was deleted so a non-session
        // bearer (e.g. a PAT hash) cannot clear PAT-issued prover instances.
        cleared_agents = sqlx::query_scalar(
            "WITH locked AS MATERIALIZED (
                 SELECT member_id, slot, agent_id FROM prover_instances
                 WHERE issuer_hash = $1
                 ORDER BY member_id ASC, slot ASC FOR UPDATE
             )
             UPDATE prover_instances p
             SET session_hash = NULL, issuer_hash = NULL
             FROM locked
             WHERE p.member_id = locked.member_id AND p.slot = locked.slot
             RETURNING p.agent_id",
        )
        .bind(session_hash)
        .fetch_all(&mut *tx)
        .await?;
        if !cleared_agents.is_empty() {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs_f64();
            (nodes_released, sessions_released) =
                release_agents_nodes_then_sessions(&mut tx, &cleared_agents, now).await?;
        }
    }
    tx.commit().await?;
    if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
        let ev = CheckpointEvent::new("data", "account_auth", "account.prover_or_revoke.done")
            .outcome(CheckpointOutcome::Ok)
            .elapsed_ms(started.elapsed().as_secs_f64() * 1000.0)
            .detail_kv("action", json!("delete_github_session"))
            .detail_kv("deleted", json!(deleted))
            .detail_kv(
                "prover_instances_cleared",
                json!(cleared_agents.len() as u64),
            )
            .detail_kv("nodes_released", json!(nodes_released))
            .detail_kv("sessions_released", json!(sessions_released));
        tracing::info!(
            target: CHECKPOINT_TARGET,
            checkpoint_json = %ev.to_json_line()
        );
    }
    Ok(deleted)
}
