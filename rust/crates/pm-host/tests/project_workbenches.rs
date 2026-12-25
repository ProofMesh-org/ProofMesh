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

#[path = "project_workbenches/discovery.rs"]
mod discovery;
#[path = "project_workbenches/public_browsing.rs"]
mod public_browsing;

// Pinned bench.json snapshots, so CI needs neither sibling checkout.
// ProofMesh-Bench-725 @ 86e38ff78014d2fa58d3cff36f1db1d92acf30df
const PROBE: &str = include_str!("fixtures/bench-725.json");
// ProofMesh-Bench-Lean4 @ 03231ed828957f711d64b8578b6a936b7ca99ab5
const LEAN: &str = include_str!("fixtures/bench-lean4.json");
const BINDING: &str = "/alpha/benches/parity-725";
const REPORTS: &str = "/alpha/work/probe/deliveries";
// Deterministic excerpt from the pinned 725 probe. Reproduce with
// docs/PROJECT_WORKBENCHES.md. This hash includes the final LF.
const REPORT: &str = include_str!("fixtures/bench-725-report.json");
const CONTENT_SHA256: &str = "9c846cfe9838ba1c04a3791244a5c127b7b07f12963d24c2bb188cb9bca7ad31";
const CONFIG_SHA256: &str = "820f66619a2f0fdf94a934d4c3fd8c2aa7caa6f56d21c855d893798a18db3ad3";

#[path = "project_workbenches/third_manifest.rs"]
mod third_manifest;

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
            .env("PROOFMESH_CAPABILITIES", routes)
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

async fn projects(host: &Host, probe_manifest: &Value) {
    let alpha = json!({"project_id":"alpha","title":"Alpha","members":["Author","Ada","Worker"]});
    host.post("", "", &alpha, 401).await;
    assert_eq!(
        host.post("Host", "", &alpha, 403).await["error"],
        "named_member_required"
    );
    host.post("Ada", "", &alpha, 403).await;
    assert_eq!(host.post("Plan", "", &alpha, 200).await["owner_id"], "Plan");
    host.post(
        "Plan",
        "",
        &json!({"project_id":"beta","title":"Beta"}),
        200,
    )
    .await;
    host.get("Worker", "/alpha", 403).await;
    host.get("Ada", "/beta", 404).await;
    host.get("Ada", "/alpha?actor=Plan", 400).await;
    host.get("Plan", "/alpha/unknown", 404).await;

    let lean: Value = serde_json::from_str(LEAN).unwrap();
    let binding = json!({"expected_revision":0,"enabled":true,"manifest":probe_manifest});
    host.call("Author", Method::PUT, BINDING, &binding, 403)
        .await;
    let mut invalid = binding.clone();
    invalid["manifest"]["delivery_kinds"]["probe_report"]["auto_accept_on_verify_pass"] =
        json!(true);
    host.call("Plan", Method::PUT, BINDING, &invalid, 400).await;
    let mut invalid = binding.clone();
    invalid["manifest"]["delivery_kinds"]["probe_report"]["capabilities"] =
        json!(["lab725:holdout-check"]);
    host.call("Plan", Method::PUT, BINDING, &invalid, 400).await;
    let mut invalid = binding.clone();
    invalid["manifest"]["delivery_kinds"]["probe_report"]["capabilites"] =
        json!(["lab725:typo-check"]);
    host.call("Plan", Method::PUT, BINDING, &invalid, 400).await;
    for p in ["alpha", "beta"] {
        for manifest in [probe_manifest, &lean] {
            let path = format!("/{p}/benches/{}", manifest["bench_id"].as_str().unwrap());
            let body = json!({"expected_revision":0,"enabled":true,"manifest":manifest});
            assert_eq!(
                host.call("Plan", Method::PUT, &path, &body, 200).await["revision"],
                1
            );
        }
        host.post("Plan", &format!("/{p}/work"), &probe("probe"), 200)
            .await;
    }
    host.call("Plan", Method::PUT, BINDING, &binding, 409).await;
    host.post("Ada", "/alpha/work", &probe("waiting"), 403)
        .await;
    host.post("Plan", "/alpha/work", &probe("waiting"), 200)
        .await;
    let mut wrong_kind = probe("wrong-kind");
    wrong_kind["kind"] = json!("theorem_node");
    assert_eq!(
        host.post("Plan", "/alpha/work", &wrong_kind, 409).await["error"],
        "unsupported_work_kind"
    );
    let mut invalid = probe("extra");
    invalid["author_id"] = json!("Plan");
    host.post("Plan", "/alpha/work", &invalid, 400).await;
    let oversized = json!({"padding":"x".repeat(129 * 1024)});
    host.post("Plan", "/alpha/work", &oversized, 413).await;
}

async fn knowledge_entries(host: &Host) {
    let path = "/alpha/knowledge";
    let first = json!({
        "entry_id": "barrier-1",
        "kind": "barrier",
        "title": "Parity barrier notes",
        "content": "Vaughan toolkit barrier with omega estimates",
        "tags": ["vaughan", "barrier"],
        "metadata": {"toolkit": "vaughan", "revision": 2}
    });
    host.post("Ada", path, &first, 403).await;
    let first_receipt = host.post("Plan", path, &first, 200).await;
    assert_eq!(first_receipt["entry_id"], "barrier-1");
    assert_eq!(host.post("Plan", path, &first, 200).await, first_receipt);

    let mut conflict = first.clone();
    conflict["content"] = json!("changed after the original receipt");
    assert_eq!(
        host.post("Plan", path, &conflict, 409).await["error"],
        "knowledge_entry_conflict"
    );

    let second = json!({
        "entry_id": "case-1",
        "kind": "case",
        "title": "Reflection case",
        "content": "uses Vaughan reflected shift",
        "tags": ["vaughan", "case"]
    });
    let receipt = host.post("Plan", path, &second, 200).await;
    assert_eq!(receipt["metadata"], json!({}));
    let third = json!({
        "entry_id": "lemma-1",
        "kind": "lemma",
        "title": "Helper lemma",
        "content": "omega bound lemma",
        "tags": ["omega"],
        "metadata": {"source": "synthetic"}
    });
    host.post("Plan", path, &third, 200).await;

    let list = host.get("Ada", path, 200).await;
    let ids: Vec<&str> = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["entry_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["barrier-1", "case-1", "lemma-1"]);
    assert_eq!(list["next_after"], Value::Null);
    assert!(list["items"][0].get("content").is_none());
    assert!(list["items"][0]["content_preview"]
        .as_str()
        .unwrap()
        .contains("Vaughan"));

    let by_kind = host.get("Ada", "/alpha/knowledge?kind=case", 200).await;
    assert_eq!(by_kind["items"].as_array().unwrap().len(), 1);
    assert_eq!(by_kind["items"][0]["entry_id"], "case-1");
    let by_tag = host.get("Ada", "/alpha/knowledge?tag=vaughan", 200).await;
    assert_eq!(by_tag["items"].as_array().unwrap().len(), 2);
    let by_query = host.get("Ada", "/alpha/knowledge?q=Vaughan", 200).await;
    assert_eq!(by_query["items"].as_array().unwrap().len(), 2);
    // #1031: q is full-text only (index-backed); bare substrings no longer match.
    let substring = host.get("Ada", "/alpha/knowledge?q=Vaugh", 200).await;
    assert_eq!(substring["items"].as_array().unwrap().len(), 0);
    let scoped = host
        .get("Ada", "/alpha/knowledge?q=Vaughan&kind=case", 200)
        .await;
    assert_eq!(scoped["items"].as_array().unwrap().len(), 1);
    assert_eq!(scoped["items"][0]["entry_id"], "case-1");

    let first_page = host.get("Ada", "/alpha/knowledge?limit=1", 200).await;
    assert_eq!(first_page["items"][0]["entry_id"], "barrier-1");
    assert_eq!(first_page["next_after"], "barrier-1");
    let second_page = host
        .get("Ada", "/alpha/knowledge?limit=1&after=barrier-1", 200)
        .await;
    assert_eq!(second_page["items"][0]["entry_id"], "case-1");
    assert_eq!(second_page["next_after"], "case-1");

    let detail = host.get("Ada", "/alpha/knowledge/case-1", 200).await;
    assert_eq!(detail["content"], second["content"]);
    assert_eq!(detail["metadata"], json!({}));
    assert_eq!(
        host.get("Ada", "/beta/knowledge", 404).await["error"],
        "project_resource_not_found"
    );
    assert_eq!(
        host.get("Ada", "/alpha/knowledge/missing", 404).await["error"],
        "project_resource_not_found"
    );
    host.get("Ada", "/alpha/knowledge?claimable=true", 400)
        .await;
    host.get("Ada", "/alpha/knowledge?pending=true", 400).await;
    host.get("Ada", "/alpha/work?kind=barrier", 400).await;

    let mut unknown_field = second.clone();
    unknown_field["extra"] = json!(true);
    host.post("Plan", path, &unknown_field, 400).await;
    let mut bad_metadata = third.clone();
    bad_metadata["entry_id"] = json!("bad-meta");
    bad_metadata["metadata"] = json!(["not", "an", "object"]);
    assert_eq!(
        host.post("Plan", path, &bad_metadata, 400).await["error"],
        "invalid_project_request"
    );
}

async fn pause_and_upgrade(host: &Host, original: &Value) {
    let claim = json!({"work_version":1,"expected_epoch":0});
    let lease = host
        .post("Author", "/alpha/work/probe/claim", &claim, 200)
        .await;
    assert_eq!(lease["holder_id"], "Author");
    assert_eq!(lease["lease_epoch"], 1);
    host.post("Ada", "/alpha/work/probe/claim", &claim, 409)
        .await;

    // Remove the old delivery kind. An existing lease must still use its pinned manifest.
    let mut upgrade = json!({"expected_revision":1,"enabled":false,"manifest":original});
    upgrade["manifest"]["delivery_kinds"] = json!({"replacement":{}});
    assert_eq!(
        host.call("Plan", Method::PUT, BINDING, &upgrade, 409).await["error"],
        "manifest_version_immutable"
    );
    upgrade["manifest"]["version"] = json!("0.2.0");
    assert_eq!(
        host.call("Plan", Method::PUT, BINDING, &upgrade, 200).await["revision"],
        2
    );
    let project = host.get("Ada", "/alpha", 200).await;
    let benches = project["benches"].as_array().unwrap();
    assert_eq!(benches.len(), 2);
    let paused = benches
        .iter()
        .find(|b| b["bench_id"] == "parity-725")
        .unwrap();
    assert_eq!(paused["enabled"], false);
    assert_eq!(paused["manifest"], upgrade["manifest"]);
    let lean = benches
        .iter()
        .find(|b| b["bench_id"] == "lean4-proof")
        .unwrap();
    assert_eq!(lean["enabled"], true);
    assert_eq!(lean["manifest_version"], "0.1.0");
    assert_eq!(
        host.post("Ada", "/alpha/work/waiting/claim", &claim, 409)
            .await["error"],
        "bench_paused"
    );
    assert_eq!(
        host.post("Plan", "/alpha/work", &probe("new"), 409).await["error"],
        "bench_paused"
    );
    let other = host
        .post("Plan", "/beta/work/probe/claim", &claim, 200)
        .await;
    assert_eq!(other["manifest_version"], "0.1.0");
    assert_eq!(
        host.get("Ada", "/alpha/work/probe", 200).await["manifest"],
        *original
    );
}

async fn deliver(host: &Host, report: &Value) -> Value {
    host.post("Ada", REPORTS, report, 409).await;
    for (key, value, status) in [
        ("work_version", json!(2), 409),
        ("lease_epoch", json!(2), 409),
        ("kind", json!("replacement"), 409),
        ("config_sha256", json!("invalid"), 400),
        ("verification_status", json!("verified"), 400),
    ] {
        let mut invalid = report.clone();
        invalid[key] = value;
        host.post("Author", REPORTS, &invalid, status).await;
    }
    let (receipt, replay) = tokio::join!(
        host.post("Author", REPORTS, report, 200),
        host.post("Author", REPORTS, report, 200)
    );
    assert_eq!(receipt, replay);
    assert_eq!(receipt["content_sha256"], CONTENT_SHA256);
    assert_eq!(receipt["author_id"], "Author");
    assert_eq!(receipt["manifest_version"], "0.1.0");
    assert_eq!(receipt["version"], 1);
    let mut changed = report.clone();
    changed["content"] = json!("different");
    assert_eq!(
        host.post("Author", REPORTS, &changed, 409).await["error"],
        "request_id_conflict"
    );
    receipt
}

async fn review_and_link(host: &Host, id: &str) {
    let path = format!("/alpha/deliveries/{id}");
    let review = format!("{path}/review");
    let accept = json!({"version":1,"decision":"accepted","note":"Sample inspected"});
    let mut theorem = json!({"work_id":"theorem","bench_id":"lean4-proof","manifest_version":"0.1.0",
        "kind":"theorem_node","title":"Formalize the hypothesis","spec":{},
        "source":{"delivery_id":id,"version":1}});
    assert_eq!(
        host.get("Ada", &path, 200).await["review_status"],
        "pending"
    );
    host.post("Plan", "/alpha/work", &theorem, 409).await;
    host.post("Ada", &review, &accept, 403).await;
    let mut stale = accept.clone();
    stale["version"] = json!(2);
    assert_eq!(
        host.post("Plan", &review, &stale, 409).await["error"],
        "delivery_version_changed"
    );
    assert_eq!(
        host.post("Author", &review, &accept, 403).await["error"],
        "self_review_forbidden"
    );
    let accepted = host.post("Plan", &review, &accept, 200).await;
    assert_eq!(host.post("Plan", &review, &accept, 200).await, accepted);
    let delivery = host.get("Ada", &path, 200).await;
    assert_eq!(delivery["content"], REPORT);
    assert_eq!(delivery["evidence_level"], "numerical");
    assert_eq!(delivery["config_sha256"], CONFIG_SHA256);
    assert_eq!(
        delivery["input_fingerprint"],
        format!("sha256:{CONFIG_SHA256}")
    );
    assert_eq!(delivery["review_status"], "accepted");
    assert_eq!(delivery["review_note"], accept["note"]);
    assert_eq!(delivery["verification_status"], "unverified");

    // Even the owner of both projects cannot link alpha's accepted result in beta.
    host.get("Plan", &format!("/beta/deliveries/{id}"), 404)
        .await;
    host.post("Plan", "/beta/work", &theorem, 404).await;
    theorem["source"]["version"] = json!(2);
    host.post("Plan", "/alpha/work", &theorem, 409).await;
    theorem["source"]["version"] = json!(1);
    let (link, replay) = tokio::join!(
        host.post("Plan", "/alpha/work", &theorem, 200),
        host.post("Plan", "/alpha/work", &theorem, 200)
    );
    assert_eq!(link, replay);
    // One decomposition delivery may fan out to multiple child work items.
    theorem["work_id"] = json!("theorem-two");
    host.post("Plan", "/alpha/work", &theorem, 200).await;
    let available = host.get("Ada", "/alpha/work?claimable=true", 200).await;
    let target = &available["items"][0];
    assert_eq!(target["work_id"], "theorem");
    assert_eq!(target["source_delivery_id"], id);
    assert_eq!(target["source_version"], 1);
    let detail = format!("/alpha/work/{}", target["work_id"].as_str().unwrap());
    let work = host.get("Ada", &detail, 200).await;
    let source = format!(
        "/alpha/deliveries/{}",
        target["source_delivery_id"].as_str().unwrap()
    );
    assert_eq!(host.get("Ada", &source, 200).await["content"], REPORT);
    assert_eq!(work["status"], "OPEN");
    assert_eq!(work["verification_status"], "unverified");
    assert_eq!(work["events"].as_array().unwrap().len(), 1);
    assert_eq!(
        work["source"],
        json!({"project_id":"alpha","work_id":"probe","delivery_id":id,
        "version":1,"content_sha256":CONTENT_SHA256,"evidence_level":"numerical",
        "verification_status":"unverified","review_status":"accepted","reviewer_id":"Plan"})
    );

    // The other bench must remain operational throughout the pause.
    let claim = json!({"work_version":1,"expected_epoch":0});
    let lease = host
        .post("Ada", "/alpha/work/theorem/claim", &claim, 200)
        .await;
    assert_eq!(lease["bench_id"], "lean4-proof");
    assert_eq!(lease["holder_id"], "Ada");

    // A merge work item can reference multiple accepted child deliveries.
    let second_work = json!({
        "work_id": "z-second-proof",
        "bench_id": "lean4-proof",
        "manifest_version": "0.1.0",
        "kind": "theorem_node",
        "title": "Second child proof",
        "spec": {}
    });
    host.post("Plan", "/alpha/work", &second_work, 200).await;
    host.post(
        "Ada",
        "/alpha/work/z-second-proof/claim",
        &json!({"work_version":1,"expected_epoch":0}),
        200,
    )
    .await;
    let second_report = json!({
        "work_version": 1,
        "lease_epoch": 1,
        "request_id": "r-second",
        "kind": "leaf_proof",
        "input_fingerprint": format!("sha256:{CONFIG_SHA256}"),
        "config_sha256": CONFIG_SHA256,
        "evidence_level": "numerical",
        "content": "second accepted child proof"
    });
    let second_receipt = host
        .post(
            "Ada",
            "/alpha/work/z-second-proof/deliveries",
            &second_report,
            200,
        )
        .await;
    let second_id = second_receipt["delivery_id"].as_str().unwrap();
    host.post(
        "Plan",
        &format!("/alpha/deliveries/{second_id}/review"),
        &json!({"version":1,"decision":"accepted","note":"Second child inspected"}),
        200,
    )
    .await;

    let merge = json!({
        "work_id": "z-merge-proof",
        "bench_id": "lean4-proof",
        "manifest_version": "0.1.0",
        "kind": "theorem_node",
        "title": "Merge child proofs",
        "spec": {},
        "sources": [
            {"delivery_id": second_id, "version": 1},
            {"delivery_id": id, "version": 1}
        ]
    });
    let merge_receipt = host.post("Plan", "/alpha/work", &merge, 200).await;
    assert_eq!(merge_receipt["sources"].as_array().unwrap().len(), 2);
    assert_eq!(
        host.post("Plan", "/alpha/work", &merge, 200).await,
        merge_receipt
    );
    let merge_detail = host.get("Ada", "/alpha/work/z-merge-proof", 200).await;
    let merge_sources = merge_detail["sources"].as_array().unwrap();
    assert_eq!(merge_sources.len(), 2);
    assert!(merge_sources
        .iter()
        .all(|source| source["review_status"] == "accepted"));
    assert_eq!(
        merge_detail["source"]["delivery_id"],
        merge_receipt["sources"][0]["delivery_id"]
    );
    // #1031: the work list carries the same source set as the detail view.
    let listed = host.get("Ada", "/alpha/work?after=z-merge-proo", 200).await;
    let merge_row = &listed["items"][0];
    assert_eq!(merge_row["work_id"], "z-merge-proof");
    let listed_sources: Vec<(Value, Value)> = merge_row["sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| (s["delivery_id"].clone(), s["version"].clone()))
        .collect();
    let detail_sources: Vec<(Value, Value)> = merge_sources
        .iter()
        .map(|s| (s["delivery_id"].clone(), s["version"].clone()))
        .collect();
    assert_eq!(listed_sources, detail_sources);

    let mut both = merge.clone();
    both["work_id"] = json!("bad-both");
    both["source"] = json!({"delivery_id": id, "version": 1});
    assert_eq!(
        host.post("Plan", "/alpha/work", &both, 400).await["error"],
        "invalid_project_request"
    );
    let mut duplicate_sources = merge.clone();
    duplicate_sources["work_id"] = json!("bad-duplicate");
    duplicate_sources["sources"] = json!([
        {"delivery_id": id, "version": 1},
        {"delivery_id": id, "version": 1}
    ]);
    assert_eq!(
        host.post("Plan", "/alpha/work", &duplicate_sources, 400)
            .await["error"],
        "invalid_project_request"
    );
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
