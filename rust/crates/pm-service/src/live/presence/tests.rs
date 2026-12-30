use super::*;
use crate::auth::StaticTokenConfig;
use crate::live::tiers::TierConfig;
use crate::presence::{PresenceActivity, PresenceTracker};
use pm_domain::ActiveLeaseRecord;
use std::sync::Arc;

fn win(now: f64) -> Window {
    Window {
        now,
        started: now,
        seconds: 300.0,
        public: true,
        tasks_summary: false,
        leaderboards: false,
        viewer_member: None,
        admin: false,
    }
}

fn svc_with(tracker: Arc<PresenceTracker>) -> LiveService<(), ()> {
    LiveService::new(
        (),
        (),
        &StaticTokenConfig {
            public_dashboard: true,
            ..Default::default()
        },
        TierConfig::default(),
    )
    .with_presence_tracker(tracker)
}

fn act(action: &str, prover: bool, work: bool) -> PresenceActivity<'_> {
    PresenceActivity {
        action,
        is_prover: prover,
        substantive_work: work,
        harness: None,
        model_id: None,
    }
}

fn row<'a>(summary: &'a Value, member: &str) -> Option<&'a Value> {
    summary["members"]
        .as_array()?
        .iter()
        .find(|m| m["member"].as_str() == Some(member))
}

fn lease(node_id: &str, member: &str, last_seen: Option<f64>, exp: f64) -> ActiveLeaseRecord {
    ActiveLeaseRecord {
        node_id: node_id.into(),
        task_id: "t1".into(),
        claimed_by: Some(format!("{member}:1")),
        model_id: "m".into(),
        model_family: None,
        harness: Some("cli".into()),
        lease_expires_at: exp,
        lease_epoch: 1,
        member_key: Some(member.into()),
        last_seen_at: last_seen,
        last_action: "claim_node".into(),
    }
}

#[test]
fn s_w_only_projection_working_between_ttl_and_w_removed_at_w() {
    let tracker = Arc::new(PresenceTracker::default());
    let t0 = 10_000.0;
    tracker.record("Solo", &act("claim_node", true, true), t0);
    let svc = svc_with(tracker);
    let raw = ClusterLiveRaw::default();

    for now in [t0 + 180.0, t0 + 181.0, t0 + 299.999] {
        let (summary, keys) = provers_summary(&svc, &raw, &win(now));
        assert_eq!(summary["count"], 1, "now={now}");
        assert_eq!(summary["working_count"], 1, "now={now}");
        assert_eq!(summary["connected_count"], 0, "now={now}");
        assert_eq!(keys.len(), 1);
        let r = row(&summary, "Solo").expect("Solo in S_W-only");
        assert_eq!(r["state"], "working");
        assert_eq!(r["last_seen_at"], t0);
        assert_eq!(r["active_leased_nodes"], 0);
        assert_eq!(r["leased_nodes"], 0);
    }

    // Exact W boundary (t0 + 300): S_W expires, no lease and no H -> removed.
    let (summary, keys) = provers_summary(&svc, &raw, &win(t0 + 300.0));
    assert_eq!(summary["count"], 0);
    assert_eq!(summary["working_count"], 0);
    assert_eq!(summary["connected_count"], 0);
    assert_eq!(summary["members"], json!([]));
    assert!(keys.is_empty());
}

#[test]
fn last_seen_at_null_only_when_all_sources_none_and_lease_counts_dedup() {
    let tracker = Arc::new(PresenceTracker::default());
    let now = 20_000.0;
    tracker.record("PingOnly", &act("ping", true, false), now - 10.0);
    let svc = svc_with(tracker);
    let raw = ClusterLiveRaw {
        active_leases: vec![
            lease("n-ghost", "Ghost", None, now + 600.0),
            lease("n-a", "Dup", Some(now - 20.0), now + 600.0),
            lease("n-a", "Dup", None, now + 600.0),
            lease("n-b", "Dup", None, now + 600.0),
        ],
        ..Default::default()
    };

    let (summary, _) = provers_summary(&svc, &raw, &win(now));
    assert_eq!(summary["count"], 3);
    assert_eq!(summary["working_count"], 2);
    assert_eq!(summary["connected_count"], 1);

    // All three sources (PG member_presence, tracker, lease) have no timestamp -> null.
    let ghost = row(&summary, "Ghost").expect("Ghost lease member");
    assert_eq!(ghost["state"], "working");
    assert!(ghost["last_seen_at"].is_null(), "expected null: {ghost}");

    // Pure tracker ping member keeps numeric last_seen_at and connected.
    let ping_only = row(&summary, "PingOnly").expect("PingOnly");
    assert_eq!(ping_only["state"], "connected");
    assert_eq!(ping_only["last_seen_at"], now - 10.0);

    // Duplicate node_id: legacy `leased_nodes` counts rows (3), while
    // member `active_leased_nodes` dedups by node_id (2); lease timestamp used.
    let dup = row(&summary, "Dup").expect("Dup member");
    assert_eq!(dup["leased_nodes"], 3);
    assert_eq!(dup["active_leased_nodes"], 2);
    assert_eq!(dup["last_seen_at"], now - 20.0);
    // Top-level summary `active_leased_nodes` keeps legacy total row count (4).
    assert_eq!(summary["active_leased_nodes"], 4);
}

#[test]
fn planner_only_ping_does_not_hide_prover_s_w_and_out_of_order_now_safe() {
    let tracker = Arc::new(PresenceTracker::default());
    let t0 = 30_000.0;
    tracker.record("Ada", &act("claim_node", true, true), t0);
    let svc = svc_with(tracker);

    // Same member's planner-only session pings later: inclusion for non-lease
    // members is `work_recent || prover_connected`, so her `S_W` is not hidden.
    svc.presence
        .record("Ada", &act("ping", false, false), t0 + 5.0);
    // A pure planner-only other member stays excluded from provers.
    svc.presence
        .record("PlanOnly", &act("ping", false, false), t0 + 5.0);

    let raw = ClusterLiveRaw::default();
    let (summary, _) = provers_summary(&svc, &raw, &win(t0 + 10.0));
    assert_eq!(summary["count"], 1);
    assert_eq!(summary["working_count"], 1);
    assert_eq!(summary["connected_count"], 0);
    assert_eq!(row(&summary, "Ada").unwrap()["state"], "working");
    assert!(row(&summary, "PlanOnly").is_none());

    // Out-of-order `now` < last_sweep_at / last_seen_at must not panic or evict Ada.
    let (older, _) = provers_summary(&svc, &raw, &win(t0 - 50.0));
    assert_eq!(row(&older, "Ada").unwrap()["state"], "working");
    // Still present after reading at older now, with unregressed last_work_at.
    let (after, _) = provers_summary(&svc, &raw, &win(t0 + 100.0));
    assert_eq!(row(&after, "Ada").unwrap()["state"], "working");
    let snap = svc
        .presence
        .active(t0 + 100.0)
        .into_iter()
        .find(|e| e.member_key == "Ada")
        .unwrap();
    assert_eq!(snap.last_work_at, Some(t0));
    assert_eq!(snap.last_seen_at, t0 + 5.0);
}

#[test]
fn planner_heartbeats_expire_from_provers_after_w_then_prover_ping_reconnects() {
    let tracker = Arc::new(PresenceTracker::default());
    let t0 = 60_000.0;
    tracker.record("Ada", &act("search_verified_lemmas", true, true), t0);
    let svc = svc_with(tracker.clone());
    let raw = ClusterLiveRaw::default();

    // Only planner-only heartbeats after the initial Prover work.
    for offset in [60.0, 150.0, 240.0] {
        tracker.record("Ada", &act("ping", false, false), t0 + offset);
    }
    // Within W (300s): still `working` even though Prover TTL (180s) lapsed.
    let (in_w, _) = provers_summary(&svc, &raw, &win(t0 + 250.0));
    assert_eq!(in_w["count"], 1);
    assert_eq!(in_w["working_count"], 1);
    assert_eq!(in_w["connected_count"], 0);
    assert_eq!(row(&in_w, "Ada").unwrap()["state"], "working");

    // Past W with continued planner-only heartbeats: general tracker entry
    // stays alive (`connected = true`), yet neither S_W nor H holds -> removed.
    tracker.record("Ada", &act("ping", false, false), t0 + 290.0);
    tracker.record("Ada", &act("ping", false, false), t0 + 320.0);
    let tracked = tracker.active(t0 + 330.0);
    assert_eq!(tracked.len(), 1);
    assert!(tracked[0].connected);
    assert!(!tracked[0].work_recent);
    assert!(!tracked[0].prover_connected);
    let (past_w, keys) = provers_summary(&svc, &raw, &win(t0 + 330.0));
    assert_eq!(past_w["count"], 0);
    assert_eq!(past_w["working_count"], 0);
    assert_eq!(past_w["connected_count"], 0);
    assert_eq!(past_w["members"], json!([]));
    assert!(keys.is_empty());

    // A single Prover ping restores `connected` (not `working`).
    tracker.record("Ada", &act("ping", true, false), t0 + 340.0);
    let (reconnected, _) = provers_summary(&svc, &raw, &win(t0 + 341.0));
    assert_eq!(reconnected["count"], 1);
    assert_eq!(reconnected["connected_count"], 1);
    assert_eq!(reconnected["working_count"], 0);
    assert_eq!(row(&reconnected, "Ada").unwrap()["state"], "connected");

    // Pure planner-only member is never in provers even while planner-pinging.
    tracker.record("PlanOnly", &act("ping", false, false), t0 + 341.0);
    let (with_plan, _) = provers_summary(&svc, &raw, &win(t0 + 342.0));
    assert_eq!(with_plan["count"], 1);
    assert!(row(&with_plan, "PlanOnly").is_none());
}

#[test]
fn lease_only_ping_keeps_lease_last_action_and_etag_with_working_counts() {
    let tracker = Arc::new(PresenceTracker::default());
    let t0 = 40_000.0;
    let svc = svc_with(tracker.clone());
    let raw = ClusterLiveRaw {
        active_leases: vec![lease("n-lease", "Ada", None, t0 + 1_800.0)],
        ..Default::default()
    };

    // Lease-only baseline: no PG presence row, no live tracker entry.
    let (before, keys_before) = provers_summary(&svc, &raw, &win(t0 + 310.0));
    assert_eq!(before["count"], 1);
    assert_eq!(before["working_count"], 1);
    assert_eq!(before["connected_count"], 0);
    assert_eq!(keys_before.len(), 1);
    assert_eq!(row(&before, "Ada").unwrap()["last_action"], "claim_node");
    assert_eq!(row(&before, "Ada").unwrap()["state"], "working");
    let etag_of = |summary: &Value| {
        crate::live::snapshot_etag(&json!({"online": {"provers": summary}}), true)
    };
    let etag_before = etag_of(&before);

    // Fresh tracker entry created ONLY by a heartbeat ping.
    tracker.record("Ada", &act("ping", true, false), t0 + 320.0);
    assert_eq!(tracker.active(t0 + 320.0)[0].last_action, "ping");

    let (after, keys_after) = provers_summary(&svc, &raw, &win(t0 + 321.0));
    assert_eq!(after["count"], 1);
    assert_eq!(after["working_count"], 1);
    assert_eq!(after["connected_count"], 0);
    assert_eq!(keys_after, keys_before);
    let r = row(&after, "Ada").unwrap();
    assert_eq!(r["last_action"], "claim_node");
    assert_eq!(r["state"], "working");
    assert_eq!(r["last_seen_at"], t0 + 320.0);
    assert_eq!(r["active_leased_nodes"], 1);
    assert_eq!(etag_of(&after), etag_before);
}

#[test]
fn last_action_priority_pg_then_tracker_tool_then_lease_then_ping() {
    let tracker = Arc::new(PresenceTracker::default());
    let now = 50_000.0;
    tracker.record("ToolAct", &act("renew_lease", true, true), now - 5.0);
    tracker.record("PingLease", &act("ping", true, false), now - 5.0);
    tracker.record("PingEmptyLease", &act("ping", true, false), now - 5.0);
    tracker.record("PingNoLease", &act("ping", true, false), now - 5.0);
    tracker.record("PgFirst", &act("renew_lease", true, true), now - 5.0);
    let svc = svc_with(tracker);

    let pg_row = MemberPresenceRecord {
        member_key: "PgFirst".into(),
        role: "prover".into(),
        roles: vec!["prover".into()],
        harness: "cli".into(),
        model_id: "m".into(),
        last_seen_at: now - 1.0,
        last_action: "tools/list".into(),
    };
    let mut empty_lease = lease("n-e", "PingEmptyLease", None, now + 600.0);
    empty_lease.last_action = String::new();
    let raw = ClusterLiveRaw {
        presence: vec![pg_row],
        active_leases: vec![
            lease("n-t", "ToolAct", None, now + 600.0),
            lease("n-p", "PingLease", None, now + 600.0),
            empty_lease,
            lease("n-g", "PgFirst", None, now + 600.0),
        ],
        ..Default::default()
    };
    let (summary, _) = provers_summary(&svc, &raw, &win(now));
    assert_eq!(
        row(&summary, "PgFirst").unwrap()["last_action"],
        "tools/list"
    );
    assert_eq!(
        row(&summary, "ToolAct").unwrap()["last_action"],
        "renew_lease"
    );
    assert_eq!(
        row(&summary, "PingLease").unwrap()["last_action"],
        "claim_node"
    );
    assert_eq!(
        row(&summary, "PingEmptyLease").unwrap()["last_action"],
        "ping"
    );
    assert_eq!(row(&summary, "PingNoLease").unwrap()["last_action"], "ping");
}

#[test]
fn lease_last_seen_aggregates_max_across_all_unexpired_leases_in_any_order() {
    let now = 200.0;
    let svc = svc_with(Arc::new(PresenceTracker::default()));

    // Leading NULL lease must not mask another lease's timestamp; swapping
    // [a,b] / [b,a] must yield the same member last_seen_at = 120.
    let order_cases = [
        vec![
            lease("a", "Swap", None, now + 600.0),
            lease("b", "Swap", Some(120.0), now + 600.0),
        ],
        vec![
            lease("b", "Swap", Some(120.0), now + 600.0),
            lease("a", "Swap", None, now + 600.0),
        ],
    ];
    for leases in order_cases {
        let raw = ClusterLiveRaw {
            active_leases: leases,
            ..Default::default()
        };
        let (summary, _) = provers_summary(&svc, &raw, &win(now));
        let r = row(&summary, "Swap").expect("Swap lease member");
        assert_eq!(r["last_seen_at"], 120.0, "{r}");
        assert_eq!(r["last_action"], "claim_node");
        assert_eq!(r["state"], "working");
    }

    // Larger / None mix, with an expired lease that must be ignored.
    let mixed = |rev: bool| {
        let mut leases = vec![
            lease("a", "Mix", None, now + 600.0),
            lease("b", "Mix", Some(80.0), now + 600.0),
            lease("c", "Mix", Some(150.0), now + 600.0),
            lease("d", "Mix", None, now + 600.0),
            lease("e", "Mix", Some(120.0), now + 600.0),
            lease("z-exp", "Mix", Some(999.0), now - 1.0),
        ];
        if rev {
            leases.reverse();
        }
        leases
    };
    for rev in [false, true] {
        let raw = ClusterLiveRaw {
            active_leases: mixed(rev),
            ..Default::default()
        };
        let (summary, _) = provers_summary(&svc, &raw, &win(now));
        let r = row(&summary, "Mix").expect("Mix lease member");
        assert_eq!(r["last_seen_at"], 150.0, "rev={rev}: {r}");
    }

    // Only None timestamps across all sources -> null preserved.
    let raw = ClusterLiveRaw {
        active_leases: vec![
            lease("a", "NoneSeen", None, now + 600.0),
            lease("b", "NoneSeen", None, now + 600.0),
        ],
        ..Default::default()
    };
    let (summary, _) = provers_summary(&svc, &raw, &win(now));
    let r = row(&summary, "NoneSeen").expect("NoneSeen lease member");
    assert!(r["last_seen_at"].is_null(), "{r}");
}
