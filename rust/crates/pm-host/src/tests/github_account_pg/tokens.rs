use super::{expect, expect_no_store};
use pm_data::PgPoolHandle;
use reqwest::{Client, RequestBuilder, Url};
use serde_json::{json, Value};

pub(super) async fn check_lifecycle(
    c: &Client,
    endpoint: &impl Fn(&str) -> Url,
    post: &impl Fn(&str, Value) -> RequestBuilder,
    mint: &impl Fn(Value) -> RequestBuilder,
    origin: &str,
    cookie: &str,
    pool: &PgPoolHandle,
) {
    // 4. PAT lifecycle (/api/me/tokens): CSRF, anti-escalation, mint, list, use, revoke.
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
        c.get(endpoint("/api/me/tokens")).header("cookie", cookie),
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
            .header("cookie", cookie)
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
}
