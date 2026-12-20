use super::{
    build_host_router, spawn,
    worker_http::{migrated_pool, with_schema},
    HostConfig,
};
use pm_data::PgPoolConfig;
use reqwest::{Client, Response, Url};
use serde_json::{json, Value};

const CALLBACK: &str = "https://claude.ai/api/mcp/auth_callback";
const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";

async fn body(r: Response, status: u16) -> Value {
    let actual = r.status();
    let text = r.text().await.unwrap();
    assert_eq!(actual, status, "{text}");
    serde_json::from_str(&text).unwrap()
}

struct Github;
#[async_trait::async_trait]
impl pm_service::account::web::GitHubWebApi for Github {
    async fn identify(
        &self,
        secret: &str,
        callback: &str,
        code: &str,
        verifier: &str,
    ) -> Result<pm_service::GitHubProfile, pm_service::GitHubApiError> {
        assert_eq!(secret, "fixture");
        assert_eq!(callback, "https://host.test/auth/github/callback");
        assert_eq!(code, "approved");
        assert_eq!(verifier.len(), 64);
        Ok(pm_service::GitHubProfile {
            id: 1,
            login: "ada".into(),
        })
    }
}

async fn login_web(c: &Client, url: &str, start: &str, get: &str) -> String {
    let r = c.get(format!("{url}{start}")).send().await.unwrap();
    assert_eq!(r.status(), 302);
    let github = Url::parse(r.headers()["location"].to_str().unwrap()).unwrap();
    assert_eq!(github.origin().ascii_serialization(), "https://github.com");
    let query = github
        .query_pairs()
        .into_owned()
        .collect::<std::collections::HashMap<_, _>>();
    assert_eq!(query["code_challenge_method"], "S256");
    let state = &query["state"];
    let cookie = format!("__Host-proofmesh_state={state}");
    assert!(r.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .starts_with(&cookie));
    let callback = format!("{url}/auth/github/callback?code=approved&state={state}&next=/ignored");
    assert_eq!(c.get(&callback).send().await.unwrap().status(), 403);
    let finish = || c.get(&callback).header("cookie", &cookie).send();
    let r = finish().await.unwrap();
    assert_eq!(r.status(), 302);
    assert_eq!(r.headers()["location"], get.strip_prefix(url).unwrap());
    assert_eq!(finish().await.unwrap().status(), 403);
    let set = r.headers()["set-cookie"].to_str().unwrap();
    assert!(set.ends_with("; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=28800"));
    let session = set.split(';').next().unwrap();
    assert_eq!(
        session
            .strip_prefix("__Host-proofmesh_session=pm_web_")
            .unwrap()
            .len(),
        43
    );
    session.into()
}

async fn grant(c: &Client, url: &str, cookie: Option<&str>) -> (String, String, String) {
    let r = c
        .post(format!("{url}/oauth/register"))
        .header("content-type", "application/json")
        .body(json!({"redirect_uris":[CALLBACK]}).to_string())
        .send()
        .await
        .unwrap();
    let id = body(r, 201).await["client_id"].as_str().unwrap().to_owned();
    let auth = format!("{url}/oauth/authorize");
    let params = format!(
        "client_id={id}&redirect_uri={CALLBACK}&code_challenge={CHALLENGE}\
        &code_challenge_method=S256&state=a%26b&scope=mcp"
    );
    let get = format!("{auth}?response_type=code&{params}");
    let login = c.get(&get).send().await.unwrap();
    assert_eq!(login.status(), 302);
    assert!(login.headers()["location"]
        .to_str()
        .unwrap()
        .contains("%26redirect_uri"));
    let cookie = match cookie {
        Some(t) => t.to_string(),
        None => login_web(c, url, login.headers()["location"].to_str().unwrap(), &get).await,
    };
    let r = c.get(get).header("cookie", &cookie).send().await.unwrap();
    assert_eq!(r.status(), 200);
    let html = r.text().await.unwrap();
    assert!(html.contains("value=\"prover\"") && html.contains("value=\"trusted_verifier\""));
    let csrf = html
        .split("name=csrf value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    let consent = |role: &str, tag: &str| {
        c.post(&auth)
            .header("cookie", &cookie)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(format!("{params}&role={role}&csrf={tag}"))
            .send()
    };
    assert_eq!(
        body(consent("prover", "bad").await.unwrap(), 403).await["error"],
        "invalid_csrf"
    );
    assert_eq!(
        body(consent("planner", csrf).await.unwrap(), 403).await["error"],
        "invalid_role"
    );
    let r = consent("prover", csrf).await.unwrap();
    assert_eq!(r.status(), 302);
    let loc = Url::parse(r.headers()["location"].to_str().unwrap()).unwrap();
    let mut pairs = loc
        .query_pairs()
        .into_owned()
        .collect::<std::collections::HashMap<_, _>>();
    assert_eq!(pairs["state"], "a&b");
    (id, pairs.remove("code").unwrap(), cookie)
}

async fn post(c: &Client, url: &str, path: &str, params: String) -> Response {
    c.post(format!("{url}/oauth/{path}"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(params)
        .send()
        .await
        .unwrap()
}
async fn tools(c: &Client, url: &str, pair: &Value, status: u16) -> Value {
    let r = c
        .post(format!("{url}/mcp"))
        .header("content-type", "application/json")
        .bearer_auth(pair["access_token"].as_str().unwrap())
        .body(json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}).to_string())
        .send()
        .await
        .unwrap();
    body(r, status).await
}
#[tokio::test]
async fn oauth_restart_concurrency_and_member_roles() {
    with_schema(check).await
}
async fn check(mut config: HostConfig, fixture: PgPoolConfig) {
    let pool = migrated_pool(fixture).await;
    config.github_login = true;
    config.routes.insert(pm_router::RouteGroup::Mcp);
    config.github_origin = Some("https://host.test".into());
    config.github_client_id = Some("app".into());
    config.github_client_secret = Some("fixture".into());
    sqlx::query(
        r#"INSERT INTO github_members(github_id,login,member_id,roles,joined_at)
        VALUES(1,'ada','Ada','["prover","trusted_verifier"]',1)"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let c = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let first = spawn(
        crate::wiring::build_with_github(
            &config,
            #[cfg(unix)]
            None,
            Some(std::sync::Arc::new(Github)),
        )
        .await
        .unwrap()
        .router,
    )
    .await;
    for next in [
        "//other.test",
        "/\\other.test",
        "https://other.test",
        "/%2fother.test",
    ] {
        let mut target = Url::parse(&format!("{first}/auth/github/start")).unwrap();
        target.query_pairs_mut().append_pair("next", next);
        assert_eq!(c.get(target).send().await.unwrap().status(), 400);
    }
    let r = c.post(format!("{first}/mcp")).send().await.unwrap();
    assert_eq!(r.status(), 401);
    assert!(r.headers()["www-authenticate"]
        .to_str()
        .unwrap()
        .starts_with("Bearer resource_metadata="));
    let (id, code, cookie) = grant(&c, &first, None).await;
    let token = cookie.split_once('=').unwrap().1;
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT session_hash FROM github_sessions")
            .fetch_one(pool.pool())
            .await
            .unwrap(),
        pm_service::auth::sha256_bearer(token)
    );
    let second = spawn(build_host_router(&config).await.unwrap()).await;
    let session = format!("{second}/auth/github/session");
    for req in [
        c.get(&session).header("cookie", &cookie),
        c.get(&session).bearer_auth(token),
    ] {
        assert_eq!(
            body(req.send().await.unwrap(), 200).await,
            json!({"login":"ada","bound":true})
        );
    }
    let exchange = |url: &str, id: &str, code: &str, v: &str| {
        let form = format!(
            "grant_type=authorization_code&client_id={id}&code={code}\
            &redirect_uri={CALLBACK}&code_verifier={v}"
        );
        c.post(format!("{url}/oauth/token"))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(form)
            .send()
    };
    body(
        exchange(&second, &id, &code, &"x".repeat(43))
            .await
            .unwrap(),
        400,
    )
    .await;
    let (a, b) = tokio::join!(
        exchange(&first, &id, &code, VERIFIER),
        exchange(&second, &id, &code, VERIFIER)
    );
    let winner = |a: Response, b: Response| {
        let (ok, bad) = if a.status() == 200 { (a, b) } else { (b, a) };
        assert_eq!(bad.status(), 400);
        ok
    };
    let pair = body(winner(a.unwrap(), b.unwrap()), 200).await;
    assert!(pair["access_token"].as_str().unwrap().starts_with("pmo_"));
    assert!(pair["refresh_token"].as_str().unwrap().starts_with("pmr_"));
    let catalog = tools(&c, &second, &pair, 200).await;
    let entries = catalog["result"]["tools"].as_array().unwrap();
    assert!(entries.iter().any(|t| t["name"] == "claim_node"));
    assert!(!entries.iter().any(|t| t["name"] == "manage_task"));
    assert!(!entries.iter().any(|t| t["name"] == "create_task"));
    sqlx::query(r#"UPDATE github_members SET roles='["trusted_verifier"]'"#)
        .execute(pool.pool())
        .await
        .unwrap();
    tools(&c, &second, &pair, 403).await;
    sqlx::query(r#"UPDATE github_members SET roles='["prover","trusted_verifier"]'"#)
        .execute(pool.pool())
        .await
        .unwrap();
    let refresh = |p: &Value| {
        format!(
            "grant_type=refresh_token&client_id={id}&refresh_token={}",
            p["refresh_token"].as_str().unwrap()
        )
    };
    let next = body(post(&c, &first, "token", refresh(&pair)).await, 200).await;
    let third = spawn(build_host_router(&config).await.unwrap()).await;
    tools(&c, &third, &next, 200).await;
    let (a, b) = tokio::join!(
        post(&c, &third, "token", refresh(&next)),
        post(&c, &second, "token", refresh(&next))
    );
    let last = body(winner(a, b), 200).await;
    for revoked in [&pair, &next, &last] {
        tools(&c, &third, revoked, 401).await;
    }
    body(post(&c, &third, "token", refresh(&last)).await, 400).await;
    let (other, code, _) = grant(&c, &third, Some(&cookie)).await;
    let active = body(
        exchange(&third, &other, &code, VERIFIER).await.unwrap(),
        200,
    )
    .await;
    let (another, code, _) = grant(&c, &first, Some(&cookie)).await;
    let separate = body(
        exchange(&second, &another, &code, VERIFIER).await.unwrap(),
        200,
    )
    .await;
    assert_eq!(
        post(
            &c,
            &first,
            "revoke",
            format!("token={}", separate["refresh_token"].as_str().unwrap())
        )
        .await
        .status(),
        200
    );
    tools(&c, &third, &separate, 401).await;
    tools(&c, &third, &active, 200).await;
    let path = format!("{third}/api/me/oauth-tokens");
    assert_eq!(
        c.get(&path)
            .bearer_auth(active["access_token"].as_str().unwrap())
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    let list = body(
        c.get(&path).header("cookie", &cookie).send().await.unwrap(),
        200,
    )
    .await;
    let row = list["tokens"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["client_id"] == other)
        .unwrap();
    assert_eq!(row["roles"], json!(["prover"]));
    assert_eq!(
        c.delete(format!("{path}/{}", row["id"].as_str().unwrap()))
            .header("cookie", &cookie)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    tools(&c, &first, &active, 401).await;

    let logout = || {
        c.post(format!("{third}/auth/github/logout"))
            .header("cookie", &cookie)
            .body("{}")
    };
    assert_eq!(logout().send().await.unwrap().status(), 403);
    assert_eq!(
        logout()
            .header("origin", "https://other.test")
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        body(
            c.get(&session).bearer_auth(token).send().await.unwrap(),
            200
        )
        .await["bound"],
        true
    );
    let r = logout()
        .header("origin", "https://host.test")
        .send()
        .await
        .unwrap();
    assert!(r.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .ends_with("Max-Age=0"));
    assert_eq!(body(r, 200).await, json!({"ok":true}));
    assert_eq!(
        body(c.get(session).bearer_auth(token).send().await.unwrap(), 200).await,
        json!({"login":null,"bound":false})
    );
}

#[tokio::test]
async fn oauth_default_draft_verifier_and_client_error_statuses() {
    with_schema(check_draft_verifier).await
}

async fn check_draft_verifier(mut config: HostConfig, fixture: PgPoolConfig) {
    let pool = migrated_pool(fixture).await;
    config.github_login = true;
    config.routes.insert(pm_router::RouteGroup::Mcp);
    config.github_origin = Some("https://host.test".into());
    config.github_client_id = Some("app".into());
    config.github_client_secret = Some("fixture".into());
    // Default open-registration member role set (C-P0-1 regression).
    sqlx::query(
        r#"INSERT INTO github_members(github_id,login,member_id,roles,joined_at)
        VALUES(1,'ada','Ada','["prover","draft_verifier"]',1)"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let c = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let url = spawn(
        crate::wiring::build_with_github(
            &config,
            #[cfg(unix)]
            None,
            Some(std::sync::Arc::new(Github)),
        )
        .await
        .unwrap()
        .router,
    )
    .await;
    let reg = c
        .post(format!("{url}/oauth/register"))
        .header("content-type", "application/json")
        .body(json!({"redirect_uris":[CALLBACK]}).to_string())
        .send()
        .await
        .unwrap();
    let id = body(reg, 201).await["client_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let auth = format!("{url}/oauth/authorize");
    let params = format!(
        "client_id={id}&redirect_uri={CALLBACK}&code_challenge={CHALLENGE}\
        &code_challenge_method=S256&state=ok&scope=mcp"
    );
    let get = format!("{auth}?response_type=code&{params}");
    let login = c.get(&get).send().await.unwrap();
    assert_eq!(login.status(), 302);
    let cookie = login_web(
        &c,
        &url,
        login.headers()["location"].to_str().unwrap(),
        &get,
    )
    .await;

    let r = c.get(&get).header("cookie", &cookie).send().await.unwrap();
    assert_eq!(r.status(), 200);
    let html = r.text().await.unwrap();
    assert!(html.contains(r#"value="prover""#));
    assert!(html.contains(r#"value="draft_verifier""#));
    assert!(!html.contains(r#"value="trusted_verifier""#));
    let csrf = html
        .split("name=csrf value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();

    // Escalation to trusted_verifier must stay blocked with 403.
    let bad = c
        .post(&auth)
        .header("cookie", &cookie)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(format!("{params}&role=trusted_verifier&csrf={csrf}"))
        .send()
        .await
        .unwrap();
    assert_eq!(body(bad, 403).await["error"], "invalid_role");

    // Default checked submission (prover + draft_verifier) must redirect (302), not 503.
    let ok = c
        .post(&auth)
        .header("cookie", &cookie)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(format!(
            "{params}&role=draft_verifier&role=prover&csrf={csrf}"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), 302);
    let loc = Url::parse(ok.headers()["location"].to_str().unwrap()).unwrap();
    let code = loc
        .query_pairs()
        .find_map(|(k, v)| (k == "code").then(|| v.into_owned()))
        .unwrap();
    let pair = body(
        post(
            &c,
            &url,
            "token",
            format!(
                "grant_type=authorization_code&client_id={id}&code={code}\
                &redirect_uri={CALLBACK}&code_verifier={VERIFIER}"
            ),
        )
        .await,
        200,
    )
    .await;
    tools(&c, &url, &pair, 200).await;
    let listed = body(
        c.get(format!("{url}/api/me/oauth-tokens"))
            .header("cookie", &cookie)
            .send()
            .await
            .unwrap(),
        200,
    )
    .await;
    assert_eq!(
        listed["tokens"][0]["roles"],
        json!(["draft_verifier", "prover"])
    );

    // scope=trusted_verifier offers no eligible role; scope=verifier maps to draft_verifier.
    let no_role = c
        .get(format!(
            "{auth}?response_type=code&client_id={id}&redirect_uri={CALLBACK}\
            &code_challenge={CHALLENGE}&code_challenge_method=S256&scope=trusted_verifier"
        ))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(body(no_role, 403).await["error"], "no_eligible_role");

    let v_params = format!(
        "client_id={id}&redirect_uri={CALLBACK}&code_challenge={CHALLENGE}\
        &code_challenge_method=S256&scope=verifier"
    );
    let v_html = c
        .get(format!("{auth}?response_type=code&{v_params}"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(v_html.contains(r#"value="draft_verifier""#));
    let v_csrf = v_html
        .split("name=csrf value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    let v_ok = c
        .post(&auth)
        .header("cookie", &cookie)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(format!("{v_params}&role=draft_verifier&csrf={v_csrf}"))
        .send()
        .await
        .unwrap();
    assert_eq!(v_ok.status(), 302);

    // Removing the registered client before POST must surface 400 (not 503).
    sqlx::query("DELETE FROM oauth_tokens WHERE client_id = $1")
        .bind(&id)
        .execute(pool.pool())
        .await
        .unwrap();
    sqlx::query("DELETE FROM oauth_authorization_codes WHERE client_id = $1")
        .bind(&id)
        .execute(pool.pool())
        .await
        .unwrap();
    sqlx::query("DELETE FROM oauth_clients WHERE client_id = $1")
        .bind(&id)
        .execute(pool.pool())
        .await
        .unwrap();
    let missing_client = c
        .post(&auth)
        .header("cookie", &cookie)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(format!("{params}&role=prover&csrf={csrf}"))
        .send()
        .await
        .unwrap();
    assert_eq!(body(missing_client, 400).await["error"], "invalid_request");
}

struct AutoBindGithub;
#[async_trait::async_trait]
impl pm_service::account::web::GitHubWebApi for AutoBindGithub {
    async fn identify(
        &self,
        secret: &str,
        callback: &str,
        code: &str,
        verifier: &str,
    ) -> Result<pm_service::GitHubProfile, pm_service::GitHubApiError> {
        assert_eq!(secret, "fixture");
        assert_eq!(callback, "https://host.test/auth/github/callback");
        assert_eq!(verifier.len(), 64);
        let (id, login) = match code {
            "fresh" => (201, "fresh-dev".to_string()),
            "overlong" => (202, "a".repeat(33)),
            "reserved" => (203, "alice".to_string()),
            "collide" => (204, "FRESH-DEV".to_string()),
            "pending" => (205, "legacy-one".to_string()),
            "removed" => (206, "ex-member".to_string()),
            "bound" => (207, "custom-gh".to_string()),
            "closed" => (208, "closed-dev".to_string()),
            _ => return Err(pm_service::GitHubApiError::Unavailable),
        };
        Ok(pm_service::GitHubProfile { id, login })
    }
}

async fn login_with_code(c: &Client, url: &str, code: &str) -> String {
    let r = c
        .get(format!("{url}/auth/github/start?next=/projects"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 302);
    let github = Url::parse(r.headers()["location"].to_str().unwrap()).unwrap();
    let state = github
        .query_pairs()
        .find_map(|(k, v)| (k == "state").then(|| v.into_owned()))
        .unwrap();
    let state_cookie = format!("__Host-proofmesh_state={state}");
    let callback = format!("{url}/auth/github/callback?code={code}&state={state}");
    let r = c
        .get(callback)
        .header("cookie", &state_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 302);
    assert_eq!(r.headers()["location"], "/projects");
    r.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn github_web_callback_auto_binds_open_registration_and_fails_soft() {
    with_schema(check_web_auto_bind).await
}

async fn check_web_auto_bind(mut config: HostConfig, fixture: PgPoolConfig) {
    let pool = migrated_pool(fixture).await;
    config.github_login = true;
    config.open_registration = true;
    config.routes.insert(pm_router::RouteGroup::Projects);
    config.github_origin = Some("https://host.test".into());
    config.github_client_id = Some("app".into());
    config.github_client_secret = Some("fixture".into());

    sqlx::query(
        r#"INSERT INTO github_requests(
            github_id,login,member_id,credential_hash,requested_at,request_id,roles
        ) VALUES(205,'legacy-one','LegacyOne','legacy-hash',1,'req-205','["prover"]')"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO github_members(github_id,login,member_id,roles,joined_at,legacy_blocked)
        VALUES(206,'ex-member','ex-member','[]',1,1),(207,'custom-gh','CustomName','["prover"]',1,0)"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();

    let c = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let open_url = spawn(
        crate::wiring::build_with_github(
            &config,
            #[cfg(unix)]
            None,
            Some(std::sync::Arc::new(AutoBindGithub)),
        )
        .await
        .unwrap()
        .router,
    )
    .await;

    // 1. Brand-new user on open-registration Host auto-binds and accesses /api/v4/projects.
    let fresh = login_with_code(&c, &open_url, "fresh").await;
    assert_eq!(
        body(
            c.get(format!("{open_url}/auth/github/session"))
                .header("cookie", &fresh)
                .send()
                .await
                .unwrap(),
            200,
        )
        .await,
        json!({"login": "fresh-dev", "bound": true})
    );
    assert_eq!(
        c.get(format!("{open_url}/api/v4/projects"))
            .header("cookie", &fresh)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        c.post(format!("{open_url}/api/v4/projects"))
            .header("cookie", &fresh)
            .json(&json!({"project_id": "fresh-denied", "title": "Denied"}))
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    let (member_id, roles): (String, String) =
        sqlx::query_as("SELECT member_id, roles FROM github_members WHERE github_id = 201")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(member_id, "fresh-dev");
    assert_eq!(
        serde_json::from_str::<Value>(&roles).unwrap(),
        json!(["draft_verifier", "prover"])
    );
    let bind_audits: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM github_audit WHERE github_id = 201 AND action = 'bind'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(bind_audits, 1);

    // 2. Overlong (> 32 chars) login fails soft with a valid unbound session.
    let overlong = login_with_code(&c, &open_url, "overlong").await;
    assert_eq!(
        body(
            c.get(format!("{open_url}/auth/github/session"))
                .header("cookie", &overlong)
                .send()
                .await
                .unwrap(),
            200,
        )
        .await,
        json!({"login": "a".repeat(33), "bound": false})
    );
    // Active unbound web sessions may browse public projects read-only (#972),
    // while member-only writes stay 401.
    assert_eq!(
        c.get(format!("{open_url}/api/v4/projects"))
            .header("cookie", &overlong)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        c.post(format!("{open_url}/api/v4/projects"))
            .header("cookie", &overlong)
            .json(&json!({"project_id": "overlong-denied", "title": "Denied"}))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );

    // 3. Static reserved member ("Alice" from with_schema) fails soft case-insensitively.
    let reserved = login_with_code(&c, &open_url, "reserved").await;
    assert_eq!(
        body(
            c.get(format!("{open_url}/auth/github/session"))
                .header("cookie", &reserved)
                .send()
                .await
                .unwrap(),
            200,
        )
        .await,
        json!({"login": "alice", "bound": false})
    );

    // 4. Case-insensitive collision with existing member fails soft without modifying original.
    let collide = login_with_code(&c, &open_url, "collide").await;
    assert_eq!(
        body(
            c.get(format!("{open_url}/auth/github/session"))
                .header("cookie", &collide)
                .send()
                .await
                .unwrap(),
            200,
        )
        .await,
        json!({"login": "FRESH-DEV", "bound": false})
    );

    // 5. Pending legacy github_requests binding fails soft and leaves request intact.
    let pending = login_with_code(&c, &open_url, "pending").await;
    assert_eq!(
        body(
            c.get(format!("{open_url}/auth/github/session"))
                .header("cookie", &pending)
                .send()
                .await
                .unwrap(),
            200,
        )
        .await,
        json!({"login": "legacy-one", "bound": false})
    );
    let req_member: String =
        sqlx::query_scalar("SELECT member_id FROM github_requests WHERE github_id = 205")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(req_member, "LegacyOne");

    // 6. Previously removed member (roles = []) stays removed and is never re-enabled.
    let removed = login_with_code(&c, &open_url, "removed").await;
    assert_eq!(
        body(
            c.get(format!("{open_url}/auth/github/session"))
                .header("cookie", &removed)
                .send()
                .await
                .unwrap(),
            200,
        )
        .await,
        json!({"login": null, "bound": false})
    );
    assert_eq!(
        c.get(format!("{open_url}/api/v4/projects"))
            .header("cookie", &removed)
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    let removed_roles: String =
        sqlx::query_scalar("SELECT roles FROM github_members WHERE github_id = 206")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(removed_roles, "[]");

    // 7. Already-bound member keeps custom member_id and roles untouched.
    let bound = login_with_code(&c, &open_url, "bound").await;
    assert_eq!(
        body(
            c.get(format!("{open_url}/auth/github/session"))
                .header("cookie", &bound)
                .send()
                .await
                .unwrap(),
            200,
        )
        .await,
        json!({"login": "custom-gh", "bound": true})
    );
    assert_eq!(
        c.get(format!("{open_url}/api/v4/projects"))
            .header("cookie", &bound)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let (bound_member, bound_roles): (String, String) =
        sqlx::query_as("SELECT member_id, roles FROM github_members WHERE github_id = 207")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(bound_member, "CustomName");
    assert_eq!(bound_roles, r#"["prover"]"#);
    let bound_audits: i64 =
        sqlx::query_scalar("SELECT count(*) FROM github_audit WHERE github_id = 207")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(bound_audits, 0);

    let extra_members: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM github_members WHERE github_id IN (202, 203, 204, 205)",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(extra_members, 0);

    // 8. Closed-registration Host does not auto-bind new browser logins.
    config.open_registration = false;
    let closed_url = spawn(
        crate::wiring::build_with_github(
            &config,
            #[cfg(unix)]
            None,
            Some(std::sync::Arc::new(AutoBindGithub)),
        )
        .await
        .unwrap()
        .router,
    )
    .await;
    let closed = login_with_code(&c, &closed_url, "closed").await;
    assert_eq!(
        body(
            c.get(format!("{closed_url}/auth/github/session"))
                .header("cookie", &closed)
                .send()
                .await
                .unwrap(),
            200,
        )
        .await,
        json!({"login": "closed-dev", "bound": false})
    );
    assert_eq!(
        c.get(format!("{closed_url}/api/v4/projects"))
            .header("cookie", &closed)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        c.post(format!("{closed_url}/api/v4/projects"))
            .header("cookie", &closed)
            .json(&json!({"project_id": "closed-denied", "title": "Denied"}))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    let closed_members: i64 =
        sqlx::query_scalar("SELECT count(*) FROM github_members WHERE github_id = 208")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(closed_members, 0);
}
