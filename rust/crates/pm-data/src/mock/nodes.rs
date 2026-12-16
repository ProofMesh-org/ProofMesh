//! In-memory `MockNodeWriteRepo` implementing Phase 3 `NodeWriteRepository`
//! for zero-DB unit testing in `pm-service::mcp` and `pm-service::proof`.

use crate::repo::{
    is_awaiting_worker, is_caller_authorized_for_job, is_implicit_recoverable,
    is_resumable_failed_job, merge_settled_worker_verdict, NodeBudgetSnapshot, WorkerJobVerdict,
};
use crate::{DataError, McpProverRepository, McpReadRepository, NodeWriteRepository};
use async_trait::async_trait;
use pm_domain::*;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

const PAUSED_TAG: &str = "goldbach:catalogue-paused";

#[derive(Debug, Clone)]
pub struct MockProofTask {
    pub task_id: String,
    pub module_name: String,
    pub status: String,
    pub backend: String,
    pub owner_planner: Option<String>,
    pub co_planners: Vec<String>,
    pub dispatch_enabled: bool,
    pub priority: i32,
    pub merge_version: i32,
    pub tags: Vec<String>,
    pub frozen_statement: String,
    pub imports: Vec<String>,
    pub allowed_imports: Vec<String>,
    pub trusted_module_versions: String,
    pub shared_prelude: String,
    pub overlay_pins: String,
    pub merged_source: Option<String>,
    pub merge_error: Option<String>,
}

#[async_trait]
impl McpProverRepository for MockNodeWriteRepo {}

impl Default for MockProofTask {
    fn default() -> Self {
        Self {
            task_id: String::new(),
            module_name: String::new(),
            status: "ACTIVE".into(),
            backend: "lean".into(),
            owner_planner: None,
            co_planners: Vec::new(),
            dispatch_enabled: true,
            priority: 10,
            merge_version: 0,
            tags: Vec::new(),
            frozen_statement: "True".into(),
            imports: Vec::new(),
            allowed_imports: Vec::new(),
            trusted_module_versions: "{}".into(),
            shared_prelude: String::new(),
            overlay_pins: "{}".into(),
            merged_source: None,
            merge_error: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct MockProofNode {
    pub node_id: String,
    pub task_id: String,
    pub parent_node_id: Option<String>,
    pub statement: String,
    pub imports: Vec<String>,
    pub depends_on: Vec<String>,
    pub status: String,
    pub dispatch_paused: bool,
    pub version: i32,
    pub lease_epoch: i32,
    pub claimed_by: Option<String>,
    pub lease_expires_at: Option<f64>,
    pub initial_activity_deadline_at: Option<f64>,
    pub session_deadline_at: Option<f64>,
    pub max_verify_attempts: Option<i32>,
    pub verify_attempts_used: i32,
    pub draft_checkpoint: Option<String>,
    pub planner_guidance: String,
    pub difficulty: String,
    pub min_tier: Option<String>,
    pub preferred_tier: Option<String>,
    pub seq: i64,
    pub hypothesis_changes: Option<String>,
    pub has_assembly_body: Option<bool>,
    pub has_glue: Option<bool>,
    pub contributor: Option<String>,
    pub verified_body: Option<String>,
}

impl Default for MockProofNode {
    fn default() -> Self {
        Self {
            node_id: String::new(),
            task_id: String::new(),
            parent_node_id: None,
            statement: "True".into(),
            imports: Vec::new(),
            depends_on: Vec::new(),
            status: "OPEN".into(),
            dispatch_paused: false,
            version: 1,
            lease_epoch: 0,
            claimed_by: None,
            lease_expires_at: None,
            initial_activity_deadline_at: None,
            session_deadline_at: None,
            max_verify_attempts: None,
            verify_attempts_used: 0,
            draft_checkpoint: None,
            planner_guidance: String::new(),
            difficulty: "normal".into(),
            min_tier: None,
            preferred_tier: None,
            seq: 0,
            hypothesis_changes: None,
            has_assembly_body: None,
            has_glue: None,
            contributor: None,
            verified_body: None,
        }
    }
}

/// In-memory settled worker verification job row mirroring `verification_jobs`.
#[derive(Debug, Clone, Default)]
pub struct MockWorkerJob {
    pub operation: String,
    pub member_id: String,
    pub agent_id: String,
    pub node_id: String,
    pub lease_epoch: i32,
    pub submission_id: String,
    pub request_digest: String,
    pub status: String,
    pub execution_class: Option<String>,
    pub result_json: String,
}

#[derive(Debug, Default)]
pub struct MockNodeWriteState {
    pub tasks: BTreeMap<String, MockProofTask>,
    pub nodes: BTreeMap<String, MockProofNode>,
    pub shared_edges: BTreeSet<(String, String, String)>,
    pub owner_batches: Vec<usize>,
    pub public_jobs: BTreeMap<String, (String, PublicVerificationJobRecord)>,
    /// Auxiliary metadata per `job_id`: `(member_id, agent_id, request_json, seq)`.
    pub public_job_meta: BTreeMap<String, (String, String, Option<String>, u64)>,
    pub worker_jobs: Vec<MockWorkerJob>,
    pub prover_instances: BTreeMap<String, bool>,
    pub schedule: SchedulePolicyRecord,
    pub receipts: BTreeMap<SubmissionReceiptKey, (String, String)>,
    pub decompositions: Vec<CommitDecompositionRequest>,
    pub notes: Vec<TaskNoteRecord>,
    pub presence: BTreeMap<String, ReportPresenceRequest>,
    pub failures: Vec<(i64, ReportFailureRequest)>,
    pub failure_aggregates: Vec<(String, OverviewFailureAggregateRecord)>,
    pub pending_proposals: Vec<OverviewProposalRecord>,
    pub negative_cache_entries: Vec<OverviewNegativeCacheRecord>,
    pub exploration_settings: BTreeMap<String, OverviewExplorationSettings>,
    pub next_note_id: i64,
    pub next_failure_id: i64,
    pub next_job_seq: u64,
    pub fault: Option<DataError>,
}

#[derive(Clone, Default)]
pub struct MockNodeWriteRepo {
    state: Arc<Mutex<MockNodeWriteState>>,
}

impl MockNodeWriteRepo {
    pub fn new() -> Self {
        let repo = Self::default();
        repo.seed(|s| {
            s.schedule.mode = "normal".into();
        });
        repo
    }

    pub fn seed(&self, f: impl FnOnce(&mut MockNodeWriteState)) {
        let mut guard = self.state.lock().expect("mock node write lock poisoned");
        f(&mut guard);
    }

    pub fn fail_next(&self, err: DataError) {
        self.seed(|s| s.fault = Some(err));
    }

    pub fn recorded_failures(&self) -> Vec<(i64, ReportFailureRequest)> {
        let guard = self.state.lock().expect("mock node write lock poisoned");
        guard.failures.clone()
    }

    pub fn recorded_decompositions(&self) -> Vec<CommitDecompositionRequest> {
        let guard = self.state.lock().expect("mock node write lock poisoned");
        guard.decompositions.clone()
    }

    fn with_state<T>(
        &self,
        f: impl FnOnce(&mut MockNodeWriteState) -> Result<T, DataError>,
    ) -> Result<T, DataError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| DataError::Unavailable("mock node write lock poisoned".into()))?;
        if let Some(err) = guard.fault.take() {
            return Err(err);
        }
        f(&mut guard)
    }

    fn schedule_permits(state: &MockNodeWriteState, task_id: &str) -> bool {
        state.schedule.mode.is_empty()
            || state.schedule.mode == "normal"
            || (state.schedule.mode == "focus"
                && state.schedule.task_id.as_deref() == Some(task_id))
    }

    fn has_active_child(state: &MockNodeWriteState, node_id: &str) -> bool {
        state
            .nodes
            .values()
            .any(|n| n.parent_node_id.as_deref() == Some(node_id) && n.status != "PRUNED")
            || state.shared_edges.iter().any(|(task, parent, child)| {
                parent == node_id
                    && state
                        .nodes
                        .get(child)
                        .is_some_and(|n| &n.task_id == task && n.status != "PRUNED")
            })
    }

    fn deps_satisfied(state: &MockNodeWriteState, deps: &[String]) -> bool {
        deps.iter().all(|dep_id| {
            state
                .nodes
                .get(dep_id)
                .is_some_and(|d| matches!(d.status.as_str(), "VERIFIED" | "DECOMPOSED"))
        })
    }

    fn node_budget_snapshot(n: &MockProofNode) -> NodeBudgetSnapshot {
        NodeBudgetSnapshot {
            status: n.status.clone(),
            claimed_by: n.claimed_by.clone(),
            lease_epoch: n.lease_epoch,
            lease_expires_at: n.lease_expires_at,
            session_deadline_at: n.session_deadline_at,
            verify_attempts_used: n.verify_attempts_used,
            max_verify_attempts: n.max_verify_attempts,
        }
    }

    fn sync_mock_terminal(state: &mut MockNodeWriteState, job_id: &str, now: f64) {
        let Some((digest, rec)) = state.public_jobs.get(job_id).cloned() else {
            return;
        };
        if !is_awaiting_worker(&rec.status, rec.result_json.as_deref()) {
            return;
        }
        let Some(parked_raw) = rec.result_json.as_deref() else {
            return;
        };
        let (member_id, agent_id) = state
            .public_job_meta
            .get(job_id)
            .map(|(m, a, _, _)| (m.clone(), a.clone()))
            .unwrap_or_default();
        let Some(worker) = state
            .worker_jobs
            .iter()
            .rev()
            .find(|w| {
                w.operation == rec.operation
                    && w.member_id == member_id
                    && w.agent_id == agent_id
                    && w.node_id == rec.node_id
                    && w.lease_epoch == rec.lease_epoch
                    && w.submission_id == rec.submission_id
                    && w.request_digest == digest
                    && matches!(w.status.as_str(), "DONE" | "FAILED" | "EXPIRED")
                    && !w.result_json.is_empty()
            })
            .map(|w| WorkerJobVerdict {
                status: w.status.clone(),
                execution_class: w.execution_class.clone(),
                result_json: w.result_json.clone(),
            })
        else {
            return;
        };
        let node_snap = state
            .nodes
            .get(&rec.node_id)
            .map(Self::node_budget_snapshot);
        if let Some((updated_json, _)) = merge_settled_worker_verdict(
            parked_raw,
            &worker,
            &agent_id,
            rec.lease_epoch,
            node_snap.as_ref(),
            now,
        ) {
            if let Some((_, entry)) = state.public_jobs.get_mut(job_id) {
                if entry.status == "FAILED" && entry.result_json.as_deref() == Some(parked_raw) {
                    entry.result_json = Some(updated_json);
                    entry.pending = false;
                }
            }
        }
    }

    fn to_claimed(n: &MockProofNode) -> ClaimedNodeLease {
        ClaimedNodeLease {
            node_id: n.node_id.clone(),
            task_id: n.task_id.clone(),
            version: n.version,
            lease_epoch: n.lease_epoch,
            status: n.status.clone(),
            claimed_by: n.claimed_by.clone().unwrap_or_default(),
            lease_expires_at: n.lease_expires_at.unwrap_or(0.0),
            initial_activity_deadline_at: n.initial_activity_deadline_at,
            statement: n.statement.clone(),
            imports: n.imports.clone(),
            depends_on: n.depends_on.clone(),
            draft_checkpoint: n.draft_checkpoint.clone(),
            planner_guidance: n.planner_guidance.clone(),
            difficulty: n.difficulty.clone(),
            min_tier: n.min_tier.clone(),
            preferred_tier: n.preferred_tier.clone(),
        }
    }
}

#[async_trait]
impl NodeWriteRepository for MockNodeWriteRepo {
    async fn claim_node(&self, req: &ClaimNodeRequest) -> Result<ClaimedNodeLease, DataError> {
        self.with_state(|state| {
            let node = state
                .nodes
                .get(&req.node_id)
                .cloned()
                .ok_or_else(|| DataError::NotFound(format!("node {}", req.node_id)))?;
            let task = state
                .tasks
                .get(&node.task_id)
                .cloned()
                .ok_or_else(|| DataError::NotFound(format!("task {}", node.task_id)))?;

            if !req.planner_override && !Self::schedule_permits(state, &task.task_id) {
                return Err(DataError::Conflict(
                    "dispatch restricted by schedule".into(),
                ));
            }
            if task.status != "ACTIVE"
                || (!req.planner_override
                    && (!task.dispatch_enabled || task.tags.iter().any(|t| t == PAUSED_TAG)))
            {
                return Err(DataError::Conflict("task dispatch disabled".into()));
            }
            if !req.planner_override && node.dispatch_paused {
                return Err(DataError::Conflict("node dispatch paused".into()));
            }
            if !req.permits_minimum(node.min_tier.as_deref()) {
                return Err(DataError::Conflict(
                    "model does not meet node minimum tier".into(),
                ));
            }
            let expired =
                node.status == "LEASED" && node.lease_expires_at.is_some_and(|e| e <= req.now);
            let active_takeover =
                req.force_takeover && req.planner_override && node.status == "LEASED" && !expired;
            if node.status != "OPEN" && !expired && !active_takeover {
                return Err(DataError::Conflict("node already leased or closed".into()));
            }
            if Self::has_active_child(state, &node.node_id)
                || !Self::deps_satisfied(state, &node.depends_on)
            {
                return Err(DataError::Conflict("node not ready for claim".into()));
            }
            if !req.planner_override {
                if let Some(limit) = req.max_active_leases_per_member {
                    let prefix = format!("{}:", req.member_key);
                    let active_count = state
                        .nodes
                        .values()
                        .filter(|n| {
                            n.status == "LEASED"
                                && n.lease_expires_at.is_some_and(|e| e > req.now)
                                && n.claimed_by
                                    .as_deref()
                                    .is_some_and(|c| c == req.member_key || c.starts_with(&prefix))
                        })
                        .count() as i64;
                    if active_count >= limit {
                        return Err(DataError::Conflict(
                            "LEASE_LIMIT_REACHED: active lease limit reached for member".into(),
                        ));
                    }
                }
            }

            let entry = state.nodes.get_mut(&req.node_id).unwrap();
            let expiry = req.now + req.lease_ttl_seconds;
            let init_dl = if req.planner_override {
                expiry
            } else {
                (req.now + req.initial_activity_ttl_seconds).min(expiry)
            };
            if expired || active_takeover {
                // `LEASED -> LEASED` never fires `clear_participant_budget`: the new
                // participant must not inherit the previous round's budget.
                entry.session_deadline_at = None;
                entry.max_verify_attempts = None;
                entry.verify_attempts_used = 0;
            }
            entry.status = "LEASED".into();
            entry.claimed_by = Some(req.agent_id.clone());
            entry.lease_expires_at = Some(expiry);
            entry.initial_activity_deadline_at = Some(init_dl);
            entry.lease_epoch += 1;
            Ok(Self::to_claimed(entry))
        })
    }

    async fn claim_next_node(
        &self,
        req: &ClaimNextNodeRequest,
    ) -> Result<Option<ClaimedNodeLease>, DataError> {
        self.with_state(|state| {
            if state.schedule.mode == "pause" {
                return Ok(None);
            }
            if let Some(limit) = req.max_active_leases_per_member {
                let prefix = format!("{}:", req.member_key);
                let active_count = state
                    .nodes
                    .values()
                    .filter(|n| {
                        n.status == "LEASED"
                            && n.lease_expires_at.is_some_and(|e| e > req.now)
                            && n.claimed_by
                                .as_deref()
                                .is_some_and(|c| c == req.member_key || c.starts_with(&prefix))
                    })
                    .count() as i64;
                if active_count >= limit {
                    return Err(DataError::Conflict(
                        "LEASE_LIMIT_REACHED: active lease limit reached for member".into(),
                    ));
                }
            }
            let mut candidates: Vec<(i32, i64, String)> = Vec::new();
            for node in state.nodes.values() {
                if req
                    .task_ids
                    .as_ref()
                    .is_some_and(|ids| !ids.contains(&node.task_id))
                {
                    continue;
                }
                if !Self::schedule_permits(state, &node.task_id) {
                    continue;
                }
                let Some(task) = state.tasks.get(&node.task_id) else {
                    continue;
                };
                if task.status != "ACTIVE"
                    || !task.dispatch_enabled
                    || task.tags.iter().any(|t| t == PAUSED_TAG)
                {
                    continue;
                }
                if node.status != "OPEN" || node.dispatch_paused {
                    continue;
                }
                if !req.allowed_tiers.is_empty() {
                    if let Some(ref min_t) = node.min_tier {
                        if !req.allowed_tiers.iter().any(|t| t == min_t) {
                            continue;
                        }
                    }
                }
                if Self::has_active_child(state, &node.node_id)
                    || !Self::deps_satisfied(state, &node.depends_on)
                {
                    continue;
                }
                candidates.push((task.priority, node.seq, node.node_id.clone()));
            }
            candidates.sort_by(|a, b| {
                b.0.cmp(&a.0)
                    .then_with(|| a.1.cmp(&b.1))
                    .then_with(|| a.2.cmp(&b.2))
            });
            let Some((_, _, chosen_id)) = candidates.first().cloned() else {
                return Ok(None);
            };
            let entry = state.nodes.get_mut(&chosen_id).unwrap();
            let expiry = req.now + req.lease_ttl_seconds;
            let init_dl = (req.now + req.initial_activity_ttl_seconds).min(expiry);
            entry.status = "LEASED".into();
            entry.claimed_by = Some(req.agent_id.clone());
            entry.lease_expires_at = Some(expiry);
            entry.initial_activity_deadline_at = Some(init_dl);
            entry.lease_epoch += 1;
            Ok(Some(Self::to_claimed(entry)))
        })
    }

    async fn renew_lease(&self, req: &RenewLeaseRequest) -> Result<LeaseStatusRecord, DataError> {
        self.with_state(|state| {
            let entry = state
                .nodes
                .get_mut(&req.node_id)
                .ok_or_else(|| DataError::NotFound(format!("node {}", req.node_id)))?;
            if entry.status != "LEASED"
                || entry.claimed_by.as_deref() != Some(req.agent_id.as_str())
                || !entry.lease_expires_at.is_some_and(|e| e > req.now)
                || req.lease_epoch.is_some_and(|e| e != entry.lease_epoch)
            {
                return Err(DataError::Conflict("stale or expired node lease".into()));
            }
            let mut next = req.now + req.lease_ttl_seconds;
            if !req.planner_override {
                if let Some(init_dl) = entry.initial_activity_deadline_at {
                    next = next.min(init_dl);
                }
            }
            entry.lease_expires_at = Some(next);
            Ok(LeaseStatusRecord {
                node_id: entry.node_id.clone(),
                task_id: entry.task_id.clone(),
                status: entry.status.clone(),
                version: entry.version,
                lease_epoch: entry.lease_epoch,
                claimed_by: entry.claimed_by.clone(),
                lease_expires_at: entry.lease_expires_at,
                remaining_seconds: (next - req.now).max(0.0),
                initial_activity_deadline_at: entry.initial_activity_deadline_at,
                latest_submission_state: None,
                latest_submission_error: None,
            })
        })
    }

    async fn get_lease_status(
        &self,
        node_id: &str,
        _agent_id: Option<&str>,
        now: f64,
    ) -> Result<Option<LeaseStatusRecord>, DataError> {
        self.with_state(|state| {
            Ok(state.nodes.get(node_id).map(|n| {
                let live = n.status == "LEASED" && n.lease_expires_at.is_some_and(|e| e > now);
                LeaseStatusRecord {
                    node_id: n.node_id.clone(),
                    task_id: n.task_id.clone(),
                    status: if n.status == "LEASED" && !live {
                        "OPEN".into()
                    } else {
                        n.status.clone()
                    },
                    version: n.version,
                    lease_epoch: n.lease_epoch,
                    claimed_by: if live { n.claimed_by.clone() } else { None },
                    lease_expires_at: if live { n.lease_expires_at } else { None },
                    remaining_seconds: if live {
                        (n.lease_expires_at.unwrap_or(now) - now).max(0.0)
                    } else {
                        0.0
                    },
                    initial_activity_deadline_at: if live {
                        n.initial_activity_deadline_at
                    } else {
                        None
                    },
                    latest_submission_state: None,
                    latest_submission_error: None,
                }
            }))
        })
    }

    async fn list_open_nodes(
        &self,
        task_id: &str,
        now: f64,
    ) -> Result<Vec<OpenNodeItem>, DataError> {
        self.with_state(|state| {
            let mut items: Vec<_> = state
                .nodes
                .values()
                .filter(|n| {
                    n.task_id == task_id
                        && !n.dispatch_paused
                        && (n.status == "OPEN"
                            || (n.status == "LEASED"
                                && n.lease_expires_at.is_some_and(|e| e <= now)))
                        && !Self::has_active_child(state, &n.node_id)
                })
                .map(|n| {
                    (
                        n.seq,
                        OpenNodeItem {
                            node_id: n.node_id.clone(),
                            task_id: n.task_id.clone(),
                            version: n.version,
                            statement: n.statement.clone(),
                            difficulty: n.difficulty.clone(),
                            min_tier: n.min_tier.clone(),
                            preferred_tier: n.preferred_tier.clone(),
                            depends_on: n.depends_on.clone(),
                            planner_guidance: n.planner_guidance.clone(),
                        },
                    )
                })
                .collect();
            items.sort_by_key(|(seq, _)| *seq);
            Ok(items.into_iter().map(|(_, item)| item).collect())
        })
    }

    async fn list_active_leases(
        &self,
        member_key: &str,
        now: f64,
    ) -> Result<Vec<MemberLeaseItem>, DataError> {
        self.with_state(|state| {
            let prefix = format!("{member_key}:");
            let mut out: Vec<_> = state
                .nodes
                .values()
                .filter(|n| {
                    n.status == "LEASED"
                        && n.lease_expires_at.is_some_and(|e| e > now)
                        && n.claimed_by
                            .as_deref()
                            .is_some_and(|c| c == member_key || c.starts_with(&prefix))
                })
                .map(|n| {
                    let exp = n.lease_expires_at.unwrap_or(now);
                    MemberLeaseItem {
                        node_id: n.node_id.clone(),
                        task_id: n.task_id.clone(),
                        lease_epoch: n.lease_epoch,
                        claimed_by: n.claimed_by.clone().unwrap_or_default(),
                        lease_expires_at: exp,
                        remaining_seconds: (exp - now).max(0.0),
                    }
                })
                .collect();
            out.sort_by(|a, b| {
                a.lease_expires_at
                    .total_cmp(&b.lease_expires_at)
                    .then_with(|| a.node_id.cmp(&b.node_id))
            });
            Ok(out)
        })
    }

    async fn save_checkpoint(
        &self,
        req: &SaveCheckpointRequest,
    ) -> Result<SaveCheckpointOutcome, DataError> {
        self.with_state(|state| {
            let current_epoch = state
                .nodes
                .get(&req.node_id)
                .ok_or_else(|| DataError::NotFound(format!("node {}", req.node_id)))?
                .lease_epoch;
            if let (Some(sub_id), Some(digest)) = (&req.submission_id, &req.request_digest) {
                let key = SubmissionReceiptKey {
                    operation: "save_checkpoint".into(),
                    member_id: req.member_key.clone(),
                    agent_id: req.agent_id.clone(),
                    node_id: req.node_id.clone(),
                    lease_epoch: req.lease_epoch.unwrap_or(current_epoch),
                    submission_id: sub_id.clone(),
                };
                if let Some((stored_digest, cached)) = state.receipts.get(&key) {
                    if stored_digest != digest {
                        return Err(DataError::Conflict("submission_id digest mismatch".into()));
                    }
                    let mut out: SaveCheckpointOutcome = serde_json::from_str(cached)
                        .map_err(|e| DataError::Decode(e.to_string()))?;
                    out.replayed = true;
                    return Ok(out);
                }
            }

            let entry = state.nodes.get_mut(&req.node_id).unwrap();
            if entry.status != "LEASED"
                || entry.claimed_by.as_deref() != Some(req.agent_id.as_str())
                || !entry.lease_expires_at.is_some_and(|e| e > req.now)
                || req.lease_epoch.is_some_and(|e| e != entry.lease_epoch)
                || req.expected_version.is_some_and(|v| v != entry.version)
            {
                return Err(DataError::Conflict("stale or mismatched lease".into()));
            }
            if !req.checkpoint_code.trim().is_empty() {
                entry.draft_checkpoint = Some(req.checkpoint_code.clone());
                entry.initial_activity_deadline_at = None;
            }
            if req.release {
                entry.status = "OPEN".into();
                entry.claimed_by = None;
                entry.lease_expires_at = None;
                entry.initial_activity_deadline_at = None;
            }
            let out = SaveCheckpointOutcome {
                node_id: entry.node_id.clone(),
                lease_epoch: entry.lease_epoch,
                version: entry.version,
                status: entry.status.clone(),
                released: req.release,
                replayed: false,
                saved_at: req.now,
            };
            if let (Some(sub_id), Some(digest)) = (&req.submission_id, &req.request_digest) {
                let key = SubmissionReceiptKey {
                    operation: "save_checkpoint".into(),
                    member_id: req.member_key.clone(),
                    agent_id: req.agent_id.clone(),
                    node_id: req.node_id.clone(),
                    lease_epoch: out.lease_epoch,
                    submission_id: sub_id.clone(),
                };
                let encoded =
                    serde_json::to_string(&out).map_err(|e| DataError::Decode(e.to_string()))?;
                state.receipts.insert(key, (digest.clone(), encoded));
            }
            Ok(out)
        })
    }

    async fn report_failure(
        &self,
        req: &ReportFailureRequest,
    ) -> Result<ReportFailureOutcome, DataError> {
        self.with_state(|state| {
            let current_epoch = state
                .nodes
                .get(&req.node_id)
                .ok_or_else(|| DataError::NotFound(format!("node {}", req.node_id)))?
                .lease_epoch;
            if let (Some(sub_id), Some(digest)) = (&req.submission_id, &req.request_digest) {
                let key = SubmissionReceiptKey {
                    operation: "report_failure".into(),
                    member_id: req.member_key.clone(),
                    agent_id: req.agent_id.clone(),
                    node_id: req.node_id.clone(),
                    lease_epoch: req.lease_epoch.unwrap_or(current_epoch),
                    submission_id: sub_id.clone(),
                };
                if let Some((stored_digest, cached)) = state.receipts.get(&key) {
                    if stored_digest != digest {
                        return Err(DataError::Conflict("submission_id digest mismatch".into()));
                    }
                    let mut out: ReportFailureOutcome = serde_json::from_str(cached)
                        .map_err(|e| DataError::Decode(e.to_string()))?;
                    out.replayed = true;
                    return Ok(out);
                }
            }

            let entry = state.nodes.get_mut(&req.node_id).unwrap();
            if entry.status != "LEASED"
                || entry.claimed_by.as_deref() != Some(req.agent_id.as_str())
                || !entry.lease_expires_at.is_some_and(|e| e > req.now)
                || req.lease_epoch.is_some_and(|e| e != entry.lease_epoch)
                || req.expected_version.is_some_and(|v| v != entry.version)
            {
                return Err(DataError::Conflict("stale or mismatched lease".into()));
            }
            if req.release {
                entry.status = "OPEN".into();
                entry.claimed_by = None;
                entry.lease_expires_at = None;
                entry.initial_activity_deadline_at = None;
            }
            let version = entry.version;
            let epoch = entry.lease_epoch;
            let status = entry.status.clone();
            state.next_failure_id += 1;
            let fid = state.next_failure_id;
            // Pin the actual source version even when the caller omitted its CAS check.
            state.failures.push((
                fid,
                ReportFailureRequest {
                    expected_version: Some(version),
                    ..req.clone()
                },
            ));
            state
                .negative_cache_entries
                .push(OverviewNegativeCacheRecord {
                    id: fid,
                    node_id: req.node_id.clone(),
                    version,
                    failure_class: req.failure_class.clone(),
                    strategy_fingerprint: req.strategy_fingerprint.clone(),
                    tried_approach: req.tried_approach.clone(),
                    lean_error_digest: req.lean_error_digest.clone(),
                    verifiable_fact: req.verifiable_fact.clone(),
                    recommended_action: req.recommended_action.clone(),
                    member_key: req.member_key.clone(),
                    model_family: req.model_family.clone(),
                    compiler_fact: req.compiler_fact.clone(),
                    compiler_digest: req.compiler_digest.clone(),
                    count_counterexample: None,
                });
            let mut ids: Vec<_> = state
                .negative_cache_entries
                .iter()
                .filter(|row| row.node_id == req.node_id)
                .map(|row| row.id)
                .collect();
            if ids.len() > 32 {
                ids.sort_unstable();
                let oldest = ids[ids.len() - 32];
                state
                    .negative_cache_entries
                    .retain(|row| row.node_id != req.node_id || row.id >= oldest);
                state
                    .failures
                    .retain(|(id, row)| row.node_id != req.node_id || *id >= oldest);
            }

            let out = ReportFailureOutcome {
                failure_id: fid,
                node_id: req.node_id.clone(),
                version,
                lease_epoch: epoch,
                status,
                released: req.release,
                replayed: false,
            };
            if let (Some(sub_id), Some(digest)) = (&req.submission_id, &req.request_digest) {
                let key = SubmissionReceiptKey {
                    operation: "report_failure".into(),
                    member_id: req.member_key.clone(),
                    agent_id: req.agent_id.clone(),
                    node_id: req.node_id.clone(),
                    lease_epoch: epoch,
                    submission_id: sub_id.clone(),
                };
                let encoded =
                    serde_json::to_string(&out).map_err(|e| DataError::Decode(e.to_string()))?;
                state.receipts.insert(key, (digest.clone(), encoded));
            }
            Ok(out)
        })
    }

    async fn record_or_replay_submission_receipt(
        &self,
        key: &SubmissionReceiptKey,
        request_digest: &str,
        result_json: &str,
    ) -> Result<SubmissionReceiptOutcome, DataError> {
        self.with_state(|state| {
            if let Some((stored_digest, cached)) = state.receipts.get(key) {
                if stored_digest != request_digest {
                    return Err(DataError::Conflict(
                        "submission_id already used with a different request digest".into(),
                    ));
                }
                return Ok(SubmissionReceiptOutcome::Replayed(cached.clone()));
            }
            state.receipts.insert(
                key.clone(),
                (request_digest.to_string(), result_json.to_string()),
            );
            Ok(SubmissionReceiptOutcome::Recorded)
        })
    }

    async fn post_note(&self, req: &PostNoteRequest) -> Result<TaskNoteRecord, DataError> {
        self.with_state(|state| {
            if !state.tasks.contains_key(&req.task_id) {
                return Err(DataError::NotFound(format!("task {}", req.task_id)));
            }
            state.next_note_id += 1;
            let rec = TaskNoteRecord {
                note_id: state.next_note_id,
                task_id: req.task_id.clone(),
                node_id: req.node_id.clone(),
                author_member: req.author_member.clone(),
                author_role: req.author_role.clone(),
                kind: req.kind.clone(),
                authority: req.authority.clone(),
                content: req.content.clone(),
                created_at: req.now,
            };
            state.notes.push(rec.clone());
            Ok(rec)
        })
    }

    async fn list_notes(&self, query: &ListNotesQuery) -> Result<Vec<TaskNoteRecord>, DataError> {
        self.with_state(|state| {
            Ok(state
                .notes
                .iter()
                .filter(|n| {
                    n.task_id == query.task_id
                        && n.note_id > query.after_note_id
                        && match query.node_id.as_deref() {
                            Some(target) => n.node_id.as_deref() == Some(target),
                            None => true,
                        }
                        && match query.kind.as_deref() {
                            Some(kind) => n.kind == kind,
                            None => true,
                        }
                })
                .take(query.limit.clamp(1, 200) as usize)
                .cloned()
                .collect())
        })
    }

    async fn report_presence(&self, req: &ReportPresenceRequest) -> Result<(), DataError> {
        self.with_state(|state| {
            state.presence.insert(req.member_key.clone(), req.clone());
            Ok(())
        })
    }

    async fn lock_nodes_ascending(
        &self,
        node_ids: &[String],
    ) -> Result<Vec<LockedNodeSnapshot>, DataError> {
        self.with_state(|state| {
            let ordered: BTreeSet<&String> = node_ids.iter().collect();
            Ok(ordered
                .into_iter()
                .filter_map(|id| state.nodes.get(id))
                .map(|n| LockedNodeSnapshot {
                    node_id: n.node_id.clone(),
                    task_id: n.task_id.clone(),
                    status: n.status.clone(),
                    version: n.version,
                    lease_epoch: n.lease_epoch,
                    claimed_by: n.claimed_by.clone(),
                })
                .collect())
        })
    }

    async fn enqueue_verification_job(
        &self,
        req: &EnqueueVerificationJobRequest,
    ) -> Result<PublicVerificationJobRecord, DataError> {
        if !matches!(req.operation.as_str(), "verify_draft" | "submit_proof") {
            return Err(DataError::Conflict(
                "operation must be verify_draft or submit_proof".into(),
            ));
        }
        self.with_state(|state| {
            let node = state
                .nodes
                .get(&req.node_id)
                .ok_or_else(|| DataError::NotFound(format!("node {}", req.node_id)))?
                .clone();

            let lease_is_active = |epoch: i32| {
                node.status == "LEASED"
                    && node.claimed_by.as_deref() == Some(req.agent_id.as_str())
                    && node.lease_expires_at.is_some_and(|exp| exp > req.now)
                    && epoch == node.lease_epoch
            };

            // 1. Resolve existing `public_verification_jobs` row (explicit or implicit recovery).
            let (effective_epoch, submission_id, existing_job_id) = if req.explicit_submission {
                let epoch = req.lease_epoch.unwrap_or(node.lease_epoch);
                let sub_id = req.submission_id.clone().unwrap_or_else(|| {
                    state.next_job_seq += 1;
                    format!("sub_{:032x}", state.next_job_seq)
                });
                let found = state.public_jobs.iter().find_map(|(jid, (_, r))| {
                    let owner_match = state
                        .public_job_meta
                        .get(jid)
                        .is_none_or(|(m, a, _, _)| m == &req.member_id && a == &req.agent_id);
                    if owner_match
                        && r.operation == req.operation
                        && r.node_id == req.node_id
                        && r.lease_epoch == epoch
                        && r.submission_id == sub_id
                    {
                        Some(jid.clone())
                    } else {
                        None
                    }
                });
                (epoch, sub_id, found)
            } else {
                if !lease_is_active(node.lease_epoch) {
                    return Err(DataError::Conflict(
                        "active lease required for verification submission".into(),
                    ));
                }
                let mut candidates: Vec<(u64, String, String)> = state
                    .public_jobs
                    .iter()
                    .filter_map(|(jid, (digest, r))| {
                        let (m, a, _, seq) = state.public_job_meta.get(jid)?;
                        if m == &req.member_id
                            && a == &req.agent_id
                            && r.operation == req.operation
                            && r.node_id == req.node_id
                            && r.lease_epoch == node.lease_epoch
                            && digest == &req.request_digest
                            && r.authenticated_member == req.authenticated_member
                            && r.instance_session == req.instance_session
                            && !r.explicit_submission
                            && r.status == "FAILED"
                            && is_implicit_recoverable(r.result_json.as_deref())
                        {
                            Some((*seq, jid.clone(), r.submission_id.clone()))
                        } else {
                            None
                        }
                    })
                    .collect();
                candidates.sort_by_key(|a| std::cmp::Reverse(a.0));
                if let Some((_, jid, sub_id)) = candidates.into_iter().next() {
                    (node.lease_epoch, sub_id, Some(jid))
                } else {
                    let sub_id = req.submission_id.clone().unwrap_or_else(|| {
                        state.next_job_seq += 1;
                        format!("sub_{:032x}", state.next_job_seq)
                    });
                    (node.lease_epoch, sub_id, None)
                }
            };

            if let Some(job_id) = existing_job_id {
                let (stored_digest, rec) = state.public_jobs.get(&job_id).unwrap().clone();
                if !is_caller_authorized_for_job(req, &rec) {
                    return Ok(rec);
                }
                if stored_digest != req.request_digest {
                    return Err(DataError::Conflict(
                        "SUBMISSION_CONFLICT: submission_id already used with different arguments"
                            .into(),
                    ));
                }
                Self::sync_mock_terminal(state, &job_id, req.now);
                let synced = state.public_jobs.get(&job_id).unwrap().1.clone();
                if is_resumable_failed_job(
                    &synced.status,
                    synced.exception_type.as_deref(),
                    synced.result_json.as_deref(),
                ) {
                    if !lease_is_active(effective_epoch) {
                        return Err(DataError::Conflict(
                            "active lease required for verification submission".into(),
                        ));
                    }
                    let entry = state.nodes.get_mut(&req.node_id).unwrap();
                    entry.initial_activity_deadline_at = None;
                    entry.lease_expires_at = Some(req.now + req.lease_ttl_seconds.max(1.0));

                    let (_, job_entry) = state.public_jobs.get_mut(&job_id).unwrap();
                    job_entry.status = "QUEUED".into();
                    job_entry.pending = true;
                    job_entry.result_json = None;
                    job_entry.exception_type = None;
                    if let Some(meta) = state.public_job_meta.get_mut(&job_id) {
                        meta.2 = Some(req.request_json.clone());
                    }
                    return Ok(job_entry.clone());
                }
                return Ok(synced);
            }

            // 2. Check durable submission_receipts BEFORE lease check.
            let receipt_key = SubmissionReceiptKey {
                operation: req.operation.clone(),
                member_id: req.member_id.clone(),
                agent_id: req.agent_id.clone(),
                node_id: req.node_id.clone(),
                lease_epoch: effective_epoch,
                submission_id: submission_id.clone(),
            };
            if let Some((stored_digest, cached)) = state.receipts.get(&receipt_key) {
                if stored_digest != &req.request_digest {
                    return Err(DataError::Conflict(
                        "submission_id already used with a different request digest".into(),
                    ));
                }
                let ok = serde_json::from_str::<serde_json::Value>(cached)
                    .ok()
                    .and_then(|v| v.get("ok").and_then(serde_json::Value::as_bool))
                    .unwrap_or(false);
                state.next_job_seq += 1;
                let seq = state.next_job_seq;
                let job_id = format!("vj_{seq:032x}");
                let rec = PublicVerificationJobRecord {
                    job_id: job_id.clone(),
                    operation: req.operation.clone(),
                    status: if ok { "DONE".into() } else { "FAILED".into() },
                    pending: false,
                    node_id: req.node_id.clone(),
                    node_version: node.version,
                    lease_epoch: effective_epoch,
                    submission_id,
                    authenticated_member: req.authenticated_member.clone(),
                    instance_session: req.instance_session.clone(),
                    explicit_submission: req.explicit_submission,
                    result_json: Some(cached.clone()),
                    exception_type: None,
                };
                state
                    .public_jobs
                    .insert(job_id.clone(), (req.request_digest.clone(), rec.clone()));
                state.public_job_meta.insert(
                    job_id,
                    (req.member_id.clone(), req.agent_id.clone(), None, seq),
                );
                return Ok(rec);
            }

            // 3. Enforce active lease CAS.
            if !lease_is_active(effective_epoch) {
                return Err(DataError::Conflict(
                    "active lease required for verification submission".into(),
                ));
            }
            let is_draft = req.operation == "verify_draft";
            if is_draft
                && node
                    .max_verify_attempts
                    .is_some_and(|max| node.verify_attempts_used >= max)
            {
                return Err(DataError::Conflict(
                    "verify attempt budget exhausted; call save_checkpoint(release=true) or \
                     report_failure"
                        .into(),
                ));
            }

            let entry = state.nodes.get_mut(&req.node_id).unwrap();
            entry.initial_activity_deadline_at = None;
            entry.lease_expires_at = Some(req.now + req.lease_ttl_seconds.max(1.0));
            if is_draft {
                entry.verify_attempts_used += 1;
            }

            state.next_job_seq += 1;
            let seq = state.next_job_seq;
            let job_id = format!("vj_{seq:032x}");
            let rec = PublicVerificationJobRecord {
                job_id: job_id.clone(),
                operation: req.operation.clone(),
                status: "QUEUED".into(),
                pending: true,
                node_id: req.node_id.clone(),
                node_version: node.version,
                lease_epoch: effective_epoch,
                submission_id,
                authenticated_member: req.authenticated_member.clone(),
                instance_session: req.instance_session.clone(),
                explicit_submission: req.explicit_submission,
                result_json: None,
                exception_type: None,
            };
            state
                .public_jobs
                .insert(job_id.clone(), (req.request_digest.clone(), rec.clone()));
            state.public_job_meta.insert(
                job_id,
                (
                    req.member_id.clone(),
                    req.agent_id.clone(),
                    Some(req.request_json.clone()),
                    seq,
                ),
            );
            Ok(rec)
        })
    }

    async fn verification_job_owners(
        &self,
        ids: &[String],
    ) -> Result<Vec<VerificationJobOwner>, DataError> {
        self.with_state(|state| {
            state.owner_batches.push(ids.len());
            Ok(ids
                .iter()
                .filter_map(|id| state.public_jobs.get(id))
                .map(|(_, job)| VerificationJobOwner {
                    job_id: job.job_id.clone(),
                    authenticated_member: job.authenticated_member.clone(),
                    instance_session: job.instance_session.clone(),
                })
                .collect())
        })
    }

    async fn get_verification_job(
        &self,
        job_id: &str,
        now: f64,
    ) -> Result<Option<PublicVerificationJobRecord>, DataError> {
        self.with_state(|state| {
            Self::sync_mock_terminal(state, job_id, now);
            Ok(state.public_jobs.get(job_id).map(|(_, r)| r.clone()))
        })
    }

    async fn commit_verified_proof(
        &self,
        req: &CommitVerifiedProofRequest,
    ) -> Result<CommitVerifiedProofOutcome, DataError> {
        self.with_state(|state| {
            let task_id = state
                .nodes
                .get(&req.node_id)
                .ok_or_else(|| DataError::NotFound(format!("node {}", req.node_id)))?
                .task_id
                .clone();

            if let (Some(sub_id), Some(digest)) = (&req.submission_id, &req.request_digest) {
                let key = SubmissionReceiptKey {
                    operation: "submit_proof".into(),
                    member_id: req.member_key.clone(),
                    agent_id: req.agent_id.clone(),
                    node_id: req.node_id.clone(),
                    lease_epoch: req.lease_epoch,
                    submission_id: sub_id.clone(),
                };
                if let Some((stored_digest, cached)) = state.receipts.get(&key) {
                    if stored_digest != digest {
                        return Err(DataError::Conflict("submission_id digest mismatch".into()));
                    }
                    let mut out: CommitVerifiedProofOutcome = serde_json::from_str(cached)
                        .map_err(|e| DataError::Decode(e.to_string()))?;
                    out.replayed = true;
                    return Ok(out);
                }
            }

            let entry = state.nodes.get_mut(&req.node_id).unwrap();
            if entry.status != "LEASED"
                || entry.claimed_by.as_deref() != Some(req.agent_id.as_str())
                || !entry.lease_expires_at.is_some_and(|exp| exp > req.now)
                || entry.lease_epoch != req.lease_epoch
                || entry.version != req.expected_version
            {
                return Err(DataError::Conflict(
                    "stale, expired, or mismatched lease for submit_proof".into(),
                ));
            }
            entry.status = "VERIFIED".into();
            entry.imports = req.imports.clone();
            entry.claimed_by = None;
            entry.lease_expires_at = None;
            entry.initial_activity_deadline_at = None;

            let ready = !state.nodes.values().any(|n| {
                n.task_id == task_id
                    && !matches!(n.status.as_str(), "DECOMPOSED" | "VERIFIED" | "PRUNED")
            });
            let merge_version = if let Some(task) = state.tasks.get_mut(&task_id) {
                if ready {
                    task.merge_version += 1;
                }
                task.merge_version
            } else {
                0
            };

            let out = CommitVerifiedProofOutcome {
                node_id: req.node_id.clone(),
                task_id,
                version: req.expected_version,
                lease_epoch: req.lease_epoch,
                status: "VERIFIED".into(),
                task_ready_for_merge: ready,
                merge_version,
                replayed: false,
            };
            if let (Some(sub_id), Some(digest)) = (&req.submission_id, &req.request_digest) {
                let key = SubmissionReceiptKey {
                    operation: "submit_proof".into(),
                    member_id: req.member_key.clone(),
                    agent_id: req.agent_id.clone(),
                    node_id: req.node_id.clone(),
                    lease_epoch: req.lease_epoch,
                    submission_id: sub_id.clone(),
                };
                let encoded =
                    serde_json::to_string(&out).map_err(|e| DataError::Decode(e.to_string()))?;
                state.receipts.insert(key, (digest.clone(), encoded));
            }
            Ok(out)
        })
    }

    async fn commit_decomposition(
        &self,
        req: &CommitDecompositionRequest,
    ) -> Result<CommitDecompositionOutcome, DataError> {
        self.with_state(|state| {
            let parent = state
                .nodes
                .get(&req.parent_node_id)
                .ok_or_else(|| DataError::NotFound(format!("node {}", req.parent_node_id)))?
                .clone();

            if let (Some(sub_id), Some(digest)) = (&req.submission_id, &req.request_digest) {
                let key = SubmissionReceiptKey {
                    operation: req.operation.clone(),
                    member_id: req.member_key.clone(),
                    agent_id: req.agent_id.clone(),
                    node_id: req.parent_node_id.clone(),
                    lease_epoch: req.lease_epoch.unwrap_or(parent.lease_epoch),
                    submission_id: sub_id.clone(),
                };
                if let Some((stored_digest, cached)) = state.receipts.get(&key) {
                    if stored_digest != digest {
                        return Err(DataError::Conflict("submission_id digest mismatch".into()));
                    }
                    let mut out: CommitDecompositionOutcome = serde_json::from_str(cached)
                        .map_err(|e| DataError::Decode(e.to_string()))?;
                    out.replayed = true;
                    return Ok(out);
                }
            }

            if parent.status != "LEASED"
                || parent.claimed_by.as_deref() != Some(req.agent_id.as_str())
                || !parent.lease_expires_at.is_some_and(|exp| exp > req.now)
                || req.lease_epoch.is_some_and(|e| e != parent.lease_epoch)
                || req.expected_version.is_some_and(|v| v != parent.version)
            {
                return Err(DataError::Conflict(
                    "stale, expired, or mismatched lease for decomposition".into(),
                ));
            }

            if req.operation == "submit_skeleton" {
                let allowed: BTreeSet<&str> =
                    parent.depends_on.iter().map(String::as_str).collect();
                for child in &req.children {
                    for dep in &child.depends_on {
                        if !allowed.contains(dep.as_str()) {
                            return Err(DataError::Conflict(
                                "hole_dependencies may only select the parent's declared \
                                 depends_on IDs"
                                    .into(),
                            ));
                        }
                    }
                }
            }

            let mut unique_shared = Vec::new();
            let mut seen_shared = BTreeSet::new();
            for shared_id in &req.shared_child_ids {
                if !seen_shared.insert(shared_id.clone()) {
                    continue;
                }
                if shared_id == &req.parent_node_id {
                    return Err(DataError::Conflict(
                        "cannot reference parent node as its own shared child".into(),
                    ));
                }
                let shared_node = state
                    .nodes
                    .get(shared_id)
                    .ok_or_else(|| DataError::NotFound(format!("shared child {shared_id}")))?;
                if shared_node.task_id != parent.task_id {
                    return Err(DataError::Conflict("shared child in different task".into()));
                }
                if shared_node.status == "PRUNED" {
                    return Err(DataError::Conflict("shared child is PRUNED".into()));
                }
                // Check ancestor chain for cycles.
                let mut stack = vec![parent.node_id.clone()];
                let mut visited = BTreeSet::new();
                while let Some(cur) = stack.pop() {
                    if !visited.insert(cur.clone()) {
                        continue;
                    }
                    if cur == *shared_id {
                        return Err(DataError::Conflict(
                            "shared_child_ids would introduce a DAG cycle".into(),
                        ));
                    }
                    if let Some(p) = state
                        .nodes
                        .get(&cur)
                        .and_then(|n| n.parent_node_id.as_ref())
                    {
                        stack.push(p.clone());
                    }
                    for (t, p, c) in &state.shared_edges {
                        if t == &parent.task_id && c == &cur {
                            stack.push(p.clone());
                        }
                    }
                }
                unique_shared.push(shared_id.clone());
            }

            let mut seen_children = BTreeSet::new();
            let mut child_effective_tiers: BTreeMap<String, Option<String>> = BTreeMap::new();
            for child in &req.children {
                if !seen_children.insert(child.node_id.clone())
                    || state.nodes.contains_key(&child.node_id)
                {
                    return Err(DataError::Conflict(format!(
                        "child node {} already exists",
                        child.node_id
                    )));
                }
                let eff_tier = if child.difficulty == "hard" && child.min_tier.is_none() {
                    parent.min_tier.clone()
                } else {
                    child.min_tier.clone()
                };
                child_effective_tiers.insert(child.node_id.clone(), eff_tier);
            }

            let mut keep_status = None;
            let mut keep_reason = None;
            let mut will_keep = false;
            if let Some(ref keep_id) = req.keep_child_id {
                if !seen_children.contains(keep_id) {
                    return Err(DataError::Conflict(
                        "keep_child_id is not among created children".into(),
                    ));
                }
                let task_status = state
                    .tasks
                    .get(&parent.task_id)
                    .map(|t| t.status.as_str())
                    .unwrap_or("ACTIVE");
                let mut soft_blocker = if task_status == "GOLDBACH_STANDBY" {
                    Some("GOLDBACH_STANDBY")
                } else if !Self::schedule_permits(state, &parent.task_id) {
                    Some("GLOBAL_SCHEDULE")
                } else {
                    None
                };
                if soft_blocker.is_none() && !req.allowed_tiers.is_empty() {
                    if let Some(Some(req_tier)) = child_effective_tiers.get(keep_id) {
                        if !req.allowed_tiers.iter().any(|t| t == req_tier) {
                            soft_blocker = Some("KEEP_TIER_CHANGED");
                        }
                    }
                }
                if let Some(reason) = soft_blocker {
                    if req.keep_fallback == "rollback" {
                        return Err(DataError::Conflict(format!(
                            "{reason}: parent lease retained"
                        )));
                    }
                    keep_status = Some("OPEN".into());
                    keep_reason = Some(reason.into());
                } else {
                    if let Some(&enabled) = state.prover_instances.get(&req.agent_id) {
                        if !enabled {
                            return Err(DataError::Conflict(
                                "INSTANCE_STOPPING: Prover instance is stopping".into(),
                            ));
                        }
                        let busy = state.nodes.values().any(|n| {
                            n.node_id != req.parent_node_id
                                && n.status == "LEASED"
                                && n.claimed_by.as_deref() == Some(req.agent_id.as_str())
                                && n.lease_expires_at.is_some_and(|e| e > req.now)
                        });
                        if busy {
                            return Err(DataError::Conflict(
                                "INSTANCE_BUSY: Prover instance already has a task".into(),
                            ));
                        }
                    }
                    if let Some(limit) = req.max_active_leases_per_member {
                        let prefix = format!("{}:", req.member_key);
                        let active = state
                            .nodes
                            .values()
                            .filter(|n| {
                                n.node_id != req.parent_node_id
                                    && n.status == "LEASED"
                                    && n.lease_expires_at.is_some_and(|e| e > req.now)
                                    && n.claimed_by.as_deref().is_some_and(|c| {
                                        c == req.member_key || c.starts_with(&prefix)
                                    })
                            })
                            .count() as i64;
                        if active >= limit {
                            return Err(DataError::Conflict(
                                "LEASE_LIMIT_REACHED: active lease limit reached for member".into(),
                            ));
                        }
                    }
                    will_keep = true;
                }
            }

            state.decompositions.push(req.clone());
            let mut child_outcomes = Vec::with_capacity(req.children.len());
            let next_seq_base = state.nodes.values().map(|n| n.seq).max().unwrap_or(0);
            for (idx, child) in req.children.iter().enumerate() {
                let min_tier = if child.difficulty == "hard" && child.min_tier.is_none() {
                    parent.min_tier.clone()
                } else {
                    child.min_tier.clone()
                };
                state.nodes.insert(
                    child.node_id.clone(),
                    MockProofNode {
                        node_id: child.node_id.clone(),
                        task_id: parent.task_id.clone(),
                        parent_node_id: Some(parent.node_id.clone()),
                        statement: child.statement.clone(),
                        imports: child.imports.clone(),
                        depends_on: child.depends_on.clone(),
                        status: "OPEN".into(),
                        difficulty: child.difficulty.clone(),
                        min_tier,
                        preferred_tier: child.preferred_tier.clone(),
                        planner_guidance: child.planner_guidance.clone(),
                        seq: next_seq_base + (idx as i64) + 1,
                        ..Default::default()
                    },
                );
                child_outcomes.push(DecomposedChildOutcome {
                    node_id: child.node_id.clone(),
                    hole_name: child.hole_name.clone(),
                    leaf_check: "UNVERIFIED".into(),
                });
            }
            for shared_id in &unique_shared {
                state.shared_edges.insert((
                    parent.task_id.clone(),
                    parent.node_id.clone(),
                    shared_id.clone(),
                ));
            }
            let p_mut = state.nodes.get_mut(&req.parent_node_id).unwrap();
            p_mut.status = "DECOMPOSED".into();
            p_mut.imports = req.parent_imports.clone();
            p_mut.claimed_by = None;
            p_mut.lease_expires_at = None;
            p_mut.initial_activity_deadline_at = None;

            let kept_claim = if will_keep {
                let keep_id = req.keep_child_id.as_ref().unwrap();
                let exp = req.now + req.lease_ttl_seconds.max(1.0);
                let init_dl = if req.initial_activity_ttl_seconds > 0.0 {
                    Some((req.now + req.initial_activity_ttl_seconds).min(exp))
                } else {
                    None
                };
                let c_mut = state.nodes.get_mut(keep_id).unwrap();
                c_mut.status = "LEASED".into();
                c_mut.lease_epoch += 1;
                c_mut.claimed_by = Some(req.agent_id.clone());
                c_mut.lease_expires_at = Some(exp);
                c_mut.initial_activity_deadline_at = init_dl;
                Some(Self::to_claimed(c_mut))
            } else {
                None
            };

            let out = CommitDecompositionOutcome {
                node_id: parent.node_id.clone(),
                task_id: parent.task_id.clone(),
                version: parent.version,
                lease_epoch: parent.lease_epoch,
                status: "DECOMPOSED".into(),
                children: child_outcomes,
                shared_child_ids: unique_shared,
                kept_claim,
                keep_status,
                keep_reason,
                replayed: false,
            };
            if let (Some(sub_id), Some(digest)) = (&req.submission_id, &req.request_digest) {
                let key = SubmissionReceiptKey {
                    operation: req.operation.clone(),
                    member_id: req.member_key.clone(),
                    agent_id: req.agent_id.clone(),
                    node_id: req.parent_node_id.clone(),
                    lease_epoch: parent.lease_epoch,
                    submission_id: sub_id.clone(),
                };
                let encoded =
                    serde_json::to_string(&out).map_err(|e| DataError::Decode(e.to_string()))?;
                state.receipts.insert(key, (digest.clone(), encoded));
            }
            Ok(out)
        })
    }
}

fn current_failures(
    state: &MockNodeWriteState,
    task_id: &str,
    now: f64,
) -> Vec<TaskFailureClassRecord> {
    let mut failure_counts: BTreeMap<(String, String), (i64, i64)> = BTreeMap::new();
    for (fid, f) in &state.failures {
        let Some(node) = state.nodes.get(&f.node_id) else {
            continue;
        };
        if node.task_id != task_id {
            continue;
        }
        let is_open = node.status == "OPEN"
            || (node.status == "LEASED" && node.lease_expires_at.is_some_and(|exp| exp <= now));
        if !is_open || f.expected_version.is_some_and(|v| v != node.version) {
            continue;
        }
        let entry = failure_counts
            .entry((node.node_id.clone(), f.failure_class.clone()))
            .or_insert((0, 0));
        entry.0 += 1;
        entry.1 = entry.1.max(*fid);
    }
    failure_counts
        .into_iter()
        .map(
            |((node_id, failure_class), (count, latest_id))| TaskFailureClassRecord {
                node_id,
                failure_class,
                count,
                latest_id,
            },
        )
        .collect()
}

#[async_trait]
impl McpReadRepository for MockNodeWriteRepo {
    async fn list_failure_history(
        &self,
        query: &ListFailureHistoryQuery,
        now: f64,
    ) -> Result<FailureHistoryPage, DataError> {
        self.with_state(|state| {
            if !state.tasks.contains_key(&query.task_id) {
                return Err(DataError::NotFound(format!("task {}", query.task_id)));
            }
            if let Some(id) = &query.node_id {
                let node = state
                    .nodes
                    .get(id)
                    .ok_or_else(|| DataError::NotFound(format!("node {id}")))?;
                if node.task_id != query.task_id {
                    return Err(DataError::Conflict("node belongs to another task".into()));
                }
            }
            let mut entries: Vec<_> = state
                .negative_cache_entries
                .iter()
                .filter_map(|row| {
                    let node = state.nodes.get(&row.node_id)?;
                    (node.task_id == query.task_id
                        && query.node_id.as_ref().is_none_or(|id| *id == row.node_id)
                        && query.version.is_none_or(|v| v == i64::from(row.version))
                        && query
                            .failure_class
                            .as_ref()
                            .is_none_or(|class| *class == row.failure_class)
                        && query
                            .strategy_fingerprint
                            .as_ref()
                            .is_none_or(|fp| *fp == row.strategy_fingerprint)
                        && query.before_id.is_none_or(|id| row.id < id))
                    .then(|| FailureHistoryEntry {
                        record: row.clone(),
                        current_version: node.version,
                    })
                })
                .collect();
            entries.sort_by_key(|entry| std::cmp::Reverse(entry.record.id));
            entries.truncate(usize::from(query.limit) + 1);
            Ok(FailureHistoryPage {
                entries,
                failures: current_failures(state, &query.task_id, now),
            })
        })
    }

    async fn get_task_scope(&self, task_id: &str) -> Result<Option<TaskScopeRecord>, DataError> {
        self.with_state(|state| {
            Ok(state.tasks.get(task_id).map(|t| TaskScopeRecord {
                task_id: t.task_id.clone(),
                module_name: if t.module_name.is_empty() {
                    format!("Task_{}", t.task_id)
                } else {
                    t.module_name.clone()
                },
                status: t.status.clone(),
                backend: t.backend.clone(),
                priority: t.priority,
                tags: t.tags.clone(),
                dispatch_enabled: t.dispatch_enabled,
                allowed_imports: t.allowed_imports.clone(),
                trusted_module_versions: t.trusted_module_versions.clone(),
                overlay_pins: t.overlay_pins.clone(),
            }))
        })
    }

    async fn get_task_overview_bundle(
        &self,
        task_id: &str,
        now: f64,
    ) -> Result<Option<TaskOverviewBundle>, DataError> {
        self.with_state(|state| {
            let Some(t) = state.tasks.get(task_id) else {
                return Ok(None);
            };
            let task = TaskRecord {
                task_id: t.task_id.clone(),
                module_name: if t.module_name.is_empty() {
                    format!("Task_{}", t.task_id)
                } else {
                    t.module_name.clone()
                },
                status: t.status.clone(),
                backend: t.backend.clone(),
                owner_planner: t.owner_planner.clone(),
                co_planners: t.co_planners.clone(),
                priority: t.priority,
                tags: t.tags.clone(),
                dispatch_enabled: t.dispatch_enabled,
                frozen_statement: t.frozen_statement.clone(),
                imports: t.imports.clone(),
                merged_source: t.merged_source.clone(),
                merge_error: t.merge_error.clone(),
                merge_version: t.merge_version,
                allowed_imports: t.allowed_imports.clone(),
                trusted_module_versions: t.trusted_module_versions.clone(),
                shared_prelude: t.shared_prelude.clone(),
                overlay_pins: t.overlay_pins.clone(),
            };
            let mut task_nodes: Vec<&MockProofNode> = state
                .nodes
                .values()
                .filter(|n| n.task_id == task_id)
                .collect();
            task_nodes.sort_by_key(|n| n.seq);
            let nodes: Vec<OverviewNodeRecord> = task_nodes
                .into_iter()
                .map(|n| {
                    let expired =
                        n.status == "LEASED" && n.lease_expires_at.is_some_and(|exp| exp <= now);
                    OverviewNodeRecord {
                        node_id: n.node_id.clone(),
                        parent_node_id: n.parent_node_id.clone(),
                        status: if expired {
                            "OPEN".into()
                        } else {
                            n.status.clone()
                        },
                        statement: n.statement.clone(),
                        imports: n.imports.clone(),
                        depends_on: n.depends_on.clone(),
                        version: n.version,
                        replan_count: 0,
                        dispatch_paused: n.dispatch_paused,
                        pause_reason: String::new(),
                        pause_category: String::new(),
                        has_glue: n.has_glue.unwrap_or(n.status == "DECOMPOSED"),
                        difficulty: n.difficulty.clone(),
                        min_tier: n.min_tier.clone(),
                        preferred_tier: n.preferred_tier.clone(),
                        claimed_by: n.claimed_by.clone(),
                        lease_expires_at: n.lease_expires_at,
                        contributor: n.contributor.clone(),
                        model_id: "unknown".into(),
                        model_family: None,
                        harness: None,
                        harness_version: "unknown".into(),
                        planner_guidance: n.planner_guidance.clone(),
                        hypothesis_changes: n.hypothesis_changes.clone(),
                        has_assembly_body: n
                            .has_assembly_body
                            .unwrap_or(matches!(n.status.as_str(), "VERIFIED" | "DECOMPOSED")),
                    }
                })
                .collect();

            let shared_edges: Vec<(String, String)> = state
                .shared_edges
                .iter()
                .filter(|(tid, _, _)| tid == task_id)
                .map(|(_, p, c)| (p.clone(), c.clone()))
                .collect();

            let mut recent_notes: Vec<TaskNoteRecord> = state
                .notes
                .iter()
                .filter(|n| n.task_id == task_id)
                .cloned()
                .collect();
            recent_notes.sort_by_key(|n| n.note_id);
            if recent_notes.len() > 20 {
                let start = recent_notes.len() - 20;
                recent_notes = recent_notes.split_off(start);
            }

            let failure_history = current_failures(state, task_id, now);

            let focus_paused = state.notes.iter().any(|n| {
                n.task_id == task_id && n.author_role == "host" && n.kind == "goldbach_focus_paused"
            });

            let failure_aggregates: Vec<OverviewFailureAggregateRecord> = state
                .failure_aggregates
                .iter()
                .filter(|(tid, _)| tid == task_id)
                .map(|(_, agg)| agg.clone())
                .collect();
            let pending_proposals: Vec<OverviewProposalRecord> = state
                .pending_proposals
                .iter()
                .filter(|p| p.task_id == task_id && p.status == "PENDING")
                .cloned()
                .collect();
            let task_node_versions: BTreeMap<&str, i32> = state
                .nodes
                .values()
                .filter(|n| n.task_id == task_id)
                .map(|n| (n.node_id.as_str(), n.version))
                .collect();
            let mut negative_cache: Vec<OverviewNegativeCacheRecord> = state
                .negative_cache_entries
                .iter()
                .filter(|c| task_node_versions.get(c.node_id.as_str()) == Some(&c.version))
                .cloned()
                .collect();
            negative_cache.sort_by_key(|a| std::cmp::Reverse(a.id));

            Ok(Some(TaskOverviewBundle {
                task,
                nodes,
                shared_edges,
                recent_notes,
                failure_history,
                failure_aggregates,
                pending_proposals,
                negative_cache,
                focus_paused,
                exploration: state.exploration_settings.get(task_id).cloned(),
            }))
        })
    }

    async fn search_verified_lemmas(
        &self,
        query: &SearchVerifiedLemmasQuery,
    ) -> Result<Vec<VerifiedLemmaRecord>, DataError> {
        self.with_state(|state| {
            let tokens_lower: Vec<String> = query
                .tokens
                .iter()
                .map(|tok| tok.to_ascii_lowercase())
                .collect();
            let want_tag = query.tag.as_deref();
            let mut items = Vec::new();
            for node in state.nodes.values() {
                if node.status != "VERIFIED" {
                    continue;
                }
                if let Some(ref tid) = query.task_id {
                    if node.task_id != *tid {
                        continue;
                    }
                }
                let Some(task) = state.tasks.get(&node.task_id) else {
                    continue;
                };
                if task.status == "ARCHIVED" {
                    continue;
                }
                if query.only_merged
                    && !matches!(task.status.as_str(), "MERGED" | "GOLDBACH_PROVED")
                {
                    continue;
                }
                if let Some(tag_needle) = want_tag {
                    if !task
                        .tags
                        .iter()
                        .any(|tag| tag.eq_ignore_ascii_case(tag_needle))
                    {
                        continue;
                    }
                }
                if !tokens_lower.is_empty() {
                    let haystack = format!(
                        "{} {} {} {} {}",
                        node.statement.to_ascii_lowercase(),
                        node.node_id.to_ascii_lowercase(),
                        task.task_id.to_ascii_lowercase(),
                        task.module_name.to_ascii_lowercase(),
                        task.tags.join(" ").to_ascii_lowercase(),
                    );
                    if !tokens_lower
                        .iter()
                        .all(|tok| haystack.contains(tok.as_str()))
                    {
                        continue;
                    }
                }
                let verified_body = if query.include_proof {
                    node.verified_body.clone().unwrap_or_default()
                } else {
                    String::new()
                };
                items.push(VerifiedLemmaRecord {
                    task_id: task.task_id.clone(),
                    module_name: task.module_name.clone(),
                    task_status: task.status.clone(),
                    tags: task.tags.clone(),
                    node_id: node.node_id.clone(),
                    is_root: node.parent_node_id.is_none(),
                    statement: node.statement.clone(),
                    imports: node.imports.clone(),
                    contributor: node.contributor.clone(),
                    verified_body,
                });
            }
            items.sort_by(|a, b| {
                let a_tk = a.tags.iter().any(|t| t.eq_ignore_ascii_case("tool-kit"));
                let b_tk = b.tags.iter().any(|t| t.eq_ignore_ascii_case("tool-kit"));
                let a_merged = matches!(a.task_status.as_str(), "MERGED" | "GOLDBACH_PROVED");
                let b_merged = matches!(b.task_status.as_str(), "MERGED" | "GOLDBACH_PROVED");
                b_tk.cmp(&a_tk)
                    .then_with(|| b_merged.cmp(&a_merged))
                    .then_with(|| b.is_root.cmp(&a.is_root))
                    .then_with(|| a.task_id.cmp(&b.task_id))
                    .then_with(|| a.node_id.cmp(&b.node_id))
            });
            items.truncate(500);
            Ok(items)
        })
    }
}
