use super::*;

pub(in crate::mcp) fn compute_assemblable_nodes(
    bundle: &TaskOverviewBundle,
    shared_by_parent: &BTreeMap<&str, Vec<&str>>,
) -> BTreeSet<String> {
    let graph: Vec<_> = bundle
        .nodes
        .iter()
        .filter(|n| n.status != "PRUNED")
        .map(|n| pm_domain::assembly::AssemblyNode {
            node_id: &n.node_id,
            status: &n.status,
            parent_node_id: n.parent_node_id.as_deref(),
            depends_on: &n.depends_on,
            shared_children: shared_by_parent
                .get(n.node_id.as_str())
                .cloned()
                .unwrap_or_default(),
            has_assembly_body: n.has_assembly_body,
        })
        .collect();
    pm_domain::assembly::assemblable_set(&graph)
}

#[allow(clippy::too_many_arguments)]
pub(in crate::mcp) fn single_node_solvability(
    task: &TaskSummaryRecord,
    node: &OverviewNodeRecord,
    nodes_by_id: &HashMap<&str, &OverviewNodeRecord>,
    open_leaf: bool,
    deps_ready: bool,
    evidence: &dyn ImportEvidence,
    node_failures: &[TaskFailureClassRecord],
) -> TaskSolvability {
    let mut merged_imports: BTreeSet<&str> = node.imports.iter().map(String::as_str).collect();
    for dep_id in &node.depends_on {
        if let Some(dep) = nodes_by_id.get(dep_id.as_str()) {
            merged_imports.extend(dep.imports.iter().map(String::as_str));
        }
    }

    let coverage = evidence.check(task, &merged_imports);
    let mut modules = Vec::new();
    for &name in merged_imports.iter().filter(|m| extension_module(m)) {
        let single = if coverage.environment_ready && coverage.signature_index_ready {
            coverage
        } else {
            evidence.check(task, &BTreeSet::from([name]))
        };
        modules.push(ModuleSolvability {
            name: name.to_owned(),
            mounted: coverage.environment_ready || single.environment_ready,
            signature_index_ready: coverage.signature_index_ready || single.signature_index_ready,
        });
    }

    let environment_ready = coverage.environment_ready;
    let signature_index_ready = coverage.signature_index_ready;
    let ready = open_leaf && environment_ready && signature_index_ready && deps_ready;

    let mut tags = vec![
        if ready { "solvable" } else { "not_solvable" }.to_string(),
        if environment_ready {
            "imports_ready"
        } else {
            "imports_unavailable"
        }
        .to_string(),
        if signature_index_ready {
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
    let history = failure_summary(node_failures);
    for cause in &history.known_missing_prerequisites {
        tags.push(cause.failure_class.clone());
    }

    let missing_modules: Vec<String> = modules
        .iter()
        .filter(|m| !m.mounted)
        .map(|m| m.name.clone())
        .collect();
    let missing_signature_indexes: Vec<String> = modules
        .iter()
        .filter(|m| !m.signature_index_ready)
        .map(|m| m.name.clone())
        .collect();

    let blockers = if ready {
        Vec::new()
    } else {
        let mut set = BTreeSet::new();
        if !deps_ready {
            set.insert("dependencies are not ready".to_string());
        }
        if !environment_ready {
            set.insert(evidence.environment_blocker(task, &merged_imports));
        }
        for m in &missing_signature_indexes {
            set.insert(format!("signature index unavailable: {m}"));
        }
        if node.status == "OPEN" && !open_leaf {
            set.insert("node is not dispatchable".to_string());
        }
        set.into_iter().collect()
    };

    TaskSolvability {
        ready,
        open_nodes: i64::from(open_leaf),
        ready_open_nodes: i64::from(ready),
        dependencies_ready: deps_ready,
        environment_ready,
        signature_index_ready,
        signature_index_revision: evidence.signature_index_revision(task).map(str::to_owned),
        modules,
        missing_modules,
        missing_signature_indexes,
        blockers: Some(blockers),
        failure_history: Some(history),
        tags,
    }
}
