//! PostgreSQL-backed contract coverage for the editable model catalog (#1151).

use super::{build_host_router, lookup, spawn, HostConfig};
use pm_data::{PgPoolConfig, PgPoolHandle};
use reqwest::{Client, RequestBuilder, StatusCode};
use serde_json::{json, Value};

const ADMIN: &str = "pm_admin_model_tiers_1151_secret_abcdef";
const ADA_PLANNER: &str = "pm_plan_model_tiers_1151_secret_abcdef";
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
    let pool = PgPoolHandle::connect_isolated(&db).await.unwrap();
    pm_data::apply_schema_migrations(
        &pool,
        &pm_data::load_schema_bundle().unwrap(),
        pm_router::now_seconds(),
    )
    .await
    .unwrap();

    let members = format!("Ops:{ADMIN}:admin;Ada:{ADA}:prover;Ada:{ADA_PLANNER}:planner");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tiers.json");
    let rules = r#"{"members":{"Ada":{"qwen4-max":"S"}}}"#;
    std::fs::write(&path, rules).unwrap();
    let config = HostConfig::from_lookup(lookup(&[
        ("PROOFMESH_DATABASE_URL", &dsn),
        (
            "PROOFMESH_RUST_MODEL_TIER_OVERRIDES_FILE",
            path.to_str().unwrap(),
        ),
        ("PROOFMESH_RUST_PG_SCHEMA", &schema),
        ("PROOFMESH_RUST_ROUTES", "live,tiers,mcp,admin-control"),
        ("PROOFMESH_RUST_BACKGROUND_TASKS", "false"),
        (
            "PROOFMESH_TOKEN",
            "pm_host_1151_test_0123456789abcdef0123456789abcdef",
        ),
        ("PROOFMESH_RUST_PUBLIC_DASHBOARD", "true"),
        ("PROOFMESH_RUST_PUBLIC_LIVE_CACHE_SECS", "300"),
        ("PROOFMESH_RUST_MEMBER_TOKENS", &members),
        (
            "PROOFMESH_RUST_TIER_OVERRIDES",
            "model-tier-probe=C;gpt-*=C",
        ),
        (
            "PROOFMESH_RUST_MEMBER_TIER_OVERRIDES",
            "Ada:model-tier-probe=B|qwen4-max=S|chatgpt-dot=B",
        ),
    ]))
    .unwrap();
    let base = spawn(build_host_router(&config).await.unwrap()).await;
    let client = Client::new();
    let catalog = format!("{base}/api/admin/model-tiers");
    let model = format!("{catalog}/tier-probe-1151");
    let tier_query = "/api/models/tiers?model_id=tier-probe-1151-alias";
    let put = |tier: &str, version: &str| {
        client
            .put(&model)
            .query(&[("version", version)])
            .bearer_auth(ADMIN)
            .json(&json!({"tier":tier,"aliases":["tier-probe-1151-alias"]}))
    };
    let read = |path: &str| client.get(format!("{base}{path}")).bearer_auth(ADA);
    let mcp = |name: &str, args: Value| {
        client
            .post(format!("{base}/mcp"))
            // Same member, planner-only list_work and ordinary prover claims.
            .bearer_auth(if name == "list_work" {
                ADA_PLANNER
            } else {
                ADA
            })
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
    let initial = body(admin_list()).await;
    let version = |id: &str| {
        initial["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["model_id"] == id)
            .unwrap()["version"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    // Dot is a routing policy, not a benchmark. Exercise the actual PG seed
    // and ensure neither member overrides nor admin edits leak across readers.
    let dot = "/api/models/tiers?model_id=chatgpt-dot";
    let public_dot = || client.get(format!("{base}{dot}"));
    let default = body(public_dot()).await;
    assert_eq!(default["classification"]["tier"], "S");
    assert_eq!(default["classification"]["matched_by"], "routing_default");
    assert_eq!(default["classification"]["benchmark_sources"], json!([]));
    for generic in ["ChatGPT", "other", "chatgpt-dot-preview"] {
        let query = format!("/api/models/tiers?model_id={generic}");
        assert_eq!(
            body(read(&query)).await["classification"]["tier"],
            "U",
            "{generic}"
        );
    }
    assert_eq!(body(read(dot)).await["classification"]["tier"], "B");
    body(
        client
            .put(format!(
                "{catalog}/chatgpt-dot?version={}",
                version("chatgpt-dot")
            ))
            .bearer_auth(ADMIN)
            .json(&json!({"tier":"A","aliases":[]})),
    )
    .await;
    let edited = body(public_dot()).await;
    assert_eq!(edited["classification"]["tier"], "A");
    assert_eq!(edited["classification"]["matched_by"], "override");
    assert_eq!(edited["classification"]["benchmark_sources"], json!([]));
    assert_eq!(body(read(dot)).await["classification"]["tier"], "B");
    body(
        client
            .put(format!(
                "{catalog}/gpt-6.2-astra?version={}",
                version("gpt-6.2-astra")
            ))
            .bearer_auth(ADMIN)
            .json(&json!({"tier":"S","aliases":["astra-demo"]})),
    )
    .await;
    assert_eq!(
        body(read("/api/models/tiers?model_id=astra-demo")).await["classification"]["tier"],
        "C"
    );
    assert_eq!(
        status(
            client
                .delete(format!(
                    "{catalog}/qwen4-max?version={}",
                    version("qwen4-max")
                ))
                .bearer_auth(ADMIN)
        )
        .await,
        StatusCode::NO_CONTENT
    );
    let suffix = "/api/models/tiers?model_id=qwen4-max-high";
    assert_eq!(body(read(suffix)).await["classification"]["tier"], "S");
    assert_eq!(
        body(client.get(format!("{base}{suffix}"))).await["classification"]["tier"],
        "U"
    );
    let live = || client.get(format!("{base}/api/cluster/live?public=1"));
    let before = body(live()).await;
    let first = before["model_tiers_summary"]["examples"]["S"][0]
        .as_str()
        .unwrap();
    body(
        client
            .put(format!("{catalog}/{first}?version={}", version(first)))
            .bearer_auth(ADMIN)
            .json(&json!({"tier":"C","aliases":[]})),
    )
    .await;
    let after = body(live()).await;
    assert_ne!(before["model_tiers_summary"], after["model_tiers_summary"]);

    let created = body(put("A", "new")).await;
    assert_eq!(
        created,
        json!({"version":created["version"],"model_id":"tier-probe-1151","tier":"A","aliases":["tier-probe-1151-alias"]})
    );
    let alias = body(read(tier_query)).await;
    assert_eq!(
        alias["classification"]["canonical_model"],
        "tier-probe-1151"
    );
    assert_eq!(alias["classification"]["tier"], "A");
    let lookup = body(mcp(
        "list_work",
        json!({"view":"dispatch_queue","model_id":"tier-probe-1151-alias"}),
    ))
    .await;
    assert_eq!(
        tool_result(&lookup)["caller_tier"],
        alias["classification"]["tier"]
    );

    let global = body(admin_list()).await;
    assert!(global["models"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["model_id"] == "model-tier-probe" && row["tier"] == "C"));
    let personal = body(read("/api/models/tiers?model_id=model-tier-probe")).await;
    assert_eq!(personal["classification"]["tier"], "B");
    assert_eq!(status(put("Z", "new")).await, StatusCode::BAD_REQUEST);
    let conflict = client
        .put(format!("{catalog}/other-tier-1151?version=new"))
        .bearer_auth(ADMIN)
        .json(&json!({"tier":"B","aliases":["tier-probe-1151-alias"]}));
    assert_eq!(status(conflict).await, StatusCode::CONFLICT);
    assert_eq!(body(read(tier_query)).await, alias);

    let old = created["version"].as_str().unwrap();
    let (a, b) = tokio::join!(status(put("A", old)), status(put("B", old)));
    assert!(matches!(
        (a, b),
        (StatusCode::OK, StatusCode::CONFLICT) | (StatusCode::CONFLICT, StatusCode::OK)
    ));
    assert_eq!(
        status(
            client
                .delete(format!("{model}?version={old}"))
                .bearer_auth(ADMIN)
        )
        .await,
        StatusCode::CONFLICT
    );
    let active = body(admin_list()).await;
    let current = active["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["model_id"] == "tier-probe-1151")
        .unwrap()["version"]
        .as_str()
        .unwrap();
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
    let changed = body(put("C", current)).await;
    let checkpoint = body(mcp("save_checkpoint",json!({
        "node_id":"old-lease","lease_epoch":epoch,"submission_id":"tier-probe-checkpoint","checkpoint":"by trivial"
    }))).await;
    assert_eq!(checkpoint["result"]["isError"], false, "{checkpoint}");
    let renew = body(mcp(
        "manage_lease",
        json!({"action":"renew","node_id":"old-lease","lease_epoch":epoch}),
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

    let reload = || client.post(format!("{catalog}/reload")).bearer_auth(ADMIN);
    assert_eq!(status(reload()).await, StatusCode::OK);
    std::fs::write(
        &path,
        r#"{"members":{"Ada":{"qwen4-max":"A","extra":"B"}}}"#,
    )
    .unwrap();
    assert_eq!(status(reload()).await, StatusCode::OK);
    assert_eq!(body(read(suffix)).await["classification"]["tier"], "A");
    for invalid in [
        r#"{"members":{"Bob":{"qwen4-max":"S"}}}"#,
        r#"{"members":{"Ada":{"unknown-max":"S"}}}"#,
    ] {
        std::fs::write(&path, invalid).unwrap();
        assert_eq!(status(reload()).await, StatusCode::CONFLICT);
        assert_eq!(body(read(suffix)).await["classification"]["tier"], "A");
    }
    std::fs::write(&path, rules).unwrap();
    assert_eq!(status(reload()).await, StatusCode::OK);
    let restarted = spawn(build_host_router(&config).await.unwrap()).await;
    let lookup = || {
        client
            .get(format!("{restarted}{tier_query}"))
            .bearer_auth(ADA)
    };
    assert_eq!(body(lookup()).await["classification"]["tier"], "C");
    assert_eq!(
        body(client.get(format!("{restarted}{suffix}")).bearer_auth(ADA)).await["classification"]
            ["tier"],
        "S"
    );
    assert_eq!(
        body(client.get(format!("{restarted}{suffix}"))).await["classification"]["tier"],
        "U"
    );
    let remove = client
        .delete(format!(
            "{restarted}/api/admin/model-tiers/tier-probe-1151?version={}",
            changed["version"].as_str().unwrap()
        ))
        .bearer_auth(ADMIN);
    assert_eq!(status(remove).await, StatusCode::NO_CONTENT);
    assert_eq!(body(lookup()).await["classification"]["tier"], "U");
    let stale = client
        .put(format!(
            "{restarted}/api/admin/model-tiers/tier-probe-1151?version={}",
            changed["version"].as_str().unwrap()
        ))
        .bearer_auth(ADMIN)
        .json(&json!({"tier":"S","aliases":[]}));
    assert_eq!(status(stale).await, StatusCode::CONFLICT);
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
