//! Build a single closed Lean module. Dependency hypotheses used during L1
//! verification are discharged by earlier declarations, never by axioms.
use super::*;
use pm_data::{MergeNode, MergeTask};
use std::collections::BTreeMap;

/// Assemble an opt-in, one-module-per-node closure request. The returned
/// `source` is the exact compact JSON document consumed by closure workers.
pub fn assemble_closure(
    task: &MergeTask,
    toolchain: &str,
    manifest: &str,
    revision: &str,
) -> Result<AssembledLeanLeaf, DomainError> {
    if [toolchain, manifest, revision]
        .iter()
        .any(|s| s.trim().is_empty())
    {
        return Err(invalid("closure baseline fields must not be empty"));
    }
    let order = ordered_nodes(task)?;
    if task
        .nodes
        .iter()
        .any(|n| n.version <= 0 || n.verification_run.is_none_or(|id| id <= 0))
    {
        return Err(invalid("missing current L1 or glue evidence"));
    }
    let mut index = BTreeMap::new();
    for node in &task.nodes {
        if index.insert(node.id.as_str(), node).is_some() {
            return Err(invalid("duplicate proof node id"));
        }
    }
    let mut names = BTreeMap::new();
    for (i, node) in order.iter().enumerate() {
        names.insert(node.id.as_str(), format!("PmClosureN{}", i + 1));
    }
    let mut imports = task.imports.clone();
    for node in &task.nodes {
        imports.extend(node.imports.iter().cloned());
    }
    let allowed: BTreeSet<String> = validate_module_names(&task.allowed_imports)?
        .into_iter()
        .collect();
    let effective: BTreeSet<String> = validate_module_names(&imports)?.into_iter().collect();
    let mut authorized = allowed.clone();
    authorized.extend(validate_module_names(&task.imports)?);
    if authorized.is_empty() {
        authorized.insert("Mathlib".into());
    }
    validate_imports_against_allowlist(&effective, &authorized)?;

    let mut modules = Vec::new();
    let shared = !task.shared_prelude.trim().is_empty();
    if order.len() + usize::from(shared) > 256 {
        return Err(invalid("closure exceeds overlay capacity"));
    }
    if shared {
        check_scoped_fragment(&task.shared_prelude, "shared_prelude", true)?;
        let source = format!(
            "{}section\nnamespace ProofMesh.Shared\n{}\nend ProofMesh.Shared\nend\n",
            import_header(&effective),
            normalize_sublemma_hygiene(&task.shared_prelude)
        );
        modules
            .push(serde_json::json!({"name":"PmClosureShared","source":source,"dependencies":[]}));
    }
    for node in &order {
        let name = names[node.id.as_str()].clone();
        let body = node
            .body
            .as_deref()
            .ok_or_else(|| invalid("missing verified proof"))?;
        check_scoped_fragment(body, "proof", false)?;
        check_scoped_fragment(&node.helpers, "helpers", true)?;
        let stmt = normalize_statement(&node.statement, "statement")?;
        let parsed = if stmt.starts_with("theorem ") {
            Some(parse_theorem_statement(&stmt).ok_or_else(|| invalid("invalid theorem"))?)
        } else {
            None
        };
        let ty = parsed
            .as_ref()
            .map(ParsedTheorem::type_expr)
            .unwrap_or_else(|| proposition_term(&stmt));
        // Glue can list a shared child as a prerequisite. Reproduce its
        // first occurrence order, while rejecting duplicates within either list.
        for edges in [&node.deps, &node.children] {
            if edges.iter().collect::<BTreeSet<_>>().len() != edges.len() {
                return Err(invalid("duplicate direct prerequisite"));
            }
        }
        let mut seen = BTreeSet::new();
        let direct: Vec<_> = node
            .deps
            .iter()
            .chain(&node.children)
            .filter(|id| seen.insert(*id))
            .collect();
        let mut node_imports: BTreeSet<String> =
            validate_module_names(&node.imports)?.into_iter().collect();
        node_imports.extend(validate_module_names(&task.imports)?);
        validate_imports_against_allowlist(&node_imports, &authorized)?;
        let mut deps: Vec<String> = direct.iter().map(|id| names[id.as_str()].clone()).collect();
        if shared && deps.is_empty() {
            deps.push("PmClosureShared".into());
        }
        node_imports.extend(deps.iter().cloned());
        let mut source = import_header(&node_imports);
        source.push_str(&format!("section\nnamespace {name}\n"));
        if !node.helpers.trim().is_empty() {
            source.push_str(&normalize_sublemma_hygiene(&node.helpers));
            source.push('\n');
        }
        let mut used = BTreeSet::new();
        let mut premises = Vec::new();
        for id in direct {
            let dep = index
                .get(id.as_str())
                .ok_or_else(|| invalid("missing direct prerequisite"))?;
            let dep_name = names
                .get(id.as_str())
                .ok_or_else(|| invalid("dependency order"))?;
            let binder = sanitize_lean_binder(id, &mut used);
            let dep_stmt = normalize_statement(&dep.statement, "prerequisite statement")?;
            let dep_ty = if dep_stmt.starts_with("theorem ") {
                let d = parse_theorem_statement(&dep_stmt)
                    .ok_or_else(|| invalid("invalid prerequisite theorem"))?;
                d.type_expr()
            } else {
                proposition_term(&dep_stmt)
            };
            premises.push((binder, dep_name.clone(), dep_ty));
        }
        let mut binders = String::new();
        for (binder, _, dep_ty) in &premises {
            binders.push_str(&format!(" ({binder} : {dep_ty})"));
        }
        let result_type = if let Some(p) = parsed
            .as_ref()
            .filter(|_| premises.is_empty() && !node.decomposed)
        {
            binders.push(' ');
            binders.push_str(p.binders);
            p.return_type
        } else {
            &ty
        };
        source.push_str(&format!(
            "theorem conditional{binders} : {result_type} :=\n"
        ));
        source.push_str(&indent_lines(&normalize_sublemma_hygiene(body), "  "));
        source.push_str(&format!("\ntheorem closureResult : {ty} := @conditional"));
        for (_, module, _) in &premises {
            source.push_str(&format!(" (@{module}.closureResult)"));
        }
        source.push_str(&format!("\nend {name}\nend\n"));
        modules.push(serde_json::json!({"name":name,"source":source,"dependencies":deps}));
    }
    let root = order
        .iter()
        .find(|n| n.root)
        .ok_or_else(|| invalid("missing root"))?;
    let root_name = &names[root.id.as_str()];
    let frozen = normalize_statement(&task.frozen_statement, "frozen statement")?;
    let signature = if let Some(p) = parse_theorem_statement(&frozen) {
        format!("theorem {} : {}", p.name, p.type_expr())
    } else {
        format!(
            "theorem {} : {}",
            task.module_name,
            proposition_term(&frozen)
        )
    };
    let consumer =
        format!("import {root_name}\n{signature} := by\n  exact @{root_name}.closureResult\n");
    let bytes = serde_json::to_vec(task).map_err(|_| invalid("cannot encode graph evidence"))?;
    let snapshot = hex::encode(Sha256::digest(bytes));
    let payload = serde_json::json!({"policy":"closure-v1","toolchain":toolchain,"manifest":manifest,"revision":revision,"snapshot":snapshot,"allowed_imports":authorized,"modules":modules,"consumer":consumer,"signature":signature});
    let source = serde_json::to_string(&payload).map_err(|_| invalid("cannot encode closure"))?;
    if source.len() > MAX_MERGED_SOURCE_BYTES {
        return Err(invalid("closure exceeds 2 MiB"));
    }
    let content_sha256 = hex::encode(Sha256::digest(source.as_bytes()));
    Ok(AssembledLeanLeaf {
        source,
        signature,
        effective_imports: effective,
        allowed_imports: authorized,
        content_sha256,
    })
}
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
    // Legacy helpers such as private theorems are valid in isolated Lake
    // modules. Measure the whole file before reporting a single-file-only
    // scope error, even when that helper occurs in the first dependency.
    let mut single_file_error = None;
    let mut check_fragment = |code: &str, name: &str, allow_empty: bool| {
        if let Err(error) = check_scoped_fragment(code, name, allow_empty) {
            if check_multi_file_fragment(code, name, allow_empty).is_err() {
                return Err(error);
            }
            single_file_error.get_or_insert(error);
        }
        Ok(())
    };
    let mut source = import_header(&effective_imports);
    if !task.shared_prelude.trim().is_empty() {
        check_fragment(&task.shared_prelude, "shared_prelude", true)?;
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
        check_fragment(body, "proof", false)?;
        check_fragment(&node.helpers, "helpers", true)?;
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
    if let Some(error) = single_file_error {
        return Err(error);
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
    fn closure_single_leaf_exports_root_without_dependencies() {
        let mut task = fixture();
        task.nodes[0].version = 1;
        task.nodes[0].verification_run = Some(1);
        let assembled = assemble_closure(&task, "lean-v4", "manifest", "revision").unwrap();
        let doc: serde_json::Value = serde_json::from_str(&assembled.source).unwrap();
        let modules = doc["modules"].as_array().unwrap();
        assert_eq!(modules.len(), 1);
        assert_eq!(modules[0]["name"], "PmClosureN1");
        assert_eq!(modules[0]["dependencies"], serde_json::json!([]));
        let source = modules[0]["source"].as_str().unwrap();
        assert!(source.contains("theorem conditional (n : Nat) : n = n"));
        assert!(source.contains("theorem closureResult : (∀ (n : Nat), (n = n)) := @conditional"));
        assert_eq!(assembled.signature, "theorem demo : (∀ (n : Nat), (n = n))");
        assert_eq!(doc["signature"], assembled.signature);
        assert_eq!(doc["consumer"], "import PmClosureN1\ntheorem demo : (∀ (n : Nat), (n = n)) := by\n  exact @PmClosureN1.closureResult\n");
    }

    #[test]
    fn closure_capacity_counts_the_shared_module_but_not_the_consumer() {
        let mut task = fixture();
        task.nodes[0].version = 1;
        task.nodes[0].verification_run = Some(1);
        let mut leaf = task.nodes[0].clone();
        leaf.root = false;
        task.nodes[0].decomposed = true;
        task.nodes[0].body = Some("by exact @child2".into());
        for seq in 2..=256 {
            leaf.id = format!("child{seq}");
            leaf.seq = seq;
            leaf.verification_run = Some(seq);
            task.nodes[0].children.push(leaf.id.clone());
            task.nodes.push(leaf.clone());
        }
        let assemble = |task: &MergeTask| assemble_closure(task, "lean-v4", "manifest", "revision");
        let plan = assemble(&task).unwrap();
        let doc: serde_json::Value = serde_json::from_str(&plan.source).unwrap();
        assert_eq!(doc["modules"].as_array().unwrap().len(), 256);

        // The independent single-file check still fits. Counting the shared
        // prelude as a 257th overlay must not silently drop it from the plan.
        task.shared_prelude = "def commonValue : Nat := 0".into();
        assert!(assemble_task(&task).unwrap().source.len() < MAX_MERGED_SOURCE_BYTES);
        assert!(matches!(
            assemble(&task),
            Err(DomainError::BadRequest(message)) if message == "closure exceeds overlay capacity"
        ));
        task.nodes.pop();
        task.nodes[0].children.pop();
        let plan = assemble(&task).unwrap();
        let doc: serde_json::Value = serde_json::from_str(&plan.source).unwrap();
        assert_eq!(doc["modules"].as_array().unwrap().len(), 256);
        assert_eq!(doc["modules"][0]["name"], "PmClosureShared");
    }

    #[test]
    fn both_assemblers_reject_inconsistent_decomposition() {
        let mut task = fixture();
        task.nodes[0].version = 1;
        task.nodes[0].verification_run = Some(1);
        task.nodes[0].decomposed = true;
        let assert_decomposition_error = |task: &MergeTask| {
            for result in [
                assemble_task(task),
                assemble_closure(task, "lean-v4", "manifest", "revision"),
            ] {
                assert!(matches!(result, Err(DomainError::BadRequest(ref message))
                    if message.contains("inconsistent decomposition")));
            }
        };
        assert_decomposition_error(&task);

        let mut child = task.nodes[0].clone();
        child.id = "child".into();
        child.root = false;
        child.decomposed = false;
        child.seq = 2;
        child.verification_run = Some(2);
        child.statement = "theorem helper (n : Nat) : n = n".into();
        task.nodes[0].children.push(child.id.clone());
        task.nodes[0].body = Some("by exact @child".into());
        task.nodes.push(child);
        assemble_task(&task).unwrap();
        assemble_closure(&task, "lean-v4", "manifest", "revision").unwrap();

        task.nodes[0].decomposed = false;
        assert_decomposition_error(&task);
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
    fn legacy_helper_does_not_hide_later_single_file_overflow() {
        let mut task = fixture();
        let mut child = task.nodes[0].clone();
        child.root = false;
        child.id = "child".into();
        child.seq = 2;
        child.helpers = "private theorem localFact : True := by trivial".into();
        task.nodes[0].children.push(child.id.clone());
        task.nodes[0].decomposed = true;
        task.nodes[0].body = Some("by exact child".into());
        task.nodes.push(child);
        let error = assemble_task(&task).unwrap_err().to_string();
        assert!(error.contains("`private`"));

        // The first node fits. Only rendering the parent crosses the limit.
        let padding = format!("-- {}", "中".repeat(350_000));
        task.nodes[1].helpers.push('\n');
        task.nodes[1].helpers.push_str(&padding);
        task.nodes[0].helpers = padding;
        assert_eq!(
            assemble_task(&task).unwrap_err().to_string(),
            MERGED_PROOF_TOO_LARGE
        );

        // A fragment forbidden in both formats still fails closed.
        task.nodes[1].helpers.push_str("\nexport Nat (succ)");
        assert_eq!(assemble_task(&task).unwrap_err().to_string(), error);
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

    #[test]
    fn closure_protocol_preserves_parameterized_diamond_and_snapshot() {
        let mut task: MergeTask = serde_json::from_value(serde_json::json!({
            "task_id":"L-closure-diamond","module_name":"diamond","merge_version":7,
            "frozen_statement":"theorem diamond (n : Nat) : n = n",
            "imports":["Init"],"allowed_imports":["Init"],"shared_prelude":"",
            "nodes":[
                {"id":"root","seq":1,"root":true,"statement":"theorem diamond (n : Nat) : n = n","imports":[],"deps":[],"children":["left","right"],"decomposed":true,"helpers":"","body":"by exact @left"},
                {"id":"left","seq":2,"root":false,"statement":"theorem leftResult (n : Nat) : n = n","imports":[],"deps":[],"children":["base"],"decomposed":true,"helpers":"","body":"by exact @base"},
                {"id":"right","seq":3,"root":false,"statement":"theorem rightResult (n : Nat) : n = n","imports":[],"deps":[],"children":["base"],"decomposed":true,"helpers":"","body":"by exact @base"},
                {"id":"base","seq":4,"root":false,"statement":"theorem baseResult (n : Nat) : n = n","imports":[],"deps":[],"children":[],"decomposed":false,"helpers":"","body":"by rfl"}
            ]
        })).unwrap();
        assert!(assemble_closure(&task, "lean-v4", "manifest", "revision").is_err());
        for n in &mut task.nodes {
            n.version = 1;
            n.verification_run = Some(n.seq);
        }
        let assembled = assemble_closure(&task, "lean-v4", "manifest", "revision").unwrap();
        if let Some(path) = std::env::var_os("PM_CLOSURE_EXPORT") {
            std::fs::write(path, &assembled.source).unwrap();
        }
        let doc: serde_json::Value = serde_json::from_str(&assembled.source).unwrap();
        assert_eq!(doc["policy"], "closure-v1");
        assert_eq!(doc["modules"].as_array().unwrap().len(), 4);
        assert_eq!(doc["modules"][3]["name"], "PmClosureN4");
        assert_eq!(
            doc["modules"][3]["dependencies"],
            serde_json::json!(["PmClosureN2", "PmClosureN3"])
        );
        assert!(doc["consumer"]
            .as_str()
            .unwrap()
            .contains("@PmClosureN4.closureResult"));
        assert_eq!(doc["signature"], assembled.signature);
        assert_eq!(doc["snapshot"].as_str().unwrap().len(), 64);
        task.nodes[0].deps.push("left".into());
        let overlap = assemble_closure(&task, "lean-v4", "manifest", "revision").unwrap();
        let overlap: serde_json::Value = serde_json::from_str(&overlap.source).unwrap();
        assert_eq!(overlap["modules"], doc["modules"]);
        task.nodes[0].deps.push("left".into());
        assert!(assemble_closure(&task, "lean-v4", "manifest", "revision").is_err());
        task.nodes[0].deps.clear();
        task.nodes[1].version += 1;
        let changed = assemble_closure(&task, "lean-v4", "manifest", "revision").unwrap();
        assert_ne!(changed.content_sha256, assembled.content_sha256);
        assert_eq!(doc["consumer"],"import PmClosureN4\ntheorem diamond : (∀ (n : Nat), (n = n)) := by\n  exact @PmClosureN4.closureResult\n");
    }
}
