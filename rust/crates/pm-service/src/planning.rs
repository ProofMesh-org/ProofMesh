//! Source consumption, planning draft generation, and replan version guards (#886 / DEC-19).
//!
//! Merged from `ProofMesh-Bench-Lean4/src/planning.rs` onto ProofMesh's canonical
//! `pm_domain::assembly`, `pm_domain::is_valid_protocol_identifier`, and
//! `pm_service::mcp::skeleton` primitives (eliminating cross-repo duplication).
//!
//! Planning drafts are always `unverified`: expansion and dependency checks
//! never authorize a formal proof, never modify source evidence levels, and
//! never write to ProofMesh databases.

use crate::mcp::skeleton::{
    check_child_statement_attributes, check_scoped_fragment, contains_placeholder_token,
    expand_skeleton, validate_module_names, visible_lean_source,
};
use pm_domain::assembly::{assemblable_set, validate_assembly_graph, AssemblyNode};
use pm_domain::{is_valid_protocol_identifier, ChildNodeSpec, DomainError};
use sha2::{Digest, Sha256};

/// Maximum delivery body bytes accepted by ProofMesh `/api/v4/projects`.
pub const MAX_DELIVERY_CONTENT_BYTES: usize = 64 * 1024;

/// Source pointer stored on a referenced Lean work item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceRef {
    pub project_id: String,
    pub delivery_id: String,
    pub version: i64,
    pub expected_content_sha256: String,
}

/// Delivery payload fetched back from `GET /api/v4/projects/{p}/deliveries/{d}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceDelivery {
    pub project_id: String,
    pub work_id: String,
    pub delivery_id: String,
    pub version: i64,
    pub review_status: String,
    pub verification_status: String,
    pub evidence_level: String,
    pub content: String,
    pub content_sha256: String,
}

/// Verified immutable snapshot of an accepted source delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedSource {
    pub project_id: String,
    pub work_id: String,
    pub delivery_id: String,
    pub version: i64,
    pub evidence_level: String,
    pub content_sha256: String,
}

/// Input parameters for generating a `decomposition` planning draft.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecompositionDraftInput {
    pub project_id: String,
    pub work_id: String,
    pub work_version: i64,
    pub lease_epoch: i64,
    pub request_id: String,
    pub prefix: String,
    pub difficulty: String,
    pub imports: Vec<String>,
    pub skeleton_source: String,
    pub source: Option<VerifiedSource>,
}

/// Input parameters for generating a `leaf_proof` candidate draft.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeafDraftInput {
    pub project_id: String,
    pub work_id: String,
    pub work_version: i64,
    pub lease_epoch: i64,
    pub request_id: String,
    pub frozen_statement: String,
    pub imports: Vec<String>,
    pub proof_body: String,
    pub source: Option<VerifiedSource>,
}

/// Deterministic delivery payload ready for `POST /api/v4/projects/{p}/work/{w}/deliveries`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryDraft {
    pub project_id: String,
    pub work_id: String,
    pub work_version: i64,
    pub lease_epoch: i64,
    pub request_id: String,
    pub kind: &'static str,
    pub evidence_level: &'static str,
    pub verification_status: &'static str,
    pub input_fingerprint: String,
    pub config_sha256: String,
    pub content: String,
    pub content_sha256: String,
    pub children: Vec<ChildNodeSpec>,
    pub glue: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayOutcome {
    IdenticalReplay,
    RequestIdConflict,
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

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

/// Verifies a fetched source delivery against the work item's pinned source reference.
///
/// Planning must stop when the source belongs to another project, has a mismatched
/// version, is not `accepted`, or fails content SHA-256 verification.
pub fn verify_source(
    delivery: &SourceDelivery,
    expected: &SourceRef,
) -> Result<VerifiedSource, DomainError> {
    if !is_valid_protocol_identifier(&expected.project_id)
        || !is_valid_protocol_identifier(&expected.delivery_id)
        || expected.version <= 0
    {
        return Err(DomainError::BadRequest("invalid source reference".into()));
    }
    if !is_valid_sha256_hex(&expected.expected_content_sha256) {
        return Err(DomainError::BadRequest(
            "source reference expected_content_sha256 must be 64 lowercase hex chars".into(),
        ));
    }
    if delivery.project_id != expected.project_id {
        return Err(DomainError::BadRequest(format!(
            "source project mismatch: expected {}, got {}",
            expected.project_id, delivery.project_id
        )));
    }
    if delivery.delivery_id != expected.delivery_id {
        return Err(DomainError::BadRequest(format!(
            "source delivery_id mismatch: expected {}, got {}",
            expected.delivery_id, delivery.delivery_id
        )));
    }
    if delivery.version != expected.version {
        return Err(DomainError::BadRequest(format!(
            "source version mismatch: expected {}, got {}",
            expected.version, delivery.version
        )));
    }
    if delivery.review_status != "accepted" {
        return Err(DomainError::BadRequest(format!(
            "source delivery must be accepted, got {}",
            delivery.review_status
        )));
    }
    if !is_valid_sha256_hex(&delivery.content_sha256) {
        return Err(DomainError::BadRequest(
            "source delivery content_sha256 is not valid 64-char hex".into(),
        ));
    }
    let computed = sha256_hex(delivery.content.as_bytes());
    if computed != delivery.content_sha256 {
        return Err(DomainError::BadRequest(format!(
            "source content digest mismatch: header {} != computed {}",
            delivery.content_sha256, computed
        )));
    }
    if computed != expected.expected_content_sha256 {
        return Err(DomainError::BadRequest(format!(
            "source digest does not match work reference: expected {}, got {}",
            expected.expected_content_sha256, computed
        )));
    }
    if !is_valid_protocol_identifier(&delivery.work_id) {
        return Err(DomainError::BadRequest(
            "source delivery work_id is invalid".into(),
        ));
    }
    if !is_valid_protocol_identifier(&delivery.verification_status) {
        return Err(DomainError::BadRequest(
            "source delivery verification_status is invalid".into(),
        ));
    }
    if !is_valid_protocol_identifier(&delivery.evidence_level) {
        return Err(DomainError::BadRequest(
            "source delivery evidence_level is invalid".into(),
        ));
    }
    Ok(VerifiedSource {
        project_id: delivery.project_id.clone(),
        work_id: delivery.work_id.clone(),
        delivery_id: delivery.delivery_id.clone(),
        version: delivery.version,
        evidence_level: delivery.evidence_level.clone(),
        content_sha256: computed,
    })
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

/// Ensures a historical merge or verification receipt from an older work version
/// cannot mutate or authorize a replanned tree.
pub fn check_receipt_work_version(
    receipt_work_version: i64,
    current_work_version: i64,
) -> Result<(), DomainError> {
    if receipt_work_version != current_work_version {
        return Err(DomainError::BadRequest(format!(
            "stale receipt work_version {receipt_work_version} != current {current_work_version}"
        )));
    }
    Ok(())
}

/// Compares a retried draft submission against the originally persisted request
/// sharing `(project_id, work_id, request_id)`.
pub fn check_draft_replay(
    original: &DeliveryDraft,
    retry: &DeliveryDraft,
) -> Result<ReplayOutcome, DomainError> {
    if original.project_id != retry.project_id
        || original.work_id != retry.work_id
        || original.request_id != retry.request_id
    {
        return Err(DomainError::BadRequest(
            "replay comparison requires matching project_id, work_id, and request_id".into(),
        ));
    }
    let same = original.work_version == retry.work_version
        && original.lease_epoch == retry.lease_epoch
        && original.kind == retry.kind
        && original.input_fingerprint == retry.input_fingerprint
        && original.config_sha256 == retry.config_sha256
        && original.evidence_level == retry.evidence_level
        && original.content == retry.content;
    if same {
        Ok(ReplayOutcome::IdenticalReplay)
    } else {
        Ok(ReplayOutcome::RequestIdConflict)
    }
}
