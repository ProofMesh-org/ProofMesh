//! Cross-repo contract fixtures (`contracts/verifier-capacity-v1.json`, #1383)
//! and Host capacity edge-case tests. Fixtures are shared with proofmesh-web#292;
//! Web, staging deployment, and production canary verification are NOT claimed.
use super::*;
use crate::auth::{AuthContext, StaticTokenConfig};
use crate::live::tiers::TierConfig;
use pm_data::{ClusterRepository, DataError};
use pm_domain::{ClusterLiveRaw, SchedulePolicyRecord};
use std::collections::BTreeSet;
use std::path::Path;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const FIXTURE_JSON: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../../contracts/verifier-capacity-v1.json"
));
pub(super) const PMEV_ENCODE_STATS_MAX_BYTES: usize = 262_144;

mod fixtures;
mod independence;
mod merge_cases;
mod pmev45;
mod semantics;
mod truncation;

fn fixture_path() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../contracts/verifier-capacity-v1.json")
}

fn runtime_info() -> pm_domain::RuntimeInfo {
    pm_domain::RuntimeInfo {
        service: pm_domain::SERVICE_NAME.to_string(),
        version: pm_domain::HOST_VERSION.to_string(),
        api_mode: "headless".to_string(),
        database_backend: "postgresql".to_string(),
        backend: "lean".to_string(),
        verifier_mode: "remote".to_string(),
        public_dashboard: true,
        auth_required: true,
        github_login: false,
        endpoints: pm_domain::RuntimeEndpoints::default(),
    }
}

fn admin_auth() -> AuthContext {
    AuthContext {
        member_id: Some("Ops".into()),
        roles: BTreeSet::from(["admin".into()]),
        primary_role: Some("admin".into()),
        ..Default::default()
    }
}

pub(super) fn test_svc<R: ClusterRepository>(
    repo: R,
) -> LiveService<R, pm_data::MockSystemRepository> {
    LiveService::new(
        repo,
        pm_data::MockSystemRepository::new(runtime_info()),
        &StaticTokenConfig {
            public_dashboard: true,
            ..Default::default()
        },
        TierConfig::default(),
    )
}

struct MockUpstream {
    url: String,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for MockUpstream {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn write_response(sock: &mut TcpStream, status: u16, body: &[u8]) -> std::io::Result<()> {
    let mut buf = [0u8; 8192];
    let mut used = 0;
    while !buf[..used].windows(4).any(|w| w == b"\r\n\r\n") {
        if used == buf.len() {
            break;
        }
        let n = sock.read(&mut buf[used..]).await?;
        if n == 0 {
            break;
        }
        used += n;
    }
    let reason = match status {
        200 => "OK",
        404 => "Not Found",
        503 => "Service Unavailable",
        _ => "Status",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    sock.write_all(head.as_bytes()).await?;
    sock.write_all(body).await?;
    sock.flush().await
}

async fn spawn_mock_bytes(status: u16, body: Vec<u8>) -> MockUpstream {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let bytes = body.clone();
            tokio::spawn(async move {
                let _ = write_response(&mut sock, status, &bytes).await;
            });
        }
    });
    MockUpstream {
        url: format!("http://{addr}"),
        handle,
    }
}

fn source_response_bytes(source: &Value) -> Vec<u8> {
    if let Some(n) = source.get("oversize_bytes").and_then(Value::as_u64) {
        let n = usize::try_from(n).expect("oversize fits usize");
        let prefix = b"{\"pad\":\"";
        let suffix = b"\"}";
        assert!(n >= prefix.len() + suffix.len());
        let mut out = Vec::with_capacity(n);
        out.extend_from_slice(prefix);
        out.resize(n - suffix.len(), b'a');
        out.extend_from_slice(suffix);
        assert_eq!(out.len(), n);
        return out;
    }
    serde_json::to_vec(&source["body"]).expect("source body serializes")
}

async fn fetch_from_sources(
    sources: &[Value],
    configured_flag: bool,
) -> (Option<ExternalVerifierPoolSnapshot>, bool, usize) {
    if sources.is_empty() {
        return (None, configured_flag, 0);
    }
    let mut servers = Vec::new();
    let mut summary_cfg = None;
    let mut trusted_urls = Vec::new();
    for source in sources {
        let status = source.get("status").and_then(Value::as_u64).unwrap_or(200) as u16;
        let server = spawn_mock_bytes(status, source_response_bytes(source)).await;
        match source
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("trusted")
        {
            "summary" => {
                summary_cfg = Some(ExternalVerifierPoolConfig {
                    url: server.url.clone(),
                    token: None,
                });
            }
            _ => trusted_urls.push((
                server.url.clone(),
                "fixture-token-0123456789abcdef".to_string(),
            )),
        }
        servers.push(server);
    }
    let client = ExternalVerifierPoolClient::new(summary_cfg, trusted_urls).unwrap();
    let sources_total = client.sources_total();
    let pool = client.fetch().await;
    (pool, true, sources_total)
}

async fn fetch_trusted_with_client(
    bodies: &[Value],
) -> (ExternalVerifierPoolClient, ExternalVerifierPoolSnapshot) {
    let mut servers = Vec::new();
    let mut trusted_urls = Vec::new();
    for body in bodies {
        let server = spawn_mock_bytes(200, serde_json::to_vec(body).unwrap()).await;
        trusted_urls.push((
            server.url.clone(),
            "fixture-token-0123456789abcdef".to_string(),
        ));
        servers.push(server);
    }
    let client = ExternalVerifierPoolClient::new(None, trusted_urls).unwrap();
    let pool = client.fetch().await.unwrap();
    (client, pool)
}

fn sorted_by_worker_id(mut rows: Vec<Value>) -> Vec<Value> {
    rows.sort_by(|a, b| {
        a["worker_id"]
            .as_str()
            .unwrap_or("")
            .cmp(b["worker_id"].as_str().unwrap_or(""))
    });
    rows
}

fn compute_expected(
    pool: Option<&ExternalVerifierPoolSnapshot>,
    pool_configured: bool,
    sources_total: usize,
    now: f64,
) -> Value {
    let (lane_capacity, capacity_status) = capacity::project(capacity::ProjectArgs {
        pool,
        pool_configured,
        sources_total,
        now,
    });
    let live = live_verifiers_summary(
        "remote",
        "lean",
        false,
        pool,
        pool_configured,
        sources_total,
        now,
    );
    assert_eq!(live["capacity"], lane_capacity);
    assert_eq!(live["capacity_status"], capacity_status);

    let svc = LiveService::new(
        (),
        pm_data::MockSystemRepository::new(runtime_info()),
        &StaticTokenConfig::default(),
        TierConfig::default(),
    );
    let full_verifiers = project_verifier_pool(&svc, pool, pool_configured, sources_total, now)
        .unwrap()
        .payload;
    assert_eq!(full_verifiers["capacity"], lane_capacity);
    assert_eq!(full_verifiers["capacity_status"], capacity_status);

    let pick = |src: &Value, keys: &[&str]| -> Map<String, Value> {
        keys.iter()
            .filter(|k| src.get(**k).is_some())
            .map(|k| ((*k).to_string(), src[*k].clone()))
            .collect()
    };
    let common = [
        "verifier_mode",
        "backend",
        "online_workers",
        "total_workers",
        "busy_slots",
        "total_slots",
        "jobs",
        "jobs_reported",
        "capacity",
        "capacity_status",
        "queued",
        "queued_trusted_jobs",
        "queued_draft_jobs",
        "available_trusted_slots",
        "available_draft_slots",
    ];
    let mut verifiers_map = pick(&full_verifiers, &common);
    verifiers_map.insert(
        "workers".into(),
        Value::Array(sorted_by_worker_id(
            full_verifiers["workers"]
                .as_array()
                .cloned()
                .unwrap_or_default(),
        )),
    );
    let verifiers = Value::Object(verifiers_map);

    // cluster_live online.verifiers and admin overview online.verifiers are the
    // exact same `live` projection; assert that identity explicitly.
    let live_container = json!({
        "runtime": {"version": "fixture"},
        "outcomes": {},
        "alerts": [],
        "online": {
            "total_nodes": 0,
            "role_counts": {},
            "planners": {"count": 0},
            "provers": {"count": 0},
            "verifiers": live,
        }
    });
    let admin = project_admin_live_with_workers(
        &live_container,
        "remote",
        pool.map(|p| p.workers.as_slice()),
    );
    assert_eq!(
        admin["online"]["verifiers"],
        live_container["online"]["verifiers"]
    );
    assert_eq!(admin["online"]["verifiers"]["capacity"], lane_capacity);
    assert_eq!(
        admin["online"]["verifiers"]["capacity_status"],
        capacity_status
    );
    assert_eq!(admin["online"]["verifiers"]["jobs"], full_verifiers["jobs"]);
    assert_eq!(
        admin["online"]["verifiers"]["jobs_reported"],
        full_verifiers["jobs_reported"]
    );

    let mut live_subset = pick(&live_container["online"]["verifiers"], &common);
    live_subset.insert(
        "queued".into(),
        live_container["online"]["verifiers"]["queued"].clone(),
    );

    json!({
        "verifiers": verifiers,
        "cluster_live_online_verifiers": Value::Object(live_subset),
        "admin_online_verifiers": Value::Object(pick(
            &admin["online"]["verifiers"],
            &common,
        )),
        "admin_workers": sorted_by_worker_id(
            admin["workers"].as_array().cloned().unwrap_or_default()
        ),
    })
}

pub(super) fn scenario_by_name<'a>(fixture: &'a Value, name: &str) -> &'a Value {
    fixture["scenarios"]
        .as_array()
        .expect("scenarios array")
        .iter()
        .find(|s| s["name"].as_str() == Some(name))
        .unwrap_or_else(|| panic!("missing scenario {name}"))
}

pub(super) struct StubClusterRepo;

#[async_trait::async_trait]
impl ClusterRepository for StubClusterRepo {
    async fn health_check(&self) -> Result<(), DataError> {
        Ok(())
    }
    async fn maintenance(&self) -> Result<pm_domain::MaintenanceState, DataError> {
        Ok(pm_domain::MaintenanceState::default())
    }
    async fn schedule_policy(&self, _now: f64) -> Result<SchedulePolicyRecord, DataError> {
        Ok(SchedulePolicyRecord::default())
    }
    async fn notice_feed(
        &self,
        _now: f64,
        _query: &pm_domain::NoticeFeedQuery,
    ) -> Result<Vec<pm_domain::SiteNoticeRecord>, DataError> {
        Ok(Vec::new())
    }
    async fn cluster_live_snapshot(
        &self,
        _now: f64,
        _online_window_seconds: f64,
    ) -> Result<ClusterLiveRaw, DataError> {
        Ok(ClusterLiveRaw::default())
    }
    async fn live_projection_with_details(
        &self,
        _now: f64,
        _online_window_seconds: f64,
        _private: bool,
        _task_details: bool,
    ) -> Result<ClusterLiveRaw, DataError> {
        Ok(ClusterLiveRaw::default())
    }
    async fn dispatch_tasks(
        &self,
        _backend: &str,
    ) -> Result<Vec<pm_domain::DispatchTaskRow>, DataError> {
        Ok(Vec::new())
    }
    async fn dispatch_read_batch(
        &self,
        _task_ids: &[String],
        _now: f64,
        _include_failures: bool,
        _include_holes: bool,
    ) -> Result<pm_domain::DispatchReadBatch, DataError> {
        Ok(Default::default())
    }
    async fn broadcasts_overview(
        &self,
        _now: f64,
    ) -> Result<pm_domain::BroadcastOverviewRaw, DataError> {
        Ok(pm_domain::BroadcastOverviewRaw {
            schedule: SchedulePolicyRecord::default(),
            notices: Vec::new(),
            leases: Vec::new(),
        })
    }
}

/// Fetch real `LiveService` endpoints (`/api/verifiers`, `/api/cluster/live`,
/// `/api/admin/overview`) and assert they agree on capacity, status, jobs and
/// pool totals, returning all three payloads for extra hardcoded assertions.
pub(super) async fn assert_live_service_three_apis_agree(
    svc: &LiveService<StubClusterRepo, pm_data::MockSystemRepository>,
    now: f64,
) -> (Value, Value, Value) {
    let admin = admin_auth();
    let v = svc.cluster_verifiers(&admin, now).await.unwrap().payload;
    let live = svc
        .cluster_live(&admin, now, false, Some(now - 100.0), 300.0)
        .await
        .unwrap()
        .payload;
    let a = svc
        .admin_live_summary(&admin, now, Some(now - 100.0), 300.0)
        .await
        .unwrap();
    let online_v = &live["online"]["verifiers"];
    let admin_online_v = &a["online"]["verifiers"];
    assert_eq!(&v["capacity"], &online_v["capacity"]);
    assert_eq!(&v["capacity"], &admin_online_v["capacity"]);
    assert_eq!(&v["capacity_status"], &online_v["capacity_status"]);
    assert_eq!(&v["capacity_status"], &admin_online_v["capacity_status"]);
    for key in [
        "jobs",
        "jobs_reported",
        "online_workers",
        "total_workers",
        "busy_slots",
        "total_slots",
    ] {
        assert_eq!(v[key], online_v[key], "verifiers vs live {key}");
        assert_eq!(v[key], admin_online_v[key], "verifiers vs admin {key}");
    }
    (v, online_v.clone(), a)
}
