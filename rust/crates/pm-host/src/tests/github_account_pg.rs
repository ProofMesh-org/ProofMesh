use super::{build_host_router_with_github, create_test_schema, lookup, spawn, HostConfig};
use async_trait::async_trait;
use pm_data::{PgPoolConfig, PgPoolHandle};
use pm_service::account::base64url_no_pad;
use pm_service::account::web::device::{DeviceGrant, Exchange};
use pm_service::account::web::{GitHubApiError, GitHubProfile, GitHubWebApi};
use pm_service::auth::sha256_bearer;
use reqwest::{Client, RequestBuilder, Url};
use serde_json::{json, Value};
use std::sync::Arc;

struct TestGitHubApi {
    id: i64,
    login: String,
}

#[async_trait]
impl GitHubWebApi for TestGitHubApi {
    async fn device_code(&self) -> Result<DeviceGrant, GitHubApiError> {
        Ok(DeviceGrant {
            device_code: "private-upstream".into(),
            user_code: "ABCD-1234".into(),
            expires_in: 600,
            interval: 1,
        })
    }
    async fn exchange_device(&self, code: &str) -> Result<Exchange, GitHubApiError> {
        assert_eq!(code, "private-upstream");
        Ok(Exchange::Approved(GitHubProfile {
            id: self.id,
            login: self.login.clone(),
        }))
    }

    async fn identify(
        &self,
        _: &str,
        _: &str,
        code: &str,
        verifier: &str,
    ) -> Result<GitHubProfile, GitHubApiError> {
        let digest_hex = sha256_bearer(verifier);
        let digest_bytes: Vec<u8> = (0..digest_hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&digest_hex[i..i + 2], 16).unwrap())
            .collect();
        let expected = base64url_no_pad(&digest_bytes);
        if code != expected {
            return Err(GitHubApiError::Unavailable);
        }
        Ok(GitHubProfile {
            id: self.id,
            login: self.login.clone(),
        })
    }
}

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

fn extract_cookie(headers: &reqwest::header::HeaderMap, name: &str) -> String {
    let prefix = format!("{name}=");
    for val in headers.get_all("set-cookie") {
        let text = val.to_str().unwrap();
        if let Some(rest) = text.strip_prefix(&prefix) {
            return rest.split(';').next().unwrap().to_string();
        }
    }
    panic!("missing set-cookie {name} in {headers:?}");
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

    // 1. Anonymous public read works; anonymous write & retired endpoints are rejected.
    expect(c.get(endpoint("/api/v4/projects")), 200).await;
    expect(post("/api/v4/projects", json!({"title": "anon"})), 401).await;
    for retired in [
        "/api/github/join",
        "/api/invites/redeem",
        "/api/admin/invites",
        "/api/admin/github/promote-verifier",
        "/auth/github/device/activate",
    ] {
        expect(post(retired, json!({})), 404).await;
    }

    // 2. Runtime & anonymous web bootstrap metadata.
    let runtime_json = expect(c.get(endpoint("/api/runtime")), 200).await;
    assert_eq!(runtime_json["commit"], build_commit);
    assert_eq!(runtime_json["deployed_at"], deployed_at);
    assert_eq!(runtime_json["endpoints"]["me_tokens"], "/api/me/tokens");
    assert!(runtime_json["endpoints"]
        .get("auth_github_device_activate")
        .is_none());

    let anon_boot_res = c.get(endpoint("/api/web/bootstrap")).send().await.unwrap();
    assert_eq!(anon_boot_res.status(), 200);
    assert_eq!(
        anon_boot_res
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let anon_boot: Value = serde_json::from_str(&anon_boot_res.text().await.unwrap()).unwrap();
    assert_eq!(anon_boot["github_enabled"], true);
    assert_eq!(anon_boot["github_username"], Value::Null);
    assert_eq!(anon_boot["github_bound"], false);
    assert_eq!(anon_boot["project_api"], "v4");

    // 3. First GitHub Web OAuth login atomically provisions minimal `member` row.
    let mut start_url = endpoint("/auth/github/start");
    start_url.set_query(Some("next=/projects"));
    let start_res = c.get(start_url).send().await.unwrap();
    assert_eq!(start_res.status(), 302);
    let state_cookie = extract_cookie(start_res.headers(), "__Host-proofmesh_state");
    let location = Url::parse(
        start_res
            .headers()
            .get("location")
            .unwrap()
            .to_str()
            .unwrap(),
    )
    .unwrap();
    let state = location
        .query_pairs()
        .find_map(|(k, v)| (k == "state").then(|| v.into_owned()))
        .unwrap();
    let challenge = location
        .query_pairs()
        .find_map(|(k, v)| (k == "code_challenge").then(|| v.into_owned()))
        .unwrap();
    assert_eq!(state, state_cookie);

    let mut cb_url = endpoint("/auth/github/callback");
    cb_url.set_query(Some(&format!("state={state}&code={challenge}")));
    let cb_res = c
        .get(cb_url)
        .header("cookie", format!("__Host-proofmesh_state={state_cookie}"))
        .send()
        .await
        .unwrap();
    assert_eq!(cb_res.status(), 302);
    assert_eq!(
        cb_res.headers().get("location").unwrap().to_str().unwrap(),
        "/projects"
    );
    let web = extract_cookie(cb_res.headers(), "__Host-proofmesh_session");
    assert!(web.starts_with("pm_web_"));
    let cookie = format!("__Host-proofmesh_session={web}");

    // Session, bootstrap, and account snapshot all reflect immediate binding.
    assert_eq!(
        expect(
            c.get(endpoint("/auth/github/session"))
                .header("cookie", &cookie),
            200,
        )
        .await,
        json!({"login": "octo", "bound": true})
    );
    // GET /auth/github/account negotiates Accept (JSON -> 200, HTML -> 406, both Vary: Accept).
    let acct_json_res = c
        .get(endpoint("/auth/github/account"))
        .header("cookie", &cookie)
        .header("accept", "application/json")
        .send()
        .await
        .unwrap();
    assert_eq!(acct_json_res.status(), 200);
    assert_eq!(
        acct_json_res
            .headers()
            .get("vary")
            .and_then(|v| v.to_str().ok()),
        Some("Accept")
    );
    let acct_json: Value = serde_json::from_str(&acct_json_res.text().await.unwrap()).unwrap();
    assert_eq!(acct_json, json!({"login": "octo", "bound": true}));

    let acct_html_res = c
        .get(endpoint("/auth/github/account"))
        .header("cookie", &cookie)
        .header("accept", "text/html,application/xhtml+xml")
        .send()
        .await
        .unwrap();
    assert_eq!(acct_html_res.status(), 406);
    assert_eq!(
        acct_html_res
            .headers()
            .get("vary")
            .and_then(|v| v.to_str().ok()),
        Some("Accept")
    );
    let acct_html: Value = serde_json::from_str(&acct_html_res.text().await.unwrap()).unwrap();
    assert_eq!(acct_html["error"], "not_acceptable");

    // Bare GET /auth/github/start (no ?next=) redirects callback to /auth/github/account#welcome.
    let bare_start_res = c.get(endpoint("/auth/github/start")).send().await.unwrap();
    assert_eq!(bare_start_res.status(), 302);
    let bare_cookie = extract_cookie(bare_start_res.headers(), "__Host-proofmesh_state");
    let bare_loc = Url::parse(
        bare_start_res
            .headers()
            .get("location")
            .unwrap()
            .to_str()
            .unwrap(),
    )
    .unwrap();
    let bare_state = bare_loc
        .query_pairs()
        .find_map(|(k, v)| (k == "state").then(|| v.into_owned()))
        .unwrap();
    let bare_challenge = bare_loc
        .query_pairs()
        .find_map(|(k, v)| (k == "code_challenge").then(|| v.into_owned()))
        .unwrap();
    let mut bare_cb_url = endpoint("/auth/github/callback");
    bare_cb_url.set_query(Some(&format!("state={bare_state}&code={bare_challenge}")));
    let bare_cb_res = c
        .get(bare_cb_url)
        .header("cookie", format!("__Host-proofmesh_state={bare_cookie}"))
        .send()
        .await
        .unwrap();
    assert_eq!(bare_cb_res.status(), 302);
    assert_eq!(
        bare_cb_res
            .headers()
            .get("location")
            .unwrap()
            .to_str()
            .unwrap(),
        "/auth/github/account#welcome"
    );
    let bound_boot = expect(
        c.get(endpoint("/api/web/bootstrap"))
            .header("cookie", &cookie),
        200,
    )
    .await;
    assert_eq!(bound_boot["github_username"], "octo");
    assert_eq!(bound_boot["github_bound"], true);

    let account = expect(
        post("/auth/github/account", json!({}))
            .header("cookie", &cookie)
            .header("origin", origin),
        200,
    )
    .await;
    assert_eq!(account["member_id"], "octo");
    assert_eq!(account["tier"], "member");
    assert_eq!(account["roles"], json!(["draft_verifier", "prover"]));
    assert_eq!(account["pending"], Value::Null);
    assert_eq!(account["devices"], json!([]));
    assert_eq!(account["work"], pm_domain::empty_github_work());

    // 4. PAT lifecycle (/api/me/tokens): CSRF, anti-escalation, mint, list, use, revoke.
    let mint = |payload: Value| post("/api/me/tokens", payload).header("cookie", &cookie);
    expect(mint(json!({"label": "no-origin"})), 403).await;
    expect(
        mint(json!({"label": "evil-origin"})).header("origin", "https://evil.test"),
        403,
    )
    .await;
    expect(
        mint(json!({"label": "dup-origin"}))
            .header("origin", origin)
            .header("origin", origin),
        403,
    )
    .await;
    expect(
        mint(json!({"label": "escalate", "roles": ["admin"]})).header("origin", origin),
        403,
    )
    .await;

    let created = expect_no_store(
        mint(json!({"label": "cli", "roles": ["member"], "expires_hours": 24.0}))
            .header("origin", origin),
        201,
    )
    .await;
    let pat_id = created["token_id"].as_str().unwrap().to_string();
    let pat_secret = created["token"].as_str().unwrap().to_string();
    assert!(pat_secret.starts_with("pmt_"));
    assert_eq!(created["label"], "cli");
    assert_eq!(created["role"], "prover");
    assert_eq!(created["roles"], json!(["prover"]));
    assert_eq!(created["active"], true);

    // A PAT cannot mint another PAT (prevents leaked-token persistence amplification).
    expect(
        post("/api/me/tokens", json!({"label": "sub-pat"}))
            .bearer_auth(&pat_secret)
            .header("origin", origin),
        403,
    )
    .await;

    let listed = expect_no_store(
        c.get(endpoint("/api/me/tokens")).header("cookie", &cookie),
        200,
    )
    .await;
    let listed_arr = listed.as_array().unwrap();
    assert_eq!(listed_arr.len(), 1);
    assert_eq!(listed_arr[0]["token_id"], pat_id);
    assert!(listed_arr[0].get("token").is_none());

    // 5. PAT authenticates MCP, Projects read, and Prover Agents; admin routes stay 403.
    let mcp_init = expect(
        post(
            "/mcp",
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {"protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}}
            }),
        )
        .bearer_auth(&pat_secret),
        200,
    )
    .await;
    assert_eq!(mcp_init["jsonrpc"], "2.0");
    assert!(mcp_init["result"]["serverInfo"].is_object());

    let mcp_tools = expect(
        post(
            "/mcp",
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}),
        )
        .bearer_auth(&pat_secret),
        200,
    )
    .await;
    assert!(mcp_tools["result"]["tools"].is_array());

    expect(
        c.get(endpoint("/api/v4/projects")).bearer_auth(&pat_secret),
        200,
    )
    .await;
    expect(
        c.get(endpoint("/api/me/agents")).bearer_auth(&pat_secret),
        200,
    )
    .await;
    expect(
        post("/api/me/agents/attach", json!({"slot": 1})).bearer_auth(&pat_secret),
        201,
    )
    .await;
    expect(
        post("/api/admin/github", json!({})).bearer_auth(&pat_secret),
        403,
    )
    .await;

    // 6. Revoking PAT immediately invalidates MCP, agents, and attached prover sessions.
    let revoked = expect_no_store(
        post(&format!("/api/me/tokens/{pat_id}/revoke"), json!({}))
            .header("cookie", &cookie)
            .header("origin", origin),
        200,
    )
    .await;
    assert_eq!(revoked["active"], false);
    expect(
        post(
            "/mcp",
            json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list", "params": {}}),
        )
        .bearer_auth(&pat_secret),
        401,
    )
    .await;
    expect(
        c.get(endpoint("/api/me/agents")).bearer_auth(&pat_secret),
        401,
    )
    .await;
    let attached: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM prover_instances \
         WHERE member_id = 'octo' AND (session_hash IS NOT NULL OR issuer_hash IS NOT NULL)",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(attached, 0);

    // Exactly one GitHub grant for a multi-role installation.
    let start = |roles: Value| post("/auth/github/device/start", json!({"roles":roles}));
    expect(start(json!(["admin"])), 400).await;
    expect(
        start(json!(["prover"])).header("origin", "https://evil.test"),
        403,
    )
    .await;
    let flow = expect(start(json!(["planner", "prover", "draft_verifier"])), 200).await;
    assert_ne!(flow["device_code"], "private-upstream");
    let poll = || {
        post(
            "/auth/github/device/poll",
            json!({"device_code":flow["device_code"]}),
        )
    };
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let response = poll().send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let result: Value = serde_json::from_str(&response.text().await.unwrap()).unwrap();
    assert_eq!(result["status"], "approved");
    assert!(result.get("setup_token").is_none());
    assert_eq!(result["issued"].as_object().unwrap().len(), 2);
    assert!(result["issued"].get("planner").is_none());
    for role in ["prover", "draft_verifier"] {
        let device = &result["issued"][role];
        assert_eq!(device["member_id"], "octo");
        assert_eq!(device["role"], role);
        assert!(device["token"].as_str().unwrap().starts_with("pmt_"));
    }
    expect(poll(), 400).await;
    let token = result["issued"]["prover"]["token"].as_str().unwrap();
    expect(
        post(
            "/mcp",
            json!({"jsonrpc":"2.0","id":5,"method":"tools/list","params":{}}),
        )
        .bearer_auth(token),
        200,
    )
    .await;
    expect(
        mint(json!({"label":"nested"}))
            .bearer_auth(token)
            .header("origin", origin),
        403,
    )
    .await;
    let id = result["issued"]["prover"]["token_id"].as_str().unwrap();
    expect(
        post(&format!("/api/me/tokens/{id}/revoke"), json!({})).bearer_auth(token),
        200,
    )
    .await;
    expect(
        post(
            "/mcp",
            json!({"jsonrpc":"2.0","id":6,"method":"tools/list","params":{}}),
        )
        .bearer_auth(token),
        401,
    )
    .await;
    // Draft-verifier-only PAT must be able to self-revoke (reinstall / --reauthorize).
    let verifier_token = result["issued"]["draft_verifier"]["token"]
        .as_str()
        .unwrap();
    let verifier_id = result["issued"]["draft_verifier"]["token_id"]
        .as_str()
        .unwrap();
    expect(
        post(&format!("/api/me/tokens/{verifier_id}/revoke"), json!({}))
            .bearer_auth(verifier_token),
        200,
    )
    .await;
    expect(
        c.get(endpoint("/api/health")).bearer_auth(verifier_token),
        401,
    )
    .await;
    for name in ["install.sh", "install.ps1"] {
        let res = c.get(endpoint(&format!("/{name}"))).send().await.unwrap();
        assert_eq!(res.status(), 307);
        assert_eq!(res.headers()["location"], format!("/client/v3/{name}"));
    }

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
