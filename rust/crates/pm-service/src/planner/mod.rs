//! Phase 4 Slice 2 services for PG 16 `runtime_settings` (#336) and Planner write operations.
//!
//! Strictly free of SQL and HTTP dependencies; orchestrates domain rules exclusively
//! through `pm-data` repository traits.

use pm_data::{DataError, PlannerWriteRepository, RuntimeSettingsRepository, TaskRepository};
use pm_domain::*;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

mod release;
pub use release::expected_release_epoch;

// ---------------------------------------------------------------------------
// 1. Operator settings service (`runtime_settings`)
// ---------------------------------------------------------------------------

/// Operator controls in `runtime_settings`.
const PLANNER_CAN_CREATE_TASKS: &str = "planner_can_create_tasks";

pub struct AdminSettingsService<R> {
    repo: R,
    startup: bool,
    quota: Option<ActiveLeaseQuota>,
}

impl<R: RuntimeSettingsRepository> AdminSettingsService<R> {
    pub fn new(repo: R, planner_can_create_tasks: bool) -> Self {
        Self {
            repo,
            startup: planner_can_create_tasks,
            quota: None,
        }
    }

    pub fn with_quota(mut self, startup: ActiveLeaseQuota) -> Self {
        self.quota = Some(startup);
        self
    }

    pub async fn lease_quota(&self) -> Result<ActiveLeaseQuota, DomainError> {
        let startup = self
            .quota
            .ok_or_else(|| DomainError::Internal("member quota disabled".into()))?;
        let row = self
            .repo
            .read_runtime_setting(ACTIVE_LEASE_QUOTA)
            .await
            .map_err(DataError::into_domain)?;
        Ok(setting(row.as_ref(), startup)?.value)
    }

    pub async fn planner_permission(&self) -> Result<VersionedSetting<bool>, DomainError> {
        planner_permission(&self.repo, self.startup).await
    }

    pub async fn list_settings(&self) -> Result<BTreeMap<String, AdminSetting>, DomainError> {
        let mut names = vec![PLANNER_CAN_CREATE_TASKS];
        let quota = self.quota;
        if quota.is_some() {
            names.push(ACTIVE_LEASE_QUOTA);
        }
        let rows = self
            .repo
            .read_runtime_settings(&names)
            .await
            .map_err(DataError::into_domain)?;
        let planner = setting(rows.get(PLANNER_CAN_CREATE_TASKS), self.startup)?;
        let mut items = BTreeMap::from([(
            PLANNER_CAN_CREATE_TASKS.into(),
            AdminSetting::Planner(planner),
        )]);
        if let Some(startup) = quota {
            let current = setting(rows.get(ACTIVE_LEASE_QUOTA), startup)?;
            items.insert(ACTIVE_LEASE_QUOTA.into(), AdminSetting::LeaseQuota(current));
        }
        Ok(items)
    }

    pub async fn set(
        &self,
        name: &str,
        expected: i64,
        value: &Value,
    ) -> Result<AdminSetting, DomainError> {
        let invalid =
            || DomainError::BadRequest("unknown operator setting or invalid version".into());
        if expected < 0 {
            return Err(invalid());
        }
        match name {
            PLANNER_CAN_CREATE_TASKS => self
                .save(
                    name,
                    expected,
                    value,
                    self.startup,
                    "planner_can_create_tasks requires a boolean",
                )
                .await
                .map(AdminSetting::Planner),
            ACTIVE_LEASE_QUOTA => {
                let startup = self.quota.ok_or_else(invalid)?;
                let invalid_value = concat!(
                    "active_lease_quota requires coefficient (0..1000000, up to 6 decimals), ",
                    "base and cap (integers 1..1000000)"
                );
                self.save(name, expected, value, startup, invalid_value)
                    .await
                    .map(AdminSetting::LeaseQuota)
            }
            _ => Err(invalid()),
        }
    }

    async fn save<T: serde::de::DeserializeOwned + Copy>(
        &self,
        name: &str,
        expected: i64,
        value: &Value,
        startup: T,
        invalid: &str,
    ) -> Result<VersionedSetting<T>, DomainError> {
        // Parse the whole replacement before writing. Neither member scores
        // nor fields from another setting can become part of the persisted row.
        let parsed: Option<T> = serde_json::from_value(value.clone())
            .map_err(|_| DomainError::BadRequest(invalid.into()))?;
        if parsed.is_none() {
            let row = self
                .repo
                .read_runtime_setting(name)
                .await
                .map_err(DataError::into_domain)?;
            let current = setting(row.as_ref(), startup)?;
            if current.version == expected && !current.overridden {
                return Ok(current);
            }
        }
        // JSON null restores the startup value without discarding the generation.
        let record = self
            .repo
            .save_runtime_setting_cas(name, expected, &value.to_string())
            .await
            .map_err(DataError::into_domain)?;
        setting(Some(&record), startup)
    }
}

fn setting<T: serde::de::DeserializeOwned + Copy>(
    row: Option<&RuntimeSettingRecord>,
    startup: T,
) -> Result<VersionedSetting<T>, DomainError> {
    let value = match row {
        Some(row) => serde_json::from_str::<Option<T>>(&row.value_json)
            .map_err(|_| DomainError::Internal(format!("invalid stored {}", row.name)))?,
        None => None,
    };
    Ok(VersionedSetting {
        value: value.unwrap_or(startup),
        startup,
        overridden: value.is_some(),
        version: row.map_or(0, |r| r.version),
    })
}

async fn planner_permission<R: RuntimeSettingsRepository>(
    repo: &R,
    startup: bool,
) -> Result<VersionedSetting<bool>, DomainError> {
    let row = repo
        .read_runtime_setting(PLANNER_CAN_CREATE_TASKS)
        .await
        .map_err(DataError::into_domain)?;
    setting(row.as_ref(), startup)
}

// ---------------------------------------------------------------------------
// 2. Planner write service (service.py Planner control-plane mutations)
// ---------------------------------------------------------------------------

/// Generate a CSPRNG-backed entity identifier (`"{prefix}_{32-hex}"`) matching
/// Python `f"{prefix}_{uuid.uuid4().hex}"`.
pub fn generate_entity_id(prefix: &str) -> Result<String, DomainError> {
    let mut bytes = [0_u8; 16];
    getrandom::getrandom(&mut bytes)
        .map_err(|e| DomainError::Internal(format!("random id generation failed: {e}")))?;
    Ok(format!("{prefix}_{}", hex::encode(bytes)))
}

#[derive(Clone)]
pub struct PlannerWriteService<R> {
    repo: R,
    planner_can_create_tasks: bool,
    external_verifier: Option<Arc<dyn crate::verifier::ExternalVerifierRuntime>>,
}

fn normalize_co_planners(list: &[String]) -> Result<Vec<String>, DomainError> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for raw in list {
        let id = validate_planner_member_id(raw)?;
        if seen.insert(id.clone()) {
            out.push(id);
        }
    }
    if out.len() > 32 {
        return Err(DomainError::BadRequest(
            "at most 32 co_planners allowed".into(),
        ));
    }
    Ok(out)
}

impl<R: PlannerWriteRepository> PlannerWriteService<R> {
    pub fn new(repo: R) -> Self {
        Self {
            repo,
            planner_can_create_tasks: true,
            external_verifier: None,
        }
    }

    pub fn with_planner_can_create_tasks(mut self, allowed: bool) -> Self {
        self.planner_can_create_tasks = allowed;
        self
    }

    pub async fn task_credits(&self, task_id: &str) -> Result<Value, DomainError>
    where
        R: TaskRepository,
    {
        task_credits(&self.repo, task_id).await
    }

    pub fn with_external_verifier(
        mut self,
        verifier: Arc<dyn crate::verifier::ExternalVerifierRuntime>,
    ) -> Self {
        self.external_verifier = Some(verifier);
        self
    }

    pub fn with_external_verifier_opt(
        mut self,
        verifier: Option<Arc<dyn crate::verifier::ExternalVerifierRuntime>>,
    ) -> Self {
        self.external_verifier = verifier;
        self
    }

    pub async fn create_task(
        &self,
        actor: &PlannerActor,
        input: CreateTaskInput,
    ) -> Result<TaskPolicyMetadata, DomainError>
    where
        R: RuntimeSettingsRepository,
    {
        if !matches!(actor.role.as_str(), "planner" | "admin") {
            return Err(DomainError::Forbidden("planner role required".into()));
        }
        if actor.role == "planner"
            && actor.member_id.is_some()
            && !planner_permission(&self.repo, self.planner_can_create_tasks)
                .await?
                .value
        {
            return Err(DomainError::Forbidden(
                "planner task creation disabled by host".into(),
            ));
        }
        let owner_planner = if actor.role == "planner" {
            if let Some(member) = actor.member_id.as_deref() {
                let canonical_member = validate_planner_member_id(member)?;
                if let Some(requested) = input.owner_planner.as_deref() {
                    let validated = validate_planner_member_id(requested)?;
                    if !validated.eq_ignore_ascii_case(&canonical_member) {
                        return Err(DomainError::Forbidden(
                            "named planner cannot assign owner_planner to another member".into(),
                        ));
                    }
                }
                Some(canonical_member)
            } else {
                input
                    .owner_planner
                    .as_deref()
                    .map(validate_planner_member_id)
                    .transpose()?
            }
        } else {
            input
                .owner_planner
                .as_deref()
                .map(validate_planner_member_id)
                .transpose()?
        };
        let co_planners = normalize_co_planners(&input.co_planners)?;

        let task_id = validate_entity_id("task_id", &input.task_id)?;
        let root_node_id = validate_entity_id("root_node_id", &input.root_node_id)?;
        let module_name = validate_module_name(&input.module_name)?;
        let backend = validate_task_backend(&input.backend)?;
        let priority = validate_task_priority(input.priority)?;
        if input.frozen_statement.trim().is_empty() {
            return Err(DomainError::BadRequest(
                "frozen_statement must not be empty".into(),
            ));
        }
        // The contract checks a shared prelude through the task's verification backend
        // before storing it. This control plane cannot run that check, so fail closed
        // instead of persisting unchecked Lean declarations.
        if !input.shared_prelude.trim().is_empty() {
            return Err(DomainError::BadRequest(
                "shared_prelude requires an upstream that checks it through the task's \
                 verification backend before storing it"
                    .into(),
            ));
        }
        let tags = compute_updated_task_tags(&[], Some(&input.tags))?;
        let mut validated_imports = Vec::with_capacity(input.imports.len());
        let mut permitted = BTreeSet::new();
        for raw in &input.imports {
            let m = validate_import_module(raw)?;
            permitted.insert(m.clone());
            validated_imports.push(m);
        }
        if let Some(extra) = &input.allowed_imports {
            for raw in extra {
                let m = validate_import_module(raw)?;
                permitted.insert(m);
            }
        }

        let params = CreateTaskDbParams {
            task_id,
            root_node_id,
            module_name,
            frozen_statement: input.frozen_statement,
            imports: validated_imports,
            backend,
            allowed_imports: permitted.into_iter().collect(),
            // The guard above rejects every non-blank prelude, and downstream SQL compares
            // `tasks.shared_prelude` against the exact empty string, so normalize a blank
            // input instead of storing it verbatim.
            shared_prelude: String::new(),
            owner_planner,
            co_planners,
            priority,
            tags,
            dispatch_enabled: input.dispatch_enabled,
        };
        self.repo.create_root_task(&params).await
    }

    pub async fn update_task_policy(
        &self,
        actor: &PlannerActor,
        input: UpdateTaskPolicyInput,
    ) -> Result<TaskPolicyMetadata, DomainError> {
        if input.expected_tags.is_some() && input.tags.is_none() {
            return Err(DomainError::BadRequest(
                "expected_tags requires a tag update".into(),
            ));
        }
        if input.expected_co_planners.is_some() && input.co_planners.is_none() {
            return Err(DomainError::BadRequest(
                "expected_co_planners requires a co_planners update".into(),
            ));
        }
        let priority = match input.priority {
            Some(p) => Some(validate_task_priority(p)?),
            None => None,
        };
        let co_planners = input
            .co_planners
            .as_deref()
            .map(normalize_co_planners)
            .transpose()?;
        let expected_co_planners = input
            .expected_co_planners
            .as_deref()
            .map(normalize_co_planners)
            .transpose()?;
        let owner_planner = match &input.owner_planner {
            None => None,
            Some(None) => Some(None),
            Some(Some(o)) => Some(Some(validate_planner_member_id(o)?)),
        };

        let params = UpdateTaskPolicyDbParams {
            actor: actor.clone(),
            task_id: input.task_id,
            priority,
            tags: input.tags,
            expected_tags: input.expected_tags,
            co_planners,
            expected_co_planners,
            dispatch_enabled: input.dispatch_enabled,
            owner_planner,
        };
        self.repo.update_task_policy(&params).await
    }

    /// Verify that `node_id` exists and belongs to `task_id`, matching
    /// `proofmesh/server.py:1362-1364` (`404` when missing or mismatched).
    pub async fn verify_node_in_task(
        &self,
        task_id: &str,
        node_id: &str,
    ) -> Result<(), DomainError> {
        match self.repo.node_task_id(node_id).await? {
            Some(actual) if actual == task_id => Ok(()),
            _ => Err(DomainError::NotFound(node_id.to_string())),
        }
    }

    pub async fn set_node_guidance(
        &self,
        actor: &PlannerActor,
        node_id: &str,
        guidance: &str,
        expected: Option<&pm_domain::GuidanceBaseline>,
    ) -> Result<SetNodeGuidanceResult, DomainError> {
        if guidance.len() > 4096 {
            return Err(DomainError::BadRequest(
                "invalid guidance (maximum 4096 bytes)".into(),
            ));
        }
        let cleaned = clean_planner_text(guidance);
        self.repo
            .set_node_guidance(actor, node_id, &cleaned, expected)
            .await
    }

    pub async fn set_node_routing(
        &self,
        actor: &PlannerActor,
        input: SetNodeRoutingInput,
    ) -> Result<SetNodeRoutingResult, DomainError> {
        let difficulty = match input.difficulty.as_deref() {
            None => None,
            Some(d) => Some(validate_node_difficulty(d)?),
        };
        let min_tier = match &input.min_tier {
            None => None,
            Some(opt) => Some(validate_model_tier("min_tier", opt.as_deref())?),
        };
        let preferred_tier = match &input.preferred_tier {
            None => None,
            Some(opt) => Some(validate_model_tier("preferred_tier", opt.as_deref())?),
        };

        self.repo
            .set_node_routing(&SetNodeRoutingDbParams {
                actor: actor.clone(),
                node_id: input.node_id,
                difficulty,
                min_tier,
                preferred_tier,
            })
            .await
    }

    pub async fn set_node_dispatch(
        &self,
        actor: &PlannerActor,
        input: SetNodeDispatchInput,
        now: f64,
    ) -> Result<SetNodeDispatchResult, DomainError> {
        let mut unique_ids = Vec::new();
        let mut seen = BTreeSet::new();
        for raw in &input.node_ids {
            let id = validate_entity_id("node_id", raw)?;
            if seen.insert(id.clone()) {
                unique_ids.push(id);
            }
        }
        if unique_ids.is_empty() || unique_ids.len() > 50 {
            return Err(DomainError::BadRequest("provide 1 to 50 node IDs".into()));
        }
        let category = validate_pause_category(&input.category)?;
        if input.reason.len() > 512 {
            return Err(DomainError::BadRequest(
                "invalid reason (maximum 512 bytes)".into(),
            ));
        }
        let reason = clean_planner_text(&input.reason);
        let actor_label = actor
            .member_id
            .clone()
            .unwrap_or_else(|| actor.role.clone());
        self.repo
            .set_node_dispatch(&SetNodeDispatchDbParams {
                actor: actor.clone(),
                node_ids: unique_ids,
                paused: input.paused,
                reason,
                category,
                force_release: input.force_release,
                expected_lease_epoch: input.expected_lease_epoch,
                actor_label,
                now,
            })
            .await
    }

    pub async fn force_release_node(
        &self,
        actor: &PlannerActor,
        node_id: &str,
        reason: &str,
        expected_lease_epoch: Option<i32>,
        now: f64,
    ) -> Result<ForceReleaseNodeResult, DomainError> {
        if reason.len() > 4096 {
            return Err(DomainError::BadRequest(
                "invalid reason (maximum 4096 bytes)".into(),
            ));
        }
        self.repo
            .force_release_node(actor, node_id, reason, expected_lease_epoch, now)
            .await
    }

    pub async fn resolve_failure_aggregate(
        &self,
        actor: &PlannerActor,
        aggregate_id: i64,
        reason: &str,
        now: f64,
    ) -> Result<ResolveFailureAggregateResult, DomainError> {
        if aggregate_id < 1 {
            return Err(DomainError::BadRequest(
                "aggregate_id must be positive".into(),
            ));
        }
        if reason.len() > 512 {
            return Err(DomainError::BadRequest(
                "invalid reason (maximum 512 bytes)".into(),
            ));
        }
        self.repo
            .resolve_failure_aggregate(actor, aggregate_id, &clean_planner_text(reason), now)
            .await
    }

    pub async fn reject_replan_proposal(
        &self,
        actor: &PlannerActor,
        input: RejectReplanProposalInput,
        now: f64,
    ) -> Result<RejectReplanProposalResult, DomainError> {
        if !matches!(actor.role.as_str(), "planner" | "admin") {
            return Err(DomainError::Forbidden("planner role required".into()));
        }
        if input.review_note.len() > 1024 {
            return Err(DomainError::BadRequest(
                "invalid review_note (maximum 1024 bytes)".into(),
            ));
        }
        if input.small_case.len() > 2048 {
            return Err(DomainError::BadRequest(
                "invalid small_case (maximum 2048 bytes)".into(),
            ));
        }
        if input.counterexample.len() > 2048 {
            return Err(DomainError::BadRequest(
                "invalid counterexample (maximum 2048 bytes)".into(),
            ));
        }
        if [&input.review_note, &input.small_case, &input.counterexample]
            .into_iter()
            .any(|s| contains_proofmesh_secret(s))
        {
            return Err(DomainError::BadRequest(
                "submitted text contains a ProofMesh credential".into(),
            ));
        }
        let note = clean_planner_text(&input.review_note).trim().to_string();
        let small = clean_planner_text(&input.small_case).trim().to_string();
        let ce = clean_planner_text(&input.counterexample).trim().to_string();
        let combined = if !small.is_empty() || !ce.is_empty() {
            if note.is_empty() {
                return Err(DomainError::BadRequest(
                    "review_note must explain the disposition of the evidence".into(),
                ));
            }
            let mut parts = Vec::new();
            if !small.is_empty() {
                parts.push(format!("Small-case check: {small}"));
            }
            if !ce.is_empty() {
                parts.push(format!("Counterexample: {ce}"));
            }
            parts.push(format!("Disposition: {note}"));
            parts.join("\n")
        } else {
            note
        };
        let reviewer = actor.review_member_id()?;
        self.repo
            .reject_replan_proposal(actor, &input.proposal_id, reviewer, &combined, now)
            .await
    }

    pub async fn reject_replan_proposal_for_task(
        &self,
        actor: &PlannerActor,
        expected_task_id: Option<&str>,
        input: RejectReplanProposalInput,
        now: f64,
    ) -> Result<RejectReplanProposalResult, DomainError> {
        if !matches!(actor.role.as_str(), "planner" | "admin") {
            return Err(DomainError::Forbidden("planner role required".into()));
        }
        if let Some(tid) = expected_task_id {
            let proposal = self
                .repo
                .get_replan_proposal(&input.proposal_id)
                .await?
                .ok_or_else(|| DomainError::NotFound(input.proposal_id.clone()))?;
            if proposal.task_id != tid {
                return Err(DomainError::NotFound(input.proposal_id.clone()));
            }
        }
        self.reject_replan_proposal(actor, input, now).await
    }

    pub async fn list_replan_proposals(
        &self,
        task_id: &str,
        status: Option<&str>,
    ) -> Result<Vec<ReplanProposalDetail>, DomainError> {
        if task_id.trim().is_empty() {
            return Err(DomainError::BadRequest("task_id is required".into()));
        }
        if let Some(st) = status {
            if !matches!(st, "PENDING" | "APPROVED" | "REJECTED" | "SUPERSEDED") {
                return Err(DomainError::BadRequest(
                    "status must be PENDING, APPROVED, REJECTED, or SUPERSEDED".into(),
                ));
            }
        }
        self.repo
            .list_replan_proposals_detail(task_id, status)
            .await
    }

    pub async fn approve_replan_proposal(
        &self,
        actor: &PlannerActor,
        expected_task_id: Option<&str>,
        proposal_id: &str,
        review_note: &str,
        now: f64,
    ) -> Result<serde_json::Value, DomainError> {
        if !matches!(actor.role.as_str(), "planner" | "admin") {
            return Err(DomainError::Forbidden("planner role required".into()));
        }
        if proposal_id.trim().is_empty() {
            return Err(DomainError::BadRequest("proposal_id is required".into()));
        }
        if review_note.len() > 1024 {
            return Err(DomainError::BadRequest(
                "invalid review_note (maximum 1024 bytes)".into(),
            ));
        }
        if contains_proofmesh_secret(review_note) {
            return Err(DomainError::BadRequest(
                "submitted text contains a ProofMesh credential".into(),
            ));
        }
        let proposal = self
            .repo
            .get_replan_proposal(proposal_id)
            .await?
            .ok_or_else(|| DomainError::NotFound(proposal_id.to_string()))?;
        if let Some(tid) = expected_task_id {
            if proposal.task_id != tid {
                return Err(DomainError::NotFound(proposal_id.to_string()));
            }
        }
        self.repo
            .authorize_task_management(actor, &proposal.task_id)
            .await?;
        // Refuse before creating a verifier job, even if the proposer changed sessions.
        actor.check_independent_review(&proposal.proposer_member)?;
        if proposal.status != "PENDING" {
            return Err(DomainError::Conflict(format!(
                "replan proposal is no longer pending (current status: {})",
                proposal.status
            )));
        }
        let total = proposal.keep_children.len()
            + proposal.child_specs.len()
            + proposal.shared_child_ids.len();
        if total == 0 || total > 8 {
            return Err(DomainError::BadRequest(
                "proposal must have 1 to 8 children (kept + new/shared)".into(),
            ));
        }
        crate::mcp::skeleton::check_scoped_fragment(&proposal.glue_proof, "glue_proof", false)?;
        crate::mcp::skeleton::check_scoped_fragment(&proposal.glue_helpers, "glue_helpers", true)?;
        for child in &proposal.child_specs {
            validate_entity_id("child_spec.node_id", &child.node_id)?;
            if child.statement.trim().is_empty() {
                return Err(DomainError::BadRequest(
                    "child_spec.statement is required".into(),
                ));
            }
            if !matches!(child.difficulty.as_str(), "hard" | "normal" | "chore") {
                return Err(DomainError::BadRequest(
                    "child_spec.difficulty must be hard, normal, or chore".into(),
                ));
            }
            if let Some(tier) = child.min_tier.as_deref() {
                if !matches!(tier, "S" | "A" | "B" | "C") {
                    return Err(DomainError::BadRequest(
                        "child_spec.min_tier must be S, A, B, or C".into(),
                    ));
                }
            }
            if let Some(tier) = child.preferred_tier.as_deref() {
                if !matches!(tier, "S" | "A" | "B" | "C") {
                    return Err(DomainError::BadRequest(
                        "child_spec.preferred_tier must be S, A, B, or C".into(),
                    ));
                }
            }
            crate::mcp::skeleton::check_scoped_fragment(
                &child.statement,
                "child_spec.statement",
                false,
            )?;
            crate::mcp::skeleton::check_child_statement_attributes(
                &child.statement,
                "child_spec.statement",
            )?;
        }

        let Some(verifier) = &self.external_verifier else {
            return Err(DomainError::ServiceUnavailable(
                "trusted external verifier is not configured for approve_replan_proposal".into(),
            ));
        };
        let (effective_imports, context_digest) = match verifier
            .verify_replan_glue(crate::verifier::ReplanGlueVerifyInput {
                operation: "approve_replan_proposal".into(),
                actor: actor.clone(),
                agent_id: None,
                instance_session: None,
                now,
                proposal_id: Some(proposal.proposal_id.clone()),
                proposal_proposer: (!proposal.proposer_member.trim().is_empty())
                    .then(|| proposal.proposer_member.clone()),
                target_node_id: proposal.target_node_id.clone(),
                expected_version: Some(proposal.target_version),
                keep_children: proposal.keep_children.clone(),
                shared_child_ids: proposal.shared_child_ids.clone(),
                children: proposal.child_specs.clone(),
                glue_proof: proposal.glue_proof.clone(),
                glue_helpers: proposal.glue_helpers.clone(),
            })
            .await?
        {
            crate::verifier::ReplanGlueVerifyOutcome::Passed {
                effective_imports,
                context_digest,
                ..
            } => (effective_imports, context_digest),
            crate::verifier::ReplanGlueVerifyOutcome::Stale {
                target_status,
                current_version,
            } => {
                let marked = self
                    .repo
                    .supersede_stale_replan_proposal(actor, &proposal.proposal_id)
                    .await?;
                let suffix = if marked { "; marked SUPERSEDED" } else { "" };
                return Err(DomainError::Conflict(format!(
                    "proposal {} targeted node version {}, but current node is {} v{}{}",
                    proposal.proposal_id,
                    proposal.target_version,
                    target_status,
                    current_version,
                    suffix
                )));
            }
            crate::verifier::ReplanGlueVerifyOutcome::Pending(payload)
            | crate::verifier::ReplanGlueVerifyOutcome::Rejected(payload) => return Ok(payload),
        };

        let cleaned_note = clean_planner_text(review_note).trim().to_string();
        self.repo
            .apply_replan_decomposition(
                actor,
                &ApplyReplanDecompositionRequest {
                    target_node_id: proposal.target_node_id,
                    expected_version: Some(proposal.target_version),
                    expected_context_digest: context_digest,
                    keep_children: proposal.keep_children,
                    shared_child_ids: proposal.shared_child_ids,
                    children: proposal.child_specs,
                    glue_proof: proposal.glue_proof,
                    glue_helpers: proposal.glue_helpers,
                    parent_imports: effective_imports,
                    proposal_id: Some(proposal.proposal_id),
                    reviewer: actor.member_id.clone(),
                    review_note: cleaned_note,
                    now,
                },
            )
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn execute_replan_decomposition(
        &self,
        actor: &PlannerActor,
        target_node_id: &str,
        keep_children: Vec<String>,
        shared_child_ids: Vec<String>,
        children: Vec<ChildNodeSpec>,
        glue_proof: String,
        glue_helpers: String,
        now: f64,
    ) -> Result<serde_json::Value, DomainError> {
        if !matches!(actor.role.as_str(), "planner" | "admin") {
            return Err(DomainError::Forbidden("planner role required".into()));
        }
        let task_id = self
            .repo
            .node_task_id(target_node_id)
            .await?
            .ok_or_else(|| DomainError::NotFound(target_node_id.to_string()))?;
        self.repo.authorize_task_management(actor, &task_id).await?;

        for (name, ids) in [
            ("keep_children", &keep_children),
            ("shared_child_ids", &shared_child_ids),
        ] {
            let mut seen = BTreeSet::new();
            for id in ids {
                if !seen.insert(id.as_str()) {
                    return Err(DomainError::BadRequest(format!(
                        "duplicate entry {id:?} in {name}"
                    )));
                }
            }
        }
        let total = keep_children.len() + children.len() + shared_child_ids.len();
        if total == 0 || total > 8 {
            return Err(DomainError::BadRequest(
                "replan decomposition requires 1 to 8 children (kept + new/shared)".into(),
            ));
        }
        crate::mcp::skeleton::check_scoped_fragment(&glue_proof, "glue_proof", false)?;
        crate::mcp::skeleton::check_scoped_fragment(&glue_helpers, "glue_helpers", true)?;
        for child in &children {
            crate::mcp::skeleton::check_scoped_fragment(
                &child.statement,
                "child_spec.statement",
                false,
            )?;
            crate::mcp::skeleton::check_child_statement_attributes(
                &child.statement,
                "child_spec.statement",
            )?;
        }

        let Some(verifier) = &self.external_verifier else {
            return Err(DomainError::ServiceUnavailable(
                "trusted external verifier is not configured for replan_node".into(),
            ));
        };
        let (effective_imports, target_version, context_digest) = match verifier
            .verify_replan_glue(crate::verifier::ReplanGlueVerifyInput {
                operation: "replan_node".into(),
                actor: actor.clone(),
                agent_id: None,
                instance_session: None,
                now,
                proposal_id: None,
                proposal_proposer: None,
                target_node_id: target_node_id.to_string(),
                expected_version: None,
                keep_children: keep_children.clone(),
                shared_child_ids: shared_child_ids.clone(),
                children: children.clone(),
                glue_proof: glue_proof.clone(),
                glue_helpers: glue_helpers.clone(),
            })
            .await?
        {
            crate::verifier::ReplanGlueVerifyOutcome::Passed {
                effective_imports,
                target_version,
                context_digest,
                ..
            } => (effective_imports, target_version, context_digest),
            crate::verifier::ReplanGlueVerifyOutcome::Stale {
                target_status,
                current_version,
            } => {
                return Err(DomainError::Conflict(format!(
                    "node {target_node_id} is {target_status} v{current_version}"
                )));
            }
            crate::verifier::ReplanGlueVerifyOutcome::Pending(payload)
            | crate::verifier::ReplanGlueVerifyOutcome::Rejected(payload) => return Ok(payload),
        };

        self.repo
            .apply_replan_decomposition(
                actor,
                &ApplyReplanDecompositionRequest {
                    target_node_id: target_node_id.to_string(),
                    expected_version: Some(target_version),
                    expected_context_digest: context_digest,
                    keep_children,
                    shared_child_ids,
                    children,
                    glue_proof,
                    glue_helpers,
                    parent_imports: effective_imports,
                    proposal_id: None,
                    reviewer: None,
                    review_note: String::new(),
                    now,
                },
            )
            .await
    }

    /// Review a count counterexample attached to the active node version (`C-012` / `C-064`).
    pub async fn review_count_counterexample(
        &self,
        actor: &PlannerActor,
        req: &ReviewCountCounterexampleRequest,
    ) -> Result<ReviewCountCounterexampleResult, DomainError> {
        if !matches!(actor.role.as_str(), "planner" | "admin") {
            return Err(DomainError::Forbidden("planner role required".into()));
        }
        let node_id = req.node_id.trim();
        if node_id.is_empty() {
            return Err(DomainError::BadRequest("node_id is required".into()));
        }
        if req.failure_id <= 0 {
            return Err(DomainError::BadRequest(
                "failure_id must be a positive integer".into(),
            ));
        }
        let cleaned = clean_planner_text(&req.review_note);
        let trimmed = cleaned.trim();
        if trimmed.is_empty() || trimmed.len() > 2048 {
            return Err(DomainError::BadRequest(
                "review_note must be non-empty and at most 2048 bytes".into(),
            ));
        }
        if contains_proofmesh_secret(trimmed) {
            return Err(DomainError::BadRequest(
                "submitted text contains a ProofMesh credential".into(),
            ));
        }
        let normalized = ReviewCountCounterexampleRequest {
            node_id: node_id.to_string(),
            failure_id: req.failure_id,
            confirm: req.confirm,
            review_note: trimmed.to_string(),
            now: req.now,
        };
        self.repo
            .review_count_counterexample(actor, &normalized)
            .await
    }
}

mod credits;
pub use credits::task_credits;

#[cfg(test)]
mod tests;
