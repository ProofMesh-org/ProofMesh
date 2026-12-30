use super::super::capacity::LaneSummaryObservation;
use super::super::capacity::{lanes_only, project, worker_free_slots, LaneSummary, ProjectArgs};
use super::super::worker::normalize_worker_row;
use super::super::{live_verifiers_summary, ExternalVerifierPoolSnapshot};
use crate::verifier::lanes::CAPACITY_LANES as LANES;
use serde_json::{json, Value};
use std::collections::BTreeSet;

fn lanes_for(pool: Option<&ExternalVerifierPoolSnapshot>) -> Value {
    lanes_only(pool)
}

#[test]
fn unknown_capacity_does_not_copy_pool_totals_or_shared_queue() {
    let pool = ExternalVerifierPoolSnapshot {
        online_workers: 3,
        total_slots: 10,
        queued_jobs: 7,
        ..Default::default()
    };
    let live = live_verifiers_summary(
        "remote",
        "lean",
        false,
        Some(&pool),
        true,
        1,
        1_700_000_000.0,
    );
    assert_eq!(live["total_slots"], 10);
    assert_eq!(live["queued"]["count"], 7);
    assert_eq!(live["jobs"]["QUEUED"], 7);
    assert_eq!(live["capacity"], lanes_for(None));
    for lane in LANES {
        assert_eq!(
            live["capacity"][lane],
            json!({
                "reported": false, "workers": 0, "free_slots": 0, "queued": 0, "queue_reported": false,
                "partial": false, "free_slots_reported": false,
            })
        );
    }
}

#[test]
fn mixed_pool_counts_only_online_ready_workers_once_per_supported_lane() {
    let mut pool = ExternalVerifierPoolSnapshot::default();
    for raw in [
        json!({"worker_id":"draft","ready":true,"busy":false}),
        json!({"worker_id":"l1","capability":"lean4:l1","trusted":true,"max_concurrency":5,"active_jobs":2}),
        json!({"worker_id":"glue","capability":"lean4:l1-glue","trusted":true,"active_jobs":3}),
        json!({"worker_id":"l2","capability":"lean4:l2","trusted":true,"active_jobs":1}),
        json!({"worker_id":"idle","capability":"lean4:axioms","trusted":true,"status":"OFFLINE"}),
        json!({"worker_id":"probe","capability":"lean4:axioms","trusted":true,"probe_pending":true}),
        json!({"worker_id":"starting","status":"ONLINE","ready":false,"participant_shared_drafts":true}),
        json!({"worker_id":"build","trusted":true,"effective_kinds":["BUILD_L1","BUILD_L1","BUILD_L2"]}),
        json!({"worker_id":"certificate","capability":"lean4:certificate","trusted":true}),
        json!({"worker_id":"restricted","capabilities":{"effective_kinds":["L1","AXIOMS"]},"participant_shared_drafts":true}),
    ] {
        pool.workers.push(normalize_worker_row(&raw, false));
    }
    let lanes = lanes_for(Some(&pool));
    for (lane, workers, free) in [
        ("L1", 4, 5),
        ("L1_MATHLIB", 1, 1),
        ("L2", 1, 0),
        ("AXIOMS", 0, 0),
        ("BUILD_L1", 1, 1),
        ("BUILD_L2", 1, 1),
        ("CERTIFICATE", 1, 1),
    ] {
        assert_eq!(lanes[lane]["reported"], true, "{lane}");
        assert_eq!(lanes[lane]["workers"], workers, "{lane}");
        assert_eq!(lanes[lane]["free_slots"], free, "{lane}");
        assert_eq!(lanes[lane]["partial"], false, "{lane}");
        assert_eq!(lanes[lane]["free_slots_reported"], false, "{lane}");
    }
}

#[test]
fn trusted_and_draft_capacity_use_distinct_overlapping_slots() {
    let mut pool = ExternalVerifierPoolSnapshot::default();
    for raw in [
        json!({
            "worker_id": "shared", "trusted": true, "effective_kinds": ["L1","L1_MATHLIB"],
            "max_concurrency": 4, "active_jobs": 1, "available_slots": 2,
            "available_trusted_slots": 0, "available_draft_slots": 2,
        }),
        json!({
            "worker_id": "glue", "trusted": true, "capability": "lean4:l1-glue",
            "max_concurrency": 2, "active_jobs": 1, "available_slots": 0,
            "available_trusted_slots": 0, "available_draft_slots": 0,
        }),
        json!({
            "worker_id": "l2", "trusted": true, "capability": "lean4:l2",
            "max_concurrency": 4, "active_jobs": 0, "available_trusted_slots": 1,
        }),
    ] {
        pool.workers.push(normalize_worker_row(&raw, false));
    }
    let lanes = lanes_for(Some(&pool));
    assert_eq!(lanes["L1"]["reported"], true);
    assert_eq!(lanes["L1"]["workers"], 2);
    assert_eq!(lanes["L1"]["free_slots"], 0);
    assert_eq!(lanes["L1"]["free_slots_reported"], true);
    assert_eq!(lanes["L1_MATHLIB"]["free_slots"], 2);
    assert_eq!(lanes["L1_MATHLIB"]["free_slots_reported"], true);
    assert_eq!(lanes["L2"]["free_slots"], 1);
    assert_eq!(lanes["AXIOMS"]["reported"], false);

    let shared = &mut pool.workers[0];
    shared["active_jobs"] = json!(0);
    shared["available_trusted_slots"] = json!(1);
    let live = live_verifiers_summary(
        "remote",
        "lean",
        false,
        Some(&pool),
        true,
        1,
        1_700_000_000.0,
    );
    assert_eq!(live["capacity"]["L1"]["free_slots"], 1);
    assert_eq!(live["capacity"]["L1_MATHLIB"]["free_slots"], 2);
}

#[test]
fn legacy_shared_counts_bound_free_slots_without_double_subtraction() {
    let mut row = json!({"max_concurrency": 4, "active_jobs": 1});
    assert_eq!(worker_free_slots(&row, "L1"), (3, false));
    row["available_slots"] = json!(2);
    assert_eq!(worker_free_slots(&row, "L1"), (2, true));
    row["available_slots"] = json!(0);
    assert_eq!(worker_free_slots(&row, "L1"), (0, true));
    row["available_slots"] = json!(9);
    assert_eq!(worker_free_slots(&row, "L1"), (3, true));
    row["available_trusted_slots"] = json!(-1);
    assert_eq!(worker_free_slots(&row, "L1"), (0, true));
}

#[test]
fn missing_max_concurrency_does_not_clamp_explicit_available_slots() {
    let raw = json!({"worker_id": "no-max", "available_slots": 4, "effective_kinds": ["L1"]});
    let norm = normalize_worker_row(&raw, true);
    assert_eq!(norm["max_concurrency"], 1);
    assert_eq!(norm["max_concurrency_reported"], false);
    assert_eq!(worker_free_slots(&norm, "L1"), (4, true));

    let lane_raw = json!({
        "worker_id": "no-max-lane", "available_draft_slots": 3,
        "effective_kinds": ["L1_MATHLIB"],
    });
    let lane_norm = normalize_worker_row(&lane_raw, false);
    assert_eq!(worker_free_slots(&lane_norm, "L1_MATHLIB"), (3, true));

    let explicit_one = normalize_worker_row(
        &json!({"worker_id": "max-one", "max_concurrency": 1, "active_jobs": 0, "available_slots": 4}),
        true,
    );
    assert_eq!(explicit_one["max_concurrency_reported"], true);
    assert_eq!(worker_free_slots(&explicit_one, "L1"), (1, true));
}

#[test]
fn estimated_zero_explicit_zero_and_unreported_are_distinguishable() {
    let est = normalize_worker_row(
        &json!({"worker_id": "est0", "trusted": true, "effective_kinds": ["L1"], "max_concurrency": 2, "active_jobs": 2}),
        true,
    );
    assert_eq!(worker_free_slots(&est, "L1"), (0, false));
    let expl = normalize_worker_row(
        &json!({"worker_id": "exp0", "trusted": true, "effective_kinds": ["L1"], "max_concurrency": 4, "active_jobs": 1, "available_slots": 1, "available_trusted_slots": 0}),
        true,
    );
    assert_eq!(worker_free_slots(&expl, "L1"), (0, true));

    let mut p_est = ExternalVerifierPoolSnapshot::default();
    p_est.workers.push(est);
    let mut p_exp = ExternalVerifierPoolSnapshot::default();
    p_exp.workers.push(expl);

    let e_est = &lanes_for(Some(&p_est))["L1"];
    let e_exp = &lanes_for(Some(&p_exp))["L1"];
    let e_unrep = &lanes_for(Some(&p_est))["AXIOMS"];
    assert_eq!(
        e_est,
        &json!({"reported": true, "workers": 1, "free_slots": 0, "queue_reported": false, "queued": 0, "partial": false, "free_slots_reported": false})
    );
    assert_eq!(
        e_exp,
        &json!({"reported": true, "workers": 1, "free_slots": 0, "queue_reported": false, "queued": 0, "partial": false, "free_slots_reported": true})
    );
    assert_eq!(
        e_unrep,
        &json!({"reported": false, "workers": 0, "free_slots": 0, "queue_reported": false, "queued": 0, "partial": false, "free_slots_reported": false})
    );
    assert_ne!(e_est, e_exp);
    assert_ne!(e_est, e_unrep);
    assert_ne!(e_exp, e_unrep);

    let mut mixed = p_exp.clone();
    mixed.workers.push(normalize_worker_row(
        &json!({"worker_id": "est1", "trusted": true, "effective_kinds": ["L1"], "max_concurrency": 2, "active_jobs": 1}),
        true,
    ));
    let m_lanes = lanes_for(Some(&mixed));
    assert_eq!(m_lanes["L1"]["free_slots"], 1);
    assert_eq!(m_lanes["L1"]["free_slots_reported"], false);
}

#[test]
fn unknown_and_untrusted_kinds_cannot_imply_capacity() {
    let mut pool = ExternalVerifierPoolSnapshot::default();
    for raw in [
        json!({"worker_id":"empty","effective_kinds":[],"participant_shared_drafts":true}),
        json!({"worker_id":"unknown","participant_shared_drafts":true,"capability":"unknown"}),
        json!({"worker_id":"unspecified"}),
        json!({"worker_id":"build","trusted":true,"capability":"lean4:module-build"}),
        json!({"worker_id":"draft","trusted":false,"capability":"lean4:l2"}),
        json!({"worker_id":"quarantined-l1","trusted":false,"status":"QUARANTINED","quarantined":true,"capability":"lean4:l1","effective_kinds":["L1","L1_MATHLIB"]}),
        json!({"effective_kinds":[]}),
    ] {
        pool.workers.push(normalize_worker_row(&raw, false));
    }
    assert_eq!(lanes_for(Some(&pool)), lanes_for(None));
}

#[test]
fn explicit_empty_null_and_non_array_effective_kinds_are_respected() {
    for explicit in [json!([]), Value::Null, json!("L1"), json!(42), json!(true)] {
        let mut pool = ExternalVerifierPoolSnapshot::default();
        pool.workers.push(normalize_worker_row(
            &json!({
                "worker_id": "explicit", "capability": "lean4:l1",
                "participant_shared_drafts": true, "mathlib": true,
                "effective_kinds": explicit, "max_concurrency": 4, "available_slots": 4,
            }),
            true,
        ));
        assert_eq!(
            lanes_for(Some(&pool)),
            lanes_for(None),
            "explicit {explicit}"
        );
    }
    let mut pool = ExternalVerifierPoolSnapshot::default();
    pool.workers.push(normalize_worker_row(
        &json!({
            "worker_id": "only-l2", "capability": "lean4:l1",
            "participant_shared_drafts": true, "mathlib": true,
            "effective_kinds": ["L2"], "trusted": true, "max_concurrency": 2, "available_trusted_slots": 2,
        }),
        true,
    ));
    let lanes = lanes_for(Some(&pool));
    assert_eq!(lanes["L2"]["reported"], true);
    assert_eq!(lanes["L1"]["reported"], false);
    assert_eq!(lanes["L1_MATHLIB"]["reported"], false);
}

#[test]
fn explicit_null_or_non_string_capability_never_falls_back_to_shared_marker() {
    for explicit in [
        Value::Null,
        json!(42),
        json!(true),
        json!(["lean4:l1"]),
        json!({"name": "lean4:l1"}),
    ] {
        let mut pool = ExternalVerifierPoolSnapshot::default();
        pool.workers.push(normalize_worker_row(
            &json!({
                "worker_id": "cap-explicit", "capability": explicit,
                "participant_shared_drafts": true, "mathlib": true,
                "trusted": true, "max_concurrency": 4, "available_slots": 4,
            }),
            true,
        ));
        assert_eq!(
            lanes_for(Some(&pool)),
            lanes_for(None),
            "explicit non-string capability {explicit} must not fall back to shared marker"
        );
    }

    let mut pool = ExternalVerifierPoolSnapshot::default();
    pool.workers.push(normalize_worker_row(
        &json!({
            "worker_id": "cap-absent",
            "participant_shared_drafts": true, "mathlib": true,
            "max_concurrency": 2, "available_draft_slots": 2,
        }),
        false,
    ));
    let lanes = lanes_for(Some(&pool));
    assert_eq!(lanes["L1"]["reported"], true);
    assert_eq!(lanes["L1_MATHLIB"]["reported"], true);
}

#[test]
fn mathlib_missing_false_true_matrix_and_capability_gates() {
    type MatrixCase = (
        Option<Value>,
        bool,
        Option<Value>,
        Option<Value>,
        bool,
        bool,
    );
    let cases: Vec<MatrixCase> = vec![
        (Some(json!("lean4:l1")), true, None, None, true, false),
        (
            Some(json!("lean4:l1")),
            true,
            Some(json!(null)),
            None,
            true,
            false,
        ),
        (
            Some(json!("lean4:l1")),
            true,
            Some(json!(true)),
            None,
            true,
            true,
        ),
        (
            Some(json!("lean4:l1")),
            false,
            Some(json!(true)),
            None,
            true,
            false,
        ),
        (
            Some(json!("lean4:l1")),
            true,
            Some(json!(false)),
            Some(json!(["Mathlib"])),
            true,
            false,
        ),
        (
            Some(json!("lean4:l1")),
            true,
            None,
            Some(json!(["Mathlib"])),
            true,
            true,
        ),
        (
            Some(json!("lean4:l1")),
            true,
            Some(json!(null)),
            Some(json!(["Mathlib"])),
            true,
            true,
        ),
        (
            Some(json!("lean4:l1")),
            true,
            None,
            Some(json!(["Mathlib.Tactic"])),
            true,
            false,
        ),
        (
            Some(json!("lean4:l1-glue")),
            true,
            Some(json!(true)),
            Some(json!(["Mathlib"])),
            true,
            false,
        ),
        (
            Some(json!("lean4:l2")),
            true,
            Some(json!(true)),
            Some(json!(["Mathlib"])),
            false,
            false,
        ),
        (
            Some(json!("lean4:axioms")),
            true,
            Some(json!(true)),
            None,
            false,
            false,
        ),
        (
            Some(json!("lean4:module-build")),
            true,
            Some(json!(true)),
            None,
            false,
            false,
        ),
        (
            Some(json!("unknown")),
            true,
            Some(json!(true)),
            None,
            false,
            false,
        ),
        (None, true, Some(json!(false)), None, true, true),
        (None, true, None, None, true, true),
        (None, false, Some(json!(true)), None, false, false),
    ];

    for (idx, (cap, shared, mathlib, modules, exp_l1, exp_math)) in cases.into_iter().enumerate() {
        let mut raw = json!({
            "worker_id": format!("w-{idx}"),
            "trusted": true, "status": "ONLINE", "ready": true,
            "participant_shared_drafts": shared,
            "max_concurrency": 2, "available_trusted_slots": 2, "available_draft_slots": 2,
        });
        if let Some(ref c) = cap {
            raw["capability"] = c.clone();
        }
        if let Some(m) = mathlib {
            raw["mathlib"] = m;
        }
        if let Some(vm) = modules {
            raw["verified_modules"] = vm;
        }
        let mut pool = ExternalVerifierPoolSnapshot::default();
        pool.workers.push(normalize_worker_row(&raw, true));
        let lanes = lanes_for(Some(&pool));
        assert_eq!(lanes["L1"]["reported"], exp_l1, "L1 case {idx}: {raw}");
        assert_eq!(
            lanes["L1_MATHLIB"]["reported"], exp_math,
            "L1_MATHLIB case {idx}: {raw}"
        );
        assert_eq!(
            lanes["L1_MATHLIB"]["free_slots_reported"], exp_math,
            "L1_MATHLIB free_slots_reported case {idx}"
        );
        assert_eq!(
            lanes["L2"]["reported"],
            cap == Some(json!("lean4:l2")),
            "L2 case {idx}"
        );
        assert_eq!(
            lanes["AXIOMS"]["reported"],
            cap == Some(json!("lean4:axioms")),
            "AXIOMS case {idx}"
        );
    }
}

#[test]
fn expired_capacity_and_cooldown_do_not_contribute_even_if_ready_is_true() {
    let now = 1_700_000_000.0;
    let mut pool = ExternalVerifierPoolSnapshot::default();
    for raw in [
        json!({"worker_id":"fresh","effective_kinds":["L1"],"ready":true,"status":"ONLINE","max_concurrency":4,"available_slots":3,"available_trusted_slots":3,"capacity_expires_at":now + 60.0}),
        json!({"worker_id":"expired","effective_kinds":["L1"],"ready":true,"status":"ONLINE","max_concurrency":4,"available_slots":4,"available_trusted_slots":4,"capacity_expires_at":now}),
        json!({"worker_id":"cooling","effective_kinds":["L1"],"ready":true,"status":"ONLINE","max_concurrency":4,"available_slots":4,"available_trusted_slots":4,"cooldown_until":now + 30.0}),
        json!({"worker_id":"no-lease-field","effective_kinds":["L1"],"ready":true,"status":"ONLINE","max_concurrency":2,"available_trusted_slots":2}),
    ] {
        pool.workers.push(normalize_worker_row(&raw, false));
    }
    let lanes = lanes_only(Some(&pool));
    assert_eq!(lanes["L1"]["workers"], 2);
    assert_eq!(lanes["L1"]["free_slots"], 5);
    assert_eq!(lanes["L1"]["free_slots_reported"], true);
}

#[test]
fn pmev_45_mathlib_false_explicit_effective_kinds_precedence() {
    // PMEV #45 sample worker: `mathlib: false` (PMEV does not attest host imports)
    // with explicit `effective_kinds` listing `L1_MATHLIB`.
    let raw = json!({
        "worker_id": "edge-0123456789ab", "member_id": "member-example",
        "trusted": true, "ready": true, "status": "ONLINE", "mathlib": false,
        "capability": "lean4:l1", "participant_shared_drafts": true,
        "max_concurrency": 4, "active_jobs": 1, "available_slots": 3,
        "available_trusted_slots": 3, "available_draft_slots": 3,
        "effective_kinds": ["L1", "L1_MATHLIB", "L1_DRAFT"],
    });
    let norm = normalize_worker_row(&raw, true);
    assert_eq!(norm["mathlib"], false);
    assert_eq!(
        norm["effective_kinds"],
        json!(["L1", "L1_MATHLIB", "L1_DRAFT"])
    );
    let mut pool = ExternalVerifierPoolSnapshot {
        online_workers: 1,
        total_workers: 1,
        ..Default::default()
    };
    pool.workers.push(norm);
    let lanes = lanes_only(Some(&pool));
    assert_eq!(lanes["L1"]["reported"], true);
    assert_eq!(lanes["L1"]["free_slots"], 3);
    assert_eq!(lanes["L1"]["free_slots_reported"], true);
    // Explicit `effective_kinds` takes precedence on the capacity projection.
    assert_eq!(lanes["L1_MATHLIB"]["reported"], true);
    assert_eq!(lanes["L1_MATHLIB"]["free_slots"], 3);
    // Unknown/non-capacity kinds in PMEV's list (`L1_DRAFT`) never map extra lanes.
    for lane in ["L2", "AXIOMS", "BUILD_L1", "BUILD_L2", "CERTIFICATE"] {
        assert_eq!(lanes[lane]["reported"], false, "{lane}");
    }
    // `pool.workers` row still carries `mathlib: false` for import evidence.
    assert_eq!(
        crate::live::import_evidence::extract_worker_import_states(&pool.workers),
        vec![crate::live::WorkerImportState {
            mathlib: false,
            modules: BTreeSet::new(),
        }]
    );
}

#[test]
fn component_summary_projection_handbuilt_cases() {
    let obs = |component: usize, pool_ids: &[&str], workers: i64, free: i64, partial: bool| {
        LaneSummaryObservation {
            component,
            pool_ids: pool_ids.iter().map(|s| (*s).to_string()).collect(),
            summary: LaneSummary {
                reported: true,
                workers: Some(workers),
                free_slots: free,
                partial,
                queue_reported: false,
                queued: 0,
            },
        }
    };
    let base = ExternalVerifierPoolSnapshot {
        sources_total: 2,
        sources_reported: 2,
        distinct_sources_reported: 2,
        merge_component_count: 2,
        ..Default::default()
    };

    // Two proven independent components (different explicit pool_ids): sum.
    let mut p = base.clone();
    p.lane_summaries.insert(
        "L1".into(),
        vec![
            obs(0, &["pool-a"], 2, 4, false),
            obs(1, &["pool-b"], 2, 4, false),
        ],
    );
    let lanes = lanes_only(Some(&p));
    assert_eq!(lanes["L1"]["workers"], 4);
    assert_eq!(lanes["L1"]["free_slots"], 8);
    assert_eq!(lanes["L1"]["partial"], false);
    assert_eq!(lanes["L1"]["free_slots_reported"], true);

    // Same component (two observations tagged with component 0, both reported):
    // deduplicate capacity summary -> 2 workers / 4 free slots, NOT summed.
    let mut p_same = base.clone();
    p_same.merge_component_count = 1;
    p_same.lane_summaries.insert(
        "L1".into(),
        vec![
            obs(0, &["pool-a"], 2, 4, false),
            obs(0, &["pool-a"], 2, 4, false),
        ],
    );
    let lanes_same = lanes_only(Some(&p_same));
    assert_eq!(lanes_same["L1"]["workers"], 2);
    assert_eq!(lanes_same["L1"]["free_slots"], 4);
    assert_eq!(lanes_same["L1"]["partial"], false);
    assert_eq!(lanes_same["L1"]["free_slots_reported"], true);

    // One source in component 0 omitted the summary -> incomplete coverage.
    let mut p_cov = p_same.clone();
    p_cov
        .lane_summaries
        .insert("L1".into(), vec![obs(0, &["pool-a"], 2, 4, false)]);
    let lanes_cov = lanes_only(Some(&p_cov));
    assert_eq!(lanes_cov["L1"]["partial"], true);
    assert_eq!(lanes_cov["L1"]["free_slots_reported"], false);

    // Unproven independence (missing pool_id): conservative partial, never complete.
    let mut p_unproven = base.clone();
    p_unproven.lane_summaries.insert(
        "L1".into(),
        vec![obs(0, &[], 2, 4, false), obs(1, &[], 2, 4, false)],
    );
    let lanes_u = lanes_only(Some(&p_unproven));
    assert_eq!(lanes_u["L1"]["partial"], true);
    assert_eq!(lanes_u["L1"]["free_slots_reported"], false);

    // capacity_partial propagates to lane partial even with complete summary.
    let mut p_cp = base.clone();
    p_cp.capacity_partial = true;
    p_cp.lane_summaries.insert(
        "L1".into(),
        vec![
            obs(0, &["pool-a"], 2, 4, false),
            obs(1, &["pool-b"], 2, 4, false),
        ],
    );
    let (cap, st) = project(ProjectArgs {
        pool: Some(&p_cp),
        pool_configured: true,
        sources_total: 2,
        now: 1_700_000_000.0,
    });
    assert_eq!(cap["L1"]["partial"], true);
    assert_eq!(cap["L1"]["free_slots_reported"], false);
    assert_eq!(st["partial"], true);
    assert_eq!(st["complete"], false);
}
