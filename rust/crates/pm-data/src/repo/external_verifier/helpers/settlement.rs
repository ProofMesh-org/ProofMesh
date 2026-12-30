use crate::DataError;
use pm_domain::ExternalVerificationJobRecord;
use serde_json::Value;

pub(in crate::repo::external_verifier) async fn record_external_verification_run(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    job: &ExternalVerificationJobRecord,
    result_json: &str,
    now: f64,
) -> Result<(), DataError> {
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

pub(in crate::repo::external_verifier) async fn settle_decomposition(
    repo: &crate::PgRepositories,
    commit_req: &pm_domain::CommitDecompositionRequest,
    existing: &ExternalVerificationJobRecord,
    sp: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    settlement_time: impl FnOnce() -> f64,
) -> Result<(pm_domain::CommitDecompositionOutcome, f64), DataError> {
    use crate::repo::nodes::{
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
        return execute_commit_decomposition_in_tx(repo, commit_req, sp, settlement_time, false)
            .await;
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
        return execute_commit_decomposition_in_tx(repo, commit_req, sp, settlement_time, false)
            .await;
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
    let (proof, settled_at) =
        execute_commit_verified_proof_in_tx(repo, &proof_req, sp, None, settlement_time, false)
            .await?;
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
    Ok((outcome, settled_at))
}
