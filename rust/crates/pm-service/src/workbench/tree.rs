//! On-demand proof-tree reads. Only the explicit legacy overview uses the
//! unbounded list_workbench_nodes projection.
use super::{
    AuthContext, DataError, DomainError, NodeSummaryRecord, ReadRoute, TaskRepository,
    WorkbenchService,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use pm_data::{TreeCursor, TreeNode};
use pm_domain::{TaskTreeQuery, TreePageQuery};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// Match the participant boundary of MCP list_failure_history.
pub(super) fn can_read_history(auth: &AuthContext) -> bool {
    matches!(
        auth.primary_role.as_deref(),
        Some("prover" | "planner" | "admin")
    )
}

/// Keep the lease projection identical for legacy summaries and paged reads.
/// Expired rows can still carry an owner and epoch in storage.
pub(super) fn node_fields(
    auth: &AuthContext,
    n: &NodeSummaryRecord,
    history: Option<bool>,
) -> Value {
    let draft_agent = auth.agent_id.as_ref().or(auth.member_id.as_ref());
    let leased = n.status == "LEASED";
    let mut node = json!({
        "draft_lease_matches":leased && draft_agent.is_some() && n.claimed_by.as_ref() == draft_agent,
        "node_id":n.node_id,"parent_node_id":n.parent_node_id,"status":n.status,
        "statement":n.statement,"version":n.version,
        "dispatch_paused":n.dispatch_paused,"difficulty":n.difficulty,
        "min_tier":n.min_tier,"preferred_tier":n.preferred_tier,
        "claimed_by":n.claimed_by.as_ref().filter(|_|leased),
        "lease_epoch":leased.then_some(n.lease_epoch),
        "lease_expires_at":n.lease_expires_at.filter(|_|leased),
        "model_id":n.model_id,"model_family":n.model_family,"harness":n.harness,
    });
    if let Some(has_failures) = history.filter(|_| can_read_history(auth)) {
        node["has_failure_history"] = json!(has_failures);
    }
    node
}

fn preview(auth: &AuthContext, item: TreeNode) -> Value {
    let mut node = node_fields(auth, &item.node, item.has_failure_history);
    node["has_children"] = json!(item.has_children);
    node["is_shared"] = json!(item.is_shared);
    if let Some((ids, truncated)) = item.ancestors {
        node["ancestor_ids"] = json!(ids);
        node["ancestors_truncated"] = json!(truncated);
    }
    node
}

// Scope checksum only. A cursor conveys no permission: authorize every request
// and recheck the anchor and revision in the database snapshot of the next page.
fn encode_cursor(
    task_id: &str,
    query: &TreePageQuery,
    history: bool,
    cursor: &TreeCursor,
) -> Result<String, DomainError> {
    let scope = (
        task_id,
        &query.parent_node_id,
        &query.status,
        &query.q,
        history,
        cursor,
    );
    let encode_error = |_| DomainError::Internal("tree cursor encoding failed".into());
    let checksum = Sha256::digest(serde_json::to_vec(&scope).map_err(encode_error)?);
    let payload = serde_json::to_vec(&(cursor, hex::encode(checksum))).map_err(encode_error)?;
    Ok(URL_SAFE_NO_PAD.encode(payload))
}

fn decode_cursor(
    task_id: &str,
    query: &TreePageQuery,
    history: bool,
    token: &str,
) -> Result<TreeCursor, DomainError> {
    let invalid = || DomainError::BadRequest("invalid tree cursor".into());
    let payload = URL_SAFE_NO_PAD.decode(token).map_err(|_| invalid())?;
    let (cursor, _): (TreeCursor, String) =
        serde_json::from_slice(&payload).map_err(|_| invalid())?;
    if cursor.node_id.contains('\0') || encode_cursor(task_id, query, history, &cursor)? != token {
        return Err(invalid());
    }
    Ok(cursor)
}

impl<R: TaskRepository> WorkbenchService<R> {
    pub async fn task_tree(
        &self,
        auth: &AuthContext,
        now: f64,
        task_id: &str,
        query: &TaskTreeQuery,
    ) -> Result<Value, DomainError> {
        auth.authorize(ReadRoute::Tasks)?;
        let history = can_read_history(auth);
        let project = |rows: Vec<TreeNode>| {
            rows.into_iter()
                .map(|item| preview(auth, item))
                .collect::<Vec<_>>()
        };
        match query {
            TaskTreeQuery::Overview { include_context } => {
                let mut data = self
                    .repo
                    .tree_overview(task_id, now, history, *include_context)
                    .await
                    .map_err(DataError::into_domain)?;
                if !history {
                    data.counts.remove("FAILED_HISTORY");
                }
                let t = data.task;
                let mut view = json!({
                    "task_id":t.task_id, "module_name":t.module_name, "status":t.status, "backend":t.backend,
                    "owner_planner":t.owner_planner, "co_planners":t.co_planners, "priority":t.priority, "tags":t.tags,
                    "catalogue_paused":!t.dispatch_enabled && t.pause_reason.is_some(), "dispatch_enabled":t.dispatch_enabled,
                    "open_nodes":t.open_nodes, "leased_nodes":t.leased_nodes, "needs_replan_nodes":t.needs_replan_nodes,
                    "paused_count":t.paused_count, "total_leaves":t.total_leaves, "verified_leaves":t.verified_leaves,
                    "merge_mode":data.merge_mode, "pruned_nodes_count":data.pruned_nodes_count, "server_time":now,
                    "counts":data.counts, "root":data.root.map(|root| preview(auth, root)),
                });
                if let Some(context) = data.context.filter(|_| *include_context) {
                    view["imports"] = json!(context.imports);
                    view["frozen_statement"] = json!(context.frozen_statement);
                    view["shared_prelude"] = json!(context.shared_prelude);
                }
                Ok(view)
            }
            TaskTreeQuery::Editor => {
                if !self
                    .repo
                    .task_exists(task_id)
                    .await
                    .map_err(DataError::into_domain)?
                {
                    return Err(DomainError::NotFound(task_id.into()));
                }
                let rows = self
                    .repo
                    .editor_nodes(task_id, now)
                    .await
                    .map_err(DataError::into_domain)?;
                let draft_agent = auth.agent_id.as_ref().or(auth.member_id.as_ref());
                let nodes = rows
                    .into_iter()
                    .map(|n| {
                        let mut node =
                            json!({"node_id":n.node_id,"version":n.version,"status":n.status});
                        if n.dispatch_paused {
                            node["dispatch_paused"] = json!(true);
                        }
                        if n.status == "LEASED" {
                            node["draft_lease_matches"] = json!(
                                draft_agent.is_some() && n.claimed_by.as_ref() == draft_agent
                            );
                            node["claimed_by"] = json!(n.claimed_by);
                            node["lease_epoch"] = json!(n.lease_epoch);
                            node["lease_expires_at"] = json!(n.lease_expires_at);
                        }
                        node
                    })
                    .collect();
                let mut view = json!({"task_id":task_id,"server_time":now});
                view["nodes"] = Value::Array(nodes);
                if auth.planner() || auth.roles.contains("prover") {
                    let pending = self
                        .repo
                        .list_pending_replan_proposals(task_id)
                        .await
                        .map_err(DataError::into_domain)?;
                    view["pending_proposals"] = json!(pending);
                }
                Ok(view)
            }
            TaskTreeQuery::Nodes(page) => {
                if page.status == "FAILED_HISTORY" && !history {
                    return Err(DomainError::Forbidden(
                        "failure history not available".into(),
                    ));
                }
                let cursor = page
                    .after
                    .as_deref()
                    .map(|token| decode_cursor(task_id, page, history, token))
                    .transpose()?;
                let (items, next) = self
                    .repo
                    .tree_page(task_id, now, history, page, cursor.as_ref())
                    .await
                    .map_err(DataError::into_domain)?;
                let token = next
                    .as_ref()
                    .map(|anchor| encode_cursor(task_id, page, history, anchor))
                    .transpose()?;
                Ok(json!({"task_id":task_id,"items":project(items),"next_cursor":token}))
            }
            TaskTreeQuery::Path { node_id, limit } => {
                let (items, next) = self
                    .repo
                    .tree_path(task_id, now, history, node_id, *limit)
                    .await
                    .map_err(DataError::into_domain)?;
                Ok(json!({"task_id":task_id,"items":project(items),"next_parent_id":next}))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_binds_canonical_scope_not_page_size() {
        let TaskTreeQuery::Nodes(mut query) =
            TaskTreeQuery::nodes(&[("q".into(), "定位".into())]).unwrap()
        else {
            unreachable!()
        };
        let key = TreeCursor {
            revision: 9,
            seq: i64::MAX,
            node_id: "test:node".into(),
            version: 3,
        };
        let token = encode_cursor("T", &query, true, &key).unwrap();
        query.limit = 1;
        assert_eq!(decode_cursor("T", &query, true, &token).unwrap(), key);
        assert!(decode_cursor("U", &query, true, &token).is_err());
        assert!(decode_cursor("T", &query, false, &token).is_err());
        query.status = "OPEN".into();
        assert!(decode_cursor("T", &query, true, &token).is_err());
        assert!(decode_cursor("T", &query, true, "malformed").is_err());
    }

    #[test]
    fn preview_never_exposes_unavailable_history_or_stale_lease() {
        let auth = AuthContext {
            member_id: Some("Ada".into()),
            ..Default::default()
        };
        let row = NodeSummaryRecord {
            status: "OPEN".into(),
            claimed_by: Some("Ada".into()),
            lease_epoch: 5,
            lease_expires_at: Some(1.),
            ..Default::default()
        };
        let item = node_fields(&auth, &row, Some(true));
        assert!(item.get("has_failure_history").is_none());
        assert!(item["claimed_by"].is_null());
        assert!(item["lease_epoch"].is_null());
        assert!(item["lease_expires_at"].is_null());
        assert_eq!(item["draft_lease_matches"], false);
    }
}
