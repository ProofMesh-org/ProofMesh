//! Dispatch queue projection helpers (#416 E, third cut).
//!
//! Pure ports of the retired `service.get_dispatch_queue` inputs and ranking
//! pieces: query validation, model-family inference, tier distance, tier
//! blocks and the candidate ranking order. The repo-backed engine that
//! assembles the full queue payload sits on top of these helpers.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use pm_domain::{
    ClaimCandidate, DispatchNodeRow, DispatchTaskRow, DomainError, SkeletonHoleReceipt,
};
use serde_json::{json, Value};

use crate::live::tiers::{normalize_model_form, normalize_model_id, tier_rank, TierConfig};
use crate::workbench::ImportEvidence;

/// Retired `attribution.MODEL_ID` character set: a leading alphanumeric,
/// then up to 95 chars from `[A-Za-z0-9 ._:/+-]`.
fn valid_model_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 96
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" ._:/+-".contains(&b))
}

/// Retired `attribution.infer_model_family`: an explicit family (anything but
/// `"unknown"`) is validated with the MODEL_ID character set and passed
/// through verbatim; otherwise the family is inferred from the canonical
/// model name — `o1/o3/o4` prefixes map to `gpt`, then the known family
/// prefixes with a `[-. 0-9]` boundary.
pub fn infer_model_family(model_id: &str, explicit_family: &str) -> Result<String, DomainError> {
    if explicit_family != "unknown" {
        if !valid_model_id(explicit_family) {
            return Err(DomainError::BadRequest("invalid model_family".into()));
        }
        return Ok(explicit_family.to_string());
    }
    let name = normalize_model_form(model_id).to_lowercase();
    let name = name.rsplit('/').next().unwrap_or(name.as_str()).to_string();
    let bytes = name.as_bytes();
    if bytes.len() >= 2
        && bytes[0] == b'o'
        && matches!(bytes[1], b'1' | b'3' | b'4')
        && (bytes.len() == 2 || matches!(bytes[2], b'-' | b'.' | b' '))
    {
        return Ok("gpt".to_string());
    }
    for family in [
        "gpt", "claude", "gemini", "deepseek", "qwen", "llama", "kimi", "minimax", "glm",
        "mistral", "grok", "gemma",
    ] {
        if name.starts_with(family) {
            if let Some(rest) = name.strip_prefix(family) {
                if rest.is_empty()
                    || rest.starts_with(|c: char| {
                        c == '-' || c == '.' || c == ' ' || c.is_ascii_digit()
                    })
                {
                    return Ok(family.to_string());
                }
            }
        }
    }
    Ok("unknown".to_string())
}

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

impl DispatchQuery {
    /// Validates the retired query surface: `ready_only` boolean text,
    /// normalized `model_id`, positive `limit`, casefolded `model_family`
    /// resolved through `infer_model_family`.
    pub fn parse(
        model_family: Option<&str>,
        required_tags: Vec<String>,
        limit: Option<&str>,
        model_id: Option<&str>,
        ready_only: Option<&str>,
    ) -> Result<Self, DomainError> {
        let mut tags = Vec::with_capacity(required_tags.len());
        for raw in required_tags {
            let tag = raw.trim();
            if tag.is_empty() {
                return Err(DomainError::BadRequest(
                    "required_tags must contain non-empty strings".into(),
                ));
            }
            tags.push(tag.to_owned());
        }
        let ready_only = match ready_only.unwrap_or("false").to_lowercase().as_str() {
            "true" => true,
            "false" => false,
            _ => {
                return Err(DomainError::BadRequest(
                    "ready_only must be true or false".into(),
                ))
            }
        };
        let model_id = normalize_model_id(model_id.unwrap_or("unknown"))?;
        let limit: i64 = limit
            .unwrap_or("50")
            .parse()
            .map_err(|_| DomainError::BadRequest("limit must be a positive integer".into()))?;
        if limit < 1 {
            return Err(DomainError::BadRequest(
                "limit must be a positive integer".into(),
            ));
        }
        let family = model_family.unwrap_or("unknown").trim().to_lowercase();
        // Keep automatic inference pending until we pin the catalog for ranking.
        if family != "unknown" && !valid_model_id(&family) {
            return Err(DomainError::BadRequest("invalid model_family".into()));
        }
        let model_family = family;
        Ok(Self {
            model_family,
            model_id,
            required_tags: tags,
            limit,
            ready_only,
            task_ids: None,
            exclude_task_ids: Vec::new(),
            preferred_task_id: None,
        })
    }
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

fn rank_dispatch<'a>(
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
        infer_model_family(&canonical, "unknown").expect("automatic family inference cannot fail")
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
        let ready_deps: BTreeSet<&str> = nodes
            .iter()
            .filter(|n| matches!(n.status.as_str(), "VERIFIED" | "DECOMPOSED"))
            .map(|n| n.node_id.as_str())
            .collect();
        let parents: BTreeSet<&str> = nodes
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
            let node_records: Vec<pm_domain::NodeSummaryRecord> = nodes
                .iter()
                .map(|n| pm_domain::NodeSummaryRecord {
                    task_id: task.task_id.clone(),
                    node_id: n.node_id.clone(),
                    parent_node_id: n.parent_node_id.clone(),
                    has_active_shared_children: n.has_active_shared_children(),
                    status: n.status.clone(),
                    imports: n.imports.clone(),
                    depends_on: n.depends_on.clone(),
                    version: n.version,
                    dispatch_paused: n.dispatch_paused,
                    difficulty: n.difficulty.clone(),
                    min_tier: n.min_tier.clone(),
                    preferred_tier: n.preferred_tier.clone(),
                    lease_expires_at: n.lease_expires_at,
                    seq: n.seq,
                    ..Default::default()
                })
                .collect();
            let task_solvability = crate::workbench::solvability(
                &task_record,
                &node_records,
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
            let deps_ready = node
                .depends_on
                .iter()
                .all(|dep| ready_deps.contains(dep.as_str()));
            let mut merged: BTreeSet<&str> = node.imports.iter().map(String::as_str).collect();
            for dep in &node.depends_on {
                if let Some(dep_node) = nodes_by_id.get(dep.as_str()) {
                    merged.extend(dep_node.imports.iter().map(String::as_str));
                }
            }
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

#[cfg(test)]
#[path = "dispatch_tests.rs"]
mod tests;
