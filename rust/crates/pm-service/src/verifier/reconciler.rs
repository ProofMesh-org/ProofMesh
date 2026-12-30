//! External verifier dispatch and reconciliation bridge for both MCP leaf proof
//! submissions (`submit_proof` / `verify_draft`) and v4 project deliveries.

mod auto_close;
mod decomposition;
mod delivery;
mod fault;
mod implicit;
mod merge;
mod replan;

pub use merge::{MergeSweep, PENDING_POLL_MIN_INTERVAL as MERGE_POLL_MIN_INTERVAL};

use super::{
    client::{
        extract_peak_rss_mb, is_same_host_plan_size_rejection, is_valid_verifier_identifier,
        ExternalVerifierApi, TrustedJobStatus, VerifierLeanPayload, VerifierRequestEnvelope,
    },
    import_hints::assemble_with_hint,
    is_lean_l1_capability, ExternalVerifierRuntime, McpDecompositionDispatchInput,
    McpDecompositionOutcome, McpProofDispatchInput, ReplanGlueVerifyInput, ReplanGlueVerifyOutcome,
};
use crate::metrics::{ImportPath, ImportProfile, LeanImportMetrics};
use async_trait::async_trait;
use pm_data::{DataError, ExternalVerifierRepository};
use pm_domain::{
    CommitDecompositionRequest, CommitVerifiedProofRequest, CreateExternalVerificationJobRequest,
    DomainError, ExternalVerificationJobRecord, ImplicitSubmission, PublicVerificationJobRecord,
    SubmissionReceiptKey,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::Duration;

// Allow the verifier HTTP call (15s timeout) to finish before crash recovery.
const DISPATCH_TIMEOUT_SECS: f64 = 30.0;
// Bounded inline wait for decomposition glue verification before returning a
// retryable pending response (`decompose_node` contract). Kept well below
// `pm-router`'s 30s hard request timeout so slow enqueue + poll never loses
// the structured `job_id` recovery hint.
const DEFAULT_GLUE_INLINE_WAIT: Duration = Duration::from_secs(20);

fn random_job_id() -> Result<String, DomainError> {
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes)
        .map_err(|_| DomainError::Internal("OS randomness unavailable".into()))?;
    Ok(format!("vj_{}", hex::encode(bytes)))
}

/// Normalizes ProofMesh `task_id` / `node_id` values to valid
/// `pm-verifier-contract` identifiers (`1..=128` ASCII `[A-Za-z0-9-_:.]`).
pub(super) fn contract_identifier(prefix: &str, raw: &str) -> String {
    if is_valid_verifier_identifier(raw) {
        raw.to_owned()
    } else {
        let digest = hex::encode(Sha256::digest(raw.as_bytes()));
        format!("{prefix}-{}", &digest[..32])
    }
}

/// Mirrors `pm-service::mcp::jobs::job_readable` so replay paths authorize the
/// caller BEFORE digest comparison or outbound external polling.
fn caller_identity_can_read_job(
    authenticated_member: Option<&str>,
    instance_session: Option<&str>,
    primary_role: Option<&str>,
    job: &ExternalVerificationJobRecord,
) -> bool {
    let same = authenticated_member == job.authenticated_member.as_deref();
    if let Some(inst) = instance_session {
        return job.instance_session.as_deref() == Some(inst) && same;
    }
    let role = primary_role.unwrap_or("");
    role == "admin" || (matches!(role, "planner" | "prover") && same)
}

fn caller_can_read_job(input: &McpProofDispatchInput, job: &ExternalVerificationJobRecord) -> bool {
    caller_identity_can_read_job(
        input.authenticated_member.as_deref(),
        input.instance_session.as_deref(),
        input.primary_role.as_deref(),
        job,
    )
}

/// Resolve the effective lease holder for `dispatch_mcp_proof` (`BLIND-J1A-02` / `DEC-17`).
///
/// Final `submit_proof` commits and scoped Prover instance credentials strictly require
/// exact `claimed_by == input.agent_id`. Non-instance human `verify_draft` sessions that
/// omit `agent_id` (so `input.agent_id == input.member_id`) may also compile drafts
/// against their own `<member>:<suffix>` CLI/Prover lease, passing the exact holder into
/// `reserve_external_job` so DB-level `FOR UPDATE` fencing stays unchanged.
fn resolve_effective_lease_agent_id(
    claimed_by: Option<&str>,
    input: &McpProofDispatchInput,
) -> Option<String> {
    let holder = claimed_by?;
    if holder == input.agent_id {
        return Some(input.agent_id.clone());
    }
    let allow_member_prefix = input.operation == "verify_draft"
        && input.instance_session.is_none()
        && !input.explicit_submission
        && input.authenticated_member.as_deref() == Some(input.member_id.as_str())
        && input.agent_id == input.member_id;
    if allow_member_prefix
        && holder
            .strip_prefix(input.member_id.as_str())
            .is_some_and(|rest| rest.starts_with(':'))
    {
        return Some(holder.to_owned());
    }
    None
}

fn is_decomposition_operation(op: &str) -> bool {
    matches!(op, "submit_skeleton" | "submit_refinement")
}

fn build_diagnostic_fields(
    ok: bool,
    compiler_checked: bool,
    operation: &str,
    raw_detail: Option<&str>,
) -> (String, String, Vec<String>, &'static str) {
    let diagnostic: String = raw_detail
        .map(str::trim)
        .unwrap_or("")
        .chars()
        .take(4096)
        .collect();
    let lean_error_digest: String = diagnostic
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(300)
        .collect();
    let errors = if ok || diagnostic.is_empty() {
        Vec::new()
    } else {
        vec![diagnostic.clone()]
    };
    let is_draft = operation == "verify_draft";
    let is_glue = is_decomposition_operation(operation);
    let verifiable_fact = match (compiler_checked, ok, is_draft, is_glue) {
        (false, _, _, _) => "",
        (true, false, _, true) => "Lean rejected the decomposition glue",
        (true, false, _, false) => "Lean rejected the generated source",
        (true, true, true, _) => "Lean elaborated a draft with placeholders permitted",
        (true, true, false, true) => "Lean compiled the decomposition glue",
        (true, true, false, false) => "Lean compiled the frozen theorem",
    };
    (diagnostic, lean_error_digest, errors, verifiable_fact)
}

fn infra_execution_class(failure_class: Option<&str>) -> &'static str {
    match failure_class {
        Some("resource_limit") => "RESOURCE_LIMIT",
        Some("timeout") => "TRANSPORT",
        _ => "ENV_FAULT",
    }
}

fn job_is_retryable_failure(job: &ExternalVerificationJobRecord) -> bool {
    job.is_retryable_failure()
}

/// Bridges `ExternalVerifierRepository` (PG16) and `ExternalVerifierApi`
/// (unified `pm-verifier-server`).
pub struct ExternalVerifierBridge<R> {
    repo: R,
    api: Arc<dyn ExternalVerifierApi>,
    import_metrics: Arc<LeanImportMetrics>,
    glue_inline_wait: Duration,
    delivery_project: Option<String>,
}

impl<R> ExternalVerifierBridge<R> {
    pub fn new(repo: R, api: Arc<dyn ExternalVerifierApi>) -> Self {
        Self {
            repo,
            api,
            import_metrics: Arc::default(),
            glue_inline_wait: DEFAULT_GLUE_INLINE_WAIT,
            delivery_project: None,
        }
    }

    pub fn with_import_metrics(mut self, metrics: Arc<LeanImportMetrics>) -> Self {
        self.import_metrics = metrics;
        self
    }

    /// A project-scoped bridge has no access to MCP reservations.
    pub fn for_delivery_project(mut self, project_id: String) -> Self {
        self.delivery_project = Some(project_id);
        self
    }

    pub fn with_glue_inline_wait(mut self, wait: Duration) -> Self {
        self.glue_inline_wait = wait;
        self
    }
}

impl<R: ExternalVerifierRepository> ExternalVerifierBridge<R> {
    /// Protect worker inputs until normal reconciliation retires the job.
    /// A positive status may remove a plan, but GC cannot infer rejection
    /// from a missing status or from the age of a pending proof.
    pub async fn sweep_stale_same_host_plans(&self, max_age: Duration) -> usize {
        let ids = match self.repo.pending_proof_job_ids().await {
            Ok(ids) => ids,
            Err(err) => {
                tracing::warn!(error = %err, "skipping plan GC without pending proof snapshot");
                return 0;
            }
        };
        // The reservation is committed before the plan is staged. Its request
        // id is stable even while verifier_request_id is still pending-*.
        let protected = ids
            .into_iter()
            .filter_map(|id| {
                id.strip_prefix("vj_")
                    .map(|suffix| format!("pmjob-{suffix}"))
            })
            .collect();
        self.api
            .sweep_stale_same_host_plans(max_age, protected)
            .await
    }

    // Return the original advice on an idempotent retry even if the node has
    // since changed. Never re-analyze the current lease for a replay.
    async fn replay_proof(
        &self,
        job: ExternalVerificationJobRecord,
        replay_time: impl FnOnce() -> f64,
    ) -> Result<(PublicVerificationJobRecord, Option<Value>), DomainError> {
        #[derive(serde::Deserialize)]
        struct Advice {
            import_hint: Option<Value>,
        }
        let hint = serde_json::from_str::<Advice>(&job.payload_json)
            .ok()
            .and_then(|a| a.import_hint);
        Ok((self.reconcile_mcp_record(job, replay_time()).await?, hint))
    }

    async fn reconcile_mcp_record(
        &self,
        job: ExternalVerificationJobRecord,
        now: f64,
    ) -> Result<PublicVerificationJobRecord, DomainError> {
        if !job.pending {
            return Ok(job.to_public());
        }
        if pm_domain::is_replan_verification_job(&job.operation) {
            return self.reconcile_replan_job(job, now).await;
        }
        // The sweeper, job reads and submission replays can all see a reservation
        // before enqueue returns. A status lookup here would race the enqueue.
        if job.verifier_request_id.starts_with("pending-")
            && now - job.created_at <= DISPATCH_TIMEOUT_SECS
        {
            let _ = self.repo.touch_external_job(&job.job_id, now).await;
            return Ok(job.to_public());
        }
        // Gracefully retire any legacy pre-upgrade `pm-draft-server` row whose
        // stored request envelope was `{}`.
        if job.verifier_target == "draft" && job.verifier_request_json.trim() == "{}" {
            return self
                .complete_permanent_mcp_fault(
                    job,
                    "draft verifier upgraded to unified channel; retry draft verification",
                    now,
                )
                .await;
        }
        self.reconcile_trusted_mcp_job(job, now).await
    }

    async fn reconcile_trusted_mcp_job(
        &self,
        job: ExternalVerificationJobRecord,
        now: f64,
    ) -> Result<PublicVerificationJobRecord, DomainError> {
        let reconcile_started = std::time::Instant::now();
        if self.api.trusted_scope().is_none() {
            if job.operation == "submit_proof" {
                return self.reconcile_unconfirmed_proof(job, now).await;
            }
            return self
                .complete_permanent_mcp_fault(
                    job,
                    "trusted external verifier is no longer configured",
                    now,
                )
                .await;
        }
        let Ok(request) =
            serde_json::from_str::<VerifierRequestEnvelope>(&job.verifier_request_json)
        else {
            tracing::warn!(job_id = %job.job_id, "corrupt stored verifier request; completing as fault");
            return self
                .complete_permanent_mcp_fault(job, "corrupt stored verifier request", now)
                .await;
        };
        // A missing status is not a negative receipt. In particular, do not
        // delete a staged same-host plan while a worker can still pick it up.
        let status = if job.operation == "submit_proof" {
            self.api.probe_trusted_status(&request).await
        } else {
            self.api.poll_trusted_status(&request).await
        };
        if job.operation == "submit_proof"
            && (matches!(&status, Ok(TrustedJobStatus::DraftCompleted { .. }))
                || matches!(&status, Ok(TrustedJobStatus::Completed { outcome, trusted, verified, .. })
                    if (outcome == "passed" && (!trusted || !verified || !is_lean_l1_capability(&request.capability)))
                    || (outcome == "failed" && !trusted)))
        {
            return self.reconcile_unconfirmed_proof(job, now).await;
        }
        // Recover a lost enqueue acknowledgement before settling the result.
        if status.is_ok() && job.verifier_request_id.starts_with("pending-") {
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
            Ok(TrustedJobStatus::Pending { .. }) => {
                let _ = self.repo.touch_external_job(&job.job_id, now).await;
                Ok(job.to_public())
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
                    now + reconcile_started.elapsed().as_secs_f64(),
                )
                .await
            }
            Ok(TrustedJobStatus::Exhausted | TrustedJobStatus::ExhaustedWithDetails { .. }) => {
                self.complete_permanent_mcp_fault(
                    job,
                    "external verifier exhausted retry attempts",
                    now,
                )
                .await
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
                let (diagnostic, lean_error_digest, errors, verifiable_fact) =
                    build_diagnostic_fields(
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
                    "errors": errors,
                    "diagnostic": diagnostic,
                    "lean_error_digest": lean_error_digest,
                    "verifiable_fact": verifiable_fact,
                });
                if let Some(wid) = worker_id {
                    payload["verifier_worker_id"] = json!(wid);
                }
                if let Some(rss) = peak_rss_mb {
                    payload["peak_rss_mb"] = json!(rss);
                }
                let refund_verify_attempt =
                    job.operation == "verify_draft" && !compiler_checked && retryable;
                let updated = self
                    .repo
                    .complete_external_job(
                        &job.job_id,
                        &job.verifier_request_json,
                        &payload.to_string(),
                        refund_verify_attempt,
                        now,
                    )
                    .await
                    .map_err(DataError::into_domain)?
                    .unwrap_or(job);
                Ok(updated.to_public())
            }
            Ok(TrustedJobStatus::Completed {
                outcome,
                trusted,
                failure_class,
                verified,
                receipt_json,
            }) => {
                let verifier_worker_id = receipt_json.get("worker_id").and_then(Value::as_str);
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
                                .await;
                        }
                    };
                    let Some(proof_body) = payload["proof_body"]
                        .as_str()
                        .filter(|body| !body.trim().is_empty())
                    else {
                        return self
                            .complete_corrupt_payload_fault(job, "missing stored proof body", now)
                            .await;
                    };
                    let proof_body = proof_body.to_string();
                    let helpers = payload["helpers"].as_str().unwrap_or_default().to_string();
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
                        .commit_verified_proof_and_complete_job(
                            &commit_req,
                            &job.job_id,
                            &job.submission_id,
                            verifier_worker_id,
                            now,
                        )
                        .await
                        .map_err(DataError::into_domain)?;
                    return Ok(settled.to_public());
                }
                let now = now + reconcile_started.elapsed().as_secs_f64();
                if is_decomposition_operation(&job.operation)
                    && request.request_id.starts_with("pminline-")
                {
                    let passed = verified
                        && trusted
                        && outcome == "passed"
                        && is_lean_l1_capability(&request.capability);
                    return self
                        .settle_inline_plan(&job, &request, passed, verifier_worker_id, now)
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
                                    now,
                                )
                                .await;
                        }
                    };
                    commit_req.now = now;
                    let settled = self
                        .repo
                        .commit_decomposition_and_complete_job(
                            &commit_req,
                            &job.job_id,
                            &job.verifier_request_json,
                            verifier_worker_id,
                            now,
                        )
                        .await
                        .map_err(DataError::into_domain)?;
                    return Ok(settled.to_public());
                }

                // Either `verify_draft` (never commits!) or a non-passing verdict.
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
                let (diagnostic, lean_error_digest, errors, verifiable_fact) =
                    build_diagnostic_fields(ok, compiler_checked, &job.operation, detail);
                let mut result_val = json!({
                    "ok": ok,
                    "verified": !is_draft && verified,
                    "trusted": !is_draft && trusted,
                    "draft_only": is_draft,
                    "outcome": outcome,
                    "failure_class": failure_class,
                    "compiler_checked": compiler_checked,
                    "execution_class": execution_class,
                    "retryable": retryable,
                    "errors": errors,
                    "diagnostic": diagnostic,
                    "lean_error_digest": lean_error_digest,
                    "verifiable_fact": verifiable_fact,
                });
                if let Some(wid) = verifier_worker_id {
                    result_val["verifier_worker_id"] = json!(wid);
                }
                if let Some(rss) = extract_peak_rss_mb(&receipt_json) {
                    result_val["peak_rss_mb"] = json!(rss);
                }
                let result_json = result_val.to_string();
                let refund_verify_attempt = is_draft && !compiler_checked && retryable;
                let updated = self
                    .repo
                    .complete_external_job(
                        &job.job_id,
                        &job.verifier_request_json,
                        &result_json,
                        refund_verify_attempt,
                        now,
                    )
                    .await
                    .map_err(DataError::into_domain)?
                    .unwrap_or(job);
                Ok(updated.to_public())
            }
            Err(err) if job.operation == "submit_proof" => {
                tracing::warn!(job_id = %job.job_id, error = %err, "proof status unconfirmed");
                self.reconcile_unconfirmed_proof(
                    job,
                    now + reconcile_started.elapsed().as_secs_f64(),
                )
                .await
            }
            Err(DomainError::NotFound(_)) => {
                tracing::warn!(job_id = %job.job_id, "external verifier job no longer exists (404)");
                self.complete_permanent_mcp_fault(
                    job,
                    "external verifier request expired or was purged",
                    now,
                )
                .await
            }
            Err(DomainError::Internal(msg)) => {
                tracing::warn!(job_id = %job.job_id, error = %msg, "external verifier receipt validation failed");
                self.complete_permanent_mcp_fault(
                    job,
                    "external verifier receipt verification failed",
                    now,
                )
                .await
            }
            Err(err) => {
                tracing::warn!(job_id = %job.job_id, error = %err, "trusted verifier poll deferred");
                let _ = self.repo.touch_external_job(&job.job_id, now).await;
                Ok(job.to_public())
            }
        }
    }

    /// Background sweep reconciling pending MCP external verification jobs.
    pub async fn reconcile_pending_mcp_jobs(&self, now: f64) -> usize {
        self.reconcile_pending_mcp_jobs_until(now, &|| false).await
    }

    /// Shutdown-aware variant for background loops.
    pub async fn reconcile_pending_mcp_jobs_until(
        &self,
        now: f64,
        should_stop: &(dyn Fn() -> bool + Sync),
    ) -> usize {
        if self.delivery_project.is_some() {
            return 0;
        }
        let sweep_started = std::time::Instant::now();
        let Ok(jobs) = self.repo.list_pending_jobs_for_reconciliation(64).await else {
            tracing::warn!("failed to list pending external verification jobs");
            return 0;
        };
        let mut settled = 0;
        for job in jobs {
            if should_stop() {
                break;
            }
            let job_id = job.job_id.clone();
            let prev_updated_at = job.updated_at;
            let iter_now = now + sweep_started.elapsed().as_secs_f64();
            match self.reconcile_mcp_record(job, iter_now).await {
                Ok(public) if !public.pending => settled += 1,
                Ok(_) => {}
                Err(err) => {
                    tracing::warn!(
                        job_id = %job_id,
                        error = %err,
                        "reconcile MCP verification job failed"
                    );
                    let touch_at =
                        (now + sweep_started.elapsed().as_secs_f64()).max(prev_updated_at + 1.0);
                    if let Err(touch_err) = self.repo.touch_external_job(&job_id, touch_at).await {
                        tracing::warn!(
                            job_id = %job_id,
                            error = %touch_err,
                            "failed to rotate failing MCP verification job"
                        );
                    }
                }
            }
        }
        settled
    }
}

#[async_trait]
impl<R: ExternalVerifierRepository> ExternalVerifierRuntime for ExternalVerifierBridge<R> {
    async fn dispatch_mcp_proof(
        &self,
        input: McpProofDispatchInput,
    ) -> Result<PublicVerificationJobRecord, DomainError> {
        Ok(self.dispatch_mcp_proof_with_hints(input, false).await?.0)
    }

    async fn dispatch_mcp_proof_with_hints(
        &self,
        input: McpProofDispatchInput,
        auto_narrow_init: bool,
    ) -> Result<(PublicVerificationJobRecord, Option<Value>), DomainError> {
        let started = std::time::Instant::now();
        let replay_time = || input.now + started.elapsed().as_secs_f64();
        // Explicit `(lease_epoch, submission_id)` replay runs BEFORE active-lease
        // validation so post-commit disconnect retries return the settled job,
        // and enforces caller authorization BEFORE digest comparison or polling.
        if input.explicit_submission {
            if let (Some(epoch), Some(sub_id)) = (input.lease_epoch, input.submission_id.as_deref())
            {
                if let Some(existing) = self
                    .repo
                    .find_external_job_by_key(
                        &input.operation,
                        &input.member_id,
                        &input.agent_id,
                        &input.node_id,
                        epoch,
                        sub_id,
                    )
                    .await
                    .map_err(DataError::into_domain)?
                {
                    if !caller_can_read_job(&input, &existing) {
                        return Err(DomainError::Forbidden(
                            "verification job belongs to another member or session".into(),
                        ));
                    }
                    if existing.request_digest != input.request_digest {
                        return Err(DomainError::Conflict(
                            "submission_id already used with different payload".into(),
                        ));
                    }
                    return self.replay_proof(existing, replay_time).await;
                }
            }
        }

        let ctx = self
            .repo
            .load_leaf_verification_context(&input.node_id)
            .await
            .map_err(DataError::into_domain)?
            .ok_or_else(|| DomainError::NotFound(format!("node {}", input.node_id)))?;

        if ctx.backend != "lean" {
            return Err(DomainError::BadRequest(format!(
                "external verifier only supports lean backend tasks (found {})",
                ctx.backend
            )));
        }
        if !input.explicit_submission
            && input.operation == "submit_proof"
            && matches!(ctx.status.as_str(), "OPEN" | "VERIFIED" | "VERIFYING")
        {
            let job = self.frozen_implicit_proof(&input, ctx.lease_epoch).await?;
            return self.replay_proof(job, replay_time).await;
        }
        let Some(effective_agent_id) =
            resolve_effective_lease_agent_id(ctx.claimed_by.as_deref(), &input)
        else {
            return Err(DomainError::Conflict(format!(
                "stale or inactive lease for {}",
                input.operation
            )));
        };
        let checked_at = replay_time();
        if ctx.status != "LEASED" || !ctx.lease_expires_at.is_some_and(|exp| exp > checked_at) {
            return Err(DomainError::Conflict(format!(
                "stale or inactive lease for {}",
                input.operation
            )));
        }
        if ctx
            .session_deadline_at
            .is_some_and(|deadline| deadline <= checked_at)
        {
            return Err(DomainError::Conflict(
                "lease session deadline has passed".into(),
            ));
        }
        if let Some(expected_epoch) = input.lease_epoch {
            if expected_epoch != ctx.lease_epoch {
                return Err(DomainError::Conflict(
                    "lease_epoch does not match active node lease".into(),
                ));
            }
        }
        let submission_id = if let Some(explicit) = input.submission_id.clone() {
            explicit
        } else {
            match self
                .implicit_submission(
                    SubmissionReceiptKey {
                        operation: input.operation.clone(),
                        member_id: input.member_id.clone(),
                        agent_id: effective_agent_id.clone(),
                        node_id: input.node_id.clone(),
                        lease_epoch: ctx.lease_epoch,
                        submission_id: format!("auto_{}", &input.request_digest[..24]),
                    },
                    &input.request_digest,
                    |job| caller_can_read_job(&input, job),
                )
                .await?
            {
                ImplicitSubmission::Reserve(key) => key,
                ImplicitSubmission::Replay(existing) => {
                    return self.replay_proof(*existing, replay_time).await;
                }
            }
        };

        let (assembled, hint) = assemble_with_hint(&ctx, &input, auto_narrow_init)?;
        let import_hint = hint.map(|h| json!(h));
        let job_id = random_job_id()?;
        let effective_imports: Vec<String> = assembled.effective_imports.iter().cloned().collect();
        let mut stored_payload: Value =
            serde_json::from_str(&input.payload_json).unwrap_or_else(|_| json!({}));
        if let Some(obj) = stored_payload.as_object_mut() {
            obj.entry("imports")
                .or_insert_with(|| json!(effective_imports));
            if let Some(hint) = &import_hint {
                obj.insert("import_hint".into(), hint.clone());
            }
        }

        let Some((trusted_cap, trusted_env)) = self.api.trusted_scope() else {
            return Err(DomainError::ServiceUnavailable(format!(
                "external verifier is not configured for {}",
                input.operation
            )));
        };
        if !is_lean_l1_capability(trusted_cap) {
            return Err(DomainError::ServiceUnavailable(format!(
                "configured external verifier capability {trusted_cap:?} does not accept Lean L1 proofs"
            )));
        }
        let is_draft = input.operation == "verify_draft";
        let req = VerifierRequestEnvelope {
            schema_version: 1,
            request_id: format!("pmjob-{}", &job_id[3..]),
            project_id: contract_identifier("task", &ctx.task_id),
            bench_id: crate::verifier::LEAN4_BENCH_ID.into(),
            manifest_version: "1".into(),
            work_id: contract_identifier("node", &ctx.node_id),
            work_version: u64::try_from(ctx.node_version.max(1)).unwrap_or(1),
            delivery_id: job_id.clone(),
            capability: if is_draft {
                "lean4:l1-draft".to_owned()
            } else {
                trusted_cap.to_owned()
            },
            environment_id: trusted_env.to_owned(),
            content_sha256: assembled.content_sha256,
        };
        let reserved_req_json = serde_json::to_string(&req)
            .map_err(|err| DomainError::Internal(format!("serialize request: {err}")))?;
        let verifier_target = if is_draft {
            "draft".to_owned()
        } else {
            "trusted".to_owned()
        };
        let lean_payload = VerifierLeanPayload {
            request: req,
            source: assembled.source.clone(),
            signatures: vec![assembled.signature.clone()],
            allowed_imports: assembled.allowed_imports.clone(),
            target_module: None,
            allow_sorry: is_draft,
            submitter_member_id: Some(input.member_id.clone()),
        };

        // Reserve the job and draft budget, without renewing the lease, before
        // sending any request to external verifier services.
        let reserved = self
            .repo
            .reserve_external_job(&CreateExternalVerificationJobRequest {
                job_id: job_id.clone(),
                operation: input.operation.clone(),
                node_id: ctx.node_id.clone(),
                task_id: ctx.task_id.clone(),
                node_version: ctx.node_version,
                lease_epoch: ctx.lease_epoch,
                agent_id: effective_agent_id,
                member_id: input.member_id.clone(),
                authenticated_member: input.authenticated_member.clone(),
                instance_session: input.instance_session.clone(),
                submission_id,
                explicit_submission: input.explicit_submission,
                request_digest: input.request_digest.clone(),
                payload_json: stored_payload.to_string(),
                verifier_target,
                verifier_request_id: format!("pending-{}", &job_id[3..]),
                verifier_request_json: reserved_req_json,
                lease_ttl_seconds: input.lease_ttl_seconds,
                // Include lookup, context and assembly once. The repository
                // advances from here through its own transaction and lock waits.
                now: replay_time(),
            })
            .await
            .map_err(DataError::into_domain)?;

        if !reserved.inserted {
            if !caller_can_read_job(&input, &reserved.record) {
                return Err(DomainError::Forbidden(
                    "verification job belongs to another member or session".into(),
                ));
            }
            if reserved.record.request_digest != input.request_digest {
                return Err(DomainError::Conflict(
                    "submission_id already used with different payload".into(),
                ));
            }
            return self.replay_proof(reserved.record, replay_time).await;
        }

        let path = if is_draft {
            ImportPath::Draft
        } else {
            ImportPath::SingleNode
        };
        self.import_metrics
            .record(path, ImportProfile::classify(&assembled.effective_imports));
        if let Err(err) = self.api.enqueue_trusted_lean(&lean_payload).await {
            let rejected = matches!(err, DomainError::BadRequest(_) | DomainError::Conflict(_))
                || match self.api.probe_trusted_status(&lean_payload.request).await {
                    Ok(_) => false,
                    Err(DomainError::NotFound(_)) if is_draft => true,
                    Err(probe_err) => {
                        tracing::warn!(
                            job_id = %job_id,
                            enqueue_err = %err,
                            probe_err = %probe_err,
                            "enqueue failed with ambiguous status; retaining pending reservation for reconciliation"
                        );
                        return Err(err);
                    }
                };
            if rejected {
                let _ = self
                    .repo
                    .abort_reserved_external_job(&job_id, &ctx.node_id, ctx.lease_epoch)
                    .await;
                return Err(err);
            }
        }
        let updated = self
            .repo
            .attach_external_job_request(
                &job_id,
                &lean_payload.request.request_id,
                &reserved.record.verifier_request_json,
                replay_time(),
            )
            .await
            .map_err(DataError::into_domain)?
            .unwrap_or(reserved.record);
        Ok((updated.to_public(), import_hint))
    }

    async fn dispatch_mcp_decomposition(
        &self,
        input: McpDecompositionDispatchInput,
    ) -> Result<McpDecompositionOutcome, DomainError> {
        self.dispatch_mcp_decomposition_impl(input).await
    }

    async fn verify_replan_glue(
        &self,
        input: ReplanGlueVerifyInput,
    ) -> Result<ReplanGlueVerifyOutcome, DomainError> {
        self.verify_replan_glue_impl(input).await
    }

    async fn poll_mcp_job(
        &self,
        job_id: &str,
        now: f64,
    ) -> Result<Option<PublicVerificationJobRecord>, DomainError> {
        let started = std::time::Instant::now();
        let Some(job) = self
            .repo
            .get_external_job(job_id)
            .await
            .map_err(DataError::into_domain)?
        else {
            return Ok(None);
        };
        let now = now + started.elapsed().as_secs_f64();
        Ok(Some(self.reconcile_mcp_record(job, now).await?))
    }
}

#[cfg(test)]
mod delivery_runner_tests;
#[cfg(test)]
mod draft_lease_tests;
#[cfg(test)]
mod race_tests;
#[cfg(test)]
mod tests;
