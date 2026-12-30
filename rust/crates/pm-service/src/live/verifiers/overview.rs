use super::ExternalVerifierPoolSnapshot;
use crate::live::{redact, schedule};
use pm_domain::BroadcastOverviewRaw;
use serde_json::{json, Map, Value};

/// Fields exposed per worker inside `GET /api/admin/overview` (`live.workers`).
/// Hardware fields (`hardware`, `hardware_at`) are intentionally excluded to
/// match `proofmesh-web`'s `AdminWorker` contract.
const ADMIN_WORKER_FIELDS: [&str; 24] = [
    "trusted_dispatch",
    "verification_checks",
    "environment_faults",
    "canary_passed",
    "canary_failed",
    "quarantined",
    "quarantine_reason",
    "worker_id",
    "display_name",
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

/// Filter live external verifier workers belonging to one member for
/// `POST /auth/github/account`, excluding hardware fields.
pub(in crate::live) fn project_member_workers(
    pool: &ExternalVerifierPoolSnapshot,
    member_id: &str,
) -> Vec<Value> {
    pool.workers
        .iter()
        .filter(|w| {
            w.get("member_id")
                .and_then(Value::as_str)
                .is_some_and(|m| m.eq_ignore_ascii_case(member_id))
        })
        .map(|worker| {
            let mut out = Map::new();
            for field in ADMIN_WORKER_FIELDS {
                if let Some(val) = worker.get(field) {
                    out.insert(field.into(), val.clone());
                }
            }
            for extra in ["jobs_completed", "jobs_failed", "last_heartbeat_at"] {
                if let Some(val) = worker.get(extra) {
                    out.insert(extra.into(), val.clone());
                }
            }
            Value::Object(out)
        })
        .collect()
}

/// Extract `AdminOverview.live` from a private cluster live snapshot,
/// preserving only non-hardware admin worker metadata.
#[cfg(test)]
pub(in crate::live) fn project_admin_live(live: &Value, verifier_mode: &str) -> Value {
    let workers = live["leaderboards"]["verifiers"]
        .as_array()
        .map(Vec::as_slice);
    project_admin_live_with_workers(live, verifier_mode, workers)
}

pub(in crate::live) fn project_admin_live_with_workers(
    live: &Value,
    verifier_mode: &str,
    pool_workers: Option<&[Value]>,
) -> Value {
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
        let workers: Vec<Value> = pool_workers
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
pub(in crate::live) fn project_broadcasts_overview(
    raw: BroadcastOverviewRaw,
    secrets: &[String],
) -> Value {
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
