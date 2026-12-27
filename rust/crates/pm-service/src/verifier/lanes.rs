//! Canonical Lean verifier lane registry (`C-040`, `C-032`) and data-only
//! delivery assembly shared by project-scoped dispatch, telemetry capacity
//! projections, deployment profiles, and read-only shadow runs.
//! Additional evidence never grants proof acceptance or selects an executable.

pub mod runner;
pub use runner::assemble_delivery_runner;

use super::{
    assembly::{assemble_frozen_leaf, assemble_v4_glue_delivery, assemble_v4_lean_delivery},
    VerifierLeanPayload, VerifierRequestEnvelope,
};
use pm_domain::DomainError;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

/// Single canonical definition of a Lean verifier lane matching
/// `contracts/verifier-lanes-v1.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LaneSpec {
    pub lane: &'static str,
    pub capability: &'static str,
    pub delivery_kind: Option<&'static str>,
    pub build_tier: Option<&'static str>,
    pub capacity_lane: &'static str,
    pub deployable_specialized: bool,
    pub is_l1_family: bool,
    pub is_draft: bool,
}

/// Authoritative 8-lane Lean verifier registry (asserted 1-to-1 against
/// `contracts/verifier-lanes-v1.json` in unit tests).
pub const LEAN_LANES: &[LaneSpec] = &[
    LaneSpec {
        lane: "L1",
        capability: "lean4:l1",
        delivery_kind: Some("leaf_proof"),
        build_tier: None,
        capacity_lane: "L1",
        deployable_specialized: false,
        is_l1_family: true,
        is_draft: false,
    },
    LaneSpec {
        lane: "L1_GLUE",
        capability: "lean4:l1-glue",
        delivery_kind: Some("decomposition"),
        build_tier: None,
        capacity_lane: "L1",
        deployable_specialized: false,
        is_l1_family: true,
        is_draft: false,
    },
    LaneSpec {
        lane: "L1_MATHLIB",
        capability: "lean4:l1-draft",
        delivery_kind: None,
        build_tier: None,
        capacity_lane: "L1_MATHLIB",
        deployable_specialized: false,
        is_l1_family: true,
        is_draft: true,
    },
    LaneSpec {
        lane: "AXIOMS",
        capability: "lean4:axioms",
        delivery_kind: Some("audit"),
        build_tier: None,
        capacity_lane: "AXIOMS",
        deployable_specialized: true,
        is_l1_family: false,
        is_draft: false,
    },
    LaneSpec {
        lane: "L2",
        capability: "lean4:l2",
        delivery_kind: Some("preflight"),
        build_tier: None,
        capacity_lane: "L2",
        deployable_specialized: true,
        is_l1_family: false,
        is_draft: false,
    },
    LaneSpec {
        lane: "BUILD_L1",
        capability: "lean4:module-build",
        delivery_kind: Some("module_build"),
        build_tier: Some("build-l1"),
        capacity_lane: "BUILD_L1",
        deployable_specialized: true,
        is_l1_family: false,
        is_draft: false,
    },
    LaneSpec {
        lane: "BUILD_L2",
        capability: "lean4:module-build",
        delivery_kind: Some("module_build"),
        build_tier: Some("build-l2"),
        capacity_lane: "BUILD_L2",
        deployable_specialized: true,
        is_l1_family: false,
        is_draft: false,
    },
    LaneSpec {
        lane: "CERTIFICATE",
        capability: "lean4:certificate",
        delivery_kind: Some("certificate"),
        build_tier: None,
        capacity_lane: "CERTIFICATE",
        deployable_specialized: true,
        is_l1_family: false,
        is_draft: false,
    },
];

/// Seven telemetry capacity buckets exposed by `GET /api/verifiers`.
pub const CAPACITY_LANES: [&str; 7] = [
    "L1",
    "L2",
    "AXIOMS",
    "L1_MATHLIB",
    "BUILD_L1",
    "BUILD_L2",
    "CERTIFICATE",
];

/// Look up a non-draft Lean delivery lane by canonical lane name
/// (`L1`, `L1_GLUE`, `AXIOMS`, `L2`, `BUILD_L1`, `BUILD_L2`, `CERTIFICATE`).
pub fn lean_delivery_lane(name: &str) -> Option<&'static LaneSpec> {
    LEAN_LANES
        .iter()
        .find(|spec| spec.lane == name && !spec.is_draft)
}

/// The five deployable specialized Lean queues (`AXIOMS`, `L2`, `BUILD_L1`,
/// `BUILD_L2`, `CERTIFICATE`), preserving the 5-queue keyfile contract in
/// `verifier_deploy`.
pub fn deployable_specialized_lanes() -> impl Iterator<Item = &'static LaneSpec> {
    LEAN_LANES.iter().filter(|spec| spec.deployable_specialized)
}

/// True iff `cap` is a registered specialized Lean capability
/// (`lean4:axioms`, `lean4:l2`, `lean4:module-build`, `lean4:certificate`)
/// that requires project-scoped configuration (distinct from L1 family and
/// from non-`lean4:*` runner lanes).
pub fn is_specialized_lean(cap: &str) -> bool {
    LEAN_LANES
        .iter()
        .any(|spec| spec.deployable_specialized && spec.capability == cap)
}

/// Backwards-compatible alias for [`is_specialized_lean`].
pub fn specialized(cap: &str) -> bool {
    is_specialized_lean(cap)
}

/// Map a capability string to its telemetry capacity lane when unambiguous.
/// Returns `None` for `lean4:module-build` (which spans `BUILD_L1` and
/// `BUILD_L2` and requires `effective_kinds`) and for unknown capabilities.
pub fn capacity_lane_for_capability(cap: &str) -> Option<&'static str> {
    let mut found: Option<&'static str> = None;
    for spec in LEAN_LANES.iter().filter(|spec| spec.capability == cap) {
        match found {
            None => found = Some(spec.capacity_lane),
            Some(prev) if prev == spec.capacity_lane => {}
            Some(_) => return None,
        }
    }
    found
}

pub fn build_tier(environment: &str) -> Option<&'static str> {
    match environment.rsplit_once(':') {
        Some((base, "build-l1")) if !base.is_empty() => Some("BUILD_L1"),
        Some((base, "build-l2")) if !base.is_empty() => Some("BUILD_L2"),
        _ => None,
    }
}

pub fn valid_module_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 256
        && name.split('.').all(|s| {
            let mut chars = s.bytes();
            chars.next().is_some_and(|c| c.is_ascii_alphabetic())
                && chars.all(|c| c.is_ascii_alphanumeric() || c == b'_')
        })
}

pub fn is_preflight_target(name: &str) -> bool {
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
    request: VerifierRequestEnvelope,
    kind: &str,
    spec: &Value,
    content: &str,
) -> Result<Option<VerifierLeanPayload>, DomainError> {
    assemble_delivery_lean_observed(request, kind, spec, content, |_| {})
}

// Only notify the dispatcher for a ready payload assembled from a validated
// import set. Module builds carry opaque source, not an empty import set.
pub(super) fn assemble_delivery_lean_observed(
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn request(cap: &str, env: &str, content: &str) -> VerifierRequestEnvelope {
        VerifierRequestEnvelope {
            schema_version: 1,
            request_id: "sample".into(),
            project_id: "alpha".into(),
            bench_id: crate::verifier::LEAN4_BENCH_ID.into(),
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
    fn lean_lanes_registry_matches_contracts_verifier_lanes_v1_json() {
        let contract: Value = serde_json::from_str(include_str!(
            "../../../../../contracts/verifier-lanes-v1.json"
        ))
        .expect("valid verifier-lanes-v1.json");
        assert_eq!(contract["schema_version"], 1);
        let json_lanes = contract["lean_lanes"].as_array().expect("lean_lanes array");
        assert_eq!(json_lanes.len(), LEAN_LANES.len());
        for (entry, spec) in json_lanes.iter().zip(LEAN_LANES.iter()) {
            assert_eq!(entry["lane"].as_str(), Some(spec.lane));
            assert_eq!(entry["capability"].as_str(), Some(spec.capability));
            assert_eq!(entry["delivery_kind"].as_str(), spec.delivery_kind);
            assert_eq!(entry["build_tier"].as_str(), spec.build_tier);
            assert_eq!(entry["capacity_lane"].as_str(), Some(spec.capacity_lane));
            assert_eq!(
                entry["deployable_specialized"].as_bool(),
                Some(spec.deployable_specialized)
            );
            assert_eq!(entry["is_l1_family"].as_bool(), Some(spec.is_l1_family));
            assert_eq!(entry["is_draft"].as_bool(), Some(spec.is_draft));
        }
        let json_capacity: Vec<&str> = contract["capacity_lanes"]
            .as_array()
            .expect("capacity_lanes")
            .iter()
            .map(|v| v.as_str().expect("string lane"))
            .collect();
        assert_eq!(json_capacity, CAPACITY_LANES);
        let deployable: Vec<&str> = deployable_specialized_lanes().map(|l| l.lane).collect();
        assert_eq!(
            deployable,
            ["AXIOMS", "L2", "BUILD_L1", "BUILD_L2", "CERTIFICATE"]
        );
        assert!(!valid_module_name(""));
        assert!(valid_module_name("Conjectures.Demo.Test"));
    }

    #[test]
    fn l1_glue_delivery_assembles_decomposition_and_binds_digest() {
        let spec = json!({
            "frozen_statement": "theorem goal_parent : True",
            "imports": ["Init"],
            "allowed_imports": ["Init"]
        });
        let content = json!({
            "children": [{"node_id": "step_a", "statement": "True"}],
            "glue_proof": "by exact step_a"
        })
        .to_string();
        let req = request("lean4:l1-glue", "lean436:l1-glue", &content);
        let payload = assemble_delivery_lean(req.clone(), "decomposition", &spec, &content)
            .unwrap()
            .expect("assembled glue payload");
        assert!(payload.target_module.is_none());
        assert_eq!(
            payload.request.content_sha256,
            hex::encode(Sha256::digest(payload.source.as_bytes()))
        );
        assert_ne!(payload.request.content_sha256, req.content_sha256);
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
