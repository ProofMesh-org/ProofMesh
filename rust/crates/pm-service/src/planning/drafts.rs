use super::{
    is_valid_sha256_hex, sha256_hex, DecompositionDraftInput, DeliveryDraft, LeafDraftInput,
    VerifiedSource, MAX_DELIVERY_CONTENT_BYTES,
};
use crate::mcp::skeleton::{
    check_child_statement_attributes, check_scoped_fragment, contains_placeholder_token,
    expand_skeleton, validate_module_names, visible_lean_source,
};
use pm_domain::assembly::{assemblable_set, validate_assembly_graph, AssemblyNode};
use pm_domain::{is_valid_protocol_identifier, DomainError};

fn is_valid_lean_prefix(prefix: &str) -> bool {
    let bytes = prefix.as_bytes();
    (1..=64).contains(&bytes.len())
        && (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let code = c as u32;
                out.push_str(&format!("\\u{code:04x}"));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn json_string_array(items: &[String]) -> String {
    let inner: Vec<String> = items.iter().map(|s| json_escape(s)).collect();
    format!("[{}]", inner.join(","))
}

fn validate_work_envelope(
    project_id: &str,
    work_id: &str,
    work_version: i64,
    lease_epoch: i64,
    request_id: &str,
    source: Option<&VerifiedSource>,
) -> Result<(), DomainError> {
    if !is_valid_protocol_identifier(project_id)
        || !is_valid_protocol_identifier(work_id)
        || !is_valid_protocol_identifier(request_id)
    {
        return Err(DomainError::BadRequest(
            "project_id, work_id, and request_id must be valid identifiers".into(),
        ));
    }
    if work_version <= 0 || lease_epoch <= 0 {
        return Err(DomainError::BadRequest(
            "work_version and lease_epoch must be positive".into(),
        ));
    }
    if let Some(src) = source {
        if !is_valid_protocol_identifier(&src.project_id)
            || !is_valid_protocol_identifier(&src.work_id)
            || !is_valid_protocol_identifier(&src.delivery_id)
            || !is_valid_protocol_identifier(&src.evidence_level)
            || src.version <= 0
            || !is_valid_sha256_hex(&src.content_sha256)
        {
            return Err(DomainError::BadRequest(
                "verified source contains invalid metadata or digest".into(),
            ));
        }
        if src.project_id != project_id {
            return Err(DomainError::BadRequest(
                "verified source belongs to a different project".into(),
            ));
        }
    }
    Ok(())
}

/// Expands a Lean skeleton, checks graph readiness via `assemblable_set`, and builds
/// a deterministic `decomposition` draft. Never marks the draft as verified.
pub fn build_decomposition_draft(
    input: &DecompositionDraftInput,
) -> Result<DeliveryDraft, DomainError> {
    validate_work_envelope(
        &input.project_id,
        &input.work_id,
        input.work_version,
        input.lease_epoch,
        &input.request_id,
        input.source.as_ref(),
    )?;
    if !is_valid_lean_prefix(&input.prefix) {
        return Err(DomainError::BadRequest(
            "skeleton prefix must be a valid Lean identifier".into(),
        ));
    }
    let imports = validate_module_names(&input.imports)?;
    let expanded = expand_skeleton(
        &input.skeleton_source,
        &input.difficulty,
        &imports,
        &input.prefix,
    )?;
    if contains_placeholder_token(&expanded.glue)? {
        return Err(DomainError::BadRequest(
            "decomposition glue must not contain sorry, admit, or sorryAx".into(),
        ));
    }
    check_scoped_fragment(&expanded.glue, "glue_proof", false)?;
    for child in &expanded.children {
        check_scoped_fragment(&child.statement, "child statement", false)?;
        check_child_statement_attributes(&child.statement, "child statement")?;
    }

    // Verify graph invariants: root cannot assemble while any child is OPEN,
    // and becomes assemblable once every child is VERIFIED.
    let empty_deps: Vec<String> = Vec::new();
    let mut open_nodes = vec![AssemblyNode {
        node_id: "root",
        parent_node_id: None,
        depends_on: &empty_deps,
        status: "DECOMPOSED",
        shared_children: vec![],
        has_assembly_body: true,
    }];
    let mut verified_nodes = vec![AssemblyNode {
        node_id: "root",
        parent_node_id: None,
        depends_on: &empty_deps,
        status: "DECOMPOSED",
        shared_children: vec![],
        has_assembly_body: true,
    }];
    for child in &expanded.children {
        open_nodes.push(AssemblyNode {
            node_id: &child.node_id,
            parent_node_id: Some("root"),
            depends_on: &child.depends_on,
            status: "OPEN",
            shared_children: vec![],
            has_assembly_body: true,
        });
        verified_nodes.push(AssemblyNode {
            node_id: &child.node_id,
            parent_node_id: Some("root"),
            depends_on: &child.depends_on,
            status: "VERIFIED",
            shared_children: vec![],
            has_assembly_body: true,
        });
    }
    validate_assembly_graph(&open_nodes).map_err(DomainError::BadRequest)?;
    if !assemblable_set(&open_nodes).is_empty() {
        return Err(DomainError::BadRequest(
            "decomposition graph became assemblable before children verified".into(),
        ));
    }
    validate_assembly_graph(&verified_nodes).map_err(DomainError::BadRequest)?;
    let ready_when_verified = assemblable_set(&verified_nodes);
    if ready_when_verified.len() != expanded.children.len() + 1 {
        return Err(DomainError::BadRequest(
            "decomposition graph is not assemblable (cycle or invalid dependency)".into(),
        ));
    }

    let children_json: Vec<String> = expanded
        .children
        .iter()
        .map(|c| {
            format!(
                "{{\"depends_on\":{},\"hole_name\":{},\"node_id\":{},\"statement\":{}}}",
                json_string_array(&c.depends_on),
                json_escape(c.hole_name.as_deref().unwrap_or("")),
                json_escape(&c.node_id),
                json_escape(&c.statement),
            )
        })
        .collect();
    let ready_ids: Vec<String> = ready_when_verified.into_iter().collect();
    let source_json = match &input.source {
        Some(src) => format!(
            "{{\"content_sha256\":{},\"delivery_id\":{},\"evidence_level\":{},\"version\":{}}}",
            json_escape(&src.content_sha256),
            json_escape(&src.delivery_id),
            json_escape(&src.evidence_level),
            src.version,
        ),
        None => "null".to_string(),
    };
    let content = format!(
        "{{\"assemblable_when_open\":[],\"assemblable_when_verified\":{},\"children\":[{}],\"glue\":{},\"imports\":{},\"kind\":\"decomposition\",\"source\":{},\"verification_status\":\"unverified\",\"work_version\":{}}}\n",
        json_string_array(&ready_ids),
        children_json.join(","),
        json_escape(&expanded.glue),
        json_string_array(&imports),
        source_json,
        input.work_version,
    );
    if content.len() > MAX_DELIVERY_CONTENT_BYTES {
        return Err(DomainError::BadRequest(
            "decomposition draft exceeds 64 KiB delivery content limit".into(),
        ));
    }
    let config_sha256 = sha256_hex(input.skeleton_source.as_bytes());
    let input_fingerprint = match &input.source {
        Some(src) => format!("sha256:{}", src.content_sha256),
        None => format!("sha256:{config_sha256}"),
    };
    let content_sha256 = sha256_hex(content.as_bytes());
    Ok(DeliveryDraft {
        project_id: input.project_id.clone(),
        work_id: input.work_id.clone(),
        work_version: input.work_version,
        lease_epoch: input.lease_epoch,
        request_id: input.request_id.clone(),
        kind: "decomposition",
        evidence_level: "planning_draft",
        verification_status: "unverified",
        input_fingerprint,
        config_sha256,
        content,
        content_sha256,
        children: expanded.children,
        glue: Some(expanded.glue),
    })
}

/// Builds a deterministic `leaf_proof` candidate draft. Rejects `sorry`/`admit`/
/// `sorryAx` placeholders and scope escapes, and always leaves
/// `verification_status` as `unverified`.
pub fn build_leaf_draft(input: &LeafDraftInput) -> Result<DeliveryDraft, DomainError> {
    validate_work_envelope(
        &input.project_id,
        &input.work_id,
        input.work_version,
        input.lease_epoch,
        &input.request_id,
        input.source.as_ref(),
    )?;
    let imports = validate_module_names(&input.imports)?;
    let visible_statement = visible_lean_source(&input.frozen_statement)?;
    if visible_statement.trim().is_empty() || input.proof_body.trim().is_empty() {
        return Err(DomainError::BadRequest(
            "frozen_statement and proof_body must contain Lean code outside comments".into(),
        ));
    }
    check_scoped_fragment(&input.proof_body, "proof_body", false)?;
    if contains_placeholder_token(&input.proof_body)? {
        return Err(DomainError::BadRequest(
            "leaf proof candidate must not contain sorry, admit, or sorryAx".into(),
        ));
    }
    let source_json = match &input.source {
        Some(src) => format!(
            "{{\"content_sha256\":{},\"delivery_id\":{},\"evidence_level\":{},\"version\":{}}}",
            json_escape(&src.content_sha256),
            json_escape(&src.delivery_id),
            json_escape(&src.evidence_level),
            src.version,
        ),
        None => "null".to_string(),
    };
    let content = format!(
        "{{\"frozen_statement\":{},\"imports\":{},\"kind\":\"leaf_proof\",\"proof_body\":{},\"source\":{},\"verification_status\":\"unverified\",\"work_version\":{}}}\n",
        json_escape(&input.frozen_statement),
        json_string_array(&imports),
        json_escape(&input.proof_body),
        source_json,
        input.work_version,
    );
    if content.len() > MAX_DELIVERY_CONTENT_BYTES {
        return Err(DomainError::BadRequest(
            "leaf proof draft exceeds 64 KiB delivery content limit".into(),
        ));
    }
    let config_seed = format!(
        "{}\n---\n{}",
        input.frozen_statement,
        json_string_array(&imports)
    );
    let config_sha256 = sha256_hex(config_seed.as_bytes());
    let input_fingerprint = match &input.source {
        Some(src) => format!("sha256:{}", src.content_sha256),
        None => format!("sha256:{config_sha256}"),
    };
    let content_sha256 = sha256_hex(content.as_bytes());
    Ok(DeliveryDraft {
        project_id: input.project_id.clone(),
        work_id: input.work_id.clone(),
        work_version: input.work_version,
        lease_epoch: input.lease_epoch,
        request_id: input.request_id.clone(),
        kind: "leaf_proof",
        evidence_level: "candidate_proof",
        verification_status: "unverified",
        input_fingerprint,
        config_sha256,
        content,
        content_sha256,
        children: Vec::new(),
        glue: None,
    })
}
