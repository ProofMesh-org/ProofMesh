use crate::{lease_clock::primary_now, repo::account::lock_member_pat, DataError, PgRepositories};
use pm_domain::{effective_token_roles, FormalPermit, FormalPermitRequest};
use sqlx::{postgres::PgRow, PgConnection, Row};

const PERMIT_SECONDS: i64 = 7200;

pub(super) enum Credential<'a> {
    TokenHash(&'a str),
    Permit(&'a str),
    Reviewer,
}

pub(super) struct Authority {
    token_id: String,
    member_id: String,
    generation: i64,
    expires_at: Option<f64>,
    current: Option<PgRow>,
}

impl Authority {
    pub(super) fn active(&self, now: f64) -> bool {
        self.expires_at.is_none_or(|t| t.is_finite() && t > now)
    }

    pub(super) fn current(
        &self,
        center: &str,
        worker: &str,
        scope: &str,
        now: f64,
    ) -> Result<Option<FormalPermit>, DataError> {
        let Some(row) = &self.current else {
            return Ok(None);
        };
        let expires_at: i64 = row.try_get("expires_at")?;
        if !self.active(now)
            || expires_at as f64 <= now
            || row.try_get::<i64, _>("auth_generation")? != self.generation
            || row.try_get::<&str, _>("center_id")? != center
            || row.try_get::<&str, _>("worker_id")? != worker
            || row.try_get::<&str, _>("member_id")? != self.member_id
            || row.try_get::<&str, _>("scope")? != scope
        {
            return Ok(None);
        }
        Ok(Some(FormalPermit {
            permit_id: row.try_get("permit_id")?,
            generation: row.try_get("generation")?,
            member_id: self.member_id.clone(),
            worker_id: worker.into(),
            scope: scope.into(),
            expires_at,
        }))
    }
}

fn roles(row: &PgRow) -> Result<Vec<String>, DataError> {
    serde_json::from_str(row.try_get("roles")?)
        .map_err(|_| DataError::Decode("invalid verifier roles".into()))
}

/// Lock order shared with membership edits, token revocation and quarantine.
/// Use the member id only as a lookup hint. Check actual PAT ownership under
/// lock. Never store or accept a bearer credential here.
pub(super) async fn lock_authority(
    tx: &mut PgConnection,
    member: &str,
    worker: &str,
    credential: Credential<'_>,
) -> Result<Option<Authority>, DataError> {
    let membership = sqlx::query(
        "SELECT roles, formal_generation, formal_quarantined FROM github_members
         WHERE lower(member_id) = lower($1) FOR SHARE",
    )
    .bind(member)
    .fetch_optional(&mut *tx)
    .await?;
    lock_member_pat(tx, member).await?;
    let Some(membership) = membership else {
        return Ok(None);
    };
    if membership.try_get::<bool, _>("formal_quarantined")? {
        return Ok(None);
    }
    let (token_hash, permit_id, role) = match credential {
        Credential::TokenHash(hash) => (Some(hash), None, "draft_verifier"),
        Credential::Permit(id) => (None, Some(id), "draft_verifier"),
        Credential::Reviewer => (None, None, "trusted_verifier"),
    };
    let tokens = sqlx::query(
        "SELECT token_id, member_id, roles, expires_at, formal_generation FROM member_tokens
         WHERE lower(member_id) = lower($1) AND revoked_at IS NULL
           AND 'draft-' || left(token_hash, 12) = $2
           AND ($5 OR token_hash = $3 OR token_id = (
                SELECT token_id FROM formal_compute_permits WHERE permit_id = $4))
         ORDER BY token_id FOR UPDATE",
    )
    .bind(member)
    .bind(worker)
    .bind(token_hash)
    .bind(permit_id)
    .bind(matches!(credential, Credential::Reviewer))
    .fetch_all(&mut *tx)
    .await?;
    // A configured reviewer uses an exact member + device pair. Reject an
    // ambiguous worker-id prefix rather than picking an arbitrary PAT.
    let [token] = tokens.as_slice() else {
        return Ok(None);
    };
    let grants = effective_token_roles(&roles(token)?, &roles(&membership)?);
    if !grants.iter().any(|s| s == role) {
        return Ok(None);
    }
    let token_id: String = token.try_get("token_id")?;
    let current =
        sqlx::query("SELECT * FROM formal_compute_permits WHERE token_id = $1 FOR UPDATE")
            .bind(&token_id)
            .fetch_optional(&mut *tx)
            .await?;
    Ok(Some(Authority {
        token_id,
        member_id: token.try_get("member_id")?,
        generation: token.try_get::<i64, _>("formal_generation")?
            + membership.try_get::<i64, _>("formal_generation")?,
        expires_at: token.try_get("expires_at")?,
        current,
    }))
}

pub(super) async fn issue(
    repo: &PgRepositories,
    r: &FormalPermitRequest,
) -> Result<Option<FormalPermit>, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    let Some(auth) = lock_authority(
        &mut tx,
        &r.member_id,
        &r.worker_id,
        Credential::TokenHash(&r.token_hash),
    )
    .await?
    else {
        return Ok(None);
    };
    let now = primary_now(&mut tx).await?;
    if let Some(current) = auth.current(&r.center_id, &r.worker_id, &r.scope, now)? {
        tx.commit().await?;
        return Ok(Some(current));
    }
    let mut expires_at = now.floor() as i64 + PERMIT_SECONDS;
    if let Some(t) = auth.expires_at {
        if !t.is_finite() || t.floor() <= now {
            return Ok(None);
        }
        expires_at = expires_at.min(t.floor() as i64);
    }
    let (permit_id, generation) = sqlx::query_as(
        "INSERT INTO formal_compute_permits
             (token_id,member_id,worker_id,center_id,scope,auth_generation,expires_at)
         VALUES ($1,$2,$3,$4,$5,$6,$7)
         ON CONFLICT (token_id) DO UPDATE SET
             permit_id = DEFAULT, generation = DEFAULT,
             member_id = EXCLUDED.member_id, worker_id = EXCLUDED.worker_id,
             center_id = EXCLUDED.center_id, scope = EXCLUDED.scope,
             auth_generation = EXCLUDED.auth_generation, expires_at = EXCLUDED.expires_at
         RETURNING permit_id, generation",
    )
    .bind(&auth.token_id)
    .bind(&auth.member_id)
    .bind(&r.worker_id)
    .bind(&r.center_id)
    .bind(&r.scope)
    .bind(auth.generation)
    .bind(expires_at)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some(FormalPermit {
        permit_id,
        generation,
        expires_at,
        member_id: auth.member_id,
        scope: r.scope.clone(),
        worker_id: r.worker_id.clone(),
    }))
}
