//! #725 Slice 3 integration regressions: Schema v2 catalog filtering,
//! only_importable isolation, and the anti-hollow-reduction promotion gate.

use pm_service::mcp::promotion_gate::{
    check_route_barriers_default, evaluate_promotion_candidate, validate_promotion_candidate,
    MissingInputSpec, PromotionCandidate, ReachabilityTier, RouteBarrierQuery,
};
use pm_service::mcp::signatures::SignatureIndex;
use pm_service::mcp::toolkit::{ToolkitCatalog, ToolkitSearchFilters};
use serde_json::{json, Value};
use std::collections::BTreeSet;

fn v2_catalog() -> Value {
    json!({
        "schema_version": 2,
        "revision": "a".repeat(40),
        "source_repo": "https://github.com/ProofMesh-org/ProofMesh",
        "lean_toolchain": "leanprover/lean4:v4.36.0",
        "mathlib_rev": null,
        "entries": [
            {
                "kind": "research",
                "id": "parity-reflect-1",
                "title": "Reflected parity diagnostic",
                "summary": "Fixed-shift finite diagnostic for reflected Mobius parity.",
                "status": "numerical",
                "target_task": "BlueLinnik",
                "target_node": "short2_simultaneous_peaks",
                "deduction": "No implication to the peak bound",
                "required_saving": "1.9 N D^2",
                "missing_inputs": ["uniform analytic estimate"],
                "report_sha256": "b".repeat(64),
                "source_sha256": "d".repeat(64),
                "config_sha256": "c".repeat(64),
                "family_id": "parity725-family-a",
                "parity_class": "breaks_reflected_hN",
                "shift_regime": "fixed_h",
                "representation_kind": "dirichlet_conv",
                "exponent_region": "theta < 1/2",
                "probe_type": "reflection_mobius",
                "rough_control_verdict": "negative_finding"
            },
            {
                "kind": "research",
                "id": "parity-reflect-2",
                "title": "Reflected all-even parity diagnostic",
                "summary": "All-even reflected diagnostic.",
                "status": "numerical",
                "target_task": "BlueLinnik",
                "target_node": "peak_mid_remote",
                "deduction": "No implication",
                "required_saving": "0.9 N D^2",
                "missing_inputs": [],
                "report_sha256": "1".repeat(64),
                "source_sha256": "e".repeat(64),
                "config_sha256": "f".repeat(64),
                "family_id": "parity725-family-b",
                "parity_class": "harman_type_ii",
                "shift_regime": "reflected_all_even_N",
                "representation_kind": "fourier",
                "probe_type": "bilinear_type2",
                "rough_control_verdict": "negative_finding"
            },
            {
                "kind": "research",
                "id": "parity-compact-v2",
                "title": "Compact parity record",
                "summary": "x".repeat(4000),
                "status": "numerical",
                "target_task": "BlueLinnik",
                "target_node": "short2_simultaneous_peaks",
                "deduction": "None",
                "required_saving": "Bound",
                "missing_inputs": (0..12).map(|i| format!("input-{i}-{}", "y".repeat(800))).collect::<Vec<_>>(),
                "report_sha256": "9".repeat(64),
                "source_sha256": "8".repeat(64),
                "config_sha256": "7".repeat(64),
                "family_id": "parity725-family-c",
                "parity_class": "breaks_reflected_hN",
                "shift_regime": "fixed_h",
                "representation_kind": "divisor_slice",
                "probe_type": "short_interval_entropy",
                "rough_control_verdict": "negative_finding"
            },
            {
                "kind": "literature",
                "id": "paper-caveat",
                "title": "Caveated paper",
                "summary": "A caveated literature reference.",
                "track": "exponent",
                "year": 2026,
                "audit_status": "VERIFIED_WITH_CAVEATS",
                "provenance_tier": "HIGH_RISK_PREPRINT_OR_AI",
                "unrefereed": true,
                "key_results": ["some result"],
                "digest_path": "docs/paper.md"
            },
            {
                "kind": "kit",
                "id": "parity-kit",
                "stage": "verified",
                "summary": "Importable parity kit.",
                "import": "Mathlib",
                "symbols": ["parityLemma"],
                "family_id": "parity725-family-kit",
                "parity_class": "harman_type_ii",
                "shift_regime": "fixed_h",
                "representation_kind": "spectral_trace"
            }
        ]
    })
}

fn search(
    catalog: &ToolkitCatalog,
    query: &str,
    only_importable: bool,
    filters: &ToolkitSearchFilters,
) -> Value {
    catalog
        .search_with_filters(
            query,
            None,
            None,
            &SignatureIndex::default(),
            None,
            None,
            None,
            only_importable,
            20,
            0,
            filters,
        )
        .expect("valid catalog search")
}

#[test]
fn schema_v2_catalog_is_accepted_and_filters_are_exact_item_matches() {
    let catalog = ToolkitCatalog::from_json_str(&v2_catalog().to_string()).expect("v2 catalog");
    let result = search(&catalog, "parity", false, &ToolkitSearchFilters::default());
    assert_eq!(result["schema_version"], json!(2));
    assert!(!result["entries"].as_array().unwrap().is_empty());

    let filters = ToolkitSearchFilters {
        family_id: Some("parity725-family-a".into()),
        ..Default::default()
    };
    let result = search(&catalog, "parity", false, &filters);
    let entries = result["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["id"], json!("parity-reflect-1"));
    assert_eq!(entries[0]["family_id"], json!("parity725-family-a"));
    assert_eq!(entries[0]["parity_class"], json!("breaks_reflected_hN"));
    assert_eq!(entries[0]["shift_regime"], json!("fixed_h"));
    assert_eq!(entries[0]["representation_kind"], json!("dirichlet_conv"));
    assert_eq!(entries[0]["source_sha256"], json!("d".repeat(64)));
    assert_eq!(entries[0]["config_sha256"], json!("c".repeat(64)));
    assert_eq!(entries[0]["report_sha256"], json!("b".repeat(64)));

    // Substring/partial parity class must not match: exact item match only.
    let filters = ToolkitSearchFilters {
        parity_class: Some("breaks_reflected".into()),
        ..Default::default()
    };
    assert!(catalog
        .search_with_filters(
            "parity",
            None,
            None,
            &SignatureIndex::default(),
            None,
            None,
            None,
            false,
            20,
            0,
            &filters,
        )
        .is_err());

    let filters = ToolkitSearchFilters {
        shift_regime: Some("fixed_h".into()),
        representation_kind: Some("dirichlet_conv".into()),
        ..Default::default()
    };
    let result = search(&catalog, "parity", false, &filters);
    let entries = result["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["id"], json!("parity-reflect-1"));
}

#[test]
fn only_importable_excludes_research_reference_and_literature_caveated() {
    let catalog = ToolkitCatalog::from_json_str(&v2_catalog().to_string()).expect("v2 catalog");
    let result = search(
        &catalog,
        "reflected",
        true,
        &ToolkitSearchFilters::default(),
    );
    let entries = result["entries"].as_array().unwrap();
    assert!(
        entries.is_empty(),
        "research/literature must not pass only_importable"
    );
    for entry in entries {
        assert_ne!(entry["reuse_mode"], json!("research_reference"));
        assert_ne!(entry["reuse_mode"], json!("literature_caveated"));
    }
    // Query matching the kit reaches it only if it actually has an import and
    // (when task-scoped) an observed verifier_ready.
    let result = search(
        &catalog,
        "parity-kit",
        true,
        &ToolkitSearchFilters::default(),
    );
    assert_eq!(result["entries"][0]["id"], json!("parity-kit"));
    assert_eq!(
        result["entries"][0]["reuse_mode"],
        json!("reference_or_request_import")
    );
}

#[test]
fn uniformity_warning_appears_when_target_requires_reflected_all_even_n_but_hits_are_fixed_h() {
    let catalog = ToolkitCatalog::from_json_str(&v2_catalog().to_string()).expect("v2 catalog");
    let filters = ToolkitSearchFilters {
        family_id: Some("parity725-family-a".into()),
        target_shift_regime: Some("reflected_all_even_N".into()),
        ..Default::default()
    };
    let result = search(&catalog, "parity", false, &filters);
    assert!(result["uniformity_warning"].as_str().is_some());

    let filters = ToolkitSearchFilters {
        family_id: Some("parity725-family-b".into()),
        target_shift_regime: Some("reflected_all_even_N".into()),
        ..Default::default()
    };
    let result = search(&catalog, "parity", false, &filters);
    assert!(result["uniformity_warning"].is_null());
    assert_eq!(
        result["entries"][0]["shift_regime"],
        json!("reflected_all_even_N")
    );
}

#[test]
fn compacted_response_preserves_v2_family_parity_shift_and_three_digests() {
    let catalog = ToolkitCatalog::from_json_str(&v2_catalog().to_string()).expect("v2 catalog");
    let filters = ToolkitSearchFilters {
        family_id: Some("parity725-family-c".into()),
        ..Default::default()
    };
    let result = search(&catalog, "compact", false, &filters);
    let entry = &result["entries"][0];
    assert_eq!(entry["compacted"], json!(true));
    assert_eq!(entry["family_id"], json!("parity725-family-c"));
    assert_eq!(entry["parity_class"], json!("breaks_reflected_hN"));
    assert_eq!(entry["shift_regime"], json!("fixed_h"));
    assert_eq!(entry["representation_kind"], json!("divisor_slice"));
    assert_eq!(entry["source_sha256"], json!("8".repeat(64)));
    assert_eq!(entry["config_sha256"], json!("7".repeat(64)));
    assert_eq!(entry["report_sha256"], json!("9".repeat(64)));
}

fn valid_candidate() -> PromotionCandidate {
    PromotionCandidate {
        candidate_id: "parity-candidate-1".to_string(),
        family_id: "parity725-family-a".to_string(),
        parity_class: "harman_type_ii".to_string(),
        shift_regime: Some("reflected_all_even_N".to_string()),
        representation_kind: Some("dirichlet_conv".to_string()),
        source_sha256: Some("1".repeat(64)),
        config_sha256: Some("2".repeat(64)),
        report_sha256: Some("3".repeat(64)),
        lean_reduction_skeleton: Some("theorem reduction : True := trivial".to_string()),
        route_description: Some(
            "finite combinatorial parallelogram identity for a rectangular grid".to_string(),
        ),
        missing_inputs: vec![MissingInputSpec {
            text: "Classical Finset cardinality lemma".to_string(),
            tier: ReachabilityTier::R0ClassicalEstablished,
            isolated: false,
        }],
    }
}

#[test]
fn hollow_reduction_with_valid_skeleton_but_unisolated_r2_is_rejected() {
    let mut candidate = valid_candidate();
    candidate.missing_inputs = vec![MissingInputSpec {
        text: "Uniform reflected estimate for fixed shifts and all sufficiently large even N"
            .to_string(),
        tier: ReachabilityTier::R2OpenOrUnprovedConjecture,
        isolated: false,
    }];
    let decision = evaluate_promotion_candidate(
        &candidate,
        &BTreeSet::new(),
        pm_service::mcp::promotion_gate::default_failure_ledger(),
    );
    assert!(!decision.allowed);
    assert!(decision
        .blocked_reasons
        .contains(&"unisolated_r2_missing_input".to_string()));
    let result = validate_promotion_candidate(
        &candidate,
        &BTreeSet::new(),
        pm_service::mcp::promotion_gate::default_failure_ledger(),
    );
    assert!(result.is_err());
}

#[test]
fn promotion_gate_and_barrier_radar_are_deterministic() {
    let ledger = pm_service::mcp::promotion_gate::default_failure_ledger();
    let candidate = valid_candidate();
    let decision = validate_promotion_candidate(&candidate, &BTreeSet::new(), ledger)
        .expect("clean R0 candidate passes");
    assert_eq!(decision.tier, ReachabilityTier::R0ClassicalEstablished);
    assert!(decision.allowed);
    assert!(decision.barrier_hits.is_empty());
    assert_eq!(
        validate_promotion_candidate(&candidate, &BTreeSet::new(), ledger)
            .unwrap()
            .to_json(),
        decision.to_json()
    );

    let mut query = RouteBarrierQuery::new("reflected Mobius Liouville parity");
    query.parity_class = Some("breaks_reflected_hN".into());
    query.shift_regime = Some("reflected_all_even_N".into());
    let radar = check_route_barriers_default(&query);
    assert!(radar.red_flag);
    assert!(radar.barrier_hits.iter().any(|hit| hit.id == "F-SN-010"));
    assert!(radar
        .barrier_hits
        .iter()
        .all(|hit| hit.blocking && hit.flagged_red && hit.severity == "red_blocking"));
}
