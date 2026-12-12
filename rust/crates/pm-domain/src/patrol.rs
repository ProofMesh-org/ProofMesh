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
    /// Decomposition children (from `node_edges.parent_id` → `child_id`),
    /// same task only. A `DECOMPOSED` node is closed only when every child
    /// is itself closed, so the snapshot must carry the child relation
    /// (issue #660 review: closed-subtree transitive closure).
    pub children: Vec<String>,
    /// Whether the node carries a verified proof body.
    pub has_verified_body: bool,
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

/// Transitive dependency closure (issue #660 review). A dependency counts as
/// closed only when the dependency node itself is closed: a `VERIFIED` node
/// is closed when all of its own dependencies are closed (so a two-hop open
/// dependency blocks its dependents), a `DECOMPOSED` node is closed when it
/// has at least one child and every child is closed (a decomposition with
/// open children is not finished), and anything else — unknown status,
/// dangling reference, or a cycle in the dependency graph — stays
/// conservatively not closed. Results are memoized per scan.
fn dependency_closed(
    id: &str,
    by_id: &BTreeMap<&str, &PatrolNodeRow>,
    children: &BTreeMap<&str, Vec<&str>>,
    memo: &mut BTreeMap<String, bool>,
    visiting: &mut BTreeSet<String>,
) -> bool {
    let Some(node) = by_id.get(id) else {
        return false; // dangling dependency never counts as closed
    };
    if let Some(&closed) = memo.get(id) {
        return closed;
    }
    if !visiting.insert(id.to_string()) {
        return false; // dependency cycle: stay conservative
    }
    let closed = match node.status.as_str() {
        "VERIFIED" => node
            .depends_on
            .iter()
            .all(|dep| dependency_closed(dep, by_id, children, memo, visiting)),
        "DECOMPOSED" => children.get(id).is_some_and(|kids| {
            !kids.is_empty()
                && kids
                    .iter()
                    .all(|kid| dependency_closed(kid, by_id, children, memo, visiting))
        }),
        _ => false,
    };
    visiting.remove(id);
    memo.insert(id.to_string(), closed);
    closed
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
    let node_by_id: BTreeMap<&str, &PatrolNodeRow> =
        nodes.iter().map(|n| (n.node_id.as_str(), n)).collect();
    let children_by_parent: BTreeMap<&str, Vec<&str>> = {
        let mut map: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for node in nodes {
            for child in &node.children {
                map.entry(node.node_id.as_str())
                    .or_default()
                    .push(child.as_str());
            }
        }
        map
    };
    let mut closure_memo: BTreeMap<String, bool> = BTreeMap::new();
    let mut closure_visiting: BTreeSet<String> = BTreeSet::new();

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
        // Only unfinished tasks contribute subtree candidates; a missing
        // task row is a dangling reference and stays conservative (no
        // candidate). Nodes of completed tasks are already covered by the
        // task-level candidate above.
        let Some(&owner_status) = task_status.get(node.task_id.as_str()) else {
            continue;
        };
        if completed.contains(owner_status) {
            continue;
        }
        if node.status != "VERIFIED" || !node.has_verified_body {
            continue;
        }
        // Dependency closure follows the workbench readiness semantics,
        // computed over the transitive closure (issue #660 review): every
        // direct dependency must itself be closed, where a VERIFIED node is
        // closed when all of its own dependencies are closed, a DECOMPOSED
        // node is closed when it has at least one child and every child is
        // closed, and dangling or cyclic references never count as closed.
        let closed = node.depends_on.iter().all(|dep| {
            dependency_closed(
                dep,
                &node_by_id,
                &children_by_parent,
                &mut closure_memo,
                &mut closure_visiting,
            )
        });
        if !closed {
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
        node_with_children(id, task_id, status, deps, &[], body)
    }

    fn node_with_children(
        id: &str,
        task_id: &str,
        status: &str,
        deps: &[&str],
        children: &[&str],
        body: bool,
    ) -> PatrolNodeRow {
        PatrolNodeRow {
            task_id: task_id.into(),
            node_id: id.into(),
            statement: format!("stmt-{id}"),
            status: status.into(),
            depends_on: deps.iter().map(|d| d.to_string()).collect(),
            children: children.iter().map(|c| c.to_string()).collect(),
            has_verified_body: body,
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
    fn decomposed_dependency_with_all_children_closed_counts_as_closed() {
        let tasks = vec![task("L-a", "ACTIVE")];
        let nodes = vec![
            node_with_children("n-dep", "L-a", "DECOMPOSED", &[], &["n-child"], true),
            node("n-child", "L-a", "VERIFIED", &[], true),
            node("n-leaf", "L-a", "VERIFIED", &["n-dep"], true),
        ];
        let out = scan_patrol_candidates(&tasks, &nodes);
        assert!(out.iter().any(|c| c.node_id.as_deref() == Some("n-leaf")));
    }

    #[test]
    fn decomposed_dependency_with_open_child_blocks_closure() {
        // Issue #660 review negative case ①: a DECOMPOSED node whose child
        // is still OPEN is not finished, so its dependents stay out.
        let tasks = vec![task("L-a", "ACTIVE")];
        let nodes = vec![
            node_with_children("n-dep", "L-a", "DECOMPOSED", &[], &["n-child"], true),
            node("n-child", "L-a", "OPEN", &[], true),
            node("n-leaf", "L-a", "VERIFIED", &["n-dep"], true),
        ];
        let out = scan_patrol_candidates(&tasks, &nodes);
        assert!(out.iter().all(|c| c.node_id.as_deref() != Some("n-leaf")));
    }

    #[test]
    fn decomposed_dependency_without_children_blocks_closure() {
        // A decomposition with no recorded children is a dangling split:
        // nothing verifies it, so it never counts as closed.
        let tasks = vec![task("L-a", "ACTIVE")];
        let nodes = vec![
            node("n-dep", "L-a", "DECOMPOSED", &[], true),
            node("n-leaf", "L-a", "VERIFIED", &["n-dep"], true),
        ];
        let out = scan_patrol_candidates(&tasks, &nodes);
        assert!(out.iter().all(|c| c.node_id.as_deref() != Some("n-leaf")));
    }

    #[test]
    fn two_hop_open_dependency_blocks_closure() {
        // Issue #660 review negative case ②: A -> B(VERIFIED) -> C(OPEN).
        // B is verified but its own dependency is not closed, so A must not
        // be reported as a patrol-closed subtree.
        let tasks = vec![task("L-a", "ACTIVE")];
        let nodes = vec![
            node("n-c", "L-a", "OPEN", &[], true),
            node("n-b", "L-a", "VERIFIED", &["n-c"], true),
            node("n-a", "L-a", "VERIFIED", &["n-b"], true),
        ];
        let out = scan_patrol_candidates(&tasks, &nodes);
        assert!(out.iter().all(|c| c.node_id.as_deref() != Some("n-a")));
        assert!(out.iter().all(|c| c.node_id.as_deref() != Some("n-b")));
    }

    #[test]
    fn cyclic_dependencies_stay_conservative() {
        // A dependency cycle is a data anomaly: patrol stays conservative
        // and emits nothing rather than guessing closure.
        let tasks = vec![task("L-a", "ACTIVE")];
        let nodes = vec![
            node("n-x", "L-a", "VERIFIED", &["n-y"], true),
            node("n-y", "L-a", "VERIFIED", &["n-x"], true),
        ];
        let out = scan_patrol_candidates(&tasks, &nodes);
        assert!(out.is_empty());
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
