//! A receipt follows the lifetime of its verification attempt. The request key
//! identifies a worker's operation; the scope prevents a new request from
//! silently consuming a second slot after a lost reply.
use super::*;
use sha2::{Digest, Sha256};

fn fingerprint(value: &impl serde::Serialize) -> Result<Vec<u8>, DataError> {
    let bytes = serde_json::to_vec(value)
        .map_err(|err| DataError::Decode(format!("verification request: {err}")))?;
    Ok(Sha256::digest(bytes).to_vec())
}

pub(super) struct ClaimKey {
    key: Vec<u8>,
    scope: Vec<u8>,
}

impl ClaimKey {
    pub(super) fn new(req: &ClaimVerificationJobRequest) -> Result<Option<Self>, DataError> {
        let Some(id) = req.claim_id.as_deref().filter(|id| !id.trim().is_empty()) else {
            return Ok(None);
        };
        // Keep the timestamp out of the fingerprint. Include server-owned
        // authorization flags that are deliberately skipped by wire serde.
        let key = fingerprint(&(&req.worker_id, id))?;
        let scope = fingerprint(&(
            &req.worker_member_id,
            &req.instance_id,
            &req.worker_admission,
            &req.backend,
            &req.kinds,
            &req.job_classes,
            &req.memory_tiers,
            &req.environment_pin,
            req.only_own,
            req.drafts_only,
            req.caller_trusted,
            req.participant_shared_drafts,
            req.lease_ttl_seconds,
        ))?;
        Ok(Some(Self { key, scope }))
    }

    pub(super) async fn recover(
        &self,
        db: &mut PgConnection,
        req: &ClaimVerificationJobRequest,
    ) -> Result<Option<ClaimedVerificationJob>, DataError> {
        let Some(row) = sqlx::query(LOOKUP_CLAIM)
            .bind(&self.key)
            .bind(&self.scope)
            .bind(&req.worker_id)
            .bind(&req.claim_id)
            .bind(req.now)
            .bind(&req.worker_member_id)
            .bind(&req.worker_admission)
            .bind(req.caller_trusted)
            .fetch_optional(db)
            .await?
        else {
            return Ok(None);
        };
        if !row.try_get::<bool, _>("same_lease")? {
            return Err(stale_lease("verification claim"));
        }
        ClaimedVerificationJob::decode(&row).map(Some)
    }

    pub(super) async fn store(
        self,
        db: &mut PgConnection,
        job: &ClaimedVerificationJob,
    ) -> Result<(), DataError> {
        sqlx::query(
            "INSERT INTO verification_attempt_receipts(job_id,epoch,claim_key,claim_scope)
            VALUES ($1,$2,$3,$4)",
        )
        .bind(&job.job_id)
        .bind(job.lease_epoch)
        .bind(self.key)
        .bind(self.scope)
        .execute(db)
        .await?;
        Ok(())
    }
}

// During a rolling upgrade a pre-migration worker can still hold a lease
// without a receipt. Refuse that key rather than guessing its original scope.
// The existing vjobs_claim_id index also supports this lookup.
const LOOKUP_CLAIM: &str = concat!(
    "SELECT ",
    claimed_fields!(),
    ",
        COALESCE(r.claim_scope = $2 AND j.status = 'CLAIMED' AND j.lease_epoch = r.epoch
          AND j.worker_id = $3 AND j.claim_id = $4 AND j.lease_expires_at > $5
          AND j.worker_member_id IS NOT DISTINCT FROM $6
          AND w.member_id IS NOT DISTINCT FROM $6
          AND NULLIF(j.worker_admission, '') IS NOT DISTINCT FROM NULLIF($7::text, '')
          AND (
              NULLIF(j.worker_admission, '') IS NULL
              OR EXISTS (
                  SELECT 1 FROM verifier_admissions a
                  WHERE a.token_hash = j.worker_admission
                    AND a.worker_id = j.worker_id
                    AND a.member_id = j.worker_member_id
                    AND w.member_id = a.member_id
                    AND a.expires_at > $5
                    AND (j.baseline_id IS NULL OR a.baseline_id = j.baseline_id)
                    AND (a.tier = 'heavy'
                         OR (a.tier = 'basic'
                             AND j.required_profile <> 'heavy'
                             AND j.kind <> 'L2'))
              )
          )
          AND (j.trust_tier = 'DRAFT' OR ($8 AND w.trusted = 1)), false) AS same_lease
     FROM verifier_workers w
     LEFT JOIN verification_attempt_receipts r ON r.claim_key = $1
     LEFT JOIN verification_jobs j ON j.job_id = r.job_id
     WHERE w.worker_id = $3 AND (
         r.claim_key IS NOT NULL OR EXISTS (
            SELECT 1 FROM verification_jobs old
            WHERE old.worker_id = $3 AND old.claim_id = $4 AND old.status = 'CLAIMED'
         )
     )"
);

/// Hash the typed input, including the caller's digest, raw outcome flags,
/// cgroup evidence and artifact. The normalized verdict alone loses information.
pub(super) fn report_hash(report: &VerificationReport<'_>) -> Result<Vec<u8>, DataError> {
    fingerprint(&(report.member_id, &report.request.worker_id, report.report))
}

pub(super) async fn replayed(
    db: &mut PgConnection,
    req: &CompleteVerificationJobRequest,
    hash: &[u8],
) -> Result<bool, DataError> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (
        SELECT 1 FROM verification_attempt_receipts r
        JOIN verification_attempts a USING(job_id,epoch)
        JOIN verification_jobs j ON j.job_id = r.job_id AND j.lease_epoch = r.epoch
        WHERE r.job_id = $1 AND r.epoch = $2 AND a.worker_id = $3
          AND a.finished_at IS NOT NULL AND a.expired = 0 AND r.report_hash = $4
    )",
    )
    .bind(&req.job_id)
    .bind(req.lease_epoch)
    .bind(&req.worker_id)
    .bind(hash)
    .fetch_one(db)
    .await?)
}

pub(super) async fn store_report(
    db: &mut PgConnection,
    req: &CompleteVerificationJobRequest,
    hash: &[u8],
) -> Result<(), DataError> {
    let saved = sqlx::query(
        "INSERT INTO verification_attempt_receipts(job_id,epoch,report_hash)
        VALUES ($1,$2,$3)
        ON CONFLICT (job_id,epoch) DO UPDATE SET report_hash = EXCLUDED.report_hash
        WHERE verification_attempt_receipts.report_hash IS NULL",
    )
    .bind(&req.job_id)
    .bind(req.lease_epoch)
    .bind(hash)
    .execute(db)
    .await?;
    if saved.rows_affected() != 1 {
        return Err(stale_lease("verification job"));
    }
    Ok(())
}
