//! Dispatch queue projection helpers (#416 E, third cut).
//!
//! Pure ports of the retired `service.get_dispatch_queue` inputs and ranking
//! pieces: query validation, model-family inference, tier distance, tier
//! blocks and the candidate ranking order. The repo-backed engine that
//! assembles the full queue payload sits on top of these helpers.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use pm_domain::{DispatchNodeRow, DispatchTaskRow, DomainError, SkeletonHoleReceipt};
use serde_json::{json, Value};

use crate::live::tiers::{
    canonical_model_name, classify_model, normalize_model_id, tier_rank, TierConfig,
};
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
    let name = canonical_model_name(model_id).to_lowercase();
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

/// The ranking inputs of one candidate, mirroring the retired order tuple
/// `(gateway_created, -match, -ready, -deps_ready, fit, -priority,
/// -checkpoint, -unblocks, load, -diversity, seq)`.
#[derive(Debug, Clone, PartialEq)]
pub struct RankParts {
    pub gateway_created: bool,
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

/// Lexicographic `heapq.nsmallest` order of the retired tuple: negated
/// components compare in reverse, plain components ascending.
pub fn rank_less(a: &RankParts, b: &RankParts) -> Ordering {
    fn key(p: &RankParts) -> (u8, u8, u8, u8, i64, i32, u8, i64, u64, i32, i64) {
        (
            p.gateway_created as u8,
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

/// Retired `get_dispatch_queue` query inputs, validated.
///
/// `required_tags` mirrors a retired quirk: the HTTP route hands
/// `unique_list` a string where it demands a list, so a present `required_tags`
/// query value is always a 400; only a programmatic caller could supply tags,
/// and the queue route has no such caller. The field stays so the shape is
/// visible to the engine.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DispatchQuery {
    pub model_family: String,
    pub model_id: String,
    pub required_tags: Vec<String>,
    pub limit: i64,
    pub ready_only: bool,
}

impl DispatchQuery {
    /// Validates the retired query surface: `ready_only` boolean text,
    /// normalized `model_id`, positive `limit`, casefolded `model_family`
    /// resolved through `infer_model_family`. Duplicate query keys are the
    /// router layer's concern (the retired route rejected them too).
    pub fn parse(
        model_family: Option<&str>,
        required_tags: Option<&str>,
        limit: Option<&str>,
        model_id: Option<&str>,
        ready_only: Option<&str>,
    ) -> Result<Self, DomainError> {
        if required_tags.is_some() {
            return Err(DomainError::BadRequest(
                "required_tags must be a list".into(),
            ));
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
        let model_family = infer_model_family(&canonical_model_name(&model_id), &family)?;
        Ok(Self {
            model_family,
            model_id,
            required_tags: Vec::new(),
            limit,
            ready_only,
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

/// The retired `assemblable_nodes` predicate over the queue's node rows: a
/// node is assemblable when it carries an assembly body, every dependency is
/// assemblable, its status matches its child shape (children → DECOMPOSED,
/// no children → VERIFIED), and every child is assemblable. Any dangling
/// reference, duplicate id or dependency, or cycle collapses the whole set
/// to empty. Process all edges, including shared children, even when a
/// prerequisite is blocked. An iterative topological pass also bounds stack use.
fn assemblable_set(nodes: &[DispatchNodeRow]) -> BTreeSet<String> {
    let ids: HashMap<_, _> = nodes
        .iter()
        .enumerate()
        .map(|(i, n)| (n.node_id.as_str(), i))
        .collect();
    if ids.len() != nodes.len() {
        return BTreeSet::new();
    }
    let mut parents = vec![Vec::new(); nodes.len()];
    let mut pending = vec![0usize; nodes.len()];
    let mut has_children = vec![false; nodes.len()];
    let mut ready: Vec<_> = nodes.iter().map(|n| n.has_assembly_body).collect();
    for (i, node) in nodes.iter().enumerate() {
        let mut deps = BTreeSet::new();
        for dep in &node.depends_on {
            let Some(&index) = ids.get(dep.as_str()) else {
                return BTreeSet::new();
            };
            if !deps.insert(index) {
                return BTreeSet::new();
            }
            parents[index].push(i);
            pending[i] += 1;
        }
        if let Some(parent) = node.parent_node_id.as_deref() {
            let Some(&index) = ids.get(parent) else {
                return BTreeSet::new();
            };
            parents[i].push(index);
            pending[index] += 1;
            has_children[index] = true;
        }
        for child in &node.shared_children {
            let Some(&index) = ids.get(child.as_str()) else {
                return BTreeSet::new();
            };
            if nodes[index].parent_node_id.as_deref() != Some(node.node_id.as_str()) {
                parents[index].push(i);
                pending[i] += 1;
            }
            has_children[i] = true;
        }
    }
    let mut stack: Vec<_> = (0..nodes.len()).filter(|&i| pending[i] == 0).collect();
    let mut processed = 0;
    let mut result = BTreeSet::new();
    while let Some(i) = stack.pop() {
        processed += 1;
        let expected = if has_children[i] {
            "DECOMPOSED"
        } else {
            "VERIFIED"
        };
        ready[i] &= nodes[i].status == expected;
        if ready[i] {
            result.insert(nodes[i].node_id.clone());
        }
        for &parent in &parents[i] {
            ready[parent] = ready[parent] && ready[i];
            pending[parent] -= 1;
            if pending[parent] == 0 {
                stack.push(parent);
            }
        }
    }
    if processed != nodes.len() {
        return BTreeSet::new();
    }
    result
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
    node: &DispatchNodeRow,
    nodes_by_id: &HashMap<&str, &DispatchNodeRow>,
    open_leaf: bool,
    deps_ready: bool,
    evidence: &dyn ImportEvidence,
    node_failures: &[pm_domain::TaskFailureClassRecord],
) -> QueueNodeSolvability {
    let mut merged: BTreeSet<&str> = node.imports.iter().map(String::as_str).collect();
    for dep in &node.depends_on {
        if let Some(dep_node) = nodes_by_id.get(dep.as_str()) {
            merged.extend(dep_node.imports.iter().map(String::as_str));
        }
    }
    let coverage = evidence.check(task, &merged);
    let ready =
        open_leaf && coverage.environment_ready && coverage.signature_index_ready && deps_ready;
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
        blockers.push(evidence.environment_blocker(task, &merged));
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
    if node.status == "OPEN" && !open_leaf {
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
    let mut active_tasks: Vec<Value> = Vec::new();
    let mut ranked: Vec<(RankParts, Value)> = Vec::new();
    let mut unavailable: BTreeMap<String, String> = BTreeMap::new();
    // [minimum, skeleton, hard_skeleton] — the retired exclusions counters.
    let mut tier_blocks = [0i64; 3];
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
            n.shared_children.is_empty() && !parents.contains(n.node_id.as_str())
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
        let node_records: Vec<pm_domain::NodeSummaryRecord> = nodes
            .iter()
            .map(|n| pm_domain::NodeSummaryRecord {
                task_id: task.task_id.clone(),
                node_id: n.node_id.clone(),
                parent_node_id: n.parent_node_id.clone(),
                has_active_shared_children: !n.shared_children.is_empty(),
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
                let tier = match receipt.author_tier.as_deref() {
                    Some(tier) => tier.to_string(),
                    None => {
                        let mut rules = tiers.tier_overrides.clone();
                        if let Some(personal) = tiers.member_tier_overrides.get(&receipt.member_key)
                        {
                            for (key, value) in personal {
                                match rules.iter_mut().find(|(existing, _)| existing == key) {
                                    Some(slot) => slot.1 = value.clone(),
                                    None => rules.push((key.clone(), value.clone())),
                                }
                            }
                        }
                        classify_model(&receipt.model_id, &rules)["tier"]
                            .as_str()
                            .unwrap_or("U")
                            .to_string()
                    }
                };
                if tier_rank(&tier) > tier_rank("C") {
                    if let Some(list) = receipt.holes.as_array() {
                        for hole in list {
                            if let Some(node_id) = hole.get("node_id").and_then(Value::as_str) {
                                holes.insert(node_id.to_string());
                            }
                        }
                    }
                }
            }
        }
        let assembled = assemblable_set(nodes);
        let mut unblocks: BTreeMap<&str, i64> = BTreeMap::new();
        for node in nodes {
            for dep in &node.depends_on {
                *unblocks.entry(dep.as_str()).or_default() += 1;
            }
        }

        active_tasks.push(json!({
            "task_id": task.task_id, "module_name": task.module_name,
            "owner_planner": task.owner_planner, "priority": task.priority, "tags": task.tags,
            "active_leased_in_task": leased, "fair_share_load": load, "paused_count": paused_count,
            "solvability": task_solvability, "solvability_tags": task_solvability.tags,
        }));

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
            let node_failures: Vec<pm_domain::TaskFailureClassRecord> = bundle
                .failures
                .iter()
                .filter(|failure| failure.node_id == node.node_id)
                .cloned()
                .collect();
            let solvability = node_solvability(
                &task_record,
                node,
                &nodes_by_id,
                open_leaf,
                deps_ready,
                evidence,
                &node_failures,
            );
            if query.ready_only && !solvability.ready {
                continue;
            }
            if !solvability.environment_ready {
                let mut merged: BTreeSet<&str> = node.imports.iter().map(String::as_str).collect();
                for dep in &node.depends_on {
                    if let Some(dep_node) = nodes_by_id.get(dep.as_str()) {
                        merged.extend(dep_node.imports.iter().map(String::as_str));
                    }
                }
                unavailable.insert(
                    node.node_id.clone(),
                    evidence.environment_blocker(&task_record, &merged),
                );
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
            } else if node_families.contains(&query.model_family) {
                0
            } else {
                2
            };
            let parts = RankParts {
                gateway_created: task.gateway_created,
                preferred_match: false,
                solvability_ready: solvability.ready,
                deps_ready,
                tier_distance: fit,
                priority: task.priority,
                has_checkpoint: node.has_checkpoint,
                unblock_count: *unblocks.get(node.node_id.as_str()).unwrap_or(&0),
                fair_share_load: load,
                diversity_rank: diversity,
                seq: node.seq,
            };
            let entry = json!({
                "task_id": task.task_id, "module_name": task.module_name,
                "owner_planner": task.owner_planner, "priority": task.priority, "tags": task.tags,
                "node_id": node.node_id, "difficulty": node.difficulty,
                "min_tier": node.min_tier, "preferred_tier": node.preferred_tier,
                "tier_distance": fit, "caller_tier": caller_tier,
                "deps_ready": deps_ready,
                "deps_assemblable": node
                    .depends_on
                    .iter()
                    .all(|dep| assembled.contains(dep.as_str())),
                "diversity_rank": diversity, "fair_share_load": load,
                "unblock_count": parts.unblock_count, "has_checkpoint": node.has_checkpoint,
                "preferred_match": false, "active_leased_in_task": leased,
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
            });
            ranked.push((parts, entry));
        }
    }

    ranked.sort_by(|a, b| rank_less(&a.0, &b.0));
    ranked.truncate(query.limit as usize);
    let paused_total: i64 = active_tasks
        .iter()
        .map(|task| task["paused_count"].as_i64().unwrap_or(0))
        .sum();
    json!({
        "backend": backend,
        "active_tasks": active_tasks,
        "queue": ranked.into_iter().map(|(_, entry)| entry).collect::<Vec<_>>(),
        "unavailable_nodes": unavailable,
        "paused_count": paused_total,
        "caller_tier": caller_tier,
        "blocked_by_min_tier": tier_blocks[0],
        "blocked_by_skeleton_scope": tier_blocks[1],
        "blocked_by_hard_skeleton": tier_blocks[2],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workbench::ImportReadiness;

    #[test]
    fn query_defaults_and_valid_values() {
        let query = DispatchQuery::parse(None, None, None, None, None).expect("defaults");
        assert_eq!(query.model_family, "unknown");
        assert_eq!(query.limit, 50);
        assert!(!query.ready_only);
        assert!(query.required_tags.is_empty());

        let query = DispatchQuery::parse(
            Some("  GPT "),
            None,
            Some("10"),
            Some("gpt-4o"),
            Some("TRUE"),
        )
        .expect("valid");
        assert_eq!(query.model_family, "gpt");
        assert_eq!(query.limit, 10);
        assert!(query.ready_only);
    }

    #[test]
    fn query_rejects_bad_values_with_retired_messages() {
        for (args, message) in [
            (
                (None, None, None, None, Some("yes")),
                "ready_only must be true or false",
            ),
            (
                (None, None, Some("abc"), None, None),
                "limit must be a positive integer",
            ),
            (
                (None, None, Some("0"), None, None),
                "limit must be a positive integer",
            ),
            (
                (None, Some("a"), None, None, None),
                "required_tags must be a list",
            ),
            (
                (None, None, None, Some("bad id!"), None),
                "invalid model_id",
            ),
            (
                (Some("bad family!"), None, None, None, None),
                "invalid model_family",
            ),
        ] {
            let error = DispatchQuery::parse(args.0, args.1, args.2, args.3, args.4)
                .expect_err("must fail");
            assert!(
                format!("{error:?}").contains(message),
                "{error:?} must contain {message}"
            );
        }
    }

    #[test]
    fn family_inference_matches_the_retired_rules() {
        assert_eq!(infer_model_family("gpt-4o", "unknown").unwrap(), "gpt");
        assert_eq!(infer_model_family("o3-mini", "unknown").unwrap(), "gpt");
        assert_eq!(infer_model_family("o4", "unknown").unwrap(), "gpt");
        assert_eq!(
            infer_model_family("org/claude-3", "unknown").unwrap(),
            "claude"
        );
        assert_eq!(infer_model_family("llama-3.1", "unknown").unwrap(), "llama");
        assert_eq!(
            infer_model_family("deepseek-r1", "unknown").unwrap(),
            "deepseek"
        );
        assert_eq!(
            infer_model_family("mystery-x", "unknown").unwrap(),
            "unknown"
        );
        // An explicit family passes the charset check and returns verbatim.
        assert_eq!(infer_model_family("anything", "gpt").unwrap(), "gpt");
        assert!(infer_model_family("anything", "bad family!").is_err());
        assert!(infer_model_family("anything", "").is_err());
        // A boundary is required: "gptx" is not the gpt family.
        assert_eq!(infer_model_family("gptx", "unknown").unwrap(), "unknown");
    }

    #[test]
    fn tier_distance_uses_preferred_tier_first() {
        assert_eq!(tier_distance("C", "normal", None), 1);
        assert_eq!(tier_distance("S", "chore", None), 3);
        assert_eq!(tier_distance("B", "normal", Some("S")), 2);
        assert_eq!(tier_distance("U", "hard", None), 3);
    }

    #[test]
    fn tier_blocks_follow_the_retired_scopes() {
        let holes = BTreeSet::from(["hole-1".to_string()]);
        // Minimum tier blocks every caller below it (queue path: no takeover).
        assert_eq!(
            claim_tier_block(Some("S"), 1, "normal", "B", "n", &holes),
            Some("minimum")
        );
        assert_eq!(claim_tier_block(None, 9, "normal", "A", "n", &holes), None);
        // Skeleton-only tiers: version 1 and inside the hole set only.
        assert_eq!(
            claim_tier_block(None, 2, "normal", "C", "hole-1", &holes),
            Some("skeleton")
        );
        assert_eq!(
            claim_tier_block(None, 1, "normal", "C", "other", &holes),
            Some("skeleton")
        );
        assert_eq!(
            claim_tier_block(None, 1, "hard", "C", "hole-1", &holes),
            Some("hard_skeleton")
        );
        assert_eq!(
            claim_tier_block(None, 1, "normal", "C", "hole-1", &holes),
            None
        );
        // U behaves like C for the skeleton scope.
        assert_eq!(
            claim_tier_block(None, 2, "normal", "U", "hole-1", &holes),
            Some("skeleton")
        );
    }

    fn parts(override_with: impl FnOnce(&mut RankParts)) -> RankParts {
        let mut parts = RankParts {
            gateway_created: false,
            preferred_match: false,
            solvability_ready: false,
            deps_ready: false,
            tier_distance: 0,
            priority: 10,
            has_checkpoint: false,
            unblock_count: 0,
            fair_share_load: 0.0,
            diversity_rank: 1,
            seq: 1,
        };
        override_with(&mut parts);
        parts
    }

    #[test]
    fn ranking_order_matches_the_retired_tuple() {
        // gateway_created ascending: non-gateway tasks sort first.
        let a = parts(|p| p.gateway_created = false);
        let b = parts(|p| p.gateway_created = true);
        assert_eq!(rank_less(&a, &b), Ordering::Less);
        // preferred match sorts first.
        let a = parts(|p| p.preferred_match = true);
        let b = parts(|_| {});
        assert_eq!(rank_less(&a, &b), Ordering::Less);
        // solvability ready and deps ready sort first.
        let a = parts(|p| p.solvability_ready = true);
        let b = parts(|_| {});
        assert_eq!(rank_less(&a, &b), Ordering::Less);
        let a = parts(|p| p.deps_ready = true);
        let b = parts(|_| {});
        assert_eq!(rank_less(&a, &b), Ordering::Less);
        // smaller tier distance first.
        let a = parts(|p| p.tier_distance = 0);
        let b = parts(|p| p.tier_distance = 2);
        assert_eq!(rank_less(&a, &b), Ordering::Less);
        // higher priority first.
        let a = parts(|p| p.priority = 20);
        let b = parts(|p| p.priority = 5);
        assert_eq!(rank_less(&a, &b), Ordering::Less);
        // checkpoint sorts first.
        let a = parts(|p| p.has_checkpoint = true);
        let b = parts(|_| {});
        assert_eq!(rank_less(&a, &b), Ordering::Less);
        // more unblocks first.
        let a = parts(|p| p.unblock_count = 3);
        let b = parts(|p| p.unblock_count = 0);
        assert_eq!(rank_less(&a, &b), Ordering::Less);
        // lighter load first.
        let a = parts(|p| p.fair_share_load = 0.5);
        let b = parts(|p| p.fair_share_load = 2.0);
        assert_eq!(rank_less(&a, &b), Ordering::Less);
        // higher diversity first.
        let a = parts(|p| p.diversity_rank = 2);
        let b = parts(|p| p.diversity_rank = 0);
        assert_eq!(rank_less(&a, &b), Ordering::Less);
        // lower seq first.
        let a = parts(|p| p.seq = 1);
        let b = parts(|p| p.seq = 9);
        assert_eq!(rank_less(&a, &b), Ordering::Less);
    }

    struct FakeEvidence {
        environment_ready: bool,
    }
    impl ImportEvidence for FakeEvidence {
        fn check(
            &self,
            _task: &pm_domain::TaskSummaryRecord,
            _imports: &BTreeSet<&str>,
        ) -> ImportReadiness {
            ImportReadiness {
                environment_ready: self.environment_ready,
                signature_index_ready: true,
            }
        }
        fn environment_blocker(
            &self,
            _task: &pm_domain::TaskSummaryRecord,
            _imports: &BTreeSet<&str>,
        ) -> String {
            "no compatible online authoritative L1 verifier".to_string()
        }
    }

    fn node(id: &str, status: &str, seq: i64) -> DispatchNodeRow {
        DispatchNodeRow {
            seq,
            node_id: id.into(),
            status: status.into(),
            difficulty: "normal".into(),
            version: 1,
            ..Default::default()
        }
    }

    #[test]
    fn blocked_dependency_does_not_hide_a_cycle() {
        let mut leaf = node("leaf", "VERIFIED", 1);
        leaf.has_assembly_body = true;
        let mut cycle = node("cycle", "OPEN", 2);
        cycle.depends_on = vec!["blocked".into(), "cycle".into()];
        assert!(assemblable_set(&[leaf, cycle, node("blocked", "OPEN", 3)]).is_empty());
    }

    #[test]
    fn deep_dependencies_and_shared_children_are_checked() {
        let mut nodes: Vec<_> = (0..10000)
            .map(|i| {
                let mut n = node(&format!("n{i}"), "VERIFIED", i);
                n.has_assembly_body = true;
                if i < 9999 {
                    n.depends_on.push(format!("n{}", i + 1));
                }
                n
            })
            .collect();
        let mut root = node("root", "DECOMPOSED", 10000);
        root.has_assembly_body = true;
        root.shared_children.push("n0".into());
        nodes.push(root);
        assert_eq!(assemblable_set(&nodes).len(), nodes.len());
        nodes[9999].has_assembly_body = false;
        assert!(assemblable_set(&nodes).is_empty());
    }

    fn bundle(task_id: &str, nodes: Vec<DispatchNodeRow>, gateway: bool) -> DispatchTaskBundle {
        DispatchTaskBundle {
            task: DispatchTaskRow {
                task_id: task_id.into(),
                module_name: "Main".into(),
                priority: 10,
                gateway_created: gateway,
                ..Default::default()
            },
            nodes,
            failures: Vec::new(),
            cache_families: Vec::new(),
            holes: Vec::new(),
        }
    }

    fn query(limit: &str, ready_only: &str) -> DispatchQuery {
        DispatchQuery::parse(None, None, Some(limit), None, Some(ready_only)).expect("valid query")
    }

    #[test]
    fn queue_carries_the_retired_envelope_and_ranks_by_seq() {
        let bundles = [bundle(
            "T-1",
            vec![node("n-2", "OPEN", 2), node("n-1", "OPEN", 1)],
            false,
        )];
        let evidence = FakeEvidence {
            environment_ready: true,
        };
        let tiers = TierConfig::default();
        let payload = build_dispatch_queue(
            &bundles,
            "B",
            &query("50", "false"),
            &evidence,
            &tiers,
            "lean",
        );
        assert_eq!(payload["backend"], "lean");
        assert_eq!(payload["caller_tier"], "B");
        let queue = payload["queue"].as_array().expect("queue array");
        assert_eq!(queue.len(), 2);
        assert_eq!(queue[0]["node_id"], "n-1");
        let active = payload["active_tasks"].as_array().expect("active array");
        assert_eq!(active.len(), 1);
        assert_eq!(active[0]["task_id"], "T-1");
        for key in [
            "paused_count",
            "unavailable_nodes",
            "blocked_by_min_tier",
            "blocked_by_skeleton_scope",
            "blocked_by_hard_skeleton",
        ] {
            assert!(payload.get(key).is_some(), "{key} missing");
        }
    }

    #[test]
    fn gateway_tasks_sort_after_ordinary_ones() {
        let bundles = [
            bundle("T-gw", vec![node("g", "OPEN", 1)], true),
            bundle("T-plain", vec![node("p", "OPEN", 1)], false),
        ];
        let evidence = FakeEvidence {
            environment_ready: true,
        };
        let tiers = TierConfig::default();
        let payload = build_dispatch_queue(
            &bundles,
            "B",
            &query("50", "false"),
            &evidence,
            &tiers,
            "lean",
        );
        let queue = payload["queue"].as_array().expect("queue array");
        assert_eq!(queue[0]["task_id"], "T-plain");
        assert_eq!(queue[1]["task_id"], "T-gw");
    }

    #[test]
    fn unavailable_nodes_capture_environment_gaps() {
        let bundles = [bundle("T-1", vec![node("n", "OPEN", 1)], false)];
        let evidence = FakeEvidence {
            environment_ready: false,
        };
        let tiers = TierConfig::default();
        let payload = build_dispatch_queue(
            &bundles,
            "B",
            &query("50", "false"),
            &evidence,
            &tiers,
            "lean",
        );
        assert_eq!(payload["queue"].as_array().expect("queue").len(), 0);
        assert_eq!(
            payload["unavailable_nodes"]["n"],
            "no compatible online authoritative L1 verifier"
        );
    }

    #[test]
    fn shared_children_exclude_the_parent_from_ready_dispatch() {
        let mut parent = node("parent", "OPEN", 1);
        parent.shared_children.push("child".into());
        let bundles = [bundle(
            "shared",
            vec![parent, node("child", "OPEN", 2)],
            false,
        )];
        let evidence = FakeEvidence {
            environment_ready: true,
        };
        let ready = build_dispatch_queue(
            &bundles,
            "B",
            &query("50", "true"),
            &evidence,
            &TierConfig::default(),
            "lean",
        );
        let queue = ready["queue"].as_array().unwrap();
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0]["node_id"], "child");
        assert_eq!(
            ready["active_tasks"][0]["solvability"]["ready_open_nodes"],
            1
        );
    }

    #[test]
    fn ready_only_filters_unready_nodes() {
        let bundles = [bundle(
            "T-1",
            vec![
                node("dep", "OPEN", 1),
                DispatchNodeRow {
                    node_id: "leaf".into(),
                    status: "OPEN".into(),
                    depends_on: vec!["dep".into()],
                    difficulty: "normal".into(),
                    version: 1,
                    seq: 2,
                    ..Default::default()
                },
            ],
            false,
        )];
        let evidence = FakeEvidence {
            environment_ready: true,
        };
        let tiers = TierConfig::default();
        let ready = build_dispatch_queue(
            &bundles,
            "B",
            &query("50", "true"),
            &evidence,
            &tiers,
            "lean",
        );
        // The leaf's dependency is still OPEN: only the ready dep leaf queues.
        assert_eq!(ready["queue"].as_array().expect("queue").len(), 1);
        assert_eq!(ready["queue"][0]["node_id"], "dep");
        let all = build_dispatch_queue(
            &bundles,
            "B",
            &query("50", "false"),
            &evidence,
            &tiers,
            "lean",
        );
        assert_eq!(all["queue"].as_array().expect("queue").len(), 2);
    }

    #[test]
    fn min_tier_blocks_are_counted_not_queued() {
        let bundles = [bundle(
            "T-1",
            vec![DispatchNodeRow {
                min_tier: Some("S".into()),
                ..node("n", "OPEN", 1)
            }],
            false,
        )];
        let evidence = FakeEvidence {
            environment_ready: true,
        };
        let tiers = TierConfig::default();
        let payload = build_dispatch_queue(
            &bundles,
            "B",
            &query("50", "false"),
            &evidence,
            &tiers,
            "lean",
        );
        assert_eq!(payload["blocked_by_min_tier"], 1);
        assert_eq!(payload["queue"].as_array().expect("queue").len(), 0);
    }
}
