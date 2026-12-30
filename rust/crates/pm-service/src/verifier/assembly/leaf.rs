use super::*;

/// Assembles a standalone Lean 4 leaf verification file for an MCP
/// `submit_proof` / `verify_draft` request on the default (`2 MiB`) channel.
pub fn assemble_leaf_obligation(
    ctx: &LeafVerificationContext,
    proof_body: &str,
    helpers: &str,
    submitted_imports: Option<&[String]>,
) -> Result<AssembledLeanLeaf, DomainError> {
    assemble_leaf_obligation_for_channel(
        ctx,
        proof_body,
        helpers,
        submitted_imports,
        VerifierChannel::Default,
    )
}

/// Assembles a standalone Lean 4 leaf verification file parameterized by
/// [`VerifierChannel`]:
/// - [`VerifierChannel::Default`]: `2 MiB` (`MAX_MERGED_SOURCE_BYTES`) with
///   strict single-file fragment checks (100% zero regression).
/// - [`VerifierChannel::Pmev`]: `8 MiB` (`MAX_PMEV_SINGLE_FILE_BYTES`) with
///   isolated multi-file scope tolerance (`GRAYSCALE_CONTRACT v1`).
pub fn assemble_leaf_obligation_for_channel(
    ctx: &LeafVerificationContext,
    proof_body: &str,
    helpers: &str,
    submitted_imports: Option<&[String]>,
    channel: VerifierChannel,
) -> Result<AssembledLeanLeaf, DomainError> {
    match channel {
        VerifierChannel::Default => {
            check_scoped_fragment(proof_body, "proof_body", false)?;
            check_scoped_fragment(helpers, "helpers", true)?;
            if !ctx.shared_prelude.trim().is_empty() {
                check_scoped_fragment(&ctx.shared_prelude, "shared_prelude", true)?;
            }
        }
        VerifierChannel::Pmev => {
            check_pmev_single_file_fragment(proof_body, "proof_body", false)?;
            check_pmev_single_file_fragment(helpers, "helpers", true)?;
            if !ctx.shared_prelude.trim().is_empty() {
                check_pmev_single_file_fragment(&ctx.shared_prelude, "shared_prelude", true)?;
            }
        }
    }

    let (effective_imports, allowed_imports) = leaf_imports(ctx, submitted_imports)?;

    let mut source = import_header(&effective_imports);
    if !ctx.shared_prelude.trim().is_empty() {
        let clean_prelude = normalize_sublemma_hygiene(&ctx.shared_prelude);
        source.push_str("section\nnamespace ProofMesh.Shared\n");
        source.push_str(&clean_prelude);
        if !clean_prelude.ends_with('\n') {
            source.push('\n');
        }
        source.push_str("end ProofMesh.Shared\nend\n");
    }

    let normalized_stmt = normalize_statement(&ctx.statement, "node statement")?;
    let parsed_theorem =
        if normalized_stmt.starts_with("theorem ") {
            Some(parse_theorem_statement(&normalized_stmt).ok_or_else(|| {
                DomainError::BadRequest("invalid theorem statement syntax".into())
            })?)
        } else {
            None
        };

    // `pm-executor::scope::resolve` accepts `theorem goal` inside
    // `namespace ProofMesh.Node_*` and accepts any named `theorem <name>`
    // inside a bare `section ... end` (without namespace).
    let use_root_section =
        ctx.deps.is_empty() && parsed_theorem.as_ref().is_some_and(|t| t.name != "goal");

    let ns = format!("ProofMesh.Node_{}", sanitize_node_namespace(&ctx.node_id));
    if use_root_section {
        source.push_str("section\n");
    } else {
        source.push_str("section\nnamespace ");
        source.push_str(&ns);
        source.push('\n');
    }

    let mut seen_dep_ids = BTreeSet::new();
    let mut used_binders = BTreeSet::new();
    let mut dep_entries: Vec<(String, String)> = Vec::with_capacity(ctx.deps.len());
    for dep in &ctx.deps {
        if !seen_dep_ids.insert(dep.node_id.as_str()) {
            return Err(DomainError::BadRequest(
                "duplicate dependency hypothesis name".into(),
            ));
        }
        let dep_type = glue_child_proposition_type(&dep.statement)?;
        let binder = sanitize_lean_binder(&dep.node_id, &mut used_binders);
        source.push_str("example : Prop := ");
        source.push_str(&dep_type);
        source.push('\n');
        dep_entries.push((binder, dep_type));
    }

    let (theorem_name, signature, explicit_prop_type) = if use_root_section {
        let parsed = parsed_theorem.as_ref().expect("checked above");
        (
            parsed.name.to_owned(),
            normalized_stmt.clone(),
            parsed.type_expr(),
        )
    } else if ctx.deps.is_empty() {
        if let Some(parsed) = &parsed_theorem {
            // `theorem goal ...` inside `ProofMesh.Node_*`
            (
                parsed.name.to_owned(),
                normalized_stmt.clone(),
                parsed.type_expr(),
            )
        } else {
            let target = if normalized_stmt.contains('\n') || normalized_stmt.contains(":=") {
                proposition_term(&normalized_stmt)
            } else {
                normalized_stmt.clone()
            };
            (
                "goal".to_owned(),
                format!("theorem goal : {target}"),
                proposition_term(&normalized_stmt),
            )
        }
    } else {
        let mut binders = String::new();
        for (binder, dep_type) in &dep_entries {
            binders.push_str(&format!(" ({binder} : {dep_type})"));
        }
        let target_type = match &parsed_theorem {
            Some(parsed) => parsed.type_expr(),
            None if normalized_stmt.contains('\n') || normalized_stmt.contains(":=") => {
                proposition_term(&normalized_stmt)
            }
            None => normalized_stmt.clone(),
        };
        let prop_term = match &parsed_theorem {
            Some(parsed) => parsed.type_expr(),
            None => proposition_term(&normalized_stmt),
        };
        (
            "goal".to_owned(),
            format!("theorem goal{binders} : {target_type}"),
            prop_term,
        )
    };

    let has_helpers = !helpers.trim().is_empty();
    let contract_name = if use_root_section {
        "proofMeshRootFrozenContract"
    } else {
        "proofMeshFrozenType"
    };
    if has_helpers {
        if use_root_section && helper_declares_reserved_local(helpers, "goal") {
            return Err(DomainError::BadRequest(
                "helpers must not declare `goal` on a root leaf because whole-task merge reserves `theorem goal` inside the node namespace".into(),
            ));
        }
        if helper_declares_reserved_local(helpers, "pmResult") {
            return Err(DomainError::BadRequest(
                "helpers must not declare `pmResult` because whole-task merge reserves `theorem pmResult` when the root theorem is named `goal`".into(),
            ));
        }
        let mut contract_parts: Vec<String> = dep_entries.into_iter().map(|(_, ty)| ty).collect();
        contract_parts.push(explicit_prop_type);
        let contract = contract_parts.join(" → ");
        source.push_str(&frozen_contract(contract_name, &contract));
        source.push_str("section ProofMeshHelpers\n");
        let clean_helpers = normalize_sublemma_hygiene(helpers);
        source.push_str(&clean_helpers);
        if !clean_helpers.ends_with('\n') {
            source.push('\n');
        }
    }

    source.push_str(&signature);
    source.push_str(" :=\n");
    let clean_body = normalize_sublemma_hygiene(proof_body);
    source.push_str(&indent_lines(&clean_body, "  "));
    if !source.ends_with('\n') {
        source.push('\n');
    }

    if has_helpers {
        source.push_str("end ProofMeshHelpers\nexample : ");
        source.push_str(contract_name);
        source.push_str(" := @");
        source.push_str(&theorem_name);
        source.push('\n');
    }

    if use_root_section {
        source.push_str("end\n");
    } else {
        source.push_str("end ");
        source.push_str(&ns);
        source.push_str("\nend\n");
    }

    let max_source_bytes = match channel {
        VerifierChannel::Default => MAX_MERGED_SOURCE_BYTES,
        VerifierChannel::Pmev => pm_domain::MAX_PMEV_SINGLE_FILE_BYTES,
    };
    if source.len() > max_source_bytes {
        let label = match channel {
            VerifierChannel::Default => "2 MiB merge limit",
            VerifierChannel::Pmev => "8 MiB PMEV grayscale single-file limit",
        };
        return Err(DomainError::BadRequest(format!(
            "assembled Lean obligation ({} bytes) exceeds {label} ({max_source_bytes} bytes); shorten proof_body/helpers or decompose further",
            source.len()
        )));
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

fn helper_declares_reserved_local(helpers: &str, reserved: &str) -> bool {
    let Ok(visible) = mask_lean_comments_and_strings(helpers) else {
        return true;
    };
    let mut words = visible
        .split(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '.' | '\'' | '«' | '»'))
        .filter(|w| !w.is_empty())
        .peekable();
    while let Some(word) = words.next() {
        if matches!(
            word,
            "theorem"
                | "lemma"
                | "def"
                | "abbrev"
                | "structure"
                | "inductive"
                | "coinductive"
                | "class"
                | "opaque"
                | "axiom"
                | "constant"
                | "alias"
        ) {
            if let Some(&next) = words.peek() {
                let normalized: Vec<&str> = next
                    .trim_end_matches('.')
                    .split('.')
                    .map(|seg| seg.trim_matches(['«', '»']))
                    .filter(|seg| !seg.is_empty())
                    .collect();
                let stripped = match normalized.first().copied() {
                    Some("_root_") => &normalized[1..],
                    _ => &normalized[..],
                };
                if stripped == [reserved] {
                    return true;
                }
            }
        }
    }
    false
}
