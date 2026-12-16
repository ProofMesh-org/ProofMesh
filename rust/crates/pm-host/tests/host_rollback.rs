//! Exercise two real Host binaries on one disposable PG16 schema. See docs/host-rollback.md.

use pm_data::{PgPoolConfig, PgPoolHandle};
use pm_service::planner::generate_entity_id;
use reqwest::{Client, RequestBuilder};
use serde_json::{json, Value};
use std::{
    env,
    net::TcpListener,
    path::Path,
    process::{Child, Command},
    time::Duration,
};
use tokio::time::{sleep, timeout};

struct Drill {
    dsn: String,
    schema: String,
    planner: String,
    prover: String,
}

struct Host {
    child: Child,
    url: String,
    client: Client,
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drill {
    fn command(&self, binary: &Path) -> Command {
        let mut cmd = Command::new(binary);
        cmd.env_clear()
            .env("PROOFMESH_DATABASE_URL", &self.dsn)
            .env("PROOFMESH_RUST_PG_SCHEMA", &self.schema);
        cmd
    }

    fn migrate(&self, binary: &Path) {
        assert!(self
            .command(binary)
            .arg("--migrate")
            .status()
            .unwrap()
            .success());
    }

    async fn start(&self, binary: &Path) -> Host {
        let addr = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let child = self
            .command(binary)
            .env("PROOFMESH_RUST_BIND", addr.to_string())
            .env("PROOFMESH_RUST_ROUTES", "health,tasks,planner,mcp")
            .env("PROOFMESH_RUST_PLANNER_CAN_CREATE_TASKS", "1")
            .env("PROOFMESH_RUST_BACKGROUND_TASKS", "0")
            .env("PROOFMESH_RUST_BACKEND", "mock")
            .env(
                "PROOFMESH_RUST_MEMBER_TOKENS",
                format!("Plan:{}:planner;Ada:{}:prover", self.planner, self.prover),
            )
            .env("RUST_LOG", "warn")
            .spawn()
            .expect("start pm-host");
        let mut host = Host {
            child,
            url: format!("http://{addr}"),
            client: Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(5))
                .build()
                .unwrap(),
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
}

async fn request(builder: RequestBuilder) -> Value {
    let response = builder.send().await.unwrap();
    let status = response.status();
    let body = response.text().await.unwrap();
    assert!(status.is_success(), "Host returned {status}: {body}");
    serde_json::from_str(&body).unwrap()
}

impl Host {
    async fn call(&self, drill: &Drill, name: &str, arguments: &Value) -> Value {
        let response = request(
            self.client
                .post(format!("{}/mcp", self.url))
                .bearer_auth(&drill.prover)
                .header("Content-Type", "application/json")
                .body(
                    json!({
                        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                        "params": {"name": name, "arguments": arguments}
                    })
                    .to_string(),
                ),
        )
        .await;
        assert_eq!(response["result"]["isError"], false, "{name}: {response}");
        serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    async fn check_task_and_renew(&self, drill: &Drill, lease: &Value) {
        let task = request(
            self.client
                .get(format!("{}/api/tasks/T-drill", self.url))
                .bearer_auth(&drill.planner),
        )
        .await;
        assert_eq!(task["task_id"], "T-drill");
        assert_eq!(task["nodes"][0]["node_id"], lease["node_id"]);
        assert_eq!(task["nodes"][0]["claimed_by"], lease["agent_id"]);
        let renewed = self.call(drill, "renew_lease", lease).await;
        assert_eq!(renewed["lease_epoch"], lease["lease_epoch"]);
        assert_eq!(renewed["status"], "LEASED");
        assert!(renewed["remaining_seconds"].as_f64().unwrap() > 0.0);
    }
}

async fn ledger(pool: &PgPoolHandle) -> Vec<(i32, String, String, f64)> {
    sqlx::query_as(
        "SELECT version, name, checksum, applied_at FROM schema_migrations ORDER BY version",
    )
    .fetch_all(pool.pool())
    .await
    .unwrap()
}

async fn checkpoint_receipt(pool: &PgPoolHandle) -> String {
    sqlx::query_scalar(
        "SELECT result_json FROM submission_receipts
         WHERE operation = 'save_checkpoint' AND submission_id = 'before-upgrade'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap()
}

fn check_replay(saved: &Value, replay: &Value) {
    let mut expected = saved.clone();
    expected["replayed"] = json!(true);
    // The released v3.0.0 Host decodes the stored JSON into an f64 on replay.
    // Its decoder can round by one representable step. Check the original
    // database receipt byte-for-byte and compare every other field exactly.
    let original = saved["saved_at"].as_f64().unwrap();
    let returned = replay["saved_at"].as_f64().unwrap();
    let steps = original.to_bits().abs_diff(returned.to_bits());
    assert!(
        steps <= 1,
        "checkpoint time changed: {original} to {returned}"
    );
    expected["saved_at"] = replay["saved_at"].clone();
    assert_eq!(replay, &expected);
}

async fn exercise(drill: Drill) {
    let old_path = env::var_os("PM_V3_HOST").expect("set PM_V3_HOST to the v3.0.0 pm-host binary");
    let old = Path::new(&old_path);
    let current = Path::new(env!("CARGO_BIN_EXE_pm-host"));
    drill.migrate(old);
    let pool = PgPoolHandle::connect(&PgPoolConfig::new(&drill.dsn).with_schema(&drill.schema))
        .await
        .unwrap();
    let initial = ledger(&pool).await;
    assert_eq!(initial.last().unwrap().0, 7, "expected v3.0.0 migrations");

    let host = drill.start(old).await;
    let task = json!({
        "task_id": "T-drill",
        "root_node_id": "N-drill",
        "module_name": "Conjectures.Demo.EvenSumBound",
        "frozen_statement": "theorem drill : True"
    });
    let created = request(
        host.client
            .post(format!("{}/api/tasks", host.url))
            .bearer_auth(&drill.planner)
            .header("Content-Type", "application/json")
            .body(task.to_string()),
    )
    .await;
    assert_eq!(created["task_id"], "T-drill");
    let mut lease = json!({"node_id":"N-drill","agent_id":"Ada:0"});
    let claim = host.call(&drill, "claim_node", &lease).await;
    assert_eq!(claim["lease_epoch"], 1);
    lease["lease_epoch"] = claim["lease_epoch"].clone();
    let mut checkpoint = lease.clone();
    checkpoint["submission_id"] = json!("before-upgrade");
    checkpoint["checkpoint"] = json!("trivial");
    let saved = host.call(&drill, "save_checkpoint", &checkpoint).await;
    assert_eq!(saved["replayed"], false);
    let receipt = checkpoint_receipt(&pool).await;
    assert_eq!(serde_json::from_str::<Value>(&receipt).unwrap(), saved);
    drop(host);

    drill.migrate(current);
    let upgraded = ledger(&pool).await;
    assert!(upgraded.starts_with(&initial));
    assert!(upgraded.last().unwrap().0 >= 9);
    let host = drill.start(current).await;
    host.check_task_and_renew(&drill, &lease).await;
    let replay = host.call(&drill, "save_checkpoint", &checkpoint).await;
    assert_eq!(checkpoint_receipt(&pool).await, receipt);
    check_replay(&saved, &replay);
    let mut submission = lease.clone();
    submission["submission_id"] = json!("during-upgrade");
    submission["proof_body"] = json!("trivial");
    let job = host.call(&drill, "submit_proof", &submission).await;
    assert_eq!(job["status"], "QUEUED");
    assert_eq!(job["submission_id"], submission["submission_id"]);
    assert_eq!(job["lease_epoch"], lease["lease_epoch"]);
    let job_id = job["job_id"].as_str().unwrap();
    drop(host);

    // Roll back only the binary. Never re-run the old migrator or restore a dump.
    let host = drill.start(old).await;
    host.check_task_and_renew(&drill, &lease).await;
    let polled = host
        .call(&drill, "get_verification_job", &json!({"job_id":job_id}))
        .await;
    assert_eq!(polled, job);
    assert_eq!(host.call(&drill, "submit_proof", &submission).await, job);
    let replay = host.call(&drill, "save_checkpoint", &checkpoint).await;
    assert_eq!(checkpoint_receipt(&pool).await, receipt);
    check_replay(&saved, &replay);
    checkpoint["submission_id"] = json!("after-rollback");
    checkpoint["checkpoint"] = json!("exact True.intro");
    assert_eq!(
        host.call(&drill, "save_checkpoint", &checkpoint).await["replayed"],
        false
    );
    drop(host);

    let counts: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM submission_receipts),
                (SELECT count(*) FROM public_verification_jobs)",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(counts, (2, 1));
    assert_eq!(ledger(&pool).await, upgraded);
    pool.close().await;
    println!(
        "Rollback OK on schema {}: same lease, two checkpoints, one pending submission",
        upgraded.last().unwrap().0
    );
}

#[tokio::test]
#[ignore = "requires a dedicated PostgreSQL 16 database and PM_V3_HOST"]
async fn v3_host_can_resume_after_upgrade() {
    let dsn = env::var("PROOFMESH_DATABASE_URL").unwrap();
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let version: String = sqlx::query_scalar("SHOW server_version_num")
        .fetch_one(admin.pool())
        .await
        .unwrap();
    assert_eq!(version.parse::<u32>().unwrap() / 10000, 16);
    let schema = generate_entity_id("pm_drill").unwrap();
    let drill = Drill {
        dsn,
        schema: schema.clone(),
        planner: generate_entity_id("planner").unwrap(),
        prover: generate_entity_id("prover").unwrap(),
    };
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin.pool())
        .await
        .unwrap();
    let result = tokio::spawn(exercise(drill)).await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
    result.unwrap();
}
