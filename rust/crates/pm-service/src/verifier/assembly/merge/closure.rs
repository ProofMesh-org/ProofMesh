use super::*;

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
