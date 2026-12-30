use super::*;

#[tokio::test]
async fn runtime_serves_the_full_payload_with_etag_and_304() {
    let app = build_router(state_with(&[RouteGroup::Runtime]));
    let (status, headers, body) = call(app.clone(), request("/api/runtime")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).unwrap(),
        "application/json; charset=utf-8"
    );
    assert_eq!(
        headers.get(header::CACHE_CONTROL).unwrap(),
        "private, no-cache"
    );
    assert_eq!(headers.get(header::VARY).unwrap(), "Authorization, Cookie");
    assert_security_headers(&headers);

    let payload = json(&body);
    assert_eq!(payload["service"], SERVICE_NAME);
    assert_eq!(payload["version"], HOST_VERSION);
    assert_eq!(payload["commit"], Value::Null);
    assert_eq!(payload["deployed_at"], Value::Null);
    assert_eq!(payload["capabilities"], json!(["runtime"]));
    assert_eq!(payload["api_mode"], "headless");
    assert_eq!(payload["database_backend"], "postgresql");
    assert_eq!(payload["backend"], "lean");
    assert_eq!(payload["verifier_mode"], "remote");
    assert_eq!(payload["public_dashboard"], true);
    assert_eq!(payload["auth_required"], true);
    assert_eq!(payload["github_login"], true);
    assert_eq!(payload["metacognition"], false);
    assert_eq!(payload["client_artifacts_hosted"], false);
    assert_eq!(payload["endpoints"]["runtime"], "/api/runtime");
    assert_eq!(payload["endpoints"]["web_bootstrap"], "/api/web/bootstrap");
    assert_eq!(payload["endpoints"]["me_tokens"], "/api/me/tokens");

    let etag = header_text(&headers, "etag");
    assert_weak_etag(&etag);
    let conditional = Request::builder()
        .uri("/api/runtime")
        .header(header::IF_NONE_MATCH, etag.clone())
        .body(Body::empty())
        .expect("request");
    let (status, headers, body) = call(app, conditional).await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert!(body.is_empty());
    assert_eq!(header_text(&headers, "etag"), etag);
    assert_security_headers(&headers);
}

#[tokio::test]
async fn health_requires_a_credential_and_reports_the_member() {
    let app = build_router(state_with(&[RouteGroup::Health]));
    let (status, _, body) = call(app.clone(), request("/api/health")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(json(&body)["error"], "bearer token required");

    let (status, _, body) = call(app, request_with_token("/api/health", "member")).await;
    assert_eq!(status, StatusCode::OK);
    let payload = json(&body);
    assert_eq!(payload["ok"], true);
    assert_eq!(payload["api_mode"], "headless");
    assert_eq!(payload["database_backend"], "postgresql");
    assert_eq!(payload["verifier_mode"], "remote");
    assert_eq!(payload["member_id"], "Ada");
    assert_eq!(payload["version"], HOST_VERSION);
    assert_eq!(payload["backend"], "lean");
}

#[tokio::test]
async fn cluster_live_serves_public_snapshots_with_etag_and_hides_private_ones() {
    let app = build_router(state_with(&[RouteGroup::ClusterLive]));
    let (status, headers, body) = call(app.clone(), request("/api/cluster/live?public=1")).await;
    assert_eq!(status, StatusCode::OK);
    let assert_shared = |headers: &HeaderMap| {
        assert_eq!(
            header_text(headers, "cache-control"),
            "public, max-age=3, stale-while-revalidate=10"
        );
        assert_eq!(
            header_text(headers, "vary"),
            "Authorization, Cookie, X-Request-Id"
        );
    };
    assert_shared(&headers);
    let payload = json(&body);
    assert_eq!(payload["online"]["total_nodes"], 0);
    assert_eq!(payload["outcomes"]["tasks_total"], 0);
    assert!(payload["runtime"].is_object());
    assert!(payload["model_tiers_summary"].is_object());
    let tasks = payload["tasks_summary"].as_array().expect("tasks_summary");
    assert_eq!(tasks[0]["task_id"], "T-1");
    assert_eq!(tasks[0]["module_name"], "Main");
    assert_eq!(tasks[0]["status"], "OPEN");
    assert_eq!(tasks[0]["open_nodes"], 1);
    let etag = header_text(&headers, "etag");
    assert_weak_etag(&etag);

    let conditional = Request::builder()
        .uri("/api/cluster/live?public=1")
        .header(header::IF_NONE_MATCH, etag.clone())
        .body(Body::empty())
        .expect("request");
    let (status, headers, body) = call(app.clone(), conditional).await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert!(body.is_empty());
    assert_eq!(header_text(&headers, "etag"), etag);
    assert_shared(&headers);

    let (status, headers, _) = call(app, request("/api/cluster/live?public=0")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(header_text(&headers, "cache-control"), "no-store");
}

#[tokio::test]
async fn live_cache_excludes_credentials_and_caller_ids_even_on_a_public_view() {
    let app = build_router(state_with(&[RouteGroup::ClusterLive]));
    let uri = "/api/cluster/live?public=1&view=online";
    for (name, value, public_view) in [
        ("authorization", "Bearer member".to_owned(), false),
        ("authorization", "Bearer verifier".to_owned(), true),
        ("authorization", "Basic ignored".to_owned(), true),
        (
            "cookie",
            format!("__Host-proofmesh_session={}", session_cookie_for("member")),
            false,
        ),
        ("cookie", "other=value".to_owned(), true),
        ("x-request-id", "client-123".to_owned(), true),
    ] {
        let build = || Request::builder().uri(uri).header(name, &value);
        let (status, headers, body) = call(app.clone(), build().body(Body::empty()).unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json(&body)["public"], public_view);
        assert_eq!(header_text(&headers, "cache-control"), "private, no-cache");
        let etag = header_text(&headers, "etag");
        let conditional = build()
            .header(header::IF_NONE_MATCH, &etag)
            .body(Body::empty())
            .unwrap();
        let (status, headers, body) = call(app.clone(), conditional).await;
        assert_eq!(status, StatusCode::NOT_MODIFIED);
        assert!(body.is_empty());
        assert_eq!(header_text(&headers, "cache-control"), "private, no-cache");
        assert_eq!(header_text(&headers, "etag"), etag);
    }
}

#[tokio::test]
async fn cluster_live_maps_service_errors() {
    let service: Arc<dyn ReadService> = Arc::new(StubService {
        runtime_result: Ok(runtime_info()),
        live_error: Some(DomainError::ServiceUnavailable("dead pool".into())),
    });
    let app = build_router(
        AppState::new(service).with_routes([RouteGroup::ClusterLive].into_iter().collect()),
    );
    let (status, headers, body) = call(app, request("/api/cluster/live?public=1")).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(header_text(&headers, "cache-control"), "no-store");
    assert_eq!(json(&body)["error"], "dead pool");
}

#[tokio::test]
async fn responses_carry_security_headers_and_request_ids() {
    let app = build_router(state_with(&[RouteGroup::Runtime]));
    let echoed = Request::builder()
        .uri("/api/runtime")
        .header("x-request-id", "abc-123")
        .body(Body::empty())
        .expect("request");
    let (_, headers, _) = call(app.clone(), echoed).await;
    assert_eq!(header_text(&headers, "x-request-id"), "abc-123");
    assert_security_headers(&headers);

    let invalid = Request::builder()
        .uri("/api/runtime")
        .header("x-request-id", "bad value with spaces")
        .body(Body::empty())
        .expect("request");
    let (_, headers, _) = call(app.clone(), invalid).await;
    assert!(header_text(&headers, "x-request-id").starts_with("pm-"));

    let (_, headers, _) = call(app, request("/api/tasks")).await;
    assert_security_headers(&headers);
}

#[tokio::test]
async fn dispatch_queue_collects_only_repeated_tag_keys() {
    let app = build_router(state_with(&[RouteGroup::ClusterLive]));
    for (query, tags) in [
        ("required_tags=Mathlib", json!(["Mathlib"])),
        (
            "required_tags=alpha&limit=1&required_tags=%20beta%20",
            json!(["alpha", "beta"]),
        ),
    ] {
        let uri = format!("/api/dispatch/queue?{query}");
        let (status, _, body) = call(app.clone(), request_with_token(&uri, "member")).await;
        assert_eq!(status, StatusCode::OK, "{query}");
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap()["tags"],
            tags
        );
    }
    for query in ["required_tags=%20", "limit=1&limit=2", "unexpected=x"] {
        let uri = format!("/api/dispatch/queue?{query}");
        let (status, _, _) = call(app.clone(), request_with_token(&uri, "member")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
    }
}

#[tokio::test]
async fn verifier_only_token_is_forbidden_on_agent_notices_but_allowed_on_site_notices() {
    let app = build_router(state_with(&[RouteGroup::SiteNotices]));
    let (status, _, _) = call(app.clone(), request_with_token("/api/notices", "verifier")).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _, _) = call(app.clone(), request_with_token("/api/notices", "member")).await;
    assert_eq!(status, StatusCode::OK);

    let (status, _, _) = call(app, request_with_token("/api/site-notices", "verifier")).await;
    assert_eq!(status, StatusCode::OK);
}
