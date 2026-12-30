//! Operator-only PG16 maintenance. No scheduler or request path invokes this.
use crate::{DataError, PgRepositories};
use serde::Serialize;
use sqlx::Row;

#[derive(Debug, Serialize)]
pub struct ExternalJobRetention {
    pub status: String,
    pub operation: String,
    pub pending: bool,
    pub jobs: i64,
    pub payload_bytes: i64,
    pub max_age_secs: f64,
    pub median_age_secs: f64,
    /// Stored bytes of eligible rows, before replacement (not projected savings).
    pub eligible_payload_bytes: i64,
}

// Replan replay compares the entire intent string. Decomposition may carry an
// inline plan. Only leaf submissions use a digest instead of the original body.
// Proposals have no job FK, so conservatively hold the entire target node.
const FENCE: &str = "
    j.status = 'DONE' AND NOT j.pending
    AND j.operation IN ('verify_draft', 'submit_proof')
    AND j.result_json IS NOT NULL
    AND greatest(j.created_at, j.updated_at) < extract(epoch FROM now())::float8 - $1::bigint
    AND NOT EXISTS (SELECT FROM nodes WHERE verifying_job_id = j.job_id)
    AND NOT EXISTS (SELECT FROM replan_proposals
                    WHERE target_node_id = j.node_id AND status = 'PENDING')";

// The columns are TEXT. Fail closed on malformed, ambiguous or non-jsonb
// inputs. An empty aggregate yields SQL NULL, including on subsequent runs.
// Hash the decoded UTF-8 field, independently of the assembled request digest.
fn replacement(hash: &str) -> String {
    format!(
        "
    CASE WHEN pg_input_is_valid(j.payload_json, 'jsonb')
              AND j.payload_json IS JSON OBJECT WITH UNIQUE KEYS
    THEN j.payload_json::jsonb || (
        SELECT jsonb_object_agg(key, jsonb_build_object(
            'compacted', true, 'original_bytes', octet_length(raw),
            'content_sha256', {hash}))
        FROM jsonb_each(j.payload_json::jsonb)
        CROSS JOIN LATERAL (SELECT convert_to(value #>> '{{}}', 'UTF8') AS raw) bytes
        WHERE key IN ('source', 'proof_body') AND jsonb_typeof(value) = 'string'
          AND octet_length(raw) >= 256
    ) END"
    )
}

// Even an uncompressed replacement (including its varlena header) must
// improve on the existing, possibly already TOAST-compressed column.
fn eligible() -> String {
    // Size a fixed-length digest without hashing every input on each scan.
    let candidate = replacement("repeat('0', 64)");
    format!("({FENCE}) AND pg_column_size(j.payload_json) > octet_length(({candidate})::text) + 4")
}

fn window(seconds: i64) -> Result<i64, DataError> {
    if seconds <= 0 {
        return Err(DataError::InvalidInput(
            "retention seconds must be positive".into(),
        ));
    }
    Ok(seconds)
}

impl PgRepositories {
    /// Full scan on demand. Ages are seconds since creation, using one PG clock.
    pub async fn external_job_retention_stats(
        &self,
        older_than_secs: i64,
    ) -> Result<Vec<ExternalJobRetention>, DataError> {
        let seconds = window(older_than_secs)?;
        let sql = format!(
            "SELECT status, operation, pending, count(*) AS jobs,
                    sum(pg_column_size(j.payload_json)) AS payload_bytes,
                    max(age_secs) AS max_age_secs,
                    percentile_cont(0.5) WITHIN GROUP (ORDER BY age_secs) AS median_age_secs,
                    sum(CASE WHEN {} THEN pg_column_size(j.payload_json) ELSE 0 END)
                        AS eligible_payload_bytes
             FROM external_verification_jobs j
             CROSS JOIN LATERAL (SELECT extract(epoch FROM now())::float8 - j.created_at AS age_secs) ages
             GROUP BY status, operation, pending ORDER BY status, operation, pending",
            eligible()
        );
        let mut tx = self.pool.begin_read_only().await?;
        let rows = sqlx::query(&sql).bind(seconds).fetch_all(&mut *tx).await?;
        tx.commit().await?;
        rows.iter()
            .map(|row| {
                Ok(ExternalJobRetention {
                    status: row.try_get("status")?,
                    operation: row.try_get("operation")?,
                    pending: row.try_get("pending")?,
                    jobs: row.try_get("jobs")?,
                    payload_bytes: row.try_get("payload_bytes")?,
                    max_age_secs: row.try_get("max_age_secs")?,
                    median_age_secs: row.try_get("median_age_secs")?,
                    eligible_payload_bytes: row.try_get("eligible_payload_bytes")?,
                })
            })
            .collect()
    }

    /// Irreversible without a backup. Run one explicit, bounded batch only
    /// after the appeal window has closed and the original inputs are secured.
    pub async fn compact_settled_external_job_payloads(
        &self,
        older_than_secs: i64,
        limit: i64,
    ) -> Result<u64, DataError> {
        let seconds = window(older_than_secs)?;
        if !(1..=256).contains(&limit) {
            return Err(DataError::InvalidInput(
                "batch limit must be 1..=256".into(),
            ));
        }
        let mut tx = self.pool.begin_read_write().await?;
        // Match settlement's nodes -> jobs lock order. Proposal creation locks
        // the target node. Recheck references in a fresh snapshot after locking.
        let select = format!(
            "SELECT j.job_id FROM nodes n JOIN external_verification_jobs j USING (node_id)
             WHERE {} ORDER BY j.job_id LIMIT $2
             FOR UPDATE OF n, j SKIP LOCKED",
            eligible()
        );
        let ids: Vec<String> = sqlx::query_scalar(&select)
            .bind(seconds)
            .bind(limit)
            .fetch_all(&mut *tx)
            .await?;
        let update = format!(
            "UPDATE external_verification_jobs j SET payload_json = ({})::text
             WHERE j.job_id = ANY($2) AND {FENCE}",
            replacement("encode(sha256(raw), 'hex')")
        );
        let changed = sqlx::query(&update)
            .bind(seconds)
            .bind(ids)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(changed.rows_affected())
    }
}
