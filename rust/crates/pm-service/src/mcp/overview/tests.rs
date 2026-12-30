use super::*;
use pm_domain::{OverviewProposalRecord, TaskRecord};

fn build_task_overview_payload(
    bundle: &TaskOverviewBundle,
    evidence: &dyn ImportEvidence,
    observed_verifier_ready: bool,
    verification_job_access: &BTreeMap<String, bool>,
    now: f64,
) -> Value {
    build_task_overview_payload_with_options(
        bundle,
        evidence,
        observed_verifier_ready,
        verification_job_access,
        now,
        &OverviewOptions::default(),
    )
}

fn sample_bundle(backend: &str) -> TaskOverviewBundle {
    TaskOverviewBundle {
        task: TaskRecord {
            task_id: "T-mock".into(),
            module_name: "Demo.Mod".into(),
            status: "ACTIVE".into(),
            backend: backend.into(),
            dispatch_enabled: true,
            ..Default::default()
        },
        pending_proposals: vec![OverviewProposalRecord {
            proposal_id: "rp-1".into(),
            task_id: "T-mock".into(),
            target_node_id: "n-1".into(),
            status: "PENDING".into(),
            child_specs: "[]".into(),
            ..Default::default()
        }],
        ..Default::default()
    }
}

fn node(id: &str, parent: Option<&str>, status: &str, bytes: i64) -> OverviewNodeRecord {
    OverviewNodeRecord {
        node_id: id.into(),
        parent_node_id: parent.map(String::from),
        status: status.into(),
        statement: "True".into(),
        has_assembly_body: matches!(status, "VERIFIED" | "DECOMPOSED"),
        assembly_fragment_bytes: bytes,
        ..Default::default()
    }
}

fn overview(bundle: &TaskOverviewBundle) -> Value {
    build_task_overview_payload(bundle, &BaseImportsOnly, true, &BTreeMap::new(), 100.0)
}

#[test]
fn merge_capacity_warns_without_changing_dispatch_or_readiness() {
    let mut bundle = sample_bundle("lean");
    bundle.nodes = vec![
        node("root", None, "DECOMPOSED", 0),
        node("open", Some("root"), "OPEN", 0),
    ];
    let initial = overview(&bundle);
    let capacity = &initial["merge_capacity"];
    let overhead = capacity["estimated_source_bytes"].as_i64().unwrap();
    let limit = 2 * 1024 * 1024;
    let warn_at = 1_887_437; // First whole byte at or above 90% of 2 MiB.
    assert_eq!(capacity["limit_bytes"], limit);
    assert_eq!(capacity["warn_at_bytes"], warn_at);
    for (estimated, warning) in [
        (warn_at - 1, None),
        (warn_at, Some("near_limit")),
        (limit - 1, Some("near_limit")),
        (limit, Some("at_limit")),
        (limit + 1, Some("over_limit")),
    ] {
        bundle.nodes[0].assembly_fragment_bytes = estimated - overhead;
        let view = overview(&bundle);
        let c = &view["merge_capacity"];
        assert_eq!(c["estimated_source_bytes"], estimated);
        assert_eq!(c["warning"], json!(warning));
        assert_eq!(c["unfinished_nodes"], 1);
        assert_eq!(c["estimate_only"], true);
        assert_eq!(view["dispatch_enabled"], true);
        assert_eq!(view["solvability"], initial["solvability"]);
        assert!(view["nodes"][0].get("assembly_fragment_bytes").is_none());
    }
}

#[test]
fn recovery_overview_does_not_offer_multi_file_promotion() {
    let mut bundle = sample_bundle("lean");
    bundle.single_file_recovery = true;
    bundle.nodes = vec![node("root", None, "VERIFIED", 2_200_000)];
    let view = overview(&bundle);
    let capacity = &view["merge_capacity"];
    assert_eq!(capacity["single_file_recovery"], true);
    assert_eq!(capacity["multi_file_fallback"], false);
    assert_eq!(capacity["effective_merge_mode"], "single_file");
    assert_eq!(capacity["warning"], "over_limit");
}

#[test]
fn merge_capacity_flags_large_helper_sets_before_the_last_leaf_is_complete() {
    // #1224: 625 small declarations total 21,140 bytes per completed leaf.
    let mut bundle = sample_bundle("lean");
    bundle.nodes = vec![
        node("root", None, "DECOMPOSED", 10),
        node("pending", Some("root"), "OPEN", 0),
    ];
    for i in 1..=104 {
        bundle.nodes.push(node(
            &format!("n{i}"),
            Some("root"),
            "VERIFIED",
            21_140 + 10,
        ));
        if i == 96 || i == 104 {
            let view = overview(&bundle);
            let c = &view["merge_capacity"];
            assert_eq!(c["unfinished_nodes"], 1);
            assert_eq!(
                c["warning"],
                if i == 96 { "near_limit" } else { "over_limit" }
            );
        }
    }
}

#[test]
fn merge_capacity_counts_shared_proofs_once_and_tracks_replanning() {
    let mut bundle = sample_bundle("lean");
    bundle.nodes = vec![
        node("root", None, "DECOMPOSED", 10),
        node("left", Some("root"), "DECOMPOSED", 20),
        node("right", Some("root"), "DECOMPOSED", 30),
        node("child", Some("left"), "VERIFIED", 2_100_000),
    ];
    bundle.shared_edges.push(("right".into(), "child".into()));
    let before = overview(&bundle);
    assert_eq!(before["merge_capacity"]["stored_fragment_bytes"], 2_100_060);
    assert_eq!(before["merge_capacity"]["warning"], "over_limit");

    // A dependency and a child with the same id emit a single let binding.
    bundle.nodes[2].depends_on.push("child".into());
    bundle
        .nodes
        .push(node("old", Some("root"), "PRUNED", 9_000_000));
    bundle.shared_edges.push(("right".into(), "old".into()));
    assert_eq!(
        overview(&bundle)["merge_capacity"],
        before["merge_capacity"]
    );

    bundle.nodes[3].status = "NEEDS_REPLAN".into();
    let replanning = overview(&bundle);
    assert_eq!(replanning["merge_capacity"]["stored_fragment_bytes"], 60);
    assert_eq!(replanning["merge_capacity"]["unfinished_nodes"], 1);
    assert!(replanning["merge_capacity"]["warning"].is_null());
    bundle.nodes[3] = node("child", Some("left"), "VERIFIED", 40);
    let after = overview(&bundle);
    assert_eq!(after["merge_capacity"]["stored_fragment_bytes"], 100);
    assert_eq!(after["merge_capacity"]["unfinished_nodes"], 0);
}

#[test]
fn overview_uses_backend_check_label() {
    let access = BTreeMap::new();
    let mock_overview = build_task_overview_payload(
        &sample_bundle("mock"),
        &BaseImportsOnly,
        false,
        &access,
        100.0,
    );
    assert_eq!(
        mock_overview["pending_proposals"][0]["glue_check"],
        "MOCK_CHECKED"
    );
    assert!(mock_overview.get("grh_support").is_none());
    assert!(mock_overview.get("merge_capacity").is_none());

    let lean_overview = build_task_overview_payload(
        &sample_bundle("lean"),
        &BaseImportsOnly,
        true,
        &access,
        100.0,
    );
    assert_eq!(
        lean_overview["pending_proposals"][0]["glue_check"],
        "LEAN_CHECKED"
    );
    assert!(lean_overview.get("grh_support").is_none());
}

#[test]
fn overview_pagination_clips_negative_cache_proposals_and_pruned_nodes() {
    let mut bundle = sample_bundle("lean");
    bundle.nodes = vec![
        node("root", None, "DECOMPOSED", 10),
        node("n1", Some("root"), "OPEN", 0),
        node("n2", Some("root"), "OPEN", 0),
        node("old-pruned", Some("root"), "PRUNED", 0),
    ];
    bundle.negative_cache.push(OverviewNegativeCacheRecord {
        id: 1,
        node_id: "n1".into(),
        version: 1,
        failure_class: "syntax".into(),
        strategy_fingerprint: "fp".into(),
        tried_approach: "try".into(),
        lean_error_digest: "d".into(),
        verifiable_fact: "f".into(),
        recommended_action: "a".into(),
        model_family: "m".into(),
        member_key: "ada".into(),
        compiler_fact: "x".repeat(600),
        compiler_digest: "y".repeat(600),
        count_counterexample: None,
    });
    bundle.pending_proposals[0].glue_proof = "p".repeat(2048);
    bundle.pending_proposals[0].glue_helpers = "h".repeat(2048);

    let access = BTreeMap::new();
    let view = build_task_overview_payload_with_options(
        &bundle,
        &BaseImportsOnly,
        true,
        &access,
        100.0,
        &OverviewOptions {
            limit: 2,
            offset: 0,
            node_id: None,
            include_pruned: false,
        },
    );
    assert_eq!(view["nodes"].as_array().unwrap().len(), 2);
    assert_eq!(view["active_nodes_total"], 3);
    assert_eq!(view["pruned_nodes_total"], 1);
    assert_eq!(view["has_more"], true);
    let nc = &view["nodes"][1]["negative_cache"][0]["[AGENT-HYPOTHESIS]"];
    assert!(nc["compiler_fact"]
        .as_str()
        .unwrap()
        .contains("...[truncated]"));
    assert!(nc["compiler_digest"]
        .as_str()
        .unwrap()
        .contains("...[truncated]"));
    let prop = &view["pending_proposals"][0];
    assert!(prop["glue_proof"]
        .as_str()
        .unwrap()
        .contains("...[truncated]"));
    assert_eq!(prop["glue_proof_bytes"], 2048);
    assert!(prop["glue_helpers"]
        .as_str()
        .unwrap()
        .contains("...[truncated]"));
}
