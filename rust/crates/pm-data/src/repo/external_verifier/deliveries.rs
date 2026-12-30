//! PostgreSQL operations for v4 `pm_delivery_verifications` dispatch,
//! polling, superseding, and outcome recording.

use crate::{DataError, PgRepositories};
use pm_domain::DeliveryVerificationCandidate;
use serde_json::Value;
use sqlx::Row;

pub(super) async fn skip_superseded_delivery_verifications(
    repo: &PgRepositories,
    capability: &str,
    project_id: Option<&str>,
    build_tier: Option<&str>,
) -> Result<u64, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    // Match dispatch_guard::acquire (verification before work) and the bench
    // trigger (ascending work IDs). MATERIALIZED alone can be read lazily:
    // the count must drain all work locks before the first UPDATE trigger.
    let updated = sqlx::query(
        "WITH candidates AS MATERIALIZED (
             SELECT v.project_id, v.work_id, v.delivery_id
             FROM pm_delivery_verifications v
             JOIN pm_deliveries d USING (project_id, delivery_id)
             JOIN pm_work_items w ON (w.project_id, w.work_id) = (v.project_id, v.work_id)
             WHERE v.dispatch_state = 'pending_dispatch'
               AND v.capability = $1 AND ($2::text IS NULL OR v.project_id = $2)
               AND ($3::text IS NULL OR w.spec->>'build_tier' = $3)
               AND (d.review_status = 'needs_revision' OR v.work_version <> w.version)
             ORDER BY v.project_id, v.work_id, v.delivery_id
             FOR UPDATE OF v SKIP LOCKED
         ), locked_work AS MATERIALIZED (
             SELECT project_id, work_id FROM pm_work_items
             WHERE (project_id, work_id) IN (SELECT project_id, work_id FROM candidates)
             ORDER BY project_id, work_id FOR UPDATE
         )
         UPDATE pm_delivery_verifications v
         SET dispatch_state = 'skipped',
             verification_status = 'unverified',
             updated_at = clock_timestamp()
         FROM candidates c
         WHERE (v.project_id, v.delivery_id) = (c.project_id, c.delivery_id)
           AND (SELECT count(*) FROM locked_work) > 0",
    )
    .bind(capability)
    .bind(project_id)
    .bind(build_tier)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(updated.rows_affected())
}

pub(super) async fn list_active_delivery_verifications(
    repo: &PgRepositories,
    capability: &str,
    environment: &str,
    project_id: Option<&str>,
    build_tier: Option<&str>,
    limit: i64,
) -> Result<Vec<DeliveryVerificationCandidate>, DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    let rows = sqlx::query(
        "SELECT v.project_id, v.delivery_id, v.work_id, v.work_version,
                w.version AS current_work_version,
                v.bench_id, v.manifest_version, v.delivery_kind, v.capability,
                v.environment_id, v.verifier_request_id, v.verifier_request_json,
                v.delivery_content_sha256, v.verifier_content_sha256, v.dispatch_state,
                d.content, d.review_status, w.spec AS work_spec,
                w.status AS work_status, b.enabled AS bench_enabled
         FROM pm_delivery_verifications v
         JOIN pm_deliveries d
           ON (d.project_id, d.delivery_id) = (v.project_id, v.delivery_id)
         JOIN pm_work_items w
           ON (w.project_id, w.work_id) = (v.project_id, v.work_id)
         JOIN pm_project_benches b
           ON (b.project_id, b.bench_id) = (v.project_id, v.bench_id)
         WHERE v.capability = $1
           AND ($3::text IS NULL OR v.project_id = $3)
           AND (
                (v.dispatch_state = 'dispatched' AND v.environment_id = $4)
                OR (
                    v.dispatch_state = 'pending_dispatch'
                    AND ($5::text IS NULL OR w.spec->>'build_tier' = $5)
                    AND b.enabled = TRUE
                    AND v.work_version = w.version
                    AND (d.review_status, w.status) IN (
                        ('pending', 'SUBMITTED'), ('accepted', 'ACCEPTED')
                    )
                )
           )
         ORDER BY v.updated_at ASC
         LIMIT $2",
    )
    .bind(capability)
    .bind(limit.clamp(1, 256))
    .bind(project_id)
    .bind(environment)
    .bind(build_tier)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    rows.into_iter()
        .map(|row| {
            let version_i64: i64 = row.try_get("work_version")?;
            let work_version = u64::try_from(version_i64)
                .map_err(|_| DataError::Decode("negative work_version".into()))?;
            let current_i64: i64 = row.try_get("current_work_version")?;
            let current_work_version = u64::try_from(current_i64)
                .map_err(|_| DataError::Decode("negative current_work_version".into()))?;
            Ok(DeliveryVerificationCandidate {
                project_id: row.try_get("project_id")?,
                delivery_id: row.try_get("delivery_id")?,
                work_id: row.try_get("work_id")?,
                work_version,
                current_work_version,
                bench_id: row.try_get("bench_id")?,
                manifest_version: row.try_get("manifest_version")?,
                delivery_kind: row.try_get("delivery_kind")?,
                capability: row.try_get("capability")?,
                environment_id: row.try_get("environment_id")?,
                verifier_request_id: row.try_get("verifier_request_id")?,
                verifier_request_json: row.try_get("verifier_request_json")?,
                delivery_content_sha256: row.try_get("delivery_content_sha256")?,
                verifier_content_sha256: row.try_get("verifier_content_sha256")?,
                dispatch_state: row.try_get("dispatch_state")?,
                content: row.try_get("content")?,
                work_spec: row.try_get("work_spec")?,
                work_status: row.try_get("work_status")?,
                review_status: row.try_get("review_status")?,
                bench_enabled: row.try_get("bench_enabled")?,
            })
        })
        .collect()
}

pub(super) async fn touch_delivery_verification(
    repo: &PgRepositories,
    project_id: &str,
    delivery_id: &str,
) -> Result<(), DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    sqlx::query(
        "UPDATE pm_delivery_verifications
         SET updated_at = clock_timestamp()
         WHERE project_id = $1 AND delivery_id = $2
           AND dispatch_state IN ('pending_dispatch', 'dispatched')",
    )
    .bind(project_id)
    .bind(delivery_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

pub(super) async fn mark_delivery_dispatched(
    repo: &PgRepositories,
    project_id: &str,
    delivery_id: &str,
    environment_id: &str,
    request_id: &str,
    request_json: &str,
    verifier_content_sha256: &str,
) -> Result<(), DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    sqlx::query(
        "UPDATE pm_delivery_verifications
         SET environment_id = $3,
             verifier_request_id = $4,
             verifier_request_json = $5,
             verifier_content_sha256 = $6,
             dispatch_state = 'dispatched',
             updated_at = clock_timestamp()
         WHERE project_id = $1 AND delivery_id = $2
           AND dispatch_state = 'pending_dispatch'",
    )
    .bind(project_id)
    .bind(delivery_id)
    .bind(environment_id)
    .bind(request_id)
    .bind(request_json)
    .bind(verifier_content_sha256)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

pub(super) async fn record_delivery_verification_outcome(
    repo: &PgRepositories,
    project_id: &str,
    delivery_id: &str,
    dispatch_state: &str,
    verification_status: &str,
    outcome: Option<&str>,
    receipt_json: Option<&Value>,
) -> Result<(), DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    sqlx::query(
        "UPDATE pm_delivery_verifications
         SET dispatch_state = $3,
             verification_status = $4,
             outcome = $5,
             receipt_json = $6,
             updated_at = clock_timestamp()
         WHERE project_id = $1 AND delivery_id = $2
           AND dispatch_state IN ('pending_dispatch', 'dispatched')",
    )
    .bind(project_id)
    .bind(delivery_id)
    .bind(dispatch_state)
    .bind(verification_status)
    .bind(outcome)
    .bind(receipt_json)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}
