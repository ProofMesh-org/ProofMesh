use super::semantics::assert_scenario_semantics;
use super::*;

fn scenario_by_name_value<'a>(computed: &'a [(String, Value)], name: &str) -> &'a Value {
    &computed.iter().find(|(n, _)| n == name).unwrap().1
}

fn pair_for(computed: &[(String, Value)], scenario: &str, lane: &str) -> (Value, Value) {
    let v = &scenario_by_name_value(computed, scenario)["verifiers"];
    (v["capacity"][lane].clone(), v["capacity_status"].clone())
}

fn zero_pair(computed: &[(String, Value)]) -> (Value, Value) {
    pair_for(computed, "measured_zero_and_unknown_lanes", "L1")
}

fn unknown_pair(computed: &[(String, Value)]) -> (Value, Value) {
    pair_for(computed, "measured_zero_and_unknown_lanes", "AXIOMS")
}

fn unavailable_pair(computed: &[(String, Value)]) -> (Value, Value) {
    pair_for(computed, "all_sources_unavailable", "AXIOMS")
}

fn unconfigured_pair(computed: &[(String, Value)]) -> (Value, Value) {
    pair_for(computed, "unconfigured_pool", "AXIOMS")
}

#[tokio::test]
async fn shared_capacity_v1_fixtures_match_host_contract() {
    let mut fixture: Value = serde_json::from_str(FIXTURE_JSON).expect("valid fixture JSON");
    let now = fixture["now"].as_f64().expect("fixture now");
    assert_eq!(
        fixture["capacity_lanes"],
        json!(crate::verifier::lanes::CAPACITY_LANES)
    );
    assert_eq!(fixture["schema_version"], 1);
    let status_str = fixture["contract_status"].as_str().unwrap_or("");
    assert!(
        !status_str.contains("awaiting_pmev_30"),
        "contract_status must not claim workers_truncated/jobs_reported unpublished"
    );

    let write_mode = std::env::var("PROOFMESH_WRITE_CAPACITY_FIXTURE")
        .ok()
        .as_deref()
        == Some("1");

    let scenarios = fixture["scenarios"]
        .as_array()
        .expect("scenarios array")
        .clone();
    assert_eq!(scenarios.len(), 29, "expected 29 curated scenarios");

    let mut seen_names = BTreeSet::new();
    let mut computed_all = Vec::new();
    for scenario in &scenarios {
        let name = scenario["name"].as_str().unwrap().to_string();
        assert!(seen_names.insert(name.clone()), "duplicate scenario {name}");
        let configured_flag = scenario
            .get("pool_configured")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let sources = scenario["sources"].as_array().unwrap();
        let (pool, pool_configured, sources_total) =
            fetch_from_sources(sources, configured_flag).await;
        let expected = compute_expected(pool.as_ref(), pool_configured, sources_total, now);
        assert_scenario_semantics(&name, &expected);
        computed_all.push((name, expected));
    }

    if write_mode {
        for scenario in fixture["scenarios"].as_array_mut().unwrap().iter_mut() {
            let name = scenario["name"].as_str().unwrap().to_string();
            let (_, expected) = computed_all.iter().find(|(n, _)| n == &name).unwrap();
            scenario["expected"] = expected.clone();
        }
        let mut text = serde_json::to_string_pretty(&fixture).unwrap();
        text.push('\n');
        std::fs::write(fixture_path(), text).expect("write updated fixture");
        return;
    }

    for (scenario, (_, computed)) in scenarios.iter().zip(computed_all.iter()) {
        assert_eq!(
            &scenario["expected"], computed,
            "scenario {} expected block must match Host projection (run PROOFMESH_WRITE_CAPACITY_FIXTURE=1 to refresh after intentional contract change)",
            scenario["name"]
        );
    }

    // Cross-scenario acceptance invariants (original coverage preserved).
    let legacy = &computed_all
        .iter()
        .find(|(n, _)| n == "legacy_shared_4slot_trusted_1_running")
        .unwrap()
        .1;
    let pmev = &computed_all
        .iter()
        .find(|(n, _)| n == "pmev_shared_4slot_full_report")
        .unwrap()
        .1;
    assert_eq!(
        legacy["verifiers"]["busy_slots"],
        pmev["verifiers"]["busy_slots"]
    );
    assert_eq!(
        legacy["verifiers"]["total_slots"],
        pmev["verifiers"]["total_slots"]
    );
    assert_eq!(
        legacy["verifiers"]["capacity"]["L1"]["free_slots"],
        pmev["verifiers"]["capacity"]["L1"]["free_slots"]
    );
    assert_eq!(
        legacy["verifiers"]["capacity"]["L1_MATHLIB"]["free_slots"],
        pmev["verifiers"]["capacity"]["L1_MATHLIB"]["free_slots"]
    );

    let shared_order_keys = [
        "capacity",
        "capacity_status",
        "jobs",
        "jobs_reported",
        "online_workers",
        "total_workers",
        "total_slots",
        "busy_slots",
    ];
    for (ab_name, ba_name) in [
        ("multi_source_order_ab", "multi_source_order_ba"),
        (
            "independent_pools_same_summary_ab",
            "independent_pools_same_summary_ba",
        ),
        (
            "pmev_45_multi_lane_duplicate_globals_ab",
            "pmev_45_multi_lane_duplicate_globals_ba",
        ),
    ] {
        let ab = scenario_by_name_value(&computed_all, ab_name);
        let ba = scenario_by_name_value(&computed_all, ba_name);
        for key in shared_order_keys {
            assert_eq!(
                ab["verifiers"][key], ba["verifiers"][key],
                "{ab_name}/{ba_name}: source order must not change {key}"
            );
        }
        assert_eq!(ab["admin_workers"], ba["admin_workers"]);
        assert_eq!(
            ab["verifiers"]["queued"]["count"],
            ba["verifiers"]["queued"]["count"]
        );
    }

    let ab_overlap = scenario_by_name_value(&computed_all, "multi_source_order_ab");
    let ba_overlap = scenario_by_name_value(&computed_all, "multi_source_order_ba");
    assert_eq!(ab_overlap["verifiers"]["jobs"]["CLAIMED"], 1);
    assert_eq!(ba_overlap["verifiers"]["jobs"]["CLAIMED"], 1);
    assert_eq!(
        ab_overlap["verifiers"]["jobs"]["CLAIMED"],
        ab_overlap["verifiers"]["busy_slots"]
    );

    // Three explicit independent-pool pairs keep first-row worker arrays equal too.
    let indep_ab = scenario_by_name_value(&computed_all, "independent_pools_same_summary_ab");
    let indep_ba = scenario_by_name_value(&computed_all, "independent_pools_same_summary_ba");
    assert_eq!(
        indep_ab["verifiers"]["workers"],
        indep_ba["verifiers"]["workers"]
    );
    let lane_ab = scenario_by_name_value(&computed_all, "pmev_45_multi_lane_duplicate_globals_ab");
    let lane_ba = scenario_by_name_value(&computed_all, "pmev_45_multi_lane_duplicate_globals_ba");
    assert_eq!(
        lane_ab["verifiers"]["workers"],
        lane_ba["verifiers"]["workers"]
    );

    // Three distinct semantics (plus unconfigured) are pairwise distinguishable.
    let z = zero_pair(&computed_all);
    let u = unknown_pair(&computed_all);
    let out = unavailable_pair(&computed_all);
    let unconf = unconfigured_pair(&computed_all);
    assert_ne!(z.0, u.0);
    assert_ne!(z.0["free_slots_reported"], u.0["free_slots_reported"]);
    assert_ne!(z, out);
    assert_ne!(u, out);
    assert_ne!(z, unconf);
    assert_ne!(u, unconf);
    assert_ne!(out, unconf);
    assert_eq!(z.0["free_slots"], 0);
    assert_eq!(out.0["free_slots"], 0);
    assert_eq!(u.0["free_slots"], 0);
}

#[tokio::test]
async fn live_service_endpoints_agree_on_legacy_shared_slots_and_outage() {
    let fixture: Value = serde_json::from_str(FIXTURE_JSON).unwrap();
    let scenario = scenario_by_name(&fixture, "legacy_shared_4slot_trusted_1_running");
    let body = scenario["sources"][0]["body"].to_string();
    let server = spawn_mock_bytes(200, body.into_bytes()).await;

    let svc = test_svc(StubClusterRepo).with_trusted_verifier_stats(
        server.url.clone(),
        "trusted-submit-secret-0123456789abcdef".into(),
    );
    let now = 1_700_000_100.0;
    let (verifiers, online_v, admin_live) = assert_live_service_three_apis_agree(&svc, now).await;
    assert_eq!(verifiers["capacity"], online_v["capacity"]);
    assert_eq!(&online_v, &admin_live["online"]["verifiers"]);

    for v in [&verifiers, &online_v, &admin_live["online"]["verifiers"]] {
        assert_eq!(v["busy_slots"], 1);
        assert_eq!(v["total_slots"], 4);
        assert_eq!(v["capacity"]["L1"]["free_slots"], 0);
        assert_eq!(v["capacity"]["L1_MATHLIB"]["free_slots"], 3);
    }
    // #1404 queue split and availability on `/api/verifiers`.
    assert_eq!(verifiers["queued_trusted_jobs"], 1);
    assert_eq!(verifiers["queued_draft_jobs"], 1);
    assert_eq!(verifiers["available_trusted_slots"], 0);
    assert_eq!(verifiers["available_draft_slots"], 3);

    let full_w = &verifiers["workers"][0];
    let admin_w = &admin_live["workers"][0];
    for field in [
        "active_jobs",
        "max_concurrency",
        "available_slots",
        "available_trusted_slots",
        "available_draft_slots",
        "capacity_reason",
        "capacity_expires_at",
        "ready",
    ] {
        assert_eq!(
            admin_w.get(field),
            full_w.get(field),
            "admin vs full {field}"
        );
    }
    assert_eq!(admin_w["available_slots"], 3);
    assert_eq!(admin_w["available_trusted_slots"], 0);
    assert_eq!(admin_w["available_draft_slots"], 3);
    assert!(admin_w.get("hardware").is_none());
    assert!(admin_w.get("effective_kinds").is_none());

    // Outage on a configured pool must report unavailable on all three endpoints.
    let down = spawn_mock_bytes(503, b"{\"error\":\"down\"}".to_vec()).await;
    let svc_down = test_svc(StubClusterRepo).with_trusted_verifier_stats(
        down.url.clone(),
        "trusted-submit-secret-0123456789abcdef".into(),
    );
    let (v_down, online_down, a_down) = assert_live_service_three_apis_agree(&svc_down, now).await;
    for v in [&v_down, &online_down, &a_down["online"]["verifiers"]] {
        assert_eq!(v["capacity_status"]["unavailable"], true);
        assert_eq!(v["capacity_status"]["complete"], false);
        assert_eq!(v["capacity_status"]["partial"], false);
        assert_eq!(v["jobs_reported"], false);
        assert_eq!(v["capacity"]["L1"]["free_slots_reported"], false);
    }
    assert!(v_down.get("queued_trusted_jobs").is_none());
    assert!(v_down.get("available_trusted_slots").is_none());
}

/// Real `LiveService` three-API consistency for maintainer cross-pool summary
/// identity scenarios and PMEV multi-lane duplicate-global scenarios.
#[tokio::test]
async fn cross_pool_and_multi_lane_real_endpoints_three_api_consistency() {
    let fixture: Value = serde_json::from_str(FIXTURE_JSON).unwrap();
    let now = fixture["now"].as_f64().unwrap();

    let indep = scenario_by_name(&fixture, "independent_pools_same_summary_ab");
    let indep_ba = scenario_by_name(&fixture, "independent_pools_same_summary_ba");
    for sc in [indep, indep_ba] {
        let mut svc_urls = Vec::new();
        let mut servers = Vec::new();
        for src in sc["sources"].as_array().unwrap() {
            let server = spawn_mock_bytes(200, source_response_bytes(src)).await;
            svc_urls.push((
                server.url.clone(),
                "trusted-token-0123456789abcdef".to_string(),
            ));
            servers.push(server);
        }
        let mut svc = test_svc(StubClusterRepo);
        for (url, tok) in svc_urls {
            svc = svc.with_trusted_verifier_stats(url, tok);
        }
        let (v, _live, _a) = assert_live_service_three_apis_agree(&svc, now).await;
        assert_eq!(v["capacity"]["L1"]["workers"], 4);
        assert_eq!(v["capacity"]["L1"]["free_slots"], 8);
        assert_eq!(v["capacity"]["L1"]["partial"], false);
        assert_eq!(v["capacity"]["L1"]["free_slots_reported"], true);
        assert_eq!(v["capacity_status"]["complete"], true);
    }

    for name in [
        "pmev_45_multi_lane_duplicate_globals_ab",
        "pmev_45_multi_lane_duplicate_globals_ba",
    ] {
        let sc = scenario_by_name(&fixture, name);
        let mut svc = test_svc(StubClusterRepo);
        let mut _servers = Vec::new();
        for src in sc["sources"].as_array().unwrap() {
            let server = spawn_mock_bytes(200, source_response_bytes(src)).await;
            _servers.push(server);
        }
        for server in &_servers {
            svc = svc.with_trusted_verifier_stats(
                server.url.clone(),
                "trusted-token-0123456789abcdef".into(),
            );
        }
        let (v, _live, _a) = assert_live_service_three_apis_agree(&svc, now).await;
        assert_eq!(v["busy_slots"], 1);
        assert_eq!(v["total_slots"], 8);
        assert_eq!(v["jobs"]["QUEUED"], 3);
        assert_eq!(v["capacity_status"]["partial"], true);
        assert_eq!(v["jobs_reported"], false);
        assert!(v.get("queued_trusted_jobs").is_none());
        assert!(v.get("available_trusted_slots").is_none());
    }

    // Real PMEV #45 stats-v1 sample on all three real APIs (including admin rows).
    let sample_sc = scenario_by_name(&fixture, "pmev_45_stats_v1_real_sample");
    let body = sample_sc["sources"][0]["body"].to_string();
    let server = spawn_mock_bytes(200, body.into_bytes()).await;
    let svc = test_svc(StubClusterRepo).with_trusted_verifier_stats(
        server.url.clone(),
        "trusted-submit-secret-0123456789abcdef".into(),
    );
    let (v, _live, a) = assert_live_service_three_apis_agree(&svc, now).await;
    assert_eq!(v["capacity"]["L1"]["free_slots"], 3);
    assert_eq!(v["capacity"]["L1_MATHLIB"]["free_slots"], 3);
    assert_eq!(v["queued_trusted_jobs"], 2);
    assert_eq!(v["queued_draft_jobs"], 1);
    assert_eq!(v["available_trusted_slots"], 3);
    assert_eq!(v["available_draft_slots"], 3);
    assert_eq!(v["jobs_reported"], false);
    assert_eq!(a["workers"][0]["available_trusted_slots"], 3);
    assert_eq!(a["workers"][0]["available_draft_slots"], 3);
    assert!(a["workers"][0].get("hardware").is_none());
    assert!(a["workers"][0].get("effective_kinds").is_none());
}
