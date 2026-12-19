//! In-memory mock repository for Phase 4 Slice 2 (`RuntimeSettingsRepository` &
//! `PlannerWriteRepository`).

use crate::{
    DataError, GoldbachCandidate, GoldbachCertificateRow, GoldbachCreditRow,
    GoldbachEvidenceRepository, GoldbachModuleManifest, GoldbachReadRepository,
    GoldbachTaskSnapshot, PlannerWriteRepository, RuntimeSettingsRepository,
};
use async_trait::async_trait;
use pm_domain::*;
use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

#[derive(Debug, Clone)]
pub struct MockPlannerNodeRow {
    pub node_id: String,
    pub task_id: String,
    pub parent_node_id: Option<String>,
    pub status: String,
    pub difficulty: String,
    pub min_tier: Option<String>,
    pub preferred_tier: Option<String>,
    pub planner_guidance: String,
    pub dispatch_paused: bool,
    pub pause_reason: String,
    pub pause_category: String,
    pub lease_epoch: i32,
}

#[derive(Debug, Clone)]
pub struct MockReplanProposalRow {
    pub proposal_id: String,
    pub task_id: String,
    pub target_node_id: String,
    pub status: String,
    pub reviewed_by: Option<String>,
    pub review_note: String,
    pub reviewed_at: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct MockDispatchEvent {
    pub node_id: String,
    pub actor: String,
    pub paused: bool,
    pub category: String,
    pub reason: String,
    pub created_at: f64,
}

#[derive(Default)]
pub struct MockPlannerState {
    pub runtime_settings: BTreeMap<String, RuntimeSettingRecord>,
    pub tasks: BTreeMap<String, TaskPolicyMetadata>,
    pub nodes: BTreeMap<String, MockPlannerNodeRow>,
    pub proposals: BTreeMap<String, MockReplanProposalRow>,
    pub dispatch_events: Vec<MockDispatchEvent>,
    /// `CreateTaskDbParams` handed to `create_root_task`, in call order.
    pub created_tasks: Vec<CreateTaskDbParams>,
}

#[derive(Clone, Default)]
pub struct MockPlannerRepo {
    state: Arc<RwLock<MockPlannerState>>,
}

impl MockPlannerRepo {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn seed(&self, f: impl FnOnce(&mut MockPlannerState)) {
        f(&mut self.state.write().expect("mock planner lock"));
    }

    pub fn inspect<R>(&self, f: impl FnOnce(&MockPlannerState) -> R) -> R {
        f(&self.state.read().expect("mock planner lock"))
    }
}

#[async_trait]
impl GoldbachReadRepository for MockPlannerRepo {
    // Inert gateway surface for planner-mock tests; the PostgreSQL suite
    // covers the real projection.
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
impl GoldbachEvidenceRepository for MockPlannerRepo {
    // Inert gateway evidence surface for planner-mock tests; the real
    // projections are exercised against PostgreSQL 16.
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
impl RuntimeSettingsRepository for MockPlannerRepo {
    async fn read_runtime_setting(
        &self,
        name: &str,
    ) -> Result<Option<RuntimeSettingRecord>, DataError> {
        let state = self.state.read().expect("mock planner lock");
        Ok(state.runtime_settings.get(name).cloned())
    }

    async fn read_runtime_settings(
        &self,
        names: &[&str],
    ) -> Result<BTreeMap<String, RuntimeSettingRecord>, DataError> {
        let state = self.state.read().expect("mock planner lock");
        let mut out = BTreeMap::new();
        for &n in names {
            if let Some(rec) = state.runtime_settings.get(n) {
                out.insert(n.to_string(), rec.clone());
            }
        }
        Ok(out)
    }

    async fn save_runtime_setting_cas(
        &self,
        name: &str,
        expected_version: i64,
        value_json: &str,
    ) -> Result<RuntimeSettingRecord, DataError> {
        let mut state = self.state.write().expect("mock planner lock");
        let current = state.runtime_settings.get(name).map_or(0, |r| r.version);
        if current != expected_version {
            return Err(DataError::Conflict("配置已更新，请重新载入后再保存".into()));
        }
        let rec = RuntimeSettingRecord {
            name: name.to_string(),
            value_json: value_json.to_string(),
            version: current + 1,
        };
        state.runtime_settings.insert(name.to_string(), rec.clone());
        Ok(rec)
    }
}

#[async_trait]
impl PlannerWriteRepository for MockPlannerRepo {
    async fn replan_node(
        &self,
        _actor: &PlannerActor,
        args: &serde_json::Value,
        _now: f64,
    ) -> Result<serde_json::Value, DomainError> {
        let node_id = args
            .get("node_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| DomainError::BadRequest("node_id is required".into()))?;
        let mut state = self.state.write().expect("mock planner lock");
        let node = state
            .nodes
            .get_mut(node_id)
            .ok_or_else(|| DomainError::NotFound(node_id.into()))?;
        if node.status == "PRUNED" {
            return Err(DomainError::Conflict("cannot replan a pruned node".into()));
        }
        node.status = "OPEN".into();
        Ok(
            serde_json::json!({"node_id": node_id, "version": node.lease_epoch + 1, "status": "OPEN"}),
        )
    }

    async fn review_count_counterexample(
        &self,
        _actor: &PlannerActor,
        args: &serde_json::Value,
        _now: f64,
    ) -> Result<serde_json::Value, DomainError> {
        let node_id = args
            .get("node_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| DomainError::BadRequest("node_id is required".into()))?;
        let failure_id = args
            .get("failure_id")
            .and_then(|v| v.as_i64())
            .ok_or_else(|| DomainError::BadRequest("failure_id is required".into()))?;
        let decision = args
            .get("decision")
            .and_then(|v| v.as_str())
            .ok_or_else(|| DomainError::BadRequest("decision is required".into()))?;
        if !matches!(decision, "confirm" | "dismiss") {
            return Err(DomainError::BadRequest(
                "decision must be confirm or dismiss".into(),
            ));
        }
        let mut state = self.state.write().expect("mock planner lock");
        let node = state
            .nodes
            .get_mut(node_id)
            .ok_or_else(|| DomainError::NotFound(node_id.into()))?;
        if decision == "confirm" {
            node.status = "NEEDS_REPLAN".into();
        }
        Ok(
            serde_json::json!({"node_id":node_id,"version":node.lease_epoch,"failure_id":failure_id,"disposition":if decision == "confirm" {"CONFIRMED"} else {"DISMISSED"},"status":node.status}),
        )
    }

    async fn goldbach_catalogue(&self) -> Result<GoldbachCatalogue, DomainError> {
        Ok(self.inspect(|state| {
            state
                .nodes
                .values()
                .filter(|node| node.parent_node_id.is_none() && node.task_id.starts_with("L-"))
                .filter_map(|node| {
                    let task = state.tasks.get(&node.task_id)?;
                    let entry = GoldbachCatalogueEntry::from_task(
                        node.node_id.clone(),
                        task.dispatch_enabled,
                        task.priority,
                        task.tags.clone(),
                    );
                    Some((node.task_id.clone(), entry))
                })
                .collect()
        }))
    }

    async fn create_root_task(
        &self,
        params: &CreateTaskDbParams,
    ) -> Result<TaskPolicyMetadata, DomainError> {
        let mut state = self.state.write().expect("mock planner lock");
        if state.tasks.contains_key(&params.task_id) {
            return Err(DomainError::Conflict(format!(
                "duplicate task_id: {}",
                params.task_id
            )));
        }
        if state.nodes.contains_key(&params.root_node_id) {
            return Err(DomainError::Conflict(format!(
                "duplicate node_id: {}",
                params.root_node_id
            )));
        }
        let meta = TaskPolicyMetadata {
            task_id: params.task_id.clone(),
            module_name: params.module_name.clone(),
            status: "ACTIVE".into(),
            backend: params.backend.clone(),
            owner_planner: params.owner_planner.clone(),
            co_planners: params.co_planners.clone(),
            priority: params.priority,
            tags: params.tags.clone(),
            dispatch_enabled: params.dispatch_enabled,
        };
        state.tasks.insert(params.task_id.clone(), meta.clone());
        state.created_tasks.push(params.clone());
        state.nodes.insert(
            params.root_node_id.clone(),
            MockPlannerNodeRow {
                node_id: params.root_node_id.clone(),
                task_id: params.task_id.clone(),
                parent_node_id: None,
                status: "OPEN".into(),
                difficulty: "normal".into(),
                min_tier: None,
                preferred_tier: None,
                planner_guidance: String::new(),
                dispatch_paused: false,
                pause_reason: String::new(),
                pause_category: String::new(),
                lease_epoch: 0,
            },
        );
        Ok(meta)
    }

    async fn update_task_policy(
        &self,
        params: &UpdateTaskPolicyDbParams,
    ) -> Result<TaskPolicyMetadata, DomainError> {
        let mut state = self.state.write().expect("mock planner lock");
        let task = state
            .tasks
            .get_mut(&params.task_id)
            .ok_or_else(|| DomainError::NotFound(params.task_id.clone()))?;
        let change_members = params.owner_planner.is_some() || params.co_planners.is_some();
        check_can_manage_task(
            &params.actor,
            task.owner_planner.as_deref(),
            &task.co_planners,
            change_members,
        )?;
        if let Some(expected_tags) = &params.expected_tags {
            let current_non_pause: Vec<String> = task
                .tags
                .iter()
                .filter(|t| t.as_str() != CATALOGUE_PAUSE_TAG)
                .cloned()
                .collect();
            if &current_non_pause != expected_tags {
                return Err(DomainError::Conflict(
                    "task tags changed during catalogue sync".into(),
                ));
            }
        }
        if let Some(p) = params.priority {
            task.priority = p;
        }
        if params.tags.is_some() || params.catalogue_paused.is_some() {
            task.tags = compute_updated_task_tags(
                &params.actor.role,
                &params.task_id,
                &task.tags,
                params.tags.as_deref(),
                params.catalogue_paused,
            )?;
        }
        if let Some(co) = &params.co_planners {
            task.co_planners = co.clone();
        }
        if let Some(d) = params.dispatch_enabled {
            task.dispatch_enabled = d;
        }
        if let Some(o) = &params.owner_planner {
            task.owner_planner = o.clone();
        }
        Ok(task.clone())
    }

    async fn set_node_guidance(
        &self,
        actor: &PlannerActor,
        node_id: &str,
        guidance: &str,
    ) -> Result<SetNodeGuidanceResult, DomainError> {
        let mut state = self.state.write().expect("mock planner lock");
        let task_id = state
            .nodes
            .get(node_id)
            .map(|n| n.task_id.clone())
            .ok_or_else(|| DomainError::NotFound(node_id.to_string()))?;
        let task = state
            .tasks
            .get(&task_id)
            .ok_or(DomainError::NotFound(task_id))?;
        check_can_manage_task(
            actor,
            task.owner_planner.as_deref(),
            &task.co_planners,
            false,
        )?;
        let node = state.nodes.get_mut(node_id).unwrap();
        node.planner_guidance = guidance.to_string();
        Ok(SetNodeGuidanceResult {
            node_id: node_id.to_string(),
            planner_guidance: guidance.to_string(),
        })
    }

    async fn set_node_routing(
        &self,
        params: &SetNodeRoutingDbParams,
    ) -> Result<SetNodeRoutingResult, DomainError> {
        let mut state = self.state.write().expect("mock planner lock");
        let task_id = state
            .nodes
            .get(&params.node_id)
            .map(|n| n.task_id.clone())
            .ok_or_else(|| DomainError::NotFound(params.node_id.clone()))?;
        let task = state
            .tasks
            .get(&task_id)
            .ok_or(DomainError::NotFound(task_id))?;
        check_can_manage_task(
            &params.actor,
            task.owner_planner.as_deref(),
            &task.co_planners,
            false,
        )?;
        let node = state.nodes.get_mut(&params.node_id).unwrap();
        if let Some(diff) = &params.difficulty {
            node.difficulty = diff.clone();
        }
        if let Some(min_tier) = &params.min_tier {
            node.min_tier = min_tier.clone();
        }
        if let Some(pref_tier) = &params.preferred_tier {
            node.preferred_tier = pref_tier.clone();
        }
        Ok(SetNodeRoutingResult {
            node_id: params.node_id.clone(),
            difficulty: node.difficulty.clone(),
            min_tier: node.min_tier.clone(),
            preferred_tier: node.preferred_tier.clone(),
        })
    }

    async fn set_node_dispatch(
        &self,
        params: &SetNodeDispatchDbParams,
    ) -> Result<SetNodeDispatchResult, DomainError> {
        let mut state = self.state.write().expect("mock planner lock");
        let mut sorted_ids = params.node_ids.clone();
        sorted_ids.sort();
        sorted_ids.dedup();
        for nid in &sorted_ids {
            let task_id = state
                .nodes
                .get(nid)
                .map(|n| n.task_id.clone())
                .ok_or_else(|| DomainError::NotFound(nid.clone()))?;
            let task = state
                .tasks
                .get(&task_id)
                .ok_or(DomainError::NotFound(task_id))?;
            check_can_manage_task(
                &params.actor,
                task.owner_planner.as_deref(),
                &task.co_planners,
                false,
            )?;
        }
        let mut released = Vec::new();
        for nid in &sorted_ids {
            let node = state.nodes.get_mut(nid).unwrap();
            if params.paused && params.force_release && node.status == "LEASED" {
                node.status = "OPEN".into();
                released.push(nid.clone());
            }
            node.dispatch_paused = params.paused;
            node.pause_reason = if params.paused {
                params.reason.clone()
            } else {
                String::new()
            };
            node.pause_category = if params.paused {
                params.category.clone()
            } else {
                String::new()
            };
            state.dispatch_events.push(MockDispatchEvent {
                node_id: nid.clone(),
                actor: params.actor_label.clone(),
                paused: params.paused,
                category: params.category.clone(),
                reason: params.reason.clone(),
                created_at: params.now,
            });
        }
        Ok(SetNodeDispatchResult {
            node_ids: sorted_ids,
            paused: params.paused,
            force_released: !released.is_empty(),
            released_node_ids: released,
        })
    }

    async fn force_release_node(
        &self,
        actor: &PlannerActor,
        node_id: &str,
        reason: &str,
        _now: f64,
    ) -> Result<ForceReleaseNodeResult, DomainError> {
        let mut state = self.state.write().expect("mock planner lock");
        let task_id = state
            .nodes
            .get(node_id)
            .map(|n| n.task_id.clone())
            .ok_or_else(|| DomainError::NotFound(node_id.to_string()))?;
        let task = state
            .tasks
            .get(&task_id)
            .ok_or(DomainError::NotFound(task_id))?;
        check_can_manage_task(
            actor,
            task.owner_planner.as_deref(),
            &task.co_planners,
            false,
        )?;
        let node = state.nodes.get_mut(node_id).unwrap();
        if node.status != "LEASED" {
            return Err(DomainError::BadRequest("node is not leased".into()));
        }
        node.status = "OPEN".into();
        Ok(ForceReleaseNodeResult {
            node_id: node_id.to_string(),
            status: "OPEN".into(),
            released: true,
            reason: reason.to_string(),
        })
    }

    async fn resolve_failure_aggregate(
        &self,
        _actor: &PlannerActor,
        aggregate_id: i64,
        reason: &str,
        _now: f64,
    ) -> Result<ResolveFailureAggregateResult, DomainError> {
        Ok(ResolveFailureAggregateResult {
            aggregate_id,
            status: "RESOLVED".into(),
            reason: reason.into(),
            resumed_node_ids: Vec::new(),
            skipped_manual_pause_ids: Vec::new(),
        })
    }

    async fn node_task_id(&self, node_id: &str) -> Result<Option<String>, DomainError> {
        let state = self.state.read().expect("mock planner lock");
        Ok(state.nodes.get(node_id).map(|n| n.task_id.clone()))
    }

    async fn reject_replan_proposal(
        &self,
        actor: &PlannerActor,
        proposal_id: &str,
        reviewer: &str,
        review_note: &str,
        now: f64,
    ) -> Result<RejectReplanProposalResult, DomainError> {
        let mut state = self.state.write().expect("mock planner lock");
        let task_id = state
            .proposals
            .get(proposal_id)
            .map(|p| p.task_id.clone())
            .ok_or_else(|| DomainError::NotFound(proposal_id.to_string()))?;
        let task = state
            .tasks
            .get(&task_id)
            .ok_or(DomainError::NotFound(task_id))?;
        check_can_manage_task(
            actor,
            task.owner_planner.as_deref(),
            &task.co_planners,
            false,
        )?;
        let prop = state.proposals.get_mut(proposal_id).unwrap();
        if prop.status != "PENDING" {
            return Err(DomainError::Conflict(format!(
                "replan proposal is no longer pending (current status: {})",
                prop.status
            )));
        }
        prop.status = "REJECTED".into();
        prop.reviewed_by = Some(reviewer.to_string());
        prop.review_note = review_note.to_string();
        prop.reviewed_at = Some(now);
        Ok(RejectReplanProposalResult {
            proposal_id: prop.proposal_id.clone(),
            task_id: prop.task_id.clone(),
            target_node_id: prop.target_node_id.clone(),
            status: "REJECTED".into(),
            reviewed_by: reviewer.to_string(),
            review_note: review_note.to_string(),
            reviewed_at: now,
        })
    }
}
