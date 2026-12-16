//! #642: result patrol — scan completed and closed results and emit review
//! candidates for humans. Pure projection over a validated snapshot: patrol
//! never authorizes a claim or activation, never attributes collective
//! results to a single member, and never announces novelty (issue #642).

use std::collections::{BTreeMap, BTreeSet};

/// Task statuses whose frozen root proposition is a patrol candidate.
const PATROLLED_TASK_STATUSES: [&str; 3] = ["MERGED", "PREFLIGHT_PASSED", "GOLDBACH_PROVED"];

/// Collective attribution is the only attribution the patrol emits until a
/// human review record says otherwise (issue #642 items 2 and 6).
pub const COLLECTIVE_ATTRIBUTION: &str = "collective";

/// Review status class of a patrol candidate (issue #642 item 2). Declared in
/// ascending review urgency: public results first, then merged, then
/// pre-merge checks, then closed-but-unreviewed subtree nodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PatrolStatus {
    /// Main site confirmed the proof (`GOLDBACH_PROVED`).
    GoldbachProved,
    /// Merged locally with a merged source (`MERGED`).
    Merged,
    /// Pre-merge checks passed (`PREFLIGHT_PASSED`).
    PreflightPassed,
    /// Closed, dependency-complete node under an unfinished task.
    ClosedSubtree,
}

impl PatrolStatus {
    /// Stable wire/storage name (matches `patrol_candidates.status_class`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::GoldbachProved => "goldbach_proved",
            Self::Merged => "merged",
            Self::PreflightPassed => "preflight_passed",
            Self::ClosedSubtree => "closed_subtree",
        }
    }
}

/// Human review state of a persisted patrol candidate (issue #642 items 5).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PatrolReviewState {
    #[default]
    Pending,
    Reviewed,
    LiteratureCovered,
    NeedsRecheck,
    HoldPublication,
}

impl PatrolReviewState {
    /// Stable wire/storage name (matches `patrol_candidates.review_state`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Reviewed => "reviewed",
            Self::LiteratureCovered => "literature_covered",
            Self::NeedsRecheck => "needs_recheck",
            Self::HoldPublication => "hold_publication",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "pending" => Some(Self::Pending),
            "reviewed" => Some(Self::Reviewed),
            "literature_covered" => Some(Self::LiteratureCovered),
            "needs_recheck" => Some(Self::NeedsRecheck),
            "hold_publication" => Some(Self::HoldPublication),
            _ => None,
        }
    }
}

/// One status change in a candidate's history — an upgrade keeps its trail
/// (issue #642 acceptance: pre-merge record upgrading to formally merged).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PatrolStatusChange {
    pub status: String,
    pub at: f64,
}

/// Persisted patrol candidate row (`patrol_candidates`). `node_id` is the
/// empty string for whole-task candidates. Carries no member identity:
/// attribution stays collective until a human review says otherwise.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PatrolCandidateRecord {
    pub task_id: String,
    pub node_id: String,
    pub status_class: String,
    pub statement: String,
    pub merged_source: Option<String>,
    /// Whether the row carries a merged proof source. The raw source never
    /// leaves the controlled task routes (#687 review: patrol responses must
    /// not leak private proof source), so reads only carry this flag.
    pub has_merged_source: bool,
    pub merge_version: Option<i32>,
    pub depends_on: Vec<String>,
    pub first_seen_at: f64,
    pub last_seen_at: f64,
    pub seen_count: i32,
    pub status_history: Vec<PatrolStatusChange>,
    pub review_state: PatrolReviewState,
    pub review_note: String,
    pub reviewed_at: Option<f64>,
}

/// Outcome of upserting a patrol candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatrolUpsertOutcome {
    pub is_new: bool,
    pub status_changed: bool,
    pub previous_status: Option<String>,
}

/// Patrol scan input snapshot (issue #642 item 1): the full task/node
/// projection the pure scan consumes.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PatrolSnapshotInput {
    pub tasks: Vec<PatrolTaskRow>,
    pub nodes: Vec<PatrolNodeRow>,
}

/// Task row projection for patrol scanning.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PatrolTaskRow {
    pub task_id: String,
    pub frozen_statement: String,
    pub status: String,
    pub merged_source: Option<String>,
    pub merge_version: Option<i32>,
}

/// Node row projection for patrol scanning. Deliberately carries no member
/// identity: patrol output stays collective (issue #642 item 6).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PatrolNodeRow {
    pub task_id: String,
    pub node_id: String,
    pub statement: String,
    pub status: String,
    pub depends_on: Vec<String>,
    /// Whether the node carries a verified proof body.
    pub has_verified_body: bool,
    pub has_glue_proof: bool,
    pub parent_node_id: Option<String>,
    pub shared_children: Vec<String>,
}

/// One patrol candidate (issue #642 item 2). `node_id` is `None` for
/// whole-task frozen-proposition candidates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatrolCandidate {
    pub task_id: String,
    pub node_id: Option<String>,
    pub statement: String,
    pub status: PatrolStatus,
    pub merged_source: Option<String>,
    pub merge_version: Option<i32>,
    /// Direct dependencies (node candidates); empty for task candidates.
    pub depends_on: Vec<String>,
    pub contribution: &'static str,
}

fn task_status_class(status: &str) -> Option<PatrolStatus> {
    match status {
        "GOLDBACH_PROVED" => Some(PatrolStatus::GoldbachProved),
        "MERGED" => Some(PatrolStatus::Merged),
        "PREFLIGHT_PASSED" => Some(PatrolStatus::PreflightPassed),
        _ => None,
    }
}

/// Scan patrol candidates over a task/node snapshot. Frozen root
/// propositions in completed states come first, then closed subtree nodes
/// under unfinished tasks. Deterministic order: status class, then task id,
/// then node id. Node counts / completion percentages are deliberately
/// unused (issue #642 item 1: they may sort candidates, never replace
/// statement-content and dependency-closure checks).
pub fn scan_patrol_candidates(
    tasks: &[PatrolTaskRow],
    nodes: &[PatrolNodeRow],
) -> Vec<PatrolCandidate> {
    let completed: BTreeSet<&str> = PATROLLED_TASK_STATUSES.iter().copied().collect();
    let task_status: BTreeMap<&str, &str> = tasks
        .iter()
        .map(|t| (t.task_id.as_str(), t.status.as_str()))
        .collect();
    // References across task boundaries cannot satisfy a dependency.
    let pruned: BTreeSet<_> = nodes
        .iter()
        .filter(|n| n.status == "PRUNED")
        .map(|n| (&n.task_id, &n.node_id))
        .collect();
    let mut graphs: BTreeMap<&str, Vec<_>> = BTreeMap::new();
    for n in nodes {
        if n.status != "PRUNED"
            && task_status
                .get(n.task_id.as_str())
                .is_some_and(|s| !completed.contains(s))
        {
            graphs
                .entry(&n.task_id)
                .or_default()
                .push(crate::assembly::AssemblyNode {
                    node_id: &n.node_id,
                    status: &n.status,
                    parent_node_id: n.parent_node_id.as_deref(),
                    depends_on: &n.depends_on,
                    shared_children: n
                        .shared_children
                        .iter()
                        .filter(|child| !pruned.contains(&(&n.task_id, *child)))
                        .map(String::as_str)
                        .collect(),
                    has_assembly_body: if n.status == "DECOMPOSED" {
                        n.has_glue_proof
                    } else {
                        n.has_verified_body
                    },
                });
        }
    }
    let assembled: BTreeMap<_, _> = graphs
        .into_iter()
        .map(|(task, graph)| (task, crate::assembly::assemblable_set(&graph)))
        .collect();

    let mut out = Vec::new();
    for task in tasks {
        let Some(status) = task_status_class(&task.status) else {
            continue;
        };
        out.push(PatrolCandidate {
            task_id: task.task_id.clone(),
            node_id: None,
            statement: task.frozen_statement.clone(),
            status,
            merged_source: task.merged_source.clone(),
            merge_version: task.merge_version,
            depends_on: Vec::new(),
            contribution: COLLECTIVE_ATTRIBUTION,
        });
    }
    for node in nodes {
        if node.status != "VERIFIED"
            || !assembled
                .get(node.task_id.as_str())
                .is_some_and(|graph| graph.contains(&node.node_id))
        {
            continue;
        }
        out.push(PatrolCandidate {
            task_id: node.task_id.clone(),
            node_id: Some(node.node_id.clone()),
            statement: node.statement.clone(),
            status: PatrolStatus::ClosedSubtree,
            merged_source: None,
            merge_version: None,
            depends_on: node.depends_on.clone(),
            contribution: COLLECTIVE_ATTRIBUTION,
        });
    }
    out.sort_by(|a, b| {
        (a.status, &a.task_id, a.node_id.as_deref().unwrap_or("")).cmp(&(
            b.status,
            &b.task_id,
            b.node_id.as_deref().unwrap_or(""),
        ))
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(id: &str, status: &str) -> PatrolTaskRow {
        PatrolTaskRow {
            task_id: id.into(),
            frozen_statement: format!("stmt-{id}"),
            status: status.into(),
            merged_source: None,
            merge_version: None,
        }
    }

    fn node(id: &str, task_id: &str, status: &str, deps: &[&str], body: bool) -> PatrolNodeRow {
        PatrolNodeRow {
            task_id: task_id.into(),
            node_id: id.into(),
            statement: format!("stmt-{id}"),
            status: status.into(),
            depends_on: deps.iter().map(|d| d.to_string()).collect(),
            has_verified_body: body,
            ..Default::default()
        }
    }

    #[test]
    fn patrolled_statuses_are_all_mapped() {
        for status in PATROLLED_TASK_STATUSES {
            assert!(task_status_class(status).is_some(), "{status} unmapped");
        }
        assert!(task_status_class("ACTIVE").is_none());
    }

    #[test]
    fn completed_task_statuses_map_to_status_classes() {
        let tasks = vec![
            task("L-a", "MERGED"),
            task("L-b", "PREFLIGHT_PASSED"),
            task("L-c", "GOLDBACH_PROVED"),
            task("L-d", "ACTIVE"),
        ];
        let out = scan_patrol_candidates(&tasks, &[]);
        assert_eq!(out.len(), 3);
        // GoldbachProved sorts first, then Merged, then PreflightPassed.
        assert_eq!(
            (out[0].task_id.as_str(), out[0].status),
            ("L-c", PatrolStatus::GoldbachProved)
        );
        assert_eq!(
            (out[1].task_id.as_str(), out[1].status),
            ("L-a", PatrolStatus::Merged)
        );
        assert_eq!(out[2].status, PatrolStatus::PreflightPassed);
        for c in &out {
            assert_eq!(c.node_id, None);
            assert_eq!(c.contribution, COLLECTIVE_ATTRIBUTION);
        }
    }

    #[test]
    fn merged_source_and_version_travel_with_merged_candidate() {
        let mut t = task("L-a", "MERGED");
        t.merged_source = Some("Proofs.Foo".into());
        t.merge_version = Some(3);
        let out = scan_patrol_candidates(&[t], &[]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].merged_source.as_deref(), Some("Proofs.Foo"));
        assert_eq!(out[0].merge_version, Some(3));
    }

    #[test]
    fn closed_verified_node_under_unfinished_task_emits_subtree_candidate() {
        let tasks = vec![task("L-a", "ACTIVE")];
        let nodes = vec![
            node("n-dep", "L-a", "VERIFIED", &[], true),
            node("n-leaf", "L-a", "VERIFIED", &["n-dep"], true),
        ];
        let out = scan_patrol_candidates(&tasks, &nodes);
        assert_eq!(out.len(), 2);
        let leaf = out
            .iter()
            .find(|c| c.node_id.as_deref() == Some("n-leaf"))
            .unwrap();
        assert_eq!(leaf.status, PatrolStatus::ClosedSubtree);
        assert_eq!(leaf.depends_on, vec!["n-dep".to_string()]);
        assert_eq!(leaf.contribution, COLLECTIVE_ATTRIBUTION);
    }

    #[test]
    fn decomposed_dependency_requires_glue_and_all_live_children() {
        let tasks = vec![task("a", "ACTIVE")];
        let mut nodes = vec![
            node("x", "a", "VERIFIED", &["y"], true),
            node("y", "a", "DECOMPOSED", &[], false),
            node("z", "a", "OPEN", &[], false),
        ];
        nodes[2].parent_node_id = Some("y".into());
        nodes[1].has_glue_proof = true;
        assert!(scan_patrol_candidates(&tasks, &nodes).is_empty());
        nodes[2].status = "VERIFIED".into();
        nodes[2].has_verified_body = true;
        assert_eq!(scan_patrol_candidates(&tasks, &nodes).len(), 2);
        nodes[1].has_glue_proof = false;
        assert_eq!(scan_patrol_candidates(&tasks, &nodes).len(), 1);
        nodes[1].has_glue_proof = true;
        nodes[1].shared_children.push("w".into());
        nodes.push(node("w", "a", "OPEN", &[], false));
        assert_eq!(scan_patrol_candidates(&tasks, &nodes).len(), 1);
    }

    #[test]
    fn transitive_dependencies_and_cycles_stay_task_local() {
        let tasks = vec![task("a", "ACTIVE"), task("b", "ACTIVE")];
        let mut nodes = vec![
            node("x", "a", "VERIFIED", &["y"], true),
            node("y", "a", "VERIFIED", &["z"], true),
            node("z", "b", "VERIFIED", &[], true),
        ];
        assert_eq!(scan_patrol_candidates(&tasks, &nodes).len(), 1);
        nodes.push(node("z", "a", "OPEN", &[], false));
        assert_eq!(scan_patrol_candidates(&tasks, &nodes).len(), 1);
        nodes[3] = node("z", "a", "VERIFIED", &["x"], true);
        assert_eq!(scan_patrol_candidates(&tasks, &nodes).len(), 1);
    }

    #[test]
    fn open_dependency_blocks_closure() {
        let tasks = vec![task("L-a", "ACTIVE")];
        let nodes = vec![
            node("n-dep", "L-a", "OPEN", &[], true),
            node("n-leaf", "L-a", "VERIFIED", &["n-dep"], true),
        ];
        let out = scan_patrol_candidates(&tasks, &nodes);
        assert!(out.iter().all(|c| c.node_id.as_deref() != Some("n-leaf")));
    }

    #[test]
    fn dangling_dependency_and_missing_body_stay_out() {
        let tasks = vec![task("L-a", "ACTIVE")];
        let nodes = vec![
            node("n-dangling", "L-a", "VERIFIED", &["n-ghost"], true),
            node("n-nobody", "L-a", "VERIFIED", &[], false),
        ];
        let out = scan_patrol_candidates(&tasks, &nodes);
        assert!(out.is_empty());
    }

    #[test]
    fn completed_task_nodes_do_not_duplicate_task_candidates() {
        let tasks = vec![task("L-a", "MERGED")];
        let nodes = vec![node("n-leaf", "L-a", "VERIFIED", &[], true)];
        let out = scan_patrol_candidates(&tasks, &nodes);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].node_id, None);
    }

    #[test]
    fn dangling_task_row_blocks_subtree_candidate() {
        let nodes = vec![node("n-leaf", "L-missing", "VERIFIED", &[], true)];
        let out = scan_patrol_candidates(&[], &nodes);
        assert!(out.is_empty());
    }
}
