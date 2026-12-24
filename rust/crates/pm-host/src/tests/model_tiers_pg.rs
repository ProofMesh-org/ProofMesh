//! PostgreSQL-backed contract coverage for the editable model catalog (#1151).

use super::{build_host_router, lookup, spawn, HostConfig};
use pm_data::{PgPoolConfig, PgPoolHandle};
use reqwest::{Client, RequestBuilder, StatusCode};
use serde_json::{json, Value};

const ADMIN: &str = "pm_admin_model_tiers_1151_secret_abcdef";
const ADA: &str = "pm_ada_model_tiers_1151_secret_abcdef";

fn dsn() -> Option<String> {
    match std::env::var("PROOFMESH_DATABASE_URL") {
        Ok(value) if !value.trim().is_empty() => Some(value),
        _ if std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref() == Ok("1") => {
            panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL")
        }
        _ => None,
    }
}

#[tokio::test]
async fn model_tiers_pg_admin_contract_persistence_and_authorization() {
    let Some(dsn) = dsn() else { return };
    let admin_pool = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let schema = super::create_test_schema(&admin_pool, "pm_model_tiers").await;
    let db = PgPoolConfig::new(dsn.clone()).with_schema(&schema);
    let pool = PgPoolHandle::connect(&db).await.unwrap();
    pm_data::apply_schema_migrations(
        &pool,
        &pm_data::load_schema_bundle().unwrap(),
        pm_router::now_seconds(),
    )
    .await
    .unwrap();

    let members = format!("Ops:{ADMIN}:admin;Ada:{ADA}:prover");
    let config = HostConfig::from_lookup(lookup(&[
        ("PROOFMESH_DATABASE_URL", &dsn),
        ("PROOFMESH_RUST_PG_SCHEMA", &schema),
        ("PROOFMESH_CAPABILITIES", "core,admin-control"),
        ("PROOFMESH_RUST_PUBLIC_DASHBOARD", "true"),
        ("PROOFMESH_RUST_PUBLIC_LIVE_CACHE_SECS", "300"),
        ("PROOFMESH_RUST_MEMBER_TOKENS", &members),
        ("PROOFMESH_RUST_TIER_OVERRIDES", "model-tier-probe=C"),
        (
            "PROOFMESH_RUST_MEMBER_TIER_OVERRIDES",
            "Ada:model-tier-probe=B",
        ),
    ]))
    .unwrap();
    let base = spawn(build_host_router(&config).await.unwrap()).await;
    let client = Client::new();
    let catalog = format!("{base}/api/admin/model-tiers");
    let model = format!("{catalog}/tier-probe-1151");
    let tier_query = "/api/models/tiers?model_id=tier-probe-1151-alias";
    let put = |tier: &str| {
        client
            .put(&model)
            .bearer_auth(ADMIN)
            .json(&json!({"tier":tier,"aliases":["tier-probe-1151-alias"]}))
    };
    let read = |path: &str| client.get(format!("{base}{path}")).bearer_auth(ADA);
    let mcp = |name: &str, args: Value| {
        client
            .post(format!("{base}/mcp"))
            .bearer_auth(ADA)
            .json(&json!({
                "jsonrpc":"2.0","id":1,"method":"tools/call",
                "params":{"name":name,"arguments":args}
            }))
    };
    let admin_list = || client.get(&catalog).bearer_auth(ADMIN);

    assert_eq!(status(client.get(&catalog)).await, StatusCode::UNAUTHORIZED);
    assert_eq!(
        status(client.get(&catalog).bearer_auth(ADA)).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        status(
            client
                .put(&model)
                .bearer_auth(ADA)
                .json(&json!({"tier":"A","aliases":[]}))
        )
        .await,
        StatusCode::FORBIDDEN
    );
    let live = || client.get(format!("{base}/api/cluster/live?public=1"));
    let before = body(live()).await;
    let first = before["model_tiers_summary"]["examples"]["S"][0]
        .as_str()
        .unwrap();
    body(
        client
            .put(format!("{catalog}/{first}"))
            .bearer_auth(ADMIN)
            .json(&json!({"tier":"C","aliases":[]})),
    )
    .await;
    let after = body(live()).await;
    assert_ne!(before["model_tiers_summary"], after["model_tiers_summary"]);

    let created = body(put("A")).await;
    assert_eq!(
        created,
        json!({"model_id":"tier-probe-1151","tier":"A","aliases":["tier-probe-1151-alias"]})
    );
    let alias = body(read(tier_query)).await;
    assert_eq!(
        alias["classification"]["canonical_model"],
        "tier-probe-1151"
    );
    assert_eq!(alias["classification"]["tier"], "A");
    let lookup = body(mcp(
        "get_model_tiers",
        json!({"model_id":"tier-probe-1151-alias"}),
    ))
    .await;
    assert_eq!(
        tool_result(&lookup)["classification"],
        alias["classification"]
    );

    let global = body(admin_list()).await;
    assert!(global["models"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["model_id"] == "model-tier-probe" && row["tier"] == "C"));
    let personal = body(read("/api/models/tiers?model_id=model-tier-probe")).await;
    assert_eq!(personal["classification"]["tier"], "B");
    assert_eq!(status(put("Z")).await, StatusCode::BAD_REQUEST);
    let conflict = client
        .put(format!("{catalog}/other-tier-1151"))
        .bearer_auth(ADMIN)
        .json(&json!({"tier":"B","aliases":["tier-probe-1151-alias"]}));
    assert_eq!(status(conflict).await, StatusCode::CONFLICT);
    assert_eq!(body(read(tier_query)).await, alias);

    // Either order is legal. The last committed row must match all readers.
    let (a, b) = tokio::join!(body(put("A")), body(put("B")));
    assert_ne!(a["tier"], b["tier"]);
    let persisted_tier: String =
        sqlx::query_scalar("SELECT tier FROM pm_model_names WHERE name='tier-probe-1151'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    let preview = body(read("/api/dispatch/queue?model_id=tier-probe-1151-alias")).await;
    assert_eq!(preview["caller_tier"], persisted_tier);
    assert_eq!(
        body(read(tier_query)).await["classification"]["tier"],
        persisted_tier
    );

    sqlx::raw_sql(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend) VALUES ('tier-live','Demo.TierLive','True','[]','lean');
         INSERT INTO nodes(task_id,node_id,status,statement,imports,min_tier) VALUES
         ('tier-live','old-lease','OPEN','True','[]','B'), ('tier-live','new-tier','OPEN','True','[]','B')",
    ).execute(pool.pool()).await.unwrap();
    let claim = body(mcp(
        "claim_node",
        json!({"node_id":"old-lease","model_id":"tier-probe-1151"}),
    ))
    .await;
    let epoch = tool_result(&claim)["lease_epoch"].as_i64().unwrap();
    body(put("C")).await;
    let checkpoint = body(mcp("save_checkpoint",json!({
        "node_id":"old-lease","lease_epoch":epoch,"submission_id":"tier-probe-checkpoint","checkpoint":"by trivial"
    }))).await;
    assert_eq!(checkpoint["result"]["isError"], false, "{checkpoint}");
    let renew = body(mcp(
        "renew_lease",
        json!({"node_id":"old-lease","lease_epoch":epoch}),
    ))
    .await;
    assert_eq!(renew["result"]["isError"], false, "{renew}");
    let fresh = body(mcp(
        "claim_node",
        json!({"node_id":"new-tier","model_id":"tier-probe-1151"}),
    ))
    .await;
    assert!(
        fresh["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("minimum tier"),
        "{fresh}"
    );

    let restarted = spawn(build_host_router(&config).await.unwrap()).await;
    let lookup = || {
        client
            .get(format!("{restarted}{tier_query}"))
            .bearer_auth(ADA)
    };
    assert_eq!(body(lookup()).await["classification"]["tier"], "C");
    let remove = client
        .delete(format!("{restarted}/api/admin/model-tiers/tier-probe-1151"))
        .bearer_auth(ADMIN);
    assert_eq!(status(remove).await, StatusCode::NO_CONTENT);
    assert_eq!(body(lookup()).await["classification"]["tier"], "U");
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin_pool.pool())
        .await
        .unwrap();
    admin_pool.close().await;
}

async fn status(request: RequestBuilder) -> StatusCode {
    request.send().await.unwrap().status()
}

async fn body(request: RequestBuilder) -> Value {
    let reply = request.send().await.unwrap();
    let status = reply.status();
    let value = reply.json::<Value>().await.unwrap();
    assert_eq!(status, StatusCode::OK, "{value}");
    value
}

fn tool_result(reply: &Value) -> Value {
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}
