//! Build a single closed Lean module. Dependency hypotheses used during L1
//! verification are discharged by earlier declarations, never by axioms.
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
        if !visiting.insert(&node.id) || node.decomposed == node.children.is_empty() {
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

pub fn assemble_task(task: &MergeTask) -> Result<AssembledLeanLeaf, DomainError> {
    let order = ordered_nodes(task)?;
    let mut imports = task.imports.clone();
    for node in &order {
        imports.extend(node.imports.iter().cloned());
    }
    let effective_imports = validate_module_names(&imports)?
        .into_iter()
        .collect::<BTreeSet<_>>();
    let mut allowed_imports = validate_module_names(&task.allowed_imports)?
        .into_iter()
        .collect::<BTreeSet<_>>();
    allowed_imports.extend(validate_module_names(&task.imports)?);
    if allowed_imports.is_empty() {
        allowed_imports.insert("Mathlib".into());
    }
    validate_imports_against_allowlist(&effective_imports, &allowed_imports)?;
    let mut source = import_header(&effective_imports);
    if !task.shared_prelude.trim().is_empty() {
        check_scoped_fragment(&task.shared_prelude, "shared_prelude", true)?;
        source.push_str(&format!(
            "section\nnamespace ProofMesh.Shared\n{}\nend ProofMesh.Shared\nend\n",
            normalize_sublemma_hygiene(&task.shared_prelude)
        ));
    }
    let frozen = normalize_statement(&task.frozen_statement, "frozen statement")?;
    let (target, root_type) = if let Some(parsed) = parse_theorem_statement(&frozen) {
        (parsed.name, parsed.type_expr())
    } else {
        if !is_valid_lean_declaration_name(&task.module_name) {
            return Err(invalid("invalid root module name"));
        }
        (task.module_name.as_str(), proposition_term(&frozen))
    };
    source.push_str("section\n");
    source.push_str(&frozen_contract("proofMeshRootFrozenContract", &root_type));
    source.push_str("end\n\n");
    let local_name = if target == "goal" { "pmResult" } else { "goal" };
    let mut names = BTreeMap::new();
    let mut signature = String::new();
    for node in order {
        let body = node
            .body
            .as_deref()
            .ok_or_else(|| invalid("missing verified proof"))?;
        check_scoped_fragment(body, "proof", false)?;
        check_scoped_fragment(&node.helpers, "helpers", true)?;
        let statement = normalize_statement(&node.statement, "statement")?;
        let parsed = if statement.starts_with("theorem ") {
            Some(parse_theorem_statement(&statement).ok_or_else(|| invalid("invalid theorem"))?)
        } else {
            None
        };
        let ty = parsed
            .as_ref()
            .map(ParsedTheorem::type_expr)
            .unwrap_or_else(|| proposition_term(&statement));
        let ns = format!("ProofMesh.Node_n{}", node.seq);
        source.push_str(&format!("section\nnamespace {ns}\n"));
        if !node.helpers.trim().is_empty() {
            source.push_str(&normalize_sublemma_hygiene(&node.helpers));
            source.push('\n');
        }
        // Leaf bodies may refer to named theorem binders. Glue was checked
        // against the full forall type, with dependencies as local hypotheses.
        let binders = parsed
            .as_ref()
            .filter(|_| node.deps.is_empty() && !node.decomposed);
        if let Some(decl) = binders {
            source.push_str(&format!(
                "theorem {local_name} {} : {} :=\n",
                decl.binders, decl.return_type
            ));
        } else {
            source.push_str(&format!("theorem {local_name} : {ty} :=\n"));
        }
        let mut used = BTreeSet::new();
        let mut seen = BTreeSet::new();
        for id in node.deps.iter().chain(&node.children) {
            if seen.insert(id) {
                let binder = sanitize_lean_binder(id, &mut used);
                let name = names.get(id).ok_or_else(|| invalid("dependency order"))?;
                source.push_str(&format!("  let {binder} := @{name}\n"));
            }
        }
        source.push_str(&indent_lines(&normalize_sublemma_hygiene(body), "  "));
        source.push_str(&format!("\nend {ns}\nend\n\n"));
        let result = format!("{ns}.{local_name}");
        if node.root {
            signature = match parsed {
                Some(decl) if !decl.binders.is_empty() => format!("theorem {} : {ty}", decl.name),
                Some(_) => statement,
                None => format!("theorem {target} : {ty}"),
            };
            source.push_str(&format!("section\n{signature} :=\n  @{result}\nend\n\nexample : proofMeshRootFrozenContract := @{target}\n"));
        }
        names.insert(&node.id, result);
        if source.len() > MAX_MERGED_SOURCE_BYTES {
            return Err(invalid(MERGED_PROOF_TOO_LARGE));
        }
    }
    let content_sha256 = hex::encode(Sha256::digest(source.as_bytes()));
    Ok(AssembledLeanLeaf {
        source,
        signature,
        effective_imports,
        allowed_imports,
        content_sha256,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> MergeTask {
        serde_json::from_value(serde_json::json!({
            "task_id":"L-demo","module_name":"Demo","merge_version":1,
            "imports":[],"allowed_imports":[],"shared_prelude":"",
            "frozen_statement":"theorem demo (n : Nat) : n = n",
            "nodes":[{"id":"root","seq":1,"root":true,"statement":"theorem demo (n : Nat) : n = n",
            "imports":[],"deps":[],"children":[],"decomposed":false,"helpers":"","body":"by rfl"}]
        }))
        .unwrap()
    }

    #[test]
    fn single_leaf_keeps_binders_and_audits_the_closed_type() {
        let assembled = assemble_task(&fixture()).unwrap();
        assert_eq!(assembled.signature, "theorem demo : (∀ (n : Nat), (n = n))");
        assert!(assembled.source.contains("theorem goal (n : Nat) : n = n"));
        assert!(assembled
            .source
            .contains("example : proofMeshRootFrozenContract := @demo"));
    }

    #[test]
    fn spdx_notice_survives_leaf_and_merged_assembly_without_changing_signatures() {
        const NOTICE: &str = "-- SPDX-License-Identifier: Apache-2.0";
        let mut task = fixture();
        let ctx = LeafVerificationContext {
            node_id: task.nodes[0].id.clone(),
            task_id: task.task_id.clone(),
            statement: task.frozen_statement.clone(),
            module_name: task.module_name.clone(),
            backend: "lean".into(),
            ..Default::default()
        };
        let body = format!("{NOTICE}\nby rfl");
        let plain_leaf = assemble_leaf_obligation(&ctx, "by rfl", "", None).unwrap();
        let marked_leaf = assemble_leaf_obligation(&ctx, &body, "", None).unwrap();
        let plain_task = assemble_task(&task).unwrap();
        task.nodes[0].body = Some(body);
        let marked_task = assemble_task(&task).unwrap();

        for (plain, marked) in [(plain_leaf, marked_leaf), (plain_task, marked_task)] {
            assert_eq!(marked.signature, plain.signature);
            assert_eq!(marked.source.matches(NOTICE).count(), 1);
            assert!(marked.source.contains(&format!("  {NOTICE}\n  by rfl")));
            assert_ne!(marked.content_sha256, plain.content_sha256);
        }
    }

    #[test]
    fn merged_source_limit_accepts_exact_utf8_size_and_rejects_one_more_byte() {
        let mut task = fixture();
        let available = MAX_MERGED_SOURCE_BYTES - assemble_task(&task).unwrap().source.len();
        // A helper adds its own newline. Pad a single comment to avoid changing the theorem.
        let mut helpers = String::from("-- λ");
        helpers.push_str(&"x".repeat(available - helpers.len() - 1));
        task.nodes[0].helpers = helpers;
        assert_eq!(assemble_task(&task).unwrap().source.len(), 2 * 1024 * 1024);
        task.nodes[0].helpers.push('x');
        assert!(assemble_task(&task)
            .unwrap_err()
            .to_string()
            .contains("merged proof exceeds 2 MiB"));
    }

    #[test]
    fn invalid_graph_or_frozen_contract_never_reaches_verifier() {
        let mut t = fixture();
        t.nodes[0].deps.push("absent".into());
        assert!(assemble_task(&t).is_err());
        t.nodes[0].deps[0] = "root".into();
        assert!(assemble_task(&t).is_err());
        t.nodes[0].deps.clear();
        t.frozen_statement = "False".into();
        assert!(assemble_task(&t).is_err());
    }

    #[test]
    fn root_statement_normalization_tolerates_crlf_and_comments_and_implicit_binders() {
        let task: MergeTask = serde_json::from_value(serde_json::json!({
            "task_id": "L-implicit",
            "module_name": "Conjectures.Demo.Implicit",
            "merge_version": 1,
            "imports": [],
            "allowed_imports": [],
            "shared_prelude": "",
            "frozen_statement": "theorem demo (k : Nat) : k = k",
            "nodes": [
                {
                    "id": "root",
                    "seq": 1,
                    "root": true,
                    "statement": "theorem demo (k : Nat) : k = k -- trailing comment\r\n",
                    "imports": [],
                    "deps": [],
                    "children": ["leaf"],
                    "decomposed": true,
                    "helpers": "",
                    "body": "by intro k; exact leaf k"
                },
                {
                    "id": "leaf",
                    "seq": 2,
                    "root": false,
                    "statement": "theorem helper {α : Type} [Inhabited α] (x : α) : x = x",
                    "imports": [],
                    "deps": [],
                    "children": [],
                    "decomposed": false,
                    "helpers": "",
                    "body": "by rfl"
                }
            ]
        }))
        .unwrap();
        let assembled = assemble_task(&task).unwrap();
        assert_eq!(assembled.signature, "theorem demo : (∀ (k : Nat), (k = k))");
        assert!(assembled
            .source
            .contains("theorem goal {α : Type} [Inhabited α] (x : α) : x = x :="));
        assert!(assembled
            .source
            .contains("let leaf := @ProofMesh.Node_n2.goal"));
    }
}
