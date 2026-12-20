//! Projections for `GET /api/verifiers` and `GET /api/admin/overview` (#1003).

use super::{decimal_round, redact, schedule, scrub, LiveService, LiveSnapshot};
use pm_data::SystemRepository;
use pm_domain::{BroadcastOverviewRaw, DomainError, VerifierPoolRaw};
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

const INTERNAL_CAPABILITY_KEYS: [&str; 7] = [
    "selfcheck_certificate_image_id",
    "selfcheck_sandbox",
    "selfcheck_l2_toolchain",
    "selfcheck_l2_mathlib_rev",
    "selfcheck_l2_mathlib_available",
    "selfcheck_certificate",
    "selfcheck_instance",
];

const INVENTORY_ARRAY_KEYS: [&str; 6] = [
    "modules",
    "l2_modules",
    "certificate_modules",
    "module_builds",
    "l2_module_builds",
    "certificate_module_builds",
];

const CACHED_OVERLAY_PREVIEW_LIMIT: usize = 8;

/// Fields exposed per worker inside `GET /api/admin/overview` (`live.workers`).
/// Hardware fields (`hardware`, `hardware_at`) are intentionally excluded to
/// match `proofmesh-web`'s `AdminWorker` contract and `proofmesh/admin.py`.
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

/// Build the `GET /api/verifiers` snapshot matching `proofmesh-web` `VerifierPool`
/// and `proofmesh/verifier_pool.py::pool_snapshot`, with hardware visibility gated
/// to administrators and each worker's owning member.
pub(super) fn project_verifier_pool<R, S: SystemRepository>(
    svc: &LiveService<R, S>,
    raw: VerifierPoolRaw,
    now: f64,
    viewer_member: Option<&str>,
    admin: bool,
) -> Result<LiveSnapshot, DomainError> {
    let runtime = svc.runtime()?;
    let (mode, backend, stale) = raw.capacity.settings(
        &runtime.verifier_mode,
        &runtime.backend,
        svc.worker_stale_seconds,
    );
    let mut lanes = super::capacity::Capacity::new(&raw.capacity);
    let mut workers = Vec::with_capacity(raw.workers.len());

    for w in &raw.workers {
        let active = now - w.last_heartbeat_at <= stale;
        let raw_caps: Value = if w.capabilities_json.is_empty() {
            json!({})
        } else {
            serde_json::from_str(&w.capabilities_json)
                .map_err(|_| DomainError::Internal("invalid worker capabilities".into()))?
        };
        let health = lanes.worker(w, &raw_caps, backend, now, active, true)?;
        let counts = w.inventory_counts(&raw_caps);
        let participant_shared = raw_caps["participant_shared_drafts"] == true;
        let only_own = (!w.trusted && !participant_shared) || raw_caps["only_own"] == true;
        let update_available = raw_caps["protocol_version"].is_null()
            && super::snapshot::older_version(&w.worker_version, &runtime.version);

        // Strip unbounded inventory arrays and internal selfcheck fields from the
        // wire payload while retaining summary counts and routing flags.
        let mut wire_caps = match raw_caps {
            Value::Object(map) => map,
            _ => Map::new(),
        };
        for key in INVENTORY_ARRAY_KEYS {
            wire_caps.remove(key);
        }
        for key in INTERNAL_CAPABILITY_KEYS {
            wire_caps.remove(key);
        }
        let overlays: Vec<Value> = wire_caps
            .get("cached_overlays")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .take(CACHED_OVERLAY_PREVIEW_LIMIT)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        wire_caps.insert("only_own".into(), json!(only_own));
        wire_caps.insert(
            "participant_shared_drafts".into(),
            json!(participant_shared),
        );
        wire_caps.insert("module_count".into(), json!(counts.modules));
        wire_caps.insert("l2_module_count".into(), json!(counts.l2_modules));
        wire_caps.insert("cached_overlay_count".into(), json!(counts.overlays));
        wire_caps.insert("cached_overlays".into(), Value::Array(overlays));

        let mut row = json!({
            "worker_id": w.worker_id,
            "member_id": w.member_id,
            "trusted": w.trusted,
            "backend": w.backend,
            "status": if active { "ONLINE" } else { "STALE" },
            "worker_version": w.worker_version,
            "active_jobs": w.active_jobs,
            "max_concurrency": w.max_concurrency,
            "jobs_completed": w.jobs_completed,
            "jobs_failed": w.jobs_failed,
            "jobs_failed_env": w.jobs_failed_env,
            "jobs_failed_resource": w.jobs_failed_resource,
            "jobs_failed_transport": w.jobs_failed_transport,
            "total_compile_ms": w.total_compile_ms,
            "last_heartbeat_at": w.last_heartbeat_at,
            "memory_tier": w.memory_tier,
            "available_memory_bytes": w.available_memory_bytes,
            "update_available": update_available,
            "capabilities": Value::Object(wire_caps),
        });
        if let Some(obj) = row.as_object_mut() {
            obj.extend(health);
        }
        // HW-1..HW-5: hardware details are visible only to admins or the worker's owner.
        let owner = w
            .member_id
            .as_deref()
            .is_some_and(|member| viewer_member == Some(member));
        if admin || owner {
            row["hardware"] = w.hardware.clone().unwrap_or(Value::Null);
            row["hardware_at"] = json!(w.hardware_at);
        }
        workers.push(row);
    }

    let jobs: BTreeMap<_, _> = JOB_STATUSES
        .into_iter()
        .map(|status| (status, raw.job_counts.get(status).copied().unwrap_or(0)))
        .collect();
    let wait_ms = raw
        .oldest_queued_at
        .map(|t| decimal_round((now - t) * 1000.0, 1));
    let (capacity, capacity_alerts) = lanes.finish();

    let mut telemetry = raw.telemetry;
    let groups = &mut telemetry.groups;
    for dimension in [
        &mut groups.by_class,
        &mut groups.by_worker,
        &mut groups.by_member,
    ] {
        dimension.retain(|key, _| scrub(key, &svc.secrets) == *key);
    }
    telemetry
        .attempt_classes
        .retain(|key, _| scrub(key, &svc.secrets) == *key);

    let mut payload = json!({
        "verifier_mode": mode,
        "backend": backend,
        "jobs": jobs,
        "workers": workers,
        "capacity": capacity,
        "capacity_alerts": capacity_alerts,
        "attempt_classes": telemetry.attempt_classes,
        "module_builds": raw.capacity.module_builds,
        "quorum_conflicts": raw.capacity.quorum_conflicts,
        "queue_metrics": telemetry.groups,
        "queued": {"count": jobs["QUEUED"], "max_wait_ms": wait_ms},
        "queue_wait_ms": {
            "p50": telemetry.wait.p50,
            "p95": telemetry.wait.p95,
            "max": telemetry.wait.max,
        },
        "worker_attempt_ms": {
            "samples": telemetry.duration.samples,
            "p50": telemetry.duration.p50,
            "p95": telemetry.duration.p95,
        },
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
