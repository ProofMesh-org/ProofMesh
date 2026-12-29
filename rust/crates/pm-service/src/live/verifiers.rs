//! Projections for `GET /api/verifiers` and `GET /api/admin/overview` (#1003).
//!
//! Built-in verifier tables (`verifier_workers`, `verification_jobs`, ...) were
//! retired in migration 0026 (#1018) when verification moved to the independent
//! `ProofMesh-Verifier` repository. These projections preserve the stable JSON
//! wire contracts and enrich live pools from external verifier endpoints.

mod capacity;

use super::import_evidence::{
    extract_worker_import_states, LivePoolImportEvidence, WorkerImportState,
};
use super::{redact, schedule, LiveService, LiveSnapshot};
use pm_data::SystemRepository;
use pm_domain::{BroadcastOverviewRaw, DomainError};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, OnceCell};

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
}

#[derive(Debug, Clone, Default, Deserialize)]
struct UpstreamPoolReply {
    #[serde(default)]
    online_workers: usize,
    #[serde(default)]
    total_workers: usize,
    #[serde(default)]
    ready_workers: Option<usize>,
    #[serde(default)]
    busy_workers: Option<i64>,
    #[serde(default)]
    busy_slots: Option<i64>,
    #[serde(default)]
    total_slots: Option<i64>,
    #[serde(default)]
    queued_trusted_jobs: Option<i64>,
    #[serde(default)]
    queued_draft_jobs: Option<i64>,
    #[serde(default)]
    queued_jobs: Option<i64>,
    #[serde(default)]
    leased_jobs: Option<i64>,
    #[serde(default)]
    done_jobs: Option<i64>,
    #[serde(default)]
    failed_jobs: Option<i64>,
    #[serde(default)]
    jobs: BTreeMap<String, i64>,
    #[serde(default)]
    workers: Vec<Value>,
    #[serde(default)]
    attempt_classes: BTreeMap<String, i64>,
    #[serde(default)]
    queue_metrics: Option<Value>,
    #[serde(default)]
    queued: Option<Value>,
    #[serde(default)]
    queue_wait_ms: Option<Value>,
    #[serde(default)]
    worker_attempt_ms: Option<Value>,
    #[serde(default)]
    peak_rss_mb: Option<Value>,
}

const POOL_CACHE_TTL: Duration = Duration::from_secs(2);
const POOL_FETCH_TIMEOUT: Duration = Duration::from_millis(500);
const MAX_POOL_RESPONSE_BYTES: usize = 1_048_576;

struct PoolSample {
    completed: Instant,
    snapshot: Option<ExternalVerifierPoolSnapshot>,
}

pub struct ExternalVerifierPoolClient {
    http: reqwest::Client,
    summary: Option<(String, Option<String>)>,
    trusted: Vec<(String, String)>,
    cache: Mutex<Arc<OnceCell<PoolSample>>>,
    latest_import_snapshot: Arc<RwLock<Option<Vec<WorkerImportState>>>>,
}

fn normalize_worker_row(raw: &Value, default_trusted: bool) -> Value {
    let mut obj = raw.as_object().cloned().unwrap_or_default();
    let trusted = obj
        .get("trusted")
        .and_then(Value::as_bool)
        .unwrap_or(default_trusted);
    let busy = obj
        .get("busy")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| obj.get("active_jobs").and_then(Value::as_i64).unwrap_or(0) > 0);
    let ready = obj.get("ready").and_then(Value::as_bool).unwrap_or(true);
    let status = obj
        .get("status")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| {
            if ready {
                "ONLINE".into()
            } else {
                "PROBING".into()
            }
        });
    obj.entry("status".to_string())
        .or_insert_with(|| Value::String(status.clone()));
    obj.insert("trusted".into(), Value::Bool(trusted));
    // The draft server reports readiness and busy state. The legacy bridge
    // reports shared-draft eligibility explicitly. Trust alone says neither.
    let shared = raw
        .get("participant_shared_drafts")
        .or_else(|| raw.pointer("/capabilities/participant_shared_drafts"))
        .and_then(Value::as_bool)
        .unwrap_or_else(|| !trusted && raw["ready"].is_boolean() && raw["busy"].is_boolean());
    obj.insert("participant_shared_drafts".into(), Value::Bool(shared));
    obj.entry("active_jobs".to_string())
        .or_insert(json!(i64::from(busy)));
    obj.entry("max_concurrency".to_string()).or_insert(json!(1));
    obj.entry("jobs_completed".to_string()).or_insert(json!(0));
    obj.entry("jobs_failed".to_string()).or_insert(json!(0));
    obj.entry("health_status".to_string()).or_insert_with(|| {
        Value::String(
            match status.as_str() {
                "ONLINE" => "HEALTHY",
                "PROBING" => "STARTING",
                "QUARANTINED" => "QUARANTINED",
                _ => "OFFLINE",
            }
            .into(),
        )
    });
    // Defense-in-depth: never surface a non-static worker with chronic
    // environment faults (e.g. 0 passes with >=10 env faults or >=50% fault rate)
    // as HEALTHY / ready=true even when talking to an unpatched upstream server.
    let is_static = obj.get("auth_kind").and_then(Value::as_str) == Some("static");
    let env_faults = obj
        .get("environment_faults")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    let completed = obj
        .get("jobs_completed")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    let failed = obj
        .get("jobs_failed")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    let total_attempts = completed.saturating_add(failed);
    let chronic_env_faults = !is_static
        && env_faults >= 10
        && (completed == 0 || env_faults.saturating_mul(2) >= total_attempts);
    if chronic_env_faults && obj.get("health_status").and_then(Value::as_str) == Some("HEALTHY") {
        obj.insert("health_status".into(), Value::String("DEGRADED".into()));
        obj.insert("ready".into(), Value::Bool(false));
        obj.insert("trusted_dispatch".into(), Value::Bool(false));
        obj.insert("available_slots".into(), json!(0));
        obj.insert("available_trusted_slots".into(), json!(0));
        obj.insert("available_draft_slots".into(), json!(0));
        obj.insert(
            "degraded_reason".into(),
            Value::String("CHRONIC_ENV_FAULTS".into()),
        );
        obj.remove("effective_kinds");
    }
    obj.entry("probe_pending".to_string())
        .or_insert(Value::Bool(status == "PROBING"));
    if !obj.contains_key("last_heartbeat_at") {
        if let Some(seen) = obj.get("last_seen").and_then(Value::as_f64) {
            if seen > 0.0 {
                obj.insert("last_heartbeat_at".into(), json!(seen));
            }
        }
    }
    obj.entry("capabilities".to_string())
        .or_insert_with(|| json!({ "participant_shared_drafts": shared }));
    Value::Object(obj)
}

impl ExternalVerifierPoolClient {
    pub(crate) fn new(
        summary: Option<ExternalVerifierPoolConfig>,
        trusted: impl IntoIterator<Item = (String, String)>,
    ) -> Option<Self> {
        let trusted: Vec<_> = trusted.into_iter().collect();
        if summary.is_none() && trusted.is_empty() {
            return None;
        }
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(POOL_FETCH_TIMEOUT)
            .build()
            .ok()?;
        let summary = summary.map(|config| {
            let base = config.url.trim_end_matches('/').to_string();
            let url = if base.ends_with("/internal/pool/summary") {
                base
            } else {
                format!("{base}/internal/pool/summary")
            };
            (url, config.token)
        });
        let trusted = trusted
            .into_iter()
            .map(|(url, token)| {
                let base = url.trim_end_matches('/').to_string();
                let stats_url = if base.ends_with("/v1/stats") {
                    base
                } else {
                    format!("{base}/v1/stats")
                };
                (stats_url, token)
            })
            .collect();
        Some(Self {
            http,
            summary,
            trusted,
            cache: Mutex::default(),
            latest_import_snapshot: Arc::new(RwLock::new(None)),
        })
    }

    pub fn import_evidence(&self) -> LivePoolImportEvidence {
        LivePoolImportEvidence::new(Arc::clone(&self.latest_import_snapshot))
    }

    /// Refresh the cached external verifier pool telemetry and synchronously
    /// update the `LivePoolImportEvidence` snapshot (safe to call from
    /// background tasks without blocking request handlers).
    pub async fn refresh_import_evidence(&self) {
        let _ = self.fetch().await;
    }

    async fn fetch_one(
        http: &reqwest::Client,
        url: &str,
        token: Option<&str>,
    ) -> Option<UpstreamPoolReply> {
        let mut req = http.get(url);
        if let Some(tok) = token {
            req = req.bearer_auth(tok);
        }
        let mut resp = req.send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = resp.chunk().await.ok()? {
            if bytes.len().saturating_add(chunk.len()) > MAX_POOL_RESPONSE_BYTES {
                return None;
            }
            bytes.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&bytes).ok()
    }

    pub(crate) async fn fetch(&self) -> Option<ExternalVerifierPoolSnapshot> {
        // A cache generation has one initializer, shared across dashboard,
        // direct pool and background requests. A cancelled read leaves the
        // cell available to a waiter. Never hold the generation lock over I/O.
        let cell = {
            let mut guard = self.cache.lock().await;
            if guard.get().is_some_and(|sample| {
                sample.snapshot.is_none() || sample.completed.elapsed() >= POOL_CACHE_TTL
            }) {
                *guard = Arc::default();
            }
            Arc::clone(&guard)
        };
        cell.get_or_init(|| async {
            let snapshot = self.read_upstreams().await;
            // A complete telemetry outage is unknown, not positive evidence
            // that the previous worker inventory is still available.
            let states = snapshot
                .as_ref()
                .map(|sample| extract_worker_import_states(&sample.workers));
            *self
                .latest_import_snapshot
                .write()
                .unwrap_or_else(|e| e.into_inner()) = states;
            PoolSample {
                completed: Instant::now(),
                snapshot,
            }
        })
        .await
        .snapshot
        .clone()
    }

    async fn read_upstreams(&self) -> Option<ExternalVerifierPoolSnapshot> {
        // Keep one timeout window for the draft pool and all trusted queues.
        // Preserve configured priority when duplicate workers are reported.
        let mut reads = tokio::task::JoinSet::new();
        for (index, (url, token)) in self.trusted.iter().cloned().enumerate() {
            let http = self.http.clone();
            reads.spawn(async move {
                (
                    index,
                    true,
                    Self::fetch_one(&http, &url, Some(&token)).await,
                )
            });
        }
        if let Some((url, token)) = self.summary.clone() {
            let http = self.http.clone();
            reads.spawn(async move {
                (
                    usize::MAX,
                    false,
                    Self::fetch_one(&http, &url, token.as_deref()).await,
                )
            });
        }
        let mut replies = BTreeMap::new();
        while let Some(reply) = reads.join_next().await {
            if let Ok((index, trusted, Some(result))) = reply {
                replies.insert(index, (result, trusted));
            }
        }
        if replies.is_empty() {
            return None;
        }
        // Unified stats include both queues, even on installations without
        // the legacy draft summary endpoint. A missing trusted pool cannot
        // contribute a reliable split.
        let mut snap = ExternalVerifierPoolSnapshot {
            queue_split: (replies.values().filter(|(_, trusted)| *trusted).count()
                == self.trusted.len())
            .then_some((0, 0)),
            ..Default::default()
        };
        let mut seen_ids = BTreeSet::new();
        for (r, default_trusted) in replies.into_values() {
            let draft = r.queued_draft_jobs.unwrap_or_default().max(0);
            let reported = r.queued_jobs.unwrap_or_default().max(0);
            let queued = match r.queued_trusted_jobs {
                Some(t) => t.max(0).saturating_add(draft).max(reported),
                None => draft.saturating_add(reported),
            }
            .max(r.jobs.get("QUEUED").copied().unwrap_or(0));
            snap.queued_jobs = snap.queued_jobs.saturating_add(queued);
            snap.queue_split = snap.queue_split.and_then(|(trusted, drafts)| {
                let t = r.queued_trusted_jobs?;
                let d = r.queued_draft_jobs?;
                let total = t.checked_add(d)?;
                if t < 0
                    || d < 0
                    || r.queued_jobs.is_some_and(|n| n != total)
                    || r.jobs.get("QUEUED").is_some_and(|&n| n != total)
                {
                    return None;
                }
                Some((trusted.checked_add(t)?, drafts.checked_add(d)?))
            });
            let mut added_online = 0usize;
            let mut added_total = 0usize;
            let mut added_busy = 0i64;
            let mut added_slots = 0i64;
            let mut added_done = 0i64;
            let mut added_failed = 0i64;
            let mut added_env_faults = 0i64;
            let mut deduped_any = false;
            for raw_worker in &r.workers {
                let normalized = normalize_worker_row(raw_worker, default_trusted);
                if let Some(wid) = normalized.get("worker_id").and_then(Value::as_str) {
                    if !seen_ids.insert(wid.to_string()) {
                        deduped_any = true;
                        continue;
                    }
                }
                added_total += 1;
                added_done = added_done.saturating_add(
                    normalized
                        .get("jobs_completed")
                        .and_then(Value::as_i64)
                        .unwrap_or(0)
                        .max(0),
                );
                added_failed = added_failed.saturating_add(
                    normalized
                        .get("jobs_failed")
                        .and_then(Value::as_i64)
                        .unwrap_or(0)
                        .max(0),
                );
                added_env_faults = added_env_faults.saturating_add(
                    normalized
                        .get("environment_faults")
                        .and_then(Value::as_i64)
                        .unwrap_or(0)
                        .max(0),
                );
                let is_online = normalized.get("status").and_then(Value::as_str) == Some("ONLINE");
                if is_online {
                    added_online += 1;
                    added_slots = added_slots.saturating_add(
                        normalized
                            .get("max_concurrency")
                            .and_then(Value::as_i64)
                            .unwrap_or(1)
                            .max(1),
                    );
                    added_busy = added_busy.saturating_add(
                        normalized
                            .get("active_jobs")
                            .and_then(Value::as_i64)
                            .unwrap_or(0)
                            .max(0),
                    );
                }
                snap.workers.push(normalized);
            }
            let busy_for_source = if !r.workers.is_empty() && deduped_any {
                snap.online_workers = snap.online_workers.saturating_add(added_online);
                snap.total_workers = snap.total_workers.saturating_add(added_total);
                snap.busy_slots = snap.busy_slots.saturating_add(added_busy);
                snap.total_slots = snap.total_slots.saturating_add(added_slots);
                added_busy
            } else {
                let online = r.online_workers;
                let total = r.total_workers.max(online);
                let busy = r.busy_slots.or(r.busy_workers).unwrap_or(added_busy).max(0);
                let slots = r
                    .total_slots
                    .or_else(|| r.ready_workers.map(|n| n as i64))
                    .unwrap_or(online as i64)
                    .max(0);
                snap.online_workers = snap.online_workers.saturating_add(online);
                snap.total_workers = snap.total_workers.saturating_add(total);
                snap.busy_slots = snap.busy_slots.saturating_add(busy);
                snap.total_slots = snap.total_slots.saturating_add(slots);
                busy
            };
            // External bridges (e.g. pm-draft-server) may omit `leased_jobs` while
            // still reporting `busy_workers` or per-worker `active_jobs`.
            let claimed = r
                .leased_jobs
                .or_else(|| r.jobs.get("CLAIMED").copied())
                .unwrap_or(busy_for_source)
                .max(busy_for_source)
                .max(0);
            snap.leased_jobs = snap.leased_jobs.saturating_add(claimed);
            let done = r
                .done_jobs
                .or_else(|| r.jobs.get("DONE").copied())
                .unwrap_or(added_done)
                .max(added_done)
                .max(0);
            let upstream_failed_env = r.jobs.get("FAILED_ENV").copied().unwrap_or(0).max(0);
            let failed_env = upstream_failed_env.max(added_env_faults);
            let non_env_worker_failed = added_failed.saturating_sub(added_env_faults).max(0);
            let failed = r
                .failed_jobs
                .or_else(|| r.jobs.get("FAILED").copied())
                .unwrap_or(non_env_worker_failed)
                .max(non_env_worker_failed)
                .max(0);
            for (status, count) in &r.jobs {
                if !matches!(
                    status.as_str(),
                    "QUEUED" | "CLAIMED" | "DONE" | "FAILED" | "FAILED_ENV"
                ) {
                    let entry = snap.job_counts.entry(status.clone()).or_insert(0);
                    *entry = entry.saturating_add((*count).max(0));
                }
            }
            for (status, count) in [
                ("DONE", done),
                ("FAILED", failed),
                ("FAILED_ENV", failed_env),
            ] {
                let entry = snap.job_counts.entry(status.to_string()).or_insert(0);
                *entry = entry.saturating_add(count);
            }
            for (class, count) in &r.attempt_classes {
                let entry = snap.attempt_classes.entry(class.clone()).or_insert(0);
                *entry = entry.saturating_add((*count).max(0));
            }
            if let Some(qm) = r.queue_metrics.as_ref().and_then(Value::as_object) {
                for (field, target) in [
                    ("by_worker", &mut snap.queue_metrics_by_worker),
                    ("by_member", &mut snap.queue_metrics_by_member),
                ] {
                    if let Some(map) = qm.get(field).and_then(Value::as_object) {
                        for (entity, classes) in map {
                            if let Some(cls_map) = classes.as_object() {
                                let dst = target.entry(entity.clone()).or_default();
                                for (cls, v) in cls_map {
                                    if let Some(n) = v.as_i64() {
                                        *dst.entry(cls.clone()).or_insert(0) += n.max(0);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if let Some(wait) = r
                .queued
                .as_ref()
                .and_then(|q| q.get("max_wait_ms"))
                .and_then(Value::as_i64)
            {
                snap.queued_max_wait_ms =
                    Some(snap.queued_max_wait_ms.map_or(wait, |w| w.max(wait)));
            }
            if snap.queue_wait_ms.is_none()
                && r.queue_wait_ms
                    .as_ref()
                    .and_then(|v| v.get("max"))
                    .is_some_and(|v| !v.is_null())
            {
                snap.queue_wait_ms = r.queue_wait_ms.clone();
            }
            if snap.worker_attempt_ms.is_none()
                && r.worker_attempt_ms
                    .as_ref()
                    .and_then(|v| v.get("samples"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    > 0
            {
                snap.worker_attempt_ms = r.worker_attempt_ms.clone();
            }
            if snap.peak_rss_mb.is_none()
                && r.peak_rss_mb
                    .as_ref()
                    .and_then(|v| v.get("samples"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    > 0
            {
                snap.peak_rss_mb = r.peak_rss_mb.clone();
            }
        }
        Some(snap)
    }
}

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

fn zero_jobs() -> BTreeMap<&'static str, i64> {
    JOB_STATUSES.into_iter().map(|status| (status, 0)).collect()
}

fn project_jobs(pool: &ExternalVerifierPoolSnapshot) -> BTreeMap<&'static str, i64> {
    let mut jobs = zero_jobs();
    for &status in &JOB_STATUSES {
        if let Some(&count) = pool.job_counts.get(status) {
            jobs.insert(status, count.max(0));
        }
    }
    if jobs.get("FAILED_ENV").copied().unwrap_or(0) == 0 {
        let worker_env_faults: i64 = pool
            .workers
            .iter()
            .filter_map(|w| w.get("environment_faults").and_then(Value::as_i64))
            .filter(|&v| v > 0)
            .sum();
        if worker_env_faults > 0 {
            jobs.insert("FAILED_ENV", worker_env_faults);
        }
    }
    jobs.insert("QUEUED", pool.queued_jobs.max(0));
    jobs.insert("CLAIMED", pool.leased_jobs.max(pool.busy_slots).max(0));
    jobs
}

/// Build the `online.verifiers` summary block for `GET /api/cluster/live`,
/// optionally enriched with live counts from the external verifier bridge.
pub(super) fn live_verifiers_summary(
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
pub(super) fn project_verifier_pool<R, S: SystemRepository>(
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
