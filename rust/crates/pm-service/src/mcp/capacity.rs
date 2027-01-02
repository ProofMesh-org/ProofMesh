//! Opt-in byte accounting. Never include proof text in this response.
use crate::verifier::assembly::MAX_MERGED_SOURCE_BYTES as TASK_FRAGMENT_LIMIT;
use pm_domain::{DomainError, OverviewNodeRecord, ReplanBudget, TaskOverviewBundle};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};

pub(super) fn submission_capacity(used: usize, merge_mode: &str) -> Value {
    let mut summary = json!({
        "used_bytes": used,
        "limit_bytes": TASK_FRAGMENT_LIMIT,
        "over_by_bytes": used.saturating_sub(TASK_FRAGMENT_LIMIT),
        "remaining_bytes": TASK_FRAGMENT_LIMIT.saturating_sub(used),
        "scope": "single_file_stored_fragments",
        "merge_mode": merge_mode,
        "advisory_only": true,
    });
    if used >= TASK_FRAGMENT_LIMIT {
        summary["warning"] = json!("Stored fragments have reached the single-file merge threshold. Node submissions remain eligible under the selected channel's limits (default or PMEV when enabled). Single-file replans above the threshold must strictly reduce bytes. Tasks already in multi_file have no aggregate single-file budget. Planners can inspect_task(view='overview', capacity_preview={}).");
    }
    summary
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Preview {
    keep_children: Vec<String>,
    glue_proof_bytes: Option<u32>,
    glue_helpers_bytes: u32,
    new_child_statement_bytes: u32,
}

fn charged(node: &OverviewNodeRecord) -> usize {
    if matches!(node.status.as_str(), "VERIFIED" | "DECOMPOSED") {
        node.statement.len() + node.assembly_fragment_bytes as usize
    } else {
        0
    }
}

pub(super) fn preview(
    bundle: &TaskOverviewBundle,
    args: &Value,
    target: Option<&str>,
    offset: usize,
    limit: usize,
) -> Result<Value, DomainError> {
    if bundle.task.backend != "lean" {
        return Err(DomainError::BadRequest(
            "capacity_preview requires a Lean task".into(),
        ));
    }
    if !args.is_object() {
        return Err(DomainError::BadRequest(
            "capacity_preview must be an object".into(),
        ));
    }
    let plan: Preview = serde_json::from_value(args.clone()).map_err(|_| {
        DomainError::BadRequest(
            "invalid capacity_preview: provide keep_children and/or unsigned byte counts".into(),
        )
    })?;
    if plan.keep_children.len() > 8 {
        return Err(DomainError::BadRequest("at most 8 keep_children".into()));
    }
    if target.is_none() && !args.as_object().is_some_and(|m| m.is_empty()) {
        return Err(DomainError::BadRequest(
            "capacity_preview options require node_id".into(),
        ));
    }
    if plan.glue_proof_bytes.is_none()
        && (plan.new_child_statement_bytes != 0 || plan.glue_helpers_bytes != 0)
    {
        return Err(DomainError::BadRequest(
            "projection requires glue_proof_bytes".into(),
        ));
    }
    let nodes: Vec<_> = bundle
        .nodes
        .iter()
        .filter(|n| n.status != "PRUNED")
        .collect();
    let ids: HashMap<_, _> = nodes
        .iter()
        .enumerate()
        .map(|(i, n)| (n.node_id.as_str(), i))
        .collect();
    let base = bundle.task.frozen_statement.len() + bundle.task.shared_prelude.len();
    let used = base + nodes.iter().map(|n| charged(n)).sum::<usize>();
    let mut children = vec![Vec::new(); nodes.len()];
    let mut links = Vec::new();
    for (i, n) in nodes.iter().enumerate() {
        if let Some(&parent) = n.parent_node_id.as_deref().and_then(|id| ids.get(id)) {
            children[parent].push(i);
        }
        for dep in &n.depends_on {
            if let Some(&other) = ids.get(dep.as_str()) {
                links.push((i, other, "depends_on"));
            }
        }
    }
    for (from, to) in &bundle.shared_edges {
        if let (Some(&a), Some(&b)) = (ids.get(from.as_str()), ids.get(to.as_str())) {
            links.push((a, b, "shared_child"));
        }
    }
    let graph = Graph {
        nodes,
        children,
        links,
        used,
        merge_mode: &bundle.task.merge_mode,
    };
    let page = if let Some(id) = target {
        let index = *ids
            .get(id)
            .ok_or_else(|| DomainError::NotFound("active capacity target not found".into()))?;
        vec![graph.describe(index, &plan, true)?]
    } else {
        (0..graph.nodes.len())
            .skip(offset)
            .take(limit)
            .map(|i| graph.describe(i, &plan, false))
            .collect::<Result<Vec<_>, _>>()?
    };
    Ok(json!({
        "task_id":bundle.task.task_id, "preview_only":true,
        "submission_capacity":submission_capacity(used, &bundle.task.merge_mode),
        "single_file_recovery":bundle.single_file_recovery,
        "base_bytes":base, "active_nodes":graph.nodes.len(), "nodes":page,
        "note":"Byte projection only. Subtrees overlap. Recheck dependencies, version, glue and final rendered size before delivery."
    }))
}

struct Graph<'a> {
    nodes: Vec<&'a OverviewNodeRecord>,
    children: Vec<Vec<usize>>,
    links: Vec<(usize, usize, &'static str)>,
    used: usize,
    merge_mode: &'a str,
}

impl Graph<'_> {
    fn describe(&self, root: usize, plan: &Preview, detailed: bool) -> Result<Value, DomainError> {
        let target = self.nodes[root];
        // keep_children retains an entire direct branch. A surviving external
        // reference to a grandchild therefore protects its whole branch.
        let keep: BTreeSet<_> = self.children[root]
            .iter()
            .copied()
            .filter(|&i| plan.keep_children.contains(&self.nodes[i].node_id))
            .collect();
        if keep.len() != plan.keep_children.len() {
            return Err(DomainError::BadRequest(
                "keep_children must name distinct active direct children".into(),
            ));
        }
        let mut branch = vec![None; self.nodes.len()];
        let mut subtree = Vec::new();
        let mut stack: Vec<_> = self.children[root]
            .iter()
            .copied()
            .map(|i| (i, i))
            .collect();
        while let Some((i, b)) = stack.pop() {
            if i == root || branch[i].replace(b).is_some() {
                return Err(DomainError::Conflict("cycle in active parent links".into()));
            }
            subtree.push((i, b));
            stack.extend(self.children[i].iter().copied().map(|child| (child, b)));
        }
        let mut protected = keep.clone();
        let mut links_by_branch: HashMap<usize, Vec<usize>> = HashMap::new();
        let mut external = BTreeSet::new();
        let mut links = Vec::new();
        let mut cross_count = 0;
        for &(from, to, kind) in &self.links {
            let src = branch[from];
            let dst = branch[to];
            if src == dst && from != root && to != root {
                continue;
            }
            if let Some(b) = dst {
                match src {
                    Some(source) => links_by_branch.entry(source).or_default().push(b),
                    None if from == root && kind == "shared_child" => continue,
                    None => {
                        protected.insert(b);
                    }
                }
            } else if to != root {
                external.insert(to);
            }
            cross_count += 1;
            if detailed && links.len() < 64 {
                links.push(json!({"from":self.nodes[from].node_id, "to":self.nodes[to].node_id, "via":kind}));
            }
        }
        // A retained child may itself require another branch to survive.
        let mut work: Vec<_> = protected.iter().copied().collect();
        while let Some(i) = work.pop() {
            for &j in links_by_branch.get(&i).into_iter().flatten() {
                if protected.insert(j) {
                    work.push(j);
                }
            }
        }

        let mut excluded = charged(target);
        let mut kept_bytes = 0;
        let mut pinned_bytes = 0;
        let mut affected = Vec::new();
        if target.status == "VERIFIED" {
            affected.push(&target.node_id);
        }
        for (i, b) in subtree {
            let n = self.nodes[i];
            if keep.contains(&b) {
                kept_bytes += charged(n);
            } else if protected.contains(&b) {
                pinned_bytes += charged(n);
            } else {
                excluded += charged(n);
                if n.status == "VERIFIED" {
                    affected.push(&n.node_id);
                }
            }
        }
        let mut row = json!({
            "node_id":target.node_id, "version":target.version, "status":target.status,
            "statement_bytes":target.statement.len(),
            "body_bytes":target.assembly_fragment_bytes - target.assembly_helper_bytes,
            "helper_bytes":target.assembly_helper_bytes, "charged_bytes":charged(target),
            "exclusive_bytes":excluded, "kept_bytes":kept_bytes, "pinned_branch_bytes":pinned_bytes,
            "external_reference_bytes":external.iter().map(|&i| charged(self.nodes[i])).sum::<usize>(),
            "max_reclaimable_bytes":excluded.saturating_sub(target.statement.len()),
            "affected_verified_count":affected.len(),
            "additional_keeps_required":protected.len()-keep.len(),
        });
        if detailed {
            row["affected_verified_ids"] = json!(affected.iter().take(64).collect::<Vec<_>>());
            row["cross_link_count"] = json!(cross_count);
            row["cross_links"] = json!(links);
            row["additional_keep_children"] = json!(protected
                .difference(&keep)
                .take(64)
                .map(|&i| &self.nodes[i].node_id)
                .collect::<Vec<_>>());
            if protected == keep {
                if let Some(proof) = plan.glue_proof_bytes {
                    // New declarations count for this edit, though the children
                    // start OPEN and do not yet have charged proofs.
                    let after = (self.used - excluded) as u64
                        + target.statement.len() as u64
                        + u64::from(proof)
                        + u64::from(plan.glue_helpers_bytes);
                    let projected = after + u64::from(plan.new_child_statement_bytes);
                    let budget = ReplanBudget {
                        current_bytes: self.used as u64,
                        projected_bytes: projected,
                    };
                    row["projection"] = json!({
                        "replan_budget_allowed":budget.allowed_for_mode(self.merge_mode),
                        "before_bytes":self.used, "excluded_bytes":excluded, "stored_after_bytes":after,
                        "projected_bytes":projected, "fits_single_file_budget":projected <= TASK_FRAGMENT_LIMIT as u64,
                    });
                }
            }
        }
        Ok(row)
    }
}
