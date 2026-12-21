//! PostgreSQL repository for external `ProofMesh-Verifier` dispatches (`migration 0028`, #985).

use super::{
    nodes::{
        execute_commit_decomposition_in_tx, execute_commit_verified_proof_in_tx,
        NodeWriteRepository,
    },
    PgRepositories,
};
use crate::DataError;
use async_trait::async_trait;
use pm_domain::{
    CommitDecompositionOutcome, CommitDecompositionRequest, CommitVerifiedProofRequest,
    CreateExternalVerificationJobRequest, DecompositionVerificationContext,
    DeliveryVerificationCandidate, ExternalVerificationJobRecord, LeafDependencyStatement,
    LeafVerificationContext, ReserveExternalJobOutcome,
};
use serde_json::{json, Value};
use sqlx::{postgres::PgRow, Acquire, Row};
use std::collections::{BTreeSet, HashMap};

#[async_trait]
pub trait ExternalVerifierRepository: Send + Sync {
    async fn load_leaf_verification_context(
        &self,
        node_id: &str,
    ) -> Result<Option<LeafVerificationContext>, DataError>;

    async fn load_decomposition_verification_context(
        &self,
        node_id: &str,
        shared_child_ids: &[String],
    ) -> Result<Option<DecompositionVerificationContext>, DataError>;

    async fn find_external_job_by_key(
        &self,
        operation: &str,
        member_id: &str,
        agent_id: &str,
        node_id: &str,
        lease_epoch: i32,
        submission_id: &str,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError>;

    /// Atomically verifies the active lease + attempt budget, inserts a pending
    /// `external_verification_jobs` row (or returns the conflicting existing row
    /// with `inserted = false`), clears `initial_activity_deadline_at`, extends
    /// the active lease within `session_deadline_at`, increments
    /// `verify_attempts_used`, and touches `contribution_sessions.last_activity_at`.
    async fn reserve_external_job(
        &self,
        req: &CreateExternalVerificationJobRequest,
    ) -> Result<ReserveExternalJobOutcome, DataError>;

    /// Attaches the external `verifier_request_id` / `verifier_request_json`
    /// returned by an external server (e.g. `pm-draft-server`) to a reserved row.
    async fn attach_external_job_request(
        &self,
        job_id: &str,
        verifier_request_id: &str,
        verifier_request_json: &str,
        now: f64,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError>;

    /// Rolls back a freshly reserved row when the immediate outbound dispatch
    /// fails before the external verifier accepts the job.
    async fn abort_reserved_external_job(
        &self,
        job_id: &str,
        node_id: &str,
        lease_epoch: i32,
    ) -> Result<(), DataError>;

    async fn get_external_job(
        &self,
        job_id: &str,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError>;

    async fn list_pending_external_jobs(
        &self,
        limit: i64,
    ) -> Result<Vec<ExternalVerificationJobRecord>, DataError>;

    async fn touch_external_job(&self, job_id: &str, now: f64) -> Result<(), DataError>;

    async fn complete_external_job(
        &self,
        job_id: &str,
        result_json: &str,
        now: f64,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError>;

    /// Atomically locks the `external_verification_jobs` row (`FOR UPDATE`),
    /// commits the verified leaf proof inside a nested PostgreSQL savepoint,
    /// and settles `external_verification_jobs` in the SAME outer transaction.
    async fn commit_verified_proof_and_complete_job(
        &self,
        commit_req: &CommitVerifiedProofRequest,
        job_id: &str,
        submission_id: &str,
        now: f64,
    ) -> Result<ExternalVerificationJobRecord, DataError>;

    /// Atomically locks the `external_verification_jobs` row (`FOR UPDATE`),
    /// commits the verified decomposition inside a nested PostgreSQL savepoint,
    /// and settles `external_verification_jobs` in the SAME outer transaction.
    async fn commit_decomposition_and_complete_job(
        &self,
        commit_req: &CommitDecompositionRequest,
        job_id: &str,
        now: f64,
    ) -> Result<ExternalVerificationJobRecord, DataError>;

    /// Direct commit path used ONLY for non-Lean (`backend == "mock"`) tasks.
    async fn commit_mock_decomposition(
        &self,
        commit_req: &CommitDecompositionRequest,
    ) -> Result<CommitDecompositionOutcome, DataError>;

    /// Marks stale `pending_dispatch` v4 delivery verifications whose delivery
    /// was already rejected (`needs_revision`) or superseded by a newer work
    /// version as `'skipped'` so they never get dispatched or starve the queue.
    async fn skip_superseded_delivery_verifications(&self) -> Result<u64, DataError>;

    /// Lists active v4 delivery verification rows matching `capability` that are
    /// ready to poll (`dispatched`) or eligible to dispatch (`pending_dispatch`
    /// with enabled bench, pending review, current work version, and active
    /// submitted/accepted work status).
    async fn list_active_delivery_verifications(
        &self,
        capability: &str,
        limit: i64,
    ) -> Result<Vec<DeliveryVerificationCandidate>, DataError>;

    async fn touch_delivery_verification(
        &self,
        project_id: &str,
        delivery_id: &str,
    ) -> Result<(), DataError>;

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

async fn record_external_verification_run(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    job: &ExternalVerificationJobRecord,
    result_json: &str,
    now: f64,
) -> Result<(), DataError> {
    let val: Value = serde_json::from_str(result_json).unwrap_or(Value::Null);
    let tier = match job.operation.as_str() {
        "verify_draft" => "DRAFT",
        "submit_skeleton" | "submit_refinement" => "GLUE",
        _ => "L1",
    };
    let ok = val.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let compiler_checked = val
        .get("compiler_checked")
        .and_then(Value::as_bool)
        .unwrap_or(ok);
    let raw_exec = val.get("execution_class").and_then(Value::as_str);
    let execution_class = if ok {
        None
    } else {
        match raw_exec {
            Some("PROOF_REJECTED") => Some("LEAN_DIAG"),
            other => other,
        }
    };
    let guard_ok =
        i32::from(ok || !matches!(raw_exec, Some("ENV_FAULT" | "RESOURCE_LIMIT" | "TRANSPORT")));
    let counts_toward = i32::from(ok || matches!(raw_exec, Some("PROOF_REJECTED" | "LEAN_DIAG")));
    let duration_ms = ((now - job.created_at).max(0.0) * 1000.0).round() as i64;
    let lean_error_digest: String = val
        .get("lean_error_digest")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| val.get("error").and_then(Value::as_str))
        .unwrap_or("")
        .chars()
        .take(300)
        .collect();
    let is_glue = matches!(
        job.operation.as_str(),
        "submit_skeleton" | "submit_refinement"
    );
    let verifiable_fact = val
        .get("verifiable_fact")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(if ok {
            if job.operation == "verify_draft" {
                "Lean elaborated a draft with placeholders permitted"
            } else if is_glue {
                "Lean compiled the decomposition glue"
            } else {
                "Lean compiled the frozen theorem"
            }
        } else if compiler_checked {
            if is_glue {
                "Lean rejected the decomposition glue"
            } else {
                "Lean rejected the generated source"
            }
        } else {
            ""
        });

    sqlx::query(
        "INSERT INTO verifications(
             node_id, lease_epoch, tier, backend, ok, guard_ok, duration_ms,
             peak_rss_mb, lean_error_digest, verifiable_fact, compiler_checked,
             execution_class, counts_toward_job_outcome
         )
         SELECT $1, $2, $3, 'lean', $4, $5, $6, NULL, $7, $8, $9, $10, $11
         WHERE EXISTS (SELECT 1 FROM nodes WHERE node_id = $1)",
    )
    .bind(&job.node_id)
    .bind(job.lease_epoch)
    .bind(tier)
    .bind(i32::from(ok))
    .bind(guard_ok)
    .bind(duration_ms)
    .bind(&lean_error_digest)
    .bind(verifiable_fact)
    .bind(i32::from(compiler_checked))
    .bind(execution_class)
    .bind(counts_toward)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn load_leaf_context_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    node_id: &str,
) -> Result<Option<LeafVerificationContext>, DataError> {
    let row = sqlx::query(
        "SELECT n.node_id, n.task_id, n.version, n.lease_epoch, n.status,
                n.claimed_by, n.lease_expires_at,
                n.max_verify_attempts, n.verify_attempts_used, n.session_deadline_at,
                n.statement, n.imports AS node_imports, n.depends_on,
                t.imports AS task_imports, t.allowed_imports,
                t.shared_prelude, t.module_name, t.backend
         FROM nodes n
         JOIN tasks t ON t.task_id = n.task_id
         WHERE n.node_id = $1",
    )
    .bind(node_id)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(row) = row else {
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
        .fetch_all(&mut **tx)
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
    Ok(Some(LeafVerificationContext {
        node_id: row.try_get("node_id")?,
        task_id,
        node_version: row.try_get("version")?,
        lease_epoch: row.try_get("lease_epoch")?,
        status: row.try_get("status")?,
        claimed_by: row.try_get("claimed_by")?,
        lease_expires_at: row.try_get("lease_expires_at")?,
        max_verify_attempts: row.try_get("max_verify_attempts")?,
        verify_attempts_used: row.try_get("verify_attempts_used")?,
        session_deadline_at: row.try_get("session_deadline_at")?,
        statement: row.try_get("statement")?,
        node_imports: decode_str_vec(&row.try_get::<String, _>("node_imports")?)?,
        task_imports: decode_str_vec(&row.try_get::<String, _>("task_imports")?)?,
        allowed_imports: decode_str_vec(&row.try_get::<String, _>("allowed_imports")?)?,
        shared_prelude: row.try_get("shared_prelude")?,
        module_name: row.try_get("module_name")?,
        backend: row.try_get("backend")?,
        deps,
    }))
}

#[async_trait]
impl ExternalVerifierRepository for PgRepositories {
    async fn load_leaf_verification_context(
        &self,
        node_id: &str,
    ) -> Result<Option<LeafVerificationContext>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let ctx = load_leaf_context_in_tx(&mut tx, node_id).await?;
        tx.commit().await?;
        Ok(ctx)
    }

    async fn load_decomposition_verification_context(
        &self,
        node_id: &str,
        shared_child_ids: &[String],
    ) -> Result<Option<DecompositionVerificationContext>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let Some(leaf) = load_leaf_context_in_tx(&mut tx, node_id).await? else {
            tx.commit().await?;
            return Ok(None);
        };
        let mut unique_shared = Vec::with_capacity(shared_child_ids.len());
        let mut seen = BTreeSet::new();
        for shared_id in shared_child_ids {
            if !seen.insert(shared_id.as_str()) {
                continue;
            }
            if shared_id == node_id {
                return Err(DataError::Conflict(
                    "cannot reference parent node as its own shared child".into(),
                ));
            }
            unique_shared.push(shared_id.clone());
        }
        let mut shared_children = Vec::with_capacity(unique_shared.len());
        if !unique_shared.is_empty() {
            let rows = sqlx::query(
                "SELECT node_id, task_id, status, statement, imports
                 FROM nodes
                 WHERE node_id = ANY($1)",
            )
            .bind(&unique_shared)
            .fetch_all(&mut *tx)
            .await?;
            let mut by_id = HashMap::with_capacity(rows.len());
            for row in rows {
                let id: String = row.try_get("node_id")?;
                let task_id: String = row.try_get("task_id")?;
                let status: String = row.try_get("status")?;
                let statement: String = row.try_get("statement")?;
                let imports = decode_str_vec(&row.try_get::<String, _>("imports")?)?;
                by_id.insert(id, (task_id, status, statement, imports));
            }
            for shared_id in unique_shared {
                let Some((task_id, status, statement, imports)) = by_id.remove(&shared_id) else {
                    return Err(DataError::NotFound(format!("shared child {shared_id}")));
                };
                if task_id != leaf.task_id {
                    return Err(DataError::Conflict(format!(
                        "shared child {shared_id} belongs to a different task"
                    )));
                }
                if status == "PRUNED" {
                    return Err(DataError::Conflict(format!(
                        "shared child {shared_id} is PRUNED"
                    )));
                }
                shared_children.push(LeafDependencyStatement {
                    node_id: shared_id,
                    statement,
                    imports,
                });
            }
        }
        tx.commit().await?;
        Ok(Some(DecompositionVerificationContext {
            leaf,
            shared_children,
        }))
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

    async fn reserve_external_job(
        &self,
        req: &CreateExternalVerificationJobRequest,
    ) -> Result<ReserveExternalJobOutcome, DataError> {
        let mut tx = self.pool.begin_read_write().await?;

        // Fast-path replay lookup before taking a write lock on `nodes`.
        let lookup_sql = format!(
            "SELECT {SELECT_EXTERNAL_JOB_COLUMNS}
             FROM external_verification_jobs
             WHERE operation = $1 AND member_id = $2 AND agent_id = $3
               AND node_id = $4 AND lease_epoch = $5 AND submission_id = $6"
        );
        if let Some(existing) = sqlx::query(&lookup_sql)
            .bind(&req.operation)
            .bind(&req.member_id)
            .bind(&req.agent_id)
            .bind(&req.node_id)
            .bind(req.lease_epoch)
            .bind(&req.submission_id)
            .fetch_optional(&mut *tx)
            .await?
        {
            tx.commit().await?;
            return Ok(ReserveExternalJobOutcome {
                record: decode_external_job(&existing)?,
                inserted: false,
            });
        }

        // Lock the node row to serialize lease checks, attempt budgets, and
        // activity/expiry updates before inserting the reservation row.
        let node = sqlx::query(
            "SELECT status, version, lease_epoch, claimed_by, lease_expires_at,
                    session_deadline_at, max_verify_attempts, verify_attempts_used
             FROM nodes WHERE node_id = $1 FOR UPDATE",
        )
        .bind(&req.node_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(node) = node else {
            return Err(DataError::NotFound(format!("node {}", req.node_id)));
        };
        let status: String = node.try_get("status")?;
        let version: i32 = node.try_get("version")?;
        let current_epoch: i32 = node.try_get("lease_epoch")?;
        let claimed_by: Option<String> = node.try_get("claimed_by")?;
        let lease_expires_at: Option<f64> = node.try_get("lease_expires_at")?;
        let session_deadline_at: Option<f64> = node.try_get("session_deadline_at")?;
        let max_verify_attempts: Option<i32> = node.try_get("max_verify_attempts")?;
        let verify_attempts_used: i32 = node.try_get("verify_attempts_used")?;

        if status != "LEASED"
            || claimed_by.as_deref() != Some(req.agent_id.as_str())
            || !lease_expires_at.is_some_and(|exp| exp > req.now)
            || current_epoch != req.lease_epoch
            || version != req.node_version
        {
            return Err(DataError::Conflict(format!(
                "stale or inactive lease for {}",
                req.operation
            )));
        }
        if let Some(max_attempts) = max_verify_attempts {
            if verify_attempts_used >= max_attempts {
                return Err(DataError::Conflict(
                    "max_verify_attempts budget exhausted for this lease".into(),
                ));
            }
        }

        let insert_sql = format!(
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
        let inserted = sqlx::query(&insert_sql)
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

        let outcome = if let Some(row) = inserted {
            let proposed_expiry = req.now + req.lease_ttl_seconds.max(60.0);
            let bounded_expiry = match session_deadline_at {
                Some(deadline) => proposed_expiry.min(deadline),
                None => proposed_expiry,
            };
            let next_expiry = lease_expires_at.unwrap_or(req.now).max(bounded_expiry);
            sqlx::query(
                "UPDATE nodes
                 SET initial_activity_deadline_at = NULL,
                     lease_expires_at = $1,
                     verify_attempts_used = verify_attempts_used + 1
                 WHERE node_id = $2 AND lease_epoch = $3",
            )
            .bind(next_expiry)
            .bind(&req.node_id)
            .bind(current_epoch)
            .execute(&mut *tx)
            .await?;

            sqlx::query(
                "UPDATE contribution_sessions
                 SET last_activity_at = GREATEST(last_activity_at, $1),
                     active_seconds = GREATEST(0.0, GREATEST(last_activity_at, $1) - started_at)
                 WHERE node_id = $2 AND lease_epoch = $3 AND outcome = 'ACTIVE'",
            )
            .bind(req.now)
            .bind(&req.node_id)
            .bind(current_epoch)
            .execute(&mut *tx)
            .await?;

            ReserveExternalJobOutcome {
                record: decode_external_job(&row)?,
                inserted: true,
            }
        } else {
            let existing = sqlx::query(&lookup_sql)
                .bind(&req.operation)
                .bind(&req.member_id)
                .bind(&req.agent_id)
                .bind(&req.node_id)
                .bind(req.lease_epoch)
                .bind(&req.submission_id)
                .fetch_one(&mut *tx)
                .await?;
            ReserveExternalJobOutcome {
                record: decode_external_job(&existing)?,
                inserted: false,
            }
        };
        tx.commit().await?;
        Ok(outcome)
    }

    async fn attach_external_job_request(
        &self,
        job_id: &str,
        verifier_request_id: &str,
        verifier_request_json: &str,
        now: f64,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let sql = format!(
            "UPDATE external_verification_jobs
             SET verifier_request_id = $2,
                 verifier_request_json = $3,
                 updated_at = $4
             WHERE job_id = $1 AND pending = TRUE
             RETURNING {SELECT_EXTERNAL_JOB_COLUMNS}"
        );
        let row = sqlx::query(&sql)
            .bind(job_id)
            .bind(verifier_request_id)
            .bind(verifier_request_json)
            .bind(now)
            .fetch_optional(&mut *tx)
            .await?;
        tx.commit().await?;
        row.as_ref().map(decode_external_job).transpose()
    }

    async fn abort_reserved_external_job(
        &self,
        job_id: &str,
        node_id: &str,
        lease_epoch: i32,
    ) -> Result<(), DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let deleted = sqlx::query(
            "DELETE FROM external_verification_jobs
             WHERE job_id = $1 AND pending = TRUE",
        )
        .bind(job_id)
        .execute(&mut *tx)
        .await?;
        if deleted.rows_affected() == 1 {
            sqlx::query(
                "UPDATE nodes
                 SET verify_attempts_used = GREATEST(0, verify_attempts_used - 1)
                 WHERE node_id = $1 AND lease_epoch = $2",
            )
            .bind(node_id)
            .bind(lease_epoch)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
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

    async fn touch_external_job(&self, job_id: &str, now: f64) -> Result<(), DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        sqlx::query(
            "UPDATE external_verification_jobs
             SET updated_at = $2
             WHERE job_id = $1 AND pending = TRUE",
        )
        .bind(job_id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn complete_external_job(
        &self,
        job_id: &str,
        result_json: &str,
        now: f64,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let update_sql = format!(
            "UPDATE external_verification_jobs
             SET status = 'DONE',
                 pending = FALSE,
                 result_json = COALESCE(result_json, $2),
                 updated_at = $3
             WHERE job_id = $1 AND pending = TRUE
             RETURNING {SELECT_EXTERNAL_JOB_COLUMNS}"
        );
        if let Some(row) = sqlx::query(&update_sql)
            .bind(job_id)
            .bind(result_json)
            .bind(now)
            .fetch_optional(&mut *tx)
            .await?
        {
            let settled = decode_external_job(&row)?;
            record_external_verification_run(
                &mut tx,
                &settled,
                settled.result_json.as_deref().unwrap_or(result_json),
                now,
            )
            .await?;
            tx.commit().await?;
            return Ok(Some(settled));
        }
        let select_sql = format!(
            "SELECT {SELECT_EXTERNAL_JOB_COLUMNS}
             FROM external_verification_jobs
             WHERE job_id = $1"
        );
        let row = sqlx::query(&select_sql)
            .bind(job_id)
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
        // Single-transaction atomic settlement: lock `external_verification_jobs`
        // row FIRST (`external_verification_jobs -> nodes -> tasks`), short-circuit
        // if another reconciler already settled it, run `commit_verified_proof`
        // inside a savepoint, and mark `DONE` in the exact same outer commit.
        let mut tx = self.pool.begin_read_write().await?;
        let lock_sql = format!(
            "SELECT {SELECT_EXTERNAL_JOB_COLUMNS}
             FROM external_verification_jobs
             WHERE job_id = $1
             FOR UPDATE"
        );
        let existing_row = sqlx::query(&lock_sql)
            .bind(job_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| DataError::NotFound(format!("external verification job {job_id}")))?;
        let existing = decode_external_job(&existing_row)?;
        if !existing.pending {
            tx.commit().await?;
            return Ok(existing);
        }

        let mut sp = tx.begin().await?;
        let commit_res = execute_commit_verified_proof_in_tx(self, commit_req, &mut sp).await;
        let result_json = match commit_res {
            Ok(outcome) => {
                sp.commit().await?;
                json!({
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
                .to_string()
            }
            Err(DataError::Conflict(msg)) => {
                sp.rollback().await?;
                json!({
                    "ok": false,
                    "verified": false,
                    "trusted": true,
                    "compiler_checked": true,
                    "execution_class": "LEASE_CONFLICT",
                    "retryable": false,
                    "error": msg,
                    "submission_id": submission_id,
                })
                .to_string()
            }
            Err(err) => {
                let _ = sp.rollback().await;
                return Err(err);
            }
        };

        let update_sql = format!(
            "UPDATE external_verification_jobs
             SET status = 'DONE',
                 pending = FALSE,
                 result_json = $2,
                 updated_at = $3
             WHERE job_id = $1
             RETURNING {SELECT_EXTERNAL_JOB_COLUMNS}"
        );
        let settled_row = sqlx::query(&update_sql)
            .bind(job_id)
            .bind(&result_json)
            .bind(now)
            .fetch_one(&mut *tx)
            .await?;
        let settled = decode_external_job(&settled_row)?;
        record_external_verification_run(&mut tx, &settled, &result_json, now).await?;
        tx.commit().await?;
        Ok(settled)
    }

    async fn commit_decomposition_and_complete_job(
        &self,
        commit_req: &CommitDecompositionRequest,
        job_id: &str,
        now: f64,
    ) -> Result<ExternalVerificationJobRecord, DataError> {
        // Single-transaction atomic settlement: lock `external_verification_jobs`
        // row FIRST (`external_verification_jobs -> member_quota -> nodes -> tasks`),
        // short-circuit if another reconciler already settled it, run
        // `execute_commit_decomposition_in_tx` inside a savepoint, and mark `DONE`
        // in the exact same outer commit.
        let mut tx = self.pool.begin_read_write().await?;
        let lock_sql = format!(
            "SELECT {SELECT_EXTERNAL_JOB_COLUMNS}
             FROM external_verification_jobs
             WHERE job_id = $1
             FOR UPDATE"
        );
        let existing_row = sqlx::query(&lock_sql)
            .bind(job_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| DataError::NotFound(format!("external verification job {job_id}")))?;
        let existing = decode_external_job(&existing_row)?;
        if !existing.pending {
            tx.commit().await?;
            return Ok(existing);
        }

        let mut sp = tx.begin().await?;
        let commit_res = execute_commit_decomposition_in_tx(self, commit_req, &mut sp).await;
        let result_json = match commit_res {
            Ok(outcome) => {
                sp.commit().await?;
                json!({
                    "ok": true,
                    "verified": true,
                    "trusted": true,
                    "compiler_checked": true,
                    "decomposition": outcome,
                })
                .to_string()
            }
            Err(DataError::Conflict(msg) | DataError::NotFound(msg)) => {
                sp.rollback().await?;
                json!({
                    "ok": false,
                    "verified": false,
                    "trusted": true,
                    "compiler_checked": true,
                    "execution_class": "LEASE_CONFLICT",
                    "retryable": false,
                    "error": msg,
                })
                .to_string()
            }
            Err(err) => {
                let _ = sp.rollback().await;
                return Err(err);
            }
        };

        let update_sql = format!(
            "UPDATE external_verification_jobs
             SET status = 'DONE',
                 pending = FALSE,
                 result_json = $2,
                 updated_at = $3
             WHERE job_id = $1
             RETURNING {SELECT_EXTERNAL_JOB_COLUMNS}"
        );
        let settled_row = sqlx::query(&update_sql)
            .bind(job_id)
            .bind(&result_json)
            .bind(now)
            .fetch_one(&mut *tx)
            .await?;
        let settled = decode_external_job(&settled_row)?;
        record_external_verification_run(&mut tx, &settled, &result_json, now).await?;
        tx.commit().await?;
        Ok(settled)
    }

    async fn commit_mock_decomposition(
        &self,
        commit_req: &CommitDecompositionRequest,
    ) -> Result<CommitDecompositionOutcome, DataError> {
        NodeWriteRepository::commit_decomposition(self, commit_req).await
    }

    async fn skip_superseded_delivery_verifications(&self) -> Result<u64, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let updated = sqlx::query(
            "UPDATE pm_delivery_verifications v
             SET dispatch_state = 'skipped',
                 verification_status = 'unverified',
                 updated_at = clock_timestamp()
             FROM pm_deliveries d, pm_work_items w
             WHERE (d.project_id, d.delivery_id) = (v.project_id, v.delivery_id)
               AND (w.project_id, w.work_id) = (v.project_id, v.work_id)
               AND v.dispatch_state = 'pending_dispatch'
               AND (d.review_status = 'needs_revision' OR v.work_version <> w.version)",
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(updated.rows_affected())
    }

    async fn list_active_delivery_verifications(
        &self,
        capability: &str,
        limit: i64,
    ) -> Result<Vec<DeliveryVerificationCandidate>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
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
               AND (
                    v.dispatch_state = 'dispatched'
                    OR (
                        v.dispatch_state = 'pending_dispatch'
                        AND b.enabled = TRUE
                        AND d.review_status = 'pending'
                        AND v.work_version = w.version
                        AND w.status IN ('SUBMITTED', 'ACCEPTED')
                    )
               )
             ORDER BY v.updated_at ASC
             LIMIT $2",
        )
        .bind(capability)
        .bind(limit.clamp(1, 256))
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

    async fn touch_delivery_verification(
        &self,
        project_id: &str,
        delivery_id: &str,
    ) -> Result<(), DataError> {
        let mut tx = self.pool.begin_read_write().await?;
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
