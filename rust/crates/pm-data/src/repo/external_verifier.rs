//! PostgreSQL repository for external `ProofMesh-Verifier` dispatches (`migration 0028`, #985).

use super::{NodeWriteRepository, PgRepositories};
use crate::DataError;
use async_trait::async_trait;
use pm_domain::{
    CommitVerifiedProofRequest, CreateExternalVerificationJobRequest,
    DeliveryVerificationCandidate, ExternalVerificationJobRecord, LeafDependencyStatement,
    LeafVerificationContext,
};
use serde_json::{json, Value};
use sqlx::{postgres::PgRow, Row};
use std::collections::HashMap;

#[async_trait]
pub trait ExternalVerifierRepository: Send + Sync {
    async fn load_leaf_verification_context(
        &self,
        node_id: &str,
    ) -> Result<Option<LeafVerificationContext>, DataError>;

    async fn find_external_job_by_key(
        &self,
        operation: &str,
        member_id: &str,
        agent_id: &str,
        node_id: &str,
        lease_epoch: i32,
        submission_id: &str,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError>;

    async fn insert_external_job(
        &self,
        req: &CreateExternalVerificationJobRequest,
    ) -> Result<ExternalVerificationJobRecord, DataError>;

    async fn get_external_job(
        &self,
        job_id: &str,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError>;

    async fn list_pending_external_jobs(
        &self,
        limit: i64,
    ) -> Result<Vec<ExternalVerificationJobRecord>, DataError>;

    async fn complete_external_job(
        &self,
        job_id: &str,
        result_json: &str,
        now: f64,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError>;

    async fn commit_verified_proof_and_complete_job(
        &self,
        commit_req: &CommitVerifiedProofRequest,
        job_id: &str,
        submission_id: &str,
        now: f64,
    ) -> Result<ExternalVerificationJobRecord, DataError>;

    async fn list_active_delivery_verifications(
        &self,
        limit: i64,
    ) -> Result<Vec<DeliveryVerificationCandidate>, DataError>;

    async fn mark_delivery_dispatched(
        &self,
        project_id: &str,
        delivery_id: &str,
        environment_id: &str,
        request_id: &str,
        request_json: &str,
        verifier_content_sha256: &str,
    ) -> Result<(), DataError>;

    async fn record_delivery_verification_outcome(
        &self,
        project_id: &str,
        delivery_id: &str,
        dispatch_state: &str,
        verification_status: &str,
        outcome: Option<&str>,
        receipt_json: Option<&Value>,
    ) -> Result<(), DataError>;
}

fn decode_str_vec(raw: &str) -> Result<Vec<String>, DataError> {
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_str::<Vec<String>>(raw)
        .map_err(|err| DataError::Decode(format!("invalid JSON string array: {err}")))
}

fn decode_external_job(row: &PgRow) -> Result<ExternalVerificationJobRecord, DataError> {
    Ok(ExternalVerificationJobRecord {
        job_id: row.try_get("job_id")?,
        operation: row.try_get("operation")?,
        node_id: row.try_get("node_id")?,
        task_id: row.try_get("task_id")?,
        node_version: row.try_get("node_version")?,
        lease_epoch: row.try_get("lease_epoch")?,
        agent_id: row.try_get("agent_id")?,
        member_id: row.try_get("member_id")?,
        authenticated_member: row.try_get("authenticated_member")?,
        instance_session: row.try_get("instance_session")?,
        submission_id: row.try_get("submission_id")?,
        explicit_submission: row.try_get("explicit_submission")?,
        request_digest: row.try_get("request_digest")?,
        payload_json: row.try_get("payload_json")?,
        verifier_target: row.try_get("verifier_target")?,
        verifier_request_id: row.try_get("verifier_request_id")?,
        verifier_request_json: row.try_get("verifier_request_json")?,
        status: row.try_get("status")?,
        pending: row.try_get("pending")?,
        result_json: row.try_get("result_json")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

const SELECT_EXTERNAL_JOB_COLUMNS: &str = "
    job_id, operation, node_id, task_id, node_version, lease_epoch,
    agent_id, member_id, authenticated_member, instance_session,
    submission_id, explicit_submission, request_digest, payload_json,
    verifier_target, verifier_request_id, verifier_request_json,
    status, pending, result_json, created_at, updated_at";

#[async_trait]
impl ExternalVerifierRepository for PgRepositories {
    async fn load_leaf_verification_context(
        &self,
        node_id: &str,
    ) -> Result<Option<LeafVerificationContext>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let row = sqlx::query(
            "SELECT n.node_id, n.task_id, n.version, n.lease_epoch, n.status,
                    n.claimed_by, n.lease_expires_at, n.statement,
                    n.imports AS node_imports, n.depends_on,
                    t.imports AS task_imports, t.allowed_imports,
                    t.shared_prelude, t.module_name, t.backend
             FROM nodes n
             JOIN tasks t ON t.task_id = n.task_id
             WHERE n.node_id = $1",
        )
        .bind(node_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            tx.commit().await?;
            return Ok(None);
        };
        let task_id: String = row.try_get("task_id")?;
        let dep_ids = decode_str_vec(&row.try_get::<String, _>("depends_on")?)?;
        let mut deps = Vec::with_capacity(dep_ids.len());
        if !dep_ids.is_empty() {
            let dep_rows = sqlx::query(
                "SELECT node_id, statement, imports
                 FROM nodes
                 WHERE task_id = $1 AND node_id = ANY($2)",
            )
            .bind(&task_id)
            .bind(&dep_ids)
            .fetch_all(&mut *tx)
            .await?;
            let mut by_id = HashMap::with_capacity(dep_rows.len());
            for dep_row in dep_rows {
                let id: String = dep_row.try_get("node_id")?;
                let statement: String = dep_row.try_get("statement")?;
                let imports = decode_str_vec(&dep_row.try_get::<String, _>("imports")?)?;
                by_id.insert(
                    id.clone(),
                    LeafDependencyStatement {
                        node_id: id,
                        statement,
                        imports,
                    },
                );
            }
            for dep_id in dep_ids {
                if let Some(dep) = by_id.remove(&dep_id) {
                    deps.push(dep);
                }
            }
        }
        let ctx = LeafVerificationContext {
            node_id: row.try_get("node_id")?,
            task_id,
            node_version: row.try_get("version")?,
            lease_epoch: row.try_get("lease_epoch")?,
            status: row.try_get("status")?,
            claimed_by: row.try_get("claimed_by")?,
            lease_expires_at: row.try_get("lease_expires_at")?,
            statement: row.try_get("statement")?,
            node_imports: decode_str_vec(&row.try_get::<String, _>("node_imports")?)?,
            task_imports: decode_str_vec(&row.try_get::<String, _>("task_imports")?)?,
            allowed_imports: decode_str_vec(&row.try_get::<String, _>("allowed_imports")?)?,
            shared_prelude: row.try_get("shared_prelude")?,
            module_name: row.try_get("module_name")?,
            backend: row.try_get("backend")?,
            deps,
        };
        tx.commit().await?;
        Ok(Some(ctx))
    }

    async fn find_external_job_by_key(
        &self,
        operation: &str,
        member_id: &str,
        agent_id: &str,
        node_id: &str,
        lease_epoch: i32,
        submission_id: &str,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let sql = format!(
            "SELECT {SELECT_EXTERNAL_JOB_COLUMNS}
             FROM external_verification_jobs
             WHERE operation = $1 AND member_id = $2 AND agent_id = $3
               AND node_id = $4 AND lease_epoch = $5 AND submission_id = $6"
        );
        let row = sqlx::query(&sql)
            .bind(operation)
            .bind(member_id)
            .bind(agent_id)
            .bind(node_id)
            .bind(lease_epoch)
            .bind(submission_id)
            .fetch_optional(&mut *tx)
            .await?;
        tx.commit().await?;
        row.as_ref().map(decode_external_job).transpose()
    }

    async fn insert_external_job(
        &self,
        req: &CreateExternalVerificationJobRequest,
    ) -> Result<ExternalVerificationJobRecord, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let sql = format!(
            "INSERT INTO external_verification_jobs (
                job_id, operation, node_id, task_id, node_version, lease_epoch,
                agent_id, member_id, authenticated_member, instance_session,
                submission_id, explicit_submission, request_digest, payload_json,
                verifier_target, verifier_request_id, verifier_request_json,
                status, pending, result_json, created_at, updated_at
             ) VALUES (
                $1, $2, $3, $4, $5, $6,
                $7, $8, $9, $10,
                $11, $12, $13, $14,
                $15, $16, $17,
                'QUEUED', TRUE, NULL, $18, $18
             )
             ON CONFLICT (operation, member_id, agent_id, node_id, lease_epoch, submission_id)
             DO NOTHING
             RETURNING {SELECT_EXTERNAL_JOB_COLUMNS}"
        );
        let inserted = sqlx::query(&sql)
            .bind(&req.job_id)
            .bind(&req.operation)
            .bind(&req.node_id)
            .bind(&req.task_id)
            .bind(req.node_version)
            .bind(req.lease_epoch)
            .bind(&req.agent_id)
            .bind(&req.member_id)
            .bind(&req.authenticated_member)
            .bind(&req.instance_session)
            .bind(&req.submission_id)
            .bind(req.explicit_submission)
            .bind(&req.request_digest)
            .bind(&req.payload_json)
            .bind(&req.verifier_target)
            .bind(&req.verifier_request_id)
            .bind(&req.verifier_request_json)
            .bind(req.now)
            .fetch_optional(&mut *tx)
            .await?;
        let record = if let Some(row) = inserted {
            decode_external_job(&row)?
        } else {
            let lookup_sql = format!(
                "SELECT {SELECT_EXTERNAL_JOB_COLUMNS}
                 FROM external_verification_jobs
                 WHERE operation = $1 AND member_id = $2 AND agent_id = $3
                   AND node_id = $4 AND lease_epoch = $5 AND submission_id = $6"
            );
            let existing = sqlx::query(&lookup_sql)
                .bind(&req.operation)
                .bind(&req.member_id)
                .bind(&req.agent_id)
                .bind(&req.node_id)
                .bind(req.lease_epoch)
                .bind(&req.submission_id)
                .fetch_one(&mut *tx)
                .await?;
            let existing = decode_external_job(&existing)?;
            if existing.request_digest != req.request_digest {
                return Err(DataError::Conflict(
                    "submission_id already used with different payload".into(),
                ));
            }
            existing
        };
        tx.commit().await?;
        Ok(record)
    }

    async fn get_external_job(
        &self,
        job_id: &str,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let sql = format!(
            "SELECT {SELECT_EXTERNAL_JOB_COLUMNS}
             FROM external_verification_jobs
             WHERE job_id = $1"
        );
        let row = sqlx::query(&sql)
            .bind(job_id)
            .fetch_optional(&mut *tx)
            .await?;
        tx.commit().await?;
        row.as_ref().map(decode_external_job).transpose()
    }

    async fn list_pending_external_jobs(
        &self,
        limit: i64,
    ) -> Result<Vec<ExternalVerificationJobRecord>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let sql = format!(
            "SELECT {SELECT_EXTERNAL_JOB_COLUMNS}
             FROM external_verification_jobs
             WHERE pending = TRUE
             ORDER BY updated_at ASC
             LIMIT $1"
        );
        let rows = sqlx::query(&sql)
            .bind(limit.clamp(1, 256))
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        rows.iter().map(decode_external_job).collect()
    }

    async fn complete_external_job(
        &self,
        job_id: &str,
        result_json: &str,
        now: f64,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let sql = format!(
            "UPDATE external_verification_jobs
             SET status = 'DONE',
                 pending = FALSE,
                 result_json = COALESCE(result_json, $2),
                 updated_at = $3
             WHERE job_id = $1
             RETURNING {SELECT_EXTERNAL_JOB_COLUMNS}"
        );
        let row = sqlx::query(&sql)
            .bind(job_id)
            .bind(result_json)
            .bind(now)
            .fetch_optional(&mut *tx)
            .await?;
        tx.commit().await?;
        row.as_ref().map(decode_external_job).transpose()
    }

    async fn commit_verified_proof_and_complete_job(
        &self,
        commit_req: &CommitVerifiedProofRequest,
        job_id: &str,
        submission_id: &str,
        now: f64,
    ) -> Result<ExternalVerificationJobRecord, DataError> {
        let result_json = match NodeWriteRepository::commit_verified_proof(self, commit_req).await {
            Ok(outcome) => json!({
                "ok": true,
                "verified": true,
                "trusted": true,
                "compiler_checked": true,
                "node_id": outcome.node_id,
                "task_id": outcome.task_id,
                "version": outcome.version,
                "lease_epoch": outcome.lease_epoch,
                "status": outcome.status,
                "task_ready_for_merge": outcome.task_ready_for_merge,
                "merge_version": outcome.merge_version,
                "replayed": outcome.replayed,
                "submission_id": submission_id,
            })
            .to_string(),
            Err(DataError::Conflict(msg)) => json!({
                "ok": false,
                "verified": false,
                "trusted": true,
                "compiler_checked": true,
                "execution_class": "LEASE_CONFLICT",
                "retryable": false,
                "error": msg,
                "submission_id": submission_id,
            })
            .to_string(),
            Err(err) => return Err(err),
        };
        self.complete_external_job(job_id, &result_json, now)
            .await?
            .ok_or_else(|| DataError::NotFound(format!("external verification job {job_id}")))
    }

    async fn list_active_delivery_verifications(
        &self,
        limit: i64,
    ) -> Result<Vec<DeliveryVerificationCandidate>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let rows = sqlx::query(
            "SELECT v.project_id, v.delivery_id, v.work_id, v.work_version,
                    v.bench_id, v.manifest_version, v.delivery_kind, v.capability,
                    v.environment_id, v.verifier_request_id, v.verifier_request_json,
                    v.delivery_content_sha256, v.verifier_content_sha256, v.dispatch_state,
                    d.content, d.review_status, w.status AS work_status, b.enabled AS bench_enabled
             FROM pm_delivery_verifications v
             JOIN pm_deliveries d
               ON (d.project_id, d.delivery_id) = (v.project_id, v.delivery_id)
             JOIN pm_work_items w
               ON (w.project_id, w.work_id) = (v.project_id, v.work_id)
             JOIN pm_project_benches b
               ON (b.project_id, b.bench_id) = (v.project_id, v.bench_id)
             WHERE v.dispatch_state IN ('pending_dispatch', 'dispatched')
             ORDER BY v.updated_at ASC
             LIMIT $1",
        )
        .bind(limit.clamp(1, 256))
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        rows.into_iter()
            .map(|row| {
                let version_i64: i64 = row.try_get("work_version")?;
                let work_version = u64::try_from(version_i64)
                    .map_err(|_| DataError::Decode("negative work_version".into()))?;
                Ok(DeliveryVerificationCandidate {
                    project_id: row.try_get("project_id")?,
                    delivery_id: row.try_get("delivery_id")?,
                    work_id: row.try_get("work_id")?,
                    work_version,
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
                    work_status: row.try_get("work_status")?,
                    review_status: row.try_get("review_status")?,
                    bench_enabled: row.try_get("bench_enabled")?,
                })
            })
            .collect()
    }

    async fn mark_delivery_dispatched(
        &self,
        project_id: &str,
        delivery_id: &str,
        environment_id: &str,
        request_id: &str,
        request_json: &str,
        verifier_content_sha256: &str,
    ) -> Result<(), DataError> {
        let mut tx = self.pool.begin_read_write().await?;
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

    async fn record_delivery_verification_outcome(
        &self,
        project_id: &str,
        delivery_id: &str,
        dispatch_state: &str,
        verification_status: &str,
        outcome: Option<&str>,
        receipt_json: Option<&Value>,
    ) -> Result<(), DataError> {
        let mut tx = self.pool.begin_read_write().await?;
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
}
