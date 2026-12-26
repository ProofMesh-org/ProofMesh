//! External verifier dispatch and reconciliation bridge for both MCP leaf proof
//! submissions (`submit_proof` / `verify_draft`) and v4 project deliveries.

mod auto_close;
mod decomposition;
mod delivery;
mod implicit;
mod leaf;
mod merge;
mod replan;

use super::{
    assembly::{
        assemble_leaf_obligation, assemble_refutation_obligation, check_projected_task_bytes,
    },
    client::{
        extract_peak_rss_mb, is_same_host_plan_size_rejection, is_valid_verifier_identifier,
        ExternalVerifierApi, TrustedJobStatus, VerifierLeanPayload, VerifierRequestEnvelope,
    },
    is_lean_l1_capability, ExternalVerifierRuntime, McpDecompositionDispatchInput,
    McpDecompositionOutcome, McpProofDispatchInput, ReplanGlueVerifyInput, ReplanGlueVerifyOutcome,
};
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

fn job_is_retryable_failure(job: &ExternalVerificationJobRecord) -> bool {
    job.is_retryable_failure()
}

/// Bridges `ExternalVerifierRepository` (PG16) and `ExternalVerifierApi`
/// (unified `pm-verifier-server`).
pub struct ExternalVerifierBridge<R> {
    repo: R,
    api: Arc<dyn ExternalVerifierApi>,
    glue_inline_wait: Duration,
    delivery_project: Option<String>,
}

impl<R> ExternalVerifierBridge<R> {
    pub fn new(repo: R, api: Arc<dyn ExternalVerifierApi>) -> Self {
        Self {
            repo,
            api,
            glue_inline_wait: DEFAULT_GLUE_INLINE_WAIT,
            delivery_project: None,
        }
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

    /// Sweep stale `PM_VERIFY_PLANS` files verified against the external verifier (`C-048`).
    pub async fn sweep_stale_same_host_plans(&self, max_age: Duration) -> usize {
        self.api.sweep_stale_same_host_plans(max_age).await
    }
}

impl<R: ExternalVerifierRepository> ExternalVerifierBridge<R> {
    async fn complete_mcp_fault(
        &self,
        job: ExternalVerificationJobRecord,
        execution_class: &str,
        error_code: Option<&str>,
        retryable: bool,
        message: &str,
        now: f64,
    ) -> Result<PublicVerificationJobRecord, DomainError> {
        let mut payload = json!({
            "ok": false,
            "verified": false,
            "trusted": false,
            "draft_only": job.operation == "verify_draft",
            "compiler_checked": false,
            "execution_class": execution_class,
            "retryable": retryable,
            "error": message,
        });
        if let Some(code) = error_code {
            payload["error_code"] = json!(code);
        }
        let result_json = payload.to_string();
        let refund_verify_attempt = pm_domain::charges_verification_attempt(&job.operation);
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

    async fn complete_permanent_mcp_fault(
        &self,
        job: ExternalVerificationJobRecord,
        message: &str,
        now: f64,
    ) -> Result<PublicVerificationJobRecord, DomainError> {
        self.complete_mcp_fault(job, "ENV_FAULT", None, true, message, now)
            .await
    }

    pub(super) async fn complete_corrupt_payload_fault(
        &self,
        job: ExternalVerificationJobRecord,
        message: &str,
        now: f64,
    ) -> Result<PublicVerificationJobRecord, DomainError> {
        self.complete_mcp_fault(
            job,
            "CORRUPT_PAYLOAD",
            Some("CORRUPT_PAYLOAD"),
            false,
            message,
            now,
        )
        .await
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
        let is_refutation = job.operation == "verify_refutation";
        if is_refutation && !leaf::matches_refutation_job(&job, &request) {
            return self
                .complete_permanent_mcp_fault(job, "invalid refutation request binding", now)
                .await;
        }
        match self.api.poll_trusted_status(&request).await {
            Ok(TrustedJobStatus::Pending { .. }) => {
                let _ = self.repo.touch_external_job(&job.job_id, now).await;
                Ok(job.to_public())
            }
            Ok(TrustedJobStatus::Exhausted) | Err(DomainError::NotFound(_))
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
            Ok(TrustedJobStatus::Exhausted) => {
                self.complete_permanent_mcp_fault(
                    job,
                    "external verifier exhausted retry attempts",
                    now,
                )
                .await
            }
            Ok(TrustedJobStatus::DraftCompleted { .. }) if is_refutation => {
                self.complete_permanent_mcp_fault(job, "unsigned refutation result", now)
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
                        json!(match failure_class.as_deref() {
                            Some("resource_limit") => "RESOURCE_LIMIT",
                            Some("timeout") => "TRANSPORT",
                            _ => "ENV_FAULT",
                        }),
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
                if is_refutation && outcome == "passed" {
                    if !verified || !trusted || failure_class.is_some() {
                        return self
                            .complete_permanent_mcp_fault(job, "untrusted refutation result", now)
                            .await;
                    }
                    return self
                        .record_refutation(job, &request, &receipt_json, now)
                        .await;
                }
                if job.operation == "submit_proof"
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
                    let proof_body = payload["proof_body"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string();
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
                        submission_id: job.explicit_submission.then(|| job.submission_id.clone()),
                        request_digest: job.explicit_submission.then(|| job.request_digest.clone()),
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
                        json!(match failure_class.as_deref() {
                            Some("resource_limit") => "RESOURCE_LIMIT",
                            Some("timeout") => "TRANSPORT",
                            _ => "ENV_FAULT",
                        }),
                        true,
                    ),
                };
                let detail = receipt_json.get("detail").and_then(Value::as_str);
                let (diagnostic, lean_error_digest, errors, verifiable_fact) =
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
                let refund_verify_attempt = pm_domain::charges_verification_attempt(&job.operation)
                    && !compiler_checked
                    && retryable;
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
        let Ok(jobs) = self.repo.list_pending_external_jobs(64).await else {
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
                    return self.reconcile_mcp_record(existing, replay_time()).await;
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
        let Some(effective_agent_id) =
            resolve_effective_lease_agent_id(ctx.claimed_by.as_deref(), &input)
        else {
            return Err(DomainError::Conflict(format!(
                "stale or inactive lease for {}",
                input.operation
            )));
        };
        if ctx.status != "LEASED" || !ctx.lease_expires_at.is_some_and(|exp| exp > input.now) {
            return Err(DomainError::Conflict(format!(
                "stale or inactive lease for {}",
                input.operation
            )));
        }
        if ctx
            .session_deadline_at
            .is_some_and(|deadline| deadline <= input.now)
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
                    return self.reconcile_mcp_record(*existing, replay_time()).await;
                }
            }
        };

        let (assembled, stored_payload) = self.prepare_leaf(&ctx, &input).await?;
        let job_id = random_job_id()?;

        let Some((trusted_cap, trusted_env)) = self.api.trusted_scope() else {
            return Err(DomainError::ServiceUnavailable(format!(
                "external verifier is not configured for {}",
                input.operation
            )));
        };
        if !is_lean_l1_capability(trusted_cap)
            || (input.operation == "verify_refutation" && trusted_cap != "lean4:l1")
        {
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

        // Reserve DB row and update lease activity / attempt budget BEFORE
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
                now: input.now,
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
            return self
                .reconcile_mcp_record(reserved.record, replay_time())
                .await;
        }

        match self.api.enqueue_trusted_lean(&lean_payload).await {
            Ok(_) => {}
            Err(err) => {
                if matches!(err, DomainError::BadRequest(_) | DomainError::Conflict(_)) {
                    let _ = self
                        .repo
                        .abort_reserved_external_job(&job_id, &ctx.node_id, ctx.lease_epoch)
                        .await;
                    return Err(err);
                }
                match self.api.poll_trusted_status(&lean_payload.request).await {
                    Ok(_) => {}
                    Err(DomainError::NotFound(_)) => {
                        let _ = self
                            .repo
                            .abort_reserved_external_job(&job_id, &ctx.node_id, ctx.lease_epoch)
                            .await;
                        return Err(err);
                    }
                    Err(probe_err) => {
                        tracing::warn!(
                            job_id = %job_id,
                            enqueue_err = %err,
                            probe_err = %probe_err,
                            "enqueue failed with ambiguous status; retaining pending reservation for reconciliation"
                        );
                        return Err(err);
                    }
                }
            }
        }
        let updated = self
            .repo
            .attach_external_job_request(
                &job_id,
                &lean_payload.request.request_id,
                &reserved.record.verifier_request_json,
                input.now,
            )
            .await
            .map_err(DataError::into_domain)?
            .unwrap_or(reserved.record);
        Ok(updated.to_public())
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
