use super::*;
use async_trait::async_trait;

#[async_trait]
pub trait AuthRepository: Send + Sync {
    async fn member_token(&self, token_hash: &str) -> Result<Option<MemberTokenRecord>, DataError>;
    async fn github_policy(&self) -> Result<GitHubPolicyRecord, DataError>;
    async fn github_member(&self, member_id: &str)
        -> Result<Option<GitHubMemberRecord>, DataError>;
    async fn github_session(
        &self,
        session_hash: &str,
        now: f64,
    ) -> Result<Option<GitHubSessionRecord>, DataError>;
    async fn github_device(
        &self,
        token_hash: &str,
    ) -> Result<Option<GitHubDeviceRecord>, DataError>;
    async fn prover_instance(
        &self,
        session_hash: &str,
    ) -> Result<Option<ProverInstanceRecord>, DataError>;
}

#[async_trait]
impl AuthRepository for PgRepositories {
    async fn member_token(&self, token_hash: &str) -> Result<Option<MemberTokenRecord>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let value = optional(&mut tx, sqlx::query(MEMBER_TOKEN).bind(token_hash)).await?;
        tx.commit().await?;
        Ok(value)
    }
    async fn github_policy(&self) -> Result<GitHubPolicyRecord, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let value = {
            use sqlx::Row;
            let row = sqlx::query("SELECT legacy_deadline FROM github_policy WHERE singleton=1")
                .fetch_optional(&mut *tx)
                .await?;
            GitHubPolicyRecord {
                enforced: row.is_some(),
                legacy_deadline: row
                    .map(|r| r.try_get("legacy_deadline"))
                    .transpose()?
                    .flatten(),
            }
        };
        tx.commit().await?;
        Ok(value)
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
    async fn github_device(
        &self,
        token_hash: &str,
    ) -> Result<Option<GitHubDeviceRecord>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let value = optional(&mut tx, sqlx::query(GITHUB_DEVICE).bind(token_hash)).await?;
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
SELECT token_id, member_id, role, roles, created_at, last_used_at
FROM member_tokens
WHERE token_hash = $1 AND revoked_at IS NULL";

const GITHUB_MEMBER: &str = "
SELECT github_id, login, member_id, roles, joined_at, legacy_blocked
FROM github_members
WHERE lower(member_id) = lower($1)";

const GITHUB_SESSION: &str = "
SELECT s.github_id, s.login, s.expires_at, m.member_id, m.login AS member_login, m.roles,
    m.joined_at, m.legacy_blocked
FROM github_sessions s
LEFT JOIN github_members m USING(github_id)
WHERE s.session_hash = $1 AND s.expires_at > $2";

const GITHUB_DEVICE: &str = "
SELECT d.id, d.github_id, d.name, d.role, m.member_id, m.login AS member_login, m.roles,
    m.joined_at, m.legacy_blocked
FROM github_devices d
LEFT JOIN github_members m USING(github_id)
WHERE d.token_hash = $1";

const PROVER_INSTANCE: &str = "
SELECT member_id, slot, agent_id, issuer_hash, last_seen_at
FROM prover_instances
WHERE session_hash = $1 AND enabled = 1";
