use super::*;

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

async fn is_member_id_available(
    conn: &mut PgConnection,
    member: &str,
    reserved_members: &[String],
) -> Result<bool, DataError> {
    if reserved_members
        .iter()
        .any(|m| m.eq_ignore_ascii_case(member))
    {
        return Ok(false);
    }
    sqlx::query(
        "SELECT pg_advisory_xact_lock(
             hashtext('pm_member_id'),
             hashtext(current_schema() || ':' || lower($1))
         )",
    )
    .bind(member)
    .execute(&mut *conn)
    .await?;
    let taken = sqlx::query(
        "SELECT 1 FROM member_tokens WHERE LOWER(member_id) = LOWER($1) \
         UNION ALL SELECT 1 FROM github_members WHERE LOWER(member_id) = LOWER($1) \
         UNION ALL SELECT 1 FROM tasks WHERE LOWER(owner_planner) = LOWER($1) \
         UNION ALL SELECT 1 FROM tasks, \
             jsonb_array_elements_text(\
                 CASE WHEN jsonb_typeof(pm_json_extract_jsonb(tasks.co_planners, '$')) = 'array' \
                      THEN pm_json_extract_jsonb(tasks.co_planners, '$') \
                      ELSE '[]'::jsonb END\
             ) AS co(val) \
             WHERE LOWER(co.val) = LOWER($1) \
         UNION ALL SELECT 1 FROM pm_projects WHERE LOWER(owner_id) = LOWER($1) \
         UNION ALL SELECT 1 FROM pm_projects, unnest(pm_projects.members) AS pm_m(val) \
             WHERE LOWER(pm_m.val) = LOWER($1) \
         LIMIT 1",
    )
    .bind(member)
    .fetch_optional(&mut *conn)
    .await?
    .is_some();
    Ok(!taken)
}

async fn lock_github_uid(tx: &mut PgConnection, uid: i64) -> Result<(), DataError> {
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtext('pm_github_uid'),
             hashtext(current_schema() || ':' || $1::bigint::text))",
    )
    .bind(uid)
    .execute(tx)
    .await?;
    Ok(())
}
