//! Phase 4 Slice 2 services for PG 16 `runtime_settings` (#336) and Planner write operations.
//!
//! Strictly free of SQL and HTTP dependencies; orchestrates domain rules exclusively
//! through `pm-data` repository traits.

use pm_data::{DataError, PlannerWriteRepository, RuntimeSettingsRepository};
use pm_domain::*;
use std::collections::{BTreeMap, BTreeSet};

// ---------------------------------------------------------------------------
// 1. Runtime settings & Goldbach policy service (#336 — goldbach_policy.py)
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

    /// Build the Goldbach policy snapshot matching `proofmesh/goldbach_policy.py::snapshot`.
    pub async fn goldbach_policy_snapshot(
        &self,
        default_limit: i32,
    ) -> Result<GoldbachPolicySnapshot, DomainError> {
        let rows = self
            .repo
            .read_runtime_settings(&["pool", "policy"])
            .await
            .map_err(DataError::into_domain)?;

        let (registered, pool_version, focus_limit, candidates) = match rows.get("pool") {
            Some(rec) => {
                let val: serde_json::Value = serde_json::from_str(&rec.value_json)
                    .map_err(|e| DomainError::Internal(format!("corrupt pool JSON: {e}")))?;
                let limit = val
                    .get("focus_limit")
                    .and_then(|v| v.as_i64())
                    .map_or(default_limit, |n| n as i32);
                let ids = val
                    .get("ids")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|item| item.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();
                (true, rec.version, limit, ids)
            }
            None => (false, 0, default_limit, Vec::new()),
        };

        let default_policy = GoldbachPolicyValue {
            enabled: true,
            focus_limit,
            mode: "auto".into(),
            task_ids: Vec::new(),
        };

        let (version, saved_obj) = match rows.get("policy") {
            Some(rec) => {
                let obj: serde_json::Map<String, serde_json::Value> =
                    serde_json::from_str(&rec.value_json)
                        .map_err(|e| DomainError::Internal(format!("corrupt policy JSON: {e}")))?;
                (rec.version, obj)
            }
            None => (0, serde_json::Map::new()),
        };

        let overridden = !saved_obj.is_empty();
        let value = GoldbachPolicyValue {
            enabled: saved_obj
                .get("enabled")
                .and_then(|v| v.as_bool())
                .unwrap_or(default_policy.enabled),
            focus_limit: saved_obj
                .get("focus_limit")
                .and_then(|v| v.as_i64())
                .map_or(default_policy.focus_limit, |n| n as i32),
            mode: saved_obj
                .get("mode")
                .and_then(|v| v.as_str())
                .map_or_else(|| default_policy.mode.clone(), String::from),
            task_ids: saved_obj
                .get("task_ids")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|item| item.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_else(|| default_policy.task_ids.clone()),
        };

        Ok(GoldbachPolicySnapshot {
            editable: true,
            version,
            pool_version,
            registered,
            candidates,
            default: default_policy,
            value,
            overridden,
        })
    }

    /// Update Goldbach policy with optimistic version CAS, mirroring `goldbach_policy.py::update`.
    pub async fn update_goldbach_policy(
        &self,
        expected: &GoldbachPolicyValue,
        expected_version: Option<i64>,
        new_value: Option<&GoldbachPolicyValue>,
    ) -> Result<GoldbachPolicySnapshot, DomainError> {
        let current = self.goldbach_policy_snapshot(3).await?;
        if expected != &current.value || expected_version.is_some_and(|v| v != current.version) {
            return Err(DomainError::Conflict(
                "攻关配置已更新，请重新载入后再保存".into(),
            ));
        }
        let payload = match new_value {
            None => "{}".to_string(),
            Some(v) => {
                if !matches!(v.mode.as_str(), "auto" | "manual") {
                    return Err(DomainError::BadRequest("无效的攻关开关或选题方式".into()));
                }
                if !(1..=100).contains(&v.focus_limit) {
                    return Err(DomainError::BadRequest(
                        "同时攻关题数应为 1 到 100 的整数".into(),
                    ));
                }
                let unique: BTreeSet<&str> = v.task_ids.iter().map(String::as_str).collect();
                if unique.len() != v.task_ids.len() {
                    return Err(DomainError::BadRequest("请填写不重复的候选题号".into()));
                }
                if !current.registered && v.task_ids.iter().any(|id| !is_goldbach_gap_id(id)) {
                    return Err(DomainError::BadRequest("请填写有效的 Goldbach 题号".into()));
                }
                if current.registered {
                    let allowed: BTreeSet<&str> = current
                        .candidates
                        .iter()
                        .chain(current.value.task_ids.iter())
                        .map(String::as_str)
                        .collect();
                    if v.task_ids.iter().any(|id| !allowed.contains(id.as_str())) {
                        return Err(DomainError::BadRequest(
                            "请选择候选池内的题号，每题只填一次".into(),
                        ));
                    }
                }
                if v.enabled && v.mode == "manual" && v.task_ids.is_empty() {
                    return Err(DomainError::BadRequest(
                        "启用手动选题时请至少选择一道题".into(),
                    ));
                }
                serde_json::to_string(v)
                    .map_err(|e| DomainError::Internal(format!("serialize policy: {e}")))?
            }
        };
        self.repo
            .save_runtime_setting_cas("policy", current.version, &payload)
            .await
            .map_err(DataError::into_domain)?;
        self.goldbach_policy_snapshot(3).await
    }
}

/// Operator controls are distinct from gateway-owned rows in `runtime_settings`.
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
    planner_can_create_tasks: bool,
}

impl<R: PlannerWriteRepository> PlannerWriteService<R> {
    pub fn new(repo: R) -> Self {
        Self {
            repo,
            planner_can_create_tasks: true,
        }
    }

    pub async fn goldbach_catalogue(&self) -> Result<GoldbachCatalogue, DomainError> {
        self.repo.goldbach_catalogue().await
    }

    pub fn with_planner_can_create_tasks(mut self, allowed: bool) -> Self {
        self.planner_can_create_tasks = allowed;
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
        let mut owner_planner = input.owner_planner.clone();
        if actor.role == "planner" {
            if let Some(member) = actor.member_id.as_deref() {
                if !planner_permission(&self.repo, self.planner_can_create_tasks)
                    .await?
                    .value
                {
                    return Err(DomainError::Forbidden(
                        "planner task creation disabled by host".into(),
                    ));
                }
                if let Some(requested_owner) = owner_planner.as_deref() {
                    if requested_owner != member {
                        return Err(DomainError::Forbidden(
                            "task belongs to another planner".into(),
                        ));
                    }
                }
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
        let tags = compute_updated_task_tags(
            &actor.role,
            &task_id,
            &[],
            Some(&input.tags),
            input.catalogue_paused,
        )?;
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
            shared_prelude: input.shared_prelude,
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
            catalogue_paused: input.catalogue_paused,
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

#[cfg(test)]
mod tests {
    use super::*;
    use pm_data::mock::planner::MockReplanProposalRow;
    use pm_data::MockPlannerRepo;

    #[tokio::test]
    async fn runtime_settings_and_goldbach_policy_cas_match_python() {
        let repo = MockPlannerRepo::new();
        let svc = RuntimeSettingsService::new(repo.clone());

        let s1 = svc
            .save_setting_cas("pool", 0, r#"{"focus_limit":5,"ids":["L-g-1","L-g-2"]}"#)
            .await
            .unwrap();
        assert_eq!(s1.version, 1);

        // Stale version rejected with Conflict
        let stale = svc
            .save_setting_cas("pool", 0, r#"{"focus_limit":2,"ids":[]}"#)
            .await
            .unwrap_err();
        assert!(matches!(stale, DomainError::Conflict(_)));

        let snap = svc.goldbach_policy_snapshot(3).await.unwrap();
        assert!(snap.registered);
        assert_eq!(snap.pool_version, 1);
        assert_eq!(snap.default.focus_limit, 5);
        assert_eq!(snap.candidates, vec!["L-g-1", "L-g-2"]);
        assert!(!snap.overridden);

        // Registered pool rejects out-of-pool task_ids
        let out_of_pool = svc
            .update_goldbach_policy(
                &snap.value,
                Some(snap.version),
                Some(&GoldbachPolicyValue {
                    enabled: true,
                    focus_limit: 4,
                    mode: "manual".into(),
                    task_ids: vec!["L-unknown-999".into()],
                }),
            )
            .await
            .unwrap_err();
        assert!(matches!(out_of_pool, DomainError::BadRequest(_)));

        // Enabled manual mode rejects empty task_ids
        let empty_manual = svc
            .update_goldbach_policy(
                &snap.value,
                Some(snap.version),
                Some(&GoldbachPolicyValue {
                    enabled: true,
                    focus_limit: 4,
                    mode: "manual".into(),
                    task_ids: vec![],
                }),
            )
            .await
            .unwrap_err();
        assert!(matches!(empty_manual, DomainError::BadRequest(_)));

        let updated = svc
            .update_goldbach_policy(
                &snap.value,
                Some(snap.version),
                Some(&GoldbachPolicyValue {
                    enabled: true,
                    focus_limit: 4,
                    mode: "manual".into(),
                    task_ids: vec!["L-g-1".into()],
                }),
            )
            .await
            .unwrap();
        assert_eq!(updated.version, 1);
        assert!(updated.overridden);
        assert_eq!(updated.value.mode, "manual");
        assert_eq!(updated.value.focus_limit, 4);
    }

    #[tokio::test]
    async fn restored_admin_setting_retains_version_across_recreation() {
        let repo = MockPlannerRepo::new();
        let svc = AdminSettingsService::new(repo.clone(), true);
        let key = PLANNER_CAN_CREATE_TASKS;
        let initial = svc.set(key, 0, &serde_json::Value::Null).await.unwrap();
        assert_eq!(initial.version, 0);
        let first = svc.set(key, 0, &false.into()).await.unwrap();
        let restored = svc
            .set(key, first.version, &serde_json::Value::Null)
            .await
            .unwrap();
        assert!(restored.value && !restored.overridden);
        assert_eq!(
            svc.set(key, restored.version, &serde_json::Value::Null)
                .await
                .unwrap(),
            restored
        );
        let restarted = AdminSettingsService::new(repo, false);
        assert!(!restarted.planner_permission().await.unwrap().value);
        let replacement = restarted
            .set(key, restored.version, &true.into())
            .await
            .unwrap();
        for value in [false.into(), serde_json::Value::Null] {
            assert!(matches!(
                restarted.set(key, first.version, &value).await,
                Err(DomainError::Conflict(_))
            ));
        }
        assert_eq!(restarted.planner_permission().await.unwrap(), replacement);
    }

    #[tokio::test]
    async fn planner_write_lifecycle_enforces_rbac_atomicity_and_cas() {
        let repo = MockPlannerRepo::new();
        let svc = PlannerWriteService::new(repo.clone());
        let alice = PlannerActor {
            role: "planner".into(),
            member_id: Some("Alice".into()),
        };
        let bob = PlannerActor {
            role: "planner".into(),
            member_id: Some("Bob".into()),
        };
        let outsider = PlannerActor {
            role: "planner".into(),
            member_id: Some("Eve".into()),
        };
        let admin = PlannerActor {
            role: "admin".into(),
            member_id: Some("Root".into()),
        };

        // Invalid backend & import rejected on create_task
        assert!(matches!(
            svc.create_task(
                &alice,
                CreateTaskInput {
                    task_id: "L-bad-1".into(),
                    root_node_id: "r_bad".into(),
                    module_name: "Conjectures.Demo.Bad".into(),
                    frozen_statement: "theorem t : True := by trivial".into(),
                    imports: vec!["bad import!".into()],
                    backend: "lean".into(),
                    allowed_imports: None,
                    shared_prelude: String::new(),
                    owner_planner: None,
                    co_planners: vec![],
                    priority: 10,
                    tags: vec![],
                    dispatch_enabled: true,
                    catalogue_paused: None,
                },
            )
            .await
            .unwrap_err(),
            DomainError::BadRequest(_)
        ));
        assert!(matches!(
            svc.create_task(
                &alice,
                CreateTaskInput {
                    task_id: "L-bad-2".into(),
                    root_node_id: "r_bad2".into(),
                    module_name: "Conjectures.Demo.Bad".into(),
                    frozen_statement: "theorem t : True := by trivial".into(),
                    imports: vec!["Mathlib".into()],
                    backend: "coq".into(),
                    allowed_imports: None,
                    shared_prelude: String::new(),
                    owner_planner: None,
                    co_planners: vec![],
                    priority: 10,
                    tags: vec![],
                    dispatch_enabled: true,
                    catalogue_paused: None,
                },
            )
            .await
            .unwrap_err(),
            DomainError::BadRequest(_)
        ));

        let created = svc
            .create_task(
                &alice,
                CreateTaskInput {
                    task_id: "L-goldbach-1".into(),
                    root_node_id: "root_1".into(),
                    module_name: "Conjectures.Demo.Test".into(),
                    frozen_statement: "theorem t : True := by sorry".into(),
                    imports: vec!["Mathlib".into()],
                    backend: "lean".into(),
                    allowed_imports: None,
                    shared_prelude: String::new(),
                    owner_planner: None,
                    co_planners: vec!["Bob".into()],
                    priority: 20,
                    tags: vec!["demo".into()],
                    dispatch_enabled: true,
                    catalogue_paused: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(created.owner_planner.as_deref(), Some("Alice"));

        // Co-planner Bob cannot change membership
        assert!(matches!(
            svc.update_task_policy(
                &bob,
                UpdateTaskPolicyInput {
                    task_id: "L-goldbach-1".into(),
                    co_planners: Some(vec![]),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err(),
            DomainError::Forbidden(_)
        ));
        // Admin sets catalogue_paused=true
        let pol = svc
            .update_task_policy(
                &admin,
                UpdateTaskPolicyInput {
                    task_id: "L-goldbach-1".into(),
                    priority: Some(50),
                    tags: Some(vec!["demo".into(), "hot".into()]),
                    expected_tags: Some(vec!["demo".into()]),
                    catalogue_paused: Some(true),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(pol.priority, 50);
        assert_eq!(pol.tags, vec!["demo", "hot", CATALOGUE_PAUSE_TAG]);

        // Planner updating ordinary tags preserves catalogue_paused atomically inside write tx
        let pol2 = svc
            .update_task_policy(
                &bob,
                UpdateTaskPolicyInput {
                    task_id: "L-goldbach-1".into(),
                    tags: Some(vec!["demo".into(), "refined".into()]),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(pol2.tags, vec!["demo", "refined", CATALOGUE_PAUSE_TAG]);

        // Partial set_node_routing preserves untouched columns
        let r1 = svc
            .set_node_routing(
                &bob,
                SetNodeRoutingInput {
                    node_id: "root_1".into(),
                    difficulty: Some("hard".into()),
                    min_tier: Some(Some("A".into())),
                    preferred_tier: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(r1.difficulty, "hard");
        assert_eq!(r1.min_tier.as_deref(), Some("A"));
        assert_eq!(r1.preferred_tier, None);

        let r2 = svc
            .set_node_routing(
                &bob,
                SetNodeRoutingInput {
                    node_id: "root_1".into(),
                    difficulty: None,
                    min_tier: None,
                    preferred_tier: Some(Some("S".into())),
                },
            )
            .await
            .unwrap();
        assert_eq!(r2.difficulty, "hard");
        assert_eq!(r2.min_tier.as_deref(), Some("A"));
        assert_eq!(r2.preferred_tier.as_deref(), Some("S"));

        // Cross-task reject_replan_proposal by outsider is Forbidden
        repo.seed(|s| {
            s.proposals.insert(
                "prop_1".into(),
                MockReplanProposalRow {
                    proposal_id: "prop_1".into(),
                    task_id: "L-goldbach-1".into(),
                    target_node_id: "root_1".into(),
                    status: "PENDING".into(),
                    reviewed_by: None,
                    review_note: String::new(),
                    reviewed_at: None,
                },
            );
        });
        assert!(matches!(
            svc.reject_replan_proposal(
                &outsider,
                RejectReplanProposalInput {
                    proposal_id: "prop_1".into(),
                    review_note: "unauthorized".into(),
                    small_case: String::new(),
                    counterexample: String::new(),
                },
                109.0,
            )
            .await
            .unwrap_err(),
            DomainError::Forbidden(_)
        ));

        // Authorized planner Alice rejects proposal
        let rej = svc
            .reject_replan_proposal(
                &alice,
                RejectReplanProposalInput {
                    proposal_id: "prop_1".into(),
                    review_note: "lemma 2 is false".into(),
                    small_case: String::new(),
                    counterexample: "n = 0".into(),
                },
                110.0,
            )
            .await
            .unwrap();
        assert_eq!(rej.status, "REJECTED");
        assert!(rej.review_note.contains("Counterexample: n = 0"));

        // Non-pending proposal returns Conflict (distinct from NotFound)
        assert!(matches!(
            svc.reject_replan_proposal(
                &alice,
                RejectReplanProposalInput {
                    proposal_id: "prop_1".into(),
                    review_note: "again".into(),
                    small_case: String::new(),
                    counterexample: String::new(),
                },
                111.0,
            )
            .await
            .unwrap_err(),
            DomainError::Conflict(_)
        ));
        assert!(matches!(
            svc.reject_replan_proposal(
                &alice,
                RejectReplanProposalInput {
                    proposal_id: "prop_missing".into(),
                    review_note: "missing".into(),
                    small_case: String::new(),
                    counterexample: String::new(),
                },
                112.0,
            )
            .await
            .unwrap_err(),
            DomainError::NotFound(_)
        ));
    }
}
