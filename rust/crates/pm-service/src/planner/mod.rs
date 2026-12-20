//! Phase 4 Slice 2 services for PG 16 `runtime_settings` (#336) and Planner write operations.
//!
//! Strictly free of SQL and HTTP dependencies; orchestrates domain rules exclusively
//! through `pm-data` repository traits.

use pm_data::{DataError, PlannerWriteRepository, RuntimeSettingsRepository, TaskRepository};
use pm_domain::*;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

// ---------------------------------------------------------------------------
// 1. Runtime settings service
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct RuntimeSettingsService<R> {
    repo: R,
}

impl<R: RuntimeSettingsRepository> RuntimeSettingsService<R> {
    pub fn new(repo: R) -> Self {
        Self { repo }
    }

    pub async fn read_setting(
        &self,
        name: &str,
    ) -> Result<Option<RuntimeSettingRecord>, DomainError> {
        if name.trim().is_empty() {
            return Err(DomainError::BadRequest("setting name is required".into()));
        }
        self.repo
            .read_runtime_setting(name)
            .await
            .map_err(DataError::into_domain)
    }

    pub async fn save_setting_cas(
        &self,
        name: &str,
        expected_version: i64,
        value_json: &str,
    ) -> Result<RuntimeSettingRecord, DomainError> {
        if name.trim().is_empty() {
            return Err(DomainError::BadRequest("setting name is required".into()));
        }
        if expected_version < 0 {
            return Err(DomainError::BadRequest(
                "expected_version must be non-negative".into(),
            ));
        }
        serde_json::from_str::<serde_json::Value>(value_json)
            .map_err(|e| DomainError::BadRequest(format!("invalid JSON value: {e}")))?;
        self.repo
            .save_runtime_setting_cas(name, expected_version, value_json)
            .await
            .map_err(DataError::into_domain)
    }
}

/// Operator controls in `runtime_settings`.
const PLANNER_CAN_CREATE_TASKS: &str = "planner_can_create_tasks";

pub struct AdminSettingsService<R> {
    repo: R,
    startup: bool,
}

impl<R: RuntimeSettingsRepository> AdminSettingsService<R> {
    pub fn new(repo: R, planner_can_create_tasks: bool) -> Self {
        Self {
            repo,
            startup: planner_can_create_tasks,
        }
    }

    pub async fn planner_permission(&self) -> Result<AdminSetting, DomainError> {
        planner_permission(&self.repo, self.startup).await
    }

    pub async fn list_settings(&self) -> Result<BTreeMap<String, AdminSetting>, DomainError> {
        Ok(BTreeMap::from([(
            PLANNER_CAN_CREATE_TASKS.into(),
            self.planner_permission().await?,
        )]))
    }

    pub async fn set(
        &self,
        name: &str,
        expected: i64,
        value: &serde_json::Value,
    ) -> Result<AdminSetting, DomainError> {
        if name != PLANNER_CAN_CREATE_TASKS || expected < 0 {
            return Err(DomainError::BadRequest(
                "unknown operator setting or invalid version".into(),
            ));
        }
        let override_value: Option<bool> = match value {
            serde_json::Value::Bool(b) => Some(*b),
            serde_json::Value::Null => None,
            _ => {
                return Err(DomainError::BadRequest(
                    "planner_can_create_tasks requires a boolean".into(),
                ))
            }
        };
        if override_value.is_none() {
            let current = self.planner_permission().await?;
            if current.version == expected && !current.overridden {
                return Ok(current);
            }
        }
        // A JSON null restores the process startup value while retaining the CAS generation.
        let record = self
            .repo
            .save_runtime_setting_cas(name, expected, &value.to_string())
            .await
            .map_err(DataError::into_domain)?;
        Ok(AdminSetting {
            value: override_value.unwrap_or(self.startup),
            startup: self.startup,
            overridden: override_value.is_some(),
            version: record.version,
        })
    }
}

async fn planner_permission<R: RuntimeSettingsRepository>(
    repo: &R,
    startup: bool,
) -> Result<AdminSetting, DomainError> {
    let row = repo
        .read_runtime_setting(PLANNER_CAN_CREATE_TASKS)
        .await
        .map_err(DataError::into_domain)?;
    let (value, version) = match row {
        Some(row) => (
            serde_json::from_str::<Option<bool>>(&row.value_json).map_err(|_| {
                DomainError::Internal("invalid stored planner_can_create_tasks".into())
            })?,
            row.version,
        ),
        None => (None, 0),
    };
    Ok(AdminSetting {
        value: value.unwrap_or(startup),
        startup,
        overridden: value.is_some(),
        version,
    })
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
    #[allow(dead_code)]
    planner_can_create_tasks: bool,
}

impl<R: PlannerWriteRepository> PlannerWriteService<R> {
    pub fn new(repo: R) -> Self {
        Self {
            repo,
            planner_can_create_tasks: true,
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
        let mut owner_planner = input.owner_planner.clone();
        if actor.role == "planner" && owner_planner.is_none() {
            if let Some(member) = actor.member_id.as_deref() {
                owner_planner = Some(member.to_string());
            }
        }
        let owner_planner = match owner_planner {
            Some(o) => Some(validate_planner_member_id(&o)?),
            None => None,
        };
        let mut co_planners = Vec::new();
        let mut co_seen = BTreeSet::new();
        for raw in &input.co_planners {
            let id = validate_planner_member_id(raw)?;
            if co_seen.insert(id.clone()) {
                co_planners.push(id);
            }
        }
        if co_planners.len() > 32 {
            return Err(DomainError::BadRequest(
                "at most 32 co_planners allowed".into(),
            ));
        }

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
        let priority = match input.priority {
            Some(p) => Some(validate_task_priority(p)?),
            None => None,
        };
        let co_planners = match &input.co_planners {
            Some(list) => {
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
                Some(out)
            }
            None => None,
        };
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
    ) -> Result<SetNodeGuidanceResult, DomainError> {
        if guidance.len() > 4096 {
            return Err(DomainError::BadRequest(
                "invalid guidance (maximum 4096 bytes)".into(),
            ));
        }
        let cleaned = clean_planner_text(guidance);
        self.repo.set_node_guidance(actor, node_id, &cleaned).await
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
        now: f64,
    ) -> Result<ForceReleaseNodeResult, DomainError> {
        if reason.len() > 4096 {
            return Err(DomainError::BadRequest(
                "invalid reason (maximum 4096 bytes)".into(),
            ));
        }
        self.repo
            .force_release_node(actor, node_id, reason, now)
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
        let reviewer = actor
            .member_id
            .clone()
            .unwrap_or_else(|| actor.role.clone());
        self.repo
            .reject_replan_proposal(actor, &input.proposal_id, &reviewer, &combined, now)
            .await
    }
}

/// Generic task credits view (`GET /api/tasks/{task_id}/credits` and MCP `get_task_credits`):
/// per-member attribution rows, primary model/harness selection, and attribution Markdown.
pub async fn task_credits<R: TaskRepository>(
    repo: &R,
    task_id: &str,
) -> Result<Value, DomainError> {
    if !repo
        .task_exists(task_id)
        .await
        .map_err(DataError::into_domain)?
    {
        return Err(DomainError::NotFound(format!("task {task_id}")));
    }
    let rows = repo
        .task_credit_rows(task_id)
        .await
        .map_err(DataError::into_domain)?;
    let contributors: Vec<Value> = rows
        .iter()
        .map(|row| {
            json!({
                "contributor": row.contributor,
                "model_id": row.model_id,
                "model_family": row.model_family,
                "harness": row.harness,
                "harness_version": row.harness_version,
                "verified_leaves": row.verified_leaves,
                "decompositions": row.decompositions,
            })
        })
        .collect();
    let mut models: BTreeMap<&str, i64> = BTreeMap::new();
    let mut harnesses: BTreeMap<&str, i64> = BTreeMap::new();
    let mut lines: Vec<String> = Vec::new();
    for row in &rows {
        let count = row.verified_leaves + row.decompositions;
        *models.entry(row.model_id.as_str()).or_default() += count;
        *harnesses.entry(row.harness.as_str()).or_default() += count;
        let line = format!(
            "{} | {} ({}) | {} {} | {} verified leaves, {} decompositions",
            row.contributor,
            row.model_id,
            row.model_family,
            row.harness,
            row.harness_version.as_deref().unwrap_or("None"),
            row.verified_leaves,
            row.decompositions,
        );
        lines.push(format!(
            "    {}",
            collapse_whitespace(&pm_domain::clean_peer_text(&line))
        ));
    }
    let model = primary_of(&models);
    let harness = primary_of(&harnesses);
    let mut markdown = vec![
        "### ProofMesh attribution".to_string(),
        String::new(),
        format!(
            "    Primary model: {}",
            collapse_whitespace(&pm_domain::clean_peer_text(&model))
        ),
        format!(
            "    Primary harness: {}",
            collapse_whitespace(&pm_domain::clean_peer_text(&harness))
        ),
        String::new(),
    ];
    if lines.is_empty() {
        markdown.push("No credited contributions yet.".to_string());
    } else {
        markdown.extend(lines);
    }
    Ok(json!({
        "primary_model": model,
        "primary_harness": harness,
        "contributors": contributors,
        "attribution_markdown": markdown.join("\n"),
    }))
}

fn primary_of(counts: &BTreeMap<&str, i64>) -> String {
    counts
        .iter()
        .min_by(|(name_a, count_a), (name_b, count_b)| {
            count_b.cmp(count_a).then_with(|| name_a.cmp(name_b))
        })
        .map(|(name, _)| name.to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}
