mod capacity;
mod nodes;
mod proposals;
mod readiness;
#[cfg(test)]
mod tests;

use self::capacity::merge_capacity;
use self::nodes::NodeContext;
use self::proposals::{proposals_json, OVERVIEW_MAX_PROPOSALS};
pub(super) use self::readiness::{compute_assemblable_nodes, single_node_solvability};
use super::*;

pub(super) struct OverviewOptions {
    pub limit: usize,
    pub offset: usize,
    pub node_id: Option<String>,
    pub include_pruned: bool,
}

impl Default for OverviewOptions {
    fn default() -> Self {
        Self {
            limit: 50,
            offset: 0,
            node_id: None,
            include_pruned: true,
        }
    }
}

fn clip_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        let mut out: String = text.chars().take(max_chars).collect();
        out.push_str("...[truncated]");
        out
    }
}

pub(super) fn build_task_overview_payload_with_options(
    bundle: &TaskOverviewBundle,
    evidence: &dyn ImportEvidence,
    _observed_verifier_ready: bool,
    verification_job_access: &BTreeMap<String, bool>,
    now: f64,
    options: &OverviewOptions,
) -> Value {
    let nonce = generate_untrusted_nonce();
    let delimiter = format!("PM_UNTRUSTED_{nonce}");
    let t = &bundle.task;
    let check_label = if t.backend == "lean" {
        "LEAN_CHECKED"
    } else {
        "MOCK_CHECKED"
    };

    let pruned: BTreeSet<_> = bundle
        .nodes
        .iter()
        .filter(|n| n.status == "PRUNED")
        .map(|n| n.node_id.as_str())
        .collect();
    // Keep the historical topology in the response. Only live edges take
    // part in assembly and the leaf count.
    let mut shared_by_parent: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut active_shared: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (parent, child) in &bundle.shared_edges {
        shared_by_parent.entry(parent).or_default().push(child);
        if !pruned.contains(child.as_str()) {
            active_shared.entry(parent).or_default().push(child);
        }
    }
    let assemblable = compute_assemblable_nodes(bundle, &active_shared);

    let active_parents: BTreeSet<&str> = bundle
        .nodes
        .iter()
        .filter(|n| n.status != "PRUNED")
        .filter_map(|n| n.parent_node_id.as_deref())
        .chain(active_shared.keys().copied())
        .collect();
    let ready_deps: BTreeSet<&str> = bundle
        .nodes
        .iter()
        .filter(|n| matches!(n.status.as_str(), "VERIFIED" | "DECOMPOSED"))
        .map(|n| n.node_id.as_str())
        .collect();

    let catalogue_paused = !t.dispatch_enabled && t.pause_reason.is_some();
    let task_eligible = t.status == "ACTIVE" && t.dispatch_enabled;

    let open_leaf_count = bundle
        .nodes
        .iter()
        .filter(|n| {
            task_eligible
                && n.status == "OPEN"
                && !n.dispatch_paused
                && !active_parents.contains(n.node_id.as_str())
        })
        .count() as i64;
    let leased_count = bundle.nodes.iter().filter(|n| n.status == "LEASED").count() as i64;
    let verified_leaves = bundle
        .nodes
        .iter()
        .filter(|n| n.status == "VERIFIED" && !active_parents.contains(n.node_id.as_str()))
        .count() as i64;
    let total_leaves = bundle
        .nodes
        .iter()
        .filter(|n| n.status != "PRUNED" && !active_parents.contains(n.node_id.as_str()))
        .count() as i64;
    let needs_replan_nodes = bundle
        .nodes
        .iter()
        .filter(|n| n.status == "NEEDS_REPLAN")
        .count() as i64;
    let paused_count = bundle
        .nodes
        .iter()
        .filter(|n| {
            n.dispatch_paused && matches!(n.status.as_str(), "OPEN" | "LEASED" | "NEEDS_REPLAN")
        })
        .count() as i64;

    let summary_record = TaskSummaryRecord {
        task_id: t.task_id.clone(),
        module_name: t.module_name.clone(),
        status: t.status.clone(),
        backend: t.backend.clone(),
        owner_planner: t.owner_planner.clone(),
        co_planners: t.co_planners.clone(),
        priority: t.priority,
        tags: t.tags.clone(),
        dispatch_enabled: t.dispatch_enabled,
        pause_reason: t.pause_reason.clone(),
        open_nodes: open_leaf_count,
        leased_nodes: leased_count,
        verified_leaves,
        total_leaves,
        needs_replan_nodes,
        paused_count,
        pending_replan_proposals: bundle.pending_proposals.len() as i64,
        recent_activity_at: None,
    };
    let summary_nodes: Vec<NodeSummaryRecord> = bundle
        .nodes
        .iter()
        .map(|n| NodeSummaryRecord {
            has_active_shared_children: active_shared.contains_key(n.node_id.as_str()),
            task_id: t.task_id.clone(),
            node_id: n.node_id.clone(),
            parent_node_id: n.parent_node_id.clone(),
            statement: n.statement.clone(),
            imports: n.imports.clone(),
            depends_on: n.depends_on.clone(),
            version: n.version,
            status: n.status.clone(),
            dispatch_paused: n.dispatch_paused,
            difficulty: n.difficulty.clone(),
            min_tier: n.min_tier.clone(),
            preferred_tier: n.preferred_tier.clone(),
            claimed_by: n.claimed_by.clone(),
            model_id: n.model_id.clone(),
            model_family: n.model_family.clone(),
            harness: n.harness.clone(),
            lease_expires_at: n.lease_expires_at,
            lease_epoch: 0,
            seq: 0,
        })
        .collect();
    let task_solvability = solvability(
        &summary_record,
        &summary_nodes,
        evidence,
        Some(&bundle.failure_history),
    );

    let mut cache_by_node: BTreeMap<&str, Vec<&OverviewNegativeCacheRecord>> = BTreeMap::new();
    let mut negative_cache_by_id: HashMap<i64, &OverviewNegativeCacheRecord> = HashMap::new();
    for entry in &bundle.negative_cache {
        cache_by_node
            .entry(entry.node_id.as_str())
            .or_default()
            .push(entry);
        negative_cache_by_id.insert(entry.id, entry);
    }
    let mut failures_by_node: BTreeMap<&str, Vec<TaskFailureClassRecord>> = BTreeMap::new();
    for f in &bundle.failure_history {
        failures_by_node
            .entry(f.node_id.as_str())
            .or_default()
            .push(f.clone());
    }
    let overview_nodes_by_id: HashMap<&str, &OverviewNodeRecord> = bundle
        .nodes
        .iter()
        .map(|n| (n.node_id.as_str(), n))
        .collect();

    let nodes_total = bundle.nodes.len();
    let pruned_nodes_total = pruned.len();
    let active_nodes_total = nodes_total.saturating_sub(pruned_nodes_total);
    let filtered_nodes: Vec<&OverviewNodeRecord> = bundle
        .nodes
        .iter()
        .filter(|n| {
            if let Some(ref target) = options.node_id {
                n.node_id == *target
            } else {
                options.include_pruned || n.status != "PRUNED"
            }
        })
        .collect();
    let filtered_nodes_total = filtered_nodes.len();
    let page_slice = if options.offset >= filtered_nodes_total {
        &[][..]
    } else {
        let end = options
            .offset
            .saturating_add(options.limit.max(1))
            .min(filtered_nodes_total);
        &filtered_nodes[options.offset..end]
    };
    let has_more_nodes = options.offset.saturating_add(page_slice.len()) < filtered_nodes_total;
    let next_offset = has_more_nodes.then_some(options.offset + page_slice.len());

    let nodes_json = NodeContext {
        shared_by_parent: &shared_by_parent,
        assemblable: &assemblable,
        active_parents: &active_parents,
        ready_deps: &ready_deps,
        summary_record: &summary_record,
        cache_by_node: &cache_by_node,
        failures_by_node: &failures_by_node,
        overview_nodes_by_id: &overview_nodes_by_id,
        task_eligible,
    }
    .render_page(
        page_slice,
        evidence,
        verification_job_access,
        now,
        &nonce,
        check_label,
    );

    let aggregates_json: Vec<Value> = bundle
        .failure_aggregates
        .iter()
        .map(|agg| {
            json!({
                "aggregate_id": agg.aggregate_id,
                "node_version": agg.node_version,
                "failure_class": agg.failure_class,
                "prerequisite": spotlight_untrusted(&agg.prerequisite, &nonce),
                "status": agg.status,
                "failure_count": agg.failure_count,
                "streak_count": agg.streak_count,
                "member_count": agg.member_keys.len(),
                "node_ids": agg.node_ids,
                "paused_node_ids": agg.paused_node_ids,
                "pause_threshold": agg.pause_threshold,
                "last_failure_id": agg.last_failure_id,
                "created_at": agg.created_at,
                "updated_at": agg.updated_at,
                "resolved_at": agg.resolved_at,
                "resolution_reason": clean_peer_text(&agg.resolution_reason),
            })
        })
        .collect();

    let pending_proposals_total = bundle.pending_proposals.len();
    let pending_proposals_truncated = pending_proposals_total > OVERVIEW_MAX_PROPOSALS;
    let proposals_json = proposals_json(bundle, &nonce, check_label);

    let notes_json: Vec<Value> = bundle
        .recent_notes
        .iter()
        .map(|note| {
            let content = crate::workbench::spotlight_note_content(
                &note.content,
                &note.authority,
                &note.kind,
                &delimiter,
            );
            json!({
                "note_id": note.note_id,
                "task_id": note.task_id,
                "node_id": note.node_id,
                "author_member": note.author_member,
                "author_role": note.author_role,
                "kind": note.kind,
                "authority": note.authority,
                "content": content,
                "created_at": note.created_at,
            })
        })
        .collect();

    let exploration = match &bundle.exploration {
        Some(exp) => json!({
            "enabled": exp.enabled,
            "max_active": exp.max_active,
            "draft_limit": exp.draft_limit,
            "drafts_used": exp.drafts_used,
            "pending_decisions": exp.pending_decisions,
        }),
        None => json!({"enabled": false}),
    };

    let failure_history_json: Vec<Value> = bundle
        .failure_history
        .iter()
        .map(|failure| {
            let (refs, refs_truncated) = negative_cache_by_id
                .get(&failure.latest_id)
                .map(|row| verification_job_refs(row, verification_job_access))
                .unwrap_or_else(|| (Vec::new(), true));
            json!({
                "node_id": failure.node_id,
                "failure_class": failure.failure_class,
                "count": failure.count,
                "latest_id": failure.latest_id,
                "verification_job_refs": refs,
                "verification_job_refs_truncated": refs_truncated,
            })
        })
        .collect();

    let mut overview = json!({
        "task_id": t.task_id,
        "module_name": t.module_name,
        "frozen_statement": t.frozen_statement,
        "shared_prelude": t.shared_prelude,
        "status": t.status,
        "backend": t.backend,
        "merge_error": t.merge_error,
        "owner_planner": t.owner_planner,
        "co_planners": t.co_planners,
        "priority": t.priority,
        "tags": t.tags,
        "catalogue_paused": catalogue_paused,
        "dispatch_enabled": t.dispatch_enabled,
        "imports": t.imports,
        "allowed_imports": t.allowed_imports,
        "paused_count": paused_count,
        "attribution_policy": ATTRIBUTION_POLICY,
        "solvability": task_solvability,
        "solvability_tags": task_solvability.tags,
        "nodes": nodes_json,
        "nodes_total": nodes_total,
        "active_nodes_total": active_nodes_total,
        "pruned_nodes_total": pruned_nodes_total,
        "returned_nodes": page_slice.len(),
        "offset": options.offset,
        "limit": options.limit,
        "has_more": has_more_nodes,
        "next_offset": next_offset,
        "failure_aggregates": aggregates_json,
        "pending_proposals": proposals_json,
        "pending_proposals_total": pending_proposals_total,
        "pending_proposals_truncated": pending_proposals_truncated,
        "recent_notes": notes_json,
        "failure_history": failure_history_json,
        "exploration": exploration,
        "untrusted_data_delimiter": delimiter,
        "peer_policy": PEER_POLICY,
    });
    if t.backend == "lean" {
        overview["merge_capacity"] = merge_capacity(bundle, &overview_nodes_by_id, &active_shared);
    }
    overview
}
