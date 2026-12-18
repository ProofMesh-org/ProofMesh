//! Phase 4 PostgreSQL 16 repositories for schema migration handover, Prover instances,
//! invites/member tokens, GitHub OAuth/sessions/devices/audit, global notices, and maintenance.
//!
//! Uses only `sqlx = "0.8"` via `PgPoolHandle`, respects single-source-of-truth Python DDL
//! (`proofmesh/schema/` + `proofmesh/migrations.py`), and never duplicates DB trigger mutations.

use super::PgRepositories;
use crate::DataError;
use async_trait::async_trait;
use pm_domain::*;
use serde_json::json;
use sqlx::{PgConnection, Row};
use std::collections::BTreeMap;
use std::time::Instant;

const HANDOFF_GRACE_SECONDS: f64 = 300.0;

// ---------------------------------------------------------------------------
// Repository traits
// ---------------------------------------------------------------------------

#[async_trait]
pub trait SchemaMigrationRepository: Send + Sync {
    async fn list_recorded_migrations(&self) -> Result<Vec<RecordedMigrationRecord>, DataError>;
    async fn adopt_migration_checksum(
        &self,
        version: i32,
        checksum: &str,
    ) -> Result<bool, DataError>;
}

#[async_trait]
pub trait AccountAdminRepository: Send + Sync {
    // Maintenance (/api/admin/settings / host_drain)
    async fn set_maintenance(&self, enabled: bool, now: f64)
        -> Result<MaintenanceState, DataError>;

    // Prover instances (/api/me/agents/*)
    async fn prover_snapshot_raw(
        &self,
        member_id: &str,
        default_agent_id: &str,
        activity: bool,
        now: f64,
    ) -> Result<ProverSnapshotRaw, DataError>;
    async fn prover_configure(
        &self,
        member_id: &str,
        cmd: &ProverConfigureCommand,
        default_agent_id: &str,
        new_agent_ids: &[String],
    ) -> Result<(), DataError>;
    async fn prover_attach(
        &self,
        member_id: &str,
        issuer: ProverIssuer<'_>,
        slot: i32,
        default_agent_id: &str,
        new_session_hash: &str,
        now: f64,
    ) -> Result<String, DataError>;
    async fn prover_session_hash(
        &self,
        member_id: &str,
        agent_id: &str,
    ) -> Result<Option<Option<String>>, DataError>;
    async fn prover_revoke(
        &self,
        member_id: &str,
        agent_id: &str,
        expected_session_hash: &str,
        now: f64,
    ) -> Result<(), DataError>;
    async fn prover_pulse(
        &self,
        session_hash: &str,
        disconnect: bool,
        now: f64,
    ) -> Result<ProverPulseResult, DataError>;

    // Invites & member tokens (/api/invites/redeem, /api/admin/invites*, /api/admin/tokens*)
    async fn join_github(
        &self,
        params: &GitHubJoinParams,
        reserved_members: &[String],
    ) -> Result<GitHubMembership, DataError>;
    async fn create_invite(&self, params: &InsertInviteParams) -> Result<InviteRecord, DataError>;
    async fn list_invites(&self, now: f64) -> Result<Vec<InviteRecord>, DataError>;
    async fn revoke_invite(&self, invite_id: &str, now: f64) -> Result<InviteRecord, DataError>;
    async fn redeem_invite(
        &self,
        params: &RedeemInviteDbParams,
    ) -> Result<RedeemInviteDbResult, DataError>;
    async fn list_member_tokens(&self, now: f64) -> Result<Vec<AdminMemberTokenRecord>, DataError>;
    async fn revoke_member_token(
        &self,
        token_id: &str,
        now: f64,
    ) -> Result<AdminMemberTokenRecord, DataError>;
    async fn get_member_token(
        &self,
        token_id: &str,
        now: f64,
    ) -> Result<Option<AdminMemberTokenRecord>, DataError>;
    async fn set_member_token_trusted(
        &self,
        token_id: &str,
        trusted: bool,
        now: f64,
    ) -> Result<AdminMemberTokenRecord, DataError>;

    async fn promote_github_verifier(
        &self,
        actor: &str,
        input: &PromoteGitHubVerifier,
        now: f64,
    ) -> Result<u64, DataError>;

    // GitHub OAuth flows, sessions, devices & audit (/auth/github/*)
    async fn request_binding(
        &self,
        session: &str,
        hash: &str,
        request_id: &str,
        members: &LegacyMembers,
        now: f64,
    ) -> Result<(), DataError>;
    async fn manage_github(
        &self,
        actor: &str,
        action: GitHubManagement,
        members: &LegacyMembers,
        now: f64,
    ) -> Result<serde_json::Value, DataError>;
    async fn github_activity(
        &self,
        member: &str,
        setup: bool,
        now: f64,
        stale: f64,
    ) -> Result<(serde_json::Value, Vec<serde_json::Value>), DataError>;
    async fn create_github_flow(
        &self,
        state_hash: &str,
        verifier: &str,
        now: f64,
        expires_at: f64,
    ) -> Result<(), DataError>;
    async fn consume_github_flow(
        &self,
        state_hash: &str,
        now: f64,
    ) -> Result<Option<String>, DataError>;
    async fn create_github_session(
        &self,
        session_hash: &str,
        github_id: i64,
        login: &str,
        now: f64,
        expires_at: f64,
    ) -> Result<(), DataError>;
    async fn activate_github_devices(
        &self,
        session_hash: &str,
        member: &GitHubMemberRecord,
        devices: &[DeviceEnrollment],
        now: f64,
    ) -> Result<(), DataError>;
    async fn delete_github_session(&self, session_hash: &str) -> Result<bool, DataError>;
    async fn list_github_devices(
        &self,
        github_id: i64,
    ) -> Result<Vec<GitHubDeviceSummary>, DataError>;
    async fn revoke_github_device(
        &self,
        session: Option<&str>,
        github_id: i64,
        device_id: i64,
        actor: &str,
        member_id: &str,
        now: f64,
    ) -> Result<(), DataError>;
    async fn create_github_device(
        &self,
        github_id: i64,
        name: &str,
        role: &str,
        token_hash: &str,
    ) -> Result<(), DataError>;
    async fn record_github_audit(
        &self,
        actor: &str,
        action: &str,
        github_id: Option<i64>,
        member_id: Option<&str>,
        now: f64,
    ) -> Result<(), DataError>;
    /// Delete the opposite verifier device of the same name
    /// (`device_auth.activate_devices`: raw DELETE, no issuer release, no audit).
    async fn delete_github_device(
        &self,
        github_id: i64,
        name: &str,
        role: &str,
    ) -> Result<bool, DataError>;
    /// Fence Prover work from a device token being replaced by re-enrollment
    /// (`instances.release_issuer` on the previous token of `(github_id, name, role)`).
    async fn release_github_device_replacement(
        &self,
        github_id: i64,
        name: &str,
        role: &str,
        now: f64,
    ) -> Result<(), DataError>;
    /// Pending binding request of a GitHub user (`github_requests.member_id`),
    /// reported as `pending` by the account read segment.
    async fn github_request_member(&self, github_id: i64) -> Result<Option<String>, DataError>;

    // Global notices (/api/admin/notices*, publish_global_notice, revoke_global_notice)
    async fn publish_global_notice(
        &self,
        params: &PublishNoticeDbParams,
    ) -> Result<SiteNoticeRecord, DataError>;
    async fn revoke_global_notice(
        &self,
        notice_id: i64,
        publisher: &str,
        now: f64,
    ) -> Result<i64, DataError>;
}

// ---------------------------------------------------------------------------
// SchemaMigrationRepository for PgRepositories
// ---------------------------------------------------------------------------

#[async_trait]
impl SchemaMigrationRepository for PgRepositories {
    async fn list_recorded_migrations(&self) -> Result<Vec<RecordedMigrationRecord>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let rows = sqlx::query(
            "SELECT version, name, applied_at, COALESCE(checksum, '') AS checksum \
             FROM schema_migrations ORDER BY version",
        )
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        rows.iter()
            .map(|r| {
                Ok(RecordedMigrationRecord {
                    version: r.try_get("version")?,
                    name: r.try_get("name")?,
                    applied_at: r.try_get("applied_at")?,
                    checksum: r.try_get("checksum")?,
                })
            })
            .collect()
    }

    async fn adopt_migration_checksum(
        &self,
        version: i32,
        checksum: &str,
    ) -> Result<bool, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let res = sqlx::query(
            "UPDATE schema_migrations SET checksum = $1 WHERE version = $2 AND checksum = ''",
        )
        .bind(checksum)
        .bind(version)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(res.rows_affected() > 0)
    }
}

// ---------------------------------------------------------------------------
// Helpers for PG transactions
// ---------------------------------------------------------------------------

async fn ensure_prover_slots(
    tx: &mut PgConnection,
    member_id: &str,
    default_agent_id: &str,
    for_update: bool,
) -> Result<Vec<ProverInstanceRow>, DataError> {
    if for_update {
        // Serialize concurrent slot creation/scaling/attach for the same member in a
        // dedicated 2-arg advisory lock namespace isolated from Python's 1-arg schema lock.
        sqlx::query(
            "SELECT pg_advisory_xact_lock(hashtext('pm_prover_slots'), hashtext(lower($1)))",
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

async fn fetch_prover_slots(
    tx: &mut PgConnection,
    member_id: &str,
    for_update: bool,
) -> Result<Vec<ProverInstanceRow>, DataError> {
    let sql = if for_update {
        "SELECT member_id, slot, agent_id, enabled, session_hash, issuer_hash, last_seen_at \
         FROM prover_instances WHERE member_id = $1 ORDER BY slot FOR UPDATE"
    } else {
        "SELECT member_id, slot, agent_id, enabled, session_hash, issuer_hash, last_seen_at \
         FROM prover_instances WHERE member_id = $1 ORDER BY slot"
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

/// Release leased `nodes` and active `contribution_sessions` in the canonical
/// lock order `nodes (node_id ASC)` -> `contribution_sessions (session_id ASC)`.
/// Callers must already hold any required `github_devices` and `prover_instances` locks.
async fn release_agents_nodes_then_sessions(
    tx: &mut PgConnection,
    agent_ids: &[String],
    now: f64,
) -> Result<(u64, u64), DataError> {
    if agent_ids.is_empty() {
        return Ok((0, 0));
    }
    let nodes_res = sqlx::query(
        "WITH locked AS MATERIALIZED (
             SELECT node_id FROM nodes
             WHERE status = 'LEASED' AND claimed_by = ANY($1)
             ORDER BY node_id ASC FOR UPDATE
         )
         UPDATE nodes SET status = 'OPEN', claimed_by = NULL, lease_expires_at = NULL
         WHERE node_id IN (SELECT node_id FROM locked)",
    )
    .bind(agent_ids)
    .execute(&mut *tx)
    .await?;
    let sessions_res = sqlx::query(
        "WITH locked AS MATERIALIZED (
             SELECT session_id FROM contribution_sessions
             WHERE outcome = 'ACTIVE' AND agent_id = ANY($2)
             ORDER BY session_id ASC FOR UPDATE
         )
         UPDATE contribution_sessions
         SET outcome = 'RELEASED', ended_at = $1,
             active_seconds = GREATEST(0.0, last_activity_at - started_at)
         WHERE session_id IN (SELECT session_id FROM locked)",
    )
    .bind(now)
    .bind(agent_ids)
    .execute(&mut *tx)
    .await?;
    Ok((nodes_res.rows_affected(), sessions_res.rows_affected()))
}

async fn release_prover_agent_tx(
    tx: &mut PgConnection,
    agent_id: &str,
    now: f64,
) -> Result<(), DataError> {
    let started = Instant::now();
    let ids = [agent_id.to_owned()];
    let (nodes_released, sessions_released) =
        release_agents_nodes_then_sessions(tx, &ids, now).await?;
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

async fn check_new_member(
    conn: &mut PgConnection,
    member: &str,
    reserved_members: &[String],
) -> Result<(), DataError> {
    // Serialize concurrent redemptions that resolve to the same case-insensitive
    // member_id; member_tokens has no LOWER(member_id) unique constraint.
    // Use the 2-arg (int4, int4) advisory lock namespace so it is physically isolated
    // from Python's 1-arg schema-scoped pg_advisory_xact_lock(hashtext(current_schema())).
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('pm_member_id'), hashtext(lower($1)))")
        .bind(member)
        .execute(&mut *conn)
        .await?;

    let reserved = reserved_members
        .iter()
        .any(|m| m.eq_ignore_ascii_case(member));
    let taken = if reserved {
        true
    } else {
        sqlx::query(
                "SELECT 1 FROM member_tokens WHERE LOWER(member_id) = LOWER($1) \
                 UNION ALL SELECT 1 FROM github_requests WHERE LOWER(member_id) = LOWER($1) \
                 UNION ALL SELECT 1 FROM github_members WHERE LOWER(member_id) = LOWER($1) \
                 UNION ALL SELECT 1 FROM tasks WHERE LOWER(owner_planner) = LOWER($1) \
                 UNION ALL SELECT 1 FROM tasks, \
                     jsonb_array_elements_text(COALESCE(NULLIF(tasks.co_planners, ''), '[]')::jsonb) AS co(val) \
                     WHERE LOWER(co.val) = LOWER($1) \
                 LIMIT 1",
            )
            .bind(member)
            .fetch_optional(&mut *conn)
            .await?
            .is_some()
    };
    if taken {
        return Err(DataError::Conflict(
            "member_id is already registered".into(),
        ));
    }

    Ok(())
}

fn decode_roles_json(raw: &str) -> Result<Vec<String>, DataError> {
    serde_json::from_str::<Vec<String>>(raw)
        .map_err(|e| DataError::Decode(format!("invalid roles JSON: {e}")))
}

fn decode_invite_row(r: &sqlx::postgres::PgRow, now: f64) -> Result<InviteRecord, DataError> {
    let roles_raw: String = r.try_get("roles")?;
    let roles = decode_roles_json(&roles_raw)?;
    let max_uses: i32 = r.try_get("max_uses")?;
    let uses_count: i32 = r.try_get("uses_count")?;
    let expires_at: Option<f64> = r.try_get("expires_at")?;
    let revoked_at: Option<f64> = r.try_get("revoked_at")?;
    let active =
        revoked_at.is_none() && uses_count < max_uses && expires_at.is_none_or(|exp| exp > now);
    Ok(InviteRecord {
        invite_id: r.try_get("invite_id")?,
        code_hint: r.try_get("code_hint")?,
        role: r.try_get("role")?,
        roles,
        max_uses,
        uses_count,
        expires_at,
        created_by: r.try_get("created_by")?,
        created_at: r.try_get("created_at")?,
        revoked_at,
        note: r.try_get("note")?,
        active,
    })
}

fn decode_token_row(
    r: &sqlx::postgres::PgRow,
    _now: f64,
) -> Result<AdminMemberTokenRecord, DataError> {
    let roles_raw: String = r.try_get("roles")?;
    let roles = decode_roles_json(&roles_raw)?;
    let revoked_at: Option<f64> = r.try_get("revoked_at")?;
    Ok(AdminMemberTokenRecord {
        token_id: Some(r.try_get("token_id")?),
        token_hint: r.try_get("token_hint")?,
        member_id: r.try_get("member_id")?,
        role: r.try_get("role")?,
        roles,
        invite_id: r.try_get("invite_id")?,
        created_at: Some(r.try_get("created_at")?),
        revoked_at,
        last_used_at: r.try_get("last_used_at")?,
        active: revoked_at.is_none(),
        source: "dynamic".into(),
    })
}

fn decode_notice_row(r: &sqlx::postgres::PgRow) -> Result<SiteNoticeRecord, DataError> {
    Ok(SiteNoticeRecord {
        id: r.try_get("id")?,
        publisher: r.try_get("publisher")?,
        request_key: r.try_get("request_key")?,
        audience: r.try_get("audience")?,
        body: r.try_get("body")?,
        level: r.try_get("level")?,
        public: r.try_get::<i32, _>("public")? != 0,
        action: r.try_get("action")?,
        task_id: r.try_get("task_id")?,
        created_at: r.try_get("created_at")?,
        starts_at: r.try_get("starts_at")?,
        expires_at: r.try_get("expires_at")?,
        deadline: r.try_get("deadline")?,
    })
}

// ---------------------------------------------------------------------------
// AccountAdminRepository for PgRepositories
// ---------------------------------------------------------------------------

async fn create_github_device_tx(
    tx: &mut PgConnection,
    github_id: i64,
    name: &str,
    role: &str,
    token_hash: &str,
) -> Result<(), DataError> {
    sqlx::query(concat!(
        "INSERT INTO github_devices(github_id, name, role, token_hash) ",
        "VALUES($1, $2, $3, $4) ",
        "ON CONFLICT(github_id, name, role) DO UPDATE SET token_hash = excluded.token_hash",
    ))
    .bind(github_id)
    .bind(name)
    .bind(role)
    .bind(token_hash)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

async fn release_github_device_replacement_tx(
    tx: &mut PgConnection,
    github_id: i64,
    name: &str,
    role: &str,
    now: f64,
) -> Result<(), DataError> {
    let old = sqlx::query("SELECT token_hash FROM github_devices WHERE github_id = $1 AND name = $2 AND role = $3 FOR UPDATE")
            .bind(github_id)
            .bind(name)
            .bind(role)
            .fetch_optional(&mut *tx)
            .await?;
    if let Some(old) = old {
        let issuer_hash: String = old.try_get("token_hash")?;
        release_issuer(tx, &issuer_hash, now).await?;
    }
    Ok(())
}

#[async_trait]
impl AccountAdminRepository for PgRepositories {
    async fn set_maintenance(
        &self,
        enabled: bool,
        now: f64,
    ) -> Result<MaintenanceState, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let flag = if enabled { 1_i32 } else { 0_i32 };
        sqlx::query(
            "INSERT INTO host_maintenance(singleton, enabled, updated_at) VALUES(1, $1, $2) \
             ON CONFLICT(singleton) DO UPDATE SET enabled = EXCLUDED.enabled, updated_at = EXCLUDED.updated_at",
        )
        .bind(flag)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(MaintenanceState {
            enabled,
            updated_at: now,
        })
    }

    async fn prover_snapshot_raw(
        &self,
        member_id: &str,
        default_agent_id: &str,
        activity: bool,
        now: f64,
    ) -> Result<ProverSnapshotRaw, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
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

    async fn prover_configure(
        &self,
        member_id: &str,
        cmd: &ProverConfigureCommand,
        default_agent_id: &str,
        new_agent_ids: &[String],
    ) -> Result<(), DataError> {
        let mut tx = self.pool.begin_read_write().await?;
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
                let existing: std::collections::BTreeSet<i32> =
                    rows.iter().map(|r| r.slot).collect();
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

    async fn prover_attach(
        &self,
        member_id: &str,
        issuer: ProverIssuer<'_>,
        slot: i32,
        default_agent_id: &str,
        new_session_hash: &str,
        now: f64,
    ) -> Result<String, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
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

    async fn prover_session_hash(
        &self,
        member_id: &str,
        agent_id: &str,
    ) -> Result<Option<Option<String>>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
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

    async fn prover_revoke(
        &self,
        member_id: &str,
        agent_id: &str,
        expected_session_hash: &str,
        now: f64,
    ) -> Result<(), DataError> {
        let mut tx = self.pool.begin_read_write().await?;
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

    async fn prover_pulse(
        &self,
        session_hash: &str,
        disconnect: bool,
        now: f64,
    ) -> Result<ProverPulseResult, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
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

    async fn create_invite(&self, params: &InsertInviteParams) -> Result<InviteRecord, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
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

    async fn list_invites(&self, now: f64) -> Result<Vec<InviteRecord>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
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

    async fn revoke_invite(&self, invite_id: &str, now: f64) -> Result<InviteRecord, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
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

    async fn join_github(
        &self,
        params: &GitHubJoinParams,
        reserved_members: &[String],
    ) -> Result<GitHubMembership, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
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
        let existing: Option<(String, String)> = sqlx::query_as(
            "SELECT member_id,roles FROM github_members WHERE github_id=$1 FOR UPDATE",
        )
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
            .ok_or_else(|| {
                DataError::NotFound("invalid, expired, or exhausted invite code".into())
            })?;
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
            let denied =
                || DataError::NotFound("valid invitation required for requested roles".into());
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

    async fn redeem_invite(
        &self,
        params: &RedeemInviteDbParams,
    ) -> Result<RedeemInviteDbResult, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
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

    async fn list_member_tokens(&self, now: f64) -> Result<Vec<AdminMemberTokenRecord>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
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

    async fn get_member_token(
        &self,
        token_id: &str,
        now: f64,
    ) -> Result<Option<AdminMemberTokenRecord>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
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

    async fn revoke_member_token(
        &self,
        token_id: &str,
        now: f64,
    ) -> Result<AdminMemberTokenRecord, DataError> {
        let started = Instant::now();
        let mut tx = self.pool.begin_read_write().await?;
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
        let nodes = sqlx::query(
            "WITH locked AS MATERIALIZED (
                 SELECT node_id FROM nodes
                 WHERE status = 'LEASED'
                   AND (claimed_by = $1 OR strpos(claimed_by, $1 || ':') = 1)
                 ORDER BY node_id ASC FOR UPDATE
             )
             UPDATE nodes SET status = 'OPEN', claimed_by = NULL, lease_expires_at = NULL
             WHERE node_id IN (SELECT node_id FROM locked)",
        )
        .bind(&record.member_id)
        .execute(&mut *tx)
        .await?;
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
                .detail_kv("nodes_released", json!(nodes.rows_affected()))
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

    async fn set_member_token_trusted(
        &self,
        token_id: &str,
        trusted: bool,
        now: f64,
    ) -> Result<AdminMemberTokenRecord, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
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

    async fn promote_github_verifier(
        &self,
        actor: &str,
        input: &PromoteGitHubVerifier,
        now: f64,
    ) -> Result<u64, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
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

    async fn github_activity(
        &self,
        member: &str,
        setup: bool,
        now: f64,
        stale: f64,
    ) -> Result<(serde_json::Value, Vec<serde_json::Value>), DataError> {
        let mut tx = self.pool.begin_read_only().await?;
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

    async fn request_binding(
        &self,
        session: &str,
        hash: &str,
        request_id: &str,
        members: &LegacyMembers,
        now: f64,
    ) -> Result<(), DataError> {
        let mut tx = self.pool.begin_read_write().await?;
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
        if sqlx::query(
            "SELECT 1 FROM github_members WHERE github_id=$1 OR lower(member_id)=lower($2)",
        )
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

    async fn manage_github(
        &self,
        actor: &str,
        action: GitHubManagement,
        members: &LegacyMembers,
        now: f64,
    ) -> Result<serde_json::Value, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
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
                                DataError::NotFound(_) => DataError::NotFound(
                                    "legacy credential no longer eligible".into(),
                                ),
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
                sqlx::query(
                    "INSERT INTO github_policy(singleton) VALUES(1) ON CONFLICT DO NOTHING",
                )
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
                        "UPDATE oauth_tokens SET revoked_at=$2
                         WHERE member_id=$1 AND revoked_at IS NULL",
                    )
                    .bind(&member)
                    .bind(now)
                    .execute(&mut *tx)
                    .await?;
                    sqlx::query(
                        "UPDATE oauth_authorization_codes SET consumed_at=$2
                         WHERE member_id=$1 AND consumed_at IS NULL",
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
                         UPDATE nodes SET status = 'OPEN', claimed_by = NULL, lease_expires_at = NULL
                         WHERE node_id IN (SELECT node_id FROM locked)",
                    )
                    .bind(&member)
                    .bind(&agents)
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
    async fn create_github_flow(
        &self,
        state_hash: &str,
        verifier: &str,
        now: f64,
        expires_at: f64,
    ) -> Result<(), DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        sqlx::query("DELETE FROM github_flows WHERE expires_at <= $1")
            .bind(now)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO github_flows(state_hash, verifier, expires_at) VALUES($1, $2, $3)",
        )
        .bind(state_hash)
        .bind(verifier)
        .bind(expires_at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn consume_github_flow(
        &self,
        state_hash: &str,
        now: f64,
    ) -> Result<Option<String>, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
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

    async fn create_github_session(
        &self,
        session_hash: &str,
        github_id: i64,
        login: &str,
        now: f64,
        expires_at: f64,
    ) -> Result<(), DataError> {
        let mut tx = self.pool.begin_read_write().await?;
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

    async fn activate_github_devices(
        &self,
        session_hash: &str,
        member: &GitHubMemberRecord,
        devices: &[DeviceEnrollment],
        now: f64,
    ) -> Result<(), DataError> {
        let mut tx = self.pool.begin_read_write().await?;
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
                sqlx::query(
                    "DELETE FROM github_devices WHERE github_id=$1 AND name=$2 AND role=$3",
                )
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

    async fn delete_github_session(&self, session_hash: &str) -> Result<bool, DataError> {
        let started = Instant::now();
        let mut tx = self.pool.begin_read_write().await?;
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

    async fn list_github_devices(
        &self,
        github_id: i64,
    ) -> Result<Vec<GitHubDeviceSummary>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let rows = sqlx::query(
            "SELECT id, name, role FROM github_devices WHERE github_id = $1 ORDER BY id",
        )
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

    async fn revoke_github_device(
        &self,
        session: Option<&str>,
        github_id: i64,
        device_id: i64,
        actor: &str,
        member_id: &str,
        now: f64,
    ) -> Result<(), DataError> {
        let mut tx = self.pool.begin_read_write().await?;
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

    async fn create_github_device(
        &self,
        github_id: i64,
        name: &str,
        role: &str,
        token_hash: &str,
    ) -> Result<(), DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        create_github_device_tx(&mut tx, github_id, name, role, token_hash).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn record_github_audit(
        &self,
        actor: &str,
        action: &str,
        github_id: Option<i64>,
        member_id: Option<&str>,
        now: f64,
    ) -> Result<(), DataError> {
        let mut tx = self.pool.begin_read_write().await?;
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

    async fn delete_github_device(
        &self,
        github_id: i64,
        name: &str,
        role: &str,
    ) -> Result<bool, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let result = sqlx::query(
            "DELETE FROM github_devices WHERE github_id = $1 AND name = $2 AND role = $3",
        )
        .bind(github_id)
        .bind(name)
        .bind(role)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(result.rows_affected() > 0)
    }

    async fn release_github_device_replacement(
        &self,
        github_id: i64,
        name: &str,
        role: &str,
        now: f64,
    ) -> Result<(), DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        release_github_device_replacement_tx(&mut tx, github_id, name, role, now).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn github_request_member(&self, github_id: i64) -> Result<Option<String>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let value = sqlx::query("SELECT member_id FROM github_requests WHERE github_id = $1")
            .bind(github_id)
            .fetch_optional(&mut *tx)
            .await?
            .map(|r| r.try_get("member_id"))
            .transpose()?;
        tx.commit().await?;
        Ok(value)
    }

    async fn publish_global_notice(
        &self,
        params: &PublishNoticeDbParams,
    ) -> Result<SiteNoticeRecord, DataError> {
        let started = Instant::now();
        let mut tx = self.pool.begin_read_write().await?;
        let existing = sqlx::query(
            "SELECT id, publisher, request_key, audience, body, level, public, action, task_id, \
                    created_at, starts_at, expires_at, deadline \
             FROM global_notices WHERE publisher = $1 AND request_key = $2",
        )
        .bind(&params.publisher)
        .bind(&params.request_key)
        .fetch_optional(&mut *tx)
        .await?;

        let start = params.starts_at.unwrap_or_else(|| match existing.as_ref() {
            Some(r) => r.try_get::<f64, _>("created_at").unwrap_or(params.now),
            None => params.now,
        });
        let deadline = if params.action == "pause" && params.deadline.is_none() {
            Some(match params.expires_at {
                Some(exp) => (start + 300.0).min(exp),
                None => start + 300.0,
            })
        } else {
            params.deadline
        };

        if let Some(prev_row) = existing {
            let prev = decode_notice_row(&prev_row)?;
            let same = prev.audience == params.audience
                && prev.level == params.level
                && prev.public == params.public
                && prev.body == params.body
                && prev.action == params.action
                && prev.task_id == params.task_id
                && prev.starts_at == start
                && prev.expires_at == params.expires_at
                && prev.deadline == deadline;
            if !same {
                return Err(DataError::Conflict(
                    "request_key already used for another notice".into(),
                ));
            }
            tx.commit().await?;
            return Ok(prev);
        }

        if params.expires_at.is_some_and(|exp| exp <= start)
            || deadline.is_some_and(|dl| {
                !matches!(params.action.as_str(), "pause" | "focus")
                    || dl < start
                    || params.expires_at.is_some_and(|exp| dl > exp)
            })
        {
            return Err(DataError::Conflict("invalid notice time window".into()));
        }

        let public_flag = if params.public { 1_i32 } else { 0_i32 };
        let inserted = sqlx::query(
            "INSERT INTO global_notices \
             (publisher, request_key, audience, body, level, public, action, task_id, \
              starts_at, expires_at, deadline, created_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12) \
             RETURNING id, publisher, request_key, audience, body, level, public, action, task_id, \
                       created_at, starts_at, expires_at, deadline",
        )
        .bind(&params.publisher)
        .bind(&params.request_key)
        .bind(&params.audience)
        .bind(&params.body)
        .bind(&params.level)
        .bind(public_flag)
        .bind(&params.action)
        .bind(&params.task_id)
        .bind(start)
        .bind(params.expires_at)
        .bind(deadline)
        .bind(params.now)
        .fetch_one(&mut *tx)
        .await?;
        let notice = decode_notice_row(&inserted)?;

        let mut capped_nodes_count: usize = 0;
        if params.action != "inform" {
            if let Some(dl) = deadline {
                let active = params.expires_at.is_none_or(|exp| params.now < exp);
                if active && start <= params.now {
                    let cutoff = dl + HANDOFF_GRACE_SECONDS;
                    sqlx::query(
                        "UPDATE exploration_grants SET handoff_until = $1 \
                         WHERE handoff_until > $1 AND (work_id, epoch) IN ( \
                             SELECT work_id, epoch FROM explorations \
                             WHERE status = 'LEASED' AND expires_at >= $2 \
                               AND ($3::text IS NULL OR task_id != $3) \
                         )",
                    )
                    .bind(cutoff)
                    .bind(dl)
                    .bind(&params.task_id)
                    .execute(&mut *tx)
                    .await?;
                    // Lock affected nodes in ascending node_id order to stay deadlock-free
                    // with Phase 3's ORDER BY node_id ASC FOR UPDATE locking discipline.
                    let locked_node_ids: Vec<String> = sqlx::query(
                        "SELECT node_id FROM nodes \
                         WHERE status = 'LEASED' AND lease_expires_at > $1 \
                           AND ($2::text IS NULL OR task_id != $2) \
                         ORDER BY node_id ASC FOR UPDATE",
                    )
                    .bind(dl)
                    .bind(&params.task_id)
                    .fetch_all(&mut *tx)
                    .await?
                    .iter()
                    .map(|r| r.try_get("node_id"))
                    .collect::<Result<Vec<_>, _>>()?;
                    capped_nodes_count = locked_node_ids.len();
                    if !locked_node_ids.is_empty() {
                        sqlx::query(
                            "UPDATE nodes SET lease_expires_at = $1 WHERE node_id = ANY($2)",
                        )
                        .bind(dl)
                        .bind(&locked_node_ids)
                        .execute(&mut *tx)
                        .await?;
                    }
                    sqlx::query(
                        "UPDATE explorations SET expires_at = $1 \
                         WHERE status = 'LEASED' AND expires_at > $1 \
                           AND ($2::text IS NULL OR task_id != $2)",
                    )
                    .bind(dl)
                    .bind(&params.task_id)
                    .execute(&mut *tx)
                    .await?;
                }
            }
        }
        tx.commit().await?;
        if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
            let ev =
                CheckpointEvent::new("data", "planner_policy", "planner.policy_or_notice.done")
                    .outcome(CheckpointOutcome::Ok)
                    .elapsed_ms(started.elapsed().as_secs_f64() * 1000.0)
                    .task_id(params.task_id.as_deref())
                    .member_id(Some(params.publisher.as_str()))
                    .detail_kv("action", json!(params.action))
                    .detail_kv("notice_id", json!(notice.id))
                    .detail_kv("capped_nodes_count", json!(capped_nodes_count));
            tracing::info!(
                target: CHECKPOINT_TARGET,
                checkpoint_json = %ev.to_json_line()
            );
        }
        Ok(notice)
    }

    async fn revoke_global_notice(
        &self,
        notice_id: i64,
        publisher: &str,
        now: f64,
    ) -> Result<i64, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let row = sqlx::query("SELECT action FROM global_notices WHERE id = $1")
            .bind(notice_id)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(row) = row else {
            return Err(DataError::NotFound(notice_id.to_string()));
        };
        let action: String = row.try_get("action")?;
        if action != "inform" {
            return Err(DataError::Conflict(
                "publish a normal generation to resume dispatch".into(),
            ));
        }
        sqlx::query(
            "UPDATE global_notices SET revoked_at = $1, revoked_by = $2 \
             WHERE id = $3 AND revoked_at IS NULL",
        )
        .bind(now)
        .bind(publisher)
        .bind(notice_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(notice_id)
    }
}

pub(crate) fn binding_roles(
    role: &str,
    stored: &[String],
    requested: &[String],
) -> Result<Vec<String>, DataError> {
    if !matches!(role, "planner" | "prover") || stored != [role] {
        return Err(DataError::NotFound(
            "invite role is no longer available".into(),
        ));
    }
    let (_, mut roles) = resolve_redeemed_roles(role, (!requested.is_empty()).then_some(requested))
        .map_err(|e| match e {
            DomainError::Forbidden(msg) => DataError::NotFound(msg),
            other => DataError::Conflict(other.to_string()),
        })?;
    roles.sort();
    Ok(roles)
}

async fn eligible(
    tx: &mut PgConnection,
    hash: &str,
    members: &LegacyMembers,
    now: f64,
) -> Result<(String, Vec<String>), DataError> {
    let deadline: Option<f64> =
        sqlx::query_scalar("SELECT legacy_deadline FROM github_policy WHERE singleton=1 FOR SHARE")
            .fetch_optional(&mut *tx)
            .await?
            .flatten();
    if deadline.is_some_and(|d| d <= now) {
        return Err(DataError::NotFound("legacy migration window closed".into()));
    }
    let denied =
        || DataError::NotFound("an active named non-admin member token is required".into());
    let (member, roles) = if let Some(entry) = members.get(hash) {
        entry.clone()
    } else {
        let (member, raw): (String, String) = sqlx::query_as(
            "SELECT member_id,roles
             FROM member_tokens
             WHERE token_hash=$1 AND revoked_at IS NULL FOR SHARE",
        )
        .bind(hash)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(denied)?;
        (member, decode_roles_json(&raw)?)
    };
    if member.is_empty() {
        return Err(denied());
    }
    Ok((member, migration_roles(&roles).ok_or_else(denied)?))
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
async fn release_issuer(
    tx: &mut PgConnection,
    issuer_hash: &str,
    now: f64,
) -> Result<(), DataError> {
    let agents: Vec<String> = sqlx::query_scalar(
        "SELECT agent_id FROM prover_instances
         WHERE issuer_hash = $1
         ORDER BY member_id ASC, slot ASC FOR UPDATE",
    )
    .bind(issuer_hash)
    .fetch_all(&mut *tx)
    .await?;
    if !agents.is_empty() {
        sqlx::query(
            "UPDATE prover_instances SET session_hash = NULL, issuer_hash = NULL
             WHERE agent_id = ANY($1)",
        )
        .bind(&agents)
        .execute(&mut *tx)
        .await?;
        release_agents_nodes_then_sessions(tx, &agents, now).await?;
    }
    Ok(())
}
