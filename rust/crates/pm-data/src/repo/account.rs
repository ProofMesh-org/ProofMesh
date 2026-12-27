//! PostgreSQL 16 repositories for schema migration handover, Prover instances,
//! Personal Access Tokens (`pmt_`), GitHub Web sessions/members, global notices,
//! and maintenance state.

use super::PgRepositories;
use crate::DataError;
use async_trait::async_trait;
use pm_domain::*;
use serde_json::json;
use sqlx::{PgConnection, Row};
use std::collections::BTreeMap;
use std::time::Instant;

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
    async fn admin_node(&self, node_id: &str) -> Result<AdminNodeDetail, DataError>;
    async fn correct_contributor(
        &self,
        node_id: &str,
        actor: &str,
        input: ContributorCorrection,
    ) -> Result<ContributorCorrectionResult, DataError>;

    // Maintenance (/api/admin/settings / host_drain)
    async fn set_maintenance(&self, enabled: bool, now: f64)
        -> Result<MaintenanceState, DataError>;

    /// Read-only probe of the emergency `host_maintenance` switch (#806).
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
        issuer_hash: &str,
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

    // Personal Access Tokens (/api/me/tokens*, /api/admin/tokens*)
    async fn provision_device_member(
        &self,
        github_id: i64,
        login: &str,
        reserved: &[String],
        open_registration: bool,
        now: f64,
    ) -> Result<Option<(String, Vec<String>)>, DataError>;
    async fn create_device_tokens(
        &self,
        github_id: i64,
        grants: &[String],
        tokens: &[InsertPatParams],
        max_active: i64,
    ) -> Result<(), DataError>;
    async fn create_member_token(
        &self,
        params: &InsertPatParams,
        max_active: i64,
    ) -> Result<MemberPatRecord, DataError>;
    async fn list_member_tokens_for_member(
        &self,
        member_id: &str,
        now: f64,
    ) -> Result<Vec<MemberPatRecord>, DataError>;
    async fn revoke_own_member_token(
        &self,
        member_id: &str,
        token_id: &str,
        now: f64,
    ) -> Result<MemberPatRecord, DataError>;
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
    async fn demote_tokens_for_quarantined_worker(
        &self,
        worker_id: &str,
        member_id_hint: Option<&str>,
        now: f64,
    ) -> Result<usize, DataError> {
        let _ = (worker_id, member_id_hint, now);
        Ok(0)
    }
    async fn demote_tokens_by_participant_worker_id(
        &self,
        worker_id: &str,
        now: f64,
    ) -> Result<usize, DataError> {
        self.demote_tokens_for_quarantined_worker(worker_id, None, now)
            .await
    }

    // GitHub Web OAuth flows, sessions & membership (/auth/github/*, /api/admin/github)
    async fn manage_github(
        &self,
        action: GitHubManagement,
        now: f64,
    ) -> Result<serde_json::Value, DataError>;
    async fn github_activity(
        &self,
        member: &str,
        now: f64,
    ) -> Result<(serde_json::Value, Vec<serde_json::Value>), DataError>;
    /// Aggregate internal contribution credits from `internal_score_events`
    /// (`DEC-07` Option A, `C-045`, `SEAM-04`).
    async fn member_internal_credits(
        &self,
        member: &str,
    ) -> Result<Option<serde_json::Value>, DataError> {
        let _ = member;
        Ok(None)
    }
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
    async fn create_github_device_flow(
        &self,
        handle_hash: &str,
        record: &PendingDeviceFlowRecord,
        now: f64,
    ) -> Result<(), DataError>;
    async fn take_github_device_flow(
        &self,
        handle_hash: &str,
        now: f64,
    ) -> Result<Option<PendingDeviceFlowRecord>, DataError>;
    async fn restore_github_device_flow(
        &self,
        handle_hash: &str,
        record: &PendingDeviceFlowRecord,
    ) -> Result<(), DataError>;
    #[allow(clippy::too_many_arguments)]
    async fn create_github_session(
        &self,
        session_hash: &str,
        github_id: i64,
        login: &str,
        reserved_members: &[String],
        open_registration: bool,
        now: f64,
        expires_at: f64,
    ) -> Result<(), DataError>;
    async fn delete_github_session(&self, session_hash: &str) -> Result<bool, DataError>;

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

async fn isolate_tx_search_path(tx: &mut PgConnection) -> Result<(), DataError> {
    let active_schema: Option<String> = sqlx::query_scalar("SELECT current_schema()::text")
        .fetch_one(&mut *tx)
        .await?;
    let Some(active_schema) = active_schema else {
        return Err(DataError::Query(
            "PostgreSQL session has no active current_schema()".into(),
        ));
    };
    sqlx::query("SELECT pg_catalog.set_config('search_path', pg_catalog.quote_ident($1), true)")
        .bind(&active_schema)
        .execute(&mut *tx)
        .await?;
    Ok(())
}

#[async_trait]
impl SchemaMigrationRepository for PgRepositories {
    async fn list_recorded_migrations(&self) -> Result<Vec<RecordedMigrationRecord>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        isolate_tx_search_path(&mut tx).await?;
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
        isolate_tx_search_path(&mut tx).await?;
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

/// Canonical schema-scoped, case-insensitive advisory lock serializing all
/// member PAT creations, revocations, trust updates, GitHub role changes, and
/// quarantine demotions (`SEAM-02`, `C-046`, `BLIND-J1B-01`).
pub(super) async fn lock_member_pat(
    tx: &mut PgConnection,
    member_id: &str,
) -> Result<(), DataError> {
    sqlx::query(
        "SELECT pg_advisory_xact_lock(
             hashtext('pm_member_pat'),
             hashtext(current_schema() || ':' || lower($1))
         )",
    )
    .bind(member_id)
    .execute(tx)
    .await?;
    Ok(())
}

async fn ensure_prover_slots(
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

async fn fetch_prover_slots(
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

/// Release leased `nodes` and active `contribution_sessions` in the canonical
/// lock order `nodes (node_id ASC)` -> `contribution_sessions (session_id ASC)`.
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
         UPDATE nodes SET status = 'OPEN', lease_released_at = LEAST(lease_expires_at, $2),
                          claimed_by = NULL, lease_expires_at = NULL,
                          initial_activity_deadline_at = NULL, session_deadline_at = NULL,
                          max_verify_attempts = NULL, token_budget = NULL, verify_attempts_used = 0
         WHERE node_id IN (SELECT node_id FROM locked)
         RETURNING node_id",
    )
    .bind(agent_ids)
    .bind(now)
    .fetch_all(&mut *tx)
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

fn decode_roles_json(raw: &str) -> Result<Vec<String>, DataError> {
    serde_json::from_str::<Vec<String>>(raw)
        .map_err(|e| DataError::Decode(format!("invalid roles JSON: {e}")))
}

fn decode_pat_row(r: &sqlx::postgres::PgRow, now: f64) -> Result<MemberPatRecord, DataError> {
    let roles_raw: String = r.try_get("roles")?;
    let roles = decode_roles_json(&roles_raw)?;
    let revoked_at: Option<f64> = r.try_get("revoked_at")?;
    let expires_at: Option<f64> = r.try_get("expires_at")?;
    let active = revoked_at.is_none() && expires_at.is_none_or(|exp| exp > now);
    Ok(MemberPatRecord {
        token_id: r.try_get("token_id")?,
        token_hint: r.try_get("token_hint")?,
        label: r.try_get("label")?,
        member_id: r.try_get("member_id")?,
        role: r.try_get("role")?,
        roles,
        created_at: r.try_get("created_at")?,
        expires_at,
        revoked_at,
        last_used_at: r.try_get("last_used_at")?,
        active,
    })
}

fn decode_token_row(
    r: &sqlx::postgres::PgRow,
    now: f64,
) -> Result<AdminMemberTokenRecord, DataError> {
    let pat = decode_pat_row(r, now)?;
    let participant_worker_id = if pat.roles.iter().any(|role| is_verifier_role(role)) && pat.active
    {
        r.try_get("participant_worker_id")?
    } else {
        None
    };
    Ok(AdminMemberTokenRecord {
        participant_worker_id,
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

// ---------------------------------------------------------------------------
// AccountAdminRepository for PgRepositories
// ---------------------------------------------------------------------------

#[async_trait]
impl AccountAdminRepository for PgRepositories {
    async fn admin_node(&self, node_id: &str) -> Result<AdminNodeDetail, DataError> {
        attribution::detail(self, node_id).await
    }

    async fn correct_contributor(
        &self,
        node_id: &str,
        actor: &str,
        input: ContributorCorrection,
    ) -> Result<ContributorCorrectionResult, DataError> {
        attribution::correct(self, node_id, actor, input).await
    }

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
        issuer_hash: &str,
        slot: i32,
        default_agent_id: &str,
        new_session_hash: &str,
        now: f64,
    ) -> Result<String, DataError> {
        prover::prover_attach(
            self,
            member_id,
            issuer_hash,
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

    async fn provision_device_member(
        &self,
        github_id: i64,
        login: &str,
        reserved: &[String],
        open_registration: bool,
        now: f64,
    ) -> Result<Option<(String, Vec<String>)>, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        auth::provision_github_member(&mut tx, github_id, login, reserved, open_registration, now)
            .await?;
        let Some((member, raw)): Option<(String, String)> =
            sqlx::query_as("SELECT member_id, roles FROM github_members WHERE github_id=$1")
                .bind(github_id)
                .fetch_optional(&mut *tx)
                .await?
        else {
            tx.commit().await?;
            return Ok(None);
        };
        let grants = serde_json::from_str(&raw).map_err(|e| DataError::Decode(e.to_string()))?;
        tx.commit().await?;
        Ok(Some((member, grants)))
    }
    async fn create_device_tokens(
        &self,
        github_id: i64,
        grants: &[String],
        tokens: &[InsertPatParams],
        max_active: i64,
    ) -> Result<(), DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        // A role change or removal between profile lookup and issuance invalidates the batch.
        let (member, raw): (String, String) = sqlx::query_as(
            "SELECT member_id, roles FROM github_members WHERE github_id=$1 FOR SHARE",
        )
        .bind(github_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(DataError::InvalidGitHubSession)?;
        let current: Vec<String> =
            serde_json::from_str(&raw).map_err(|e| DataError::Decode(e.to_string()))?;
        if current.is_empty() || current != grants || tokens.iter().any(|p| p.member_id != member) {
            return Err(DataError::InvalidGitHubSession);
        }
        for params in tokens {
            members::insert_pat(&mut tx, params, max_active).await?;
        }
        tx.commit().await?;
        Ok(())
    }
    async fn create_member_token(
        &self,
        params: &InsertPatParams,
        max_active: i64,
    ) -> Result<MemberPatRecord, DataError> {
        members::create_member_token(self, params, max_active).await
    }

    async fn list_member_tokens_for_member(
        &self,
        member_id: &str,
        now: f64,
    ) -> Result<Vec<MemberPatRecord>, DataError> {
        members::list_member_tokens_for_member(self, member_id, now).await
    }

    async fn revoke_own_member_token(
        &self,
        member_id: &str,
        token_id: &str,
        now: f64,
    ) -> Result<MemberPatRecord, DataError> {
        members::revoke_own_member_token(self, member_id, token_id, now).await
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

    async fn demote_tokens_for_quarantined_worker(
        &self,
        worker_id: &str,
        member_id_hint: Option<&str>,
        now: f64,
    ) -> Result<usize, DataError> {
        members::demote_tokens_for_quarantined_worker(self, worker_id, member_id_hint, now).await
    }

    async fn demote_tokens_by_participant_worker_id(
        &self,
        worker_id: &str,
        now: f64,
    ) -> Result<usize, DataError> {
        members::demote_tokens_for_quarantined_worker(self, worker_id, None, now).await
    }

    async fn github_activity(
        &self,
        member: &str,
        now: f64,
    ) -> Result<(serde_json::Value, Vec<serde_json::Value>), DataError> {
        auth::github_activity(self, member, now).await
    }

    async fn member_internal_credits(
        &self,
        member: &str,
    ) -> Result<Option<serde_json::Value>, DataError> {
        auth::member_internal_credits(self, member).await
    }

    async fn manage_github(
        &self,
        action: GitHubManagement,
        now: f64,
    ) -> Result<serde_json::Value, DataError> {
        auth::manage_github(self, action, now).await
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

    async fn create_github_device_flow(
        &self,
        handle_hash: &str,
        record: &PendingDeviceFlowRecord,
        now: f64,
    ) -> Result<(), DataError> {
        auth::create_github_device_flow(self, handle_hash, record, now).await
    }

    async fn take_github_device_flow(
        &self,
        handle_hash: &str,
        now: f64,
    ) -> Result<Option<PendingDeviceFlowRecord>, DataError> {
        auth::take_github_device_flow(self, handle_hash, now).await
    }

    async fn restore_github_device_flow(
        &self,
        handle_hash: &str,
        record: &PendingDeviceFlowRecord,
    ) -> Result<(), DataError> {
        auth::restore_github_device_flow(self, handle_hash, record).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn create_github_session(
        &self,
        session_hash: &str,
        github_id: i64,
        login: &str,
        reserved_members: &[String],
        open_registration: bool,
        now: f64,
        expires_at: f64,
    ) -> Result<(), DataError> {
        auth::create_github_session(
            self,
            session_hash,
            github_id,
            login,
            reserved_members,
            open_registration,
            now,
            expires_at,
        )
        .await
    }

    async fn delete_github_session(&self, session_hash: &str) -> Result<bool, DataError> {
        auth::delete_github_session(self, session_hash).await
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

pub(crate) use auth::member_removed;

mod attribution;
mod auth;
mod members;
mod notices;
mod prover;
