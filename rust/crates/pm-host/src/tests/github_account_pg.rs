use super::{
    build_host_router, spawn,
    worker_http::{migrated_pool, with_schema},
    HostConfig,
};
use pm_data::PgPoolConfig;
use pm_service::auth::sha256_bearer;
use reqwest::{Client, RequestBuilder, Url};
use serde_json::{json, Value};

async fn expect(r: RequestBuilder, status: u16) -> Value {
    let r = r.send().await.unwrap();
    let actual = r.status();
    let text = r.text().await.unwrap();
    assert_eq!(actual, status, "{text}");
    serde_json::from_str(&text).unwrap()
}

#[tokio::test]
async fn github_account_pg16() {
    with_schema(check).await
}

async fn check(mut config: HostConfig, fixture: PgPoolConfig) {
    use pm_router::RouteGroup::*;
    let pool = migrated_pool(fixture).await;
    config.github_login = true;
    config
        .routes
        .extend([Runtime, GitHubDevice, ProverAgents, AdminControl]);
    let origin = "https://host.test";
    let build_commit = "ae3e4bf61234567890abcdef1234567890abcdef";
    let deployed_at = "2026-12-20T08:27:35Z";
    config.github_origin = Some(origin.into());
    config.github_client_id = Some("fixture".into());
    config.github_client_secret = Some("fixture".into());
    config.client_artifacts_hosted = true;
    config.build_commit = Some(build_commit.into());
    config.deployed_at = Some(deployed_at.into());
    let url = spawn(build_host_router(&config).await.unwrap()).await;
    let web = format!("pm_web_{}", "w".repeat(43));
    let admin = format!("pm_web_{}", "a".repeat(43));
    let cookie = format!("__Host-proofmesh_session={web}");
    for (uid, t) in [
        (1_i64, web.as_str()),
        (2, &admin),
        (1, "pm_setup_one"),
        (1, "pm_setup_two"),
        (3, "pm_setup_legacy"),
    ] {
        sqlx::query("INSERT INTO github_sessions VALUES($1,$2,'octo',$3)")
            .bind(sha256_bearer(t))
            .bind(uid)
            .bind(pm_router::now_seconds() + 600.)
            .execute(pool.pool())
            .await
            .unwrap();
    }
    sqlx::query(
        r#"INSERT INTO github_members(github_id,login,member_id,roles,joined_at)
        VALUES(2,'admin','Admin','["admin"]',1)"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO invite_codes(invite_id,code_hash,code_hint,role,roles,created_at)
        VALUES('i',$1,'hint','prover','["prover"]',1)"#,
    )
    .bind(sha256_bearer("fixture-code"))
    .execute(pool.pool())
    .await
    .unwrap();
    // Keep synthetic session headers on the loopback listener, including in CI
    // environments with a proxy configured. Only the path varies per request.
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
    const PROFILE_PATH: &str = "/auth/github/account";
    let get = || c.get(endpoint(PROFILE_PATH)).header("cookie", &cookie);
    assert_eq!(
        expect(get(), 200).await,
        json!({"login":"octo","bound":false})
    );

    // `/api/runtime` exposes verifiable commit, deployed_at, and enabled capabilities.
    let runtime_json = expect(c.get(endpoint("/api/runtime")), 200).await;
    assert_eq!(runtime_json["commit"], build_commit);
    assert_eq!(runtime_json["deployed_at"], deployed_at);
    assert_eq!(
        runtime_json["endpoints"]["web_bootstrap"],
        "/api/web/bootstrap"
    );
    let runtime_caps = runtime_json["capabilities"].as_array().unwrap();
    assert!(runtime_caps.contains(&json!("runtime")));
    assert!(runtime_caps.contains(&json!("admin-control")));

    // `/api/web/bootstrap`: anonymous, unbound cookie (even with stale Bearer), no-store.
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
    assert_eq!(anon_boot["installer_origin"], origin);
    assert_eq!(anon_boot["project_api"], "legacy");
    assert_eq!(anon_boot["commit"], build_commit);
    assert_eq!(anon_boot["deployed_at"], deployed_at);
    assert_eq!(anon_boot["capabilities"], runtime_json["capabilities"]);

    let unbound_boot = expect(
        c.get(endpoint("/api/web/bootstrap"))
            .header("authorization", "Bearer stale-member-token")
            .header("cookie", &cookie),
        200,
    )
    .await;
    assert_eq!(unbound_boot["github_username"], "octo");
    assert_eq!(unbound_boot["github_bound"], false);
    let join = || {
        post(
            PROFILE_PATH,
            json!({"code":"fixture-code","member_id":"Ada","roles":null}),
        )
        .header("cookie", &cookie)
    };
    expect(join(), 403).await;
    expect(join().header("origin", "https://evil.test"), 403).await;
    expect(
        join().header("origin", origin).header("origin", origin),
        403,
    )
    .await;
    expect(join().header("origin", origin).bearer_auth("invalid"), 403).await;
    expect(
        post(
            PROFILE_PATH,
            json!({"code":"fixture-code","member_id":"Ada","roles":["admin"]}),
        )
        .bearer_auth(&web),
        403,
    )
    .await;
    // The denied grant rolled back the single-use invite increment.
    let bound = expect(join().header("origin", origin), 200).await;
    assert_eq!(bound["member_id"], "Ada");
    assert_eq!(bound["work"], pm_domain::empty_github_work());
    assert_eq!(
        expect(get(), 200).await,
        json!({"login":"octo","bound":true})
    );
    let bound_boot = expect(
        c.get(endpoint("/api/web/bootstrap"))
            .header("cookie", &cookie),
        200,
    )
    .await;
    assert_eq!(bound_boot["github_username"], "octo");
    assert_eq!(bound_boot["github_bound"], true);
    let snapshot = || post(PROFILE_PATH, json!({})).bearer_auth(&web);
    assert_eq!(expect(snapshot(), 200).await, bound);
    for invalid in [
        json!([]),
        json!({"revoke_device":true}),
        json!({"revoke_device":1,"extra":1}),
    ] {
        expect(post(PROFILE_PATH, invalid).bearer_auth(&web), 400).await;
    }
    let activate = |token: &str| {
        post(
            "/auth/github/device/activate",
            json!({"role":"prover","name":"desk"}),
        )
        .bearer_auth(token)
    };
    let agents = |token: &str| c.get(endpoint("/api/me/agents")).bearer_auth(token);
    let first = expect(activate("pm_setup_one"), 201).await;
    let old = first["token"].as_str().unwrap();
    expect(agents(old), 200).await;
    expect(activate("pm_setup_one"), 403).await;
    let devices = expect(snapshot(), 200).await["devices"].clone();
    assert_eq!(devices.as_array().unwrap().len(), 1);
    assert!(devices[0].get("token").is_none());
    let attach = |t: &str| post("/api/me/agents/attach", json!({"slot":1})).bearer_auth(t);
    expect(attach(old), 201).await;
    let second = expect(activate("pm_setup_two"), 201).await;
    let new = second["token"].as_str().unwrap();
    assert_ne!(new, old);
    expect(agents(old), 401).await;
    expect(agents(new), 200).await;
    let attached = || {
        sqlx::query_scalar::<_,i64>("SELECT count(*) FROM prover_instances WHERE member_id='Ada' AND (session_hash IS NOT NULL OR issuer_hash IS NOT NULL)").fetch_one(pool.pool())
    };
    assert_eq!(attached().await.unwrap(), 0);
    expect(attach(new), 201).await;
    assert_eq!(attached().await.unwrap(), 1);
    assert_eq!(expect(snapshot(), 200).await["devices"], devices);
    let revoke = || post(PROFILE_PATH, json!({"revoke_device":devices[0]["id"]}));
    expect(revoke().bearer_auth(&admin), 404).await;
    expect(
        revoke()
            .header("cookie", &cookie)
            .header("origin", "https://evil.test"),
        403,
    )
    .await;
    expect(agents(new), 200).await;
    assert_eq!(
        expect(
            revoke().header("cookie", &cookie).header("origin", origin),
            200
        )
        .await,
        bound
    );
    expect(agents(new), 401).await;
    assert_eq!(attached().await.unwrap(), 0);
    expect(revoke().bearer_auth(&web), 404).await;
    let manage = |v| post("/api/admin/github", v).bearer_auth(&admin);
    expect(post("/api/admin/github", json!({})).bearer_auth(&web), 403).await;
    let legacy =
        || post(PROFILE_PATH, json!({"token":"worker-fixture"})).bearer_auth("pm_setup_legacy");
    assert_eq!(expect(legacy(), 200).await["pending"], "Alice");
    let view = expect(manage(json!({})), 200).await;
    assert!(view["requests"][0].get("credential_hash").is_none());
    let approve = || {
        manage(
            json!({"action":"approve","github_id":3,"request_id":view["requests"][0]["request_id"]}),
        )
    };
    assert_eq!(expect(approve(), 200).await["requests"], json!([]));
    expect(approve(), 404).await;
    expect(
        manage(json!({"action":"roles","github_id":3,"roles":["prover"]})),
        200,
    )
    .await;
    expect(agents("worker-fixture"), 401).await;
    expect(
        manage(json!({"action":"roles","github_id":1,"roles":["planner"]})),
        200,
    )
    .await;
    expect(manage(json!({"action":"remove","github_id":1})), 200).await;
    assert_eq!(
        expect(get(), 200).await,
        json!({"login":null,"bound":false})
    );
    let removed_boot = expect(
        c.get(endpoint("/api/web/bootstrap"))
            .header("cookie", &cookie),
        200,
    )
    .await;
    assert_eq!(removed_boot["github_username"], Value::Null);
    assert_eq!(removed_boot["github_bound"], false);
    expect(manage(json!({"action":"start_migration"})), 200).await;
}
