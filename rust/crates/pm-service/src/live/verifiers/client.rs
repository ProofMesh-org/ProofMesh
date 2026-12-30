use super::{
    normalize_worker_row, ExternalVerifierPoolClient, ExternalVerifierPoolConfig,
    ExternalVerifierPoolSnapshot, PoolSample,
};
use crate::live::import_evidence::{extract_worker_import_states, LivePoolImportEvidence};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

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
