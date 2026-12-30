use super::{build_tier, is_preflight_target, is_specialized_lean, valid_module_name};
use crate::verifier::{
    assembly::{assemble_frozen_leaf, assemble_v4_glue_delivery, assemble_v4_lean_delivery},
    VerifierLeanPayload, VerifierRequestEnvelope,
};
use pm_domain::DomainError;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

/// Input digest is the immutable delivery digest. The signed request instead
/// binds the exact source checked by Lean. For builds these bytes must match
/// both the work spec's digest and the worker's pre-installed, admitted file.
pub fn assemble_delivery_lean(
    request: VerifierRequestEnvelope,
    kind: &str,
    spec: &Value,
    content: &str,
) -> Result<Option<VerifierLeanPayload>, DomainError> {
    assemble_delivery_lean_observed(request, kind, spec, content, |_| {})
}

// Only notify the dispatcher for a ready payload assembled from a validated
// import set. Module builds carry opaque source, not an empty import set.
pub(in crate::verifier) fn assemble_delivery_lean_observed(
    mut request: VerifierRequestEnvelope,
    kind: &str,
    spec: &Value,
    content: &str,
    observe: impl FnOnce(&BTreeSet<String>),
) -> Result<Option<VerifierLeanPayload>, DomainError> {
    if request.content_sha256 != hex::encode(Sha256::digest(content.as_bytes())) {
        return Err(DomainError::Conflict(
            "delivery content digest mismatch".into(),
        ));
    }
    if request.capability == "lean4:module-build" {
        let Some(tier) = build_tier(&request.environment_id) else {
            return Err(DomainError::BadRequest(
                "missing build tier in environment".into(),
            ));
        };
        let Some(target) = spec["target_module"]
            .as_str()
            .filter(|s| valid_module_name(s))
        else {
            return Ok(None);
        };
        if kind != "module_build"
            || content.is_empty()
            || spec["build_tier"] != tier
            || spec["module_source_sha256"] != request.content_sha256
        {
            return Ok(None);
        }
        return Ok(Some(VerifierLeanPayload {
            request,
            source: content.into(),
            signatures: Vec::new(),
            allowed_imports: BTreeSet::new(),
            target_module: Some(target.into()),
            allow_sorry: false,
            submitter_member_id: None,
        }));
    }
    if request.capability == "lean4:l1-glue" {
        let Some(leaf) = assemble_v4_glue_delivery(&request.work_id, kind, spec, content)? else {
            return Ok(None);
        };
        observe(&leaf.effective_imports);
        request.content_sha256 = leaf.content_sha256;
        return Ok(Some(VerifierLeanPayload {
            request,
            source: leaf.source,
            signatures: vec![leaf.signature],
            allowed_imports: leaf.allowed_imports,
            target_module: None,
            allow_sorry: false,
            submitter_member_id: None,
        }));
    }
    let assembled = if is_specialized_lean(&request.capability) {
        assemble_frozen_leaf(&request.work_id, spec, content)?
    } else {
        assemble_v4_lean_delivery(&request.work_id, kind, spec, content)?
    };
    let Some(leaf) = assembled else {
        return Ok(None);
    };
    let target_module = match request.capability.as_str() {
        "lean4:l1" => None,
        "lean4:axioms" | "lean4:l2" | "lean4:certificate" => {
            let Some(name) = leaf
                .signature
                .strip_prefix("theorem ")
                .and_then(|s| s.split_whitespace().next())
                .filter(|s| valid_module_name(s))
            else {
                return Ok(None);
            };
            if spec.get("target_module").is_some_and(|t| t != name)
                || (request.capability != "lean4:axioms" && !is_preflight_target(name))
                || (request.capability == "lean4:certificate"
                    && !leaf.signature.starts_with(&format!("theorem {name} : ")))
            {
                return Ok(None);
            }
            Some(name.to_owned())
        }
        _ => return Ok(None),
    };
    observe(&leaf.effective_imports);
    request.content_sha256 = leaf.content_sha256;
    Ok(Some(VerifierLeanPayload {
        request,
        source: leaf.source,
        signatures: vec![leaf.signature],
        allowed_imports: leaf.allowed_imports,
        target_module,
        allow_sorry: false,
        submitter_member_id: None,
    }))
}
