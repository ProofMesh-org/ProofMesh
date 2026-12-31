use super::*;

fn collect_effective_and_allowed_imports(
    task: &MergeTask,
    order: &[&MergeNode],
) -> Result<(BTreeSet<String>, BTreeSet<String>), DomainError> {
    let mut imports = if !task.shared_prelude.trim().is_empty() {
        task.imports.clone()
    } else {
        Vec::new()
    };
    for node in order {
        if node.imports.is_empty() {
            imports.extend(task.imports.iter().cloned());
        } else {
            imports.extend(node.imports.iter().cloned());
        }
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
    Ok((effective_imports, allowed_imports))
}

fn is_reserved_multi_file_import(name: &str) -> bool {
    name == "ProofMeshTask" || name.starts_with("ProofMeshTask.")
}

/// Returns `true` when `assemble_task` failed either because the assembled
/// single-file source exceeded 2 MiB (`MERGED_PROOF_TOO_LARGE`) or because a
/// fragment hit a single-file-only scope guard (such as `private` declarations)
/// while the entire task graph, imports, frozen contract, and node fragments
/// remain valid for isolated multi-file Lake verification.
pub fn can_promote_single_file_assembly_error(task: &MergeTask, error: &DomainError) -> bool {
    if error.to_string() == MERGED_PROOF_TOO_LARGE {
        return true;
    }
    let Ok(order) = ordered_nodes(task) else {
        return false;
    };
    let Ok((effective_imports, _)) = collect_effective_and_allowed_imports(task, &order) else {
        return false;
    };
    if task
        .imports
        .iter()
        .chain(task.allowed_imports.iter())
        .any(|m| is_reserved_multi_file_import(m))
        || effective_imports
            .iter()
            .any(|m| is_reserved_multi_file_import(m))
    {
        return false;
    }
    if !task.shared_prelude.trim().is_empty()
        && check_multi_file_fragment(&task.shared_prelude, "shared_prelude", true).is_err()
    {
        return false;
    }
    let Ok(frozen) = normalize_statement(&task.frozen_statement, "frozen statement") else {
        return false;
    };
    if parse_theorem_statement(&frozen).is_none()
        && !is_valid_lean_declaration_name(&task.module_name)
    {
        return false;
    }
    let mut saw_single_file_only_error = false;
    if !task.shared_prelude.trim().is_empty()
        && check_scoped_fragment(&task.shared_prelude, "shared_prelude", true).is_err()
    {
        saw_single_file_only_error = true;
    }
    for node in order {
        let Some(body) = node.body.as_deref() else {
            return false;
        };
        if check_multi_file_fragment(body, "proof", false).is_err()
            || check_multi_file_fragment(&node.helpers, "helpers", true).is_err()
        {
            return false;
        }
        if check_scoped_fragment(body, "proof", false).is_err()
            || check_scoped_fragment(&node.helpers, "helpers", true).is_err()
        {
            saw_single_file_only_error = true;
        }
        let Ok(statement) = normalize_statement(&node.statement, "statement") else {
            return false;
        };
        if statement.starts_with("theorem ") && parse_theorem_statement(&statement).is_none() {
            return false;
        }
    }
    saw_single_file_only_error
}

pub fn assemble_task(task: &MergeTask) -> Result<AssembledLeanLeaf, DomainError> {
    let order = ordered_nodes(task)?;
    let (effective_imports, allowed_imports) = collect_effective_and_allowed_imports(task, &order)?;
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
