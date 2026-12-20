//! Projections for `GET /api/verifiers` and `GET /api/admin/overview` (#1003).
//!
//! Built-in verifier tables (`verifier_workers`, `verification_jobs`, ...) were
//! retired in migration 0026 (#1018) when verification moved to the independent
//! `ProofMesh-Verifier` repository. These projections preserve the stable JSON
//! wire contracts with empty worker/job pools.

use super::{redact, schedule, LiveService, LiveSnapshot};
use pm_data::SystemRepository;
use pm_domain::{BroadcastOverviewRaw, DomainError};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

const JOB_STATUSES: [&str; 8] = [
    "QUEUED",
    "CLAIMED",
    "DONE",
    "FAILED",
    "FAILED_ENV",
    "FAILED_RESOURCE",
    "FAILED_TRANSPORT",
    "EXPIRED",
];

const CAPACITY_LANES: [&str; 7] = [
    "L1",
    "L2",
    "AXIOMS",
    "L1_MATHLIB",
    "BUILD_L1",
    "BUILD_L2",
    "CERTIFICATE",
];

/// Fields exposed per worker inside `GET /api/admin/overview` (`live.workers`).
/// Hardware fields (`hardware`, `hardware_at`) are intentionally excluded to
/// match `proofmesh-web`'s `AdminWorker` contract.
const ADMIN_WORKER_FIELDS: [&str; 16] = [
    "worker_id",
    "member_id",
    "status",
    "trusted",
    "participant_shared_drafts",
    "active_jobs",
    "max_concurrency",
    "worker_version",
    "health_status",
    "last_selfcheck",
    "selfcheck_due_at",
    "cooldown_reason",
    "cooldown_until",
    "cooldown_note",
    "capability_health",
    "probe_pending",
];

fn zero_jobs() -> BTreeMap<&'static str, i64> {
    JOB_STATUSES.into_iter().map(|status| (status, 0)).collect()
}

fn zero_capacity() -> Value {
    let mut capacity = Map::new();
    for lane in CAPACITY_LANES {
        capacity.insert(
            lane.into(),
            json!({"workers": 0, "free_slots": 0, "queued": 0}),
        );
    }
    Value::Object(capacity)
}

/// Build the post-0026 empty `online.verifiers` summary block for
/// `GET /api/cluster/live`.
pub(super) fn empty_live_verifiers_summary(
    mode: &str,
    backend: &str,
    include_build_details: bool,
) -> Value {
    let mut summary = json!({
        "online_workers": 0,
        "total_workers": 0,
        "busy_slots": 0,
        "total_slots": 0,
        "verifier_mode": mode,
        "backend": backend,
        "jobs": zero_jobs(),
        "capacity": zero_capacity(),
        "capacity_alerts": [],
        "attempt_classes": {},
        "module_builds": {},
        "quorum_conflicts": 0,
        "queue_metrics": {"by_class": {}, "by_worker": {}, "by_member": {}},
        "queued": {"count": 0, "max_wait_ms": null},
        "queue_wait_ms": {"p50": null, "p95": null, "max": null},
        "worker_attempt_ms": {"samples": 0, "p50": null, "p95": null},
    });
    if include_build_details {
        summary["build_details"] = json!([]);
    }
    summary
}

/// Build the `GET /api/verifiers` snapshot matching `proofmesh-web`'s
/// `VerifierPool` contract after built-in verifier table retirement.
pub(super) fn project_verifier_pool<R, S: SystemRepository>(
    svc: &LiveService<R, S>,
) -> Result<LiveSnapshot, DomainError> {
    let runtime = svc.runtime()?;
    let mut payload = json!({
        "verifier_mode": runtime.verifier_mode,
        "backend": runtime.backend,
        "jobs": zero_jobs(),
        "workers": [],
        "capacity": zero_capacity(),
        "capacity_alerts": [],
        "attempt_classes": {},
        "module_builds": {},
        "quorum_conflicts": 0,
        "queue_metrics": {"by_class": {}, "by_worker": {}, "by_member": {}},
        "queued": {"count": 0, "max_wait_ms": null},
        "queue_wait_ms": {"p50": null, "p95": null, "max": null},
        "worker_attempt_ms": {"samples": 0, "p50": null, "p95": null},
    });
    redact(&mut payload, &svc.secrets);
    let etag = verifiers_etag(&payload);
    Ok(LiveSnapshot { payload, etag })
}

/// Stable weak ETag for `GET /api/verifiers`, stripping wall-clock-sensitive
/// heartbeat timestamps and queued wait age so idle polls hit `304 Not Modified`.
pub fn verifiers_etag(payload: &Value) -> String {
    let mut state = payload.clone();
    if let Some(workers) = state.get_mut("workers").and_then(Value::as_array_mut) {
        for worker in workers.iter_mut().filter_map(Value::as_object_mut) {
            worker.remove("last_heartbeat_at");
        }
    }
    if let Some(queued) = state.get_mut("queued") {
        *queued = json!({"count": queued["count"]});
    }
    let mut encoded = String::new();
    super::snapshot::python_json(&json!([false, state]), &mut encoded);
    format!("W/\"{}\"", hex::encode(Sha256::digest(encoded.as_bytes())))
}

/// Extract `AdminOverview.live` from a private cluster live snapshot,
/// preserving only non-hardware admin worker metadata.
pub(super) fn project_admin_live(live: &Value, verifier_mode: &str) -> Value {
    let online = &live["online"];
    let mut metrics = json!({
        "runtime": live["runtime"],
        "outcomes": live["outcomes"],
        "alerts": live["alerts"],
        "online": {
            "total_nodes": online["total_nodes"],
            "role_counts": online["role_counts"],
            "planners": online["planners"]["count"],
            "provers": online["provers"]["count"],
            "verifiers": online["verifiers"],
        },
    });
    if verifier_mode == "remote" {
        let workers: Vec<Value> = live["leaderboards"]["verifiers"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .map(|worker| {
                        let mut out = Map::new();
                        for field in ADMIN_WORKER_FIELDS {
                            if let Some(val) = worker.get(field) {
                                out.insert(field.into(), val.clone());
                            }
                        }
                        Value::Object(out)
                    })
                    .collect()
            })
            .unwrap_or_default();
        metrics["workers"] = Value::Array(workers);
    }
    metrics
}

/// Project `BroadcastOverviewRaw` into `AdminOverview.broadcasts` and scrub any
/// configured credentials from notice bodies or lease holders.
pub(super) fn project_broadcasts_overview(raw: BroadcastOverviewRaw, secrets: &[String]) -> Value {
    let notices: Vec<Value> = raw
        .notices
        .into_iter()
        .map(|n| {
            json!({
                "id": n.id,
                "publisher": n.publisher,
                "request_key": n.request_key,
                "audience": n.audience,
                "body": n.body,
                "level": n.level,
                "public": n.public,
                "action": n.action,
                "task_id": n.task_id,
                "created_at": n.created_at,
                "starts_at": n.starts_at,
                "expires_at": n.expires_at,
                "deadline": n.deadline,
                "revoked_at": n.revoked_at,
                "revoked_by": n.revoked_by,
                "delivered": n.delivered,
                "acknowledged": n.acknowledged,
            })
        })
        .collect();
    let leases: Vec<Value> = raw
        .leases
        .into_iter()
        .map(|lease| {
            json!({
                "queue": lease.queue,
                "holder": lease.holder,
                "expires_at": lease.expires_at,
            })
        })
        .collect();
    let mut payload = json!({
        "schedule": schedule(&raw.schedule),
        "notices": notices,
        "leases": leases,
    });
    redact(&mut payload, secrets);
    payload
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifiers_etag_ignores_heartbeat_timestamp_and_wait_age() {
        let a = json!({
            "verifier_mode": "remote",
            "jobs": {"QUEUED": 1},
            "queued": {"count": 1, "max_wait_ms": 120.5},
            "workers": [{"worker_id": "w1", "status": "ONLINE", "last_heartbeat_at": 100.0}],
        });
        let b = json!({
            "verifier_mode": "remote",
            "jobs": {"QUEUED": 1},
            "queued": {"count": 1, "max_wait_ms": 999.9},
            "workers": [{"worker_id": "w1", "status": "ONLINE", "last_heartbeat_at": 150.0}],
        });
        let c = json!({
            "verifier_mode": "remote",
            "jobs": {"QUEUED": 2},
            "queued": {"count": 2, "max_wait_ms": 999.9},
            "workers": [{"worker_id": "w1", "status": "ONLINE", "last_heartbeat_at": 150.0}],
        });
        assert_eq!(verifiers_etag(&a), verifiers_etag(&b));
        assert_ne!(verifiers_etag(&a), verifiers_etag(&c));
    }

    #[test]
    fn project_admin_live_excludes_hardware_fields_from_workers() {
        let live = json!({
            "runtime": {"version": "3.3.0"},
            "outcomes": {"tasks_total": 1},
            "alerts": [],
            "online": {
                "total_nodes": 2,
                "role_counts": {"planner": 0, "prover": 1, "verifier": 1, "researcher": 0},
                "planners": {"count": 0, "members": []},
                "provers": {"count": 1, "members": []},
                "verifiers": {"online_workers": 1},
            },
            "leaderboards": {
                "verifiers": [{
                    "worker_id": "w1",
                    "member_id": "Ada",
                    "status": "ONLINE",
                    "trusted": true,
                    "participant_shared_drafts": false,
                    "active_jobs": 1,
                    "max_concurrency": 4,
                    "worker_version": "3.3.0",
                    "health_status": "HEALTHY",
                    "probe_pending": false,
                    "hardware": {"cpu": {"logical_cores": 32}},
                    "hardware_at": 1700000000.0,
                }]
            }
        });
        let admin_live = project_admin_live(&live, "remote");
        let workers = admin_live["workers"].as_array().unwrap();
        assert_eq!(workers.len(), 1);
        assert_eq!(workers[0]["worker_id"], "w1");
        assert_eq!(workers[0]["member_id"], "Ada");
        assert!(workers[0].get("hardware").is_none());
        assert!(workers[0].get("hardware_at").is_none());
        assert_eq!(admin_live["online"]["provers"], 1);
    }
}
