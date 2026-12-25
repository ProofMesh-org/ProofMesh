//! #920: exercise a lost receipt and a failed commit across the project HTTP API.
//! SQL is confined to a disposable schema for fault injection and durable counts.

use pm_data::{PgPoolConfig, PgPoolHandle};
use pm_service::planner::generate_entity_id;
use reqwest::{Client, Method, RequestBuilder};
use serde_json::{json, Value};
use std::{
    env,
    net::TcpListener,
    process::{Child, Command},
    time::Duration,
};
use tokio::time::{sleep, timeout};

const WORK: &str = "/alpha/work/probe";
const SUBMIT: &str = "/alpha/work/probe/deliveries";
const REPORT: &str = include_str!("fixtures/bench-725-report.json");
const DIGEST: &str = "9c846cfe9838ba1c04a3791244a5c127b7b07f12963d24c2bb188cb9bca7ad31";

struct Host {
    child: Child,
    url: String,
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
    async fn start(dsn: &str, schema: &str) -> Self {
        let addr = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let secret = generate_entity_id("drill").unwrap();
        let child = command(dsn, schema)
            .env("PROOFMESH_RUST_BIND", addr.to_string())
            .env("PROOFMESH_CAPABILITIES", "health,projects")
            .env("PROOFMESH_RUST_PLANNER_CAN_CREATE_TASKS", "true")
            .env("PROOFMESH_RUST_BACKGROUND_TASKS", "0")
            .env("PROOFMESH_RUST_BACKEND", "mock")
            .env("PROOFMESH_RUST_MEMBER_TOKENS", format!(
                "Plan:Plan-{secret}:planner;Author:Author-{secret}:prover;Next:Next-{secret}:prover;Ada:Ada-{secret}:prover"
            ))
            .env("RUST_LOG", "warn")
            .spawn().expect("start pm-host");
        let mut host = Self {
            child,
            url: format!("http://{addr}/api/v4/projects"),
            client: Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(5))
                .build()
                .unwrap(),
            secret,
        };
        timeout(Duration::from_secs(15), async {
            loop {
                assert!(
                    host.child.try_wait().unwrap().is_none(),
                    "Host exited on startup"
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

    fn request(&self, actor: &str, method: Method, path: &str, body: &Value) -> RequestBuilder {
        let req = self
            .client
            .request(method.clone(), format!("{}{path}", self.url))
            .bearer_auth(format!("{actor}-{}", self.secret));
        if method == Method::GET {
            req
        } else {
            req.header("Content-Type", "application/json")
                .body(body.to_string())
        }
    }

    async fn call(
        &self,
        actor: &str,
        method: Method,
        path: &str,
        body: &Value,
        expected: u16,
    ) -> Value {
        let response = self
            .request(actor, method.clone(), path, body)
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        let text = response.text().await.unwrap();
        assert_eq!(status, expected, "{actor} {method} {path}: {text}");
        serde_json::from_str(&text).unwrap()
    }

    async fn get(&self, path: &str) -> Value {
        self.call("Ada", Method::GET, path, &Value::Null, 200).await
    }

    async fn post(&self, actor: &str, path: &str, body: &Value) -> Value {
        self.call(actor, Method::POST, path, body, 200).await
    }

    async fn claim(&self, actor: &str, version: i64, epoch: i64) {
        let body = json!({"work_version":version,"expected_epoch":epoch});
        let lease = self.post(actor, &format!("{WORK}/claim"), &body).await;
        assert_eq!(lease["holder_id"], actor);
        assert_eq!(lease["work_version"], version);
        assert_eq!(lease["lease_epoch"], epoch + 1);
    }

    async fn reject(&self, actor: &str, body: &Value, error: &str) {
        assert_eq!(
            self.call(actor, Method::POST, SUBMIT, body, 409).await["error"],
            error
        );
    }
}

fn submission(version: i64, epoch: i64, key: &str) -> Value {
    let sample: Value = serde_json::from_str(REPORT).unwrap();
    let config = sample["config_sha256"].as_str().unwrap();
    json!({"work_version":version,"lease_epoch":epoch,"request_id":key,"kind":"probe_report",
        "input_fingerprint":format!("sha256:{config}"),"config_sha256":config,
        "evidence_level":"numerical","content":REPORT})
}

async fn seed(host: &Host) {
    host.post(
        "Plan",
        "",
        &json!({"project_id":"alpha","title":"Drill","members":["Author","Next","Ada"]}),
    )
    .await;
    for fixture in [
        include_str!("fixtures/bench-725.json"),
        include_str!("fixtures/bench-lean4.json"),
    ] {
        let manifest: Value = serde_json::from_str(fixture).unwrap();
        let path = format!("/alpha/benches/{}", manifest["bench_id"].as_str().unwrap());
        let body = json!({"expected_revision":0,"enabled":true,"manifest":manifest});
        host.call("Plan", Method::PUT, &path, &body, 200).await;
    }
    let sample: Value = serde_json::from_str(REPORT).unwrap();
    host.post(
        "Plan",
        "/alpha/work",
        &json!({"work_id":"probe","bench_id":"parity-725",
        "manifest_version":"0.1.0","kind":"hypothesis_probe","title":"Probe",
        "spec":{"max_n":1006,"split":"explore","config_sha256":sample["config_sha256"]}}),
    )
    .await;
    host.claim("Author", 1, 0).await;
}

// Count both sides independently so a missing event cannot hide a delivery.
async fn counts(db: &PgPoolHandle, expected: i64) {
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM pm_deliveries),
                (SELECT count(*) FROM pm_work_events WHERE event_kind='delivery.submitted')",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(counts, (expected, expected));
}

async fn revise_and_reclaim(host: &Host, db: &PgPoolHandle, first: &Value, receipt: &Value) {
    let id = receipt["delivery_id"].as_str().unwrap();
    let path = format!("/alpha/deliveries/{id}");
    host.post(
        "Plan",
        &format!("{path}/review"),
        &json!({"version":1,"decision":"needs_revision","note":"Restore trailing LF"}),
    )
    .await;
    let work = host.get(WORK).await;
    assert_eq!(work["status"], "OPEN");
    assert_eq!(work["work_version"], 2);
    assert!(work["delivery_id"].is_null());
    host.claim("Author", 2, 1).await;
    // Isolate stale version from stale epoch and reject reuse of a committed ID.
    host.reject(
        "Author",
        &submission(1, 2, "old-version"),
        "stale_work_or_lease",
    )
    .await;
    host.reject("Author", &submission(2, 2, "r1"), "request_id_conflict")
        .await;
    let changed = sqlx::query(
        "UPDATE pm_work_items SET expires_at=clock_timestamp()-interval '1 second'
         WHERE project_id='alpha' AND work_id='probe' AND version=2 AND lease_epoch=2",
    )
    .execute(db.pool())
    .await
    .unwrap();
    assert_eq!(changed.rows_affected(), 1);
    let expired = submission(2, 2, "expired");
    host.reject("Author", &expired, "stale_work_or_lease").await;
    assert_eq!(host.get(WORK).await["status"], "OPEN");
    host.claim("Next", 2, 2).await;
    let leased = host.get(WORK).await;
    host.reject("Author", &expired, "stale_work_or_lease").await;
    host.reject("Next", &expired, "stale_work_or_lease").await;
    host.reject(
        "Author",
        &submission(2, 3, "wrong-holder"),
        "stale_work_or_lease",
    )
    .await;
    assert_eq!(host.post("Author", SUBMIT, first).await, *receipt);
    assert_eq!(host.get(WORK).await, leased);
    assert_eq!(host.get(&path).await["review_status"], "needs_revision");
    counts(db, 1).await;
}

async fn fail_then_retry(host: &Host, db: &PgPoolHandle) -> Value {
    let before = host.get(WORK).await;
    assert_eq!(before["status"], "LEASED");
    assert_eq!(before["holder_id"], "Next");
    assert_eq!(before["lease_epoch"], 3);
    assert!(before["expires_at"].is_string());
    assert!(before["delivery_id"].is_null());
    // Fail the last insert of version 2 only, preserving the committed v1 event.
    sqlx::query(
        "ALTER TABLE pm_work_events ADD CONSTRAINT drill_event_failure
                 CHECK (work_version <> 2 OR event_kind <> 'delivery.submitted')",
    )
    .execute(db.pool())
    .await
    .unwrap();
    let revised = submission(2, 3, "r2");
    let failure = host.call("Next", Method::POST, SUBMIT, &revised, 500).await;
    assert_eq!(failure["error"], "internal_error");
    assert_eq!(host.get(WORK).await, before);
    counts(db, 1).await;
    sqlx::query("ALTER TABLE pm_work_events DROP CONSTRAINT drill_event_failure")
        .execute(db.pool())
        .await
        .unwrap();
    let receipt = host.post("Next", SUBMIT, &revised).await;
    assert_eq!(receipt["version"], 2);
    assert_eq!(receipt["content_sha256"], DIGEST);
    assert_eq!(host.post("Next", SUBMIT, &revised).await, receipt);
    counts(db, 2).await;
    receipt
}

async fn accept_and_trace(host: &Host, receipt: &Value) {
    let id = receipt["delivery_id"].as_str().unwrap();
    let review = json!({"version":2,"decision":"accepted","note":"Checked sample bytes"});
    host.post("Plan", &format!("/alpha/deliveries/{id}/review"), &review)
        .await;
    let theorem = json!({"work_id":"spacing","bench_id":"lean4-proof","manifest_version":"0.1.0",
        "kind":"theorem_node","title":"Sample spacing","spec":{"statement":"1002 - 1000 = 2"},
        "source":{"delivery_id":id,"version":receipt["version"]}});
    host.post("Plan", "/alpha/work", &theorem).await;
    let work = host.get("/alpha/work/spacing").await;
    assert_eq!(work["status"], "OPEN");
    assert_eq!(work["verification_status"], "unverified");
    let source = &work["source"];
    assert_eq!(source["delivery_id"], id);
    assert_eq!(source["version"], 2);
    assert_eq!(source["content_sha256"], DIGEST);
    let source_id = source["delivery_id"].as_str().unwrap();
    let report = host.get(&format!("/alpha/deliveries/{source_id}")).await;
    assert_eq!(report["version"], source["version"]);
    assert_eq!(report["content_sha256"], source["content_sha256"]);
    assert_eq!(report["content"], REPORT);
    assert_eq!(report["review_status"], "accepted");
    assert_eq!(report["reviewer_id"], "Plan");
    assert_eq!(report["review_note"], review["note"]);
    assert_eq!(report["evidence_level"], "numerical");
    assert_eq!(report["verification_status"], "unverified");
    host.post(
        "Ada",
        "/alpha/work/spacing/claim",
        &json!({"work_version":1,"expected_epoch":0}),
    )
    .await;
}

async fn exercise(dsn: String, schema: String) {
    assert!(command(&dsn, &schema)
        .arg("--migrate")
        .status()
        .unwrap()
        .success());
    let db = PgPoolHandle::connect_isolated(&PgPoolConfig::new(&dsn).with_schema(&schema))
        .await
        .unwrap();
    let host = Host::start(&dsn, &schema).await;
    seed(&host).await;
    let mut first = submission(1, 1, "r1");
    first["content"] = json!(REPORT.strip_suffix('\n').unwrap());
    // Headers establish success. Discard the receipt body and restart the Host
    // before attempting recovery with only the caller's original submission.
    let response = host
        .request("Author", Method::POST, SUBMIT, &first)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    drop(response);
    drop(host);
    counts(&db, 1).await;

    let host = Host::start(&dsn, &schema).await;
    let committed = host.get(WORK).await;
    assert_eq!(committed["status"], "SUBMITTED");
    let receipt = host.post("Author", SUBMIT, &first).await;
    assert_eq!(receipt["delivery_id"], committed["delivery_id"]);
    assert_eq!(receipt["version"], 1);
    assert_ne!(receipt["content_sha256"], DIGEST);
    assert_eq!(host.get(WORK).await, committed);
    counts(&db, 1).await;
    revise_and_reclaim(&host, &db, &first, &receipt).await;
    let revised = fail_then_retry(&host, &db).await;
    assert_ne!(receipt["delivery_id"], revised["delivery_id"]);
    accept_and_trace(&host, &revised).await;
    let accepted = host.get(WORK).await;
    assert_eq!(accepted["status"], "ACCEPTED");
    assert_eq!(accepted["delivery_id"], revised["delivery_id"]);
    assert_eq!(host.post("Author", SUBMIT, &first).await, receipt);
    assert_eq!(host.get(WORK).await, accepted);
    counts(&db, 2).await;
    db.close().await;
}

#[tokio::test]
async fn project_delivery_recovery_over_http() {
    let Ok(dsn) = env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1"),
            "PROOFMESH_DATABASE_URL is required for the project recovery drill"
        );
        return;
    };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let schema = generate_entity_id("pm_drill").unwrap();
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin.pool())
        .await
        .unwrap();
    // Run in a separate task so an assertion failure still drops the test schema.
    let result = tokio::spawn(exercise(dsn, schema.clone())).await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
    result.unwrap();
}
