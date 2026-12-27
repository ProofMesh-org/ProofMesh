use super::*;
use async_trait::async_trait;
use sqlx::Row;

/// Outcome of resolving a dynamic `member_tokens` credential.
///
/// Distinguishes permanently invalid tokens (unknown hash, revoked, or expired —
/// which can never become valid again and are safe to negative-cache briefly)
/// from active tokens whose member currently lacks overlapping roles (which an
/// administrator can restore at any time and therefore must never be
/// negative-cached).
#[derive(Debug, Clone, PartialEq)]
pub enum MemberTokenLookup {
    Active(MemberTokenRecord),
    PermanentlyInvalid,
    MemberDisabled,
}

#[async_trait]
pub trait AuthRepository: Send + Sync {
    async fn member_token(
        &self,
        token_hash: &str,
        now: f64,
    ) -> Result<Option<MemberTokenRecord>, DataError>;
    async fn member_token_lookup(
        &self,
        token_hash: &str,
        now: f64,
    ) -> Result<MemberTokenLookup, DataError> {
        match self.member_token(token_hash, now).await? {
            Some(record) => Ok(MemberTokenLookup::Active(record)),
            None => Ok(MemberTokenLookup::PermanentlyInvalid),
        }
    }
    async fn touch_member_token_last_used(
        &self,
        _token_hash: &str,
        _now: f64,
        _min_interval_secs: f64,
    ) -> Result<(), DataError> {
        Ok(())
    }
    async fn github_member(&self, member_id: &str)
        -> Result<Option<GitHubMemberRecord>, DataError>;
    async fn github_session(
        &self,
        session_hash: &str,
        now: f64,
    ) -> Result<Option<GitHubSessionRecord>, DataError>;
    async fn prover_instance(
        &self,
        session_hash: &str,
    ) -> Result<Option<ProverInstanceRecord>, DataError>;
}

#[async_trait]
impl AuthRepository for PgRepositories {
    async fn member_token(
        &self,
        token_hash: &str,
        now: f64,
    ) -> Result<Option<MemberTokenRecord>, DataError> {
        match self.member_token_lookup(token_hash, now).await? {
            MemberTokenLookup::Active(record) => Ok(Some(record)),
            MemberTokenLookup::PermanentlyInvalid | MemberTokenLookup::MemberDisabled => Ok(None),
        }
    }
    async fn member_token_lookup(
        &self,
        token_hash: &str,
        now: f64,
    ) -> Result<MemberTokenLookup, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let row = sqlx::query(MEMBER_TOKEN)
            .bind(token_hash)
            .bind(now)
            .fetch_optional(&mut *tx)
            .await?;
        tx.commit().await?;
        let Some(row) = row else {
            return Ok(MemberTokenLookup::PermanentlyInvalid);
        };
        let mut record = MemberTokenRecord::decode(&row)?;
        let member_roles_raw: Option<String> = row.try_get("member_roles")?;
        if let Some(raw) = member_roles_raw {
            let member_roles: Vec<String> = serde_json::from_str(&raw)
                .map_err(|e| DataError::Decode(format!("member_roles: {e}")))?;
            let intersected = pm_domain::effective_token_roles(&record.roles, &member_roles);
            if intersected.is_empty() {
                return Ok(MemberTokenLookup::MemberDisabled);
            }
            record.role = intersected
                .iter()
                .find(|r| !pm_domain::is_verifier_role(r))
                .or_else(|| intersected.first())
                .cloned()
                .unwrap_or_default();
            record.roles = intersected;
        }
        Ok(MemberTokenLookup::Active(record))
    }
    async fn touch_member_token_last_used(
        &self,
        token_hash: &str,
        now: f64,
        min_interval_secs: f64,
    ) -> Result<(), DataError> {
        let threshold = now - min_interval_secs;
        let mut tx = self.pool.begin_read_write().await?;
        sqlx::query(
            "UPDATE member_tokens
             SET last_used_at = $2
             WHERE token_hash = $1
               AND revoked_at IS NULL
               AND (last_used_at IS NULL OR last_used_at < $3)",
        )
        .bind(token_hash)
        .bind(now)
        .bind(threshold)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }
    async fn github_member(
        &self,
        member_id: &str,
    ) -> Result<Option<GitHubMemberRecord>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let value = optional(&mut tx, sqlx::query(GITHUB_MEMBER).bind(member_id)).await?;
        tx.commit().await?;
        Ok(value)
    }
    async fn github_session(
        &self,
        session_hash: &str,
        now: f64,
    ) -> Result<Option<GitHubSessionRecord>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let value = optional(
            &mut tx,
            sqlx::query(GITHUB_SESSION).bind(session_hash).bind(now),
        )
        .await?;
        tx.commit().await?;
        Ok(value)
    }
    async fn prover_instance(
        &self,
        session_hash: &str,
    ) -> Result<Option<ProverInstanceRecord>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let value = optional(&mut tx, sqlx::query(PROVER_INSTANCE).bind(session_hash)).await?;
        tx.commit().await?;
        Ok(value)
    }
}

const MEMBER_TOKEN: &str = "
SELECT t.token_id, t.member_id, t.role, t.roles, t.label, t.created_at, t.expires_at,
       t.last_used_at, m.roles AS member_roles
FROM member_tokens t
LEFT JOIN github_members m ON LOWER(m.member_id) = LOWER(t.member_id)
WHERE t.token_hash = $1
  AND t.revoked_at IS NULL
  AND (t.expires_at IS NULL OR t.expires_at > $2)";

const GITHUB_MEMBER: &str = "
SELECT github_id, login, member_id, roles, joined_at
FROM github_members
WHERE lower(member_id) = lower($1)";

const GITHUB_SESSION: &str = "
SELECT s.github_id, s.login, s.expires_at, m.member_id, m.login AS member_login, m.roles,
    m.joined_at
FROM github_sessions s
LEFT JOIN github_members m USING(github_id)
WHERE s.session_hash = $1 AND s.expires_at > $2";

const PROVER_INSTANCE: &str = "
SELECT member_id, slot, agent_id, enabled, issuer_hash, last_seen_at
FROM prover_instances
WHERE session_hash = $1";
