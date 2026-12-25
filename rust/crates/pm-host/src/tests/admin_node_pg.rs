use super::{build_host_router, call, create_test_schema, lookup, HostConfig};
use axum::{
    body::Body,
    http::{Request, StatusCode},
    Router,
};
use pm_data::{
    AccountAdminRepository, ClusterRepository, DataError, PgPoolConfig, PgPoolHandle,
    PgRepositories,
};
use serde_json::{json, Value};

const ADMIN: &str = "pm_admin_attribution_test_0123456789abcdef0123456789";
const MEMBER: &str = "pm_member_attribution_test_0123456789abcdef0123456789";
const LEAF: &str = "/api/admin/nodes/leaf";
const UPDATE: &str = "/api/admin/nodes/leaf/contributor";
const PUBLIC: &str = "/api/cluster/live?public=1";

async fn send(
    app: &Router,
    path: &str,
    token: Option<&str>,
    payload: Option<Value>,
    expected: StatusCode,
) -> Value {
    let mut req = Request::builder().uri(path);
    if let Some(token) = token {
        req = req.header("authorization", format!("Bearer {token}"));
    }
    let body = if let Some(payload) = payload {
        req = req
            .method("POST")
            .header("content-type", "application/json");
        Body::from(payload.to_string())
    } else {
        Body::empty()
    };
    let (status, _, bytes) = call(app.clone(), req.body(body).unwrap()).await;
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(status, expected, "{path}: {body}");
    body
}

#[tokio::test]
async fn admin_node_attribution_pg_contract() {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1")
        );
        return;
    };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let schema = create_test_schema(&admin, "pm_attribution").await;
    let local = tokio::task::LocalSet::new();
    let test = local.spawn_local(run(dsn, schema.clone()));
    let result = local.run_until(test).await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
    result.unwrap();
}

async fn run(dsn: String, schema: String) {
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
    sqlx::raw_sql(
        "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend)
         VALUES ('demo', 'Demo', 'P', '[]', 'lean');
         INSERT INTO nodes(node_id, task_id, statement, imports, status)
         VALUES ('parent','demo','P','[]','DECOMPOSED');
         INSERT INTO nodes(node_id, task_id, statement, imports, status, parent_node_id,
                           contributor, claimed_by, harness, verified_body)
         VALUES ('leaf','demo','Q','[]','VERIFIED','parent','Proxy:cli','Proxy:cli','cli','proof');
         INSERT INTO nodes(node_id, task_id, statement, imports, status)
         SELECT s, 'demo','X','[]',s FROM unnest(ARRAY['OPEN','LEASED','NEEDS_REPLAN','PRUNED']) AS s;"
    ).execute(pool.pool()).await.unwrap();
    let tokens = format!("Ops:{ADMIN}:admin;Proxy:{MEMBER}:prover");
    let config = HostConfig::from_lookup(lookup(&[
        ("PROOFMESH_DATABASE_URL", &dsn),
        ("PROOFMESH_RUST_PG_SCHEMA", &schema),
        ("PROOFMESH_CAPABILITIES", "live,admin-control,planner"),
        (
            "PROOFMESH_TOKEN",
            "pm_host_attribution_test_0123456789abcdef0123456789",
        ),
        ("PROOFMESH_RUST_MEMBER_TOKENS", &tokens),
        ("PROOFMESH_RUST_PUBLIC_LIVE_CACHE_SECS", "300"),
    ]))
    .unwrap();
    let app = build_host_router(&config).await.unwrap();
    let ops = Some(ADMIN);
    let change = json!({"contributor":" Alice:claude ", "reason":"  submitted verbatim ", "expected_contributor":"Proxy:cli"});
    for (token, status) in [
        (None, StatusCode::UNAUTHORIZED),
        (Some(MEMBER), StatusCode::FORBIDDEN),
    ] {
        send(&app, LEAF, token, None, status).await;
        send(&app, UPDATE, token, Some(change.clone()), status).await;
    }
    send(
        &app,
        "/api/admin/nodes/missing",
        ops,
        None,
        StatusCode::NOT_FOUND,
    )
    .await;
    send(
        &app,
        "/api/admin/nodes/missing/contributor",
        ops,
        Some(change.clone()),
        StatusCode::NOT_FOUND,
    )
    .await;
    for status in ["OPEN", "LEASED", "NEEDS_REPLAN", "PRUNED"] {
        let path = format!("/api/admin/nodes/{status}/contributor");
        let result = send(
            &app,
            &path,
            ops,
            Some(json!({"contributor":"Alice","reason":"r"})),
            StatusCode::CONFLICT,
        )
        .await;
        assert_eq!(result["error"], "node_not_attributable");
    }
    for (name, reason) in [(" ", "r"), ("a", " "), ("a b", "r"), ("a\u{7f}", "r")] {
        send(
            &app,
            UPDATE,
            ops,
            Some(json!({"contributor":name,"reason":reason})),
            StatusCode::BAD_REQUEST,
        )
        .await;
    }
    let stale = json!({"contributor":"Alice:claude","reason":"r","expected_contributor":null});
    let conflict = send(&app, UPDATE, ops, Some(stale), StatusCode::CONFLICT).await;
    assert_eq!(conflict["error"], "contributor_changed");
    let before = send(&app, LEAF, ops, None, StatusCode::OK).await;
    assert_eq!(before["canonical_member"], "Proxy");
    assert_eq!(before["history"], json!([]));
    let board = send(&app, "/api/leaderboard", ops, None, StatusCode::OK).await;
    assert_eq!(board["members"][0]["member"], "Proxy");

    let saved = send(&app, UPDATE, ops, Some(change.clone()), StatusCode::OK).await;
    assert_eq!(saved["changed"], true);
    assert_eq!(saved["old_contributor"], "Proxy:cli");
    assert_eq!(saved["new_contributor"], "Alice:claude");
    assert_eq!(saved["canonical_member"], "Alice");
    assert!(saved["audit_id"].is_i64());
    send(&app, UPDATE, ops, Some(change), StatusCode::CONFLICT).await;
    let noop = send(
        &app,
        UPDATE,
        ops,
        Some(json!({"contributor":"Alice:claude","reason":"again"})),
        StatusCode::OK,
    )
    .await;
    assert_eq!(noop["changed"], false);
    assert!(noop["audit_id"].is_null());
    let detail = send(&app, LEAF, ops, None, StatusCode::OK).await;
    assert_eq!(detail["task_id"], "demo");
    assert_eq!(detail["difficulty"], "normal");
    assert_eq!(detail["status"], "VERIFIED");
    assert_eq!(detail["contributor"], "Alice:claude");
    assert_eq!(detail["history"].as_array().unwrap().len(), 1);
    let audit = &detail["history"][0];
    assert_eq!(audit["actor"], "Ops");
    assert_eq!(audit["id"], saved["audit_id"]);
    assert_eq!(audit["old_contributor"], "Proxy:cli");
    assert_eq!(audit["new_contributor"], "Alice:claude");
    assert_eq!(audit["reason"], "submitted verbatim");
    assert!(audit["at"].as_f64().unwrap() > 0.);
    let stored: (String, String, String) = sqlx::query_as(
        "SELECT a.task_id, n.claimed_by, n.verified_body FROM node_contributor_changes a
         JOIN nodes n USING(node_id) WHERE a.id = $1",
    )
    .bind(saved["audit_id"].as_i64().unwrap())
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(stored, ("demo".into(), "Proxy:cli".into(), "proof".into()));

    // Warm a long-lived anonymous snapshot, then credit a previously unassigned parent.
    let public = send(&app, PUBLIC, None, None, StatusCode::OK).await;
    assert_eq!(public["outcomes"]["accepted_decompositions"], 0);
    let parent = json!({"contributor":"Bob","reason":"decomposition","expected_contributor":null});
    send(
        &app,
        "/api/admin/nodes/parent/contributor",
        ops,
        Some(parent),
        StatusCode::OK,
    )
    .await;
    let public = send(&app, PUBLIC, None, None, StatusCode::OK).await;
    assert_eq!(public["outcomes"]["accepted_decompositions"], 1);
    let board = send(&app, "/api/leaderboard", ops, None, StatusCode::OK).await;
    assert_eq!(board["members"][0]["member"], "Alice");
    assert_eq!(board["members"][0]["impact_score"], 6.0);
    assert_eq!(board["members"][1]["member"], "Bob");
    let repo = PgRepositories::new(pool.clone());
    let raw = repo
        .leaderboard_projection(pm_router::now_seconds(), 90.)
        .await
        .unwrap();
    let weights = pm_service::live::settlement_weights(&raw.contributions.nodes).unwrap();
    assert_eq!(
        weights,
        std::collections::BTreeMap::from([("Alice", 6_000_000), ("Bob", 1_200_000)])
    );
    let credits = send(&app, "/api/tasks/demo/credits", ops, None, StatusCode::OK).await;
    assert_eq!(credits["contributors"][0]["contributor"], "Alice:claude");
    assert_eq!(credits["contributors"][0]["harness"], "cli");

    // Force the second statement to fail: the contributor update must roll back too.
    sqlx::query("ALTER TABLE node_contributor_changes ADD CHECK (new_contributor <> 'Rejected')")
        .execute(pool.pool())
        .await
        .unwrap();
    send(
        &app,
        UPDATE,
        ops,
        Some(json!({"contributor":"Rejected","reason":"rollback"})),
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    let unchanged = send(&app, LEAF, ops, None, StatusCode::OK).await;
    assert_eq!(unchanged, detail);

    // Only one writer can succeed against the same previously observed value.
    let correction = |name: &str| pm_domain::ContributorCorrection {
        contributor: name.into(),
        reason: "concurrent correction".into(),
        expected_contributor: Some(Some("Alice:claude".into())),
    };
    let (a, b) = tokio::join!(
        repo.correct_contributor("leaf", "Ops", correction("Carol")),
        repo.correct_contributor("leaf", "Ops", correction("Dave")),
    );
    let (winner, loser) = if a.is_ok() { (a, b) } else { (b, a) };
    let winner = winner.unwrap();
    assert_eq!(
        loser.unwrap_err(),
        DataError::Conflict("contributor_changed".into())
    );
    let latest = repo.admin_node("leaf").await.unwrap();
    assert_eq!(latest.history.len(), 2);
    assert_eq!(latest.history[0].new_contributor, winner.new_contributor);
    assert_eq!(latest.history[1].new_contributor, "Alice:claude");
    pool.close().await;
}
