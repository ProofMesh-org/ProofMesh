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

async fn grant(c: &Client, url: &str, cookie: &str) -> (String, String) {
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
    let r = c.get(get).header("cookie", cookie).send().await.unwrap();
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
            .header("cookie", cookie)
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
    (id, pairs.remove("code").unwrap())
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
    let web = format!("pm_web_{}", "a".repeat(43));
    let cookie = format!("__Host-proofmesh_session={web}");
    sqlx::query(
        r#"INSERT INTO github_members(github_id,login,member_id,roles,joined_at)
        VALUES(1,'ada','Ada','["prover","trusted_verifier"]',1)"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query("INSERT INTO github_sessions VALUES($1,1,'ada',$2)")
        .bind(pm_service::auth::sha256_bearer(&web))
        .bind(pm_router::now_seconds() + 600.)
        .execute(pool.pool())
        .await
        .unwrap();
    let c = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let first = spawn(build_host_router(&config).await.unwrap()).await;
    let r = c.post(format!("{first}/mcp")).send().await.unwrap();
    assert_eq!(r.status(), 401);
    assert!(r.headers()["www-authenticate"]
        .to_str()
        .unwrap()
        .starts_with("Bearer resource_metadata="));
    let (id, code) = grant(&c, &first, &cookie).await;
    let second = spawn(build_host_router(&config).await.unwrap()).await;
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
    assert!(entries.iter().any(|t| t["name"] == "claim_next_node"));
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
    let (other, code) = grant(&c, &third, &cookie).await;
    let active = body(
        exchange(&third, &other, &code, VERIFIER).await.unwrap(),
        200,
    )
    .await;
    let (another, code) = grant(&c, &first, &cookie).await;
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
            .header("cookie", cookie)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    tools(&c, &first, &active, 401).await;
}
