//! Issue #1093 end-to-end HTTP tests on PostgreSQL 16: proves production
//! `build_host_router` wiring shares one in-memory presence tracker between MCP
//! and live services, and that HTTP MCP `ping` writes neither `member_presence`,
//! `global_receipts` nor node lease fields.

use super::{build_host_router, create_test_schema, lookup, HostConfig};
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use pm_data::{PgPoolConfig, PgPoolHandle};
use serde_json::{json, Value};
use sqlx::Row;
use tower::ServiceExt;

const HOST_SECRET: &str = "pm_host_1093_secret_0123456789abcdef0123456789ab";
const ADA_SECRET: &str = "pm_ada_1093_secret_0123456789abcdef0123456789abcd";
const BOB_SECRET: &str = "pm_bob_1093_secret_0123456789abcdef0123456789abcd";
const PLAN_SECRET: &str = "pm_plan_1093_secret_0123456789abcdef0123456789abc";
const VERIF_SECRET: &str = "pm_verif_1093_secret_0123456789abcdef0123456789ab";
const CARA_SECRET: &str = "pm_cara_1093_secret_0123456789abcdef0123456789abc";

pub(super) fn test_dsn() -> Option<String> {
    let required = std::env::var("PROOFMESH_REQUIRE_PG_TEST").ok().as_deref() == Some("1");
    match std::env::var("PROOFMESH_DATABASE_URL") {
        Ok(dsn) if !dsn.trim().is_empty() => Some(dsn),
        _ if required => {
            panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL to be set")
        }
        _ => None,
    }
}

pub(super) async fn send(
    router: &Router,
    method: &str,
    uri: &str,
    bearer: Option<&str>,
    body: Option<Value>,
    extra_headers: &[(&str, &str)],
) -> (StatusCode, HeaderMap, Value) {
    let mut b = Request::builder().method(method).uri(uri);
    if let Some(tok) = bearer {
        b = b.header("authorization", format!("Bearer {tok}"));
    }
    for (k, v) in extra_headers {
        b = b.header(*k, *v);
    }
    let bytes = match &body {
        Some(v) => {
            b = b.header("content-type", "application/json");
            serde_json::to_vec(v).unwrap()
        }
        None => Vec::new(),
    };
    let resp = router
        .clone()
        .oneshot(b.body(Body::from(bytes)).unwrap())
        .await
        .expect("router response");
    let status = resp.status();
    let headers = resp.headers().clone();
    let raw = resp.into_body().collect().await.unwrap().to_bytes();
    let value = if raw.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&raw).unwrap_or(Value::String(String::from_utf8_lossy(&raw).into()))
    };
    (status, headers, value)
}

pub(super) async fn mcp(
    router: &Router,
    token: &str,
    method: &str,
    params: Value,
) -> (StatusCode, Value) {
    let (status, _, body) = send(
        router,
        "POST",
        "/mcp",
        Some(token),
        Some(json!({"jsonrpc": "2.0", "id": 7, "method": method, "params": params})),
        &[],
    )
    .await;
    (status, body)
}

async fn table_fingerprints(
    pool: &PgPoolHandle,
) -> (
    Vec<(String, f64, String)>,
    Vec<(i64, String)>,
    Vec<(String, String, Option<f64>, i32)>,
) {
    let mp = sqlx::query(
        "SELECT member_key, last_seen_at, last_action FROM member_presence ORDER BY member_key",
    )
    .fetch_all(pool.pool())
    .await
    .unwrap()
    .into_iter()
    .map(|r| (r.get(0), r.get(1), r.get(2)))
    .collect();
    let receipts =
        sqlx::query("SELECT notice_id, member FROM global_receipts ORDER BY notice_id, member")
            .fetch_all(pool.pool())
            .await
            .unwrap()
            .into_iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect();
    let leases = sqlx::query(
        "SELECT node_id, status, lease_expires_at, lease_epoch FROM nodes ORDER BY node_id",
    )
    .fetch_all(pool.pool())
    .await
    .unwrap()
    .into_iter()
    .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
    .collect();
    (mp, receipts, leases)
}

fn member_row<'a>(snap: &'a Value, member: &str) -> Option<&'a Value> {
    snap["online"]["provers"]["members"]
        .as_array()?
        .iter()
        .find(|m| m["member"].as_str() == Some(member))
}

#[tokio::test]
async fn http_ping_zero_pg_writes_shared_store_privacy_and_etag_pg() {
    let Some(dsn) = test_dsn() else {
        return;
    };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let schema = create_test_schema(&admin, "pm_1093").await;

    // Run assertions in a child task so a panic still allows best-effort schema
    // cleanup before propagating the original failure (no new dependencies).
    let task_dsn = dsn.clone();
    let task_schema = schema.clone();
    // `spawn_local` avoids `Send` HRTB inference limits on sqlx/axum test futures
    // while still capturing panics into `JoinHandle`'s `JoinError`.
    let outcome = tokio::task::LocalSet::new()
        .run_until(async move {
            tokio::task::spawn_local(run_http_presence_assertions(task_dsn, task_schema)).await
        })
        .await;

    let dropped = sqlx::query(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
        .execute(admin.pool())
        .await;
    admin.close().await;
    if let Err(err) = outcome {
        let _ = dropped;
        if err.is_panic() {
            std::panic::resume_unwind(err.into_panic());
        }
        panic!("presence pg task failed: {err}");
    }
    dropped.expect("drop pm_1093 test schema");
}

async fn run_http_presence_assertions(dsn: String, schema: String) {
    // Fixture pool with isolated search_path (no public fallback) for DDL seed.
    let pool = PgPoolHandle::connect_isolated(&PgPoolConfig::new(&dsn).with_schema(&schema))
        .await
        .unwrap();
    pm_data::apply_schema_migrations(
        &pool,
        &pm_data::load_schema_bundle().unwrap(),
        pm_router::now_seconds(),
    )
    .await
    .unwrap();

    let now = pm_router::now_seconds();
    sqlx::query(
        "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend, status, dispatch_enabled) \
         VALUES ('t-1093', 'Conjectures.Demo', 'True', '[]', 'lean', 'ACTIVE', 1)",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO nodes(node_id, task_id, statement, imports, version, status, claimed_by, lease_expires_at, lease_epoch, model_id, harness) \
         VALUES ('n-ada', 't-1093', 'True', '[]', 1, 'LEASED', 'Ada:slot1', $1, 5, 'model-a', 'cli')",
    )
    .bind(now + 1200.0)
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO contribution_sessions(task_id, node_id, node_version, lease_epoch, agent_id, member_key, started_at, last_activity_at) \
         VALUES ('t-1093', 'n-ada', 1, 5, 'Ada:slot1', 'Ada', $1, $2)",
    )
    .bind(now - 1000.0)
    .bind(now - 1000.0)
    .execute(pool.pool())
    .await
    .unwrap();
    // Ada's PG presence is >300s old: SQL PRESENCE excludes her, lease keeps her working.
    sqlx::query(
        "INSERT INTO member_presence(member_key, role, roles, harness, model_id, last_seen_at, last_action) \
         VALUES ('Ada', 'prover', '[\"prover\"]', 'cli', 'model-a', $1, 'claim_node')",
    )
    .bind(now - 1000.0)
    .execute(pool.pool())
    .await
    .unwrap();
    // Unacknowledged agent broadcast: any non-ping MCP reply will write global_receipts.
    sqlx::query(
        "INSERT INTO global_notices(publisher, request_key, audience, body, level, public, action, created_at, starts_at) \
         VALUES ('Ops', 'rk-1093-a', 'agent', 'agent broadcast body', 'info', 0, 'inform', $1, $2)",
    )
    .bind(now - 10.0)
    .bind(now - 10.0)
    .execute(pool.pool())
    .await
    .unwrap();

    let member_tokens = format!(
        "Ada:{ADA_SECRET}:prover;Bob:{BOB_SECRET}:prover;Plan:{PLAN_SECRET}:planner;Vera:{VERIF_SECRET}:verifier;Cara:{CARA_SECRET}:prover"
    );
    let build_cfg = |cache_secs: &str| {
        HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", &dsn),
            ("PROOFMESH_RUST_PG_SCHEMA", &schema),
            ("PROOFMESH_RUST_ROUTES", "live,mcp"),
            ("PROOFMESH_RUST_BACKGROUND_TASKS", "false"),
            ("PROOFMESH_RUST_PUBLIC_LIVE_CACHE_SECS", cache_secs),
            ("PROOFMESH_TOKEN", HOST_SECRET),
            ("PROOFMESH_RUST_MEMBER_TOKENS", &member_tokens),
        ]))
        .unwrap()
    };
    let router = build_host_router(&build_cfg("0")).await.unwrap();

    // 1. Positive control on `pending_broadcasts`: tools/list as Bob writes both
    //    member_presence and a global_receipts row and attaches _meta broadcasts.
    let (status, list_reply) = mcp(&router, BOB_SECRET, "tools/list", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert!(list_reply["result"]["tools"].is_array());
    assert!(list_reply["result"]["_meta"]["proofmesh/broadcasts"].is_object());
    let (_, receipts_after_control, _) = table_fingerprints(&pool).await;
    assert_eq!(
        receipts_after_control.len(),
        1,
        "control tools/list must record receipt"
    );

    // Insert a SECOND undelivered notice so any ping that still ran pending_broadcasts
    // would insert a new global_receipts row for Bob.
    sqlx::query(
        "INSERT INTO global_notices(publisher, request_key, audience, body, level, public, action, created_at, starts_at) \
         VALUES ('Ops', 'rk-1093-b', 'agent', 'second broadcast body', 'info', 0, 'inform', $1, $2)",
    )
    .bind(now - 5.0)
    .bind(now - 5.0)
    .execute(pool.pool())
    .await
    .unwrap();

    let baseline = table_fingerprints(&pool).await;

    // 2. Pure HTTP ping across member, planner and host tokens: exact `{}` result,
    //    no _meta broadcast feed, zero PG writes to member_presence/global_receipts/nodes.
    for i in 0..20 {
        for tok in [BOB_SECRET, PLAN_SECRET, HOST_SECRET, BOB_SECRET] {
            let (status, reply) = mcp(&router, tok, "ping", json!({})).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(reply["id"], 7);
            assert_eq!(reply["result"], json!({}));
            assert!(
                reply["result"].get("_meta").is_none(),
                "ping leaked _meta: {reply}"
            );
            let _ = i;
        }
    }
    // Verifier role cannot use ping (rejected by authenticate_mcp 403 or dispatch -32003).
    let (verif_status, verif_reply) = mcp(&router, VERIF_SECRET, "ping", json!({})).await;
    assert!(
        verif_status == StatusCode::FORBIDDEN || verif_reply["error"]["code"] == -32003,
        "verifier ping must be rejected: status={verif_status} body={verif_reply}"
    );
    assert!(verif_reply.get("result").is_none());

    // JSON-RPC notification ping (no `id`) returns HTTP 202 and records NO presence.
    let (nstatus, _, nbody) = send(
        &router,
        "POST",
        "/mcp",
        Some(CARA_SECRET),
        Some(json!({"jsonrpc":"2.0","method":"ping","params":{}})),
        &[],
    )
    .await;
    assert_eq!(nstatus, StatusCode::ACCEPTED, "{nbody}");
    assert_eq!(nbody, Value::Null);

    assert_eq!(
        table_fingerprints(&pool).await,
        baseline,
        "HTTP ping or notification ping modified member_presence, global_receipts or node leases"
    );

    // 3. Production MCP and Live share one in-memory store (proven via HTTP only).
    let (_, _, private_snap) = send(
        &router,
        "GET",
        "/api/cluster/live?public=0",
        Some(BOB_SECRET),
        None,
        &[],
    )
    .await;
    assert_eq!(
        private_snap["online"]["provers"]["working_count"], 1,
        "{private_snap}"
    );
    assert_eq!(private_snap["online"]["provers"]["connected_count"], 1);
    assert_eq!(private_snap["online"]["provers"]["count"], 2);
    assert_eq!(private_snap["online"]["provers"]["active_leased_nodes"], 1);
    let ada_row = member_row(&private_snap, "Ada").expect("Ada present");
    assert_eq!(ada_row["state"], "working");
    assert_eq!(ada_row["active_leased_nodes"], 1);
    // Ada's `member_presence` row still has last_seen >300s old and last_action
    // 'claim_node' (the control tools/list ran as Bob, never touching Ada's row);
    // her unexpired lease still keeps her `working`.
    let bob_row = member_row(&private_snap, "Bob").expect("Bob connected via ping");
    assert_eq!(bob_row["state"], "connected");
    assert_eq!(bob_row["active_leased_nodes"], 0);
    assert!(member_row(&private_snap, "Plan").is_none());
    assert!(member_row(&private_snap, "Vera").is_none());
    assert!(
        member_row(&private_snap, "Cara").is_none(),
        "notification ping without id must not create presence"
    );

    let (_, _, pub_full) = send(
        &router,
        "GET",
        "/api/cluster/live?public=1",
        None,
        None,
        &[],
    )
    .await;
    let (_, _, pub_online) = send(
        &router,
        "GET",
        "/api/cluster/live?public=1&view=online",
        None,
        None,
        &[],
    )
    .await;
    assert_eq!(
        pub_online["online"]["provers"],
        pub_full["online"]["provers"]
    );
    assert_eq!(
        pub_online["online"]["total_nodes"],
        pub_full["online"]["total_nodes"]
    );
    assert_eq!(pub_online["online"]["total_nodes"], 2);
    for snap in [&pub_full, &pub_online] {
        let text = snap.to_string();
        for secret in [
            HOST_SECRET,
            ADA_SECRET,
            BOB_SECRET,
            PLAN_SECRET,
            CARA_SECRET,
            dsn.as_str(),
            "Ada:slot1",
        ] {
            assert!(!text.contains(secret), "public snapshot leaked {secret}");
        }
    }

    // 4. ETag semantics on real HTTP: pure heartbeat -> 304; working change -> 200.
    let (_, headers_a, _) = send(
        &router,
        "GET",
        "/api/cluster/live?public=1",
        None,
        None,
        &[],
    )
    .await;
    let etag_a = headers_a.get("etag").unwrap().to_str().unwrap().to_string();
    mcp(&router, BOB_SECRET, "ping", json!({})).await;
    let (status_304, headers_304, _) = send(
        &router,
        "GET",
        "/api/cluster/live?public=1",
        None,
        None,
        &[("if-none-match", etag_a.as_str())],
    )
    .await;
    assert_eq!(
        status_304,
        StatusCode::NOT_MODIFIED,
        "heartbeat churned ETag (etag {etag_a}, got {headers_304:?})"
    );

    // Bob acquires a lease -> state flips connected -> working -> ETag must change.
    sqlx::query(
        "INSERT INTO nodes(node_id, task_id, statement, imports, version, status, claimed_by, lease_expires_at, lease_epoch) \
         VALUES ('n-bob', 't-1093', 'True', '[]', 1, 'LEASED', 'Bob:1', $1, 1)",
    )
    .bind(pm_router::now_seconds() + 900.0)
    .execute(pool.pool())
    .await
    .unwrap();
    let (status_200, headers_new, pub_new) = send(
        &router,
        "GET",
        "/api/cluster/live?public=1",
        None,
        None,
        &[("if-none-match", etag_a.as_str())],
    )
    .await;
    assert_eq!(status_200, StatusCode::OK);
    assert_ne!(
        headers_new.get("etag").unwrap(),
        headers_a.get("etag").unwrap()
    );
    assert_eq!(pub_new["online"]["provers"]["working_count"], 2);
    assert_eq!(pub_new["online"]["provers"]["connected_count"], 0);
    assert_eq!(member_row(&pub_new, "Bob").unwrap()["state"], "working");

    // 5. Anonymous public cache semantics: cached snapshot shared within TTL with same ETag.
    let cached_router = build_host_router(&build_cfg("30")).await.unwrap();
    let (s1, h1, b1) = send(
        &cached_router,
        "GET",
        "/api/cluster/live?public=1&view=online",
        None,
        None,
        &[],
    )
    .await;
    assert_eq!(s1, StatusCode::OK);
    let (s2, h2, b2) = send(
        &cached_router,
        "GET",
        "/api/cluster/live?public=1&view=online",
        None,
        None,
        &[],
    )
    .await;
    assert_eq!(s2, StatusCode::OK);
    assert_eq!(b1, b2);
    assert_eq!(h1.get("etag"), h2.get("etag"));

    drop(router);
    drop(cached_router);
    pool.close().await;
}
