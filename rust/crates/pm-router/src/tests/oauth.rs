use super::*;

#[tokio::test]
async fn discovery_and_redirect_registration() {
    let app = build_router(state_with(&[RouteGroup::Mcp]));
    let (status, _, body) = call(
        app.clone(),
        request("/.well-known/oauth-authorization-server"),
    )
    .await;
    assert_eq!(status, 200);
    let meta = json(&body);
    assert_eq!(meta["code_challenge_methods_supported"], json!(["S256"]));
    let origin = meta["issuer"].as_str().unwrap();
    for path in ["oauth-protected-resource", "oauth-protected-resource/mcp"] {
        let (status, _, body) = call(app.clone(), request(&format!("/.well-known/{path}"))).await;
        assert_eq!(status, 200);
        assert_eq!(json(&body)["resource"], format!("{origin}/mcp"));
        assert_eq!(json(&body)["authorization_servers"], json!([origin]));
    }
    for (uri, status) in [
        ("https://chatgpt.com/connector/oauth/callback", 201),
        ("https://claude.ai/api/mcp/auth_callback", 201),
        ("http://localhost:8888/cb", 201),
        ("http://127.0.0.1:1234/cb", 201),
        ("http://[::1]:1234/cb", 201),
        ("http://localhost:1234@example.org/", 400),
        ("http://example.org", 400),
        ("https://example.org/cb#fragment", 400),
        ("javascript:alert(1)", 400),
        ("https:///missing-host", 400),
    ] {
        let req = Request::post("/oauth/register")
            .header("content-type", "application/json")
            .body(Body::from(json!({"redirect_uris":[uri]}).to_string()))
            .unwrap();
        let (actual, _, body) = call(app.clone(), req).await;
        assert_eq!(actual, status, "{uri}");
        if status == 201 {
            assert_eq!(json(&body)["redirect_uris"], json!([uri]));
        }
    }
}

#[tokio::test]
async fn disabled_web_login_stays_native() {
    let app = build_router(state_with(&[RouteGroup::Mcp]));
    for req in [
        request("/auth/github/start"),
        request("/auth/github/callback"),
        request("/auth/github/session"),
        Request::post("/auth/github/logout")
            .body(Body::empty())
            .unwrap(),
    ] {
        let (status, _, body) = call(app.clone(), req).await;
        assert_eq!(status, 404);
        assert_eq!(json(&body)["error"], "GitHub login is disabled");
    }
}

#[tokio::test]
async fn discovery_does_not_trust_request_authority() {
    let app = build_router(state_with(&[RouteGroup::Mcp]));
    let req = Request::get("/.well-known/oauth-authorization-server")
        .header("host", "untrusted.invalid:65536")
        .header("x-forwarded-proto", "https")
        .body(Body::empty())
        .unwrap();
    let (status, _, body) = call(app, req).await;
    assert_eq!(status, 200);
    assert!(!json(&body)["issuer"]
        .as_str()
        .unwrap()
        .contains("untrusted.invalid"));
}
