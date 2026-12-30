use super::*;
use pm_domain::{
    MissingPrerequisite, ModuleSolvability, SolvabilityFailureHistory, TaskSolvability,
};
use std::collections::{HashMap, HashSet};

pub(crate) fn failure_summary(records: &[TaskFailureClassRecord]) -> SolvabilityFailureHistory {
    let mut history = SolvabilityFailureHistory::default();
    for r in records {
        history.total += r.count;
        *history.by_class.entry(r.failure_class.clone()).or_default() += r.count;
    }
    if let Some(latest) = records.iter().max_by_key(|r| r.latest_id) {
        history.latest_failure_class = Some(latest.failure_class.clone());
        history.latest_failure_id = Some(latest.latest_id);
        history.same_cause_failure_count = history.by_class[&latest.failure_class];
    }
    for key in ["MISSING_MATHLIB_LEMMA", "MISSING_HYPOTHESIS"] {
        if let Some(&count) = history.by_class.get(key) {
            history
                .known_missing_prerequisites
                .push(MissingPrerequisite {
                    failure_class: key.into(),
                    count,
                });
        }
    }
    history
}

pub(crate) fn solvability(
    task: &TaskSummaryRecord,
    nodes: &[NodeSummaryRecord],
    evidence: &dyn ImportEvidence,
    private_failures: Option<&[TaskFailureClassRecord]>,
) -> TaskSolvability {
    let by_id: HashMap<_, _> = nodes
        .iter()
        .filter(|n| n.status != "PRUNED")
        .map(|n| (&n.node_id, n))
        .collect();
    let parents: HashSet<_> = nodes
        .iter()
        .filter(|n| n.status != "PRUNED")
        .filter_map(|n| n.parent_node_id.as_ref())
        .collect();
    let leaves = nodes
        .iter()
        .filter(|n| {
            n.status == "OPEN"
                && !n.dispatch_paused
                && !n.has_active_shared_children
                && !parents.contains(&n.node_id)
        })
        .map(|node| {
            let deps_ready = node.depends_on.iter().all(|id| {
                by_id
                    .get(id)
                    .is_some_and(|dep| matches!(dep.status.as_str(), "VERIFIED" | "DECOMPOSED"))
            });
            let imports = node
                .imports
                .iter()
                .chain(
                    node.depends_on
                        .iter()
                        .filter_map(|id| by_id.get(id))
                        .flat_map(|dep| &dep.imports),
                )
                .map(String::as_str)
                .collect();
            (deps_ready, imports)
        });
    solvability_for_leaves(task, leaves, evidence, private_failures)
}

/// Queue previews already have parent and dependency indexes. Reuse them without
/// cloning every node into the catalogue representation or indexing it a second time.
pub(crate) fn solvability_for_leaves<'a>(
    task: &TaskSummaryRecord,
    leaves: impl Iterator<Item = (bool, BTreeSet<&'a str>)>,
    evidence: &dyn ImportEvidence,
    private_failures: Option<&[TaskFailureClassRecord]>,
) -> TaskSolvability {
    let completed = task.open_nodes == 0
        && matches!(
            task.status.as_str(),
            "MERGED" | "PREFLIGHT_PASSED" | "GOLDBACH_PROVED"
        );
    let mut blockers = BTreeSet::new();
    let mut modules = BTreeMap::new();
    let mut individual = HashMap::new();
    let mut open_nodes = 0;
    let mut ready_nodes = 0;
    let mut any_imports = false;
    let mut any_index = false;
    let mut any_deps = false;
    if task.open_nodes > 0 {
        for (deps_ready, imports) in leaves {
            open_nodes += 1;
            let coverage = evidence.check(task, &imports);
            for &name in imports.iter().filter(|name| extension_module(name)) {
                // A worker covering the full set also mounts each individual module. When
                // the set fails, test single imports so split inventories are reported accurately.
                let single = if coverage.environment_ready && coverage.signature_index_ready {
                    coverage
                } else {
                    *individual
                        .entry(name)
                        .or_insert_with(|| evidence.check(task, &BTreeSet::from([name])))
                };
                let module = modules.entry(name).or_insert_with(|| ModuleSolvability {
                    name: name.to_owned(),
                    mounted: true,
                    signature_index_ready: true,
                });
                module.mounted &= coverage.environment_ready || single.environment_ready;
                module.signature_index_ready &=
                    coverage.signature_index_ready || single.signature_index_ready;
            }
            if private_failures.is_some() {
                if !deps_ready {
                    blockers.insert("dependencies are not ready".to_owned());
                }
                if !coverage.environment_ready {
                    blockers.insert(evidence.environment_blocker(task, &imports));
                }
            }
            any_imports |= coverage.environment_ready;
            any_index |= coverage.signature_index_ready;
            any_deps |= deps_ready;
            ready_nodes += i64::from(
                deps_ready && coverage.environment_ready && coverage.signature_index_ready,
            );
        }
    }
    // Completion is a task status, not evidence that an open leaf is ready.
    let ready = ready_nodes > 0;
    let mut tags = vec![if completed {
        "no_open_nodes"
    } else if ready {
        "solvable"
    } else {
        "not_solvable"
    }];
    if !completed {
        tags.extend([
            if any_imports {
                "imports_ready"
            } else {
                "imports_unavailable"
            },
            if any_index {
                "signature_index_ready"
            } else {
                "signature_index_unavailable"
            },
            if any_deps {
                "dependencies_ready"
            } else {
                "dependencies_waiting"
            },
        ]);
    }
    let failure_history = private_failures.map(failure_summary);
    if !completed {
        if let Some(history) = &failure_history {
            tags.extend(
                history
                    .known_missing_prerequisites
                    .iter()
                    .map(|cause| cause.failure_class.as_str()),
            );
        }
    }
    let tags = tags.into_iter().map(str::to_owned).collect();
    let modules: Vec<_> = modules.into_values().collect();
    let missing_signature_indexes: Vec<_> = modules
        .iter()
        .filter(|m| !m.signature_index_ready)
        .map(|m| m.name.clone())
        .collect();
    let blockers = private_failures.map(|_| {
        if ready {
            return Vec::new();
        }
        blockers.extend(
            missing_signature_indexes
                .iter()
                .map(|m| format!("signature index unavailable: {m}")),
        );
        blockers.into_iter().collect()
    });
    TaskSolvability {
        ready,
        open_nodes,
        signature_index_revision: evidence.signature_index_revision(task).map(str::to_owned),
        missing_modules: modules
            .iter()
            .filter(|m| !m.mounted)
            .map(|m| m.name.clone())
            .collect(),
        missing_signature_indexes,
        failure_history,
        blockers,
        modules,
        ready_open_nodes: ready_nodes,
        dependencies_ready: any_deps,
        environment_ready: any_imports,
        signature_index_ready: any_index,
        tags,
    }
}

pub(crate) fn summary(
    task: TaskSummaryRecord,
    nodes: &[NodeSummaryRecord],
    evidence: &dyn ImportEvidence,
    private_failures: Option<&[TaskFailureClassRecord]>,
) -> TaskCatalogueEntry {
    let solvability = solvability(&task, nodes, evidence, private_failures);
    let catalogue_paused = !task.dispatch_enabled && task.pause_reason.is_some();
    TaskCatalogueEntry {
        task,
        catalogue_paused,
        solvability_tags: solvability.tags.clone(),
        solvability,
    }
}
