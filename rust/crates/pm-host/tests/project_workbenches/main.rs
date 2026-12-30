//! Exercise the opt-in project API through a migrated, standalone Host.
//! PostgreSQL is used directly only to allocate and clean up the test schema.

use pm_data::{PgPoolConfig, PgPoolHandle};
use pm_service::planner::generate_entity_id;
use reqwest::{Client, Method};
use serde_json::{json, Value};
use std::{
    env,
    net::TcpListener,
    process::{Child, Command},
    time::Duration,
};
use tokio::time::{sleep, timeout};

mod deliveries;
mod discovery;
mod project_setup;
mod public_browsing;
mod third_manifest;

use deliveries::{deliver, review_and_link};
use project_setup::{knowledge_entries, pause_and_upgrade, projects};

// Pinned bench.json snapshots, so CI needs neither sibling checkout.
// ProofMesh-Bench-725 @ 86e38ff78014d2fa58d3cff36f1db1d92acf30df
const PROBE: &str = include_str!("../fixtures/bench-725.json");
// ProofMesh-Bench-Lean4 @ 03231ed828957f711d64b8578b6a936b7ca99ab5
const LEAN: &str = include_str!("../fixtures/bench-lean4.json");
const BINDING: &str = "/alpha/benches/parity-725";
const REPORTS: &str = "/alpha/work/probe/deliveries";
// Deterministic excerpt from the pinned 725 probe. Reproduce with
// docs/PROJECT_WORKBENCHES.md. This hash includes the final LF.
const REPORT: &str = include_str!("../fixtures/bench-725-report.json");
const CONTENT_SHA256: &str = "9c846cfe9838ba1c04a3791244a5c127b7b07f12963d24c2bb188cb9bca7ad31";
const CONFIG_SHA256: &str = "820f66619a2f0fdf94a934d4c3fd8c2aa7caa6f56d21c855d893798a18db3ad3";

struct Host {
    child: Child,
    base: String,
    client: Client,
    secret: String,
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn command(dsn: &str, schema: &str) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_pm-host"));
    cmd.env_clear()
        .env("PROOFMESH_DATABASE_URL", dsn)
        .env("PROOFMESH_RUST_PG_SCHEMA", schema);
    if let Some(system_root) = env::var_os("SYSTEMROOT") {
        cmd.env("SYSTEMROOT", system_root);
    }
    cmd
}

impl Host {
    async fn start(dsn: &str, schema: &str, routes: &str, allow_planner_create: bool) -> Self {
        let addr = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let secret = generate_entity_id("http").unwrap();
        let child = command(dsn, schema)
            .env("PROOFMESH_RUST_BIND", addr.to_string())
            .env("PROOFMESH_RUST_ROUTES", routes)
            .env("PROOFMESH_RUST_PLANNER_CAN_CREATE_TASKS", allow_planner_create.to_string())
            .env("PROOFMESH_RUST_GITHUB_LOGIN", "1")
            .env("PROOFMESH_RUST_BACKGROUND_TASKS", "0")
            .env("PROOFMESH_RUST_BACKEND", "mock")
            .env("PROOFMESH_RUST_HOST_TOKEN", format!("Host-{secret}"))
            .env("PROOFMESH_RUST_MEMBER_TOKENS", format!(
                "Plan:Plan-{secret}:planner;Author:Author-{secret}:planner;Ada:Ada-{secret}:prover;Worker:Worker-{secret}:verifier;Admin:Admin-{secret}:admin"
            ))
            .env("RUST_LOG", "warn")
            .spawn().expect("start pm-host");
        let mut host = Self {
            child,
            base: format!("http://{addr}/api/v4/projects"),
            client: Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(5))
                .build()
                .unwrap(),
            secret,
        };
        timeout(Duration::from_secs(15), async {
            loop {
                assert_eq!(
                    host.child.try_wait().unwrap(),
                    None,
                    "Host exited during startup"
                );
                if tokio::net::TcpStream::connect(addr).await.is_ok() {
                    break;
                }
                sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("Host did not bind");
        host
    }

    async fn call(
        &self,
        actor: &str,
        method: Method,
        path: &str,
        body: &Value,
        status: u16,
    ) -> Value {
        let mut req = self
            .client
            .request(method.clone(), format!("{}{path}", self.base));
        if !actor.is_empty() {
            req = req.bearer_auth(format!("{actor}-{}", self.secret));
        }
        if method != Method::GET {
            req = req
                .header("Content-Type", "application/json")
                .body(body.to_string());
        }
        let response = req.send().await.unwrap();
        let actual = response.status();
        if actual.is_success() {
            assert_eq!(response.headers()["cache-control"], "no-store");
            if method == Method::GET {
                assert_eq!(response.headers()["vary"], "Authorization, Cookie");
            }
        }
        let text = response.text().await.unwrap();
        assert_eq!(actual.as_u16(), status, "{actor} {method} {path}: {text}");
        serde_json::from_str(&text).unwrap()
    }

    async fn get(&self, actor: &str, path: &str, status: u16) -> Value {
        self.call(actor, Method::GET, path, &Value::Null, status)
            .await
    }

    async fn post(&self, actor: &str, path: &str, body: &Value, status: u16) -> Value {
        self.call(actor, Method::POST, path, body, status).await
    }
}

fn probe(id: &str) -> Value {
    json!({"work_id":id, "bench_id":"parity-725", "manifest_version":"0.1.0",
        "kind":"hypothesis_probe", "title":"Check a sample",
        "spec":{"max_n":1006,"split":"explore","config_sha256":CONFIG_SHA256}})
}

async fn exercise(dsn: String, schema: String) {
    assert!(command(&dsn, &schema)
        .arg("--migrate")
        .status()
        .unwrap()
        .success());
    let host = Host::start(&dsn, &schema, "health,projects", true).await;
    let manifest = serde_json::from_str(PROBE).unwrap();
    discovery::exercise(&host, &manifest).await;
    projects(&host, &manifest).await;
    knowledge_entries(&host).await;
    pause_and_upgrade(&host, &manifest).await;
    let sample: Value = serde_json::from_str(REPORT).unwrap();
    assert_eq!(sample["config_sha256"], CONFIG_SHA256);
    let report = json!({"work_version":1,"lease_epoch":1,"request_id":"r1","kind":"probe_report",
        "input_fingerprint":format!("sha256:{CONFIG_SHA256}"),"config_sha256":sample["config_sha256"],
        "evidence_level":sample["proof_status"],"content":REPORT});
    let receipt = deliver(&host, &report).await;
    review_and_link(&host, receipt["delivery_id"].as_str().unwrap()).await;
    third_manifest::exercise(&host).await;
    public_browsing::exercise(&host, &dsn, &schema, &manifest).await;
    drop(host);

    let disabled = Host::start(&dsn, &schema, "none", false).await;
    assert_eq!(
        disabled.post("Author", REPORTS, &report, 404).await["error"],
        "project_route_not_found"
    );
    disabled.post("Plan", "", &json!({}), 404).await;
    for path in ["?limit=1", "/alpha/work", "/alpha/deliveries?pending=true"] {
        assert_eq!(
            disabled.get("Ada", path, 404).await["error"],
            "project_route_not_found"
        );
    }
    drop(disabled);

    let host = Host::start(&dsn, &schema, "health,projects", false).await;
    // The planner flag governs creation. Admin authority alone grants no project membership.
    let gamma = json!({"project_id":"gamma","title":"Gamma"});
    assert_eq!(
        host.post("Plan", "", &gamma, 403).await["error"],
        "planner_creation_disabled"
    );
    host.post("Plan", "/alpha/work", &probe("blocked"), 403)
        .await;
    host.post("Admin", "", &gamma, 200).await;
    host.get("Admin", "/alpha", 404).await;
    host.get("Plan", "/gamma", 404).await;
    assert_eq!(host.post("Author", REPORTS, &report, 200).await, receipt);
    let work = host.get("Ada", "/alpha/work/probe", 200).await;
    assert_eq!(work["status"], "ACCEPTED");
    assert_eq!(work["manifest"], manifest);
    let events: Vec<_> = work["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["event_kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        events,
        [
            "work.created",
            "work.claimed",
            "delivery.submitted",
            "delivery.accepted"
        ]
    );
    let resume = json!({"expected_revision":2,"enabled":true});
    host.call("Plan", Method::PUT, BINDING, &resume, 200).await;
    let claim = json!({"work_version":1,"expected_epoch":0});
    let lease = host
        .post("Ada", "/alpha/work/waiting/claim", &claim, 200)
        .await;
    assert_eq!(lease["manifest_version"], "0.1.0");
}

#[tokio::test]
async fn project_workbenches_over_http() {
    let Ok(dsn) = env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1"),
            "PROOFMESH_DATABASE_URL is required for the Host project test"
        );
        return;
    };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let schema = generate_entity_id("pm_projects").unwrap();
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin.pool())
        .await
        .unwrap();
    let result = tokio::spawn(exercise(dsn, schema.clone())).await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
    result.unwrap();
}
