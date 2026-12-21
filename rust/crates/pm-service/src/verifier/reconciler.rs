//! External verifier dispatch and reconciliation bridge for both MCP leaf proof
//! submissions (`submit_proof` / `verify_draft`) and v4 project deliveries.

mod delivery;

use super::{
    assembly::{assemble_glue_obligation, assemble_leaf_obligation, is_mathlib_only_imports},
    client::{
        is_valid_verifier_identifier, DraftJobStatus, ExternalVerifierApi, TrustedJobStatus,
        VerifierLeanPayload, VerifierRequestEnvelope, DRAFT_MAX_SOURCE_BYTES,
    },
    is_lean_l1_capability, ExternalVerifierRuntime, McpDecompositionDispatchInput,
    McpDecompositionOutcome, McpProofDispatchInput,
};
use async_trait::async_trait;
use pm_data::{DataError, ExternalVerifierRepository};
use pm_domain::{
    CommitDecompositionOutcome, CommitDecompositionRequest, CommitVerifiedProofRequest,
    CreateExternalVerificationJobRequest, DomainError, ExternalVerificationJobRecord,
    PublicVerificationJobRecord,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

// Allow the verifier HTTP call (15s timeout) to finish before crash recovery.
const DISPATCH_TIMEOUT_SECS: f64 = 30.0;
// Bounded inline wait for decomposition glue verification before returning a
// retryable pending response (`decompose_node` contract).
const DEFAULT_GLUE_INLINE_WAIT: Duration = Duration::from_secs(25);

fn random_job_id() -> Result<String, DomainError> {
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes)
        .map_err(|_| DomainError::Internal("OS randomness unavailable".into()))?;
    Ok(format!("vj_{}", hex::encode(bytes)))
}

fn random_retry_submission_id() -> Result<String, DomainError> {
    let mut bytes = [0u8; 12];
    getrandom::getrandom(&mut bytes)
        .map_err(|_| DomainError::Internal("OS randomness unavailable".into()))?;
    Ok(format!("auto_{}", hex::encode(bytes)))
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
    if job.pending {
        return false;
    }
    job.result_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .is_some_and(|val| {
            val.get("ok").and_then(Value::as_bool) == Some(false)
                && val.get("retryable").and_then(Value::as_bool) == Some(true)
        })
}

/// Bridges `ExternalVerifierRepository` (PG16) and `ExternalVerifierApi`
/// (trusted `pm-verifier-server` + optional volunteer `pm-draft-server`).
pub struct ExternalVerifierBridge<R> {
    repo: R,
    api: Arc<dyn ExternalVerifierApi>,
    glue_inline_wait: Duration,
}

impl<R> ExternalVerifierBridge<R> {
    pub fn new(repo: R, api: Arc<dyn ExternalVerifierApi>) -> Self {
        Self {
            repo,
            api,
            glue_inline_wait: DEFAULT_GLUE_INLINE_WAIT,
        }
    }

    pub fn with_glue_inline_wait(mut self, wait: Duration) -> Self {
        self.glue_inline_wait = wait;
        self
    }
}

impl<R: ExternalVerifierRepository> ExternalVerifierBridge<R> {
    async fn complete_permanent_mcp_fault(
        &self,
        job: ExternalVerificationJobRecord,
        message: &str,
        now: f64,
    ) -> Result<PublicVerificationJobRecord, DomainError> {
        let result_json = json!({
            "ok": false,
            "verified": false,
            "trusted": false,
            "draft_only": job.operation == "verify_draft",
            "compiler_checked": false,
            "execution_class": "ENV_FAULT",
            "retryable": true,
            "error": message,
        })
        .to_string();
        let updated = self
            .repo
            .complete_external_job(&job.job_id, &result_json, now)
            .await
            .map_err(DataError::into_domain)?
            .unwrap_or(job);
        Ok(updated.to_public())
    }

    async fn reconcile_mcp_record(
        &self,
        job: ExternalVerificationJobRecord,
        now: f64,
    ) -> Result<PublicVerificationJobRecord, DomainError> {
        if !job.pending {
            return Ok(job.to_public());
        }
        // The sweeper, job reads and submission replays can all see a reservation
        // before enqueue returns. A status lookup here would race the enqueue.
        if job.verifier_request_id.starts_with("pending-") {
            if now - job.created_at <= DISPATCH_TIMEOUT_SECS {
                let _ = self.repo.touch_external_job(&job.job_id, now).await;
                return Ok(job.to_public());
            }
            // A draft ID is only assigned by the server. For trusted jobs the
            // persisted request already contains our ID, so after a crash we can
            // recover the original receipt without enqueueing a second time.
            if job.verifier_target == "draft" {
                return self
                    .complete_permanent_mcp_fault(
                        job,
                        "draft verifier dispatch did not complete before timeout",
                        now,
                    )
                    .await;
            }
        }
        if job.verifier_target == "draft" {
            return self.reconcile_draft_mcp_job(job, now).await;
        }
        self.reconcile_trusted_mcp_job(job, now).await
    }

    async fn reconcile_draft_mcp_job(
        &self,
        job: ExternalVerificationJobRecord,
        now: f64,
    ) -> Result<PublicVerificationJobRecord, DomainError> {
        if !self.api.has_draft() {
            return self
                .complete_permanent_mcp_fault(
                    job,
                    "volunteer draft verifier is no longer configured",
                    now,
                )
                .await;
        }
        match self.api.poll_draft_status(&job.verifier_request_id).await {
            Ok(DraftJobStatus::Pending) => {
                let _ = self.repo.touch_external_job(&job.job_id, now).await;
                Ok(job.to_public())
            }
            Ok(DraftJobStatus::Completed {
                outcome,
                failure_class,
                detail,
            }) => {
                // Volunteer draft results are untrusted and NEVER commit proofs.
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
                let result_json = json!({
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
                })
                .to_string();
                let updated = self
                    .repo
                    .complete_external_job(&job.job_id, &result_json, now)
                    .await
                    .map_err(DataError::into_domain)?
                    .unwrap_or(job);
                Ok(updated.to_public())
            }
            Ok(DraftJobStatus::ExpiredOrLost) => {
                self.complete_permanent_mcp_fault(
                    job,
                    "volunteer draft job expired or draft service restarted",
                    now,
                )
                .await
            }
            Err(DomainError::Internal(msg)) => {
                tracing::warn!(job_id = %job.job_id, error = %msg, "permanent draft verifier poll error");
                self.complete_permanent_mcp_fault(
                    job,
                    "volunteer draft verifier returned invalid status",
                    now,
                )
                .await
            }
            Err(err) => {
                tracing::warn!(job_id = %job.job_id, error = %err, "draft verifier poll deferred");
                let _ = self.repo.touch_external_job(&job.job_id, now).await;
                Ok(job.to_public())
            }
        }
    }

    async fn reconcile_trusted_mcp_job(
        &self,
        job: ExternalVerificationJobRecord,
        now: f64,
    ) -> Result<PublicVerificationJobRecord, DomainError> {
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
        match self.api.poll_trusted_status(&request).await {
            Ok(TrustedJobStatus::Pending { .. }) => {
                let _ = self.repo.touch_external_job(&job.job_id, now).await;
                Ok(job.to_public())
            }
            Ok(TrustedJobStatus::Exhausted) => {
                self.complete_permanent_mcp_fault(
                    job,
                    "external verifier exhausted retry attempts",
                    now,
                )
                .await
            }
            Ok(TrustedJobStatus::Completed {
                outcome,
                trusted,
                failure_class,
                verified,
                receipt_json,
            }) => {
                if job.operation == "submit_proof" && verified {
                    let payload: Value = serde_json::from_str(&job.payload_json).map_err(|_| {
                        DomainError::Internal("corrupt stored proof payload".into())
                    })?;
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
                            now,
                        )
                        .await
                        .map_err(DataError::into_domain)?;
                    return Ok(settled.to_public());
                }
                if is_decomposition_operation(&job.operation) && verified {
                    let mut commit_req: CommitDecompositionRequest =
                        serde_json::from_str(&job.payload_json).map_err(|_| {
                            DomainError::Internal("corrupt stored decomposition payload".into())
                        })?;
                    commit_req.now = now;
                    let settled = self
                        .repo
                        .commit_decomposition_and_complete_job(&commit_req, &job.job_id, now)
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
                let result_json = json!({
                    "ok": ok,
                    "verified": verified,
                    "trusted": trusted,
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
                })
                .to_string();
                let updated = self
                    .repo
                    .complete_external_job(&job.job_id, &result_json, now)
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
        let Ok(jobs) = self.repo.list_pending_external_jobs(64).await else {
            tracing::warn!("failed to list pending external verification jobs");
            return 0;
        };
        let mut settled = 0;
        for job in jobs {
            if should_stop() {
                break;
            }
            match self.reconcile_mcp_record(job, now).await {
                Ok(public) if !public.pending => settled += 1,
                Ok(_) => {}
                Err(err) => tracing::warn!(error = %err, "reconcile MCP verification job failed"),
            }
        }
        settled
    }

    fn project_settled_decomposition(
        public: PublicVerificationJobRecord,
        replayed: bool,
    ) -> Result<McpDecompositionOutcome, DomainError> {
        let val: Value = public
            .result_json
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or(Value::Null);
        if val.get("ok").and_then(Value::as_bool) == Some(true) {
            let mut outcome: CommitDecompositionOutcome =
                serde_json::from_value(val["decomposition"].clone()).map_err(|_| {
                    DomainError::Internal("corrupt stored decomposition outcome".into())
                })?;
            if replayed {
                outcome.replayed = true;
            }
            return Ok(McpDecompositionOutcome::Committed(Box::new(outcome)));
        }

        let exec_class = val
            .get("execution_class")
            .and_then(Value::as_str)
            .unwrap_or("PROOF_REJECTED");
        let retryable = val
            .get("retryable")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let error_msg = val
            .get("error")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("glue verification failed");
        if exec_class == "LEASE_CONFLICT" {
            return Err(DomainError::Conflict(error_msg.to_string()));
        }
        if retryable {
            return Err(DomainError::ServiceUnavailable(format!(
                "glue verification infrastructure error (job_id={}): {error_msg}",
                public.job_id
            )));
        }

        let diagnostic = val
            .get("diagnostic")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let lean_error_digest = val
            .get("lean_error_digest")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let errors = val
            .get("errors")
            .cloned()
            .filter(Value::is_array)
            .unwrap_or_else(|| {
                if diagnostic.is_empty() {
                    json!([error_msg])
                } else {
                    json!([diagnostic])
                }
            });
        let verifiable_fact = val
            .get("verifiable_fact")
            .and_then(Value::as_str)
            .unwrap_or("Lean rejected the decomposition glue");
        Ok(McpDecompositionOutcome::Rejected(json!({
            "ok": false,
            "verified": false,
            "trusted": val.get("trusted").and_then(Value::as_bool).unwrap_or(true),
            "compiler_checked": val.get("compiler_checked").and_then(Value::as_bool).unwrap_or(true),
            "job_id": public.job_id,
            "operation": public.operation,
            "node_id": public.node_id,
            "lease_epoch": public.lease_epoch,
            "execution_class": exec_class,
            "error_code": "COMPILE_ERROR",
            "retryable": false,
            "error": "glue verification failed",
            "errors": errors,
            "diagnostic": diagnostic,
            "lean_error_digest": lean_error_digest,
            "verifiable_fact": verifiable_fact,
        })))
    }

    async fn wait_and_settle_decomposition(
        &self,
        mut job: ExternalVerificationJobRecord,
        base_now: f64,
        already_settled_before_call: bool,
    ) -> Result<McpDecompositionOutcome, DomainError> {
        let started = Instant::now();
        let mut delay = Duration::from_millis(250);
        let job_id = job.job_id.clone();
        loop {
            let now = base_now + started.elapsed().as_secs_f64();
            let public = self.reconcile_mcp_record(job, now).await?;
            if !public.pending {
                return Self::project_settled_decomposition(public, already_settled_before_call);
            }
            let elapsed = started.elapsed();
            if elapsed >= self.glue_inline_wait {
                return Err(DomainError::ServiceUnavailable(format!(
                    "glue verification pending (job_id={}, lease_epoch={}). Retry with the original parameters and submission_id, or poll get_verification_job",
                    public.job_id, public.lease_epoch
                )));
            }
            let remaining = self.glue_inline_wait.saturating_sub(elapsed);
            tokio::time::sleep(delay.min(remaining)).await;
            delay = (delay * 2).min(Duration::from_secs(2));
            job = self
                .repo
                .get_external_job(&job_id)
                .await
                .map_err(DataError::into_domain)?
                .ok_or_else(|| DomainError::NotFound(format!("verification job {job_id}")))?;
        }
    }
}

#[async_trait]
impl<R: ExternalVerifierRepository> ExternalVerifierRuntime for ExternalVerifierBridge<R> {
    async fn dispatch_mcp_proof(
        &self,
        input: McpProofDispatchInput,
    ) -> Result<PublicVerificationJobRecord, DomainError> {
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
                    return self.reconcile_mcp_record(existing, input.now).await;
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
        if ctx.status != "LEASED"
            || ctx.claimed_by.as_deref() != Some(input.agent_id.as_str())
            || !ctx.lease_expires_at.is_some_and(|exp| exp > input.now)
        {
            return Err(DomainError::Conflict(format!(
                "stale or inactive lease for {}",
                input.operation
            )));
        }
        if let Some(expected_epoch) = input.lease_epoch {
            if expected_epoch != ctx.lease_epoch {
                return Err(DomainError::Conflict(
                    "lease_epoch does not match active node lease".into(),
                ));
            }
        }
        if let Some(max_attempts) = ctx.max_verify_attempts {
            if ctx.verify_attempts_used >= max_attempts {
                return Err(DomainError::Conflict(
                    "max_verify_attempts budget exhausted for this lease".into(),
                ));
            }
        }

        // For implicit submissions, dedupe in-flight or terminal non-retryable
        // attempts, but allocate a fresh submission_id if the prior attempt ended
        // with a retryable infrastructure fault so retries are never poisoned.
        let submission_id = if let Some(explicit) = input.submission_id.clone() {
            explicit
        } else {
            let base_id = format!("auto_{}", &input.request_digest[..24]);
            if let Some(existing) = self
                .repo
                .find_external_job_by_key(
                    &input.operation,
                    &input.member_id,
                    &input.agent_id,
                    &input.node_id,
                    ctx.lease_epoch,
                    &base_id,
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
                if !job_is_retryable_failure(&existing) {
                    return self.reconcile_mcp_record(existing, input.now).await;
                }
                random_retry_submission_id()?
            } else {
                base_id
            }
        };

        let assembled = assemble_leaf_obligation(
            &ctx,
            &input.proof_body,
            &input.helpers,
            input.imports.as_deref(),
        )?;
        let job_id = random_job_id()?;
        let effective_imports: Vec<String> = assembled.effective_imports.iter().cloned().collect();
        let mut stored_payload: Value =
            serde_json::from_str(&input.payload_json).unwrap_or_else(|_| json!({}));
        if let Some(obj) = stored_payload.as_object_mut() {
            obj.entry("imports")
                .or_insert_with(|| json!(effective_imports));
        }

        let draft_compatible = input.operation == "verify_draft"
            && self.api.has_draft()
            && is_mathlib_only_imports(&assembled.effective_imports);
        let use_draft = draft_compatible && assembled.source.len() <= DRAFT_MAX_SOURCE_BYTES;

        let (verifier_target, reserved_req_json, trusted_payload) = if use_draft {
            ("draft".to_owned(), "{}".to_owned(), None)
        } else {
            // `submit_proof` ALWAYS requires the trusted verifier; never route to volunteer drafts.
            let Some((trusted_cap, trusted_env)) = self.api.trusted_scope() else {
                if draft_compatible && assembled.source.len() > DRAFT_MAX_SOURCE_BYTES {
                    return Err(DomainError::BadRequest(format!(
                        "draft source exceeds volunteer draft verifier {DRAFT_MAX_SOURCE_BYTES}-byte limit"
                    )));
                }
                return Err(DomainError::ServiceUnavailable(format!(
                    "trusted external verifier is not configured for {}",
                    input.operation
                )));
            };
            if !is_lean_l1_capability(trusted_cap) {
                return Err(DomainError::ServiceUnavailable(format!(
                    "configured trusted external verifier capability {trusted_cap:?} does not accept Lean L1 proofs"
                )));
            }
            let req = VerifierRequestEnvelope {
                schema_version: 1,
                request_id: format!("pmjob-{}", &job_id[3..]),
                project_id: contract_identifier("task", &ctx.task_id),
                bench_id: "lean4-proof".into(),
                manifest_version: "1".into(),
                work_id: contract_identifier("node", &ctx.node_id),
                work_version: u64::try_from(ctx.node_version.max(1)).unwrap_or(1),
                delivery_id: job_id.clone(),
                capability: trusted_cap.to_owned(),
                environment_id: trusted_env.to_owned(),
                content_sha256: assembled.content_sha256,
            };
            let req_json = serde_json::to_string(&req)
                .map_err(|err| DomainError::Internal(format!("serialize request: {err}")))?;
            let lean_payload = VerifierLeanPayload {
                request: req,
                source: assembled.source.clone(),
                signatures: vec![assembled.signature.clone()],
                allowed_imports: assembled.allowed_imports.clone(),
                target_module: None,
            };
            ("trusted".to_owned(), req_json, Some(lean_payload))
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
                agent_id: input.agent_id.clone(),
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
            return self.reconcile_mcp_record(reserved.record, input.now).await;
        }

        let dispatch_res = if let Some(lean_payload) = trusted_payload {
            self.api
                .enqueue_trusted_lean(&lean_payload)
                .await
                .map(|_| lean_payload.request.request_id)
        } else {
            self.api
                .submit_draft(&assembled.source, &[assembled.signature], true)
                .await
        };

        match dispatch_res {
            Ok(request_id) => {
                let updated = self
                    .repo
                    .attach_external_job_request(
                        &job_id,
                        &request_id,
                        &reserved.record.verifier_request_json,
                        input.now,
                    )
                    .await
                    .map_err(DataError::into_domain)?
                    .unwrap_or(reserved.record);
                Ok(updated.to_public())
            }
            Err(err) => {
                let _ = self
                    .repo
                    .abort_reserved_external_job(&job_id, &ctx.node_id, ctx.lease_epoch)
                    .await;
                Err(err)
            }
        }
    }

    async fn dispatch_mcp_decomposition(
        &self,
        mut input: McpDecompositionDispatchInput,
    ) -> Result<McpDecompositionOutcome, DomainError> {
        let req = &input.commit_req;
        let now = req.now;

        // 1. Explicit `(lease_epoch, submission_id)` replay runs BEFORE active-lease
        //    validation so post-commit disconnect retries return the committed
        //    outcome cleanly even after parent transitions to DECOMPOSED.
        if input.explicit_submission {
            if let (Some(epoch), Some(sub_id)) = (req.lease_epoch, req.submission_id.as_deref()) {
                if let Some(existing) = self
                    .repo
                    .find_external_job_by_key(
                        &req.operation,
                        &req.member_key,
                        &req.agent_id,
                        &req.parent_node_id,
                        epoch,
                        sub_id,
                    )
                    .await
                    .map_err(DataError::into_domain)?
                {
                    if !caller_identity_can_read_job(
                        input.authenticated_member.as_deref(),
                        input.instance_session.as_deref(),
                        input.primary_role.as_deref(),
                        &existing,
                    ) {
                        return Err(DomainError::Forbidden(
                            "verification job belongs to another member or session".into(),
                        ));
                    }
                    if existing.request_digest != input.request_digest {
                        return Err(DomainError::Conflict(
                            "submission_id already used with different payload".into(),
                        ));
                    }
                    let already_done = !existing.pending;
                    return self
                        .wait_and_settle_decomposition(existing, now, already_done)
                        .await;
                }
            }
        }

        // 2. Load parent node, task, parent `depends_on`, and `shared_child_ids`.
        let ctx = self
            .repo
            .load_decomposition_verification_context(&req.parent_node_id, &req.shared_child_ids)
            .await
            .map_err(DataError::into_domain)?
            .ok_or_else(|| DomainError::NotFound(format!("node {}", req.parent_node_id)))?;

        if ctx.leaf.backend == "mock" {
            let outcome = self
                .repo
                .commit_mock_decomposition(&input.commit_req)
                .await
                .map_err(DataError::into_domain)?;
            return Ok(McpDecompositionOutcome::Committed(Box::new(outcome)));
        }
        if ctx.leaf.backend != "lean" {
            return Err(DomainError::BadRequest(format!(
                "external verifier only supports lean backend tasks (found {})",
                ctx.leaf.backend
            )));
        }

        // 3. Dedupe implicit retries (`submit_refinement` without `submission_id`)
        //    BEFORE the active-lease check so a retry after background settlement
        //    at the same `lease_epoch` replays the committed outcome cleanly.
        let mut implicit_retry_needed = false;
        let implicit_base_id = if req.submission_id.is_none() {
            let base_id = format!("auto_{}", &input.request_digest[..24]);
            if let Some(existing) = self
                .repo
                .find_external_job_by_key(
                    &req.operation,
                    &req.member_key,
                    &req.agent_id,
                    &req.parent_node_id,
                    ctx.leaf.lease_epoch,
                    &base_id,
                )
                .await
                .map_err(DataError::into_domain)?
            {
                if !caller_identity_can_read_job(
                    input.authenticated_member.as_deref(),
                    input.instance_session.as_deref(),
                    input.primary_role.as_deref(),
                    &existing,
                ) {
                    return Err(DomainError::Forbidden(
                        "verification job belongs to another member or session".into(),
                    ));
                }
                if existing.request_digest != input.request_digest {
                    return Err(DomainError::Conflict(
                        "submission_id already used with different payload".into(),
                    ));
                }
                if !job_is_retryable_failure(&existing) {
                    let already_done = !existing.pending;
                    return self
                        .wait_and_settle_decomposition(existing, now, already_done)
                        .await;
                }
                implicit_retry_needed = true;
            }
            Some(base_id)
        } else {
            None
        };

        // 4. Enforce active lease, epoch/version match, attempt budget, and
        //    `hole_dependencies` subset check before burning Lean compile time.
        if ctx.leaf.status != "LEASED"
            || ctx.leaf.claimed_by.as_deref() != Some(req.agent_id.as_str())
            || !ctx.leaf.lease_expires_at.is_some_and(|exp| exp > now)
        {
            return Err(DomainError::Conflict(format!(
                "stale or inactive lease for {}",
                req.operation
            )));
        }
        if let Some(expected_epoch) = req.lease_epoch {
            if expected_epoch != ctx.leaf.lease_epoch {
                return Err(DomainError::Conflict(
                    "lease_epoch does not match active node lease".into(),
                ));
            }
        }
        if let Some(expected_version) = req.expected_version {
            if expected_version != ctx.leaf.node_version {
                return Err(DomainError::Conflict(
                    "version does not match active node version".into(),
                ));
            }
        }
        if let Some(max_attempts) = ctx.leaf.max_verify_attempts {
            if ctx.leaf.verify_attempts_used >= max_attempts {
                return Err(DomainError::Conflict(
                    "max_verify_attempts budget exhausted for this lease".into(),
                ));
            }
        }
        if req.operation == "submit_skeleton" {
            let allowed_deps: BTreeSet<&str> =
                ctx.leaf.deps.iter().map(|d| d.node_id.as_str()).collect();
            for child in &req.children {
                for dep in &child.depends_on {
                    if !allowed_deps.contains(dep.as_str()) {
                        return Err(DomainError::Conflict(
                            "hole_dependencies may only select the parent's declared depends_on IDs"
                                .into(),
                        ));
                    }
                }
            }
        }

        let submission_id = if let Some(explicit) = req.submission_id.clone() {
            explicit
        } else if implicit_retry_needed {
            random_retry_submission_id()?
        } else {
            implicit_base_id.expect("computed for implicit submission")
        };

        // 5. Assemble standalone Lean 4 glue obligation & require trusted verifier.
        let assembled = assemble_glue_obligation(
            &ctx,
            &req.children,
            &req.glue_proof,
            &req.glue_helpers,
            input.submitted_imports.as_deref(),
        )?;
        let effective_imports: Vec<String> = assembled.effective_imports.iter().cloned().collect();

        let Some((trusted_cap, trusted_env)) = self.api.trusted_scope() else {
            return Err(DomainError::ServiceUnavailable(format!(
                "trusted external verifier is not configured for {}",
                req.operation
            )));
        };
        if !is_lean_l1_capability(trusted_cap) {
            return Err(DomainError::ServiceUnavailable(format!(
                "configured trusted external verifier capability {trusted_cap:?} does not accept Lean L1 glue proofs"
            )));
        }

        // Normalize stored commit request with resolved epoch, version, and
        // authoritative effective imports before persisting into `payload_json`.
        input.commit_req.lease_epoch = Some(ctx.leaf.lease_epoch);
        input.commit_req.expected_version = Some(ctx.leaf.node_version);
        input.commit_req.parent_imports = effective_imports.clone();
        if input.commit_req.operation == "submit_skeleton" && input.submitted_imports.is_none() {
            for child in &mut input.commit_req.children {
                if child.imports.is_empty() {
                    child.imports = effective_imports.clone();
                }
            }
        }
        let payload_json = serde_json::to_string(&input.commit_req).map_err(|err| {
            DomainError::Internal(format!("serialize decomposition payload: {err}"))
        })?;

        let job_id = random_job_id()?;
        let verifier_req = VerifierRequestEnvelope {
            schema_version: 1,
            request_id: format!("pmjob-{}", &job_id[3..]),
            project_id: contract_identifier("task", &ctx.leaf.task_id),
            bench_id: "lean4-glue".into(),
            manifest_version: "1".into(),
            work_id: contract_identifier("node", &ctx.leaf.node_id),
            work_version: u64::try_from(ctx.leaf.node_version.max(1)).unwrap_or(1),
            delivery_id: job_id.clone(),
            capability: trusted_cap.to_owned(),
            environment_id: trusted_env.to_owned(),
            content_sha256: assembled.content_sha256,
        };
        let req_json = serde_json::to_string(&verifier_req)
            .map_err(|err| DomainError::Internal(format!("serialize request: {err}")))?;
        let lean_payload = VerifierLeanPayload {
            request: verifier_req,
            source: assembled.source,
            signatures: vec![assembled.signature],
            allowed_imports: assembled.allowed_imports,
            target_module: None,
        };

        // 6. Reserve DB row before sending outbound request to trusted verifier.
        let reserved = self
            .repo
            .reserve_external_job(&CreateExternalVerificationJobRequest {
                job_id: job_id.clone(),
                operation: input.commit_req.operation.clone(),
                node_id: ctx.leaf.node_id.clone(),
                task_id: ctx.leaf.task_id.clone(),
                node_version: ctx.leaf.node_version,
                lease_epoch: ctx.leaf.lease_epoch,
                agent_id: input.commit_req.agent_id.clone(),
                member_id: input.commit_req.member_key.clone(),
                authenticated_member: input.authenticated_member.clone(),
                instance_session: input.instance_session.clone(),
                submission_id,
                explicit_submission: input.explicit_submission,
                request_digest: input.request_digest.clone(),
                payload_json,
                verifier_target: "trusted".into(),
                verifier_request_id: format!("pending-{}", &job_id[3..]),
                verifier_request_json: req_json.clone(),
                lease_ttl_seconds: input.commit_req.lease_ttl_seconds,
                now,
            })
            .await
            .map_err(DataError::into_domain)?;

        if !reserved.inserted {
            if !caller_identity_can_read_job(
                input.authenticated_member.as_deref(),
                input.instance_session.as_deref(),
                input.primary_role.as_deref(),
                &reserved.record,
            ) {
                return Err(DomainError::Forbidden(
                    "verification job belongs to another member or session".into(),
                ));
            }
            if reserved.record.request_digest != input.request_digest {
                return Err(DomainError::Conflict(
                    "submission_id already used with different payload".into(),
                ));
            }
            let already_done = !reserved.record.pending;
            return self
                .wait_and_settle_decomposition(reserved.record, now, already_done)
                .await;
        }

        // 7. Enqueue on trusted verifier, attach request ID, and inline-poll.
        match self.api.enqueue_trusted_lean(&lean_payload).await {
            Ok(_) => {
                let updated = self
                    .repo
                    .attach_external_job_request(
                        &job_id,
                        &lean_payload.request.request_id,
                        &req_json,
                        now,
                    )
                    .await
                    .map_err(DataError::into_domain)?
                    .unwrap_or(reserved.record);
                self.wait_and_settle_decomposition(updated, now, false)
                    .await
            }
            Err(err) => {
                let _ = self
                    .repo
                    .abort_reserved_external_job(&job_id, &ctx.leaf.node_id, ctx.leaf.lease_epoch)
                    .await;
                Err(err)
            }
        }
    }

    async fn poll_mcp_job(
        &self,
        job_id: &str,
        now: f64,
    ) -> Result<Option<PublicVerificationJobRecord>, DomainError> {
        let Some(job) = self
            .repo
            .get_external_job(job_id)
            .await
            .map_err(DataError::into_domain)?
        else {
            return Ok(None);
        };
        Ok(Some(self.reconcile_mcp_record(job, now).await?))
    }
}

#[cfg(test)]
mod tests;
