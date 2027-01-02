//! External verifier dispatch and reconciliation bridge for both MCP leaf proof
//! submissions (`submit_proof` / `verify_draft` / `verify_refutation`) and v4 project deliveries.

mod admission;
mod auto_close;
mod decomposition;
mod delivery;
mod diagnostics;
mod dispatch;
mod fault;
mod followup;
mod implicit;
mod leaf;
mod merge;
mod replan;
mod trusted;

pub use merge::{MergeSweep, PENDING_POLL_MIN_INTERVAL as MERGE_POLL_MIN_INTERVAL};

use super::{
    assembly::package_pmev_dag_modules,
    client::{
        check_pmev_dag_body_size, check_pmev_lean_body_size, extract_peak_rss_mb,
        is_same_host_plan_size_rejection, is_valid_verifier_identifier, ExternalVerifierApi,
        TrustedJobStatus, VerifierDagPayload, VerifierLeanPayload, VerifierRequestEnvelope,
    },
    import_hints::assemble_with_hint,
    is_lean_l1_capability, is_lean_verified_proof_capability, ExternalVerifierRuntime,
    McpDecompositionDispatchInput, McpDecompositionOutcome, McpProofDispatchInput, PolledMcpJob,
    ReplanGlueVerifyInput, ReplanGlueVerifyOutcome,
};
use crate::metrics::{ImportPath, ImportProfile, LeanImportMetrics};
use async_trait::async_trait;
use pm_data::{DataError, ExternalVerifierRepository};
use pm_domain::{
    CommitDecompositionRequest, CommitVerifiedProofRequest, CreateExternalVerificationJobRequest,
    DomainError, ExternalVerificationJobRecord, ImplicitSubmission, PublicVerificationJobRecord,
    SubmissionReceiptKey, VerifierChannel, MAX_DEFAULT_SINGLE_FILE_BYTES, PMEV_DAG_L2_CAPABILITY,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

const ZSTD_COMPRESSION_LEVEL: i32 = 3;
const MAX_DECODED_ZST_PAYLOAD_BYTES: usize = 32 * 1024 * 1024;
const INLINE_PROOF_JSON_THRESHOLD_BYTES: usize = 65_536;

/// Ephemeral zstd-compressed payload stored in `external_verification_jobs.payload_zst`
/// while `pending = TRUE` and wiped (`payload_zst = NULL`) atomically on settlement.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum PmevZstEnvelope {
    SingleFile {
        lean_payload: VerifierLeanPayload,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        commit_proof_body: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        commit_helpers: Option<String>,
    },
    Dag {
        dag_payload: VerifierDagPayload,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        commit_proof_body: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        commit_helpers: Option<String>,
    },
}

pub(crate) fn encode_pmev_zst(envelope: &PmevZstEnvelope) -> Result<Vec<u8>, DomainError> {
    let raw = serde_json::to_vec(envelope)
        .map_err(|e| DomainError::Internal(format!("serialize PMEV zst payload: {e}")))?;
    zstd::encode_all(std::io::Cursor::new(raw), ZSTD_COMPRESSION_LEVEL)
        .map_err(|e| DomainError::Internal(format!("compress PMEV zst payload: {e}")))
}

pub(crate) fn decode_pmev_zst(compressed: &[u8]) -> Result<PmevZstEnvelope, DomainError> {
    let decoder = zstd::Decoder::new(std::io::Cursor::new(compressed))
        .map_err(|e| DomainError::Internal(format!("init PMEV zst decoder: {e}")))?;
    let mut limited = decoder.take((MAX_DECODED_ZST_PAYLOAD_BYTES + 1) as u64);
    let mut out = Vec::new();
    limited
        .read_to_end(&mut out)
        .map_err(|e| DomainError::Internal(format!("decompress PMEV zst payload: {e}")))?;
    if out.len() > MAX_DECODED_ZST_PAYLOAD_BYTES {
        return Err(DomainError::Internal(
            "decompressed PMEV zst payload exceeded 32 MiB safety bound".into(),
        ));
    }
    serde_json::from_slice(&out)
        .map_err(|e| DomainError::Internal(format!("parse PMEV zst payload: {e}")))
}

// Allow the verifier HTTP call (15s timeout) to finish before crash recovery.
const DISPATCH_TIMEOUT_SECS: f64 = 30.0;
// Explicit PMEV enqueue may take 50s, followed by a status probe. A draft
// must not be retired by a racing 404 while the original call is in flight.
const PMEV_DISPATCH_TIMEOUT_SECS: f64 = 90.0;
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

fn is_decomposition_operation(op: &str) -> bool {
    matches!(op, "submit_skeleton" | "submit_refinement")
}

fn build_diagnostic_fields(
    ok: bool,
    compiler_checked: bool,
    operation: &str,
    raw_detail: Option<&str>,
) -> (diagnostics::Diagnostics, &'static str) {
    let fields = diagnostics::Diagnostics::from_detail(ok, raw_detail);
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
    (fields, verifiable_fact)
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

/// Result of reconciling one MCP verification job record, preserving whether
/// this call won the authoritative decomposition settlement CAS and any
/// confirmed-lease quote locked on that CAS win.
pub(super) struct ReconciledMcpJob {
    pub(super) record: PublicVerificationJobRecord,
    pub(super) did_commit: bool,
    pub(super) kept_quote_checked: bool,
    pub(super) confirmed_kept_quote: Option<(Value, f64)>,
}

impl ReconciledMcpJob {
    pub(super) fn unchanged(record: PublicVerificationJobRecord) -> Self {
        Self {
            record,
            did_commit: false,
            kept_quote_checked: false,
            confirmed_kept_quote: None,
        }
    }

    pub(super) fn into_polled(self) -> PolledMcpJob {
        PolledMcpJob {
            record: self.record,
            did_commit: self.did_commit,
            kept_quote_checked: self.kept_quote_checked,
            confirmed_kept_quote: self.confirmed_kept_quote,
        }
    }
}

/// Bridges `ExternalVerifierRepository` (PG16) and `ExternalVerifierApi`
/// (unified `pm-verifier-server`).
pub struct ExternalVerifierBridge<R> {
    formal: Option<super::client::formal::FormalDispatch>,
    repo: R,
    api: Arc<dyn ExternalVerifierApi>,
    import_metrics: Arc<LeanImportMetrics>,
    pmev_admission: bool,
    glue_inline_wait: Duration,
    delivery_project: Option<String>,
    points: Option<Arc<crate::points::PointsRuntime>>,
}

impl<R> ExternalVerifierBridge<R> {
    pub fn new(repo: R, api: Arc<dyn ExternalVerifierApi>) -> Self {
        Self {
            formal: None,
            repo,
            api,
            import_metrics: Arc::default(),
            pmev_admission: false,
            glue_inline_wait: DEFAULT_GLUE_INLINE_WAIT,
            delivery_project: None,
            points: None,
        }
    }

    /// Only controls new explicit PMEV reservations, never polling or recovery.
    pub fn with_pmev_admission(mut self, enabled: bool) -> Self {
        self.pmev_admission = enabled;
        self
    }

    pub fn with_formal_compute(
        mut self,
        config: Option<&crate::formal_compute::FormalComputeConfig>,
        trusted: Option<&super::TrustedVerifierConfig>,
    ) -> Result<Self, String> {
        if let Some(cfg) = config {
            self.formal = Some(super::client::formal::FormalDispatch::new(
                &cfg.project_id,
                &cfg.center_id,
                &cfg.worker_id,
                &cfg.reviewer_member,
                trusted.ok_or("formal compute requires a configured verifier")?,
            )?);
        }
        Ok(self)
    }

    pub fn with_points(mut self, points: Option<Arc<crate::points::PointsRuntime>>) -> Self {
        self.points = points;
        self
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
    pub(super) async fn finish_settled_decomposition_reconcile(
        &self,
        settled: ExternalVerificationJobRecord,
        did_commit: bool,
        confirm_kept_quote: bool,
        quote_as_of: f64,
    ) -> ReconciledMcpJob {
        let mut kept_quote_checked = false;
        let mut confirmed_kept_quote = None;
        if confirm_kept_quote && did_commit && self.points.is_some() {
            let as_of = quote_as_of.max(settled.updated_at);
            kept_quote_checked = true;
            confirmed_kept_quote = self
                .confirm_settled_decomposition_kept_quote(&settled, as_of)
                .await
                .map(|quote| (quote, as_of));
        }
        ReconciledMcpJob {
            record: settled.to_public(),
            did_commit,
            kept_quote_checked,
            confirmed_kept_quote,
        }
    }

    async fn confirm_settled_decomposition_kept_quote(
        &self,
        settled: &ExternalVerificationJobRecord,
        as_of: f64,
    ) -> Option<Value> {
        let points = self.points.as_deref()?;
        let member_id = settled.authenticated_member.as_deref()?;
        let result_val = settled
            .result_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())?;
        if result_val.get("ok").and_then(Value::as_bool) != Some(true) {
            return None;
        }
        if crate::reward_quotes::is_replayed_decomposition_result(&result_val) {
            return None;
        }
        let kept = crate::reward_quotes::kept_claim_pointer(&result_val, "")
            .and_then(|ptr| result_val.pointer(ptr))?;
        let (task_id, node_id, lease_epoch) =
            crate::reward_quotes::extract_confirmed_lease_coords(kept, "LEASED", "lease_epoch")?;
        crate::reward_quotes::confirm_lease_quote(
            points,
            crate::reward_quotes::ConfirmedLeaseTarget {
                task_id: &task_id,
                node_id: &node_id,
                lease_epoch,
                member_id,
                as_of,
            },
        )
        .await
    }

    /// Protect worker inputs until normal reconciliation retires the job.
    /// A positive status may remove a plan, but GC cannot infer rejection
    /// from a missing status or from the age of a pending proof or refutation.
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

    async fn reconcile_mcp_record(
        &self,
        job: ExternalVerificationJobRecord,
        now: f64,
        confirm_kept_quote: bool,
    ) -> Result<ReconciledMcpJob, DomainError> {
        if !job.pending {
            return Ok(ReconciledMcpJob::unchanged(job.to_public()));
        }
        if pm_domain::is_replan_verification_job(&job.operation) {
            return self
                .reconcile_replan_job(job, now)
                .await
                .map(ReconciledMcpJob::unchanged);
        }
        // The sweeper, job reads and submission replays can all see a reservation
        // before enqueue returns. A status lookup here would race the enqueue.
        if job.verifier_request_id.starts_with("pending-") {
            let checked_now = self
                .repo
                .external_job_clock_now(now)
                .await
                .map_err(DataError::into_domain)?;
            let grace = if job.verifier_channel == "pmev" {
                PMEV_DISPATCH_TIMEOUT_SECS
            } else {
                DISPATCH_TIMEOUT_SECS
            };
            if checked_now - job.created_at <= grace {
                let _ = self.repo.rotate_external_job(&job.job_id, now).await;
                return Ok(ReconciledMcpJob::unchanged(job.to_public()));
            }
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
                .await
                .map(ReconciledMcpJob::unchanged);
        }
        self.reconcile_trusted_mcp_job(job, now, confirm_kept_quote)
            .await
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
        let jobs = if self.api.router_notifications() {
            self.repo.list_pending_routed_jobs().await
        } else {
            self.repo.list_pending_jobs_for_reconciliation(64).await
        };
        let Ok(jobs) = jobs else {
            tracing::warn!("failed to list pending external verification jobs");
            return 0;
        };
        if !self.api.router_notifications() && self.formal.is_some() {
            let (count, _) = tokio::join!(
                self.sweep_jobs(jobs, now, should_stop),
                self.sweep_followups(false, now, should_stop),
            );
            return count;
        }
        if !self.api.router_notifications() {
            return self.sweep_jobs(jobs, now, should_stop).await;
        }
        // Preserve a dedicated primary-proof lane. A stalled draft pool or
        // unresponsive notification endpoint must not block the first poll.
        let mut lanes = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
        for job in jobs {
            let lane = match (job.operation.as_str(), job.verifier_channel.as_str()) {
                ("submit_proof", "default") => 0,
                ("verify_draft", "default") => 1,
                (_, "pmev") => 2,
                _ => 3,
            };
            lanes[lane].push(job);
        }
        let [primary, drafts, pmev, other] = lanes;
        let (a, b, c, d, _, _) = tokio::join!(
            self.sweep_jobs(primary, now, should_stop),
            self.sweep_jobs(drafts, now, should_stop),
            self.sweep_jobs(pmev, now, should_stop),
            self.sweep_jobs(other, now, should_stop),
            self.sweep_followups(true, now, should_stop),
            self.sweep_followups(false, now, should_stop),
        );
        a + b + c + d
    }

    async fn sweep_jobs(
        &self,
        jobs: Vec<ExternalVerificationJobRecord>,
        now: f64,
        should_stop: &(dyn Fn() -> bool + Sync),
    ) -> usize {
        let sweep_started = std::time::Instant::now();
        let mut settled = 0;
        for job in jobs {
            if should_stop()
                || (self.api.router_notifications()
                    && sweep_started.elapsed() > Duration::from_secs(3))
            {
                break;
            }
            let job_id = job.job_id.clone();
            let prev_updated_at = job.updated_at;
            let iter_now = now + sweep_started.elapsed().as_secs_f64();
            match self.reconcile_mcp_record(job, iter_now, true).await {
                Ok(reconciled) if !reconciled.record.pending => settled += 1,
                Ok(_) => {}
                Err(err) => {
                    tracing::warn!(
                        job_id = %job_id,
                        error = %err,
                        "reconcile MCP verification job failed"
                    );
                    let touch_at =
                        (now + sweep_started.elapsed().as_secs_f64()).max(prev_updated_at + 1.0);
                    if let Err(touch_err) = self.repo.rotate_external_job(&job_id, touch_at).await {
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

#[cfg(test)]
mod delivery_runner_tests;
#[cfg(test)]
mod draft_lease_tests;
#[cfg(test)]
mod race_tests;
#[cfg(test)]
mod tests;
