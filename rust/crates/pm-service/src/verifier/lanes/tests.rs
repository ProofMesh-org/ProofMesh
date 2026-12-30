use super::*;
use crate::verifier::VerifierRequestEnvelope;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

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
        "../../../../../../contracts/verifier-lanes-v1.json"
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
    let assemble =
        |kind: &str, spec: &Value| assemble_delivery_lean(req.clone(), kind, spec, source).unwrap();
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
