//! Dispatch queue projection helpers (#416 E, third cut).
//!
//! Pure ports of the retired `service.get_dispatch_queue` inputs and ranking
//! pieces: query validation, model-family inference, tier distance, tier
//! blocks and the candidate ranking order. The repo-backed engine that
//! assembles the full queue payload sits on top of these helpers.

mod query;
mod ranking;

pub use query::infer_model_family;
pub(crate) use ranking::eligible_holes;
pub use ranking::{claim_tier_block, tier_distance};

use ranking::rank_dispatch;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use pm_domain::{ClaimCandidate, DispatchNodeRow, DispatchTaskRow, SkeletonHoleReceipt};
use serde_json::{json, Value};

use crate::live::tiers::TierConfig;
use crate::workbench::ImportEvidence;

/// The ranking inputs of one candidate, mirroring the order tuple
/// `(-match, -ready, -deps_ready, fit, -priority, -checkpoint, -unblocks,
/// load, -diversity, seq)`.
#[derive(Debug, Clone, PartialEq)]
pub struct RankParts {
    pub preferred_match: bool,
    pub solvability_ready: bool,
    pub deps_ready: bool,
    pub tier_distance: i64,
    pub priority: i32,
    pub has_checkpoint: bool,
    pub unblock_count: i64,
    pub fair_share_load: f64,
    pub diversity_rank: i32,
    pub seq: i64,
}

/// Lexicographic `heapq.nsmallest` order: negated components compare in
/// reverse, plain components ascending.
pub fn rank_less(a: &RankParts, b: &RankParts) -> Ordering {
    fn key(p: &RankParts) -> (u8, u8, u8, i64, i32, u8, i64, u64, i32, i64) {
        (
            (!p.preferred_match) as u8,
            (!p.solvability_ready) as u8,
            (!p.deps_ready) as u8,
            p.tier_distance,
            -p.priority,
            (!p.has_checkpoint) as u8,
            -p.unblock_count,
            // f64 has no Ord; the load is a non-negative ratio (leased /
            // priority), for which IEEE bit ordering equals numeric order.
            p.fair_share_load.to_bits(),
            -p.diversity_rank,
            p.seq,
        )
    }
    key(a).cmp(&key(b))
}

/// Dispatch candidates filtered by task tags and caller capabilities.
/// HTTP repeated keys and the MCP array both require every listed tag.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DispatchQuery {
    pub model_family: String,
    pub model_id: String,
    pub required_tags: Vec<String>,
    pub limit: i64,
    pub ready_only: bool,
    pub task_ids: Option<Vec<String>>,
    pub exclude_task_ids: Vec<String>,
    pub preferred_task_id: Option<String>,
}

/// One dispatch-eligible task with everything the retired candidate loop
/// reads for it: rows, failure history, counterexample families and the
/// skeleton-hole receipts (fetched only for skeleton-only callers).
pub struct DispatchTaskBundle {
    pub task: DispatchTaskRow,
    pub nodes: Vec<DispatchNodeRow>,
    pub failures: Vec<pm_domain::TaskFailureClassRecord>,
    pub cache_families: Vec<(String, String)>,
    pub holes: Vec<SkeletonHoleReceipt>,
}

/// Retired `broadcasts.permits`: normal mode allows every task; focus mode
/// allows only the focused task.
pub fn schedule_permits(schedule: &pm_domain::SchedulePolicyRecord, task_id: &str) -> bool {
    schedule.mode == "normal"
        || (schedule.mode == "focus" && schedule.task_id.as_deref() == Some(task_id))
}

fn assemblable_set(nodes: &[DispatchNodeRow]) -> BTreeSet<String> {
    let graph: Vec<_> = nodes
        .iter()
        .map(|n| pm_domain::assembly::AssemblyNode {
            node_id: &n.node_id,
            status: &n.status,
            parent_node_id: n.parent_node_id.as_deref(),
            depends_on: &n.depends_on,
            shared_children: n.shared_children.iter().map(String::as_str).collect(),
            has_assembly_body: n.has_assembly_body,
        })
        .collect();
    pm_domain::assembly::assemblable_set(&graph)
}

/// Per-node solvability for the queue entries: the ready-relevant subset of
/// the retired `_node_solvability` dict (the per-module list stays on the
/// catalogue path; blockers approximate per-module signature readiness with
/// the set-level flag).
struct QueueNodeSolvability {
    ready: bool,
    environment_ready: bool,
    dependencies_ready: bool,
    signature_index_ready: bool,
    signature_index_revision: Option<String>,
    failure_history: pm_domain::SolvabilityFailureHistory,
    blockers: Vec<String>,
    tags: Vec<String>,
}

fn node_solvability(
    task: &pm_domain::TaskSummaryRecord,
    ranked: &RankParts,
    open_leaf: bool,
    merged: &BTreeSet<&str>,
    coverage: crate::workbench::ImportReadiness,
    evidence: &dyn ImportEvidence,
    node_failures: &[pm_domain::TaskFailureClassRecord],
) -> QueueNodeSolvability {
    let ready = ranked.solvability_ready;
    let deps_ready = ranked.deps_ready;
    let mut tags = vec![
        if ready { "solvable" } else { "not_solvable" }.to_string(),
        if coverage.environment_ready {
            "imports_ready"
        } else {
            "imports_unavailable"
        }
        .to_string(),
        if coverage.signature_index_ready {
            "signature_index_ready"
        } else {
            "signature_index_unavailable"
        }
        .to_string(),
        if deps_ready {
            "dependencies_ready"
        } else {
            "dependencies_waiting"
        }
        .to_string(),
    ];
    let failure = crate::workbench::failure_summary(node_failures);
    tags.extend(
        failure
            .known_missing_prerequisites
            .iter()
            .map(|prerequisite| prerequisite.failure_class.clone()),
    );
    let mut blockers = Vec::new();
    if !coverage.environment_ready {
        blockers.push(if evidence.has_inventory(task) {
            evidence.environment_blocker(task, merged)
        } else {
            "Verifier module inventory unavailable".into()
        });
    }
    if !coverage.signature_index_ready {
        for name in merged
            .iter()
            .filter(|m| crate::workbench::extension_module(m))
        {
            blockers.push(format!("signature index unavailable: {name}"));
        }
    }
    if !deps_ready {
        blockers.push("dependencies are not ready".to_string());
    }
    if !open_leaf {
        blockers.push("node is not dispatchable".to_string());
    }
    QueueNodeSolvability {
        ready,
        environment_ready: coverage.environment_ready,
        dependencies_ready: deps_ready,
        signature_index_ready: coverage.signature_index_ready,
        signature_index_revision: evidence.signature_index_revision(task).map(str::to_string),
        failure_history: failure,
        blockers,
        tags,
    }
}

/// The retired `_dispatch_candidates` assembly over pre-fetched bundles:
/// task filtering happens upstream (schedule permits, catalogue pause, tag
/// subset), everything else — leased/load, ready deps, counterexample
/// families, skeleton holes, tier blocks, environment gates, the 11-component
/// ranking and the response envelope — happens here.
pub fn build_dispatch_queue(
    bundles: &[DispatchTaskBundle],
    caller_tier: &str,
    query: &DispatchQuery,
    evidence: &dyn ImportEvidence,
    tiers: &TierConfig,
    backend: &str,
) -> Value {
    let mut preview = DispatchPreview::default();
    let ranked = rank_dispatch(
        bundles,
        caller_tier,
        query,
        evidence,
        tiers,
        Some(&mut preview),
    );
    let queue: Vec<_> = ranked
        .into_iter()
        .take(query.limit as usize)
        .map(|(parts, node, entry)| {
            let PreviewEntry {
                task,
                leased,
                deps_assemblable,
                solvability,
            } = *entry.expect("preview requested");
            json!({
                "task_id": task.task_id, "module_name": task.module_name,
                "owner_planner": task.owner_planner, "priority": task.priority, "tags": task.tags,
                "node_id": node.node_id, "difficulty": node.difficulty,
                "min_tier": node.min_tier, "preferred_tier": node.preferred_tier,
                "tier_distance": parts.tier_distance, "caller_tier": caller_tier,
                "deps_ready": parts.deps_ready,
                "deps_assemblable": deps_assemblable,
                "diversity_rank": parts.diversity_rank, "fair_share_load": parts.fair_share_load,
                "unblock_count": parts.unblock_count, "has_checkpoint": node.has_checkpoint,
                "preferred_match": parts.preferred_match, "active_leased_in_task": leased,
                "solvability": {
                    "ready": solvability.ready,
                    "environment_ready": solvability.environment_ready,
                    "dependencies_ready": solvability.dependencies_ready,
                    "signature_index_ready": solvability.signature_index_ready,
                    "signature_index_revision": solvability.signature_index_revision,
                    "failure_history": solvability.failure_history,
                    "blockers": solvability.blockers,
                    "tags": solvability.tags,
                },
                "solvability_ready": solvability.ready,
                "solvability_tags": solvability.tags,
            })
        })
        .collect();
    json!({
        "backend": backend,
        "active_tasks": preview.active_tasks,
        "queue": queue,
        "unavailable_nodes": preview.unavailable,
        "paused_count": preview.paused_count,
        "caller_tier": caller_tier,
        "blocked_by_min_tier": preview.tier_blocks[0],
        "blocked_by_skeleton_scope": preview.tier_blocks[1],
        "blocked_by_hard_skeleton": preview.tier_blocks[2],
    })
}

#[derive(Default)]
struct DispatchPreview {
    active_tasks: Vec<Value>,
    unavailable: BTreeMap<String, String>,
    paused_count: i64,
    tier_blocks: [i64; 3],
}

// Delay JSON expansion until after ranking and the preview limit. Automatic
// claims need neither the UI diagnostics nor the serialized response.
struct PreviewEntry<'a> {
    task: &'a DispatchTaskRow,
    leased: i64,
    deps_assemblable: bool,
    solvability: QueueNodeSolvability,
}

type RankedNode<'a> = (
    RankParts,
    &'a DispatchNodeRow,
    Option<Box<PreviewEntry<'a>>>,
);

/// A locked or stale first choice must not hide eligible nodes beyond the preview page.
pub(crate) fn claim_candidates(
    bundles: &[DispatchTaskBundle],
    caller_tier: &str,
    query: &DispatchQuery,
    evidence: &dyn ImportEvidence,
    tiers: &TierConfig,
) -> Vec<ClaimCandidate> {
    rank_dispatch(bundles, caller_tier, query, evidence, tiers, None)
        .into_iter()
        .map(|(_, node, _)| ClaimCandidate {
            node_id: node.node_id.clone(),
            version: node.version,
        })
        .collect()
}

#[cfg(test)]
#[path = "../dispatch_tests.rs"]
mod tests;
