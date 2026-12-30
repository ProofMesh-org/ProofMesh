//! Per-lane telemetry from the already deduplicated worker snapshot.
//! This projection grants no permissions and does not select workers for jobs.
use super::ExternalVerifierPoolSnapshot;
use crate::verifier::lanes::{capacity_lane_for_capability, CAPACITY_LANES as LANES};
use serde_json::{json, Map, Value};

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
        return capability.as_str().and_then(capacity_lane_for_capability) == Some(lane);
    }
    draft_lane && worker["participant_shared_drafts"] == true
}

fn worker_free_slots(row: &Value, lane: &str) -> i64 {
    let slots = row["max_concurrency"].as_i64().unwrap_or(0).max(0);
    let active = row["active_jobs"].as_i64().unwrap_or(slots).max(0);
    let remaining = (slots - active).max(0);
    // The server has already deducted live leases from all availability
    // fields. Older servers may only report the shared count or the ceiling.
    let shared = row["available_slots"]
        .as_i64()
        .unwrap_or(remaining)
        .clamp(0, remaining);
    let field = if lane == "L1_MATHLIB" {
        "available_draft_slots"
    } else {
        "available_trusted_slots"
    };
    row[field].as_i64().unwrap_or(shared).clamp(0, shared)
}

/// Sum each shared worker once per queue. Per-capability totals overlap,
/// and legacy ceilings cannot tell us whether formal work is admissible.
pub(super) fn available_by_queue(pool: &ExternalVerifierPoolSnapshot) -> Option<(i64, i64)> {
    // Probing workers are included in the server's online count but cannot
    // take jobs. Check the inventory before selecting dispatchable rows.
    if pool.workers.is_empty() || pool.workers.len() < pool.total_workers.max(pool.online_workers) {
        return None;
    }
    let mut trusted = 0i64;
    let mut draft = 0i64;
    for row in &pool.workers {
        if row["status"] != "ONLINE"
            || row["quarantined"] == true
            || row["ready"] == false
            || row["probe_pending"] == true
        {
            continue;
        }
        if row["worker_id"].as_str()?.is_empty()
            || row["available_trusted_slots"].as_i64()? < 0
            || row["available_draft_slots"].as_i64()? < 0
        {
            return None;
        }
        if row["trusted"] == true && row["trusted_dispatch"] != false {
            trusted = trusted.checked_add(worker_free_slots(row, "L1"))?;
        }
        draft = draft.checked_add(worker_free_slots(row, "L1_MATHLIB"))?;
    }
    Some((trusted, draft))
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
            workers += 1;
            free_slots = free_slots.saturating_add(worker_free_slots(row, lane));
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
            queued_jobs: 7,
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
        let lanes = project(Some(&pool));
        assert_eq!(lanes["L1"]["reported"], true);
        assert_eq!(lanes["L1"]["workers"], 2);
        assert_eq!(lanes["L1"]["free_slots"], 0);
        assert_eq!(lanes["L1_MATHLIB"]["free_slots"], 2);
        assert_eq!(lanes["L2"]["free_slots"], 1);
        assert_eq!(lanes["AXIOMS"]["reported"], false);

        // After the trusted job finishes, one of the same slots can take
        // either class. The physical ceiling is still four.
        let shared = &mut pool.workers[0];
        shared["active_jobs"] = json!(0);
        shared["available_trusted_slots"] = json!(1);
        let live = live_verifiers_summary("remote", "lean", false, Some(&pool));
        assert_eq!(live["capacity"]["L1"]["free_slots"], 1);
        assert_eq!(live["capacity"]["L1_MATHLIB"]["free_slots"], 2);
    }

    #[test]
    fn legacy_shared_counts_bound_free_slots_without_double_subtraction() {
        let mut row = json!({"max_concurrency": 4, "active_jobs": 1});
        assert_eq!(worker_free_slots(&row, "L1"), 3);
        row["available_slots"] = json!(2);
        assert_eq!(worker_free_slots(&row, "L1"), 2);
        row["available_slots"] = json!(0);
        assert_eq!(worker_free_slots(&row, "L1"), 0);
        row["available_slots"] = json!(9);
        assert_eq!(worker_free_slots(&row, "L1"), 3);
        row["available_trusted_slots"] = json!(-1);
        assert_eq!(worker_free_slots(&row, "L1"), 0);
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
