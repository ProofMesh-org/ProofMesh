//! Transactional row-locking and revalidation of worker trust and admission
//! grants for verification job claims, renewals, and completions.
use super::*;

#[derive(Debug, Clone)]
pub(super) struct ClaimGrant {
    pub(super) tier: String,
    pub(super) baseline_id: String,
}

/// Read and row-lock the effective admission grant inside the claim
/// transaction. The lock serializes concurrent admission updates/deletes so a
/// grant revoked or downgraded after the service-level read cannot authorize a
/// new lease.
pub(super) async fn lock_active_claim_grant(
    db: &mut PgConnection,
    req: &ClaimVerificationJobRequest,
) -> Result<Option<ClaimGrant>, DataError> {
    let Some(token) = req
        .worker_admission
        .as_deref()
        .filter(|token| !token.is_empty())
    else {
        return Ok(None);
    };
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT tier, baseline_id
         FROM verifier_admissions
         WHERE token_hash = $1
           AND worker_id = $2
           AND member_id = $3
           AND tier IN ('basic', 'heavy')
           AND expires_at > $4
         FOR NO KEY UPDATE",
    )
    .bind(token)
    .bind(&req.worker_id)
    .bind(&req.worker_member_id)
    .bind(req.now)
    .fetch_optional(&mut *db)
    .await?;
    Ok(row.map(|(tier, baseline_id)| ClaimGrant { tier, baseline_id }))
}

#[derive(Debug)]
pub(super) struct VerificationLeaseScope {
    worker_member_id: Option<String>,
    worker_admission: Option<String>,
    baseline_id: Option<String>,
    required_profile: String,
    kind: String,
    trust_tier: String,
}

impl VerificationLeaseScope {
    pub(super) fn from_row(row: &sqlx::postgres::PgRow) -> Result<Self, DataError> {
        Ok(Self {
            worker_member_id: row.try_get("worker_member_id")?,
            worker_admission: row.try_get("worker_admission")?,
            baseline_id: row.try_get("baseline_id")?,
            required_profile: row.try_get("required_profile")?,
            kind: row.try_get("kind")?,
            trust_tier: row.try_get("trust_tier")?,
        })
    }
}

/// Lock the worker and admission authorization rows in the same order as
/// claim and revocation writers (`verification_jobs` -> `verifier_workers` ->
/// `verifier_admissions`), then re-check the lease's trust/admission scope
/// against the committed state. The job row must already be locked.
pub(super) async fn lock_and_revalidate_verification_scope(
    db: &mut PgConnection,
    worker_id: &str,
    scope: &VerificationLeaseScope,
    now: f64,
) -> Result<(), DataError> {
    let trusted: Option<i32> = sqlx::query_scalar(
        "SELECT trusted FROM verifier_workers WHERE worker_id = $1 FOR NO KEY UPDATE",
    )
    .bind(worker_id)
    .fetch_optional(&mut *db)
    .await?;
    let Some(trusted) = trusted else {
        return Err(stale_lease("verification job"));
    };
    if scope.trust_tier == "AUTHORITATIVE" && trusted == 0 {
        return Err(stale_lease("verification job"));
    }
    let Some(token) = scope
        .worker_admission
        .as_deref()
        .filter(|token| !token.is_empty())
    else {
        return Ok(());
    };
    let valid: Option<i32> = sqlx::query_scalar(
        "SELECT 1
         FROM verifier_admissions a
         JOIN verifier_workers w ON w.worker_id = a.worker_id
         WHERE a.token_hash = $1
           AND a.worker_id = $2
           AND a.member_id = $3::text
           AND w.member_id = a.member_id
           AND a.expires_at > $4
           AND ($5::text IS NULL OR a.baseline_id = $5)
           AND (a.tier = 'heavy' OR (a.tier = 'basic' AND $6 <> 'heavy' AND $7 <> 'L2'))
         FOR NO KEY UPDATE OF a",
    )
    .bind(token)
    .bind(worker_id)
    .bind(scope.worker_member_id.as_deref())
    .bind(now)
    .bind(scope.baseline_id.as_deref())
    .bind(&scope.required_profile)
    .bind(&scope.kind)
    .fetch_optional(&mut *db)
    .await?;
    if valid.is_none() {
        return Err(stale_lease("verification job"));
    }
    Ok(())
}
