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
    assert_eq!(initial["audit"], json!([]));
    assert!(initial["models"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["model_id"] == "chatgpt-dot" && row["source"] == "routing_default"));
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
    assert!(edited.get("audit").is_none());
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
    assert!(after["model_tiers_summary"].get("audit").is_none());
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
        .any(|row| row["model_id"] == "tier-probe-1151" && row["source"] == "override"));
    let latest = &global["audit"][0];
    assert!(latest["id"].as_str().unwrap().parse::<i64>().unwrap() > 0);
    assert!(latest["changed_at"].as_i64().unwrap() > 0);
    assert_eq!(latest["actor"], "Ops");
    assert_eq!(latest["action"], "put");
    assert_eq!(latest["model_id"], "tier-probe-1151");
    assert_eq!(latest["tier"], "A");
    assert_eq!(latest["aliases"], json!(["tier-probe-1151-alias"]));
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
    // Only the winning concurrent edit made it into this generation.
    assert_eq!(
        &active["audit"].as_array().unwrap()[1..],
        global["audit"].as_array().unwrap()
    );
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
    let saved = admin_list().send().await.unwrap();
    let etag = saved.headers()["etag"].clone();
    let saved: Value = saved.json().await.unwrap();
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
    let directory = || {
        client
            .get(format!("{restarted}/api/admin/model-tiers"))
            .bearer_auth(ADMIN)
    };
    assert_eq!(
        status(directory().header("if-none-match", etag.clone())).await,
        StatusCode::NOT_MODIFIED
    );
    assert_eq!(body(directory()).await, saved);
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
    let removed = body(directory().header("if-none-match", etag)).await;
    let deleted = &removed["audit"][0];
    assert_eq!(deleted["action"], "delete");
    assert_eq!(deleted["model_id"], "tier-probe-1151");
    assert_eq!(deleted["tier"], "C");
    assert_eq!(deleted["aliases"], json!(["tier-probe-1151-alias"]));
    assert_eq!(
        &removed["audit"].as_array().unwrap()[1..],
        saved["audit"].as_array().unwrap()
    );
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

#[tokio::test]
async fn fresh_catalog_and_online_alias_match_http_mcp_and_real_claims() {
    super::run_with_pg_pool("pm_tiers_871", |pool, db| async move {
        let members = format!("Ops:{ADMIN}:admin;Ada:{ADA}:prover;Ada:{ADA_PLANNER}:planner");
        let config = HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", &db.dsn),
            ("PROOFMESH_RUST_PG_SCHEMA", db.schema.as_deref().unwrap()),
            ("PROOFMESH_CAPABILITIES", "core,admin-control"),
            ("PROOFMESH_RUST_BACKGROUND_TASKS", "false"),
            ("PROOFMESH_RUST_PUBLIC_DASHBOARD", "true"),
            ("PROOFMESH_RUST_MEMBER_TOKENS", &members),
        ]))
        .unwrap();
        let base = spawn(build_host_router(&config).await.unwrap()).await;
        let client = Client::builder().no_proxy().build().unwrap();
        let mcp = |name: &str, args: Value| {
            client
                .post(format!("{base}/mcp"))
                .bearer_auth(if name == "list_work" {
                    ADA_PLANNER
                } else {
                    ADA
                })
                .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                    "params":{"name":name,"arguments":args}}))
        };
        let classify = async |model: &str| {
            let url = format!("{base}/api/models/tiers");
            let anon = body(client.get(&url).query(&[("model_id", model)])).await;
            let member = body(
                client
                    .get(&url)
                    .query(&[("model_id", model)])
                    .bearer_auth(ADA),
            )
            .await;
            let c = &member["classification"];
            assert_eq!(anon["classification"], *c);
            let preview = body(
                client
                    .get(format!("{base}/api/dispatch/queue"))
                    .query(&[("model_id", model)])
                    .bearer_auth(ADA),
            )
            .await;
            let planner = tool_result(
                &body(mcp(
                    "list_work",
                    json!({"view":"dispatch_queue","model_id":model}),
                ))
                .await,
            );
            for queue in [&preview, &planner] {
                assert_eq!(queue["caller_tier"], c["tier"], "{model}");
                let details = queue["caller_tier_details"].as_object().unwrap();
                assert_eq!(details["registration_status"], c["registration_status"]);
                for (name, value) in details {
                    assert_eq!(value, &c[name], "{model}: {name}");
                }
            }
            c.clone()
        };

        for (model, tier, status) in [
            ("Gemini_4_Hydrogen", "A", "registered"),
            ("Moonshot/K3.1_Pro", "B", "registered"),
            ("minimax-m4", "A", "registered"),
            ("minimax-m3", "U", "registered"),
            ("Codex/OpenAI/gpt-5.4-high", "B", "registered"),
            ("deepseek-flash", "C", "registered"),
            ("deepseek-v4.1-flash-1214", "B", "registered"),
            ("step-5", "U", "pending"),
            ("OpenAI/GPT_6.3_Astra-xhigh", "U", "unregistered"),
        ] {
            let c = classify(model).await;
            assert_eq!(c["tier"], tier, "{model}");
            assert_eq!(c["registration_status"], status, "{model}");
            assert_eq!(c.get("reason").is_some(), status == "unregistered");
            if status != "registered" {
                assert_eq!(c["benchmark_sources"], json!([]));
            }
        }

        sqlx::raw_sql(
            "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
             VALUES ('tier-test','Demo','True','[]','lean');
             INSERT INTO nodes(task_id,node_id,statement,imports,min_tier)
             VALUES ('tier-test','direct','True','[]','B'),('tier-test','auto','True','[]','B');",
        )
        .execute(pool.pool())
        .await
        .unwrap();
        let model = "DeepSeek/DeepSeek_Flash_1214-high";
        let unlisted = classify(model).await;
        assert_eq!(unlisted["reason"], "model_not_registered");
        assert!(unlisted["registration_url"]
            .as_str()
            .unwrap()
            .ends_with("/issues/new"));
        let claim = |targeted: bool| {
            let mut args = json!({"model_id":model});
            if targeted {
                args["node_id"] = json!("direct");
            } else {
                args["task_id"] = json!("tier-test");
            }
            mcp("claim_node", args)
        };
        let refused = body(claim(true)).await;
        assert_eq!(refused["result"]["isError"], true);
        assert_eq!(tool_result(&body(claim(false)).await)["dispatched"], false);
        let epochs: i64 = sqlx::query_scalar("SELECT sum(lease_epoch) FROM nodes")
            .fetch_one(pool.pool())
            .await
            .unwrap();
        assert_eq!(epochs, 0);

        // A fixture-only admin decision. No version inherits a grade implicitly.
        let canonical = "deepseek-v4.1-flash-1214";
        let before = classify(canonical).await;
        let edit = body(
            client
                .put(format!("{base}/api/admin/model-tiers/{canonical}"))
                .bearer_auth(ADMIN)
                .query(&[("version", before["catalog_entry_version"].as_str().unwrap())])
                .json(&json!({"tier":"B","aliases":["deepseek-flash-1214"]})),
        )
        .await;
        let registered = classify(model).await;
        assert_eq!(registered["canonical_model"], canonical);
        assert_eq!(registered["tier"], "B");
        assert_eq!(registered["matched_by"], "catalog");
        assert_eq!(registered["catalog_entry_version"], edit["version"]);
        assert!(registered.get("reason").is_none());
        assert_eq!(tool_result(&body(claim(true)).await)["node_id"], "direct");
        assert_eq!(tool_result(&body(claim(false)).await)["node_id"], "auto");
    })
    .await;
}
