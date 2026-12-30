//! PostgreSQL 16 repositories for schema migration handover, Prover instances,
//! Personal Access Tokens (`pmt_`), GitHub Web sessions/members, global notices,
//! and maintenance state.

mod admin;
mod attribution;
mod auth;
mod members;
mod migrations;
mod notices;
mod prover;
mod prover_sessions;
mod revocation;
mod sessions;

use super::PgRepositories;
use crate::DataError;
use async_trait::async_trait;
use pm_domain::*;
use serde_json::json;
use sqlx::{PgConnection, Row};
use std::collections::BTreeMap;
use std::time::Instant;

pub(crate) use auth::member_removed;
use prover_sessions::{
    ensure_prover_slots, fetch_prover_slots, release_agents_nodes_then_sessions,
    release_prover_agent_tx,
};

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
