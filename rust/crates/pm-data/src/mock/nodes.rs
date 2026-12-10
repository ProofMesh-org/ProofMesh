//! In-memory `MockNodeWriteRepo` implementing Phase 3 `NodeWriteRepository`
//! for zero-DB unit testing in `pm-service::mcp` and `pm-service::proof`.

use crate::{DataError, NodeWriteRepository};
use async_trait::async_trait;
use pm_domain::*;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

const PAUSED_TAG: &str = "goldbach:catalogue-paused";

#[derive(Debug, Clone)]
pub struct MockProofTask {
    pub task_id: String,
    pub status: String,
    pub dispatch_enabled: bool,
    pub priority: i32,
    pub tags: Vec<String>,
}

impl Default for MockProofTask {
    fn default() -> Self {
        Self {
            task_id: String::new(),
            status: "ACTIVE".into(),
            dispatch_enabled: true,
            priority: 10,
            tags: Vec::new(),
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
    pub draft_checkpoint: Option<String>,
    pub planner_guidance: String,
    pub difficulty: String,
    pub min_tier: Option<String>,
    pub preferred_tier: Option<String>,
    pub seq: i64,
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
            draft_checkpoint: None,
            planner_guidance: String::new(),
            difficulty: "normal".into(),
            min_tier: None,
            preferred_tier: None,
            seq: 0,
        }
    }
}

#[derive(Debug, Default)]
pub struct MockNodeWriteState {
    pub tasks: BTreeMap<String, MockProofTask>,
    pub nodes: BTreeMap<String, MockProofNode>,
    pub schedule: SchedulePolicyRecord,
    pub receipts: BTreeMap<SubmissionReceiptKey, (String, String)>,
    pub notes: Vec<TaskNoteRecord>,
    pub presence: BTreeMap<String, ReportPresenceRequest>,
    pub failures: Vec<(i64, ReportFailureRequest)>,
    pub next_note_id: i64,
    pub next_failure_id: i64,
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
    }

    fn deps_satisfied(state: &MockNodeWriteState, deps: &[String]) -> bool {
        deps.iter().all(|dep_id| {
            state
                .nodes
                .get(dep_id)
                .is_some_and(|d| matches!(d.status.as_str(), "VERIFIED" | "DECOMPOSED"))
        })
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

            if !Self::schedule_permits(state, &task.task_id) {
                return Err(DataError::Conflict(
                    "dispatch restricted by schedule".into(),
                ));
            }
            if task.status != "ACTIVE"
                || !task.dispatch_enabled
                || task.tags.iter().any(|t| t == PAUSED_TAG)
            {
                return Err(DataError::Conflict("task dispatch disabled".into()));
            }
            if node.dispatch_paused {
                return Err(DataError::Conflict("node dispatch paused".into()));
            }
            let expired =
                node.status == "LEASED" && node.lease_expires_at.is_some_and(|e| e <= req.now);
            if node.status != "OPEN" && !expired {
                return Err(DataError::Conflict("node already leased or closed".into()));
            }
            if Self::has_active_child(state, &node.node_id)
                || !Self::deps_satisfied(state, &node.depends_on)
            {
                return Err(DataError::Conflict("node not ready for claim".into()));
            }

            let entry = state.nodes.get_mut(&req.node_id).unwrap();
            let expiry = req.now + req.lease_ttl_seconds;
            let init_dl = (req.now + req.initial_activity_ttl_seconds).min(expiry);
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
            let mut candidates: Vec<(i32, i64, String)> = Vec::new();
            for node in state.nodes.values() {
                if let Some(ref wanted) = req.task_id {
                    if &node.task_id != wanted {
                        continue;
                    }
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
            if let Some(init_dl) = entry.initial_activity_deadline_at {
                next = next.min(init_dl);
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
            state.failures.push((fid, req.clone()));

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
}
