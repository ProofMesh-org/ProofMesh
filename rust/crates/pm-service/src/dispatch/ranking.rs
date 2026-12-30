use super::{
    assemblable_set, node_solvability, rank_less, DispatchPreview, DispatchQuery,
    DispatchTaskBundle, PreviewEntry, RankParts, RankedNode,
};
use crate::live::tiers::{tier_rank, TierConfig};
use crate::workbench::ImportEvidence;
use pm_domain::{DispatchNodeRow, SkeletonHoleReceipt};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// Retired `model_tiers.tier_distance`: the absolute rank distance between
/// the caller tier and the node target; a preferred tier wins over the
/// difficulty target rank (`hard` 4, `normal` 2, `chore` 1). The schema
/// constrains difficulty to those three values; the fallback keeps a stray
/// value from panicking where the retired code would have raised.
pub fn tier_distance(caller_tier: &str, difficulty: &str, preferred_tier: Option<&str>) -> i64 {
    let target = match preferred_tier {
        Some(tier) => tier_rank(tier) as i64,
        None => match difficulty {
            "hard" => 4,
            "chore" => 1,
            _ => 2,
        },
    };
    (tier_rank(caller_tier) as i64 - target).abs()
}

pub(crate) fn eligible_holes<'a>(
    receipt: &'a SkeletonHoleReceipt,
    tiers: &TierConfig,
) -> impl Iterator<Item = &'a str> {
    let author = receipt
        .author_tier
        .clone()
        .unwrap_or_else(|| tiers.tier_for(&receipt.model_id, Some(&receipt.member_key)));
    receipt
        .holes
        .as_array()
        .filter(|_| tier_rank(&author) > tier_rank("C"))
        .into_iter()
        .flatten()
        .filter_map(|hole| hole.get("node_id")?.as_str())
}

/// Retired `service._claim_tier_block`: which tier scope keeps this caller
/// off the node. The queue path never passes `manual_takeover`, so the
/// minimum-tier block always applies. Skeleton-only tiers (C/U) may only
/// take version-1 nodes that sit in a higher-tier author's hole set; hard
/// holes are reported separately.
pub fn claim_tier_block(
    min_tier: Option<&str>,
    version: i32,
    difficulty: &str,
    caller_tier: &str,
    node_id: &str,
    holes: &BTreeSet<String>,
) -> Option<&'static str> {
    if let Some(minimum) = min_tier.filter(|tier| !tier.is_empty()) {
        if tier_rank(caller_tier) < tier_rank(minimum) {
            return Some("minimum");
        }
    }
    if matches!(caller_tier, "C" | "U") {
        if version != 1 || !holes.contains(node_id) {
            return Some("skeleton");
        }
        if difficulty == "hard" {
            return Some("hard_skeleton");
        }
    }
    None
}

fn dependency_inputs<'a>(
    node: &'a DispatchNodeRow,
    nodes_by_id: &HashMap<&str, &'a DispatchNodeRow>,
) -> (bool, BTreeSet<&'a str>) {
    let mut ready = true;
    let mut imports: BTreeSet<_> = node.imports.iter().map(String::as_str).collect();
    for id in &node.depends_on {
        if let Some(dep) = nodes_by_id.get(id.as_str()) {
            ready &= matches!(dep.status.as_str(), "VERIFIED" | "DECOMPOSED");
            imports.extend(dep.imports.iter().map(String::as_str));
        } else {
            ready = false;
        }
    }
    (ready, imports)
}

pub(super) fn rank_dispatch<'a>(
    bundles: &'a [DispatchTaskBundle],
    caller_tier: &str,
    query: &DispatchQuery,
    evidence: &dyn ImportEvidence,
    tiers: &TierConfig,
    mut preview: Option<&mut DispatchPreview>,
) -> Vec<RankedNode<'a>> {
    let mut ranked = Vec::new();
    let family = if query.model_family == "unknown" {
        let canonical = tiers.canonical(&query.model_id, &tiers.tier_overrides);
        super::infer_model_family(&canonical, "unknown")
            .expect("automatic family inference cannot fail")
    } else {
        query.model_family.clone()
    };
    let skeleton_caller = matches!(caller_tier, "C" | "U");

    for bundle in bundles {
        let task = &bundle.task;
        let nodes = &bundle.nodes;
        let nodes_by_id: HashMap<&str, &DispatchNodeRow> =
            nodes.iter().map(|n| (n.node_id.as_str(), n)).collect();
        let leased = nodes.iter().filter(|n| n.status == "LEASED").count() as i64;
        let load = leased as f64 / task.priority.max(1) as f64;
        let parents: HashSet<&str> = nodes
            .iter()
            .filter_map(|n| n.parent_node_id.as_deref())
            .collect();
        let paused_count = nodes
            .iter()
            .filter(|n| {
                n.dispatch_paused && matches!(n.status.as_str(), "OPEN" | "LEASED" | "NEEDS_REPLAN")
            })
            .count() as i64;
        let is_leaf = |n: &DispatchNodeRow| {
            !n.has_active_shared_children() && !parents.contains(n.node_id.as_str())
        };
        let open_nodes = nodes
            .iter()
            .filter(|n| n.status == "OPEN" && !n.dispatch_paused && is_leaf(n))
            .count() as i64;

        // Task-level solvability through the catalogue projection's own code
        // path; the completed-task override never fires here (the queue only
        // carries ACTIVE tasks).
        let task_record = pm_domain::TaskSummaryRecord {
            task_id: task.task_id.clone(),
            status: "ACTIVE".into(),
            tags: task.tags.clone(),
            open_nodes,
            ..Default::default()
        };
        if let Some(view) = preview.as_deref_mut() {
            view.paused_count += paused_count;
            let leaves = nodes
                .iter()
                .filter(|n| n.status == "OPEN" && !n.dispatch_paused && is_leaf(n))
                .map(|n| dependency_inputs(n, &nodes_by_id));
            let task_solvability = crate::workbench::solvability_for_leaves(
                &task_record,
                leaves,
                evidence,
                Some(&bundle.failures),
            );

            view.active_tasks.push(json!({
                "task_id": task.task_id, "module_name": task.module_name,
                "owner_planner": task.owner_planner, "priority": task.priority, "tags": task.tags,
                "active_leased_in_task": leased, "fair_share_load": load, "paused_count": paused_count,
                "solvability": task_solvability, "solvability_tags": task_solvability.tags,
            }));
        }
        // Retired `failed` map: counterexample families per open node.
        let mut families: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
        for (node_id, family) in &bundle.cache_families {
            families
                .entry(node_id.as_str())
                .or_default()
                .insert(family.trim().to_lowercase());
        }

        // Retired `_higher_tier_skeleton_holes`: higher-tier authors' holes;
        // legacy receipts (no author tier snapshot) fall back to the member's
        // current rules, member overrides winning.
        let mut holes: BTreeSet<String> = BTreeSet::new();
        if skeleton_caller {
            for receipt in &bundle.holes {
                holes.extend(eligible_holes(receipt, tiers).map(str::to_owned));
            }
        }
        let assembled = preview.is_some().then(|| assemblable_set(nodes));
        let mut unblocks: BTreeMap<&str, i64> = BTreeMap::new();
        for node in nodes {
            for dep in &node.depends_on {
                *unblocks.entry(dep.as_str()).or_default() += 1;
            }
        }

        for node in nodes {
            // Preview semantics: expired leases already read OPEN upstream,
            // so the retired lease-time check cannot fire here.
            if node.status != "OPEN" || node.dispatch_paused {
                continue;
            }
            if let Some(block) = claim_tier_block(
                node.min_tier.as_deref(),
                node.version,
                &node.difficulty,
                caller_tier,
                &node.node_id,
                &holes,
            ) {
                let Some(view) = preview.as_deref_mut() else {
                    continue;
                };
                let tier_blocks = &mut view.tier_blocks;
                match block {
                    "minimum" => tier_blocks[0] += 1,
                    "skeleton" => tier_blocks[1] += 1,
                    "hard_skeleton" => {
                        tier_blocks[1] += 1;
                        tier_blocks[2] += 1;
                    }
                    _ => {}
                }
                continue;
            }
            let open_leaf = is_leaf(node);
            let (deps_ready, merged) = dependency_inputs(node, &nodes_by_id);
            let coverage = evidence.check(&task_record, &merged);
            let ready = open_leaf
                && deps_ready
                && coverage.environment_ready
                && coverage.signature_index_ready;
            if query.ready_only && !ready {
                continue;
            }
            if !coverage.environment_ready && evidence.has_inventory(&task_record) {
                if let Some(view) = preview.as_deref_mut() {
                    view.unavailable.insert(
                        node.node_id.clone(),
                        evidence.environment_blocker(&task_record, &merged),
                    );
                }
                continue;
            }
            let fit = tier_distance(
                caller_tier,
                &node.difficulty,
                node.preferred_tier.as_deref(),
            );
            let mut node_families: BTreeSet<String> = families
                .get(node.node_id.as_str())
                .cloned()
                .unwrap_or_default();
            if node.first_false_version == Some(node.version) {
                if let Some(family) = node.first_false_family.as_deref() {
                    node_families.insert(family.trim().to_lowercase());
                }
            }
            let diversity = if node_families.is_empty() {
                1
            } else if node_families.contains(&family) {
                0
            } else {
                2
            };
            let parts = RankParts {
                preferred_match: query.preferred_task_id.as_deref() == Some(task.task_id.as_str()),
                solvability_ready: ready,
                deps_ready,
                tier_distance: fit,
                priority: task.priority,
                has_checkpoint: node.has_checkpoint,
                unblock_count: *unblocks.get(node.node_id.as_str()).unwrap_or(&0),
                fair_share_load: load,
                diversity_rank: diversity,
                seq: node.seq,
            };
            let Some(assembled) = &assembled else {
                ranked.push((parts, node, None));
                continue;
            };
            let node_failures: Vec<_> = bundle
                .failures
                .iter()
                .filter(|failure| failure.node_id == node.node_id)
                .cloned()
                .collect();
            let solvability = node_solvability(
                &task_record,
                &parts,
                open_leaf,
                &merged,
                coverage,
                evidence,
                &node_failures,
            );
            let deps_assemblable = node
                .depends_on
                .iter()
                .all(|dep| assembled.contains(dep.as_str()));
            ranked.push((
                parts,
                node,
                Some(Box::new(PreviewEntry {
                    task,
                    leased,
                    deps_assemblable,
                    solvability,
                })),
            ));
        }
    }

    ranked.sort_by(|a, b| rank_less(&a.0, &b.0));
    ranked
}
