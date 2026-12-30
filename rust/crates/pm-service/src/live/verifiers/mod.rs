//! Projections for `GET /api/verifiers` and `GET /api/admin/overview` (#1003).
//!
//! Built-in verifier tables (`verifier_workers`, `verification_jobs`, ...) were
//! retired in migration 0026 (#1018) when verification moved to the independent
//! `ProofMesh-Verifier` repository. These projections preserve the stable JSON
//! wire contracts and enrich live pools from external verifier endpoints.
//! Upstream fetch/merge lives in `client`, row normalization in `worker`,
//! per-lane capacity math in `capacity`, and job counters in `jobs` (#1426).

mod capacity;
mod client;
mod jobs;
mod worker;

#[cfg(test)]
mod contract_tests;

use super::import_evidence::WorkerImportState;
use super::{redact, schedule, LiveService, LiveSnapshot};
use jobs::{project_jobs, zero_jobs};
use pm_data::SystemRepository;
use pm_domain::{BroadcastOverviewRaw, DomainError};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, RwLock};
use std::time::Instant;
use tokio::sync::{Mutex, OnceCell};
use worker::normalize_worker_row;

/// Loopback configuration for reading live external verifier pool counts from
/// `pm-legacy-verifier-bridge` (or directly from `pm-draft-server` when no
/// bridge is configured).
#[derive(Clone, PartialEq, Eq)]
pub struct ExternalVerifierPoolConfig {
    pub url: String,
    pub token: Option<String>,
}

impl fmt::Debug for ExternalVerifierPoolConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExternalVerifierPoolConfig")
            .field("url", &self.url)
            .field("token", &self.token.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct ExternalVerifierPoolSnapshot {
    #[serde(default)]
    pub online_workers: usize,
    #[serde(default)]
    pub total_workers: usize,
    #[serde(default)]
    pub busy_slots: i64,
    #[serde(default)]
    pub total_slots: i64,
    #[serde(default, alias = "queued_draft_jobs")]
    pub queued_jobs: i64,
    #[serde(skip)]
    pub(super) queue_split: Option<(i64, i64)>,
    #[serde(default)]
    pub leased_jobs: i64,
    #[serde(default)]
    pub job_counts: BTreeMap<String, i64>,
    #[serde(default)]
    pub workers: Vec<Value>,
    #[serde(default)]
    pub attempt_classes: BTreeMap<String, i64>,
    #[serde(default)]
    pub queue_metrics_by_worker: BTreeMap<String, BTreeMap<String, i64>>,
    #[serde(default)]
    pub queue_metrics_by_member: BTreeMap<String, BTreeMap<String, i64>>,
    #[serde(default)]
    pub queued_max_wait_ms: Option<i64>,
    #[serde(default)]
    pub queue_wait_ms: Option<Value>,
    #[serde(default)]
    pub worker_attempt_ms: Option<Value>,
    #[serde(default)]
    pub peak_rss_mb: Option<Value>,
    // --- #1383 / PMEV #45 capacity & history completeness metadata ---
    #[serde(default)]
    pub sources_total: usize,
    #[serde(default)]
    pub sources_reported: usize,
    #[serde(default)]
    pub sources_unavailable: usize,
    #[serde(default)]
    pub details_truncated: bool,
    #[serde(default)]
    pub jobs_reported: bool,
    /// PMEV #45 pool-wide `capacity_partial` (any ready pool worker missing a
    /// fresh negotiated capacity report). Propagates to every lane `partial`
    /// and `capacity_status.partial`, and suppresses `available_*` aggregates.
    #[serde(default)]
    pub capacity_partial: bool,
    /// Internal only: queue classification is unsafe to expose (contradictory
    /// counts or unproven multi-source overlap/multi-lane merging).
    #[serde(default)]
    pub queue_split_unsafe: bool,
    /// Pool-level partiality from conservative overlap/uncertain merging,
    /// self-contradictory totals, malformed extension flags, or contradictory
    /// worker detail metadata. Internal only.
    #[serde(default)]
    pub telemetry_partial: bool,
    /// Distinct (non-replica) sources merged into pool totals. Internal only.
    #[serde(default)]
    pub distinct_sources_reported: usize,
    /// Number of connected source components across all distinct sources,
    /// used for summary coverage checks. Internal only.
    #[serde(default)]
    pub merge_component_count: usize,
    /// Optional upstream `capacity_by_lane` summaries (Host-compatible extension
    /// only, still unpublished by PMEV #45) tagged with merge component identity.
    /// PMEV `lanes[]` is a queue/lease summary and is NEVER collected here.
    /// Never read from persisted/external JSON directly.
    #[serde(skip)]
    pub lane_summaries: BTreeMap<String, Vec<capacity::LaneSummaryObservation>>,
    /// All normalized observations per non-empty `worker_id` from distinct
    /// sources, used ONLY by `capacity::project` to build lane capability views.
    /// `workers` itself is never capability-merged, so import evidence, MCP
    /// `get_cluster_verifiers`, and `/api/verifiers` rows keep configured-priority
    /// first-row semantics.
    #[serde(skip)]
    pub capacity_capability_rows: BTreeMap<String, Vec<Value>>,
}

struct PoolSample {
    completed: Instant,
    snapshot: Option<ExternalVerifierPoolSnapshot>,
}

pub struct ExternalVerifierPoolClient {
    http: reqwest::Client,
    summary: Option<(String, Option<String>)>,
    trusted: Vec<(String, String)>,
    sources_total: usize,
    cache: Mutex<Arc<OnceCell<PoolSample>>>,
    latest_import_snapshot: Arc<RwLock<Option<Vec<WorkerImportState>>>>,
}

/// Fields exposed per worker inside `GET /api/admin/overview` (`live.workers`).
/// Hardware fields (`hardware`, `hardware_at`) are intentionally excluded to
/// match `proofmesh-web`'s `AdminWorker` contract.
const ADMIN_WORKER_FIELDS: [&str; 30] = [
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
    "ready",
    "trusted",
    "participant_shared_drafts",
    "active_jobs",
    "max_concurrency",
    "available_slots",
    "available_trusted_slots",
    "available_draft_slots",
    "capacity_reason",
    "capacity_expires_at",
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

/// Build the `online.verifiers` summary block for `GET /api/cluster/live`,
/// optionally enriched with live counts from the external verifier bridge.
pub(super) fn live_verifiers_summary(
    mode: &str,
    backend: &str,
    include_private_details: bool,
    pool: Option<&ExternalVerifierPoolSnapshot>,
    pool_configured: bool,
    pool_sources_total: usize,
    now: f64,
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
    let (lane_capacity, capacity_status) = capacity::project(capacity::ProjectArgs {
        pool,
        pool_configured,
        sources_total: pool_sources_total,
        now,
    });
    let mut summary = json!({
        "online_workers": online_workers,
        "total_workers": total_workers,
        "busy_slots": busy_slots,
        "total_slots": total_slots,
        "verifier_mode": mode,
        "backend": backend,
        "jobs": jobs,
        "jobs_reported": pool.is_some_and(|p| p.jobs_reported),
        "capacity": lane_capacity,
        "capacity_status": capacity_status,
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
pub(super) fn project_verifier_pool<R, S: SystemRepository>(
    svc: &LiveService<R, S>,
    pool: Option<&ExternalVerifierPoolSnapshot>,
    pool_configured: bool,
    pool_sources_total: usize,
    now: f64,
) -> Result<LiveSnapshot, DomainError> {
    let runtime = svc.runtime()?;
    let mut jobs = zero_jobs();
    let (workers, online_workers, total_workers, busy_slots, total_slots, queued_count) = match pool
    {
        Some(p) => {
            jobs = project_jobs(p);
            let queued = jobs["QUEUED"];
            (
                p.workers.clone(),
                p.online_workers,
                p.total_workers.max(p.online_workers),
                p.busy_slots.max(0),
                p.total_slots.max(0),
                queued,
            )
        }
        None => (Vec::new(), 0, 0, 0, 0, 0),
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
    let (lane_capacity, capacity_status) = capacity::project(capacity::ProjectArgs {
        pool,
        pool_configured,
        sources_total: pool_sources_total,
        now,
    });
    let mut payload = json!({
        "verifier_mode": runtime.verifier_mode,
        "backend": runtime.backend,
        "online_workers": online_workers,
        "total_workers": total_workers,
        "busy_slots": busy_slots,
        "total_slots": total_slots,
        "jobs": jobs,
        "jobs_reported": pool.is_some_and(|p| p.jobs_reported),
        "workers": workers,
        "capacity": lane_capacity,
        "capacity_status": capacity_status,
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
    // #1404: optional queue split and per-queue availability on `/api/verifiers`.
    // Hard invariant: whenever classification is emitted, t + d == jobs.QUEUED
    // == queued.count. Missing classification, contradictions, partial source
    // failure, truncation, or partial telemetry omit fields rather than fake 0.
    if let Some(p) = pool {
        if let Some((trusted, draft)) = p.queue_split {
            if trusted >= 0
                && draft >= 0
                && p.queued_jobs >= 0
                && trusted.checked_add(draft) == Some(p.queued_jobs)
            {
                payload["queued_trusted_jobs"] = json!(trusted);
                payload["queued_draft_jobs"] = json!(draft);
                if let Some((avail_trusted, avail_draft)) = capacity::available_by_queue(p) {
                    payload["available_trusted_slots"] = json!(avail_trusted);
                    payload["available_draft_slots"] = json!(avail_draft);
                }
            }
        }
    }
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
            for volatile in [
                "last_heartbeat_at",
                "last_seen",
                "capacity_expires_at",
                "hardware_at",
                "last_selfcheck",
                "selfcheck_due_at",
                "cooldown_until",
            ] {
                worker.remove(volatile);
            }
        }
    }
    if let Some(queued) = state.get_mut("queued") {
        *queued = json!({"count": queued["count"]});
    }
    let mut encoded = String::new();
    super::snapshot::python_json(&json!([false, state]), &mut encoded);
    format!("W/\"{}\"", hex::encode(Sha256::digest(encoded.as_bytes())))
}

/// Filter live external verifier workers belonging to one member for
/// `POST /auth/github/account`, excluding hardware fields.
pub(super) fn project_member_workers(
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
            for extra in [
                "jobs_completed",
                "jobs_failed",
                "jobs_reported",
                "last_heartbeat_at",
            ] {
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
pub(super) fn project_admin_live(live: &Value, verifier_mode: &str) -> Value {
    let workers = live["leaderboards"]["verifiers"]
        .as_array()
        .map(Vec::as_slice);
    project_admin_live_with_workers(live, verifier_mode, workers)
}

pub(super) fn project_admin_live_with_workers(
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
mod tests;
