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

    /// Read-only probe of the emergency `host_maintenance` switch (#806).
    /// Defaults to off for lightweight repositories without maintenance state.
    async fn maintenance_enabled(&self) -> Result<bool, DataError> {
        Ok(false)
    }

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
    let released_node_ids: Vec<String> = sqlx::query_scalar(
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
    .bind(agent_ids)
    .fetch_all(&mut *tx)
    .await?;
    crate::summary_changes::touch_node_summary_changes(tx, &released_node_ids).await?;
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
    Ok((released_node_ids.len() as u64, sessions_res.rows_affected()))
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

    async fn maintenance_enabled(&self) -> Result<bool, DataError> {
        let enabled: Option<i32> =
            sqlx::query_scalar("SELECT enabled FROM host_maintenance WHERE singleton = 1")
                .fetch_optional(self.pool.pool())
                .await?;
        Ok(enabled.unwrap_or(0) != 0)
    }

    async fn prover_snapshot_raw(
        &self,
        member_id: &str,
        default_agent_id: &str,
        activity: bool,
        now: f64,
    ) -> Result<ProverSnapshotRaw, DataError> {
        prover::prover_snapshot_raw(self, member_id, default_agent_id, activity, now).await
    }

    async fn prover_configure(
        &self,
        member_id: &str,
        cmd: &ProverConfigureCommand,
        default_agent_id: &str,
        new_agent_ids: &[String],
    ) -> Result<(), DataError> {
        prover::prover_configure(self, member_id, cmd, default_agent_id, new_agent_ids).await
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
        prover::prover_attach(
            self,
            member_id,
            issuer,
            slot,
            default_agent_id,
            new_session_hash,
            now,
        )
        .await
    }

    async fn prover_session_hash(
        &self,
        member_id: &str,
        agent_id: &str,
    ) -> Result<Option<Option<String>>, DataError> {
        prover::prover_session_hash(self, member_id, agent_id).await
    }

    async fn prover_revoke(
        &self,
        member_id: &str,
        agent_id: &str,
        expected_session_hash: &str,
        now: f64,
    ) -> Result<(), DataError> {
        prover::prover_revoke(self, member_id, agent_id, expected_session_hash, now).await
    }

    async fn prover_pulse(
        &self,
        session_hash: &str,
        disconnect: bool,
        now: f64,
    ) -> Result<ProverPulseResult, DataError> {
        prover::prover_pulse(self, session_hash, disconnect, now).await
    }

    async fn create_invite(&self, params: &InsertInviteParams) -> Result<InviteRecord, DataError> {
        members::create_invite(self, params).await
    }

    async fn list_invites(&self, now: f64) -> Result<Vec<InviteRecord>, DataError> {
        members::list_invites(self, now).await
    }

    async fn revoke_invite(&self, invite_id: &str, now: f64) -> Result<InviteRecord, DataError> {
        members::revoke_invite(self, invite_id, now).await
    }

    async fn join_github(
        &self,
        params: &GitHubJoinParams,
        reserved_members: &[String],
    ) -> Result<GitHubMembership, DataError> {
        members::join_github(self, params, reserved_members).await
    }

    async fn redeem_invite(
        &self,
        params: &RedeemInviteDbParams,
    ) -> Result<RedeemInviteDbResult, DataError> {
        members::redeem_invite(self, params).await
    }

    async fn list_member_tokens(&self, now: f64) -> Result<Vec<AdminMemberTokenRecord>, DataError> {
        members::list_member_tokens(self, now).await
    }

    async fn get_member_token(
        &self,
        token_id: &str,
        now: f64,
    ) -> Result<Option<AdminMemberTokenRecord>, DataError> {
        members::get_member_token(self, token_id, now).await
    }

    async fn revoke_member_token(
        &self,
        token_id: &str,
        now: f64,
    ) -> Result<AdminMemberTokenRecord, DataError> {
        members::revoke_member_token(self, token_id, now).await
    }

    async fn set_member_token_trusted(
        &self,
        token_id: &str,
        trusted: bool,
        now: f64,
    ) -> Result<AdminMemberTokenRecord, DataError> {
        members::set_member_token_trusted(self, token_id, trusted, now).await
    }

    async fn promote_github_verifier(
        &self,
        actor: &str,
        input: &PromoteGitHubVerifier,
        now: f64,
    ) -> Result<u64, DataError> {
        auth::promote_github_verifier(self, actor, input, now).await
    }

    async fn github_activity(
        &self,
        member: &str,
        setup: bool,
        now: f64,
        stale: f64,
    ) -> Result<(serde_json::Value, Vec<serde_json::Value>), DataError> {
        auth::github_activity(self, member, setup, now, stale).await
    }

    async fn request_binding(
        &self,
        session: &str,
        hash: &str,
        request_id: &str,
        members: &LegacyMembers,
        now: f64,
    ) -> Result<(), DataError> {
        auth::request_binding(self, session, hash, request_id, members, now).await
    }

    async fn manage_github(
        &self,
        actor: &str,
        action: GitHubManagement,
        members: &LegacyMembers,
        now: f64,
    ) -> Result<serde_json::Value, DataError> {
        auth::manage_github(self, actor, action, members, now).await
    }
    async fn create_github_flow(
        &self,
        state_hash: &str,
        verifier: &str,
        now: f64,
        expires_at: f64,
    ) -> Result<(), DataError> {
        auth::create_github_flow(self, state_hash, verifier, now, expires_at).await
    }

    async fn consume_github_flow(
        &self,
        state_hash: &str,
        now: f64,
    ) -> Result<Option<String>, DataError> {
        auth::consume_github_flow(self, state_hash, now).await
    }

    async fn create_github_session(
        &self,
        session_hash: &str,
        github_id: i64,
        login: &str,
        now: f64,
        expires_at: f64,
    ) -> Result<(), DataError> {
        auth::create_github_session(self, session_hash, github_id, login, now, expires_at).await
    }

    async fn activate_github_devices(
        &self,
        session_hash: &str,
        member: &GitHubMemberRecord,
        devices: &[DeviceEnrollment],
        now: f64,
    ) -> Result<(), DataError> {
        auth::activate_github_devices(self, session_hash, member, devices, now).await
    }

    async fn delete_github_session(&self, session_hash: &str) -> Result<bool, DataError> {
        auth::delete_github_session(self, session_hash).await
    }

    async fn list_github_devices(
        &self,
        github_id: i64,
    ) -> Result<Vec<GitHubDeviceSummary>, DataError> {
        auth::list_github_devices(self, github_id).await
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
        auth::revoke_github_device(self, session, github_id, device_id, actor, member_id, now).await
    }

    async fn create_github_device(
        &self,
        github_id: i64,
        name: &str,
        role: &str,
        token_hash: &str,
    ) -> Result<(), DataError> {
        auth::create_github_device(self, github_id, name, role, token_hash).await
    }

    async fn record_github_audit(
        &self,
        actor: &str,
        action: &str,
        github_id: Option<i64>,
        member_id: Option<&str>,
        now: f64,
    ) -> Result<(), DataError> {
        auth::record_github_audit(self, actor, action, github_id, member_id, now).await
    }

    async fn delete_github_device(
        &self,
        github_id: i64,
        name: &str,
        role: &str,
    ) -> Result<bool, DataError> {
        auth::delete_github_device(self, github_id, name, role).await
    }

    async fn release_github_device_replacement(
        &self,
        github_id: i64,
        name: &str,
        role: &str,
        now: f64,
    ) -> Result<(), DataError> {
        auth::release_github_device_replacement(self, github_id, name, role, now).await
    }

    async fn github_request_member(&self, github_id: i64) -> Result<Option<String>, DataError> {
        auth::github_request_member(self, github_id).await
    }

    async fn publish_global_notice(
        &self,
        params: &PublishNoticeDbParams,
    ) -> Result<SiteNoticeRecord, DataError> {
        notices::publish_global_notice(self, params).await
    }

    async fn revoke_global_notice(
        &self,
        notice_id: i64,
        publisher: &str,
        now: f64,
    ) -> Result<i64, DataError> {
        notices::revoke_global_notice(self, notice_id, publisher, now).await
    }
}

fn binding_roles(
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

pub(crate) use auth::member_removed;

mod auth;
mod members;
mod notices;
mod prover;
