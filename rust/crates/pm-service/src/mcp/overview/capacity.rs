use crate::verifier::assembly::MAX_MERGED_SOURCE_BYTES;
use pm_domain::{OverviewNodeRecord, TaskOverviewBundle};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};

/// Estimate the current graph without loading proof text or running assembly.
/// Rounded allowances cover the frozen contract + root alias, each namespace +
/// theorem and each distinct let binding, including space for long sequence IDs.
/// They are planning margins, not upper bounds on normalization or future work.
pub(super) fn merge_capacity(
    bundle: &TaskOverviewBundle,
    nodes: &HashMap<&str, &OverviewNodeRecord>,
    active_shared: &BTreeMap<&str, Vec<&str>>,
) -> Value {
    const LIMIT: u64 = MAX_MERGED_SOURCE_BYTES as u64;
    const WARN_AT: u64 = (LIMIT * 9).div_ceil(10);
    const ROOT_BYTES: u64 = 512;
    const NODE_BYTES: u64 = 160;
    const BINDING_BYTES: u64 = 80;

    let t = &bundle.task;
    let mut imports: HashSet<&str> = t.imports.iter().map(String::as_str).collect();
    let mut overhead = ROOT_BYTES
        + 2 * (t.frozen_statement.len() + t.module_name.len()) as u64
        + t.shared_prelude.len() as u64;
    let mut fragments = 0_u64;
    let mut unfinished = 0_usize;
    for n in bundle.nodes.iter().filter(|n| n.status != "PRUNED") {
        imports.extend(n.imports.iter().map(String::as_str));
        overhead += NODE_BYTES + n.statement.len() as u64;
        let terminal = matches!(n.status.as_str(), "VERIFIED" | "DECOMPOSED");
        if terminal {
            fragments += n.assembly_fragment_bytes as u64;
        }
        if !terminal || !n.has_assembly_body {
            unfinished += 1;
        }

        // Charge the ordinary parent edge here. Other references to the same
        // child add a binding per distinct parent, never a second proof body.
        if n.parent_node_id
            .as_deref()
            .and_then(|id| nodes.get(id))
            .is_some_and(|p| p.status != "PRUNED")
        {
            overhead += BINDING_BYTES + n.node_id.len() as u64;
        }
        let shared = active_shared.get(n.node_id.as_str()).into_iter().flatten();
        let mut seen = HashSet::new();
        for id in n
            .depends_on
            .iter()
            .map(String::as_str)
            .chain(shared.copied())
        {
            if nodes.get(id).is_some_and(|child| {
                child.status != "PRUNED"
                    && child.parent_node_id.as_deref() != Some(n.node_id.as_str())
            }) && seen.insert(id)
            {
                overhead += BINDING_BYTES + id.len() as u64;
            }
        }
    }
    for name in imports {
        overhead += "import \n".len() as u64 + name.len() as u64;
    }
    let estimated = fragments + overhead;
    let warning = match estimated {
        n if n > LIMIT => Some("over_limit"),
        LIMIT => Some("at_limit"),
        WARN_AT.. => Some("near_limit"),
        _ => None,
    };
    let effective_merge_mode = if !bundle.single_file_recovery
        && (t.merge_mode == pm_domain::MERGE_MODE_MULTI_FILE || estimated > LIMIT)
    {
        pm_domain::MERGE_MODE_MULTI_FILE
    } else {
        pm_domain::MERGE_MODE_SINGLE_FILE
    };
    json!({
        "limit_bytes": LIMIT,
        "warn_at_bytes": WARN_AT,
        "stored_fragment_bytes": fragments,
        "estimated_source_bytes": estimated,
        "unfinished_nodes": unfinished,
        "warning": warning,
        "estimate_only": true,
        "multi_file_fallback": !bundle.single_file_recovery,
        "single_file_recovery": bundle.single_file_recovery,
        "effective_merge_mode": effective_merge_mode,
        "uncertainty": "Future proofs are excluded. Formatting, normalization and replanning can change the size. Single-file recovery requires stored fragments and final source to fit 2 MiB."
    })
}
