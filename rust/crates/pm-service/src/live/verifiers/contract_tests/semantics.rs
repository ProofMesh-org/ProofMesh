//! Independent hardcoded semantic assertions for every fixture scenario.
//! Never derive expected values from implementation helpers: each scenario name
//! must have an explicit match arm below.
use serde_json::{json, Value};

pub(super) fn assert_scenario_semantics(name: &str, expected: &Value) {
    let v = &expected["verifiers"];
    let live = &expected["cluster_live_online_verifiers"];
    let admin_online = &expected["admin_online_verifiers"];
    assert_eq!(v["capacity"], live["capacity"], "{name}: two APIs capacity");
    assert_eq!(
        v["capacity_status"], live["capacity_status"],
        "{name}: two APIs capacity_status"
    );
    assert_eq!(
        v["capacity"], admin_online["capacity"],
        "{name}: admin capacity"
    );
    assert_eq!(
        v["capacity_status"], admin_online["capacity_status"],
        "{name}: admin capacity_status"
    );
    for key in [
        "jobs",
        "jobs_reported",
        "online_workers",
        "total_workers",
        "busy_slots",
        "total_slots",
    ] {
        assert_eq!(v[key], live[key], "{name}: two APIs {key}");
        assert_eq!(v[key], admin_online[key], "{name}: admin {key}");
    }
    assert_eq!(
        v["queued"]["count"], v["jobs"]["QUEUED"],
        "{name}: queued count"
    );
    assert_eq!(live["queued"]["count"], v["jobs"]["QUEUED"]);
    assert_eq!(admin_online["queued"]["count"], v["jobs"]["QUEUED"]);

    // #1404 hard invariant on `/api/verifiers`: whenever classification is
    // emitted, t + d == jobs.QUEUED == queued.count. Never partial classification.
    let has_t = v.get("queued_trusted_jobs").is_some();
    let has_d = v.get("queued_draft_jobs").is_some();
    assert_eq!(has_t, has_d, "{name}: classification keys emitted together");
    if has_t {
        let t = v["queued_trusted_jobs"].as_i64().expect("t numeric");
        let d = v["queued_draft_jobs"].as_i64().expect("d numeric");
        assert!(t >= 0 && d >= 0, "{name}: non-negative split");
        assert_eq!(
            t.checked_add(d),
            v["jobs"]["QUEUED"].as_i64(),
            "{name}: t+d == jobs.QUEUED"
        );
        assert_eq!(
            t.checked_add(d),
            v["queued"]["count"].as_i64(),
            "{name}: t+d == queued.count"
        );
    }
    let has_at = v.get("available_trusted_slots").is_some();
    let has_ad = v.get("available_draft_slots").is_some();
    assert_eq!(has_at, has_ad, "{name}: available keys emitted together");
    if has_at {
        assert!(has_t, "{name}: available_* only with safe queue split");
        assert!(v["available_trusted_slots"].as_i64().unwrap() >= 0);
        assert!(v["available_draft_slots"].as_i64().unwrap() >= 0);
    }

    for lane in crate::verifier::lanes::CAPACITY_LANES {
        let row = &v["capacity"][lane];
        assert!(row["workers"].is_i64(), "{name} {lane} workers numeric");
        assert!(
            row["free_slots"].is_i64(),
            "{name} {lane} free_slots numeric"
        );
        assert!(row["queued"].is_i64(), "{name} {lane} queued numeric");
        assert!(row["reported"].is_boolean());
        assert!(row["partial"].is_boolean());
        assert!(row["free_slots_reported"].is_boolean());
        if row["partial"] == true {
            assert_eq!(
                row["free_slots_reported"],
                json!(false),
                "{name} {lane} partial implies free_slots_reported=false"
            );
        }
    }
    let admin_workers = expected["admin_workers"].as_array().unwrap();
    let full_workers = v["workers"].as_array().unwrap();
    assert_eq!(admin_workers.len(), full_workers.len(), "{name} admin len");
    for admin_w in admin_workers {
        assert!(
            admin_w.get("hardware").is_none(),
            "{name} hardware excluded"
        );
        assert!(admin_w.get("hardware_at").is_none());
        assert!(admin_w.get("effective_kinds").is_none());
        assert!(admin_w.get("max_concurrency_reported").is_none());
        assert!(admin_w.get("jobs_completed").is_none());
        assert!(admin_w.get("jobs_failed").is_none());
        assert!(admin_w.get("jobs_reported").is_none());
        let wid = admin_w["worker_id"].as_str().unwrap();
        let full_w = full_workers
            .iter()
            .find(|w| w["worker_id"].as_str() == Some(wid))
            .unwrap();
        for field in [
            "active_jobs",
            "max_concurrency",
            "ready",
            "available_slots",
            "available_trusted_slots",
            "available_draft_slots",
            "capacity_reason",
            "capacity_expires_at",
        ] {
            assert_eq!(
                admin_w.get(field),
                full_w.get(field),
                "{name} {wid} {field}"
            );
        }
    }

    match name {
        "legacy_shared_4slot_trusted_1_running" | "pmev_shared_4slot_full_report" => {
            assert_eq!(v["online_workers"], 1);
            assert_eq!(v["busy_slots"], 1);
            assert_eq!(v["total_slots"], 4);
            assert_eq!(v["workers"][0]["active_jobs"], 1);
            assert_eq!(v["workers"][0]["max_concurrency"], 4);
            assert_eq!(v["workers"][0]["available_slots"], 3);
            assert_eq!(v["workers"][0]["available_trusted_slots"], 0);
            assert_eq!(v["workers"][0]["available_draft_slots"], 3);
            assert_eq!(v["capacity"]["L1"]["free_slots"], 0);
            assert_eq!(v["capacity"]["L1"]["reported"], true);
            assert_eq!(v["capacity"]["L1"]["free_slots_reported"], true);
            assert_eq!(v["capacity"]["L1"]["partial"], false);
            assert_eq!(v["capacity"]["L1_MATHLIB"]["free_slots"], 3);
            assert_eq!(v["capacity"]["L1_MATHLIB"]["free_slots_reported"], true);
            assert_eq!(live["busy_slots"], 1);
            assert_eq!(live["total_slots"], 4);
            assert_eq!(live["capacity"]["L1"]["free_slots"], 0);
            assert_eq!(live["capacity"]["L1_MATHLIB"]["free_slots"], 3);
            if name == "legacy_shared_4slot_trusted_1_running" {
                assert_eq!(v["jobs_reported"], true);
                assert_eq!(v["workers"][0]["jobs_reported"], true);
                assert_eq!(v["jobs"]["QUEUED"], 2);
                assert_eq!(v["queued_trusted_jobs"], 1);
                assert_eq!(v["queued_draft_jobs"], 1);
                assert_eq!(v["available_trusted_slots"], 0);
                assert_eq!(v["available_draft_slots"], 3);
            } else {
                assert_eq!(v["jobs_reported"], false);
                assert_eq!(v["workers"][0]["jobs_reported"], false);
                assert_eq!(v["workers"][0]["jobs_completed"], 0);
                assert_eq!(v["jobs"]["QUEUED"], 1);
                assert_eq!(v["queued_trusted_jobs"], 1);
                assert_eq!(v["queued_draft_jobs"], 0);
                assert_eq!(v["available_trusted_slots"], 0);
                assert_eq!(v["available_draft_slots"], 3);
            }
        }
        "measured_zero_and_unknown_lanes" => {
            assert_eq!(v["jobs_reported"], true);
            assert_eq!(v["jobs"]["DONE"], 0);
            assert_eq!(v["capacity"]["L1"]["free_slots"], 0);
            assert_eq!(v["capacity"]["L1"]["free_slots_reported"], true);
            assert_eq!(v["capacity"]["L1"]["reported"], true);
            for lane in ["AXIOMS", "L2", "CERTIFICATE"] {
                assert_eq!(v["capacity"][lane]["reported"], false);
                assert_eq!(v["capacity"][lane]["free_slots_reported"], false);
            }
            assert_eq!(v["capacity_status"]["complete"], true);
        }
        "old_pmev_shared_l1_capability" => {
            assert_eq!(v["capacity"]["L1"]["reported"], true);
            assert_eq!(v["capacity"]["L1"]["free_slots"], 1);
            assert_eq!(v["capacity"]["L1"]["free_slots_reported"], true);
            assert_eq!(v["capacity"]["L1_MATHLIB"]["reported"], false);
            assert_eq!(v["capacity"]["L1_MATHLIB"]["free_slots"], 0);
            assert_eq!(v["capacity"]["L1_MATHLIB"]["free_slots_reported"], false);
            assert_eq!(v["capacity"]["L2"]["reported"], false);
            assert_eq!(v["capacity"]["AXIOMS"]["reported"], false);
            assert_eq!(v["jobs_reported"], false);
            assert_eq!(v["workers"][0]["jobs_reported"], false);
            assert!(v["workers"][0].get("capacity_expires_at").is_none());
        }
        "multi_capability_idle" | "multi_capability_l2_active" => {
            assert_eq!(v["total_slots"], 4, "physical slots counted once");
            for lane in ["L1", "L1_MATHLIB", "L2"] {
                assert_eq!(v["capacity"][lane]["reported"], true, "{lane}");
                assert_eq!(v["capacity"][lane]["workers"], 1, "{lane}");
            }
            let expected_free = if name == "multi_capability_idle" {
                4
            } else {
                3
            };
            assert_eq!(v["capacity"]["L1"]["free_slots"], expected_free);
            assert_eq!(v["capacity"]["L2"]["free_slots"], expected_free);
        }
        "multi_source_order_ab" | "multi_source_order_ba" => {
            assert_eq!(v["online_workers"], 3);
            assert_eq!(v["total_workers"], 3);
            assert_eq!(v["total_slots"], 10);
            assert_eq!(v["busy_slots"], 1);
            assert_eq!(v["jobs"]["CLAIMED"], 1);
            assert_eq!(v["jobs"]["QUEUED"], 0);
            assert_eq!(v["jobs"]["DONE"], 0);
            assert_eq!(v["jobs"]["FAILED"], 0);
            assert_eq!(v["jobs_reported"], false);
            assert_eq!(live["jobs"]["CLAIMED"], 1);
            assert_eq!(live["jobs_reported"], false);
            assert_eq!(v["workers"].as_array().unwrap().len(), 3);
            assert_eq!(v["capacity"]["L1"]["workers"], 2);
            assert_eq!(v["capacity"]["L1"]["free_slots"], 7);
            assert_eq!(v["capacity"]["L1"]["free_slots_reported"], true);
            assert_eq!(v["capacity"]["L2"]["workers"], 1);
            assert_eq!(v["capacity"]["L2"]["free_slots"], 3);
            assert_eq!(v["capacity"]["AXIOMS"]["workers"], 1);
            assert_eq!(v["capacity"]["AXIOMS"]["free_slots"], 2);
            assert_eq!(v["capacity_status"]["complete"], true);
            assert_eq!(v["capacity_status"]["partial"], false);
            // Overlapping `/v1/stats` sources omit queue classification when
            // `queued_trusted_jobs`/`queued_draft_jobs` are absent (no fake 0).
            assert!(v.get("queued_trusted_jobs").is_none());
        }
        "quarantine_and_expiry_excluded" => {
            assert_eq!(v["capacity"]["L1"]["reported"], true);
            assert_eq!(v["capacity"]["L1"]["workers"], 1);
            assert_eq!(v["capacity"]["L1"]["free_slots"], 2);
            assert_eq!(v["capacity_status"]["complete"], true);
        }
        "large_pool_10k_with_full_lane_summary" => {
            assert_eq!(v["total_workers"], 10_000);
            assert_eq!(v["online_workers"], 4_000);
            assert_eq!(v["total_slots"], 4_001);
            assert_eq!(v["busy_slots"], 1);
            assert_eq!(v["capacity"]["L1"]["free_slots"], 1_500);
            assert_eq!(v["capacity"]["L1"]["workers"], 2_000);
            assert_eq!(v["capacity"]["L1"]["partial"], false);
            assert_eq!(v["capacity"]["L1"]["free_slots_reported"], true);
            assert_eq!(v["capacity"]["L2"]["free_slots"], 0);
            assert_eq!(v["capacity"]["L2"]["free_slots_reported"], true);
            assert_eq!(v["capacity"]["BUILD_L1"]["reported"], false);
            assert_eq!(v["capacity_status"]["details_truncated"], true);
            assert_eq!(v["capacity_status"]["complete"], true);
            assert_eq!(v["capacity_status"]["partial"], false);
            assert!(v.get("available_trusted_slots").is_none());
        }
        "large_pool_10k_partial_sample_no_summary" => {
            assert_eq!(v["total_workers"], 10_000);
            assert_eq!(v["online_workers"], 4_000);
            assert_eq!(v["busy_slots"], 1);
            assert_eq!(v["total_slots"], 4_001);
            assert_eq!(v["capacity_status"]["details_truncated"], true);
            assert_eq!(v["capacity_status"]["complete"], false);
            assert_eq!(v["capacity_status"]["partial"], true);
            assert_eq!(v["capacity"]["L1"]["partial"], true);
            assert_eq!(v["capacity"]["L1"]["free_slots_reported"], false);
            assert_eq!(v["capacity"]["CERTIFICATE"]["partial"], true);
            assert!(v.get("available_trusted_slots").is_none());
        }
        "byte_truncated_explicit_flag_with_summary" => {
            assert_eq!(v["capacity_status"]["details_truncated"], true);
            assert_eq!(v["capacity_status"]["partial"], true);
            assert_eq!(v["capacity_status"]["complete"], false);
            assert_eq!(v["capacity"]["L1"]["partial"], false);
            assert_eq!(v["capacity"]["L1"]["free_slots"], 2);
            assert_eq!(v["capacity"]["L1"]["free_slots_reported"], true);
            assert_eq!(v["capacity"]["L2"]["partial"], true);
            assert_eq!(v["capacity"]["L2"]["free_slots_reported"], false);
        }
        "partial_source_outage" => {
            assert_eq!(v["capacity_status"]["sources_total"], 2);
            assert_eq!(v["capacity_status"]["sources_reported"], 1);
            assert_eq!(v["capacity_status"]["sources_unavailable"], 1);
            assert_eq!(v["capacity_status"]["complete"], false);
            assert_eq!(v["capacity_status"]["partial"], true);
            assert_eq!(v["capacity_status"]["unavailable"], false);
            assert_eq!(v["capacity"]["AXIOMS"]["partial"], true);
            assert_eq!(v["capacity"]["AXIOMS"]["free_slots_reported"], false);
            assert!(v.get("queued_trusted_jobs").is_none());
            assert!(v.get("available_trusted_slots").is_none());
        }
        "all_sources_unavailable" => {
            assert_eq!(v["capacity_status"]["unavailable"], true);
            assert_eq!(v["capacity_status"]["complete"], false);
            assert_eq!(v["capacity_status"]["partial"], false);
            assert_eq!(v["capacity_status"]["sources_total"], 2);
            assert_eq!(v["capacity_status"]["sources_reported"], 0);
            assert_eq!(v["capacity_status"]["sources_unavailable"], 2);
            assert_eq!(v["jobs_reported"], false);
            assert!(v["workers"].as_array().unwrap().is_empty());
            for lane in crate::verifier::lanes::CAPACITY_LANES {
                assert_eq!(v["capacity"][lane]["reported"], false);
                assert_eq!(v["capacity"][lane]["free_slots_reported"], false);
            }
        }
        "unconfigured_pool" => {
            assert_eq!(v["capacity_status"]["complete"], false);
            assert_eq!(v["capacity_status"]["partial"], false);
            assert_eq!(v["capacity_status"]["unavailable"], false);
            assert_eq!(v["capacity_status"]["sources_total"], 0);
        }
        "shadow_relay_same_main_pool_once" => {
            assert_eq!(v["online_workers"], 1);
            assert_eq!(v["total_slots"], 4);
            assert_eq!(v["busy_slots"], 1);
            assert_eq!(v["capacity_status"]["sources_reported"], 2);
            assert_eq!(v["capacity_status"]["sources_unavailable"], 0);
            assert_eq!(v["capacity"]["L1"]["free_slots"], 3);
        }
        "pmev_45_stats_v1_real_sample" => {
            assert_eq!(v["online_workers"], 1);
            assert_eq!(v["total_workers"], 1);
            assert_eq!(v["busy_slots"], 1);
            assert_eq!(v["total_slots"], 4);
            assert_eq!(v["jobs"]["QUEUED"], 3);
            assert_eq!(v["queued"]["count"], 3);
            assert_eq!(v["jobs"]["CLAIMED"], 1);
            assert_eq!(v["jobs_reported"], false);
            assert_eq!(v["queued_trusted_jobs"], 2);
            assert_eq!(v["queued_draft_jobs"], 1);
            assert_eq!(v["available_trusted_slots"], 3);
            assert_eq!(v["available_draft_slots"], 3);
            assert_eq!(v["capacity"]["L1"]["reported"], true);
            assert_eq!(v["capacity"]["L1"]["workers"], 1);
            assert_eq!(v["capacity"]["L1"]["free_slots"], 3);
            assert_eq!(v["capacity"]["L1"]["partial"], false);
            assert_eq!(v["capacity"]["L1"]["free_slots_reported"], true);
            // Explicit `effective_kinds` contains L1_MATHLIB -> capacity shows it,
            // even though PMEV row `mathlib` is explicitly `false` (not attested).
            assert_eq!(v["capacity"]["L1_MATHLIB"]["reported"], true);
            assert_eq!(v["capacity"]["L1_MATHLIB"]["free_slots"], 3);
            assert_eq!(v["workers"][0]["mathlib"], false);
            assert_eq!(
                v["workers"][0]["effective_kinds"],
                json!(["L1", "L1_MATHLIB", "L1_DRAFT"])
            );
            assert_eq!(v["workers"][0]["jobs_reported"], false);
            assert_eq!(v["workers"][0]["max_concurrency_reported"], true);
            // `lanes[]` includes `AXIOMS` as a queue lease lane, NOT a capacity lane.
            assert_eq!(v["capacity"]["AXIOMS"]["reported"], false);
            for lane in ["L2", "BUILD_L1", "BUILD_L2", "CERTIFICATE"] {
                assert_eq!(v["capacity"][lane]["reported"], false, "{lane}");
            }
            assert_eq!(v["capacity_status"]["complete"], true);
            assert_eq!(v["capacity_status"]["partial"], false);
            assert_eq!(v["capacity_status"]["details_truncated"], false);
        }
        "pmev_45_capacity_partial_unknown_capacity" => {
            assert_eq!(v["online_workers"], 2);
            assert_eq!(v["total_workers"], 2);
            assert_eq!(v["busy_slots"], 1);
            assert_eq!(v["total_slots"], 4);
            assert_eq!(v["capacity_status"]["partial"], true);
            assert_eq!(v["capacity_status"]["complete"], false);
            assert_eq!(v["capacity_status"]["unavailable"], false);
            assert_eq!(v["capacity_status"]["details_truncated"], false);
            for lane in crate::verifier::lanes::CAPACITY_LANES {
                assert_eq!(v["capacity"][lane]["partial"], true, "{lane} partial");
                assert_eq!(
                    v["capacity"][lane]["free_slots_reported"], false,
                    "{lane} free_slots_reported"
                );
            }
            assert_eq!(v["capacity"]["L1"]["reported"], true);
            assert_eq!(v["capacity"]["L1"]["workers"], 1);
            assert_eq!(v["capacity"]["L1"]["free_slots"], 3);
            assert_eq!(v["capacity"]["L1_MATHLIB"]["reported"], true);
            assert!(v.get("available_trusted_slots").is_none());
            assert!(v.get("available_draft_slots").is_none());
            // Queue split itself is valid and consistent even when capacity is partial.
            assert_eq!(v["queued_trusted_jobs"], 2);
            assert_eq!(v["queued_draft_jobs"], 1);
            assert_eq!(v["jobs"]["QUEUED"], 3);
            assert_eq!(v["jobs_reported"], false);
        }
        "pmev_45_real_byte_limit_truncation" => {
            assert_eq!(v["total_workers"], 150);
            assert_eq!(v["online_workers"], 120);
            assert_eq!(v["busy_slots"], 5);
            assert_eq!(v["total_slots"], 600);
            assert_eq!(v["workers"].as_array().unwrap().len(), 3);
            assert_eq!(v["capacity_status"]["details_truncated"], true);
            assert_eq!(v["capacity_status"]["partial"], true);
            assert_eq!(v["capacity_status"]["complete"], false);
            assert_eq!(v["capacity_status"]["unavailable"], false);
            for lane in crate::verifier::lanes::CAPACITY_LANES {
                assert_eq!(v["capacity"][lane]["partial"], true, "{lane}");
                assert_eq!(v["capacity"][lane]["free_slots_reported"], false, "{lane}");
            }
            assert!(v.get("available_trusted_slots").is_none());
            assert!(v.get("available_draft_slots").is_none());
            // #1404: queue classification still readable without full node list.
            assert_eq!(v["queued_trusted_jobs"], 8);
            assert_eq!(v["queued_draft_jobs"], 4);
            assert_eq!(v["jobs"]["QUEUED"], 12);
            assert_eq!(v["jobs_reported"], false);
        }
        "independent_pools_same_summary_ab" | "independent_pools_same_summary_ba" => {
            assert_eq!(v["online_workers"], 4);
            assert_eq!(v["total_workers"], 4);
            assert_eq!(v["total_slots"], 8);
            assert_eq!(v["capacity"]["L1"]["reported"], true);
            assert_eq!(v["capacity"]["L1"]["workers"], 4);
            assert_eq!(v["capacity"]["L1"]["free_slots"], 8);
            assert_eq!(v["capacity"]["L1"]["partial"], false);
            assert_eq!(v["capacity"]["L1"]["free_slots_reported"], true);
            for lane in [
                "L2",
                "AXIOMS",
                "L1_MATHLIB",
                "BUILD_L1",
                "BUILD_L2",
                "CERTIFICATE",
            ] {
                assert_eq!(v["capacity"][lane]["reported"], false, "{lane}");
                assert_eq!(v["capacity"][lane]["partial"], false, "{lane}");
            }
            assert_eq!(v["capacity_status"]["complete"], true);
            assert_eq!(v["capacity_status"]["partial"], false);
            assert_eq!(v["capacity_status"]["sources_total"], 2);
            assert_eq!(v["capacity_status"]["sources_reported"], 2);
            assert_eq!(v["capacity_status"]["sources_unavailable"], 0);
            assert_eq!(v["jobs"]["QUEUED"], 3);
            assert_eq!(v["queued_trusted_jobs"], 3);
            assert_eq!(v["queued_draft_jobs"], 0);
            assert_eq!(v["available_trusted_slots"], 8);
            assert_eq!(v["available_draft_slots"], 0);
            assert_eq!(v["jobs"]["DONE"], 12);
            assert_eq!(v["jobs"]["FAILED"], 3);
            assert_eq!(v["jobs_reported"], true);
        }
        "independent_pools_different_summary_sum" => {
            assert_eq!(v["online_workers"], 4);
            assert_eq!(v["total_workers"], 4);
            assert_eq!(v["total_slots"], 15);
            assert_eq!(v["capacity"]["L1"]["workers"], 4);
            assert_eq!(v["capacity"]["L1"]["free_slots"], 12);
            assert_eq!(v["capacity"]["L1"]["partial"], false);
            assert_eq!(v["capacity"]["L1"]["free_slots_reported"], true);
            assert_eq!(v["capacity_status"]["complete"], true);
            assert_eq!(v["capacity_status"]["partial"], false);
            assert_eq!(v["queued_trusted_jobs"], 3);
            assert_eq!(v["queued_draft_jobs"], 2);
            assert_eq!(v["jobs"]["QUEUED"], 5);
            assert_eq!(v["jobs"]["DONE"], 14);
            assert_eq!(v["jobs"]["FAILED"], 1);
            assert_eq!(v["jobs_reported"], true);
        }
        "same_component_summary_dedup" => {
            assert_eq!(v["online_workers"], 2);
            assert_eq!(v["capacity"]["L1"]["reported"], true);
            assert_eq!(v["capacity"]["L1"]["workers"], 2);
            assert_eq!(v["capacity"]["L1"]["free_slots"], 4);
            assert_eq!(v["capacity"]["L1"]["partial"], false);
            assert_eq!(v["capacity"]["L1"]["free_slots_reported"], true);
            assert_eq!(v["capacity_status"]["complete"], true);
            assert_eq!(v["capacity_status"]["partial"], false);
            assert_eq!(v["capacity_status"]["sources_reported"], 2);
        }
        "summary_coverage_incomplete" => {
            assert_eq!(v["total_workers"], 3);
            assert_eq!(v["total_slots"], 6);
            assert_eq!(v["capacity"]["L1"]["reported"], true);
            assert_eq!(v["capacity"]["L1"]["partial"], true);
            assert_eq!(v["capacity"]["L1"]["free_slots_reported"], false);
            assert_eq!(v["capacity"]["L1"]["free_slots"], 4);
            assert_eq!(v["capacity"]["L2"]["partial"], false);
            assert_eq!(v["capacity_status"]["partial"], true);
            assert_eq!(v["capacity_status"]["complete"], false);
        }
        "unproven_no_pool_id_summary_uncertain" => {
            assert_eq!(v["busy_slots"], 1);
            assert_eq!(v["total_slots"], 8);
            assert_eq!(v["capacity"]["L1"]["partial"], true);
            assert_eq!(v["capacity"]["L1"]["free_slots_reported"], false);
            assert_eq!(v["capacity"]["L1"]["workers"], 2);
            assert_eq!(v["capacity"]["L1"]["free_slots"], 4);
            assert_eq!(v["capacity_status"]["partial"], true);
            assert_eq!(v["capacity_status"]["complete"], false);
            assert!(v.get("queued_trusted_jobs").is_none());
            assert!(v.get("available_trusted_slots").is_none());
        }
        "pmev_45_multi_lane_duplicate_globals_ab" | "pmev_45_multi_lane_duplicate_globals_ba" => {
            // Pool-wide PMEV globals must NOT double with 2 lane URLs.
            assert_eq!(v["busy_slots"], 1);
            assert_eq!(v["total_slots"], 8);
            assert_eq!(v["jobs"]["QUEUED"], 3);
            assert_eq!(v["queued"]["count"], 3);
            assert_eq!(v["jobs"]["CLAIMED"], 1);
            assert_eq!(v["online_workers"], 2);
            assert_eq!(v["total_workers"], 2);
            assert_eq!(v["jobs_reported"], false);
            assert!(v.get("queued_trusted_jobs").is_none());
            assert!(v.get("queued_draft_jobs").is_none());
            assert!(v.get("available_trusted_slots").is_none());
            assert!(v.get("available_draft_slots").is_none());
            assert_eq!(v["workers"].as_array().unwrap().len(), 2);
            assert_eq!(v["workers"][0]["worker_id"], "w-ax-owned");
            assert_eq!(v["workers"][1]["worker_id"], "w-l1-owned");
            assert_eq!(v["capacity"]["L1"]["reported"], true);
            assert_eq!(v["capacity"]["L1"]["workers"], 2);
            assert_eq!(v["capacity"]["L1"]["free_slots"], 7);
            assert_eq!(v["capacity"]["L1"]["partial"], true);
            assert_eq!(v["capacity"]["L1"]["free_slots_reported"], false);
            assert_eq!(v["capacity"]["L1_MATHLIB"]["free_slots"], 7);
            assert_eq!(v["capacity"]["AXIOMS"]["reported"], false);
            assert_eq!(v["capacity_status"]["partial"], true);
            assert_eq!(v["capacity_status"]["complete"], false);
            assert_eq!(v["capacity_status"]["unavailable"], false);
            assert_eq!(v["capacity_status"]["sources_total"], 2);
            assert_eq!(v["capacity_status"]["sources_reported"], 2);
            assert_eq!(v["capacity_status"]["sources_unavailable"], 0);
        }
        "queue_split_omitted_on_contradictory_sum" => {
            assert!(v.get("queued_trusted_jobs").is_none());
            assert!(v.get("queued_draft_jobs").is_none());
            assert!(v.get("available_trusted_slots").is_none());
            assert!(v.get("available_draft_slots").is_none());
            assert_eq!(v["jobs"]["QUEUED"], 6);
            assert_eq!(v["queued"]["count"], 6);
            assert_eq!(v["jobs"]["DONE"], 3);
            assert_eq!(v["jobs"]["FAILED"], 1);
            assert_eq!(v["jobs_reported"], false);
            assert_eq!(v["capacity_status"]["partial"], true);
            assert_eq!(v["capacity_status"]["complete"], false);
        }
        "queue_split_omitted_on_overlap_conflict" => {
            assert!(v.get("queued_trusted_jobs").is_none());
            assert!(v.get("queued_draft_jobs").is_none());
            assert!(v.get("available_trusted_slots").is_none());
            assert!(v.get("available_draft_slots").is_none());
            // Component `queued` takes conservative max(6, 4) = 6 (never sum 10),
            // and split is omitted rather than paired inconsistently with queued.
            assert_eq!(v["jobs"]["QUEUED"], 6);
            assert_eq!(v["queued"]["count"], 6);
            assert_eq!(v["online_workers"], 1);
            assert_eq!(v["workers"].as_array().unwrap().len(), 1);
            assert_eq!(v["jobs_reported"], false);
            assert_eq!(v["capacity_status"]["sources_reported"], 2);
            assert_eq!(v["capacity_status"]["partial"], true);
            assert_eq!(v["capacity_status"]["complete"], false);
        }
        other => panic!("missing semantic assertions for fixture scenario {other}"),
    }
}
