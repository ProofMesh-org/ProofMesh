//! Projections for `GET /api/verifiers` and `GET /api/admin/overview` (#1003).
//!
//! Built-in verifier tables (`verifier_workers`, `verification_jobs`, ...) were
//! retired in migration 0026 (#1018) when verification moved to the independent
//! `ProofMesh-Verifier` repository. These projections preserve the stable JSON
//! wire contracts and enrich live pools from external verifier endpoints.

use super::{redact, schedule, LiveService, LiveSnapshot};
use pm_data::SystemRepository;
use pm_domain::{BroadcastOverviewRaw, DomainError};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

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
    #[serde(default)]
    pub queued_draft_jobs: i64,
    #[serde(default)]
    pub leased_jobs: i64,
    #[serde(default)]
    pub workers: Vec<Value>,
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
    queued_draft_jobs: i64,
    #[serde(default)]
    queued_jobs: i64,
    #[serde(default)]
    leased_jobs: i64,
    #[serde(default)]
    workers: Vec<Value>,
}

const POOL_CACHE_TTL: Duration = Duration::from_secs(2);
const POOL_FETCH_TIMEOUT: Duration = Duration::from_millis(500);
const MAX_POOL_RESPONSE_BYTES: usize = 262_144;

pub struct ExternalVerifierPoolClient {
    http: reqwest::Client,
    summary: Option<(String, Option<String>)>,
    trusted: Option<(String, String)>,
    cache: Mutex<Option<(Instant, ExternalVerifierPoolSnapshot)>>,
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
    obj.entry("participant_shared_drafts".to_string())
        .or_insert(Value::Bool(!trusted));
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
                _ => "OFFLINE",
            }
            .into(),
        )
    });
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
        .or_insert_with(|| json!({ "participant_shared_drafts": !trusted }));
    Value::Object(obj)
}

impl ExternalVerifierPoolClient {
    pub(crate) fn new(
        summary: Option<ExternalVerifierPoolConfig>,
        trusted: Option<(String, String)>,
    ) -> Option<Self> {
        if summary.is_none() && trusted.is_none() {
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
        let trusted = trusted.map(|(url, token)| {
            let base = url.trim_end_matches('/').to_string();
            let stats_url = if base.ends_with("/v1/stats") {
                base
            } else {
                format!("{base}/v1/stats")
            };
            (stats_url, token)
        });
        Some(Self {
            http,
            summary,
            trusted,
            cache: Mutex::new(None),
        })
    }

    async fn fetch_one(&self, url: &str, token: Option<&str>) -> Option<UpstreamPoolReply> {
        let mut req = self.http.get(url);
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
        {
            let guard = self.cache.lock().await;
            if let Some((fetched_at, snap)) = guard.as_ref() {
                if fetched_at.elapsed() < POOL_CACHE_TTL {
                    return Some(snap.clone());
                }
            }
        }
        let summary_fut = async {
            let (url, token) = self.summary.as_ref()?;
            self.fetch_one(url, token.as_deref()).await
        };
        let trusted_fut = async {
            let (url, token) = self.trusted.as_ref()?;
            self.fetch_one(url, Some(token.as_str())).await
        };
        let (summary_res, trusted_res) = tokio::join!(summary_fut, trusted_fut);
        if summary_res.is_none() && trusted_res.is_none() {
            return None;
        }
        let mut snap = ExternalVerifierPoolSnapshot::default();
        let mut seen_ids = BTreeSet::new();
        for (reply, default_trusted) in [(trusted_res, true), (summary_res, false)] {
            let Some(r) = reply else {
                continue;
            };
            let queued = r
                .queued_draft_jobs
                .max(0)
                .saturating_add(r.queued_jobs.max(0));
            snap.queued_draft_jobs = snap.queued_draft_jobs.saturating_add(queued);
            snap.leased_jobs = snap.leased_jobs.saturating_add(r.leased_jobs.max(0));
            let mut added_online = 0usize;
            let mut added_total = 0usize;
            let mut added_busy = 0i64;
            let mut added_slots = 0i64;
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
                let is_online = normalized.get("status").and_then(Value::as_str) == Some("ONLINE");
                if is_online {
                    added_online += 1;
                    added_slots += normalized
                        .get("max_concurrency")
                        .and_then(Value::as_i64)
                        .unwrap_or(1)
                        .max(1);
                    added_busy += normalized
                        .get("active_jobs")
                        .and_then(Value::as_i64)
                        .unwrap_or(0)
                        .max(0);
                }
                snap.workers.push(normalized);
            }
            if !r.workers.is_empty() && deduped_any {
                snap.online_workers = snap.online_workers.saturating_add(added_online);
                snap.total_workers = snap.total_workers.saturating_add(added_total);
                snap.busy_slots = snap.busy_slots.saturating_add(added_busy);
                snap.total_slots = snap.total_slots.saturating_add(added_slots);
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
            }
        }
        let mut guard = self.cache.lock().await;
        *guard = Some((Instant::now(), snap.clone()));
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

/// Build the `online.verifiers` summary block for `GET /api/cluster/live`,
/// optionally enriched with live counts from the external verifier bridge.
pub(super) fn live_verifiers_summary(
    mode: &str,
    backend: &str,
    include_build_details: bool,
    pool: Option<&ExternalVerifierPoolSnapshot>,
) -> Value {
    let mut jobs = zero_jobs();
    let mut capacity = zero_capacity();
    let (online_workers, total_workers, busy_slots, total_slots, queued_count) = match pool {
        Some(p) => {
            let queued = p.queued_draft_jobs.max(0);
            jobs.insert("QUEUED", queued);
            jobs.insert("CLAIMED", p.leased_jobs.max(0));
            let free_slots = (p.total_slots - p.busy_slots).max(0);
            if let Some(cap_map) = capacity.as_object_mut() {
                for lane in ["L1", "L1_MATHLIB"] {
                    cap_map.insert(
                        lane.into(),
                        json!({
                            "workers": p.online_workers,
                            "free_slots": free_slots,
                            "queued": queued,
                        }),
                    );
                }
            }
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
    let mut summary = json!({
        "online_workers": online_workers,
        "total_workers": total_workers,
        "busy_slots": busy_slots,
        "total_slots": total_slots,
        "verifier_mode": mode,
        "backend": backend,
        "jobs": jobs,
        "capacity": capacity,
        "capacity_alerts": [],
        "attempt_classes": {},
        "module_builds": {},
        "quorum_conflicts": 0,
        "queue_metrics": {"by_class": {}, "by_worker": {}, "by_member": {}},
        "queued": {"count": queued_count, "max_wait_ms": null},
        "queue_wait_ms": {"p50": null, "p95": null, "max": null},
        "worker_attempt_ms": {"samples": 0, "p50": null, "p95": null},
    });
    if include_build_details {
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
    let mut capacity = zero_capacity();
    let (workers, queued_count) = match pool {
        Some(p) => {
            let queued = p.queued_draft_jobs.max(0);
            jobs.insert("QUEUED", queued);
            jobs.insert("CLAIMED", p.leased_jobs.max(0));
            let free_slots = (p.total_slots - p.busy_slots).max(0);
            if let Some(cap_map) = capacity.as_object_mut() {
                for lane in ["L1", "L1_MATHLIB"] {
                    cap_map.insert(
                        lane.into(),
                        json!({
                            "workers": p.online_workers,
                            "free_slots": free_slots,
                            "queued": queued,
                        }),
                    );
                }
            }
            (p.workers.clone(), queued)
        }
        None => (Vec::new(), 0),
    };
    let mut payload = json!({
        "verifier_mode": runtime.verifier_mode,
        "backend": runtime.backend,
        "jobs": jobs,
        "workers": workers,
        "capacity": capacity,
        "capacity_alerts": [],
        "attempt_classes": {},
        "module_builds": {},
        "quorum_conflicts": 0,
        "queue_metrics": {"by_class": {}, "by_worker": {}, "by_member": {}},
        "queued": {"count": queued_count, "max_wait_ms": null},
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
            worker.remove("last_seen");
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

    #[tokio::test]
    async fn pool_client_merges_trusted_and_draft_summary_and_degrades_on_404() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        async fn spawn_mock(status: &'static str, body: &'static str) -> String {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else {
                        break;
                    };
                    let mut buf = [0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    let resp = format!(
                        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            });
            format!("http://{addr}")
        }

        let draft_url = spawn_mock(
            "200 OK",
            r#"{"online_workers":1,"ready_workers":1,"busy_workers":0,"queued_jobs":2,"workers":[{"worker_id":"draft-abc123","member_id":"Crescent12138","ready":true,"busy":false,"jobs_completed":3,"last_seen":1700000010}]}"#,
        )
        .await;
        let trusted_url = spawn_mock(
            "200 OK",
            r#"{"online_workers":1,"total_workers":1,"busy_slots":1,"total_slots":1,"queued_jobs":1,"leased_jobs":1,"workers":[{"worker_id":"trusted-1","status":"ONLINE","trusted":true,"active_jobs":1,"max_concurrency":1,"jobs_completed":5,"last_seen":1700000020}]}"#,
        )
        .await;

        let client = ExternalVerifierPoolClient::new(
            Some(ExternalVerifierPoolConfig {
                url: draft_url.clone(),
                token: Some("draft-submit-secret-0123456789abcdef".into()),
            }),
            Some((trusted_url, "trusted-submit-secret-0123456789abcdef".into())),
        )
        .unwrap();
        let snap = client.fetch().await.unwrap();
        assert_eq!(snap.online_workers, 2);
        assert_eq!(snap.total_workers, 2);
        assert_eq!(snap.busy_slots, 1);
        assert_eq!(snap.total_slots, 2);
        assert_eq!(snap.queued_draft_jobs, 3);
        assert_eq!(snap.leased_jobs, 1);
        assert_eq!(snap.workers.len(), 2);
        assert_eq!(snap.workers[0]["worker_id"], "trusted-1");
        assert_eq!(snap.workers[0]["trusted"], true);
        assert_eq!(snap.workers[1]["worker_id"], "draft-abc123");
        assert_eq!(snap.workers[1]["member_id"], "Crescent12138");
        assert_eq!(snap.workers[1]["participant_shared_drafts"], true);
        assert_eq!(snap.workers[1]["health_status"], "HEALTHY");

        // Graceful 404 degradation when trusted server lacks /v1/stats
        let old_trusted = spawn_mock("404 Not Found", r#"{"error":"not_found"}"#).await;
        let partial_client = ExternalVerifierPoolClient::new(
            Some(ExternalVerifierPoolConfig {
                url: draft_url,
                token: Some("draft-submit-secret-0123456789abcdef".into()),
            }),
            Some((old_trusted, "trusted-submit-secret-0123456789abcdef".into())),
        )
        .unwrap();
        let partial = partial_client.fetch().await.unwrap();
        assert_eq!(partial.online_workers, 1);
        assert_eq!(partial.workers.len(), 1);
    }
}
