use super::*;

/// Assembles a standalone Lean 4 decomposition glue verification file for an
/// MCP `submit_skeleton` / `submit_refinement` (`decompose_node`) request.
///
/// Binds parent `depends_on` prerequisites, referenced `shared_child_ids`,
/// and newly proposed `children` as `Prop` hypotheses before the parent
/// theorem statement so the trusted external verifier checks that the glue
/// proves the parent strictly from those hypotheses without `sorry`.
pub fn assemble_glue_obligation(
    ctx: &DecompositionVerificationContext,
    children: &[ChildNodeSpec],
    glue_proof: &str,
    glue_helpers: &str,
    submitted_imports: Option<&[String]>,
) -> Result<AssembledLeanLeaf, DomainError> {
    if children.is_empty() && ctx.shared_children.is_empty() {
        return Err(DomainError::BadRequest(
            "decomposition requires at least one child or shared child".into(),
        ));
    }

    // Build authoritative server-side allowlist strictly from DB state
    // (never expanding it from caller-submitted `submitted_imports` or
    // `children[*].imports`).
    let mut raw_allowed = Vec::new();
    raw_allowed.extend(ctx.leaf.allowed_imports.iter().cloned());
    raw_allowed.extend(ctx.leaf.task_imports.iter().cloned());
    raw_allowed.extend(ctx.leaf.node_imports.iter().cloned());
    for dep in &ctx.leaf.deps {
        raw_allowed.extend(dep.imports.iter().cloned());
    }
    for shared in &ctx.shared_children {
        raw_allowed.extend(shared.imports.iter().cloned());
    }
    let mut allowed_imports: BTreeSet<String> =
        validate_module_names(&raw_allowed)?.into_iter().collect();
    if allowed_imports.is_empty() {
        allowed_imports.insert("Mathlib".into());
    }

    // Inherit parent/task imports, then union explicit caller imports and
    // child/shared/dependency imports, validating everything against the
    // server-side allowlist.
    let mut raw_effective: Vec<String> = if !ctx.leaf.node_imports.is_empty() {
        ctx.leaf.node_imports.clone()
    } else {
        ctx.leaf.task_imports.clone()
    };
    if let Some(extra) = submitted_imports {
        raw_effective.extend(extra.iter().cloned());
    }
    for dep in &ctx.leaf.deps {
        raw_effective.extend(dep.imports.iter().cloned());
    }
    for shared in &ctx.shared_children {
        raw_effective.extend(shared.imports.iter().cloned());
    }

    let mut glue_deps: Vec<LeafDependencyStatement> =
        Vec::with_capacity(ctx.leaf.deps.len() + ctx.shared_children.len() + children.len());
    let mut seen_existing = BTreeSet::new();
    let mut seen_binders: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();
    let mut register_binder = |node_id: &str| -> Result<(), DomainError> {
        let binder = normalize_lean_binder_base(node_id);
        if let Some(prev) = seen_binders.get(&binder) {
            if prev != node_id {
                return Err(DomainError::Conflict(format!(
                    "Lean glue binder collision: {prev:?} and {node_id:?} both map to `{binder}`"
                )));
            }
        } else {
            seen_binders.insert(binder, node_id.to_string());
        }
        Ok(())
    };
    for dep in &ctx.leaf.deps {
        if seen_existing.insert(dep.node_id.clone()) {
            register_binder(&dep.node_id)?;
            glue_deps.push(dep.clone());
        }
    }
    // A node may legally be both a parent prerequisite and a shared child; bind
    // it once in first-seen order without duplicating the Lean binder.
    for shared in &ctx.shared_children {
        if seen_existing.insert(shared.node_id.clone()) {
            register_binder(&shared.node_id)?;
            glue_deps.push(shared.clone());
        }
    }

    let mut seen_children = BTreeSet::new();
    for child in children {
        if pm_domain::validate_entity_id("child node_id", &child.node_id)? != child.node_id {
            return Err(DomainError::BadRequest("invalid child node_id".into()));
        }
        if child.node_id == ctx.leaf.node_id
            || seen_existing.contains(&child.node_id)
            || !seen_children.insert(child.node_id.clone())
        {
            return Err(DomainError::Conflict("duplicate or shadowed child".into()));
        }
        register_binder(&child.node_id)?;
        check_scoped_fragment(&child.statement, "child statement", false)?;
        check_child_statement_attributes(&child.statement, "child statement")?;
        let child_imports: BTreeSet<String> =
            validate_module_names(&child.imports)?.into_iter().collect();
        validate_imports_against_allowlist(&child_imports, &allowed_imports)?;
        raw_effective.extend(child_imports);
        glue_deps.push(LeafDependencyStatement {
            node_id: child.node_id.clone(),
            statement: child.statement.clone(),
            // Keep child imports empty here so `assemble_leaf_obligation`
            // derives `allowed_imports` strictly from DB state.
            imports: Vec::new(),
        });
    }

    let effective_imports: BTreeSet<String> =
        validate_module_names(&raw_effective)?.into_iter().collect();
    validate_imports_against_allowlist(&effective_imports, &allowed_imports)?;
    let effective_list: Vec<String> = effective_imports.iter().cloned().collect();

    let mut glue_ctx = ctx.leaf.clone();
    glue_ctx.deps = glue_deps;
    assemble_leaf_obligation(&glue_ctx, glue_proof, glue_helpers, Some(&effective_list))
}
