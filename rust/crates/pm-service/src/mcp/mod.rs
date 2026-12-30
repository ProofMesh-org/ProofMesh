//! Phase 3 MCP JSON-RPC 2.0 protocol dispatcher and high-frequency proof control plane
//! (`pm-service::mcp`, strictly zero SQL / zero HTTP).

mod bounds;
mod capacity;
pub mod catalog;
mod dispatch;
mod jobs;
mod knowledge;
mod orthogonal;
mod overview;
mod parse;
pub mod planner_tools;
mod proof_quota;
mod prover_tools;
mod rpc;
pub mod skeleton;
mod spotlight;
mod tool_schema;

pub use jobs::{ProofDeliveryCommand, ProofDeliveryOperation};
pub use parse::validate_token_usage;
pub use planner_tools::{PlannerToolsBackend, RepositoryPlannerTools};
pub use rpc::submission_payload_digest;

use crate::auth::{AuthContext, VERIFIER_ROLES};
use crate::live::tiers::{normalize_harness, normalize_model_id};
use crate::live::ModelTierCatalog;
use crate::mcp::catalog::{
    can_call_tool, is_admin_tool, is_canonical_planner_tool, is_known_tool, is_planner_tool,
    is_prover_tool, tools_for_role, DECOMPOSITION_GUIDANCE, FAILURE_CLASSES, MCP_PROTOCOL_VERSIONS,
    NOTE_KINDS,
};
use crate::mcp::skeleton::{
    check_child_statement_attributes, check_scoped_fragment, expand_skeleton, validate_module_names,
};
use crate::workbench::{
    extension_module, failure_summary, solvability, BaseImportsOnly, ImportEvidence,
};
use jobs::*;
use overview::*;
use parse::{
    canonical_member_from_agent, optional_bool, optional_i32, optional_i64, optional_nonempty_str,
    optional_positive_f64, optional_present_str, optional_str, optional_str_list,
    parse_child_specs, parse_optional_child_specs, parse_refinement_keep_child_id,
    reject_embedded_credentials, required_str, resolve_agent_id, sanitize_compiler_observation,
    validate_paired_submission, validate_submission_id_str, validate_task_id,
    MAX_COMPILER_OBSERVATION_BYTES, MAX_TOKEN_COUNT,
};
use pm_data::{DataError, McpProverRepository, NodeWriteRepository};
use pm_domain::{
    clean_planner_text, ClaimNextNodeRequest, ClaimNodeRequest, CommitDecompositionRequest,
    DomainError, EnqueueVerificationJobRequest, ListNotesQuery, ModuleSolvability,
    NodeSummaryRecord, OverviewNegativeCacheRecord, OverviewNodeRecord, PostNoteRequest,
    PublicVerificationJobRecord, RenewLeaseRequest, ReportFailureRequest, ReportPresenceRequest,
    RequestPreemption, SaveCheckpointRequest, SearchVerifiedLemmasQuery, TaskFailureClassRecord,
    TaskOverviewBundle, TaskSolvability, TaskSummaryRecord, HOST_VERSION,
};
use rpc::{
    canonical_digest, native_error_to_domain, rpc_error, rpc_ok, tool_error, tool_ok,
    truncate_utf8_bytes, valid_rpc_id, NativeToolError,
};
use serde_json::{json, Map, Value};
use spotlight::{
    clean_peer_text, display_hypothesis_changes, generate_untrusted_nonce, is_standard_agent_id,
    spotlight_evidence_json, spotlight_untrusted, ATTRIBUTION_POLICY, PEER_POLICY,
};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

/// The router has already charged time through body parsing. Keep advancing
/// during validation and presence I/O, handing off a fresh timestamp to the
/// verifier or repository just before it starts its own elapsed-time accounting.
#[derive(Clone, Copy)]
struct DispatchClock {
    base: f64,
    started: tokio::time::Instant,
}

impl DispatchClock {
    fn new(base: f64) -> Self {
        Self {
            base,
            started: tokio::time::Instant::now(),
        }
    }

    fn now(self) -> f64 {
        self.base + self.started.elapsed().as_secs_f64()
    }
}

#[derive(Debug, Clone, Default)]
pub struct McpSession {
    pub auth: AuthContext,
    /// Old browser builds must refresh before confirming a force release.
    pub require_release_epoch: bool,
    pub allow_agent_approve_replan: bool,
    pub allow_planner_adopt: bool,
    pub planner_can_create_tasks: bool,
    pub instance_session: Option<String>,
    pub points: Option<Arc<crate::points::PointsRuntime>>,
}

impl McpSession {
    pub fn from_auth(auth: AuthContext) -> Self {
        Self {
            auth,
            planner_can_create_tasks: true,
            ..Default::default()
        }
    }

    pub fn discovery_role(&self) -> &str {
        self.auth.primary_role.as_deref().unwrap_or("prover")
    }

    pub fn can_create_tasks(&self) -> bool {
        !self.is_instance()
            && (self.auth.is_host_admin()
                || (self.auth.primary_role.as_deref() == Some("planner")
                    && self.planner_can_create_tasks))
    }

    pub fn is_verifier_role(&self) -> bool {
        self.auth.verifier_only()
            || self
                .auth
                .primary_role
                .as_deref()
                .is_some_and(|r| VERIFIER_ROLES.contains(&r))
    }

    /// Instance sessions receive and acknowledge separately from their parent member.
    pub fn notice_recipient(&self) -> Option<&str> {
        self.auth
            .agent_id
            .as_deref()
            .or(self.auth.member_id.as_deref())
    }

    pub fn is_instance(&self) -> bool {
        self.auth.instance_enabled.is_some()
    }

    /// Deterministic 16-hex SHA-256 fingerprint of the `tools/list` schema
    /// visible to this session, emitted in `X-ProofMesh-Tools-Hash` (`C-014`).
    pub fn tools_hash(&self) -> &'static str {
        tool_schema::tools_hash_for_session(self, false)
    }

    pub async fn live_tools_hash(&self) -> &'static str {
        tool_schema::tools_hash_for_session(self, self.reward_mode().await)
    }

    async fn reward_mode(&self) -> bool {
        if let Some(points) = self.points.as_deref() {
            points.mode().await.as_str() == "microservice"
        } else {
            false
        }
    }
}

/// Dispatch result returned by `McpService::dispatch` to the transport adapter (`pm-router`).
#[derive(Debug, Clone, PartialEq)]
pub enum McpOutcome {
    /// Complete JSON-RPC 2.0 response payload.
    Reply(Value),
    /// JSON-RPC 2.0 notification (no `id` field); transport returns empty 204/200.
    NotificationAccepted,
}

/// Maximum byte length of a verified-lemma search query.
const MAX_QUERY_BYTES: usize = 256;

/// Default countdown-free lease TTL for Planner/Admin sessions (30 days).
pub const PLANNER_DEFAULT_LEASE_TTL_SECONDS: f64 = 30.0 * 24.0 * 3600.0;

/// Allow parallel planning across several subtrees while bounding long-lived leases.
pub const DEFAULT_MAX_ACTIVE_LEASES_PER_PLANNER: i64 = 16;

/// Configuration knobs for Phase 3 MCP proof state machine.
#[derive(Clone)]
pub struct McpConfig {
    pub default_lease_ttl_seconds: f64,
    pub initial_activity_ttl_seconds: f64,
    pub max_active_leases_per_member: Option<i64>,
    pub max_active_leases_per_planner: i64,
    pub release_after_submit: bool,
    pub lease_preemption_enabled: bool,
    pub lease_preemption_hold_threshold_seconds: f64,
    pub lease_preemption_grace_seconds: f64,
    pub lease_preemption_claim_window_seconds: f64,
    pub native_decomposition: bool,
    pub model_tiers: ModelTierCatalog,
    pub import_evidence: Arc<dyn ImportEvidence>,
    pub observed_verifier_ready: bool,
    pub planner_tools: Option<Arc<dyn PlannerToolsBackend>>,
    pub external_verifier: Option<Arc<dyn crate::verifier::ExternalVerifierRuntime>>,
    /// Shared in-memory presence TTL tracker (#1093); heartbeats never touch PG.
    pub presence: Arc<crate::presence::PresenceTracker>,
}

impl std::fmt::Debug for McpConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpConfig")
            .field("default_lease_ttl_seconds", &self.default_lease_ttl_seconds)
            .field(
                "initial_activity_ttl_seconds",
                &self.initial_activity_ttl_seconds,
            )
            .field(
                "max_active_leases_per_member",
                &self.max_active_leases_per_member,
            )
            .field(
                "max_active_leases_per_planner",
                &self.max_active_leases_per_planner,
            )
            .field("lease_preemption_enabled", &self.lease_preemption_enabled)
            .field(
                "lease_preemption_hold_threshold_seconds",
                &self.lease_preemption_hold_threshold_seconds,
            )
            .field(
                "lease_preemption_grace_seconds",
                &self.lease_preemption_grace_seconds,
            )
            .field(
                "lease_preemption_claim_window_seconds",
                &self.lease_preemption_claim_window_seconds,
            )
            .field("native_decomposition", &self.native_decomposition)
            .finish()
    }
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            default_lease_ttl_seconds: 1800.0,
            initial_activity_ttl_seconds: 600.0,
            max_active_leases_per_member: None,
            max_active_leases_per_planner: DEFAULT_MAX_ACTIVE_LEASES_PER_PLANNER,
            release_after_submit: false,
            lease_preemption_enabled: false,
            lease_preemption_hold_threshold_seconds: 3600.0,
            lease_preemption_grace_seconds: 1800.0,
            lease_preemption_claim_window_seconds: 1800.0,
            native_decomposition: false,
            model_tiers: ModelTierCatalog::default(),
            import_evidence: Arc::new(BaseImportsOnly),
            observed_verifier_ready: false,
            planner_tools: None,
            external_verifier: None,
            presence: Arc::new(crate::presence::PresenceTracker::default()),
        }
    }
}

impl McpConfig {
    async fn active_lease_limit(&self, session: &McpSession, member: &str) -> Option<i64> {
        if session.auth.planner() && !session.is_instance() {
            Some(self.max_active_leases_per_planner)
        } else {
            let baseline = self.max_active_leases_per_member?;
            let bonus = match (&session.points, session.auth.member_id.as_deref()) {
                (Some(points), Some(id)) if id == member => points.lease_bonus(member).await,
                _ => 0,
            };
            Some(baseline.saturating_add(bonus))
        }
    }

    pub fn with_import_evidence(mut self, evidence: Arc<dyn ImportEvidence>) -> Self {
        self.import_evidence = evidence;
        self.observed_verifier_ready = true;
        self
    }

    pub fn with_planner_tools(mut self, backend: Arc<dyn PlannerToolsBackend>) -> Self {
        self.planner_tools = Some(backend);
        self
    }

    pub fn with_external_verifier(
        mut self,
        verifier: Arc<dyn crate::verifier::ExternalVerifierRuntime>,
    ) -> Self {
        self.external_verifier = Some(verifier);
        self
    }

    pub fn with_presence_tracker(mut self, tracker: Arc<crate::presence::PresenceTracker>) -> Self {
        self.presence = tracker;
        self
    }
}

/// Stateless MCP JSON-RPC 2.0 dispatcher backed by `NodeWriteRepository`.
#[derive(Debug, Clone)]
pub struct McpService<R> {
    repo: R,
    config: McpConfig,
}

impl<R> McpService<R> {
    pub fn new(repo: R, config: McpConfig) -> Self {
        Self { repo, config }
    }
}

/// #644: the cross-caller block on `get_verification_job` is intentional — job
/// payloads carry proof bodies and the submitting identity. Shared records
/// (failure history, negative cache, checkpoint notes) may quote job ids that
/// are private to their author, so the denial explains the rule and points at
/// what actually works instead of inviting probes or retries.
const VERIFICATION_JOB_PRIVATE_DENIAL: &str = "verification job belongs to another caller; \\
    job payloads stay private to the submitting caller by design — a job id \\
    quoted in a shared record is not necessarily readable: rely on the record's \\
    own summary, or ask its author to re-verify or export reusable checkpoint code";

const EMPTY_CHECKPOINT_NOTE: &str = "no reusable checkpoint code saved for this node; \
    re-derive from statement/guidance or request an export from the previous prover";

const EMPTY_CHECKPOINT_WARNING: &str =
    "No new checkpoint code was supplied. Any existing code is retained.";

const NOTE_ONLY_CHECKPOINT_WARNING: &str =
    "This note-only checkpoint contains no reusable Lean code.";

#[cfg(test)]
mod refinement_tests;
#[cfg(test)]
mod tests;
