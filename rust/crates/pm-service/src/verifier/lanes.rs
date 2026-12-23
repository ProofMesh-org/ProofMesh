//! Data-only assembly shared by project-scoped dispatch and read-only shadow runs.
//! Additional evidence never grants proof acceptance or selects an executable.
use super::{
    assembly::{assemble_frozen_leaf, assemble_v4_lean_delivery},
    VerifierLeanPayload, VerifierRequestEnvelope,
};
use pm_domain::DomainError;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

pub const DELIVERY_LANES: [(&str, &str); 6] = [
    ("L1", "lean4:l1"),
    ("AXIOMS", "lean4:axioms"),
    ("L2", "lean4:l2"),
    ("BUILD_L1", "lean4:module-build"),
    ("BUILD_L2", "lean4:module-build"),
    ("CERTIFICATE", "lean4:certificate"),
];

pub fn specialized(cap: &str) -> bool {
    cap != "lean4:l1" && DELIVERY_LANES.iter().any(|(_, c)| *c == cap)
}

pub fn build_tier(environment: &str) -> Option<&'static str> {
    match environment.rsplit_once(':') {
        Some((base, "build-l1")) if !base.is_empty() => Some("BUILD_L1"),
        Some((base, "build-l2")) if !base.is_empty() => Some("BUILD_L2"),
        _ => None,
    }
}

fn valid_module(name: &str) -> bool {
    name.len() <= 256
        && name.split('.').all(|s| {
            let mut chars = s.bytes();
            chars.next().is_some_and(|c| c.is_ascii_alphabetic())
                && chars.all(|c| c.is_ascii_alphanumeric() || c == b'_')
        })
}

fn preflight_target(name: &str) -> bool {
    let mut parts = name.split('.');
    parts.next() == Some("Conjectures")
        && (0..2).all(|_| {
            parts.next().is_some_and(|p| {
                p.starts_with(|c: char| c.is_ascii_uppercase())
                    && p.bytes().all(|c| c.is_ascii_alphanumeric())
            })
        })
        && parts.next().is_none()
}

/// Input digest is the immutable delivery digest. The signed request instead
/// binds the exact source checked by Lean. For builds these bytes must match
/// both the work spec's digest and the worker's pre-installed, admitted file.
pub fn assemble_delivery_lean(
    mut request: VerifierRequestEnvelope,
    kind: &str,
    spec: &Value,
    content: &str,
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
        let Some(target) = spec["target_module"].as_str().filter(|s| valid_module(s)) else {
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
    let assembled = if specialized(&request.capability) {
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
                .filter(|s| valid_module(s))
            else {
                return Ok(None);
            };
            if spec.get("target_module").is_some_and(|t| t != name)
                || (request.capability != "lean4:axioms" && !preflight_target(name))
                || (request.capability == "lean4:certificate"
                    && !leaf.signature.starts_with(&format!("theorem {name} : ")))
            {
                return Ok(None);
            }
            Some(name.to_owned())
        }
        _ => return Ok(None),
    };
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn request(cap: &str, env: &str, content: &str) -> VerifierRequestEnvelope {
        VerifierRequestEnvelope {
            schema_version: 1,
            request_id: "sample".into(),
            project_id: "alpha".into(),
            bench_id: "lean4-proof".into(),
            manifest_version: "1".into(),
            work_id: "work".into(),
            work_version: 1,
            delivery_id: "delivery".into(),
            capability: cap.into(),
            environment_id: env.into(),
            content_sha256: hex::encode(Sha256::digest(content.as_bytes())),
        }
    }

    #[test]
    fn specialized_proofs_bind_the_frozen_target_and_assembled_digest() {
        let name = "Conjectures.Demo.Test";
        let statement = format!("theorem {name} : True");
        let spec = json!({"frozen_statement":statement, "imports":["Init"]});
        let content =
            json!({"proof_body":"by trivial","target_module":"forged","allowed_imports":["Fake"]})
                .to_string();
        for cap in ["lean4:axioms", "lean4:l2", "lean4:certificate"] {
            let req = request(cap, "lean436", &content);
            let assemble =
                |spec: &Value| assemble_delivery_lean(req.clone(), "evidence", spec, &content);
            let payload = assemble(&spec).unwrap().unwrap();
            assert_eq!(payload.target_module.as_deref(), Some(name));
            assert_eq!(payload.signatures, [statement.as_str()]);
            assert!(!payload.allowed_imports.contains("Fake"));
            assert_eq!(
                payload.request.content_sha256,
                hex::encode(Sha256::digest(payload.source.as_bytes()))
            );
            assert_ne!(req.content_sha256, payload.request.content_sha256);
            let mut other = spec.clone();
            other["target_module"] = json!("Conjectures.Demo.Other");
            assert!(assemble(&other).unwrap().is_none());
            assert!(assemble(&json!({})).unwrap().is_none());
            assert!(assemble_delivery_lean(req, "evidence", &spec, "{}").is_err());
        }
        for cap in ["lean4:l1", "lean4:l1-glue", "lean4:unknown"] {
            assert!(assemble_delivery_lean(
                request(cap, "lean436", &content),
                "evidence",
                &spec,
                &content
            )
            .unwrap()
            .is_none());
        }
    }

    #[test]
    fn builds_require_a_bound_tier_kind_module_and_digest() {
        let source = "theorem test : True := by trivial\n";
        let req = request("lean4:module-build", "lean436:build-l1", source);
        let spec = json!({"build_tier":"BUILD_L1","target_module":"Example","module_source_sha256":req.content_sha256});
        let assemble = |kind: &str, spec: &Value| {
            assemble_delivery_lean(req.clone(), kind, spec, source).unwrap()
        };
        let payload = assemble("module_build", &spec).unwrap();
        assert!(payload.signatures.is_empty());
        assert_eq!(payload.request, req);
        assert!(assemble("leaf_proof", &spec).is_none());
        for (key, val) in [
            ("build_tier", "BUILD_L2"),
            ("target_module", "../Example"),
            ("module_source_sha256", "fake"),
        ] {
            let mut bad = spec.clone();
            bad[key] = json!(val);
            assert!(assemble("module_build", &bad).is_none());
        }
    }
}
