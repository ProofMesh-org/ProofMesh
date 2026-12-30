use super::jobs::{project_jobs, zero_jobs};
use super::{capacity, verifiers_etag, ExternalVerifierPoolSnapshot};
use crate::live::{redact, LiveService, LiveSnapshot};
use pm_data::SystemRepository;
use pm_domain::DomainError;
use serde_json::{json, Value};

/// Build the `online.verifiers` summary block for `GET /api/cluster/live`,
/// optionally enriched with live counts from the external verifier bridge.
pub(in crate::live) fn live_verifiers_summary(
    mode: &str,
    backend: &str,
    include_private_details: bool,
    pool: Option<&ExternalVerifierPoolSnapshot>,
) -> Value {
    let mut jobs = zero_jobs();
    let (online_workers, total_workers, busy_slots, total_slots, queued_count) = match pool {
        Some(p) => {
            jobs = project_jobs(p);
            let queued = jobs["QUEUED"];
            (
                p.online_workers,
                p.total_workers.max(p.online_workers),
                p.busy_slots.max(0),
                p.total_slots.max(0),
                queued,
            )
        }
        None => (0, 0, 0, 0, 0),
    };
    let (
        attempt_classes,
        queue_metrics,
        max_wait_ms,
        queue_wait_ms,
        worker_attempt_ms,
        peak_rss_mb,
    ) = match pool {
        Some(p) => (
            json!(p.attempt_classes),
            if include_private_details {
                json!({
                    "by_class": p.attempt_classes,
                    "by_worker": p.queue_metrics_by_worker,
                    "by_member": p.queue_metrics_by_member,
                })
            } else {
                json!({
                    "by_class": p.attempt_classes,
                    "by_worker": {},
                    "by_member": {},
                })
            },
            json!(p.queued_max_wait_ms),
            p.queue_wait_ms
                .clone()
                .unwrap_or_else(|| json!({"p50": null, "p95": null, "max": null})),
            p.worker_attempt_ms
                .clone()
                .unwrap_or_else(|| json!({"samples": 0, "p50": null, "p95": null})),
            p.peak_rss_mb
                .clone()
                .unwrap_or_else(|| json!({"samples": 0, "p50": null, "p95": null, "max": null})),
        ),
        None => (
            json!({}),
            json!({"by_class": {}, "by_worker": {}, "by_member": {}}),
            Value::Null,
            json!({"p50": null, "p95": null, "max": null}),
            json!({"samples": 0, "p50": null, "p95": null}),
            json!({"samples": 0, "p50": null, "p95": null, "max": null}),
        ),
    };
    let mut summary = json!({
        "online_workers": online_workers,
        "total_workers": total_workers,
        "busy_slots": busy_slots,
        "total_slots": total_slots,
        "verifier_mode": mode,
        "backend": backend,
        "jobs": jobs,
        "capacity": capacity::project(pool),
        "capacity_alerts": [],
        "attempt_classes": attempt_classes,
        "module_builds": {},
        "quorum_conflicts": 0,
        "queue_metrics": queue_metrics,
        "queued": {"count": queued_count, "max_wait_ms": max_wait_ms},
        "queue_wait_ms": queue_wait_ms,
        "worker_attempt_ms": worker_attempt_ms,
        "peak_rss_mb": peak_rss_mb,
    });
    if include_private_details {
        summary["build_details"] = json!([]);
    }
    summary
}

/// Build the `GET /api/verifiers` snapshot matching `proofmesh-web`'s
/// `VerifierPool` contract, optionally enriched by the external verifier bridge.
pub(in crate::live) fn project_verifier_pool<R, S: SystemRepository>(
    svc: &LiveService<R, S>,
    pool: Option<&ExternalVerifierPoolSnapshot>,
) -> Result<LiveSnapshot, DomainError> {
    let runtime = svc.runtime()?;
    let mut jobs = zero_jobs();
    let (workers, online_workers, total_workers, queued_count) = match pool {
        Some(p) => {
            jobs = project_jobs(p);
            let queued = jobs["QUEUED"];
            (
                p.workers.clone(),
                p.online_workers,
                p.total_workers.max(p.online_workers),
                queued,
            )
        }
        None => (Vec::new(), 0, 0, 0),
    };
    let (
        attempt_classes,
        queue_metrics,
        max_wait_ms,
        queue_wait_ms,
        worker_attempt_ms,
        peak_rss_mb,
    ) = match pool {
        Some(p) => (
            json!(p.attempt_classes),
            json!({
                "by_class": p.attempt_classes,
                "by_worker": p.queue_metrics_by_worker,
                "by_member": p.queue_metrics_by_member,
            }),
            json!(p.queued_max_wait_ms),
            p.queue_wait_ms
                .clone()
                .unwrap_or_else(|| json!({"p50": null, "p95": null, "max": null})),
            p.worker_attempt_ms
                .clone()
                .unwrap_or_else(|| json!({"samples": 0, "p50": null, "p95": null})),
            p.peak_rss_mb
                .clone()
                .unwrap_or_else(|| json!({"samples": 0, "p50": null, "p95": null, "max": null})),
        ),
        None => (
            json!({}),
            json!({"by_class": {}, "by_worker": {}, "by_member": {}}),
            Value::Null,
            json!({"p50": null, "p95": null, "max": null}),
            json!({"samples": 0, "p50": null, "p95": null}),
            json!({"samples": 0, "p50": null, "p95": null, "max": null}),
        ),
    };
    let mut payload = json!({
        "verifier_mode": runtime.verifier_mode,
        "backend": runtime.backend,
        "online_workers": online_workers,
        "total_workers": total_workers,
        "jobs": jobs,
        "workers": workers,
        "capacity": capacity::project(pool),
        "capacity_alerts": [],
        "attempt_classes": attempt_classes,
        "module_builds": {},
        "quorum_conflicts": 0,
        "queue_metrics": queue_metrics,
        "queued": {"count": queued_count, "max_wait_ms": max_wait_ms},
        "queue_wait_ms": queue_wait_ms,
        "worker_attempt_ms": worker_attempt_ms,
        "peak_rss_mb": peak_rss_mb,
    });
    if let Some(p) = pool {
        if let Some((trusted, draft)) = p.queue_split {
            payload["queued_trusted_jobs"] = json!(trusted);
            payload["queued_draft_jobs"] = json!(draft);
            if let Some((trusted, draft)) = capacity::available_by_queue(p) {
                payload["available_trusted_slots"] = json!(trusted);
                payload["available_draft_slots"] = json!(draft);
            }
        }
    }
    redact(&mut payload, &svc.secrets);
    let etag = verifiers_etag(&payload);
    Ok(LiveSnapshot { payload, etag })
}
