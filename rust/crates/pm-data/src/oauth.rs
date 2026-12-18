use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, Row};

#[cfg(any(test, feature = "test-utils"))]
use std::collections::BTreeMap;
use std::collections::BTreeSet;
#[cfg(any(test, feature = "test-utils"))]
use std::sync::{Arc, Mutex};

use crate::{DataError, PgPoolHandle};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OAuthClientRecord {
    pub client_id: String,
    pub client_name: String,
    pub redirect_uris: Vec<String>,
}
#[derive(Clone, Debug)]
pub struct OAuthCodeRecord {
    pub client_id: String,
    pub redirect_uri: String,
    pub challenge: String,
    pub resource: Option<String>,
    pub member_id: String,
    pub roles: BTreeSet<String>,
    pub expires_at: f64,
}
#[derive(Clone, Debug)]
pub struct OAuthTokenRecord {
    pub id: String,
    pub token_hash: String,
    pub client_id: String,
    pub member_id: String,
    pub roles: BTreeSet<String>,
    pub family: String,
    pub expires_at: f64,
    pub refresh: bool,
    pub used: bool,
    pub revoked: bool,
    pub last_used_at: f64,
}
#[derive(Clone, Debug, Serialize)]
pub struct OAuthGrantRecord {
    pub id: String,
    pub client_id: String,
    pub roles: Vec<String>,
    pub last_active_at: f64,
    pub revoked: bool,
}

#[allow(clippy::too_many_arguments)]
#[async_trait]
pub trait OAuthRepository: Send + Sync {
    async fn register(&self, client: OAuthClientRecord, now: f64) -> Result<(), DataError>;
    async fn client(&self, id: &str) -> Result<Option<OAuthClientRecord>, DataError>;
    async fn issue_code(&self, hash: String, code: OAuthCodeRecord) -> Result<(), DataError>;
    async fn exchange_code(
        &self,
        hash: &str,
        client_id: &str,
        redirect: &str,
        resource: Option<&str>,
        challenge: &str,
        now: f64,
        access: OAuthTokenRecord,
        refresh: OAuthTokenRecord,
    ) -> Result<bool, DataError>;
    async fn refresh(
        &self,
        hash: &str,
        client_id: &str,
        now: f64,
        access: OAuthTokenRecord,
        refresh: OAuthTokenRecord,
    ) -> Result<bool, DataError>;
    async fn resolve(&self, hash: &str, now: f64) -> Result<Option<OAuthTokenRecord>, DataError>;
    async fn revoke(&self, hash: &str) -> Result<(), DataError>;
    async fn list_member(&self, member: &str) -> Result<Vec<OAuthGrantRecord>, DataError>;
    async fn revoke_member_grant(&self, member: &str, id: &str) -> Result<bool, DataError>;
}
/// Fail-closed placeholder used when PostgreSQL OAuth persistence is not wired.
#[derive(Debug, Default, Clone, Copy)]
pub struct UnwiredOAuthRepository;

impl UnwiredOAuthRepository {
    fn unavailable() -> DataError {
        DataError::Unavailable("PostgreSQL OAuth repository not wired".to_string())
    }
}

#[async_trait]
impl OAuthRepository for UnwiredOAuthRepository {
    async fn register(&self, _: OAuthClientRecord, _: f64) -> Result<(), DataError> {
        Err(Self::unavailable())
    }
    async fn client(&self, _: &str) -> Result<Option<OAuthClientRecord>, DataError> {
        Err(Self::unavailable())
    }
    async fn issue_code(&self, _: String, _: OAuthCodeRecord) -> Result<(), DataError> {
        Err(Self::unavailable())
    }
    async fn exchange_code(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: Option<&str>,
        _: &str,
        _: f64,
        _: OAuthTokenRecord,
        _: OAuthTokenRecord,
    ) -> Result<bool, DataError> {
        Err(Self::unavailable())
    }
    async fn refresh(
        &self,
        _: &str,
        _: &str,
        _: f64,
        _: OAuthTokenRecord,
        _: OAuthTokenRecord,
    ) -> Result<bool, DataError> {
        Err(Self::unavailable())
    }
    async fn resolve(&self, _: &str, _: f64) -> Result<Option<OAuthTokenRecord>, DataError> {
        Err(Self::unavailable())
    }
    async fn revoke(&self, _: &str) -> Result<(), DataError> {
        Err(Self::unavailable())
    }
    async fn list_member(&self, _: &str) -> Result<Vec<OAuthGrantRecord>, DataError> {
        Err(Self::unavailable())
    }
    async fn revoke_member_grant(&self, _: &str, _: &str) -> Result<bool, DataError> {
        Err(Self::unavailable())
    }
}

#[cfg(any(test, feature = "test-utils"))]
#[derive(Default, Clone)]
pub struct MockOAuthRepository {
    state: Arc<Mutex<MockState>>,
}
#[cfg(any(test, feature = "test-utils"))]
#[derive(Default)]
struct MockState {
    clients: BTreeMap<String, OAuthClientRecord>,
    codes: BTreeMap<String, OAuthCodeRecord>,
    tokens: BTreeMap<String, OAuthTokenRecord>,
}
#[cfg(any(test, feature = "test-utils"))]
impl MockOAuthRepository {
    pub fn new() -> Self {
        Self::default()
    }
}
#[cfg(any(test, feature = "test-utils"))]
#[async_trait]
impl OAuthRepository for MockOAuthRepository {
    async fn register(&self, c: OAuthClientRecord, _: f64) -> Result<(), DataError> {
        self.state
            .lock()
            .unwrap()
            .clients
            .insert(c.client_id.clone(), c);
        Ok(())
    }
    async fn client(&self, id: &str) -> Result<Option<OAuthClientRecord>, DataError> {
        Ok(self.state.lock().unwrap().clients.get(id).cloned())
    }
    async fn issue_code(&self, h: String, c: OAuthCodeRecord) -> Result<(), DataError> {
        self.state.lock().unwrap().codes.insert(h, c);
        Ok(())
    }
    async fn exchange_code(
        &self,
        h: &str,
        client: &str,
        redirect: &str,
        resource: Option<&str>,
        challenge: &str,
        now: f64,
        mut access: OAuthTokenRecord,
        mut refresh: OAuthTokenRecord,
    ) -> Result<bool, DataError> {
        let mut s = self.state.lock().unwrap();
        let Some(c) = s.codes.remove(h) else {
            return Ok(false);
        };
        if c.expires_at <= now
            || c.client_id != client
            || c.redirect_uri != redirect
            || c.resource.as_deref() != resource
            || challenge != c.challenge
        {
            s.codes.insert(h.into(), c);
            return Ok(false);
        }
        for token in [&mut access, &mut refresh] {
            token.member_id = c.member_id.clone();
            token.roles = c.roles.clone();
        }
        s.tokens.insert(access.token_hash.clone(), access);
        s.tokens.insert(refresh.token_hash.clone(), refresh);
        Ok(true)
    }
    async fn refresh(
        &self,
        h: &str,
        client: &str,
        now: f64,
        mut access: OAuthTokenRecord,
        mut refresh: OAuthTokenRecord,
    ) -> Result<bool, DataError> {
        let mut s = self.state.lock().unwrap();
        let Some(old) = s.tokens.get_mut(h) else {
            return Ok(false);
        };
        if !old.refresh || old.client_id != client || old.revoked {
            return Ok(false);
        }
        access.member_id = old.member_id.clone();
        access.roles = old.roles.clone();
        access.family = old.family.clone();
        refresh.member_id = old.member_id.clone();
        refresh.roles = old.roles.clone();
        refresh.family = old.family.clone();
        if old.used {
            let family = old.family.clone();
            for t in s.tokens.values_mut() {
                if t.family == family {
                    t.revoked = true
                }
            }
            return Ok(false);
        }
        if old.expires_at <= now {
            return Ok(false);
        }
        old.used = true;

        s.tokens.insert(access.token_hash.clone(), access);
        s.tokens.insert(refresh.token_hash.clone(), refresh);
        Ok(true)
    }
    async fn resolve(&self, h: &str, now: f64) -> Result<Option<OAuthTokenRecord>, DataError> {
        let mut s = self.state.lock().unwrap();
        let Some(t) = s.tokens.get_mut(h) else {
            return Ok(None);
        };
        if t.refresh || t.revoked || t.expires_at <= now {
            return Ok(None);
        }
        t.last_used_at = now;
        Ok(Some(t.clone()))
    }
    async fn revoke(&self, h: &str) -> Result<(), DataError> {
        let mut state = self.state.lock().unwrap();
        if let Some(family) = state.tokens.get(h).map(|t| t.family.clone()) {
            for token in state.tokens.values_mut().filter(|t| t.family == family) {
                token.revoked = true;
            }
        }
        Ok(())
    }
    async fn list_member(&self, m: &str) -> Result<Vec<OAuthGrantRecord>, DataError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .tokens
            .values()
            .filter(|t| t.member_id == m && !t.refresh)
            .map(|t| OAuthGrantRecord {
                id: t.id.clone(),
                client_id: t.client_id.clone(),
                roles: t.roles.iter().cloned().collect(),
                last_active_at: t.last_used_at,
                revoked: t.revoked,
            })
            .collect())
    }
    async fn revoke_member_grant(&self, m: &str, id: &str) -> Result<bool, DataError> {
        let mut s = self.state.lock().unwrap();
        let Some(f) = s
            .tokens
            .values()
            .find(|t| t.member_id == m && t.id == id)
            .map(|t| t.family.clone())
        else {
            return Ok(false);
        };
        for t in s.tokens.values_mut() {
            if t.member_id == m && t.family == f {
                t.revoked = true
            }
        }
        Ok(true)
    }
}

#[derive(Clone)]
pub struct PgOAuthRepository {
    pool: PgPoolHandle,
}
impl PgOAuthRepository {
    pub fn new(pool: PgPoolHandle) -> Self {
        Self { pool }
    }
}
fn roles(v: &BTreeSet<String>) -> String {
    serde_json::to_string(v).unwrap()
}
fn parse_roles(v: String) -> Result<BTreeSet<String>, DataError> {
    serde_json::from_str(&v).map_err(|e| DataError::Decode(e.to_string()))
}

pub(crate) async fn member_removed(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    member_id: &str,
) -> Result<bool, DataError> {
    let roles_json: Option<String> =
        sqlx::query_scalar("SELECT roles FROM github_members WHERE member_id=$1 FOR SHARE")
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

// A refresh of a descendant must serialize with replay of any ancestor.
// Take the same transaction lock before reading mutable state or revoking.
// Subsequent READ COMMITTED statements then see every committed successor.
async fn lock_family(db: &mut PgConnection, family: &str) -> Result<(), DataError> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 11))")
        .bind(family)
        .execute(db)
        .await?;
    Ok(())
}
async fn revoke_family(db: &mut PgConnection, family: &str) -> Result<(), DataError> {
    sqlx::query(
        "UPDATE oauth_tokens SET revoked_at=EXTRACT(EPOCH FROM clock_timestamp())
                 WHERE family_id=$1 AND revoked_at IS NULL",
    )
    .bind(family)
    .execute(db)
    .await?;
    Ok(())
}
async fn insert_pair(
    db: &mut PgConnection,
    row: &sqlx::postgres::PgRow,
    family: &str,
    pair: [OAuthTokenRecord; 2],
) -> Result<(), DataError> {
    let member: &str = row.try_get("member_id")?;
    let grants: &str = row.try_get("granted_roles")?;
    for t in pair {
        sqlx::query(
            "INSERT INTO oauth_tokens(token_id,token_hash,client_id,member_id,granted_roles,
                    family_id,kind,expires_at,last_used_at) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9)",
        )
        .bind(t.id)
        .bind(t.token_hash)
        .bind(t.client_id)
        .bind(member)
        .bind(grants)
        .bind(family)
        .bind(if t.refresh { "refresh" } else { "access" })
        .bind(t.expires_at)
        .bind(t.last_used_at)
        .execute(&mut *db)
        .await?;
    }
    Ok(())
}
#[async_trait]
impl OAuthRepository for PgOAuthRepository {
    async fn register(&self, c: OAuthClientRecord, now: f64) -> Result<(), DataError> {
        sqlx::query(
            "INSERT INTO oauth_clients(client_id,client_name,redirect_uris,
             created_at,last_registered_at) VALUES($1,$2,$3,$4,$4)",
        )
        .bind(c.client_id)
        .bind(c.client_name)
        .bind(serde_json::to_string(&c.redirect_uris).unwrap())
        .bind(now)
        .execute(self.pool.pool())
        .await?;
        Ok(())
    }
    async fn client(&self, id: &str) -> Result<Option<OAuthClientRecord>, DataError> {
        let Some(r) = sqlx::query(
            "SELECT client_id,client_name,redirect_uris FROM oauth_clients WHERE client_id=$1",
        )
        .bind(id)
        .fetch_optional(self.pool.pool())
        .await?
        else {
            return Ok(None);
        };
        Ok(Some(OAuthClientRecord {
            client_id: r.try_get("client_id")?,
            client_name: r.try_get("client_name")?,
            redirect_uris: serde_json::from_str(&r.try_get::<String, _>("redirect_uris")?)
                .map_err(|e| DataError::Decode(e.to_string()))?,
        }))
    }
    async fn issue_code(&self, h: String, c: OAuthCodeRecord) -> Result<(), DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        if member_removed(&mut tx, &c.member_id).await? {
            return Err(DataError::Conflict("member removed".into()));
        }
        sqlx::query(
            "INSERT INTO oauth_authorization_codes(code_hash,client_id,redirect_uri,
            code_challenge,resource,member_id,granted_roles,expires_at)
            VALUES($1,$2,$3,$4,$5,$6,$7,$8)",
        )
        .bind(h)
        .bind(c.client_id)
        .bind(c.redirect_uri)
        .bind(c.challenge)
        .bind(c.resource)
        .bind(c.member_id)
        .bind(roles(&c.roles))
        .bind(c.expires_at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }
    async fn exchange_code(
        &self,
        h: &str,
        client: &str,
        redirect: &str,
        resource: Option<&str>,
        challenge: &str,
        now: f64,
        a: OAuthTokenRecord,
        r: OAuthTokenRecord,
    ) -> Result<bool, DataError> {
        let mut tx = self.pool.begin_read_write().await?;

        // Membership before credentials, in the same order as removal.
        let Some(member) = sqlx::query_scalar::<_, String>(
            "SELECT member_id FROM oauth_authorization_codes WHERE code_hash=$1",
        )
        .bind(h)
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(false);
        };
        if member_removed(&mut tx, &member).await? {
            return Ok(false);
        }
        let row = sqlx::query(
            "UPDATE oauth_authorization_codes SET consumed_at=$6
            WHERE code_hash=$1 AND client_id=$2 AND redirect_uri=$3
              AND resource IS NOT DISTINCT FROM $4 AND code_challenge=$5
              AND consumed_at IS NULL AND expires_at>$6 RETURNING member_id,granted_roles",
        )
        .bind(h)
        .bind(client)
        .bind(redirect)
        .bind(resource)
        .bind(challenge)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else { return Ok(false) };
        let member_id: String = row.try_get("member_id")?;
        if member_id != member {
            tx.commit().await?;
            return Ok(false);
        }
        insert_pair(&mut tx, &row, &a.family.clone(), [a, r]).await?;
        tx.commit().await?;
        Ok(true)
    }
    async fn refresh(
        &self,
        h: &str,
        client: &str,
        now: f64,
        a: OAuthTokenRecord,
        r: OAuthTokenRecord,
    ) -> Result<bool, DataError> {
        let mut tx = self.pool.begin_read_write().await?;

        let Some((family, member)) = sqlx::query_as::<_, (String, String)>(
            "SELECT family_id,member_id FROM oauth_tokens
                WHERE token_hash=$1 AND client_id=$2 AND kind='refresh'",
        )
        .bind(h)
        .bind(client)
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(false);
        };
        if member_removed(&mut tx, &member).await? {
            return Ok(false);
        }
        lock_family(&mut tx, &family).await?;
        let Some(old) = sqlx::query(
            "SELECT member_id,granted_roles,used_at,expires_at FROM oauth_tokens
                WHERE token_hash=$1 AND revoked_at IS NULL FOR UPDATE",
        )
        .bind(h)
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(false);
        };
        if old.try_get::<Option<f64>, _>("used_at")?.is_some() {
            revoke_family(&mut tx, &family).await?;
            tx.commit().await?;
            return Ok(false);
        }
        if old.try_get::<f64, _>("expires_at")? <= now {
            return Ok(false);
        }
        let member_id: String = old.try_get("member_id")?;
        if member_id != member {
            revoke_family(&mut tx, &family).await?;
            tx.commit().await?;
            return Ok(false);
        }
        sqlx::query("UPDATE oauth_tokens SET used_at=$2 WHERE token_hash=$1")
            .bind(h)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        insert_pair(&mut tx, &old, &family, [a, r]).await?;
        tx.commit().await?;
        Ok(true)
    }
    async fn resolve(&self, h: &str, now: f64) -> Result<Option<OAuthTokenRecord>, DataError> {
        let Some(r) = sqlx::query(
            "UPDATE oauth_tokens SET last_used_at=$2
            WHERE token_hash=$1 AND kind='access' AND revoked_at IS NULL AND expires_at>$2
            RETURNING token_id,token_hash,client_id,member_id,granted_roles,
            family_id,expires_at,last_used_at",
        )
        .bind(h)
        .bind(now)
        .fetch_optional(self.pool.pool())
        .await?
        else {
            return Ok(None);
        };
        Ok(Some(OAuthTokenRecord {
            id: r.try_get("token_id")?,
            token_hash: r.try_get("token_hash")?,
            client_id: r.try_get("client_id")?,
            member_id: r.try_get("member_id")?,
            roles: parse_roles(r.try_get("granted_roles")?)?,
            family: r.try_get("family_id")?,
            expires_at: r.try_get("expires_at")?,
            refresh: false,
            used: false,
            revoked: false,
            last_used_at: r.try_get("last_used_at")?,
        }))
    }
    async fn revoke(&self, h: &str) -> Result<(), DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        if let Some(family) = sqlx::query_scalar::<_, String>(
            "SELECT family_id FROM oauth_tokens WHERE token_hash=$1",
        )
        .bind(h)
        .fetch_optional(&mut *tx)
        .await?
        {
            lock_family(&mut tx, &family).await?;
            revoke_family(&mut tx, &family).await?;
        }
        tx.commit().await?;
        Ok(())
    }
    async fn list_member(&self, m: &str) -> Result<Vec<OAuthGrantRecord>, DataError> {
        let rows = sqlx::query(
            "SELECT token_id,client_id,granted_roles,last_used_at,revoked_at
            FROM oauth_tokens WHERE member_id=$1 AND kind='access'",
        )
        .bind(m)
        .fetch_all(self.pool.pool())
        .await?;
        rows.into_iter()
            .map(|r| {
                Ok(OAuthGrantRecord {
                    id: r.try_get("token_id")?,
                    client_id: r.try_get("client_id")?,
                    roles: parse_roles(r.try_get("granted_roles")?)?
                        .into_iter()
                        .collect(),
                    last_active_at: r.try_get("last_used_at")?,
                    revoked: r.try_get::<Option<f64>, _>("revoked_at")?.is_some(),
                })
            })
            .collect()
    }
    async fn revoke_member_grant(&self, m: &str, id: &str) -> Result<bool, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let Some(family) = sqlx::query_scalar::<_, String>(
            "SELECT family_id FROM oauth_tokens
           WHERE token_id=$1 AND member_id=$2",
        )
        .bind(id)
        .bind(m)
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(false);
        };
        lock_family(&mut tx, &family).await?;
        revoke_family(&mut tx, &family).await?;
        tx.commit().await?;
        Ok(true)
    }
}
