use crate::{DataError, PgRepositories};
use pm_domain::{
    retryable_external_result, DecompositionVerificationContext, ExternalVerificationJobRecord,
    ImplicitSubmission, LeafDependencyStatement, LeafVerificationContext,
};
use serde_json::Value;
use sqlx::{postgres::PgRow, Row};
use std::collections::{BTreeSet, HashMap};

pub(super) const SELECT_EXTERNAL_JOB_COLUMNS: &str = "
    job_id, operation, node_id, task_id, node_version, lease_epoch,
    agent_id, member_id, authenticated_member, instance_session,
    submission_id, explicit_submission, request_digest, payload_json,
    verifier_target, verifier_request_id, verifier_request_json,
    status, pending, result_json, created_at, updated_at";

pub(super) fn decode_str_vec(raw: &str) -> Result<Vec<String>, DataError> {
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_str::<Vec<String>>(raw)
        .map_err(|err| DataError::Decode(format!("invalid JSON string array: {err}")))
}

pub(super) fn decode_external_job(row: &PgRow) -> Result<ExternalVerificationJobRecord, DataError> {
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

pub(super) async fn record_external_verification_run(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    job: &ExternalVerificationJobRecord,
    result_json: &str,
    now: f64,
) -> Result<(), DataError> {
    // The durable external job is the audit trail for ¬P. Never project it as
    // an L1 verification, success or failure of P in contribution statistics.
    if job.operation == "verify_refutation" {
        return Ok(());
    }
    let val: Value = serde_json::from_str(result_json).unwrap_or(Value::Null);
    let auto_closed_proof = val
        .get("decomposition")
        .and_then(|decomposition| decomposition.get("status"))
        .and_then(Value::as_str)
        == Some("VERIFIED");
    let replan = pm_domain::is_replan_verification_job(&job.operation);
    let tier = match job.operation.as_str() {
        "verify_draft" => "DRAFT",
        _ if replan => "GLUE",
        "submit_skeleton" | "submit_refinement" if !auto_closed_proof => "GLUE",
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
    let counts_toward =
        i32::from(!replan && (ok || matches!(raw_exec, Some("PROOF_REJECTED" | "LEAN_DIAG"))));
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
    let is_glue = replan
        || matches!(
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
            } else if is_glue && !auto_closed_proof {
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

    let peak_rss_mb = val
        .get("peak_rss_mb")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v > 0.0);

    sqlx::query(
        "INSERT INTO verifications(
             node_id, lease_epoch, tier, backend, ok, guard_ok, duration_ms,
             peak_rss_mb, lean_error_digest, verifiable_fact, compiler_checked,
             execution_class, counts_toward_job_outcome
         )
         SELECT $1, $2, $3, 'lean', $4, $5, $6, $7, $8, $9, $10, $11, $12
         WHERE EXISTS (SELECT 1 FROM nodes WHERE node_id = $1)",
    )
    .bind(&job.node_id)
    .bind(job.lease_epoch)
    .bind(tier)
    .bind(i32::from(ok))
    .bind(guard_ok)
    .bind(duration_ms)
    .bind(peak_rss_mb)
    .bind(&lean_error_digest)
    .bind(verifiable_fact)
    .bind(i32::from(compiler_checked))
    .bind(execution_class)
    .bind(counts_toward)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub(super) async fn load_leaf_context_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    node_id: &str,
) -> Result<Option<LeafVerificationContext>, DataError> {
    let row = sqlx::query(
        "SELECT n.node_id, n.task_id, n.version, n.lease_epoch, n.status,
                n.claimed_by, n.lease_expires_at, n.model_id,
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
        model_id: row.try_get("model_id")?,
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

pub(super) async fn load_leaf_verification_context(
    repo: &PgRepositories,
    node_id: &str,
) -> Result<Option<LeafVerificationContext>, DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    let ctx = load_leaf_context_in_tx(&mut tx, node_id).await?;
    tx.commit().await?;
    Ok(ctx)
}

pub(super) async fn load_decomposition_verification_context(
    repo: &PgRepositories,
    node_id: &str,
    shared_child_ids: &[String],
) -> Result<Option<DecompositionVerificationContext>, DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    let context = load_decomposition_context_in_tx(&mut tx, node_id, shared_child_ids).await?;
    tx.commit().await?;
    Ok(context)
}

pub(in crate::repo) async fn load_decomposition_context_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    node_id: &str,
    shared_child_ids: &[String],
) -> Result<Option<DecompositionVerificationContext>, DataError> {
    let Some(leaf) = load_leaf_context_in_tx(tx, node_id).await? else {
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
        .fetch_all(&mut **tx)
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
    Ok(Some(DecompositionVerificationContext {
        leaf,
        shared_children,
    }))
}

pub(super) async fn settle_decomposition(
    repo: &crate::PgRepositories,
    commit_req: &pm_domain::CommitDecompositionRequest,
    existing: &ExternalVerificationJobRecord,
    sp: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    settlement_time: impl FnOnce() -> f64,
) -> Result<pm_domain::CommitDecompositionOutcome, DataError> {
    use super::super::nodes::{
        execute_commit_decomposition_in_tx, execute_commit_verified_proof_in_tx, insert_receipt,
        ReceiptKey,
    };
    use pm_domain::{CommitDecompositionOutcome, CommitVerifiedProofRequest};

    #[derive(serde::Deserialize)]
    struct Selection {
        #[serde(default)]
        auto_close: Vec<String>,
    }
    let Selection { auto_close } = serde_json::from_str(&existing.payload_json)
        .map_err(|e| DataError::Decode(format!("invalid decomposition payload: {e}")))?;
    if auto_close.is_empty() {
        return execute_commit_decomposition_in_tx(repo, commit_req, sp, settlement_time).await;
    }
    // Removing a child must not bypass the normal new-node uniqueness check.
    if let Some(id) =
        sqlx::query_scalar::<_, String>("SELECT node_id FROM nodes WHERE node_id = ANY($1) LIMIT 1")
            .bind(&auto_close)
            .fetch_optional(&mut **sp)
            .await?
    {
        return Err(DataError::Conflict(format!(
            "auto-close child node already exists: {id}"
        )));
    }
    if !commit_req.children.is_empty() || !commit_req.shared_child_ids.is_empty() {
        return execute_commit_decomposition_in_tx(repo, commit_req, sp, settlement_time).await;
    }

    // Attribute the parent leaf to the original submitter, with one proof
    // session. Its receipt still belongs to the submitted decomposition.
    let proof_req = CommitVerifiedProofRequest {
        node_id: commit_req.parent_node_id.clone(),
        agent_id: commit_req.agent_id.clone(),
        member_key: commit_req.member_key.clone(),
        lease_epoch: existing.lease_epoch,
        expected_version: existing.node_version,
        proof_body: commit_req.glue_proof.clone(),
        helpers: commit_req.glue_helpers.clone(),
        imports: commit_req.parent_imports.clone(),
        input_tokens: commit_req.input_tokens,
        output_tokens: commit_req.output_tokens,
        total_tokens: commit_req.total_tokens,
        submission_id: None,
        request_digest: None,
        now: commit_req.now,
    };
    let proof = execute_commit_verified_proof_in_tx(repo, &proof_req, sp, settlement_time).await?;
    let outcome = CommitDecompositionOutcome {
        node_id: proof.node_id,
        task_id: proof.task_id,
        version: proof.version,
        lease_epoch: proof.lease_epoch,
        status: proof.status,
        children: Vec::new(),
        shared_child_ids: Vec::new(),
        kept_claim: None,
        keep_status: None,
        keep_reason: None,
        replayed: false,
    };
    if let (Some(submission_id), Some(digest)) =
        (&commit_req.submission_id, &commit_req.request_digest)
    {
        let encoded = serde_json::to_string(&outcome)
            .map_err(|e| DataError::Decode(format!("encode decomposition receipt: {e}")))?;
        let receipt_key = ReceiptKey {
            operation: &commit_req.operation,
            member_id: &commit_req.member_key,
            agent_id: &commit_req.agent_id,
            node_id: &commit_req.parent_node_id,
            lease_epoch: proof.lease_epoch,
            submission_id,
        };
        insert_receipt(sp, &receipt_key, digest, &encoded).await?;
    }
    Ok(outcome)
}

pub(super) async fn find_external_job_by_key_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    operation: &str,
    member_id: &str,
    agent_id: &str,
    node_id: &str,
    lease_epoch: i32,
    submission_id: &str,
) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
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
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(decode_external_job).transpose()
}

pub(super) async fn resolve_implicit_retry(
    repo: &PgRepositories,
    base: &ExternalVerificationJobRecord,
) -> Result<ImplicitSubmission, DataError> {
    // Read only retry metadata, including random submission IDs from older
    // hosts. Pending or definitive results take precedence over old faults even
    // when attempts share a timestamp. Explicit requests stay independent.
    let mut tx = repo.pool.begin_read_only().await?;
    let retries = sqlx::query_as::<_, (String, bool, Option<String>)>(
        "SELECT submission_id, pending, result_json
         FROM external_verification_jobs
         WHERE operation = $1 AND member_id = $2 AND agent_id = $3
           AND node_id = $4 AND lease_epoch = $5 AND request_digest = $6
           AND NOT explicit_submission AND job_id <> $7
         ORDER BY pending DESC, created_at DESC, job_id DESC",
    )
    .bind(&base.operation)
    .bind(&base.member_id)
    .bind(&base.agent_id)
    .bind(&base.node_id)
    .bind(base.lease_epoch)
    .bind(&base.request_digest)
    .bind(&base.job_id)
    .fetch_all(&mut *tx)
    .await?;
    let outcome = if let Some((key, _, _)) = retries
        .iter()
        .find(|(_, pending, result)| *pending || !retryable_external_result(result.as_deref()))
    {
        let job = find_external_job_by_key_in_tx(
            &mut tx,
            &base.operation,
            &base.member_id,
            &base.agent_id,
            &base.node_id,
            base.lease_epoch,
            key,
        )
        .await?
        .ok_or_else(|| DataError::Conflict("concurrent verification retry was aborted".into()))?;
        ImplicitSubmission::Replay(Box::new(job))
    } else {
        // Settled attempts are immutable. Only an unaccepted pending dispatch
        // can be deleted, in which case its key and budget are free to reuse.
        ImplicitSubmission::Reserve(base.retry_submission_id(retries.len() + 1))
    };
    tx.commit().await?;
    Ok(outcome)
}

pub(super) async fn find_external_job_for_req_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    req: &pm_domain::CreateExternalVerificationJobRequest,
) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
    find_external_job_by_key_in_tx(
        tx,
        &req.operation,
        &req.member_id,
        &req.agent_id,
        &req.node_id,
        req.lease_epoch,
        &req.submission_id,
    )
    .await
}
