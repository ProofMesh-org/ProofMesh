//! Native Planner MCP adapters for the task read path and control plane.
//!
//! The adapter deliberately sits above the existing service and repository
//! layers.  It contains JSON-RPC argument decoding and wire shaping only.

use super::{
    optional_str_list, parse_optional_child_specs, reject_embedded_credentials, McpSession,
};
use async_trait::async_trait;
use pm_data::{
    ClusterRepository, PlannerWriteRepository, RuntimeSettingsRepository, TaskRepository,
};
use pm_domain::{
    CreateTaskInput, DomainError, PlannerActor, RejectReplanProposalInput, ResetNodeReplanRequest,
    ReviewCountCounterexampleRequest, SetNodeDispatchInput, SetNodeRoutingInput, TaskQuery,
    UpdateTaskPolicyInput,
};
use serde_json::{json, Value};
use std::sync::Arc;

#[async_trait]
pub trait PlannerToolsBackend: Send + Sync {
    async fn call(
        &self,
        session: &McpSession,
        tool: &str,
        args: &Value,
        now: f64,
    ) -> Result<Value, DomainError>;
    async fn claim_candidates(
        &self,
        session: &McpSession,
        query: &crate::dispatch::DispatchQuery,
        now: f64,
        snapshot: &crate::live::TierSnapshot,
    ) -> Result<Vec<pm_domain::ClaimCandidate>, DomainError> {
        let _ = (session, query, now, snapshot);
        Err(DomainError::ServiceUnavailable(
            "claim candidate preview is not configured".into(),
        ))
    }
}

// Keep this helper module independent from MCP dispatch internals.  The public
// backend is also useful to Host wiring and to integration tests.
#[derive(Clone)]
pub struct RepositoryPlannerTools<R> {
    repo: R,
    backend: String,
    workbench: crate::workbench::WorkbenchService<R>,
    leaderboard: crate::live::LeaderboardContext,
    verifier_pool: Option<Arc<crate::live::ExternalVerifierPoolClient>>,
    external_verifier: Option<Arc<dyn crate::verifier::ExternalVerifierRuntime>>,
}

impl<R: TaskRepository + Clone> RepositoryPlannerTools<R> {
    pub fn new(repo: R, backend: impl Into<String>) -> Self {
        Self {
            workbench: crate::workbench::WorkbenchService::new(repo.clone(), Default::default()),
            repo,
            backend: backend.into(),
            leaderboard: crate::live::LeaderboardContext::default(),
            verifier_pool: None,
            external_verifier: None,
        }
    }

    pub fn with_workbench(mut self, workbench: crate::workbench::WorkbenchService<R>) -> Self {
        self.workbench = workbench;
        self
    }

    pub fn with_leaderboard_context(
        mut self,
        leaderboard: crate::live::LeaderboardContext,
    ) -> Self {
        self.leaderboard = leaderboard;
        self
    }

    pub fn with_verifier_pool(
        mut self,
        verifier_pool: Option<Arc<crate::live::ExternalVerifierPoolClient>>,
    ) -> Self {
        self.verifier_pool = verifier_pool;
        self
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
}

fn required<'a>(args: &'a Value, key: &str) -> Result<&'a str, DomainError> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| DomainError::BadRequest(format!("{key} must be a non-empty string")))
}

fn optional_string(args: &Value, key: &str) -> Result<Option<String>, DomainError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(v)) => Ok(Some(v.clone())),
        Some(_) => Err(DomainError::BadRequest(format!("{key} must be a string"))),
    }
}

fn optional_bool(args: &Value, key: &str) -> Result<Option<bool>, DomainError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(v)) => Ok(Some(*v)),
        Some(_) => Err(DomainError::BadRequest(format!("{key} must be a boolean"))),
    }
}

fn optional_i32(args: &Value, key: &str) -> Result<Option<i32>, DomainError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(v)) => v
            .as_i64()
            .and_then(|v| i32::try_from(v).ok())
            .ok_or_else(|| DomainError::BadRequest(format!("{key} must be an integer")))
            .map(Some),
        Some(_) => Err(DomainError::BadRequest(format!("{key} must be an integer"))),
    }
}

fn required_i64(args: &Value, key: &str) -> Result<i64, DomainError> {
    args.get(key)
        .and_then(Value::as_i64)
        .filter(|v| *v > 0)
        .ok_or_else(|| DomainError::BadRequest(format!("{key} must be a positive integer")))
}

fn optional_i64(args: &Value, key: &str) -> Result<Option<i64>, DomainError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(v)) => v
            .as_i64()
            .ok_or_else(|| DomainError::BadRequest(format!("{key} must be an integer")))
            .map(Some),
        Some(_) => Err(DomainError::BadRequest(format!("{key} must be an integer"))),
    }
}

fn optional_string_list(args: &Value, key: &str) -> Result<Vec<String>, DomainError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| DomainError::BadRequest(format!("{key} must contain strings")))
            })
            .collect(),
        Some(_) => Err(DomainError::BadRequest(format!("{key} must be a list"))),
    }
}

fn parse_dispatch_input(
    args: &Value,
    require_release_epoch: bool,
) -> Result<SetNodeDispatchInput, DomainError> {
    let paused = optional_bool(args, "paused")?
        .ok_or_else(|| DomainError::BadRequest("paused must be a boolean".into()))?;
    let force_release = optional_bool(args, "force_release")?.unwrap_or(false);
    Ok(SetNodeDispatchInput {
        node_ids: optional_string_list(args, "node_ids")?,
        paused,
        reason: optional_string(args, "reason")?.unwrap_or_default(),
        category: optional_string(args, "category")?.unwrap_or_else(|| "MANUAL".into()),
        force_release,
        expected_lease_epoch: crate::planner::expected_release_epoch(
            args.get("expected_lease_epoch"),
            require_release_epoch && paused && force_release,
        )?,
    })
}

/// The wire format also accepts JSON numbers and booleans from native clients.
fn dispatch_query(args: &Value) -> Result<crate::dispatch::DispatchQuery, DomainError> {
    let limit = match args.get("limit") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(Value::Number(n)) if n.is_i64() => Some(n.to_string()),
        _ => {
            return Err(DomainError::BadRequest(
                "limit must be a positive integer".into(),
            ))
        }
    };
    let ready = match args.get("ready_only") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(true)) => Some("true"),
        Some(Value::Bool(false)) => Some("false"),
        Some(Value::String(text)) => Some(text.as_str()),
        _ => {
            return Err(DomainError::BadRequest(
                "ready_only must be true or false".into(),
            ))
        }
    };
    crate::dispatch::DispatchQuery::parse(
        args.get("model_family").and_then(Value::as_str),
        optional_string_list(args, "required_tags")?,
        limit.as_deref(),
        args.get("model_id").and_then(Value::as_str),
        ready,
    )
}

pub(super) fn claim_query(args: &Value) -> Result<crate::dispatch::DispatchQuery, DomainError> {
    let mut query = dispatch_query(args)?;
    query.exclude_task_ids = optional_string_list(args, "exclude_task_ids")?;
    let id = |key| match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        _ => required(args, key).map(|value| Some(value.to_owned())),
    };
    query.preferred_task_id = id("preferred_task_id")?;
    query.task_ids = match args.get("task_ids") {
        None | Some(Value::Null) => None,
        _ => Some(optional_string_list(args, "task_ids")?),
    };
    if let Some(task_id) = id("task_id")? {
        match &mut query.task_ids {
            Some(ids) => ids.retain(|id| id == &task_id),
            None => query.task_ids = Some(vec![task_id]),
        }
    }
    Ok(query)
}

fn actor(session: &McpSession) -> PlannerActor {
    PlannerActor {
        role: session
            .auth
            .primary_role
            .clone()
            .unwrap_or_else(|| "prover".into()),
        member_id: session.auth.member_id.clone(),
    }
}

#[async_trait]
impl<R> PlannerToolsBackend for RepositoryPlannerTools<R>
where
    R: 'static
        + Clone
        + TaskRepository
        + ClusterRepository
        + PlannerWriteRepository
        + RuntimeSettingsRepository,
{
    async fn call(
        &self,
        session: &McpSession,
        tool: &str,
        args: &Value,
        now: f64,
    ) -> Result<Value, DomainError> {
        match tool {
            "list_tasks" => {
                let ready_only = optional_bool(args, "ready_only")?.unwrap_or(false);
                let managed_only = optional_bool(args, "managed_only")?.unwrap_or(false);
                Ok(json!(
                    self.workbench
                        .list_tasks(
                            &session.auth,
                            now,
                            TaskQuery {
                                ready_only,
                                managed_only,
                            },
                        )
                        .await?
                ))
            }
            "get_task_summary" => {
                let task_id = required(args, "task_id")?;
                let limit = optional_i64(args, "limit")?.unwrap_or(50);
                let offset = optional_i64(args, "offset")?.unwrap_or(0);
                if !(1..=200).contains(&limit) {
                    return Err(DomainError::BadRequest(
                        "limit must be between 1 and 200".into(),
                    ));
                }
                if offset < 0 {
                    return Err(DomainError::BadRequest(
                        "offset must be non-negative".into(),
                    ));
                }
                let since_change = optional_i64(args, "since_change")?;
                if since_change.is_some_and(|v| v < 0) {
                    return Err(DomainError::BadRequest(
                        "since_change must be non-negative".into(),
                    ));
                }
                let node_filter = optional_string(args, "node_id")?;
                let task = self
                    .repo
                    .get_task(task_id)
                    .await
                    .map_err(pm_data::DataError::into_domain)?
                    .ok_or_else(|| DomainError::NotFound(task_id.into()))?;
                let all_nodes = self
                    .repo
                    .list_task_nodes(task_id, now)
                    .await
                    .map_err(pm_data::DataError::into_domain)?;
                if let Some(target_node_id) = node_filter.as_deref() {
                    if since_change.is_some() || offset != 0 {
                        return Err(DomainError::BadRequest(
                            "node_id cannot be combined with a paging cursor".into(),
                        ));
                    }
                    let node = all_nodes
                        .iter()
                        .find(|node| node.node_id == target_node_id)
                        .ok_or_else(|| DomainError::NotFound(target_node_id.into()))?;
                    let mut summary = json!({"task": task, "node": node});
                    if let Some(hint) =
                        crate::verifier::import_hints::node_hint(&task, node, &all_nodes)
                    {
                        summary["import_hint"] = json!(hint);
                    }
                    return Ok(summary);
                }
                let mut counts = std::collections::BTreeMap::<String, usize>::new();
                let mut active_parents = std::collections::BTreeSet::<String>::new();
                for node in &all_nodes {
                    *counts.entry(node.status.clone()).or_insert(0) += 1;
                    if node.status != "PRUNED" {
                        if let Some(parent) = &node.parent_node_id {
                            active_parents.insert(parent.clone());
                        }
                    }
                }
                let catalogue_paused = !task.dispatch_enabled && task.pause_reason.is_some();
                let open_dispatchable =
                    if task.status == "ACTIVE" && task.dispatch_enabled && !catalogue_paused {
                        all_nodes
                            .iter()
                            .filter(|node| {
                                node.status == "OPEN"
                                    && !node.dispatch_paused
                                    && !node.has_active_shared_children
                                    && !active_parents.contains(&node.node_id)
                            })
                            .count()
                    } else {
                        0
                    };
                counts.insert("OPEN".into(), open_dispatchable);
                let paused_count = all_nodes
                    .iter()
                    .filter(|node| node.dispatch_paused && node.status != "PRUNED")
                    .count();
                let total_nodes = all_nodes.len();
                let start = offset as usize;
                let end = start.saturating_add(limit as usize).min(total_nodes);
                let nodes = if start >= end {
                    Vec::new()
                } else {
                    all_nodes[start..end].to_vec()
                };
                let failure_history = self
                    .repo
                    .task_failure_history(task_id, now)
                    .await
                    .map_err(pm_data::DataError::into_domain)?;
                Ok(json!({
                    "task": task,
                    "counts": counts,
                    "paused_count": paused_count,
                    "nodes": nodes,
                    "change_cursor": since_change.unwrap_or(0),
                    "next_offset": if end < total_nodes { Some(offset + limit) } else { None::<i64> },
                    "failure_history": failure_history,
                    "policy": "Pages observe current state and are not a frozen snapshot.",
                }))
            }
            "get_merged_proof" => {
                let task_id = required(args, "task_id")?;
                let task = self
                    .repo
                    .get_task(task_id)
                    .await
                    .map_err(pm_data::DataError::into_domain)?
                    .ok_or_else(|| DomainError::NotFound(task_id.into()))?;
                let merged_manifest = task
                    .merged_manifest_json
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<Value>(s).ok());
                Ok(json!({
                    "status": task.status,
                    "backend": task.backend,
                    "module_name": task.module_name,
                    "allowed_imports": task.allowed_imports,
                    "merge_mode": task.merge_mode,
                    "merged_source": task.merged_source,
                    "merged_manifest": merged_manifest,
                    "merge_error": task.merge_error,
                    "compiler_checked": (task.merged_source.is_some() || task.merged_manifest_json.is_some()) && task.backend == "lean",
                    "merged_source_policy": "Merged source or multi-file manifest is released only after the Host merge checks pass.",
                }))
            }
            "get_task_credits" => {
                let task_id = required(args, "task_id")?;
                crate::planner::task_credits(&self.repo, task_id).await
            }
            "get_leaderboard" => {
                let points_board = match &session.points {
                    Some(points) => points.leaderboard().await,
                    None => None,
                };
                let native =
                    crate::live::leaderboard_with_context(&self.repo, &self.leaderboard, now).await;
                match (points_board, native) {
                    (Some(points), Ok(native)) => {
                        let mut payload = crate::points::combine_leaderboards(points, &native);
                        self.leaderboard.redact_value(&mut payload);
                        Ok(payload)
                    }
                    (Some(mut points), Err(_)) => {
                        self.leaderboard.redact_value(&mut points);
                        Ok(points)
                    }
                    (None, Ok(mut native)) => {
                        self.leaderboard.redact_value(&mut native);
                        Ok(native)
                    }
                    (None, Err(error)) => Err(error),
                }
            }
            "get_dispatch_queue" => {
                let query = claim_query(args)?;
                self.workbench
                    .dispatch_queue(&session.auth, now, &query, &self.backend)
                    .await
            }
            "get_cluster_verifiers" => {
                let workers = match &self.verifier_pool {
                    Some(pool) => pool
                        .fetch()
                        .await
                        .map(|snap| snap.workers)
                        .unwrap_or_default(),
                    None => Vec::new(),
                };
                Ok(json!(workers))
            }
            "create_task" => {
                let input = CreateTaskInput {
                    task_id: args
                        .get("task_id")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or(crate::planner::generate_entity_id("task")?),
                    root_node_id: args
                        .get("root_node_id")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or(crate::planner::generate_entity_id("root")?),
                    module_name: required(args, "module_name")?.into(),
                    frozen_statement: required(args, "frozen_statement")?.into(),
                    imports: optional_string_list(args, "imports")?,
                    backend: args
                        .get("backend")
                        .and_then(Value::as_str)
                        .unwrap_or(&self.backend)
                        .into(),
                    allowed_imports: args
                        .get("allowed_imports")
                        .map(|_| optional_string_list(args, "allowed_imports"))
                        .transpose()?,
                    shared_prelude: optional_string(args, "shared_prelude")?.unwrap_or_default(),
                    owner_planner: optional_string(args, "owner_planner")?,
                    co_planners: optional_string_list(args, "co_planners")?,
                    priority: optional_i32(args, "priority")?.unwrap_or(10),
                    tags: optional_string_list(args, "tags")?,
                    dispatch_enabled: optional_bool(args, "dispatch_enabled")?.unwrap_or(true),
                };
                Ok(json!(
                    crate::planner::PlannerWriteService::new(self.repo.clone())
                        .with_planner_can_create_tasks(session.planner_can_create_tasks)
                        .create_task(&actor(session), input)
                        .await?
                ))
            }
            "update_task_policy" => {
                if args.get("expected_co_planners").is_some_and(Value::is_null) {
                    return Err(DomainError::BadRequest(
                        "expected_co_planners must be a list".into(),
                    ));
                }
                if args.get("expected_co_planners").is_some()
                    && args.get("co_planners").is_some_and(Value::is_null)
                {
                    return Err(DomainError::BadRequest(
                        "expected_co_planners requires a co_planners update".into(),
                    ));
                }
                let input = UpdateTaskPolicyInput {
                    task_id: required(args, "task_id")?.into(),
                    priority: optional_i32(args, "priority")?,
                    tags: args
                        .get("tags")
                        .map(|_| optional_string_list(args, "tags"))
                        .transpose()?,
                    expected_tags: args
                        .get("expected_tags")
                        .map(|_| optional_string_list(args, "expected_tags"))
                        .transpose()?,
                    expected_co_planners: args
                        .get("expected_co_planners")
                        .map(|_| optional_string_list(args, "expected_co_planners"))
                        .transpose()?,
                    co_planners: args
                        .get("co_planners")
                        .map(|_| optional_string_list(args, "co_planners"))
                        .transpose()?,
                    dispatch_enabled: optional_bool(args, "dispatch_enabled")?,
                    owner_planner: if args
                        .as_object()
                        .is_some_and(|o| o.contains_key("owner_planner"))
                    {
                        Some(optional_string(args, "owner_planner")?)
                    } else {
                        None
                    },
                };
                Ok(json!(
                    crate::planner::PlannerWriteService::new(self.repo.clone())
                        .update_task_policy(&actor(session), input)
                        .await?
                ))
            }
            "set_node_guidance" => Ok(json!(
                crate::planner::PlannerWriteService::new(self.repo.clone())
                    .set_node_guidance(
                        &actor(session),
                        required(args, "node_id")?,
                        optional_string(args, "guidance")?
                            .unwrap_or_default()
                            .as_str(),
                        None,
                    )
                    .await?
            )),
            "set_node_routing" => {
                let input = SetNodeRoutingInput {
                    node_id: required(args, "node_id")?.into(),
                    difficulty: optional_string(args, "difficulty")?,
                    min_tier: if args.as_object().is_some_and(|o| o.contains_key("min_tier")) {
                        Some(optional_string(args, "min_tier")?)
                    } else {
                        None
                    },
                    preferred_tier: if args
                        .as_object()
                        .is_some_and(|o| o.contains_key("preferred_tier"))
                    {
                        Some(optional_string(args, "preferred_tier")?)
                    } else {
                        None
                    },
                };
                Ok(json!(
                    crate::planner::PlannerWriteService::new(self.repo.clone())
                        .set_node_routing(&actor(session), input)
                        .await?
                ))
            }
            "set_node_dispatch" => {
                let input = parse_dispatch_input(args, session.require_release_epoch)?;
                Ok(json!(
                    crate::planner::PlannerWriteService::new(self.repo.clone())
                        .set_node_dispatch(&actor(session), input, now)
                        .await?
                ))
            }
            "force_release_node" => Ok(json!(
                crate::planner::PlannerWriteService::new(self.repo.clone())
                    .force_release_node(
                        &actor(session),
                        required(args, "node_id")?,
                        optional_string(args, "reason")?
                            .unwrap_or_default()
                            .as_str(),
                        crate::planner::expected_release_epoch(
                            args.get("expected_lease_epoch"),
                            session.require_release_epoch,
                        )?,
                        now
                    )
                    .await?
            )),
            "resolve_failure_aggregate" => Ok(json!(
                crate::planner::PlannerWriteService::new(self.repo.clone())
                    .resolve_failure_aggregate(
                        &actor(session),
                        required_i64(args, "aggregate_id")?,
                        optional_string(args, "reason")?
                            .unwrap_or_default()
                            .as_str(),
                        now,
                    )
                    .await?
            )),
            "replan_node" => {
                reject_embedded_credentials(args)?;
                if args.get("helpers").is_some_and(|v| !v.is_null()) {
                    return Err(DomainError::BadRequest(
                        "use glue_helpers instead of helpers for replan_node".into(),
                    ));
                }
                let node_id = required(args, "node_id")?;
                let has_stmt_or_proof = args.get("new_statement").is_some_and(|v| !v.is_null())
                    || args.get("proof_body").is_some_and(|v| !v.is_null());
                let has_non_empty_list = |key: &str| {
                    args.get(key)
                        .is_some_and(|v| !v.is_null() && v.as_array().is_none_or(|a| !a.is_empty()))
                };
                let has_non_empty_str = |key: &str| {
                    args.get(key).is_some_and(|v| {
                        !v.is_null() && v.as_str().is_none_or(|s| !s.trim().is_empty())
                    })
                };
                let has_decomp_payload = !has_stmt_or_proof
                    && (has_non_empty_list("child_specs")
                        || args.get("glue_proof").is_some_and(|v| !v.is_null())
                        || has_non_empty_str("glue_helpers")
                        || has_non_empty_list("keep_children")
                        || has_non_empty_list("shared_child_ids"));
                let (operation_id, expected_version) = parse_replan_options(args)?;
                if has_decomp_payload {
                    let keep_children = optional_str_list(args, "keep_children")?;
                    let shared_child_ids = optional_str_list(args, "shared_child_ids")?;
                    let children = parse_optional_child_specs(args)?;
                    let glue_proof = required(args, "glue_proof")?.to_string();
                    let glue_helpers = optional_string(args, "glue_helpers")?.unwrap_or_default();
                    Ok(crate::planner::PlannerWriteService::new(self.repo.clone())
                        .with_external_verifier_opt(self.external_verifier.clone())
                        .execute_replan_decomposition_with_options(
                            &actor(session),
                            node_id,
                            keep_children,
                            shared_child_ids,
                            children,
                            glue_proof,
                            glue_helpers,
                            operation_id,
                            expected_version,
                            now,
                        )
                        .await?)
                } else {
                    let req = parse_reset_replan_request(node_id, args, now)?;
                    Ok(json!(
                        self.repo
                            .replan_node_with_options(
                                &actor(session),
                                &req,
                                operation_id,
                                expected_version,
                            )
                            .await?
                    ))
                }
            }
            "review_count_counterexample" => {
                let req = parse_review_count_counterexample_request(args, now)?;
                Ok(json!(
                    self.repo
                        .review_count_counterexample(&actor(session), &req)
                        .await?
                ))
            }
            "review_replan_proposal" => {
                reject_embedded_credentials(args)?;
                let proposal_id = required(args, "proposal_id")?.to_string();
                let decision = required(args, "decision")?;
                match decision {
                    "approve" => {
                        let review_note = optional_string(args, "review_note")?.unwrap_or_default();
                        Ok(crate::planner::PlannerWriteService::new(self.repo.clone())
                            .with_external_verifier_opt(self.external_verifier.clone())
                            .approve_replan_proposal(
                                &actor(session),
                                None,
                                &proposal_id,
                                &review_note,
                                now,
                            )
                            .await?)
                    }
                    "reject" => {
                        let input = RejectReplanProposalInput {
                            proposal_id,
                            review_note: optional_string(args, "review_note")?.unwrap_or_default(),
                            small_case: optional_string(args, "small_case")?.unwrap_or_default(),
                            counterexample: optional_string(args, "counterexample")?
                                .unwrap_or_default(),
                        };
                        Ok(json!(
                            crate::planner::PlannerWriteService::new(self.repo.clone())
                                .reject_replan_proposal(&actor(session), input, now)
                                .await?
                        ))
                    }
                    _ => Err(DomainError::BadRequest(
                        "decision must be approve or reject".into(),
                    )),
                }
            }
            _ => Err(DomainError::BadRequest("unknown planner tool".into())),
        }
    }

    async fn claim_candidates(
        &self,
        session: &McpSession,
        query: &crate::dispatch::DispatchQuery,
        now: f64,
        snapshot: &crate::live::TierSnapshot,
    ) -> Result<Vec<pm_domain::ClaimCandidate>, DomainError> {
        self.workbench
            .dispatch_candidates(&session.auth, now, query, &self.backend, snapshot)
            .await
    }
}

#[cfg(test)]
mod claim_query_tests {
    use super::claim_query;
    use serde_json::json;

    #[test]
    fn claim_query_intersects_tasks_and_preserves_empty_filter() {
        let query = claim_query(&json!({"task_id":"t2", "task_ids":["t1","t2"]})).unwrap();
        assert_eq!(query.task_ids, Some(vec!["t2".into()]));
        let empty = claim_query(&json!({"task_id":"t2", "task_ids":["t1"]})).unwrap();
        assert_eq!(empty.task_ids, Some(Vec::new()));
        let null = claim_query(&json!({"task_ids":null})).unwrap();
        assert_eq!(null.task_ids, None);
    }

    #[test]
    fn claim_query_keeps_tags_exclusions_preferences_and_readiness() {
        let query = claim_query(&json!({
            "required_tags":[" a ","b"], "exclude_task_ids":["t3"],
            "preferred_task_id":"t2", "ready_only":true
        }))
        .unwrap();
        assert_eq!(query.required_tags, vec!["a", "b"]);
        assert_eq!(query.exclude_task_ids, vec!["t3"]);
        assert_eq!(query.preferred_task_id.as_deref(), Some("t2"));
        assert!(query.ready_only);
    }
}

fn parse_replan_options(args: &Value) -> Result<(Option<&str>, Option<i32>), DomainError> {
    // Explicit null must not silently downgrade a guarded replan to a legacy one.
    let operation_id = args
        .get("operation_id")
        .map(|_| required(args, "operation_id"))
        .transpose()?;
    let expected_version = args
        .get("expected_version")
        .map(|v| {
            v.as_i64()
                .and_then(|n| i32::try_from(n).ok())
                .filter(|n| *n > 0)
                .ok_or_else(|| {
                    DomainError::BadRequest("expected_version must be a positive integer".into())
                })
        })
        .transpose()?;
    Ok((operation_id, expected_version))
}

fn parse_reset_replan_request(
    node_id: &str,
    args: &Value,
    now: f64,
) -> Result<ResetNodeReplanRequest, DomainError> {
    let has_keep_children = match args.get("keep_children") {
        None | Some(Value::Null) => false,
        Some(Value::Array(items)) => !items.is_empty(),
        Some(_) => {
            return Err(DomainError::BadRequest(
                "keep_children must be an array".into(),
            ));
        }
    };
    let has_unsupported_payload = has_keep_children
        || args.get("proof_body").is_some_and(|v| !v.is_null())
        || args.get("child_specs").is_some_and(|v| !v.is_null())
        || args.get("glue_proof").is_some_and(|v| !v.is_null());
    if has_unsupported_payload {
        return Err(DomainError::ServiceUnavailable(
            "native replan proof and decomposition verification requires the upstream Lean verifier"
                .into(),
        ));
    }
    if let Some(new_stmt) = args.get("new_statement").filter(|v| !v.is_null()) {
        if !new_stmt.is_string() {
            return Err(DomainError::BadRequest(
                "new_statement must be a string".into(),
            ));
        }
        return Err(DomainError::ServiceUnavailable(
            "native statement changes require upstream Lean revalidation".into(),
        ));
    }
    Ok(ResetNodeReplanRequest {
        node_id: node_id.trim().to_string(),
        now,
    })
}

fn parse_review_count_counterexample_request(
    args: &Value,
    now: f64,
) -> Result<ReviewCountCounterexampleRequest, DomainError> {
    let node_id = required(args, "node_id")?.trim().to_string();
    let failure_id = required_i64(args, "failure_id")?;
    let decision = required(args, "decision")?;
    let confirm = match decision {
        "confirm" => true,
        "dismiss" => false,
        _ => {
            return Err(DomainError::BadRequest(
                "decision must be confirm or dismiss".into(),
            ));
        }
    };
    let review_note = required(args, "review_note")?.trim().to_string();
    if review_note.len() > 2048 {
        return Err(DomainError::BadRequest("review_note is too long".into()));
    }
    Ok(ReviewCountCounterexampleRequest {
        node_id,
        failure_id,
        confirm,
        review_note,
        now,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_pause_only_requires_epoch_when_releasing() {
        let mut args = json!({"node_ids":["n"], "paused":true});
        assert_eq!(
            parse_dispatch_input(&args, true)
                .unwrap()
                .expected_lease_epoch,
            None
        );
        args["force_release"] = json!(true);
        assert!(matches!(
            parse_dispatch_input(&args, true),
            Err(DomainError::Conflict(_))
        ));
        assert_eq!(
            parse_dispatch_input(&args, false)
                .unwrap()
                .expected_lease_epoch,
            None
        );
        args["expected_lease_epoch"] = Value::Null;
        assert!(matches!(
            parse_dispatch_input(&args, false),
            Err(DomainError::BadRequest(_))
        ));
        args["expected_lease_epoch"] = json!(7);
        assert_eq!(
            parse_dispatch_input(&args, true)
                .unwrap()
                .expected_lease_epoch,
            Some(7)
        );
    }

    #[test]
    fn parse_reset_replan_enforces_typed_guards_before_storage() {
        let ok = parse_reset_replan_request(" n1 ", &json!({ "node_id": " n1 " }), 50.0).unwrap();
        assert_eq!(ok.node_id, "n1");
        assert_eq!(ok.now, 50.0);

        assert!(matches!(
            parse_reset_replan_request("n1", &json!({ "keep_children": "bad" }), 50.0),
            Err(DomainError::BadRequest(_))
        ));
        assert!(matches!(
            parse_reset_replan_request("n1", &json!({ "keep_children": ["c1"] }), 50.0),
            Err(DomainError::ServiceUnavailable(_))
        ));
        assert!(matches!(
            parse_reset_replan_request("n1", &json!({ "proof_body": "by trivial" }), 50.0),
            Err(DomainError::ServiceUnavailable(_))
        ));
        assert!(matches!(
            parse_reset_replan_request("n1", &json!({ "new_statement": 123 }), 50.0),
            Err(DomainError::BadRequest(_))
        ));
        assert!(matches!(
            parse_reset_replan_request("n1", &json!({ "new_statement": "theorem x : True" }), 50.0),
            Err(DomainError::ServiceUnavailable(_))
        ));
    }

    #[test]
    fn replan_options_reject_malformed_guards_without_falling_back_to_legacy() {
        assert_eq!(parse_replan_options(&json!({})).unwrap(), (None, None));
        assert_eq!(
            parse_replan_options(&json!({"operation_id":"r-1","expected_version":1})).unwrap(),
            (Some("r-1"), Some(1))
        );
        for invalid in [
            json!({"operation_id":null}),
            json!({"operation_id":4}),
            json!({"operation_id":" "}),
            json!({"expected_version":null}),
            json!({"expected_version":0}),
            json!({"expected_version":"1"}),
            json!({"expected_version":1.5}),
            json!({"expected_version":2147483648_i64}),
        ] {
            assert!(matches!(
                parse_replan_options(&invalid),
                Err(DomainError::BadRequest(_))
            ));
        }
    }

    #[test]
    fn parse_review_count_counterexample_validates_fields_into_typed_dto() {
        let req = parse_review_count_counterexample_request(
            &json!({
                "node_id": " n2 ",
                "failure_id": 7,
                "decision": "confirm",
                "review_note": " confirmed counterexample ",
            }),
            99.0,
        )
        .unwrap();
        assert_eq!(req.node_id, "n2");
        assert_eq!(req.failure_id, 7);
        assert!(req.confirm);
        assert_eq!(req.review_note, "confirmed counterexample");
        assert_eq!(req.now, 99.0);

        let dismiss = parse_review_count_counterexample_request(
            &json!({
                "node_id": "n2",
                "failure_id": 7,
                "decision": "dismiss",
                "review_note": "false positive",
            }),
            99.0,
        )
        .unwrap();
        assert!(!dismiss.confirm);

        for invalid in [
            json!({ "node_id": "n2", "failure_id": 0, "decision": "confirm", "review_note": "ok" }),
            json!({ "node_id": "n2", "failure_id": -3, "decision": "confirm", "review_note": "ok" }),
            json!({ "node_id": "n2", "failure_id": 7, "decision": "maybe", "review_note": "ok" }),
            json!({ "node_id": "n2", "failure_id": 7, "decision": "confirm", "review_note": "x".repeat(2049) }),
        ] {
            assert!(
                matches!(
                    parse_review_count_counterexample_request(&invalid, 99.0),
                    Err(DomainError::BadRequest(_))
                ),
                "expected BadRequest for {invalid}"
            );
        }
    }
}
