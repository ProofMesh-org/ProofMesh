//! Test the same callback paths and credential flow as a deployed Host. The
//! external identity provider, reviewer account and reserved jobs are fixtures.

use super::*;
use pm_service::account::sha256_hex;
use std::net::SocketAddr;
use std::time::{Duration, SystemTime};

const CALLBACK: &str = "fixture-local-callback-0123456789abcdef";
const REVIEWER: &str = "draft-0123456789ab";
const SIGNING_KEY: &str = "fixture-independent-key-0123456789abcdef";
const PERMIT: &str = "/api/internal/verifiers/formal/permit";
const DECIDE: &str = "/api/internal/verifiers/formal/decide";

fn settings<'a>(dsn: &'a str, schema: &'a str) -> Vec<(&'static str, &'a str)> {
    vec![
        ("PROOFMESH_DATABASE_URL", dsn),
        ("PROOFMESH_RUST_PG_SCHEMA", schema),
        ("PROOFMESH_RUST_BACKGROUND_TASKS", "0"),
        ("PM_VERIFY_URL", "http://127.0.0.1:1"),
        (
            "PM_VERIFY_SUBMIT_TOKEN",
            "fixture-enqueue-0123456789abcdef012345",
        ),
        (
            "PM_VERIFY_RECEIPT_KEY",
            "fixture-legacy-key-0123456789abcdef0123",
        ),
        ("PM_VERIFY_WORKER_ID", "old-verifier"),
        ("PM_VERIFY_QUARANTINE_TOKEN", CALLBACK),
        ("PM_PMEV_RECEIPT_KEYS", SIGNING_KEY),
        ("PM_VERIFY_FORMAL_COMPUTE", "1"),
        ("PM_VERIFY_FORMAL_CENTER_ID", "center"),
        ("PM_VERIFY_FORMAL_WORKER_ID", "signer"),
        ("PM_VERIFY_FORMAL_PROJECT_ID", "project"),
        ("PM_VERIFY_FORMAL_REVIEWER_MEMBER", "reviewer"),
        ("PM_VERIFY_FORMAL_REVIEWER_WORKER", REVIEWER),
    ]
}

#[test]
fn formal_compute_requires_explicit_opt_in_and_complete_policy() {
    let values = settings("postgres://localhost/unused", "pm_example");
    let parse = |name, replacement: Option<&str>| {
        HostConfig::from_lookup(|key| {
            if key == name {
                replacement.map(str::to_owned)
            } else {
                values
                    .iter()
                    .find(|(k, _)| k == &key)
                    .map(|(_, v)| v.to_string())
            }
        })
    };
    for off in [None, Some("0")] {
        assert!(parse("PM_VERIFY_FORMAL_COMPUTE", off)
            .unwrap()
            .formal_compute
            .is_none());
    }
    for name in [
        "PM_VERIFY_QUARANTINE_TOKEN",
        "PM_PMEV_RECEIPT_KEYS",
        "PM_VERIFY_FORMAL_CENTER_ID",
        "PM_VERIFY_FORMAL_WORKER_ID",
        "PM_VERIFY_FORMAL_PROJECT_ID",
        "PM_VERIFY_FORMAL_REVIEWER_MEMBER",
        "PM_VERIFY_FORMAL_REVIEWER_WORKER",
    ] {
        assert!(parse(name, None).is_err(), "{name}");
    }
    assert!(parse("PM_VERIFY_FORMAL_COMPUTE", Some("maybe")).is_err());
    assert!(parse("PM_VERIFY_FORMAL_WORKER_ID", Some("*")).is_err());
    assert!(parse("PM_VERIFY_RECEIPT_KEY", Some(SIGNING_KEY)).is_err());
    assert!(parse("PM_PMEV_DAG_RECEIPT_KEY", Some(SIGNING_KEY)).is_err());
    assert!(parse(
        "PM_PMEV_RECEIPT_KEY",
        Some("different-key-0123456789abcdef0123456789")
    )
    .is_err());
    let mut single = values.clone();
    single.retain(|(key, _)| *key != "PM_PMEV_RECEIPT_KEYS");
    single.push(("PM_PMEV_DAG_RECEIPT_KEY", SIGNING_KEY));
    assert!(HostConfig::from_lookup(lookup(&single)).is_err());
    single.pop();
    single.push(("PM_PMEV_RECEIPT_KEY", SIGNING_KEY));
    assert!(HostConfig::from_lookup(lookup(&single)).is_ok());
    assert!(parse("PM_VERIFY_FORMAL_REVIEWER_WORKER", Some("signer")).is_err());
    assert!(parse("PM_VERIFY_FORMAL_COMPUTE", Some("1"))
        .unwrap()
        .formal_compute
        .is_some());
}

#[test]
fn formal_compute_signature_limit_requires_an_exact_supported_size() {
    const KEY: &str = "PMEV_FORMAL_SIGNATURE_MAX_BYTES";
    let parse = |limit: Option<&str>| {
        let mut values = settings("postgres://localhost/unused", "pm_example");
        if let Some(value) = limit {
            values.push((KEY, value));
        }
        HostConfig::from_lookup(lookup(&values))
    };
    for (limit, expected) in [
        (None, 16_384),
        (Some("16384"), 16_384),
        (Some("65536"), 65_536),
    ] {
        let config = parse(limit).unwrap().formal_compute.unwrap();
        assert_eq!(config.signature_max_bytes, expected);
    }
    for invalid in [
        "", "0", "16383", "16385", "32768", "65537", "065536", "+65536", " 65536", "65536 ",
    ] {
        assert!(
            matches!(parse(Some(invalid)), Err(err) if err.contains(KEY)),
            "{invalid:?}"
        );
    }

    let mut off = settings("postgres://localhost/unused", "pm_example");
    off.retain(|(key, _)| *key != "PM_VERIFY_FORMAL_COMPUTE");
    off.push((KEY, "invalid"));
    assert!(HostConfig::from_lookup(lookup(&off))
        .unwrap()
        .formal_compute
        .is_none());
}

#[tokio::test]
async fn formal_compute_callbacks_pg16() {
    with_schema(run).await;
}

async fn run(config: HostConfig, fixture: PgPoolConfig) {
    let pool = migrated_pool(fixture).await;
    let mut cfg = HostConfig::from_lookup(lookup(&settings(
        config.database_url.as_ref().unwrap(),
        config.pg_schema.as_ref().unwrap(),
    )))
    .unwrap();
    // Configuring the legacy quarantine callback alone must not expose the
    // two new endpoints, even to a holder of the callback secret.
    let mut off = cfg.clone();
    off.formal_compute = None;
    let disabled = super::super::build_host_router(&off).await.unwrap();
    for path in [PERMIT, DECIDE] {
        let request = axum::http::Request::post(path)
            .header("authorization", format!("Bearer {CALLBACK}"))
            .body(axum::body::Body::empty())
            .unwrap();
        let (status, _, _) = super::super::call(disabled.clone(), request).await;
        assert_eq!(status, 404);
    }
    cfg.github_login = true;
    cfg.open_registration = true;
    cfg.github_origin = Some("https://host.test".into());
    cfg.github_client_id = Some("fixture".into());
    cfg.github_client_secret = Some("fixture".into());
    cfg.routes.insert(pm_router::RouteGroup::ProverAgents);
    cfg.routes.insert(pm_router::RouteGroup::AdminControl);
    let github = Arc::new(TestGitHubApi {
        id: 1,
        login: "volunteer".into(),
    });
    let app = build_host_router_with_github(&cfg, github).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let c = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let post = |path: &str, body: Value| {
        c.post(format!("http://{addr}{path}"))
            .header("content-type", "application/json")
            .body(body.to_string())
    };
    let requested_at = SystemTime::now();
    let flow = expect(
        post(
            "/auth/github/device/start",
            json!({"roles":["draft_verifier"]}),
        ),
        200,
    )
    .await;
    // Device grants use wall time. A VM clock resync can make a monotonic
    // one-second wait expire before the first permitted poll.
    assert_eq!(flow["interval"], 1);
    let poll_at = requested_at.max(SystemTime::now()) + Duration::from_secs(1);
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Ok(remaining) = poll_at.duration_since(SystemTime::now()) {
            tokio::time::sleep(remaining + Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("device poll interval never elapsed on the host clock");
    let login = expect_no_store(
        post(
            "/auth/github/device/poll",
            json!({"device_code": flow["device_code"]}),
        ),
        200,
    )
    .await;
    assert_eq!(login["status"], "approved");
    let device = &login["issued"]["draft_verifier"];
    let pat = device["token"].as_str().unwrap();
    let worker = format!("draft-{}", &sha256_hex(pat)[..12]);
    let body = json!({"worker_id":worker, "member_id":"volunteer", "scope":"a".repeat(64)});
    let acquire = |v| {
        post(PERMIT, v)
            .bearer_auth(CALLBACK)
            .header("x-pmev-worker-token", pat)
    };
    expect(post(PERMIT, body.clone()).bearer_auth(pat), 401).await;
    expect(
        acquire(body.clone()).header("forwarded", "for=127.0.0.1"),
        403,
    )
    .await;
    expect(
        acquire(body.clone()).header("authorization", "Bearer duplicate"),
        401,
    )
    .await;
    expect(
        acquire(body.clone()).header("x-pmev-worker-token", pat),
        401,
    )
    .await;
    for field in ["center_id", "token_hash", "token"] {
        let mut forged = body.clone();
        forged[field] = json!("forged");
        expect(acquire(forged), 400).await;
    }
    for field in ["member_id", "worker_id"] {
        let mut forged = body.clone();
        forged[field] = json!("another");
        expect(acquire(forged), 403).await;
    }
    let permit = expect_no_store(acquire(body.clone()), 200).await;
    assert_eq!(permit, expect_no_store(acquire(body.clone()), 200).await);
    assert_eq!(permit["worker_id"], worker);
    assert!(permit["generation"].as_i64().unwrap() > 0);
    assert!(permit["expires_at"].as_i64().unwrap() > pm_router::now_seconds() as i64);
    assert!(!permit.to_string().contains(pat));
    assert!(permit.get("token_hash").is_none());
    assert_eq!(device["role"], "draft_verifier");
    let roles: String = sqlx::query_scalar("SELECT roles FROM member_tokens WHERE token_id = $1")
        .bind(device["token_id"].as_str().unwrap())
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&roles).unwrap(),
        json!(["draft_verifier"])
    );
    check_decisions(&pool, &post, device, &permit, cfg).await;
    expect(acquire(body), 403).await;
    server.abort();
}

async fn check_decisions(
    pool: &PgPoolHandle,
    post: &impl Fn(&str, Value) -> RequestBuilder,
    device: &Value,
    permit: &Value,
    mut config: HostConfig,
) {
    sqlx::query(
        "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend)
         VALUES('project', 'Fixture', 'theorem demo : True', '[]', 'lean')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let first = reserve(pool, permit, 1).await;
    let second = reserve(pool, permit, 2).await;
    let third = reserve(pool, permit, 3).await;
    let decide = |v: &Value| post(DECIDE, v.clone()).bearer_auth(CALLBACK);
    let late = reserve(pool, permit, 6).await;
    sqlx::query(
        "UPDATE external_verification_jobs SET pending = false, status = 'DONE',
             result_json = '{}' WHERE node_id = 'n6'",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let retired = expect_no_store(decide(&late), 200).await;
    assert_eq!(retired["approved"], false);
    assert_eq!(retired["retired"], true);
    assert_eq!(retired, expect_no_store(decide(&late), 200).await);
    expect(post(DECIDE, first.clone()), 401).await;
    let mut changed = first.clone();
    changed["center_id"] = json!("another");
    expect(decide(&changed), 400).await;
    changed = first.clone();
    changed["executor_allowed"] = json!(true);
    expect(decide(&changed), 400).await;
    changed = first.clone();
    changed["request_sha256"] = json!("f".repeat(64));
    expect(decide(&changed), 409).await;
    changed = first.clone();
    changed["certificate_sha256"] = Value::Null;
    expect(decide(&changed), 400).await;
    changed["passed"] = json!(false);
    expect(decide(&changed), 403).await;
    changed["permit_id"] = Value::Null;
    changed["generation"] = json!(0);
    expect(decide(&changed), 403).await;

    // Both HTTP retries reach the real transaction and return ONE winner.
    let (a, b) = tokio::join!(
        expect_no_store(decide(&first), 200),
        expect_no_store(decide(&first), 200),
    );
    assert_eq!(a, b);
    assert_eq!(a["approved"], true);
    assert_eq!(a["retired"], false);
    changed = first.clone();
    changed["lease_epoch"] = json!(4);
    expect(decide(&changed), 409).await;
    changed["lease_id"] = json!("lease-0000000000000004");
    expect(decide(&changed), 409).await;

    // Replay after revocation may repair a lost response. A different job
    // must persist a denial before the designated center can adjudicate.
    let id = device["token_id"].as_str().unwrap();
    expect(
        post(&format!("/api/me/tokens/{id}/revoke"), json!({}))
            .bearer_auth(device["token"].as_str().unwrap()),
        200,
    )
    .await;
    assert_eq!(a, expect_no_store(decide(&first), 200).await);
    let denied = expect_no_store(decide(&second), 200).await;
    assert_eq!(denied["approved"], false);
    assert_eq!(denied["retired"], false);
    let mut rerun = third;
    rerun["permit_id"] = Value::Null;
    rerun["generation"] = json!(0);
    rerun["worker_id"] = json!(REVIEWER);
    rerun["member_id"] = json!("reviewer");
    rerun["lease_id"] = json!("lease-0000000000000003");
    rerun["lease_epoch"] = json!(3);
    rerun["attempt"] = json!(2);
    rerun["passed"] = json!(false);
    rerun["certificate_sha256"] = Value::Null;
    rerun["scope"] = json!(sha256_hex("formal-center-v1\nlean436"));
    let unauthorized = expect_no_store(decide(&rerun), 200).await;
    assert_eq!(unauthorized["approved"], false);
    assert_eq!(unauthorized["retired"], true);
    // Separate controlled fixture. The volunteer never receives a signing role.
    sqlx::raw_sql(
        r#"INSERT INTO github_members(github_id,login,member_id,roles,joined_at)
             VALUES(2,'reviewer','reviewer','["trusted_verifier"]',1);
           INSERT INTO member_tokens(token_id,token_hash,token_hint,member_id,role,roles,created_at)
             VALUES('reviewer-device','0123456789ab'||repeat('0',52),'fixture','reviewer',
                    'trusted_verifier','["trusted_verifier"]',1)"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();
    assert_eq!(unauthorized, expect_no_store(decide(&rerun), 200).await);
    rerun["request_id"] = second["request_id"].clone();
    rerun["request_sha256"] = second["request_sha256"].clone();
    rerun["lease_id"] = json!("lease-0000000000000005");
    rerun["lease_epoch"] = json!(4);
    rerun["attempt"] = json!(3);
    let reviewer = expect_no_store(decide(&rerun), 200).await;
    assert_eq!(reviewer["approved"], true);
    assert_eq!(reviewer["retired"], false);
    assert_eq!(denied, expect_no_store(decide(&second), 200).await);
    let counts: (i64, i64, i64) = sqlx::query_as(
        "SELECT count(*), count(*) FILTER (WHERE approved),
            count(DISTINCT job_id) FILTER (WHERE approved) FROM formal_compute_decisions",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(counts, (5, 2, 2));

    // A replacement reviewer cannot prevent recovery of an already committed
    // decision after the coordinator lost the response.
    config.formal_compute.as_mut().unwrap().reviewer_worker = "draft-000000000001".into();
    config.github_login = false;
    let rotated = super::super::build_host_router(&config).await.unwrap();
    let replay = axum::http::Request::post(DECIDE)
        .header("authorization", format!("Bearer {CALLBACK}"))
        .header("content-type", "application/json")
        .extension(axum::extract::ConnectInfo(SocketAddr::from((
            [127, 0, 0, 1],
            45678,
        ))))
        .body(axum::body::Body::from(rerun.to_string()))
        .unwrap();
    let (status, _, bytes) = super::super::call(rotated, replay).await;
    assert_eq!(status, 200);
    assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), reviewer);
}

async fn reserve(pool: &PgPoolHandle, permit: &Value, n: u32) -> Value {
    let node = format!("n{n}");
    let job = format!("vj_{n:032x}");
    let key_hash = sha256_hex(SIGNING_KEY);
    let binding = sha256_hex(&format!("pmev-formal-v1\n{job}\nsigner\n{key_hash}"));
    let envelope = json!({
        "request_id": format!("pmformal-{binding}"), "schema_version": 1,
        "project_id":"project", "bench_id":"lean4-proof", "manifest_version":"v1",
        "work_id":node, "work_version":1, "delivery_id":job, "capability":"lean4:l1",
        "environment_id":"lean436", "content_sha256":"b".repeat(64)
    });
    let payload = json!({"formal_compute": {
        "center_id":"center", "worker_id":"signer", "key_sha256":key_hash
    }});
    // The VERIFYING owner and its job reference one another.
    let mut tx = pool.pool().begin().await.unwrap();
    sqlx::query(
        "INSERT INTO nodes(task_id,node_id,status,statement,imports,claimed_by,lease_epoch,verifying_job_id)
         VALUES ('project',$1,'VERIFYING','theorem demo : True','[]','other:slot',9,$2)",
    ).bind(&node).bind(&job).execute(&mut *tx).await.unwrap();
    sqlx::query(
        "INSERT INTO external_verification_jobs (
           job_id, operation, node_id, task_id, node_version, lease_epoch,
           agent_id, member_id, authenticated_member, submission_id, request_digest, payload_json,
           verifier_channel, verifier_target, verifier_request_id, verifier_request_json, created_at, updated_at
         ) VALUES ($1,'submit_proof',$2,'project',1,9,'other:slot','other','other','s','d',$3,
           'pmev','trusted',$4,$5,$6,$6)",
    ).bind(&job).bind(&node).bind(payload.to_string())
        .bind(format!("pending-{n:032x}")).bind(envelope.to_string())
        .bind(pm_router::now_seconds()).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    json!({
        "request_id":envelope["request_id"], "request_sha256":sha256_hex(&envelope.to_string()),
        "worker_id":permit["worker_id"], "member_id":permit["member_id"], "scope":permit["scope"],
        "permit_id":permit["permit_id"], "generation":permit["generation"],
        "lease_id":format!("lease-{n:016x}"),"lease_epoch":n,"attempt":1,
        "certificate_sha256":"c".repeat(64),"passed":true
    })
}
