//! Build a single closed Lean module. Dependency hypotheses used during L1
//! verification are discharged by earlier declarations, never by axioms.

mod closure;
mod single_file;
#[cfg(test)]
mod tests;

pub use closure::assemble_closure;
pub use single_file::{assemble_task, can_promote_single_file_assembly_error};

use super::*;
use pm_data::{MergeNode, MergeTask};
use std::collections::BTreeMap;

pub const MERGED_PROOF_TOO_LARGE: &str = "merged proof exceeds 2 MiB";

fn invalid(message: &str) -> DomainError {
    DomainError::BadRequest(message.into())
}

fn ordered_nodes(task: &MergeTask) -> Result<Vec<&MergeNode>, DomainError> {
    let mut roots = task.nodes.iter().filter(|n| n.root);
    let root = roots.next().ok_or_else(|| invalid("missing root"))?;
    let root_stmt = normalize_statement(&root.statement, "root statement")?;
    let frozen_stmt = normalize_statement(&task.frozen_statement, "frozen statement")?;
    if roots.next().is_some() || root_stmt != frozen_stmt {
        return Err(invalid("ambiguous or changed root statement"));
    }
    let index: BTreeMap<_, _> = task.nodes.iter().map(|n| (n.id.as_str(), n)).collect();
    let mut order = Vec::new();
    let mut stack = vec![(root, false)];
    let mut visiting = BTreeSet::new();
    let mut done = BTreeSet::new();
    while let Some((node, exit)) = stack.pop() {
        if done.contains(&node.id) {
            continue;
        }
        if exit {
            visiting.remove(&node.id);
            done.insert(&node.id);
            order.push(node);
            continue;
        }
        let has_children = !node.children.is_empty();
        if !visiting.insert(&node.id) || node.decomposed != has_children {
            return Err(invalid("cycle or inconsistent decomposition"));
        }
        stack.push((node, true));
        for dep in node.deps.iter().chain(&node.children).rev() {
            let child = index
                .get(dep.as_str())
                .ok_or_else(|| invalid("missing dependency"))?;
            stack.push((child, false));
        }
    }
    if order.len() != task.nodes.len() {
        return Err(invalid("unreachable proof node"));
    }
    Ok(order)
}
