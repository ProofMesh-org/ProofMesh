//! In-memory mock repository for Phase 4 Slice 2 (`PgRuntimeSettingsRepository` &
//! `PlannerWriteRepository`).

use crate::{DataError, PgRuntimeSettingsRepository, PlannerWriteRepository};
use async_trait::async_trait;
use pm_domain::*;
use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

#[derive(Debug, Clone)]
pub struct MockPlannerNodeRow {
    pub node_id: String,
    pub task_id: String,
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
    pub runtime_settings: BTreeMap<String, PgRuntimeSettingRecord>,
    pub tasks: BTreeMap<String, TaskPolicyMetadata>,
    pub nodes: BTreeMap<String, MockPlannerNodeRow>,
    pub proposals: BTreeMap<String, MockReplanProposalRow>,
    pub dispatch_events: Vec<MockDispatchEvent>,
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
impl PgRuntimeSettingsRepository for MockPlannerRepo {
    async fn read_runtime_setting(
        &self,
        name: &str,
    ) -> Result<Option<PgRuntimeSettingRecord>, DataError> {
        let state = self.state.read().expect("mock planner lock");
        Ok(state.runtime_settings.get(name).cloned())
    }

    async fn read_runtime_settings(
        &self,
        names: &[&str],
    ) -> Result<BTreeMap<String, PgRuntimeSettingRecord>, DataError> {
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
    ) -> Result<PgRuntimeSettingRecord, DataError> {
        let mut state = self.state.write().expect("mock planner lock");
        let current = state.runtime_settings.get(name).map_or(0, |r| r.version);
        if current != expected_version {
            return Err(DataError::Conflict("配置已更新，请重新载入后再保存".into()));
        }
        let rec = PgRuntimeSettingRecord {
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
    async fn get_task_ownership(
        &self,
        task_id: &str,
    ) -> Result<Option<TaskOwnershipRecord>, DataError> {
        let state = self.state.read().expect("mock planner lock");
        Ok(state.tasks.get(task_id).map(|t| TaskOwnershipRecord {
            task_id: t.task_id.clone(),
            owner_planner: t.owner_planner.clone(),
            co_planners: t.co_planners.clone(),
            tags: t.tags.clone(),
        }))
    }

    async fn get_node_ownership(
        &self,
        node_id: &str,
    ) -> Result<Option<NodeOwnershipRecord>, DataError> {
        let state = self.state.read().expect("mock planner lock");
        let Some(node) = state.nodes.get(node_id) else {
            return Ok(None);
        };
        let Some(task) = state.tasks.get(&node.task_id) else {
            return Ok(None);
        };
        Ok(Some(NodeOwnershipRecord {
            node_id: node.node_id.clone(),
            task_id: node.task_id.clone(),
            status: node.status.clone(),
            difficulty: node.difficulty.clone(),
            min_tier: node.min_tier.clone(),
            preferred_tier: node.preferred_tier.clone(),
            owner_planner: task.owner_planner.clone(),
            co_planners: task.co_planners.clone(),
        }))
    }

    async fn create_root_task(
        &self,
        params: &CreateTaskDbParams,
    ) -> Result<TaskPolicyMetadata, DataError> {
        let mut state = self.state.write().expect("mock planner lock");
        if state.tasks.contains_key(&params.task_id) {
            return Err(DataError::Conflict(format!(
                "duplicate task_id: {}",
                params.task_id
            )));
        }
        if state.nodes.contains_key(&params.root_node_id) {
            return Err(DataError::Conflict(format!(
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
        state.nodes.insert(
            params.root_node_id.clone(),
            MockPlannerNodeRow {
                node_id: params.root_node_id.clone(),
                task_id: params.task_id.clone(),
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
    ) -> Result<TaskPolicyMetadata, DataError> {
        let mut state = self.state.write().expect("mock planner lock");
        let task = state
            .tasks
            .get_mut(&params.task_id)
            .ok_or_else(|| DataError::NotFound(params.task_id.clone()))?;
        if let Some(expected_tags) = &params.expected_tags {
            let current_non_pause: Vec<String> = task
                .tags
                .iter()
                .filter(|t| t.as_str() != CATALOGUE_PAUSE_TAG)
                .cloned()
                .collect();
            if &current_non_pause != expected_tags {
                return Err(DataError::Conflict(
                    "task tags changed during catalogue sync".into(),
                ));
            }
        }
        if let Some(p) = params.priority {
            task.priority = p;
        }
        if let Some(t) = &params.tags {
            task.tags = t.clone();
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
        node_id: &str,
        guidance: &str,
    ) -> Result<SetNodeGuidanceResult, DataError> {
        let mut state = self.state.write().expect("mock planner lock");
        let node = state
            .nodes
            .get_mut(node_id)
            .ok_or_else(|| DataError::NotFound(node_id.to_string()))?;
        node.planner_guidance = guidance.to_string();
        Ok(SetNodeGuidanceResult {
            node_id: node_id.to_string(),
            planner_guidance: guidance.to_string(),
        })
    }

    async fn set_node_routing(
        &self,
        params: &SetNodeRoutingDbParams,
    ) -> Result<SetNodeRoutingResult, DataError> {
        let mut state = self.state.write().expect("mock planner lock");
        let node = state
            .nodes
            .get_mut(&params.node_id)
            .ok_or_else(|| DataError::NotFound(params.node_id.clone()))?;
        node.difficulty = params.difficulty.clone();
        node.min_tier = params.min_tier.clone();
        node.preferred_tier = params.preferred_tier.clone();
        Ok(SetNodeRoutingResult {
            node_id: params.node_id.clone(),
            difficulty: params.difficulty.clone(),
            min_tier: params.min_tier.clone(),
            preferred_tier: params.preferred_tier.clone(),
        })
    }

    async fn set_node_dispatch(
        &self,
        params: &SetNodeDispatchDbParams,
    ) -> Result<SetNodeDispatchResult, DataError> {
        let mut state = self.state.write().expect("mock planner lock");
        for nid in &params.node_ids {
            if !state.nodes.contains_key(nid) {
                return Err(DataError::NotFound(nid.clone()));
            }
        }
        let mut released = Vec::new();
        for nid in &params.node_ids {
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
                actor: params.actor.clone(),
                paused: params.paused,
                category: params.category.clone(),
                reason: params.reason.clone(),
                created_at: params.now,
            });
        }
        Ok(SetNodeDispatchResult {
            node_ids: params.node_ids.clone(),
            paused: params.paused,
            force_released: !released.is_empty(),
            released_node_ids: released,
        })
    }

    async fn force_release_node(
        &self,
        node_id: &str,
        reason: &str,
        _now: f64,
    ) -> Result<ForceReleaseNodeResult, DataError> {
        let mut state = self.state.write().expect("mock planner lock");
        let node = state
            .nodes
            .get_mut(node_id)
            .ok_or_else(|| DataError::NotFound(node_id.to_string()))?;
        if node.status != "LEASED" {
            return Err(DataError::Conflict("node is not leased".into()));
        }
        node.status = "OPEN".into();
        Ok(ForceReleaseNodeResult {
            node_id: node_id.to_string(),
            status: "OPEN".into(),
            released: true,
            reason: reason.to_string(),
        })
    }

    async fn reject_replan_proposal(
        &self,
        proposal_id: &str,
        reviewer: &str,
        review_note: &str,
        now: f64,
    ) -> Result<RejectReplanProposalResult, DataError> {
        let mut state = self.state.write().expect("mock planner lock");
        let prop = state
            .proposals
            .get_mut(proposal_id)
            .ok_or_else(|| DataError::NotFound(proposal_id.to_string()))?;
        if prop.status != "PENDING" {
            return Err(DataError::NotFound(format!(
                "pending replan proposal not found: {proposal_id}"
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
