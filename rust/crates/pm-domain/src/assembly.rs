//! Assembly eligibility for a single live task graph.
use std::collections::{BTreeSet, HashMap};

pub struct AssemblyNode<'a> {
    pub node_id: &'a str,
    pub status: &'a str,
    pub parent_node_id: Option<&'a str>,
    pub depends_on: &'a [String],
    pub shared_children: Vec<&'a str>,
    pub has_assembly_body: bool,
}

/// The retired `assemblable_nodes` predicate over one task: a
/// node is assemblable when it carries an assembly body, every dependency is
/// assemblable, its status matches its child shape (children → DECOMPOSED,
/// no children → VERIFIED), and every child is assemblable. Any dangling
/// reference, duplicate id or dependency, or cycle collapses the whole set
/// to empty. Process all edges, including shared children, even when a
/// prerequisite is blocked. An iterative topological pass also bounds stack use.
pub fn assemblable_set(nodes: &[AssemblyNode<'_>]) -> BTreeSet<String> {
    evaluate(nodes).unwrap_or_default()
}

/// Validate a proposed live graph even when none of its proofs are ready.
/// Share the assembly traversal so writers and readers agree on every edge.
pub fn validate_assembly_graph(nodes: &[AssemblyNode<'_>]) -> Result<(), String> {
    evaluate(nodes).map(|_| ())
}

fn evaluate(nodes: &[AssemblyNode<'_>]) -> Result<BTreeSet<String>, String> {
    let ids: HashMap<_, _> = nodes
        .iter()
        .enumerate()
        .map(|(i, n)| (n.node_id, i))
        .collect();
    if ids.len() != nodes.len() {
        return Err("duplicate node ID".into());
    }
    let mut parents = vec![Vec::new(); nodes.len()];
    let mut pending = vec![0usize; nodes.len()];
    let mut has_children = vec![false; nodes.len()];
    let mut ready: Vec<_> = nodes.iter().map(|n| n.has_assembly_body).collect();
    for (i, node) in nodes.iter().enumerate() {
        let mut deps = BTreeSet::new();
        for dep in node.depends_on {
            let Some(&index) = ids.get(dep.as_str()) else {
                return Err(format!(
                    "dependency {dep} is not a live node in this task (referenced by {})",
                    node.node_id
                ));
            };
            if !deps.insert(index) {
                return Err(format!("duplicate dependency {dep}"));
            }
            parents[index].push(i);
            pending[i] += 1;
        }
        if let Some(parent) = node.parent_node_id {
            let Some(&index) = ids.get(parent) else {
                return Err(format!("missing live parent {parent}"));
            };
            parents[i].push(index);
            pending[index] += 1;
            has_children[index] = true;
        }
        let mut shared = BTreeSet::new();
        for child in &node.shared_children {
            let Some(&index) = ids.get(child) else {
                return Err(format!("missing live shared child {child}"));
            };
            if !shared.insert(index) {
                return Err(format!("duplicate shared child {child}"));
            }
            if nodes[index].parent_node_id != Some(node.node_id) {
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
            result.insert(nodes[i].node_id.to_owned());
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
        return Err("decomposition would introduce a DAG cycle".into());
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_duplicate_shared_children() {
        let nodes = vec![
            AssemblyNode {
                node_id: "root",
                status: "DECOMPOSED",
                parent_node_id: None,
                depends_on: &[],
                shared_children: vec!["shared", "shared"],
                has_assembly_body: true,
            },
            AssemblyNode {
                node_id: "shared",
                status: "VERIFIED",
                parent_node_id: None,
                depends_on: &[],
                shared_children: vec![],
                has_assembly_body: true,
            },
        ];
        let err = validate_assembly_graph(&nodes).unwrap_err();
        assert!(err.contains("duplicate shared child shared"), "{err}");
        assert!(assemblable_set(&nodes).is_empty());
    }
}
