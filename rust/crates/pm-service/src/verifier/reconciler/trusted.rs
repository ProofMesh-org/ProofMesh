//! Poll trusted MCP jobs and settle draft, proof, and decomposition results.

use super::*;
use crate::verifier::client::is_confirmed_unsent;

fn decision_mismatch<T>(result: &Result<T, DataError>) -> bool {
    matches!(result, Err(DataError::Conflict(reason)) if reason == pm_data::FORMAL_RECEIPT_MISMATCH)
}

// Check the decoded fields before settlement. A receipt conflict alone cannot
// distinguish corrupt local storage from a different decision or a stale job.
// The repository still independently checks the proof under the node lock.
fn compact_proof_matches(payload: &Value, body: &str, helpers: &str) -> bool {
    let matches = |expected: &Value, text: &str| {
        expected
            .as_str()
            .is_some_and(|digest| digest == hex::encode(Sha256::digest(text.as_bytes())))
    };
    matches(&payload["proof_body_sha256"], body)
        && match payload.get("helpers_sha256") {
            Some(digest) => matches(digest, helpers),
            None => helpers.is_empty(),
        }
}

// The first line identifies the Host decision. Never edit the signed receipt
// used for settlement, and never forward the identifier as a compiler error.
fn diagnostic_view(receipt: &Value, formal: bool) -> std::borrow::Cow<'_, Value> {
    if !formal {
        return std::borrow::Cow::Borrowed(receipt);
    }
    let mut view = receipt.clone();
    if let Some(detail) = view.get_mut("detail") {
        *detail = detail
            .as_str()
            .and_then(|d| d.split_once('\n'))
            .map_or(Value::Null, |(_, text)| Value::String(text.to_owned()));
    }
    std::borrow::Cow::Owned(view)
}

/// Only call on the decoded, authenticated receipt. A compiler diagnostic can
/// echo arbitrary Lean input, including names that look like rejection codes.
/// The verifier reserves the entire detail field for a canonical probe verdict.
pub(super) fn reflector_code(receipt: &Value) -> Option<&str> {
    if receipt["trusted"] != true
        || receipt["outcome"] != "failed"
        || receipt["failure_class"] != "proof_rejected"
        || !receipt["capability"]
            .as_str()
            .is_some_and(is_lean_l1_capability)
    {
        return None;
    }
    receipt["detail"].as_str().filter(|code| {
        matches!(
            *code,
            "REFLECTOR_EQUIVALENT_TO_PARENT"
                | "REFLECTOR_DUPLICATE_CHILD"
                | "REFLECTOR_TRIVIAL_CHILD"
                | "REFLECTOR_UNUSED_CHILD"
        )
    })
}

impl<R: ExternalVerifierRepository> ExternalVerifierBridge<R> {
    pub(super) async fn reconcile_trusted_mcp_job(
        &self,
        job: ExternalVerificationJobRecord,
        now: f64,
        confirm_kept_quote: bool,
    ) -> Result<ReconciledMcpJob, DomainError> {
        let reconcile_started = std::time::Instant::now();
        let request = serde_json::from_str::<VerifierRequestEnvelope>(&job.verifier_request_json);
        // Old formal DAG jobs have no independently mergeable proof. Even fault
        // settlement would delete the only sources, so retain them for recovery.
        if job.operation == "submit_proof"
            && (job
                .payload_meta
                .as_ref()
                .is_some_and(|m| m["is_multifile"] == true)
                || request
                    .as_ref()
                    .is_ok_and(|req| req.capability == PMEV_DAG_L2_CAPABILITY))
        {
            return Err(DomainError::ServiceUnavailable(
                "legacy formal PMEV DAG requires manual recovery".into(),
            ));
        }
        if self.api.trusted_scope().is_none() {
            if job.operation == "submit_proof" {
                return self
                    .reconcile_unconfirmed_proof(job, now)
                    .await
                    .map(ReconciledMcpJob::unchanged);
            }
            if job.operation == "verify_draft" {
                return self
                    .reconcile_unconfirmed_draft(job, now)
                    .await
                    .map(ReconciledMcpJob::unchanged);
            }
            return self
                .complete_permanent_mcp_fault(
                    job,
                    "trusted external verifier is no longer configured",
                    now,
                )
                .await
                .map(ReconciledMcpJob::unchanged);
        }
        let Ok(request) = request else {
            tracing::warn!(job_id = %job.job_id, "corrupt stored verifier request; completing as fault");
            return self
                .complete_permanent_mcp_fault(job, "corrupt stored verifier request", now)
                .await
                .map(ReconciledMcpJob::unchanged);
        };
        let is_refutation = job.operation == "verify_refutation";
        if is_refutation && !leaf::matches_refutation_job(&job, &request) {
            return self
                .complete_permanent_mcp_fault(job, "invalid refutation request binding", now)
                .await
                .map(ReconciledMcpJob::unchanged);
        }
        // A missing status is not a negative receipt. In particular, do not
        // delete a staged same-host plan while a worker can still pick it up.
        let unacknowledged = job.verifier_request_id.starts_with("pending-");
        let tracked_draft = job.operation == "verify_draft"
            && job
                .payload_meta
                .as_ref()
                .is_some_and(|m| m["router_notifications"] == true);
        let preserve_plan = unacknowledged
            || matches!(job.operation.as_str(), "submit_proof" | "verify_draft")
            || is_refutation;
        let observation = self.api.observe_trusted_status(&request, preserve_plan);
        let mut metrics = pm_domain::VerificationMetrics::default();
        let status = if tracked_draft {
            tokio::time::timeout(Duration::from_secs(3), observation)
                .await
                .unwrap_or_else(|_| {
                    Err(DomainError::ServiceUnavailable(
                        "draft status timeout".into(),
                    ))
                })
        } else {
            observation.await
        }
        .map(|(status, observed)| {
            metrics = observed;
            status
        });
        if tracked_draft
            && status
                .as_ref()
                .is_ok_and(|s| !followup::valid_draft_status(s))
        {
            return self
                .reconcile_unconfirmed_draft(job, now)
                .await
                .map(ReconciledMcpJob::unchanged);
        }
        if job.operation == "submit_proof"
            && request
                .request_id
                .starts_with(crate::verifier::client::formal::PREFIX)
            && matches!(
                status,
                Ok(TrustedJobStatus::Exhausted | TrustedJobStatus::ExhaustedWithDetails { .. })
            )
        {
            return self
                .reconcile_unconfirmed_proof(job, now)
                .await
                .map(ReconciledMcpJob::unchanged);
        }
        if job.operation == "submit_proof"
            && (matches!(&status, Ok(TrustedJobStatus::DraftCompleted { .. }))
                || matches!(&status, Ok(TrustedJobStatus::Completed { outcome, trusted, verified, .. })
                    if (outcome == "passed" && (!trusted || !verified || !is_lean_verified_proof_capability(&request.capability)))
                    || (outcome == "failed" && !trusted)))
        {
            return self
                .reconcile_unconfirmed_proof(job, now)
                .await
                .map(ReconciledMcpJob::unchanged);
        }
        if is_refutation && matches!(&status, Ok(TrustedJobStatus::DraftCompleted { .. })) {
            return self
                .complete_permanent_mcp_fault(job, "unsigned refutation result", now)
                .await
                .map(ReconciledMcpJob::unchanged);
        }
        // Recover a lost enqueue acknowledgement before settling the result.
        if status.is_ok() && unacknowledged {
            self.repo
                .attach_external_job_request(
                    &job.job_id,
                    &request.request_id,
                    &job.verifier_request_json,
                    now + reconcile_started.elapsed().as_secs_f64(),
                )
                .await
                .map_err(DataError::into_domain)?;
        }
        match status {
            Err(DomainError::NotFound(_))
                if unacknowledged && is_decomposition_operation(&job.operation) =>
            {
                self.repo
                    .touch_external_job(&job.job_id, now)
                    .await
                    .map_err(DataError::into_domain)?;
                Ok(ReconciledMcpJob::unchanged(job.to_public()))
            }
            Ok(TrustedJobStatus::Pending { state }) => {
                let _ = self.repo.touch_external_job(&job.job_id, now).await;
                let mut public = job.to_public();
                public.remote_state = Some(state);
                public.live_queue_wait_ms = metrics.queue_wait_ms;
                Ok(ReconciledMcpJob::unchanged(public))
            }
            Ok(TrustedJobStatus::Exhausted | TrustedJobStatus::ExhaustedWithDetails { .. })
            | Err(DomainError::NotFound(_))
                if is_decomposition_operation(&job.operation)
                    && request.request_id.starts_with("pminline-") =>
            {
                self.settle_inline_plan(
                    &job,
                    &request,
                    false,
                    None,
                    &metrics,
                    now + reconcile_started.elapsed().as_secs_f64(),
                    confirm_kept_quote,
                )
                .await
            }
            Ok(TrustedJobStatus::Exhausted | TrustedJobStatus::ExhaustedWithDetails { .. })
                if tracked_draft =>
            {
                let result = json!({
                    "ok": false, "verified": false, "trusted": false, "draft_only": true,
                    "compiler_checked": false, "execution_class": "ENV_FAULT",
                    "retryable": true, "outcome": "exhausted",
                    "error": "external verifier exhausted retry attempts",
                });
                self.complete_mcp_fault(
                    job,
                    &metrics.attach_json(result.to_string()),
                    now + reconcile_started.elapsed().as_secs_f64(),
                )
                .await
                .map(ReconciledMcpJob::unchanged)
            }
            Ok(TrustedJobStatus::Exhausted | TrustedJobStatus::ExhaustedWithDetails { .. }) => {
                let fault = super::fault::environment_fault(
                    &job,
                    "external verifier exhausted retry attempts",
                );
                self.complete_mcp_fault(
                    job,
                    &metrics.attach_json(fault),
                    now + reconcile_started.elapsed().as_secs_f64(),
                )
                .await
                .map(ReconciledMcpJob::unchanged)
            }
            Ok(TrustedJobStatus::DraftCompleted {
                outcome,
                failure_class,
                detail,
                worker_id,
                peak_rss_mb,
            }) => {
                // Draft results are unsigned and NEVER commit proofs.
                let (ok, compiler_checked, execution_class, retryable) = match outcome.as_str() {
                    "passed" => (true, true, Value::Null, false),
                    "failed" => (false, true, json!("PROOF_REJECTED"), false),
                    _ => (
                        false,
                        false,
                        json!(infra_execution_class(failure_class.as_deref())),
                        true,
                    ),
                };
                let (fields, verifiable_fact) = build_diagnostic_fields(
                    ok,
                    compiler_checked,
                    "verify_draft",
                    detail.as_deref(),
                );
                let mut payload = json!({
                    "ok": ok,
                    "verified": false,
                    "trusted": false,
                    "draft_only": true,
                    "outcome": outcome,
                    "failure_class": failure_class,
                    "compiler_checked": compiler_checked,
                    "execution_class": execution_class,
                    "retryable": retryable,
                    "errors": fields.errors,
                    "warning_count": fields.warning_count,
                    "diagnostic": fields.diagnostic,
                    "lean_error_digest": fields.digest,
                    "verifiable_fact": verifiable_fact,
                });
                if let Some(wid) = worker_id {
                    payload["verifier_worker_id"] = json!(wid);
                }
                if let Some(rss) = peak_rss_mb {
                    payload["peak_rss_mb"] = json!(rss);
                }
                metrics.attach(&mut payload);
                let refund_verify_attempt =
                    job.operation == "verify_draft" && !compiler_checked && retryable;
                let updated = self
                    .repo
                    .complete_external_job(
                        &job.job_id,
                        &job.verifier_request_json,
                        &payload.to_string(),
                        refund_verify_attempt,
                        now + reconcile_started.elapsed().as_secs_f64(),
                    )
                    .await
                    .map_err(DataError::into_domain)?
                    .unwrap_or(job);
                Ok(ReconciledMcpJob::unchanged(updated.to_public()))
            }
            Ok(TrustedJobStatus::Completed {
                outcome,
                trusted,
                failure_class,
                verified,
                receipt_json,
            }) => {
                let verifier_worker_id = receipt_json.get("worker_id").and_then(Value::as_str);
                if is_refutation && outcome == "passed" {
                    if !verified || !trusted || failure_class.is_some() {
                        return self
                            .complete_permanent_mcp_fault(job, "untrusted refutation result", now)
                            .await
                            .map(ReconciledMcpJob::unchanged);
                    }
                    let now = now + reconcile_started.elapsed().as_secs_f64();
                    return self
                        .record_refutation(job, &request, &receipt_json, &metrics, now)
                        .await
                        .map(ReconciledMcpJob::unchanged);
                }
                // The PG transaction checks this against the frozen decision,
                // including the original request, signer and Edge lease.
                let decision = request
                    .request_id
                    .starts_with(crate::verifier::client::formal::PREFIX)
                    .then_some(&receipt_json);
                if job.operation == "submit_proof"
                    && trusted
                    && outcome == "passed"
                    && verified
                    && request.capability != "lean4:l1-draft"
                {
                    let payload: Value = match serde_json::from_str(&job.payload_json) {
                        Ok(payload) => payload,
                        Err(err) => {
                            tracing::error!(
                                job_id = %job.job_id,
                                operation = %job.operation,
                                node_id = %job.node_id,
                                error = %err,
                                "corrupt stored proof payload; completing job as terminal fault"
                            );
                            return self
                                .complete_corrupt_payload_fault(
                                    job,
                                    "corrupt stored proof payload",
                                    now,
                                )
                                .await
                                .map(ReconciledMcpJob::unchanged);
                        }
                    };
                    let (proof_body, helpers) = if let Some(body) = payload["proof_body"]
                        .as_str()
                        .filter(|body| !body.trim().is_empty())
                    {
                        (
                            body.to_string(),
                            payload["helpers"].as_str().unwrap_or_default().to_string(),
                        )
                    } else if payload.get("proof_body_in_zst") == Some(&Value::Bool(true)) {
                        let Some(ref zst_bytes) = job.payload_zst else {
                            return self
                                .complete_corrupt_payload_fault(
                                    job,
                                    "missing stored PMEV payload_zst",
                                    now,
                                )
                                .await
                                .map(ReconciledMcpJob::unchanged);
                        };
                        let decoded = match decode_pmev_zst(zst_bytes) {
                            Ok(env) => env,
                            Err(err) => {
                                tracing::error!(
                                    job_id = %job.job_id,
                                    error = %err,
                                    "corrupt stored PMEV payload_zst; completing job as terminal fault"
                                );
                                return self
                                    .complete_corrupt_payload_fault(
                                        job,
                                        "corrupt stored PMEV payload_zst",
                                        now,
                                    )
                                    .await
                                    .map(ReconciledMcpJob::unchanged);
                            }
                        };
                        let (body_opt, helpers_opt) = match decoded {
                            PmevZstEnvelope::SingleFile {
                                commit_proof_body,
                                commit_helpers,
                                ..
                            } => (commit_proof_body, commit_helpers),
                            PmevZstEnvelope::Dag { .. } => {
                                return Err(DomainError::ServiceUnavailable(
                                    "legacy formal PMEV DAG requires manual recovery".into(),
                                ))
                            }
                        };
                        let Some(body) = body_opt.filter(|b| !b.trim().is_empty()) else {
                            return self
                                .complete_corrupt_payload_fault(
                                    job,
                                    "missing stored proof body in payload_zst",
                                    now,
                                )
                                .await
                                .map(ReconciledMcpJob::unchanged);
                        };
                        let helpers = helpers_opt.unwrap_or_default();
                        if !compact_proof_matches(&payload, &body, &helpers) {
                            return self
                                .complete_corrupt_payload_fault(
                                    job,
                                    "stored PMEV proof or helpers digest mismatch",
                                    now,
                                )
                                .await
                                .map(ReconciledMcpJob::unchanged);
                        }
                        (body, helpers)
                    } else {
                        return self
                            .complete_corrupt_payload_fault(job, "missing stored proof body", now)
                            .await
                            .map(ReconciledMcpJob::unchanged);
                    };
                    let imports: Vec<String> = payload["imports"]
                        .as_array()
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .map(ToOwned::to_owned)
                                .collect()
                        })
                        .unwrap_or_default();
                    let (input_tokens, output_tokens, total_tokens) = payload["tokens"]
                        .as_array()
                        .filter(|arr| arr.len() == 3)
                        .map(|arr| {
                            (
                                arr[0].as_i64().unwrap_or(0),
                                arr[1].as_i64().unwrap_or(0),
                                arr[2].as_i64().unwrap_or(0),
                            )
                        })
                        .unwrap_or((0, 0, 0));
                    // Advance the caller's logical clock through the verifier RPC.
                    // The repository accounts for its own waits under the node lock.
                    let now = now + reconcile_started.elapsed().as_secs_f64();
                    let commit_req = CommitVerifiedProofRequest {
                        node_id: job.node_id.clone(),
                        agent_id: job.agent_id.clone(),
                        member_key: job.member_id.clone(),
                        lease_epoch: job.lease_epoch,
                        expected_version: job.node_version,
                        proof_body,
                        helpers,
                        imports,
                        input_tokens,
                        output_tokens,
                        total_tokens,
                        submission_id: Some(job.submission_id.clone()),
                        request_digest: Some(job.request_digest.clone()),
                        now,
                    };
                    let settled = self
                        .repo
                        .commit_verified_proof_with_decision(
                            &commit_req,
                            &job.job_id,
                            &job.submission_id,
                            verifier_worker_id,
                            decision,
                            &metrics,
                            now,
                        )
                        .await;
                    if decision.is_some() && decision_mismatch(&settled) {
                        return self
                            .reconcile_unconfirmed_proof(job, now)
                            .await
                            .map(ReconciledMcpJob::unchanged);
                    }
                    let settled = settled.map_err(DataError::into_domain)?;
                    // A concurrent lease retirement can win while this valid
                    // receipt is in flight. Save the observation immediately,
                    // before a restart can make the original receipt unavailable.
                    if decision.is_none()
                        && settled
                            .result_json
                            .as_deref()
                            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                            .is_some_and(|result| result["execution_class"] == "ENV_FAULT")
                        && job
                            .payload_meta
                            .as_ref()
                            .is_some_and(|m| m["router_notifications"] == true)
                    {
                        let digest =
                            hex::encode(Sha256::digest(receipt_json.to_string().as_bytes()));
                        self.repo
                            .record_late_verifier_status(
                                &job.job_id,
                                &job.verifier_request_json,
                                "passed",
                                &digest,
                                now,
                            )
                            .await
                            .map_err(DataError::into_domain)?;
                    }
                    return Ok(ReconciledMcpJob::unchanged(settled.to_public()));
                }
                let commit_now = now + reconcile_started.elapsed().as_secs_f64();
                if is_decomposition_operation(&job.operation)
                    && request.request_id.starts_with("pminline-")
                {
                    let passed = verified
                        && trusted
                        && outcome == "passed"
                        && is_lean_l1_capability(&request.capability);
                    return self
                        .settle_inline_plan(
                            &job,
                            &request,
                            passed,
                            verifier_worker_id,
                            &metrics,
                            commit_now,
                            confirm_kept_quote,
                        )
                        .await;
                }
                if is_decomposition_operation(&job.operation)
                    && verified
                    && request.capability != "lean4:l1-draft"
                {
                    let mut commit_req: CommitDecompositionRequest = match serde_json::from_str(
                        &job.payload_json,
                    ) {
                        Ok(req) => req,
                        Err(err) => {
                            tracing::error!(
                                job_id = %job.job_id,
                                operation = %job.operation,
                                node_id = %job.node_id,
                                error = %err,
                                "corrupt stored decomposition payload; completing job as terminal fault"
                            );
                            return self
                                .complete_corrupt_payload_fault(
                                    job,
                                    "corrupt stored decomposition payload",
                                    commit_now,
                                )
                                .await
                                .map(ReconciledMcpJob::unchanged);
                        }
                    };
                    commit_req.now = commit_now;
                    let (settled, did_commit) = self
                        .repo
                        .commit_decomposition_with_metrics_status(
                            &commit_req,
                            &job.job_id,
                            &job.verifier_request_json,
                            verifier_worker_id,
                            &metrics,
                            commit_now,
                        )
                        .await
                        .map_err(DataError::into_domain)?;
                    return Ok(self
                        .finish_settled_decomposition_reconcile(
                            settled,
                            did_commit,
                            confirm_kept_quote,
                            now + reconcile_started.elapsed().as_secs_f64(),
                        )
                        .await);
                }

                let receipt_json = diagnostic_view(&receipt_json, decision.is_some());
                // Either `verify_draft` (never commits!) or a non-passing verdict.
                let now = commit_now;
                let is_draft = job.operation == "verify_draft";
                let (ok, compiler_checked, execution_class, retryable) = match outcome.as_str() {
                    "passed" if verified => (true, true, Value::Null, false),
                    "failed" => (false, true, json!("PROOF_REJECTED"), false),
                    _ => (
                        false,
                        false,
                        json!(infra_execution_class(failure_class.as_deref())),
                        true,
                    ),
                };
                let detail = receipt_json.get("detail").and_then(Value::as_str);
                let (fields, verifiable_fact) =
                    build_diagnostic_fields(ok, compiler_checked, &job.operation, detail);
                let mut result_val = json!({
                    "ok": ok,
                    "verified": !is_draft && !is_refutation && verified,
                    "trusted": !is_draft && trusted,
                    "draft_only": is_draft,
                    "outcome": outcome,
                    "failure_class": failure_class,
                    "compiler_checked": compiler_checked,
                    "execution_class": execution_class,
                    "retryable": retryable,
                    "errors": fields.errors,
                    "warning_count": fields.warning_count,
                    "diagnostic": fields.diagnostic,
                    "lean_error_digest": fields.digest,
                    "verifiable_fact": verifiable_fact,
                });
                if is_decomposition_operation(&job.operation) && trusted && outcome == "failed" {
                    if let Some(code) = reflector_code(&receipt_json) {
                        result_val["error_code"] = json!(code);
                    }
                }
                if let Some(wid) = verifier_worker_id {
                    result_val["verifier_worker_id"] = json!(wid);
                }
                if let Some(rss) = extract_peak_rss_mb(&receipt_json) {
                    result_val["peak_rss_mb"] = json!(rss);
                }
                metrics.attach(&mut result_val);
                let result_json = result_val.to_string();
                let refund_verify_attempt = pm_domain::charges_verification_attempt(&job.operation)
                    && !compiler_checked
                    && retryable;
                let updated = self
                    .repo
                    .complete_external_job_with_decision(
                        &job.job_id,
                        &job.verifier_request_json,
                        &result_json,
                        refund_verify_attempt,
                        decision,
                        now,
                    )
                    .await;
                if decision.is_some() && decision_mismatch(&updated) {
                    return self
                        .reconcile_unconfirmed_proof(job, now)
                        .await
                        .map(ReconciledMcpJob::unchanged);
                }
                let updated = updated.map_err(DataError::into_domain)?.unwrap_or(job);
                Ok(ReconciledMcpJob::unchanged(updated.to_public()))
            }
            Err(err)
                if unacknowledged
                    && is_decomposition_operation(&job.operation)
                    && is_confirmed_unsent(&err) =>
            {
                // The fallback may have replaced the inline request while
                // probing. Fence this response by the exact envelope.
                self.complete_permanent_mcp_fault(job, "decomposition request was not sent", now)
                    .await
                    .map(ReconciledMcpJob::unchanged)
            }
            Err(err)
                if unacknowledged
                    && matches!(job.operation.as_str(), "verify_draft" | "submit_proof")
                    && is_confirmed_unsent(&err) =>
            {
                // A persisted, request-bound pre-send rejection can arrive
                // after a lost enqueue reply. The repository fences ACK races.
                self.repo
                    .abort_reserved_external_job(&job.job_id, &job.node_id, job.lease_epoch)
                    .await
                    .map_err(DataError::into_domain)?;
                match self
                    .repo
                    .get_external_job(&job.job_id)
                    .await
                    .map_err(DataError::into_domain)?
                {
                    Some(current) => Ok(ReconciledMcpJob::unchanged(current.to_public())),
                    None => Err(err),
                }
            }
            Err(err) if job.operation == "verify_draft" => {
                tracing::warn!(job_id = %job.job_id, error = %err, "draft status unconfirmed");
                self.reconcile_unconfirmed_draft(
                    job,
                    now + reconcile_started.elapsed().as_secs_f64(),
                )
                .await
                .map(ReconciledMcpJob::unchanged)
            }
            Err(err)
                if job.operation == "submit_proof"
                    || (is_refutation && matches!(&err, DomainError::NotFound(_))) =>
            {
                tracing::warn!(job_id = %job.job_id, error = %err, "proof status unconfirmed");
                self.reconcile_unconfirmed_proof(
                    job,
                    now + reconcile_started.elapsed().as_secs_f64(),
                )
                .await
                .map(ReconciledMcpJob::unchanged)
            }
            Err(DomainError::NotFound(_)) => {
                tracing::warn!(job_id = %job.job_id, "external verifier job no longer exists (404)");
                self.complete_permanent_mcp_fault(
                    job,
                    "external verifier request expired or was purged",
                    now,
                )
                .await
                .map(ReconciledMcpJob::unchanged)
            }
            Err(DomainError::Internal(msg)) => {
                tracing::warn!(job_id = %job.job_id, error = %msg, "external verifier receipt validation failed");
                self.complete_permanent_mcp_fault(
                    job,
                    "external verifier receipt verification failed",
                    now,
                )
                .await
                .map(ReconciledMcpJob::unchanged)
            }
            Err(err) => {
                tracing::warn!(job_id = %job.job_id, error = %err, "trusted verifier poll deferred");
                let _ = self.repo.touch_external_job(&job.job_id, now).await;
                Ok(ReconciledMcpJob::unchanged(job.to_public()))
            }
        }
    }
}
