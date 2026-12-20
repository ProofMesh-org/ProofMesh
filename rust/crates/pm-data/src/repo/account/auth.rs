use super::*;

pub(super) async fn promote_github_verifier(
    repo: &PgRepositories,
    actor: &str,
    input: &PromoteGitHubVerifier,
    now: f64,
) -> Result<u64, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    let current: String = sqlx::query_scalar(
        "SELECT roles FROM github_members WHERE github_id = $1 AND member_id = $2 FOR UPDATE",
    )
    .bind(input.github_id)
    .bind(&input.member_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| DataError::NotFound("GitHub membership".into()))?;
    let roles = input
        .promoted_roles(&decode_roles_json(&current)?)
        .map_err(|err| DataError::Conflict(err.to_string()))?;
    sqlx::query("UPDATE github_members SET roles = $1 WHERE github_id = $2")
        .bind(json!(roles).to_string())
        .bind(input.github_id)
        .execute(&mut *tx)
        .await?;
    // Authentication reads the device role on each request. Only the next
    // authenticated heartbeat can mark a particular Worker as trusted.
    let promoted = sqlx::query(
        "UPDATE github_devices SET role = 'trusted_verifier'
             WHERE github_id = $1 AND role = 'draft_verifier'",
    )
    .bind(input.github_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    sqlx::query(
        "INSERT INTO github_audit(actor, action, github_id, member_id, at)
             VALUES ($1, 'promote_verifier', $2, $3, $4)",
    )
    .bind(actor)
    .bind(input.github_id)
    .bind(&input.member_id)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(promoted)
}
pub(super) async fn github_activity(
    repo: &PgRepositories,
    member: &str,
    setup: bool,
    now: f64,
    stale: f64,
) -> Result<(serde_json::Value, Vec<serde_json::Value>), DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    let mut work = json!({});
    let predicates = [
            ("solved", "status='VERIFIED' AND (contributor=$1 OR starts_with(contributor,$1 || ':'))"),
            ("active", "status='LEASED' AND lease_expires_at>$2 AND (claimed_by=$1 OR starts_with(claimed_by,$1 || ':'))"),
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
    let workers = if setup {
        sqlx::query_scalar(
                "SELECT jsonb_build_object('worker_id',o.worker_id,'jobs_completed',coalesce(w.jobs_completed,0),
                 'jobs_failed',coalesce(w.jobs_failed,0),'last_heartbeat_at',w.last_heartbeat_at,'online',CASE WHEN w.last_heartbeat_at >= $2 THEN 1 ELSE 0 END)
                 FROM verifier_worker_owners o LEFT JOIN verifier_workers w USING(worker_id,member_id)
                 WHERE o.member_id=$1
                 ORDER BY w.last_heartbeat_at DESC,o.worker_id",
            )
            .bind(member).bind(now-stale).fetch_all(&mut *tx).await?
    } else {
        vec![]
    };
    tx.commit().await?;
    Ok((work, workers))
}
pub(super) async fn request_binding(
    repo: &PgRepositories,
    session: &str,
    hash: &str,
    request_id: &str,
    members: &LegacyMembers,
    now: f64,
) -> Result<(), DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    let (uid, login): (i64, String) = sqlx::query_as(
        "SELECT github_id,login
             FROM github_sessions
             WHERE session_hash=$1
             AND expires_at>$2 FOR SHARE",
    )
    .bind(session)
    .bind(now)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(DataError::InvalidGitHubSession)?;
    lock_github_uid(&mut tx, uid).await?;
    let (member, roles) = eligible(&mut tx, hash, members, now).await?;
    if sqlx::query("SELECT 1 FROM github_members WHERE github_id=$1 OR lower(member_id)=lower($2)")
        .bind(uid)
        .bind(&member)
        .fetch_optional(&mut *tx)
        .await?
        .is_some()
    {
        return Err(DataError::Conflict("member already bound".into()));
    }
    sqlx::query(
            "INSERT INTO github_requests(github_id,login,member_id,credential_hash,requested_at,request_id,roles)
             VALUES($1,$2,$3,$4,$5,$6,$7)
             ON CONFLICT(github_id) DO UPDATE
             SET login=excluded.login, member_id=excluded.member_id,
             credential_hash=excluded.credential_hash,requested_at=excluded.requested_at, request_id=excluded.request_id,roles=excluded.roles",
        )
        .bind(uid)
        .bind(login)
        .bind(&member)
        .bind(hash)
        .bind(now)
        .bind(request_id)
        .bind(json!(roles).to_string())
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO github_audit(actor,action,github_id,member_id,at)
             VALUES($1,'request',$2,$3,$4)",
    )
    .bind(uid.to_string())
    .bind(uid)
    .bind(member)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}
pub(super) async fn manage_github(
    repo: &PgRepositories,
    actor: &str,
    action: GitHubManagement,
    members: &LegacyMembers,
    now: f64,
) -> Result<serde_json::Value, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    let audit = match action {
        GitHubManagement::List => None,
        GitHubManagement::Start { session_hash } => {
            sqlx::query(
                "SELECT 1
                     FROM github_sessions
                     JOIN github_members USING(github_id)
                     WHERE session_hash=$1
                     AND expires_at>$2 AND member_id=$3 AND roles::jsonb ? 'admin' FOR SHARE",
            )
            .bind(session_hash)
            .bind(now)
            .bind(actor)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(DataError::InvalidGitHubSession)?;
            sqlx::query(
                "INSERT INTO github_policy(singleton,legacy_deadline)
                     VALUES(1,$1)
                     ON CONFLICT(singleton) DO UPDATE
                     SET legacy_deadline=coalesce(github_policy.legacy_deadline,$1)",
            )
            .bind(now + 30. * 86400.)
            .execute(&mut *tx)
            .await?;
            Some(("start_migration", None, None))
        }
        GitHubManagement::Review {
            uid,
            request_id,
            approve,
        } => {
            lock_github_uid(&mut tx, uid).await?;
            let (member, login, hash, raw): (String, String, String, String) = sqlx::query_as(
                "DELETE
                     FROM github_requests
                     WHERE github_id=$1 AND request_id=$2
                     RETURNING member_id,login,credential_hash,roles",
            )
            .bind(uid)
            .bind(request_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| DataError::NotFound("not found".into()))?;
            if approve {
                let (name, roles) =
                    eligible(&mut tx, &hash, members, now)
                        .await
                        .map_err(|e| match e {
                            DataError::NotFound(_) => {
                                DataError::NotFound("legacy credential no longer eligible".into())
                            }
                            e => e,
                        })?;
                if name != member || roles != decode_roles_json(&raw)? {
                    return Err(DataError::NotFound(
                        "legacy credential no longer eligible".into(),
                    ));
                }
                sqlx::query(
                    "INSERT INTO github_members(github_id,login,member_id,roles,joined_at)
                         VALUES($1,$2,$3,$4,$5)
                         ON CONFLICT DO NOTHING
                         RETURNING github_id",
                )
                .bind(uid)
                .bind(login)
                .bind(&member)
                .bind(raw)
                .bind(now)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| DataError::Conflict("member already bound".into()))?;
                sqlx::query("DELETE FROM github_requests WHERE lower(member_id)=lower($1)")
                    .bind(&member)
                    .execute(&mut *tx)
                    .await?;
            }
            Some((
                if approve { "bind" } else { "reject" },
                Some(uid),
                Some(member),
            ))
        }
        GitHubManagement::Membership { uid, roles } => {
            // AuthService consults legacy_blocked only when a policy row exists
            // or the Host explicitly enforces migration.
            sqlx::query("INSERT INTO github_policy(singleton) VALUES(1) ON CONFLICT DO NOTHING")
                .execute(&mut *tx)
                .await?;
            let removed = roles.as_deref().is_none_or(<[_]>::is_empty);
            if removed {
                sqlx::query("DELETE FROM github_sessions WHERE github_id=$1")
                    .bind(uid)
                    .execute(&mut *tx)
                    .await?;
            }
            let member: String = sqlx::query_scalar(
                "UPDATE github_members
                     SET roles=$1,legacy_blocked=1
                     WHERE github_id=$2
                     RETURNING member_id",
            )
            .bind(json!(roles.as_deref().unwrap_or_default()).to_string())
            .bind(uid)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| DataError::NotFound("not found".into()))?;
            if removed {
                sqlx::query(
                    "WITH locked AS MATERIALIZED (
                         SELECT token_id FROM oauth_tokens
                         WHERE member_id=$1 AND revoked_at IS NULL
                         ORDER BY token_id ASC FOR UPDATE
                     )
                     UPDATE oauth_tokens SET revoked_at=$2
                     WHERE token_id IN (SELECT token_id FROM locked)",
                )
                .bind(&member)
                .bind(now)
                .execute(&mut *tx)
                .await?;
                sqlx::query(
                    "WITH locked AS MATERIALIZED (
                         SELECT code_hash FROM oauth_authorization_codes
                         WHERE member_id=$1 AND consumed_at IS NULL
                         ORDER BY code_hash ASC FOR UPDATE
                     )
                     UPDATE oauth_authorization_codes SET consumed_at=$2
                     WHERE code_hash IN (SELECT code_hash FROM locked)",
                )
                .bind(&member)
                .bind(now)
                .execute(&mut *tx)
                .await?;
            }
            // Canonical lock order: github_devices (id ASC) ->
            // prover_instances (member_id ASC, slot ASC) ->
            // nodes (node_id ASC) -> contribution_sessions (session_id ASC).
            let devices: Vec<String> = sqlx::query_scalar(
                "WITH locked AS MATERIALIZED (
                     SELECT id FROM github_devices
                     WHERE github_id = $1
                     ORDER BY id ASC FOR UPDATE
                 )
                 DELETE FROM github_devices
                 WHERE id IN (SELECT id FROM locked)
                 RETURNING token_hash",
            )
            .bind(uid)
            .fetch_all(&mut *tx)
            .await?;
            let agents: Vec<String> = sqlx::query_scalar(
                "SELECT agent_id FROM prover_instances
                 WHERE member_id = $1 OR issuer_hash = ANY($2)
                 ORDER BY member_id ASC, slot ASC FOR UPDATE",
            )
            .bind(&member)
            .bind(&devices)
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
                // Bare and member-prefixed agents need not have an instance.
                let released_node_ids: Vec<String> = sqlx::query_scalar(
                    "WITH locked AS MATERIALIZED (
                         SELECT node_id FROM nodes
                         WHERE status = 'LEASED' AND (
                             claimed_by = $1
                             OR strpos(claimed_by, $1 || ':') = 1
                             OR claimed_by = ANY($2)
                         )
                         ORDER BY node_id ASC FOR UPDATE
                     )
                     UPDATE nodes SET status = 'OPEN', claimed_by = NULL, lease_expires_at = NULL,
                                      initial_activity_deadline_at = NULL, session_deadline_at = NULL,
                                      max_verify_attempts = NULL, token_budget = NULL, verify_attempts_used = 0
                     WHERE node_id IN (SELECT node_id FROM locked)
                     RETURNING node_id",
                )
                .bind(&member)
                .bind(&agents)
                .fetch_all(&mut *tx)
                .await?;
                crate::summary_changes::touch_node_summary_changes(&mut tx, &released_node_ids)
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
            Some((
                if removed { "remove" } else { "roles" },
                Some(uid),
                Some(member),
            ))
        }
    };
    if let Some((action, uid, member)) = audit {
        sqlx::query(
            "INSERT INTO github_audit(actor,action,github_id,member_id,at)
                 VALUES($1,$2,$3,$4,$5)",
        )
        .bind(actor)
        .bind(action)
        .bind(uid)
        .bind(member)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    }
    let mut view: serde_json::Value = sqlx::query_scalar(
            "SELECT jsonb_build_object(
             'deadline',(SELECT legacy_deadline
             FROM github_policy
             WHERE singleton=1),
             'members',ARRAY(SELECT to_jsonb(m)
             FROM github_members m
             ORDER BY github_id),
             'requests',ARRAY(SELECT to_jsonb(r) FROM (
                 SELECT github_id,login,member_id,roles,requested_at,request_id
                 FROM github_requests ORDER BY github_id
             ) r),
             'audit',ARRAY(SELECT to_jsonb(a)
             FROM github_audit a
             ORDER BY id DESC LIMIT 50),
             'legacy',ARRAY(SELECT jsonb_build_object('member_id',member_id,'token_hint',token_hint,'source','invite','last_used_at',last_used_at,'revoked_at',revoked_at)
             FROM member_tokens
             ORDER BY member_id))",
        )
        .fetch_one(&mut *tx).await?;
    let usage: Vec<(String, f64)> =
        sqlx::query_as("SELECT credential_hash,last_used_at FROM github_legacy_usage")
            .fetch_all(&mut *tx)
            .await?;
    let usage: BTreeMap<_, _> = usage.into_iter().collect();
    for (hash, (member, _)) in members {
        view["legacy"].as_array_mut().unwrap().push(json!({
            "member_id":member,"token_hint":"static","source":"static",
            "last_used_at":usage.get(hash),"revoked_at":null
        }));
    }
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
pub(super) async fn create_github_session(
    repo: &PgRepositories,
    session_hash: &str,
    github_id: i64,
    login: &str,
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
    sqlx::query("UPDATE github_members SET login = $1 WHERE github_id = $2")
        .bind(login)
        .bind(github_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}
pub(super) async fn activate_github_devices(
    repo: &PgRepositories,
    session_hash: &str,
    member: &GitHubMemberRecord,
    devices: &[DeviceEnrollment],
    now: f64,
) -> Result<(), DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    // DELETE locks the setup session first (same order as join_github).
    // A competing activation waits, then sees zero rows. Rollback restores it.
    let consumed = sqlx::query(
        "DELETE FROM github_sessions WHERE session_hash=$1 AND github_id=$2 AND expires_at>$3",
    )
    .bind(session_hash)
    .bind(member.github_id)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    if consumed.rows_affected() != 1 {
        return Err(DataError::InvalidGitHubSession);
    }
    let raw: String = sqlx::query_scalar(
        "SELECT roles FROM github_members WHERE github_id=$1 AND member_id=$2 FOR UPDATE",
    )
    .bind(member.github_id)
    .bind(&member.member_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(DataError::InvalidGitHubSession)?;
    let roles = decode_roles_json(&raw)?;
    let grants = available_roles(&roles);
    if roles != member.roles
        || devices.is_empty()
        || devices.iter().any(|d| !grants.contains(&d.role))
    {
        return Err(DataError::InvalidGitHubSession);
    }
    for device in devices {
        if let Some(other) = device.opposite_verifier() {
            release_github_device_replacement_tx(
                &mut tx,
                member.github_id,
                &device.name,
                other,
                now,
            )
            .await?;
            sqlx::query("DELETE FROM github_devices WHERE github_id=$1 AND name=$2 AND role=$3")
                .bind(member.github_id)
                .bind(&device.name)
                .bind(other)
                .execute(&mut *tx)
                .await?;
        }
        release_github_device_replacement_tx(
            &mut tx,
            member.github_id,
            &device.name,
            &device.role,
            now,
        )
        .await?;
        create_github_device_tx(
            &mut tx,
            member.github_id,
            &device.name,
            &device.role,
            &device.token_hash,
        )
        .await?;
        sqlx::query(
            "INSERT INTO github_audit(actor, action, github_id, member_id, at)
                VALUES($1,'authorize_device',$2,$1,$3)",
        )
        .bind(&member.member_id)
        .bind(member.github_id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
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
    tx.commit().await?;
    let deleted = res.rows_affected() > 0;
    if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
        let ev = CheckpointEvent::new("data", "account_auth", "account.prover_or_revoke.done")
            .outcome(CheckpointOutcome::Ok)
            .elapsed_ms(started.elapsed().as_secs_f64() * 1000.0)
            .anomaly_if(deleted, "revoke_without_lease_release")
            .detail_kv("action", json!("delete_github_session"))
            .detail_kv("deleted", json!(deleted));
        tracing::info!(
            target: CHECKPOINT_TARGET,
            checkpoint_json = %ev.to_json_line()
        );
    }
    Ok(deleted)
}
pub(super) async fn list_github_devices(
    repo: &PgRepositories,
    github_id: i64,
) -> Result<Vec<GitHubDeviceSummary>, DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    let rows =
        sqlx::query("SELECT id, name, role FROM github_devices WHERE github_id = $1 ORDER BY id")
            .bind(github_id)
            .fetch_all(&mut *tx)
            .await?;
    tx.commit().await?;
    rows.iter()
        .map(|r| {
            Ok(GitHubDeviceSummary {
                id: r.try_get("id")?,
                name: r.try_get("name")?,
                role: r.try_get("role")?,
            })
        })
        .collect()
}
pub(super) async fn revoke_github_device(
    repo: &PgRepositories,
    session: Option<&str>,
    github_id: i64,
    device_id: i64,
    actor: &str,
    member_id: &str,
    now: f64,
) -> Result<(), DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    if let Some(hash) = session {
        sqlx::query(
            "SELECT 1
                 FROM github_sessions s
                 JOIN github_members m USING(github_id)
                 WHERE session_hash=$1 AND github_id=$2
                 AND expires_at>$3 AND member_id=$4 AND roles::jsonb!='[]'::jsonb FOR SHARE",
        )
        .bind(hash)
        .bind(github_id)
        .bind(now)
        .bind(member_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(DataError::InvalidGitHubSession)?;
    }
    let device = sqlx::query(
        "DELETE FROM github_devices WHERE id = $1 AND github_id = $2 RETURNING token_hash",
    )
    .bind(device_id)
    .bind(github_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(device) = device else {
        return Err(DataError::NotFound(device_id.to_string()));
    };
    let issuer_hash: String = device.try_get("token_hash")?;
    release_issuer(&mut tx, &issuer_hash, now).await?;
    sqlx::query(
        "INSERT INTO github_audit(actor, action, github_id, member_id, at) \
             VALUES($1, 'revoke_device', $2, $3, $4)",
    )
    .bind(actor)
    .bind(github_id)
    .bind(member_id)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}
pub(super) async fn create_github_device(
    repo: &PgRepositories,
    github_id: i64,
    name: &str,
    role: &str,
    token_hash: &str,
) -> Result<(), DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    create_github_device_tx(&mut tx, github_id, name, role, token_hash).await?;
    tx.commit().await?;
    Ok(())
}
pub(super) async fn record_github_audit(
    repo: &PgRepositories,
    actor: &str,
    action: &str,
    github_id: Option<i64>,
    member_id: Option<&str>,
    now: f64,
) -> Result<(), DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    sqlx::query(
        "INSERT INTO github_audit(actor, action, github_id, member_id, at) \
             VALUES($1, $2, $3, $4, $5)",
    )
    .bind(actor)
    .bind(action)
    .bind(github_id)
    .bind(member_id)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}
pub(super) async fn delete_github_device(
    repo: &PgRepositories,
    github_id: i64,
    name: &str,
    role: &str,
) -> Result<bool, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    let result =
        sqlx::query("DELETE FROM github_devices WHERE github_id = $1 AND name = $2 AND role = $3")
            .bind(github_id)
            .bind(name)
            .bind(role)
            .execute(&mut *tx)
            .await?;
    tx.commit().await?;
    Ok(result.rows_affected() > 0)
}
pub(super) async fn release_github_device_replacement(
    repo: &PgRepositories,
    github_id: i64,
    name: &str,
    role: &str,
    now: f64,
) -> Result<(), DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    release_github_device_replacement_tx(&mut tx, github_id, name, role, now).await?;
    tx.commit().await?;
    Ok(())
}
pub(super) async fn github_request_member(
    repo: &PgRepositories,
    github_id: i64,
) -> Result<Option<String>, DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    let value = sqlx::query("SELECT member_id FROM github_requests WHERE github_id = $1")
        .bind(github_id)
        .fetch_optional(&mut *tx)
        .await?
        .map(|r| r.try_get("member_id"))
        .transpose()?;
    tx.commit().await?;
    Ok(value)
}
