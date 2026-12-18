//! Seed fixtures atomically with `MockRepo::seed`. Credential map keys are hashes,
//! and contribution sessions are stored in insertion order.
pub mod account;
pub mod closeout;
pub mod nodes;
pub mod patrol;
pub mod planner;
pub mod queue;
pub mod verifier_workers;
use crate::{
    repo::schedule, AuthRepository, ClusterRepository, DataError, GoldbachCandidate,
    GoldbachCertificateRow, GoldbachCreditRow, GoldbachEvidenceRepository, GoldbachModuleManifest,
    GoldbachReadRepository, GoldbachTaskSnapshot, MetricsRepository, SystemRepository,
    TaskRepository,
};
pub use account::{MockAccountRepo, MockAccountState};
use async_trait::async_trait;
pub use closeout::{MockResearchCloseoutRepo, MockResearchCloseoutState};
pub use nodes::{
    MockNodeWriteRepo, MockNodeWriteState, MockProofNode, MockProofTask, MockWorkerJob,
};
pub use patrol::{MockPatrolRepo, MockPatrolState};
pub use planner::{MockPlannerRepo, MockPlannerState};
use pm_domain::*;
pub use queue::{
    MockCertificateJob, MockModuleBuildJob, MockNodeLease, MockQueueRepo, MockQueueState,
    MockVerificationJob, MockWorkerProfile, MockWorkerSlot,
};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    sync::{Arc, RwLock},
};
pub use verifier_workers::{MockVerifierRepo, MockVerifierWorkerState};

#[derive(Default)]
pub struct MockState {
    pub capacity: LiveCapacityRaw,
    pub contributions: ContributionInputs,
    pub telemetry: QueueTelemetry,
    pub notes: Vec<TaskNote>,
    pub researchers: BTreeSet<String>,
    pub usage: LiveUsage,
    pub tasks: Vec<TaskRecord>,
    pub nodes: Vec<NodeSummaryRecord>,
    pub failure_history: Vec<MockFailure>,
    /// Pending replan proposal counts per task.
    pub pending_replan_proposals: BTreeMap<String, i64>,
    /// Latest task note, proposal, dispatch, or submission timestamp per task.
    pub activity: BTreeMap<String, f64>,
    pub maintenance: MaintenanceState,
    pub presence: Vec<MemberPresenceRecord>,
    pub verifiers: Vec<VerifierWorkerRecord>,
    pub verifications: Vec<RecentVerificationRecord>,
    pub sessions: Vec<MockContributionSession>,
    /// Notice and optional revocation timestamp.
    pub notices: Vec<(SiteNoticeRecord, Option<f64>)>,
    /// Acknowledged `(notice_id, member)` receipts.
    pub acknowledged_notices: BTreeSet<(i64, String)>,
    /// Token and optional revocation timestamp.
    pub tokens: BTreeMap<String, (MemberTokenRecord, Option<f64>)>,
    pub github_policy: GitHubPolicyRecord,
    pub github_members: Vec<GitHubMemberRecord>,
    pub github_sessions: BTreeMap<String, GitHubSessionRecord>,
    pub github_devices: BTreeMap<String, GitHubDeviceRecord>,
    /// Active prover instance sessions keyed by session hash (includes stopping slots).
    pub prover_instances: BTreeMap<String, ProverInstanceRecord>,
    pub metrics: DbMetricsSnapshot,
    fault: Option<DataError>,
}

#[derive(Clone)]
pub struct MockFailure {
    pub id: i64,
    pub node_id: String,
    pub version: i32,
    pub failure_class: String,
}

#[derive(Clone)]
pub struct MockContributionSession {
    pub record: RecentCompletionRecord,
    pub lease_epoch: i32,
    pub last_activity_at: f64,
}

#[derive(Clone)]
pub struct MockRepo {
    info: RuntimeInfo,
    state: Arc<RwLock<MockState>>,
}
impl MockRepo {
    pub fn new(info: RuntimeInfo) -> Self {
        Self {
            info,
            state: Default::default(),
        }
    }
    pub fn seed(&self, edit: impl FnOnce(&mut MockState)) {
        edit(&mut self.state.write().expect("mock fixture lock poisoned"))
    }
    pub fn fail_next(&self, error: DataError) {
        self.seed(|s| s.fault = Some(error))
    }
    fn read<T>(&self, f: impl FnOnce(&MockState) -> T) -> Result<T, DataError> {
        let mut state = self
            .state
            .write()
            .map_err(|_| DataError::Unavailable("mock fixture lock poisoned".into()))?;
        if let Some(e) = state.fault.take() {
            return Err(e);
        }
        Ok(f(&state))
    }
}
impl SystemRepository for MockRepo {
    fn is_wired(&self) -> bool {
        true
    }
    fn runtime_info(&self) -> Result<RuntimeInfo, DataError> {
        self.read(|_| self.info.clone())
    }
}
impl MockState {
    fn nodes(&self, task_id: &str, now: f64) -> Vec<NodeSummaryRecord> {
        let mut nodes: Vec<_> = self
            .nodes
            .iter()
            .filter(|n| n.task_id == task_id)
            .cloned()
            .collect();
        for n in &mut nodes {
            if n.status == "LEASED" && n.lease_expires_at.is_some_and(|end| end <= now) {
                n.status = "OPEN".into();
            }
        }
        nodes.sort_by_key(|n| n.seq);
        nodes
    }
    fn summaries(&self, now: f64, filter: &TaskListFilter) -> Vec<TaskSummaryRecord> {
        let mut summaries = Vec::new();
        for t in &self.tasks {
            if let Some(member) = &filter.managed_member {
                if t.owner_planner.as_ref() != Some(member) && !t.co_planners.contains(member) {
                    continue;
                }
            }
            let nodes = self.nodes(&t.task_id, now);
            let active: Vec<_> = nodes.iter().filter(|n| n.status != "PRUNED").collect();
            let parents: HashSet<_> = active
                .iter()
                .filter_map(|n| n.parent_node_id.as_deref())
                .collect();
            let dispatch = t.status == "ACTIVE"
                && t.dispatch_enabled
                && !t.tags.iter().any(|tag| tag == "goldbach:catalogue-paused");
            let mut entry = TaskSummaryRecord {
                task_id: t.task_id.clone(),
                module_name: t.module_name.clone(),
                status: t.status.clone(),
                backend: t.backend.clone(),
                owner_planner: t.owner_planner.clone(),
                co_planners: t.co_planners.clone(),
                priority: t.priority,
                tags: t.tags.clone(),
                dispatch_enabled: t.dispatch_enabled,
                pending_replan_proposals: self
                    .pending_replan_proposals
                    .get(&t.task_id)
                    .copied()
                    .unwrap_or(0),
                recent_activity_at: self
                    .sessions
                    .iter()
                    .filter(|s| s.record.task_id == t.task_id)
                    .map(|s| s.last_activity_at)
                    .chain(self.activity.get(&t.task_id).copied())
                    .max_by(f64::total_cmp),
                ..Default::default()
            };
            for n in active {
                let leaf = !parents.contains(n.node_id.as_str());
                entry.total_leaves += i64::from(leaf);
                entry.open_nodes +=
                    i64::from(leaf && dispatch && !n.dispatch_paused && n.status == "OPEN");
                entry.leased_nodes += i64::from(n.status == "LEASED");
                entry.verified_leaves += i64::from(leaf && n.status == "VERIFIED");
                entry.needs_replan_nodes += i64::from(n.status == "NEEDS_REPLAN");
                entry.paused_count += i64::from(
                    n.dispatch_paused
                        && matches!(n.status.as_str(), "OPEN" | "LEASED" | "NEEDS_REPLAN"),
                );
            }
            summaries.push(entry);
        }
        summaries.sort_by(|a, b| a.task_id.cmp(&b.task_id));
        summaries
    }
    fn schedule(&self, now: f64) -> SchedulePolicyRecord {
        schedule(
            self.notices
                .iter()
                .filter(|(n, revoked)| {
                    revoked.is_none() && n.starts_at <= now && n.action != "inform"
                })
                .map(|(n, _)| n)
                .max_by_key(|n| n.id),
            now,
        )
    }
    fn active_leases(&self, now: f64) -> Vec<ActiveLeaseRecord> {
        let mut leases = Vec::new();
        for n in &self.nodes {
            let Some(end) = n
                .lease_expires_at
                .filter(|end| n.status == "LEASED" && *end > now)
            else {
                continue;
            };
            let mut matching = self
                .sessions
                .iter()
                .filter(|s| {
                    s.record.node_id == n.node_id
                        && s.lease_epoch == n.lease_epoch
                        && s.record.outcome == "ACTIVE"
                })
                .map(|s| Some((&s.record.member_key, s.last_activity_at)))
                .peekable();
            let unowned = matching.peek().is_none().then_some(None);
            for entry in matching.chain(unowned) {
                let (member, session_last_activity) = match entry {
                    Some((member, last)) => (Some(member), Some(last)),
                    None => (None, None),
                };
                let presence = self.presence.iter().find(|p| Some(&p.member_key) == member);
                let action = presence.map_or("claim_node", |p| &p.last_action);
                let last_seen_at = presence.map(|p| p.last_seen_at).or(session_last_activity);
                leases.push(ActiveLeaseRecord {
                    node_id: n.node_id.clone(),
                    task_id: n.task_id.clone(),
                    claimed_by: n.claimed_by.clone(),
                    model_id: n.model_id.clone(),
                    model_family: n.model_family.clone(),
                    harness: n.harness.clone(),
                    lease_expires_at: end,
                    lease_epoch: n.lease_epoch,
                    member_key: member.cloned(),
                    last_seen_at,
                    last_action: action.into(),
                });
            }
        }
        leases.sort_by(|a, b| a.node_id.cmp(&b.node_id));
        leases
    }
    fn failures(&self, nodes: &[NodeSummaryRecord]) -> Vec<TaskFailureClassRecord> {
        let open_versions: BTreeMap<_, _> = nodes
            .iter()
            .filter(|n| n.status == "OPEN")
            .map(|n| (&n.node_id, n.version))
            .collect();
        let mut groups = BTreeMap::new();
        for f in &self.failure_history {
            if open_versions.get(&f.node_id) == Some(&f.version) {
                let group = groups
                    .entry((&f.node_id, &f.failure_class))
                    .or_insert_with(|| TaskFailureClassRecord {
                        node_id: f.node_id.clone(),
                        failure_class: f.failure_class.clone(),
                        count: 0,
                        latest_id: f.id,
                    });
                group.count += 1;
                group.latest_id = group.latest_id.max(f.id);
            }
        }
        groups.into_values().collect()
    }
    fn snapshot(&self, now: f64, window: f64) -> ClusterLiveRaw {
        let mut presence: Vec<_> = self
            .presence
            .iter()
            .filter(|r| r.last_seen_at >= now - window)
            .cloned()
            .collect();
        presence.sort_by(|a, b| a.member_key.cmp(&b.member_key));
        let mut verifiers = self.verifiers.clone();
        verifiers.sort_by(|a, b| a.worker_id.cmp(&b.worker_id));
        let mut recent_verifications = self.verifications.clone();
        recent_verifications.sort_by_key(|r| std::cmp::Reverse(r.run_id));
        recent_verifications.truncate(12);
        let mut recent_completions: Vec<_> = self
            .sessions
            .iter()
            .rev()
            .map(|s| &s.record)
            .filter(|s| matches!(s.outcome.as_str(), "VERIFIED" | "DECOMPOSED"))
            .cloned()
            .collect();
        recent_completions.sort_by(|a, b| match (a.ended_at, b.ended_at) {
            (Some(a), Some(b)) => b.total_cmp(&a),
            (a, b) => a.is_some().cmp(&b.is_some()),
        });
        recent_completions.truncate(10);
        ClusterLiveRaw {
            researchers: self.researchers.iter().cloned().collect(),
            usage: self.usage.clone(),
            maintenance: self.maintenance.clone(),
            schedule: self.schedule(now),
            tasks: self.summaries(now, &Default::default()),
            totals: ClusterTotalsRecord {
                tasks_merged: self
                    .tasks
                    .iter()
                    .filter(|t| t.merged_source.is_some())
                    .count() as i64,
                verification_runs: self.verifications.len() as i64,
                verification_runs_passed: self.verifications.iter().filter(|r| r.ok).count() as i64,
                verification_ms_total: self
                    .verifications
                    .iter()
                    .map(|r| r.duration_ms as f64)
                    .sum(),
                active_seconds_total: self.sessions.iter().map(|s| s.record.active_seconds).sum(),
            },
            presence,
            active_leases: self.active_leases(now),
            verifiers,
            recent_verifications,
            recent_completions,
            ..Default::default()
        }
    }
    fn member(&self, id: i64) -> Option<GitHubMemberRecord> {
        self.github_members
            .iter()
            .find(|m| m.github_id == id)
            .cloned()
    }
}
#[async_trait]
impl ClusterRepository for MockRepo {
    async fn health_check(&self) -> Result<(), DataError> {
        self.read(|_| ())
    }

    async fn dispatch_tasks(&self, _backend: &str) -> Result<Vec<DispatchTaskRow>, DataError> {
        // Inert dispatch projection for mock tests; the PostgreSQL suite
        // covers the real queue queries.
        Ok(Vec::new())
    }

    async fn dispatch_nodes(
        &self,
        _task_id: &str,
        _now: f64,
    ) -> Result<Vec<DispatchNodeRow>, DataError> {
        Ok(Vec::new())
    }

    async fn negative_cache_families(
        &self,
        _task_id: &str,
    ) -> Result<Vec<(String, String)>, DataError> {
        Ok(Vec::new())
    }

    async fn skeleton_holes(&self, _task_id: &str) -> Result<Vec<SkeletonHoleReceipt>, DataError> {
        Ok(Vec::new())
    }

    async fn maintenance(&self) -> Result<MaintenanceState, DataError> {
        self.read(|s| s.maintenance.clone())
    }
    async fn schedule_policy(&self, now: f64) -> Result<SchedulePolicyRecord, DataError> {
        self.read(|s| s.schedule(now))
    }
    async fn notice_feed(
        &self,
        now: f64,
        query: &NoticeFeedQuery,
    ) -> Result<Vec<SiteNoticeRecord>, DataError> {
        Ok(self.notice_feed_with_schedule(now, query).await?.0)
    }
    async fn notice_feed_with_schedule(
        &self,
        now: f64,
        query: &NoticeFeedQuery,
    ) -> Result<(Vec<SiteNoticeRecord>, SchedulePolicyRecord), DataError> {
        self.read(|s| {
            let state = s.schedule(now);
            let mut notices: Vec<_> = s
                .notices
                .iter()
                .filter(|(n, revoked)| {
                    revoked.is_none()
                        && n.id > query.after_id
                        && n.audience == query.audience
                        && (n.action == "inform"
                            || (n.id == state.generation && n.action == state.mode)
                            || (n.id > state.generation && n.starts_at > now))
                        && (n.audience == "agent" || n.starts_at <= now)
                        && !n.expires_at.is_some_and(|e| e <= now)
                        && (!query.public_only || n.public)
                        && (!query.unread_only
                            || !query.member.as_ref().is_some_and(|member| {
                                s.acknowledged_notices.contains(&(n.id, member.clone()))
                            }))
                })
                .map(|(n, _)| n.clone())
                .collect();
            if query.latest {
                notices.sort_by_key(|n| std::cmp::Reverse(n.id));
            } else {
                notices.sort_by_key(|n| n.id);
            }
            let limit = if query.unread_only && query.latest {
                8
            } else {
                100
            };
            notices.truncate(limit);
            (notices, state)
        })
    }
    async fn cluster_live_snapshot(
        &self,
        now: f64,
        online_window_seconds: f64,
    ) -> Result<ClusterLiveRaw, DataError> {
        self.read(|s| s.snapshot(now, online_window_seconds))
    }
    async fn live_projection_with_details(
        &self,
        now: f64,
        online_window_seconds: f64,
        private: bool,
        task_details: bool,
    ) -> Result<ClusterLiveRaw, DataError> {
        self.read(|s| {
            let mut raw = s.snapshot(now, online_window_seconds);
            raw.capacity = s.capacity.clone();
            raw.contributions = s.contributions.clone();
            raw.telemetry = s.telemetry.clone();
            if task_details {
                for task in &raw.tasks {
                    let nodes = s.nodes(&task.task_id, now);
                    if private {
                        let failures = s.failures(&nodes);
                        if !failures.is_empty() {
                            raw.task_failures.insert(task.task_id.clone(), failures);
                        }
                    }
                    if task.open_nodes > 0 {
                        raw.task_nodes.insert(task.task_id.clone(), nodes);
                    }
                }
            }
            if !private {
                raw.capacity.build_details.clear();
                for worker in raw.capacity.workers.values_mut() {
                    worker.cooldown_reason = None;
                    worker.cooldown_note = None;
                    worker.selfcheck_due_at = None;
                    worker.selfcheck_at = None;
                    worker.selfcheck_result = None;
                    worker.selfcheck_challenge = None;
                }
            }
            if private {
                raw.recent_notes = s.notes.clone();
                raw.recent_notes
                    .sort_by_key(|n| std::cmp::Reverse(n.note_id));
                raw.recent_notes.truncate(20);
            }
            raw
        })
    }
}
#[async_trait]
impl GoldbachReadRepository for MockRepo {
    // The mock keeps the gateway surface inert; the PostgreSQL suite covers
    // the real projection (candidate ordering, readiness flags, KProof bounds).
    async fn goldbach_candidates(&self) -> Result<Vec<GoldbachCandidate>, DataError> {
        Ok(Vec::new())
    }

    async fn goldbach_task_snapshot(
        &self,
        _task_id: &str,
    ) -> Result<Option<GoldbachTaskSnapshot>, DataError> {
        Ok(None)
    }
}

#[async_trait]
impl GoldbachEvidenceRepository for MockRepo {
    // Inert gateway evidence surface for mock tests; the real projections are
    // exercised against PostgreSQL 16 where the suite provides a database.
    async fn goldbach_credit_rows(
        &self,
        _task_id: &str,
    ) -> Result<Vec<GoldbachCreditRow>, DataError> {
        Ok(Vec::new())
    }

    async fn goldbach_task_exists(&self, _task_id: &str) -> Result<bool, DataError> {
        Ok(false)
    }

    async fn goldbach_certificate_row(
        &self,
        _task_id: &str,
    ) -> Result<Option<GoldbachCertificateRow>, DataError> {
        Ok(None)
    }

    async fn goldbach_certificate_artifact(
        &self,
        _snapshot: &GoldbachCertificateRow,
    ) -> Result<Option<Vec<u8>>, DataError> {
        Ok(None)
    }

    async fn goldbach_module_manifest(
        &self,
        _module_name: &str,
        _version_sha256: &str,
    ) -> Result<Option<GoldbachModuleManifest>, DataError> {
        Ok(None)
    }
}

#[async_trait]
impl TaskRepository for MockRepo {
    async fn task_summaries(
        &self,
        now: f64,
        filter: &TaskListFilter,
    ) -> Result<Vec<TaskSummaryRecord>, DataError> {
        self.read(|s| s.summaries(now, filter))
    }
    async fn get_task(&self, task_id: &str) -> Result<Option<TaskRecord>, DataError> {
        self.read(|s| s.tasks.iter().find(|t| t.task_id == task_id).cloned())
    }
    async fn task_failure_history(
        &self,
        task_id: &str,
        now: f64,
    ) -> Result<Vec<TaskFailureClassRecord>, DataError> {
        self.read(|s| s.failures(&s.nodes(task_id, now)))
    }
    async fn list_task_nodes(
        &self,
        task_id: &str,
        now: f64,
    ) -> Result<Vec<NodeSummaryRecord>, DataError> {
        self.read(|s| s.nodes(task_id, now))
    }

    async fn list_task_notes(
        &self,
        _task_id: &str,
        _limit: i64,
        _since_id: Option<i64>,
        _kind: Option<&str>,
        _node_id: Option<&str>,
    ) -> Result<(Vec<pm_domain::TaskNote>, i64), DataError> {
        Ok((Vec::new(), 0))
    }

    async fn note_node_task(&self, _node_id: &str) -> Result<Option<String>, DataError> {
        Ok(None)
    }
}
#[async_trait]
impl AuthRepository for MockRepo {
    async fn member_token(&self, token_hash: &str) -> Result<Option<MemberTokenRecord>, DataError> {
        self.read(|s| {
            s.tokens
                .get(token_hash)
                .filter(|(_, r)| r.is_none())
                .map(|(t, _)| t.clone())
        })
    }
    async fn github_policy(&self) -> Result<GitHubPolicyRecord, DataError> {
        self.read(|s| s.github_policy.clone())
    }
    async fn github_member(
        &self,
        member_id: &str,
    ) -> Result<Option<GitHubMemberRecord>, DataError> {
        self.read(|s| {
            s.github_members
                .iter()
                .find(|m| m.member_id.to_lowercase() == member_id.to_lowercase())
                .cloned()
        })
    }
    async fn github_session(
        &self,
        session_hash: &str,
        now: f64,
    ) -> Result<Option<GitHubSessionRecord>, DataError> {
        self.read(|s| {
            s.github_sessions
                .get(session_hash)
                .filter(|v| v.expires_at > now)
                .map(|v| GitHubSessionRecord {
                    member: s.member(v.github_id),
                    ..v.clone()
                })
        })
    }
    async fn github_device(
        &self,
        token_hash: &str,
    ) -> Result<Option<GitHubDeviceRecord>, DataError> {
        self.read(|s| {
            s.github_devices
                .get(token_hash)
                .map(|v| GitHubDeviceRecord {
                    member: s.member(v.github_id),
                    ..v.clone()
                })
        })
    }
    async fn prover_instance(
        &self,
        session_hash: &str,
    ) -> Result<Option<ProverInstanceRecord>, DataError> {
        self.read(|s| s.prover_instances.get(session_hash).cloned())
    }
}

#[async_trait]
impl MetricsRepository for MockRepo {
    async fn metrics_snapshot(&self) -> Result<DbMetricsSnapshot, DataError> {
        self.read(|s| s.metrics.clone())
    }
}
