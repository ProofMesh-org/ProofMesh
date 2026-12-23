//! Per-lane telemetry from the already deduplicated worker snapshot.
//! This projection grants no permissions and does not select workers for jobs.
use super::ExternalVerifierPoolSnapshot;
use serde_json::{json, Map, Value};

const LANES: [&str; 7] = [
    "L1",
    "L2",
    "AXIOMS",
    "L1_MATHLIB",
    "BUILD_L1",
    "BUILD_L2",
    "CERTIFICATE",
];

fn supports(worker: &Value, lane: &str) -> bool {
    let draft_lane = matches!(lane, "L1" | "L1_MATHLIB");
    if !draft_lane && worker["trusted"] != true {
        return false;
    }
    // An explicit list takes precedence, including an empty or unknown list.
    if let Some(kinds) = worker
        .get("effective_kinds")
        .or_else(|| worker.pointer("/capabilities/effective_kinds"))
    {
        return kinds
            .as_array()
            .is_some_and(|kinds| kinds.iter().any(|kind| kind == lane));
    }
    if let Some(capability) = worker.get("capability") {
        return match capability.as_str() {
            Some("lean4:l1" | "lean4:l1-glue") => lane == "L1",
            Some("lean4:l2") => lane == "L2",
            Some("lean4:axioms") => lane == "AXIOMS",
            Some("lean4:certificate") => lane == "CERTIFICATE",
            // lean4:module-build does not distinguish BUILD_L1 from BUILD_L2.
            _ => false,
        };
    }
    draft_lane && worker["participant_shared_drafts"] == true
}

pub(super) fn project(pool: Option<&ExternalVerifierPoolSnapshot>) -> Value {
    let rows = pool.map_or(&[][..], |p| p.workers.as_slice());
    let mut capacity = Map::new();
    for lane in LANES {
        let mut reported = false;
        let mut workers = 0usize;
        let mut free_slots = 0i64;
        for row in rows {
            if !row["worker_id"].as_str().is_some_and(|id| !id.is_empty())
                || row["quarantined"] == true
                || row["status"] == "QUARANTINED"
                || !supports(row, lane)
            {
                continue;
            }
            reported = true;
            if row["status"] != "ONLINE" || row["ready"] == false || row["probe_pending"] == true {
                continue;
            }
            let slots = row["max_concurrency"].as_i64().unwrap_or(0).max(0);
            let active = row["active_jobs"].as_i64().unwrap_or(slots).max(0);
            workers += 1;
            free_slots = free_slots.saturating_add((slots - active).max(0));
        }
        // Both upstreams expose a pool-wide queue only. Keep the numeric
        // compatibility slot, never multiply a shared queue across lanes.
        capacity.insert(
            lane.into(),
            json!({
                "reported": reported, "workers": workers, "free_slots": free_slots,
                "queue_reported": false, "queued": 0,
            }),
        );
    }
    Value::Object(capacity)
}

#[cfg(test)]
mod tests {
    use super::super::{live_verifiers_summary, normalize_worker_row};
    use super::*;

    #[test]
    fn unknown_capacity_does_not_copy_pool_totals_or_shared_queue() {
        let pool = ExternalVerifierPoolSnapshot {
            online_workers: 3,
            total_slots: 10,
            queued_draft_jobs: 7,
            ..Default::default()
        };
        let live = live_verifiers_summary("remote", "lean", false, Some(&pool));
        assert_eq!(live["total_slots"], 10);
        assert_eq!(live["queued"]["count"], 7);
        assert_eq!(live["jobs"]["QUEUED"], 7);
        assert_eq!(live["capacity"], project(None));
        for lane in LANES {
            assert_eq!(
                live["capacity"][lane],
                json!({
                    "reported": false, "workers": 0, "free_slots": 0, "queued": 0, "queue_reported": false,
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
        let lanes = project(Some(&pool));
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
        }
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
            json!({"trusted":true,"effective_kinds":["BUILD_L1"]}),
        ] {
            pool.workers.push(normalize_worker_row(&raw, false));
        }
        assert_eq!(project(Some(&pool)), project(None));
    }
}
