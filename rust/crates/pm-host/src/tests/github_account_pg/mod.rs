mod tokens;
mod web;

mod formal_compute;

use super::{build_host_router_with_github, create_test_schema, lookup, spawn, HostConfig};
use pm_data::{PgPoolConfig, PgPoolHandle};
use pm_service::auth::sha256_bearer;
use reqwest::{Client, RequestBuilder, Url};
use serde_json::{json, Value};
use std::sync::Arc;
use web::TestGitHubApi;

async fn with_schema<F: std::future::Future<Output = ()> + 'static>(
    check: fn(HostConfig, PgPoolConfig) -> F,
) {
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
    let schema = create_test_schema(&admin, "pm_github_account").await;
    let config = HostConfig::from_lookup(lookup(&[
        ("PROOFMESH_DATABASE_URL", &dsn),
        ("PROOFMESH_RUST_PG_SCHEMA", &schema),
        ("PROOFMESH_RUST_ROUTES", "live"),
        ("PROOFMESH_RUST_PUBLIC_DASHBOARD", "1"),
        ("PROOFMESH_RUST_PUBLIC_LIVE_CACHE_SECS", "60"),
        (
            "PROOFMESH_RUST_MEMBER_TOKENS",
            "Alice:worker-fixture:draft_verifier",
        ),
    ]))
    .unwrap();
    let local = tokio::task::LocalSet::new();
    let fixture_config = PgPoolConfig::new(dsn).with_schema(&schema);
    let test = local.spawn_local(check(config, fixture_config));
    let result = local.run_until(test).await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
    result.unwrap();
}

async fn migrated_pool(fixture_config: PgPoolConfig) -> PgPoolHandle {
    let pool = PgPoolHandle::connect(&fixture_config).await.unwrap();
    pm_data::apply_schema_migrations(
        &pool,
        &pm_data::load_schema_bundle().unwrap(),
        pm_router::now_seconds(),
    )
    .await
    .unwrap();
    pool
}

async fn expect_inner(r: RequestBuilder, status: u16, require_no_store: bool) -> Value {
    let r = r.send().await.unwrap();
    let actual = r.status();
    let cache = r
        .headers()
        .get("cache-control")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let text = r.text().await.unwrap();
    assert_eq!(actual, status, "{text}");
    if require_no_store {
        assert_eq!(cache.as_deref(), Some("no-store"));
    }
    serde_json::from_str(&text).unwrap()
}

async fn expect(r: RequestBuilder, status: u16) -> Value {
    expect_inner(r, status, false).await
}

async fn expect_no_store(r: RequestBuilder, status: u16) -> Value {
    expect_inner(r, status, true).await
}

#[tokio::test]
async fn github_account_pg16() {
    with_schema(check).await
}

async fn check(mut config: HostConfig, fixture: PgPoolConfig) {
    use pm_router::RouteGroup::*;
    let pool = migrated_pool(fixture).await;
    config.github_login = true;
    config.open_registration = true;
    config
        .routes
        .extend([Health, Runtime, Projects, Mcp, ProverAgents, AdminControl]);
    let origin = "https://host.test";
    let build_commit = "ae3e4bf61234567890abcdef1234567890abcdef";
    let deployed_at = "2026-12-20T08:27:35Z";
    config.github_origin = Some(origin.into());
    config.github_client_id = Some("fixture".into());
    config.github_client_secret = Some("fixture".into());
    config.client_artifacts_hosted = true;
    config.build_commit = Some(build_commit.into());
    config.deployed_at = Some(deployed_at.into());

    let github_api = Arc::new(TestGitHubApi {
        id: 1,
        login: "octo".into(),
    });
    let url = spawn(
        build_host_router_with_github(&config, github_api)
            .await
            .unwrap(),
    )
    .await;

    let admin = format!("pm_web_{}", "a".repeat(43));
    sqlx::query(
        r#"INSERT INTO github_members(github_id,login,member_id,roles,joined_at)
        VALUES(2,'admin','Admin','["admin"]',1)"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query("INSERT INTO github_sessions VALUES($1,2,'admin',$2)")
        .bind(sha256_bearer(&admin))
        .bind(pm_router::now_seconds() + 600.)
        .execute(pool.pool())
        .await
        .unwrap();

    let base = Url::parse(&url).unwrap();
    assert_eq!(base.host_str(), Some("127.0.0.1"));
    let endpoint = |path: &str| {
        let mut target = base.clone();
        target.set_path(path);
        target
    };
    let c = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let post = |path: &str, v: Value| {
        c.post(endpoint(path))
            .header("content-type", "application/json")
            .body(v.to_string())
    };

    let (web, cookie) =
        web::check_login(&c, &endpoint, &post, origin, build_commit, deployed_at).await;
    let mint = |payload: Value| post("/api/me/tokens", payload).header("cookie", &cookie);
    tokens::check_lifecycle(&c, &endpoint, &post, &mint, origin, &cookie, &pool).await;

    // 7. Admin management: list, 3-tier role update (`maintainer`), and remove cascades to PATs.
    let pat2 = expect(
        mint(json!({"label": "second", "roles": ["member"]})).header("origin", origin),
        201,
    )
    .await;
    let pat2_secret = pat2["token"].as_str().unwrap().to_string();

    let manage = |v: Value| post("/api/admin/github", v).bearer_auth(&admin);
    let view = expect(manage(json!({})), 200).await;
    assert!(view["deadline"].is_null());
    assert_eq!(view["requests"], json!([]));
    assert_eq!(view["audit"], json!([]));
    assert_eq!(view["legacy"], json!([]));
    assert_eq!(view["members"].as_array().unwrap().len(), 2);

    expect(
        manage(json!({"action": "roles", "github_id": 1, "roles": ["maintainer"]})),
        200,
    )
    .await;
    let promoted = expect(
        post("/auth/github/account", json!({})).bearer_auth(&web),
        200,
    )
    .await;
    assert_eq!(promoted["tier"], "maintainer");
    assert_eq!(promoted["roles"], json!(["planner"]));
    // Promotion preserves least-privilege scoped `prover` PAT.
    expect(
        post(
            "/mcp",
            json!({"jsonrpc": "2.0", "id": 10, "method": "tools/list", "params": {}}),
        )
        .bearer_auth(&pat2_secret),
        200,
    )
    .await;

    // #1050 P0-1: Promote to admin, mint an admin PAT, then downgrade back to member.
    // The admin PAT must be immediately revoked and unable to re-escalate.
    expect(
        manage(json!({"action": "roles", "github_id": 1, "roles": ["admin"]})),
        200,
    )
    .await;
    let admin_pat = expect_no_store(
        mint(json!({"label": "temp-admin", "roles": ["admin"]})).header("origin", origin),
        201,
    )
    .await;
    let admin_pat_secret = admin_pat["token"].as_str().unwrap().to_string();
    expect(
        post("/api/admin/github", json!({})).bearer_auth(&admin_pat_secret),
        200,
    )
    .await;
    expect(
        manage(json!({"action": "roles", "github_id": 1, "roles": ["member"]})),
        200,
    )
    .await;
    expect(
        post("/api/admin/github", json!({})).bearer_auth(&admin_pat_secret),
        401,
    )
    .await;
    expect(
        post(
            "/api/admin/github",
            json!({"action": "roles", "github_id": 1, "roles": ["admin"]}),
        )
        .bearer_auth(&admin_pat_secret),
        401,
    )
    .await;
    // Scoped `prover` PAT remains authorized for MCP after downgrade from admin -> member.
    expect(
        post(
            "/mcp",
            json!({"jsonrpc": "2.0", "id": 11, "method": "tools/list", "params": {}}),
        )
        .bearer_auth(&pat2_secret),
        200,
    )
    .await;
    // Read-time defense-in-depth: out-of-band DB downgrade to verifier-only must
    // immediately reject the `prover` PAT without needing a manage_github call.
    sqlx::query("UPDATE github_members SET roles = '[\"draft_verifier\"]' WHERE github_id = 1")
        .execute(pool.pool())
        .await
        .unwrap();
    expect(
        post(
            "/mcp",
            json!({"jsonrpc": "2.0", "id": 12, "method": "tools/list", "params": {}}),
        )
        .bearer_auth(&pat2_secret),
        401,
    )
    .await;
    sqlx::query("UPDATE github_members SET roles = '[\"prover\"]' WHERE github_id = 1")
        .execute(pool.pool())
        .await
        .unwrap();

    // #1050 P1-3: A new GitHub login matching a private v4 project's owner_id or
    // members entry must not hijack that member_id; it must fall back to `gh-{id}`.
    sqlx::query(
        "INSERT INTO pm_projects(project_id, title, owner_id, members, visibility)
         VALUES('priv-acl', 'Private ACL', 'legacy-owner', ARRAY['legacy-member'], 'private')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let mut tx = pool.begin_read_write().await.unwrap();
    sqlx::query("DELETE FROM github_members WHERE github_id IN (901, 902)")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let repos = pm_data::PgRepositories::new(pool.clone());
    use pm_data::AccountAdminRepository;
    repos
        .create_github_session(
            &sha256_bearer("pm_web_owner_collide_test_session_000000000000001"),
            901,
            "legacy-owner",
            &[],
            true,
            pm_router::now_seconds(),
            pm_router::now_seconds() + 600.0,
        )
        .await
        .unwrap();
    repos
        .create_github_session(
            &sha256_bearer("pm_web_member_collide_test_session_00000000000002"),
            902,
            "legacy-member",
            &[],
            true,
            pm_router::now_seconds(),
            pm_router::now_seconds() + 600.0,
        )
        .await
        .unwrap();
    let owner_assigned: String =
        sqlx::query_scalar("SELECT member_id FROM github_members WHERE github_id = 901")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    let member_assigned: String =
        sqlx::query_scalar("SELECT member_id FROM github_members WHERE github_id = 902")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(owner_assigned, "gh-901");
    assert_eq!(member_assigned, "gh-902");

    expect(manage(json!({"action": "remove", "github_id": 1})), 200).await;
    assert_eq!(
        expect(
            c.get(endpoint("/auth/github/session"))
                .header("cookie", &cookie),
            200,
        )
        .await,
        json!({"login": null, "bound": false})
    );
    let removed_boot = expect(
        c.get(endpoint("/api/web/bootstrap"))
            .header("cookie", &cookie),
        200,
    )
    .await;
    assert_eq!(removed_boot["github_username"], Value::Null);
    assert_eq!(removed_boot["github_bound"], false);
    expect(
        post(
            "/mcp",
            json!({"jsonrpc": "2.0", "id": 4, "method": "tools/list", "params": {}}),
        )
        .bearer_auth(&pat2_secret),
        401,
    )
    .await;
    pool.close().await;
}
