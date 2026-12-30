//! Real PMEV #45 (`ba581fae`, merge into Edge-Verifier `dev`) `/v1/stats` contract tests.

use super::*;
use crate::live::import_evidence::extract_worker_import_states;
use crate::live::WorkerImportState;
use crate::workbench::ImportEvidence;

fn pmev_45_docs_stats_v1_literal() -> Value {
    serde_json::from_str(
        r#"{
  "online_workers": 1,
  "total_workers": 1,
  "trusted_workers": 1,
  "draft_workers": 1,
  "quarantined_workers": 0,
  "busy_slots": 1,
  "total_slots": 4,
  "max_concurrency": 4,
  "available_slots": 3,
  "available_trusted_slots": 3,
  "available_draft_slots": 3,
  "capacity_partial": false,
  "queued_jobs": 3,
  "queued_trusted_jobs": 2,
  "queued_draft_jobs": 1,
  "leased_jobs": 1,
  "jobs_reported": false,
  "historical_counters": "uncollected",
  "workers_truncated": false,
  "worker_details_total": 1,
  "worker_details_returned": 1,
  "worker_details_truncated": false,
  "lanes": [
    {
      "lane_id": "L1",
      "formal_queued": 1,
      "formal_leased": 1,
      "draft_queued": 1,
      "draft_leased": 0,
      "active_jobs": 1
    },
    {
      "lane_id": "AXIOMS",
      "formal_queued": 1,
      "formal_leased": 0,
      "draft_queued": 0,
      "draft_leased": 0,
      "active_jobs": 0
    }
  ],
  "workers": [
    {
      "worker_id": "edge-0123456789ab",
      "member_id": "member-example",
      "display_name": "example-worker",
      "worker_version": "pmev-0.4.0",
      "status": "ONLINE",
      "health_status": "HEALTHY",
      "ready": true,
      "probe_pending": false,
      "trusted": true,
      "mathlib": false,
      "participant_shared_drafts": true,
      "capability": "lean4:l1",
      "environment_id": "env-v1",
      "active_jobs": 1,
      "configured_slots": 4,
      "max_concurrency": 4,
      "available_slots": 3,
      "available_trusted_slots": 3,
      "available_draft_slots": 3,
      "effective_kinds": [
        "L1",
        "L1_MATHLIB",
        "L1_DRAFT"
      ],
      "capacity_reason": "ok",
      "capacity_expires_at": 1767000030,
      "jobs_reported": false,
      "historical_counters": "uncollected",
      "canary_passed": 0,
      "canary_failed": 0,
      "quarantined": false,
      "last_seen": 1767000000
    }
  ]
}"#,
    )
    .expect("valid PMEV #45 stats-v1 sample")
}

#[tokio::test]
async fn pmev_45_docs_stats_v1_sample_exact_and_host_projection() {
    let fixture: Value = serde_json::from_str(FIXTURE_JSON).unwrap();
    let scenario = scenario_by_name(&fixture, "pmev_45_stats_v1_real_sample");
    let sample = pmev_45_docs_stats_v1_literal();
    // Fixture scenario embeds the exact upstream `ba581fae:docs/stats-v1.json`.
    assert_eq!(scenario["sources"][0]["body"], sample);

    let (client, pool) = fetch_trusted_with_client(&[sample]).await;
    assert_eq!(pool.online_workers, 1);
    assert_eq!(pool.total_workers, 1);
    assert_eq!(pool.busy_slots, 1);
    assert_eq!(pool.total_slots, 4);
    assert_eq!(pool.queued_jobs, 3);
    assert_eq!(pool.queue_split, Some((2, 1)));
    assert_eq!(pool.leased_jobs, 1);
    assert!(!pool.jobs_reported);
    assert!(!pool.details_truncated);
    assert!(!pool.capacity_partial);
    assert!(!pool.telemetry_partial);
    assert!(
        pool.lane_summaries.is_empty(),
        "lanes[] must NEVER populate lane_summaries"
    );

    let row = &pool.workers[0];
    assert_eq!(row["worker_id"], "edge-0123456789ab");
    assert_eq!(row["mathlib"], false);
    assert_eq!(
        row["effective_kinds"],
        json!(["L1", "L1_MATHLIB", "L1_DRAFT"])
    );
    assert_eq!(row["jobs_reported"], false);
    assert_eq!(row["max_concurrency_reported"], true);
    assert_eq!(row["available_trusted_slots"], 3);
    assert_eq!(row["available_draft_slots"], 3);
    assert_eq!(row["historical_counters"], "uncollected");

    // Import evidence respects explicit `mathlib: false` (PMEV does not attest).
    assert_eq!(
        extract_worker_import_states(&pool.workers),
        vec![WorkerImportState {
            mathlib: false,
            modules: BTreeSet::new(),
        }]
    );
    let task = pm_domain::TaskSummaryRecord::default();
    assert!(
        !client
            .import_evidence()
            .check(&task, &BTreeSet::from(["Mathlib"]))
            .environment_ready
    );

    let svc = LiveService::new(
        (),
        pm_data::MockSystemRepository::new(runtime_info()),
        &StaticTokenConfig::default(),
        TierConfig::default(),
    );
    let v = project_verifier_pool(&svc, Some(&pool), true, 1, 1_700_000_100.0)
        .unwrap()
        .payload;
    assert_eq!(v["queued_trusted_jobs"], 2);
    assert_eq!(v["queued_draft_jobs"], 1);
    assert_eq!(v["jobs"]["QUEUED"], 3);
    assert_eq!(v["queued"]["count"], 3);
    assert_eq!(v["available_trusted_slots"], 3);
    assert_eq!(v["available_draft_slots"], 3);
    assert_eq!(v["jobs_reported"], false);
    // `lanes[]` queue counts never leak into lane `queue_reported`/`queued`.
    assert_eq!(
        v["capacity"]["L1"],
        json!({
            "reported": true, "workers": 1, "free_slots": 3,
            "queue_reported": false, "queued": 0,
            "partial": false, "free_slots_reported": true,
        })
    );
    assert_eq!(v["capacity"]["L1_MATHLIB"]["free_slots"], 3);
    assert_eq!(v["capacity"]["L1_MATHLIB"]["reported"], true);
    assert_eq!(v["capacity"]["AXIOMS"]["reported"], false);
    assert_eq!(v["capacity_status"]["complete"], true);
}

#[tokio::test]
async fn pmev_45_lanes_queue_crosscheck_and_malformed_lanes_lenient() {
    let base = pmev_45_docs_stats_v1_literal();

    // A) Mutate top-level queue while leaving lanes[] unchanged -> contradiction
    // between pool `queued_trusted_jobs` and all-lane `lanes[]` -> unsafe split.
    let mut inconsistent = base.clone();
    inconsistent["queued_trusted_jobs"] = json!(5);
    inconsistent["queued_jobs"] = json!(6);
    let (_client_a, pool_a) = fetch_trusted_with_client(&[inconsistent]).await;
    assert_eq!(pool_a.sources_reported, 1);
    assert_eq!(pool_a.sources_unavailable, 0);
    assert_eq!(pool_a.queue_split, None);
    assert!(pool_a.telemetry_partial);
    assert_eq!(pool_a.workers.len(), 1);
    assert!(pool_a.lane_summaries.is_empty());

    // B) Malformed `lanes` shapes never reject source or clear import evidence.
    for bad_lanes in [
        json!("L1"),
        json!({"L1": 1}),
        json!([{"lane_id": "L1", "formal_queued": "many"}]),
        json!([{"formal_queued": 1, "draft_queued": 0}]),
        json!([{"lane_id": "L1", "formal_queued": -1, "draft_queued": 0}]),
    ] {
        let mut b = base.clone();
        b["lanes"] = bad_lanes.clone();
        b["workers"][0]["mathlib"] = json!(true);
        let (client, pool) = fetch_trusted_with_client(&[b]).await;
        assert_eq!(
            pool.sources_reported, 1,
            "bad lanes {bad_lanes} keeps source"
        );
        assert_eq!(pool.sources_unavailable, 0);
        assert_eq!(pool.workers.len(), 1);
        assert!(pool.telemetry_partial);
        assert!(pool.lane_summaries.is_empty());
        let task = pm_domain::TaskSummaryRecord::default();
        assert!(
            client
                .import_evidence()
                .check(&task, &BTreeSet::from(["Mathlib"]))
                .environment_ready
        );
        let (_, st) = capacity::project(capacity::ProjectArgs {
            pool: Some(&pool),
            pool_configured: true,
            sources_total: 1,
            now: 1_700_000_100.0,
        });
        assert_eq!(st["partial"], true);
        assert_eq!(st["complete"], false);
    }
}

#[tokio::test]
async fn pmev_45_expired_drain_and_formal_limit_worker_rows() {
    let now = 1_700_000_100.0;
    let body = json!({
        "online_workers": 4, "total_workers": 4, "busy_slots": 2, "total_slots": 16,
        "capacity_partial": false, "workers_truncated": false,
        "jobs_reported": false, "historical_counters": "uncollected",
        "workers": [
            {
                "worker_id": "w-fresh", "trusted": true, "status": "ONLINE", "ready": true,
                "probe_pending": false, "quarantined": false, "mathlib": false,
                "effective_kinds": ["L1", "L1_MATHLIB"], "max_concurrency": 4, "active_jobs": 1,
                "available_slots": 3, "available_trusted_slots": 3, "available_draft_slots": 3,
                "capacity_reason": "ok", "capacity_expires_at": now + 30.0,
                "jobs_reported": false, "historical_counters": "uncollected",
            },
            {
                "worker_id": "w-exp-lagging", "trusted": true, "status": "ONLINE", "ready": true,
                "probe_pending": false, "quarantined": false, "mathlib": false,
                "effective_kinds": ["L1"], "max_concurrency": 4, "active_jobs": 0,
                "available_slots": 4, "available_trusted_slots": 4,
                "capacity_reason": "heartbeat_expired", "capacity_expires_at": now,
                "jobs_reported": false, "historical_counters": "uncollected",
            },
            {
                "worker_id": "w-drain", "trusted": true, "status": "ONLINE", "ready": true,
                "probe_pending": false, "quarantined": false, "mathlib": false,
                "effective_kinds": ["L1"], "max_concurrency": 4, "active_jobs": 0,
                "available_slots": 0, "available_trusted_slots": 0, "available_draft_slots": 0,
                "capacity_reason": "draining", "capacity_expires_at": now + 30.0,
                "jobs_reported": false, "historical_counters": "uncollected",
            },
            {
                "worker_id": "w-flimit", "trusted": true, "status": "ONLINE", "ready": true,
                "probe_pending": false, "quarantined": false, "mathlib": false,
                "effective_kinds": ["L1", "L1_MATHLIB"], "max_concurrency": 4, "active_jobs": 2,
                "available_slots": 2, "available_trusted_slots": 0, "available_draft_slots": 2,
                "capacity_reason": "formal_limited", "capacity_expires_at": now + 30.0,
                "jobs_reported": false, "historical_counters": "uncollected",
            }
        ],
    });
    let (_, pool) = fetch_trusted_with_client(&[body]).await;
    let (lanes, st) = capacity::project(capacity::ProjectArgs {
        pool: Some(&pool),
        pool_configured: true,
        sources_total: 1,
        now,
    });
    assert_eq!(lanes["L1"]["reported"], true);
    assert_eq!(
        lanes["L1"]["workers"], 3,
        "expired lease excluded from L1 workers"
    );
    assert_eq!(
        lanes["L1"]["free_slots"], 3,
        "draining and formal_limited add 0"
    );
    assert_eq!(lanes["L1"]["free_slots_reported"], true);
    assert_eq!(lanes["L1_MATHLIB"]["workers"], 2);
    assert_eq!(lanes["L1_MATHLIB"]["free_slots"], 5);
    assert_eq!(st["complete"], true);
}
