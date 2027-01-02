//! Router unit tests for `GET /api/web/bootstrap` (#1008) and verifiable
//! `/api/runtime` version/capability metadata (#1005).

use super::*;

struct BootstrapWebFlow {
    origin: &'static str,
    sessions: BTreeMap<String, (String, bool)>,
}

#[async_trait::async_trait]
impl pm_service::account::web::WebFlow for BootstrapWebFlow {
    fn origin(&self) -> &str {
        self.origin
    }

    async fn start(&self, _next: &str, _now: f64) -> Result<(String, String), DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }

    async fn finish(
        &self,
        _state: &str,
        _cookie: &str,
        _code: &str,
        _now: f64,
    ) -> Result<(String, String), DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }

    async fn session(
        &self,
        bearer: &str,
        _now: f64,
    ) -> Result<Option<(String, bool)>, DomainError> {
        Ok(self.sessions.get(bearer).cloned())
    }

    async fn logout(&self, _bearer: &str) -> Result<(), DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }
}

fn state_with_runtime(info: RuntimeInfo, routes: &[RouteGroup]) -> AppState {
    let service: Arc<dyn ReadService> = Arc::new(StubService {
        runtime_result: Ok(info),
        live_error: None,
    });
    AppState::new(service).with_routes(routes.iter().copied().collect())
}

#[tokio::test]
async fn runtime_exposes_verifiable_commit_deployed_at_and_sorted_capabilities() {
    let commit = "AE3E4BF61234567890ABCDEF1234567890ABCDEF";
    let app = build_router(
        state_with(&[RouteGroup::Runtime, RouteGroup::Tasks, RouteGroup::Health])
            .with_runtime_flags(RuntimeFlags {
                metacognition: true,
                client_artifacts_hosted: true,
                open_registration: Some(true),
                installer_origin: Some("https://proofmesh.atan2.cc/".into()),
                installer_channel: Some("dev".into()),
                build_commit: Some(commit.into()),
                deployed_at: Some("20261220T082735Z".into()),
                verifier_pool_enabled: false,
            }),
    );

    let (status, headers, body) = call(app, request("/api/runtime")).await;
    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers);
    let payload = json(&body);
    assert_eq!(payload["commit"], commit.to_ascii_lowercase());
    assert_eq!(payload["deployed_at"], "2026-12-20T08:27:35Z");
    assert_eq!(
        payload["capabilities"],
        json!(["health", "runtime", "tasks"])
    );
    assert_eq!(payload["installer_channel"], "dev");
    assert_eq!(payload["installer_origin"], "https://proofmesh.atan2.cc");
    assert_eq!(payload["endpoints"]["web_bootstrap"], "/api/web/bootstrap");
}

#[tokio::test]
async fn runtime_sanitizes_invalid_metadata_and_never_leaks_secrets() {
    let app = build_router(
        state_with(&[RouteGroup::Runtime]).with_runtime_flags(RuntimeFlags {
            build_commit: Some("postgresql://user:secret@db/proofmesh".into()),
            deployed_at: Some("Bearer pm_super_secret_token".into()),
            installer_origin: Some("https://user:pass@evil.example/path?k=secret".into()),
            installer_channel: Some("secret".into()),
            ..Default::default()
        }),
    );

    let (status, _, body) = call(app.clone(), request("/api/runtime")).await;
    assert_eq!(status, StatusCode::OK);
    let text = String::from_utf8_lossy(&body);
    assert!(!text.contains("secret"));
    assert!(!text.contains("postgresql://"));
    assert!(!text.contains("pm_super"));
    let payload = json(&body);
    assert_eq!(payload["commit"], Value::Null);
    assert_eq!(payload["deployed_at"], Value::Null);
    assert_eq!(payload["capabilities"], json!(["runtime"]));

    let (status, _, body) = call(app, request("/api/web/bootstrap")).await;
    assert_eq!(status, StatusCode::OK);
    let text = String::from_utf8_lossy(&body);
    assert!(!text.contains("secret"));
    assert!(!text.contains("pass@"));
    let payload = json(&body);
    assert_eq!(payload["commit"], Value::Null);
    assert_eq!(payload["deployed_at"], Value::Null);
    assert_eq!(payload["installer_origin"], Value::Null);
    assert_eq!(payload["installer_channel"], Value::Null);
}

#[tokio::test]
async fn web_bootstrap_anonymous_shape_headers_and_project_api_modes() {
    let commit = "0123456789abcdef0123456789abcdef01234567";
    let base_flags = RuntimeFlags {
        metacognition: true,
        client_artifacts_hosted: true,
        open_registration: Some(true),
        installer_origin: Some("https://proofmesh.atan2.cc/".into()),
        installer_channel: Some("dev".into()),
        build_commit: Some(commit.into()),
        deployed_at: Some("2026-12-20T08:27:35Z".into()),
        verifier_pool_enabled: false,
    };

    // Without `projects` route group -> project_api == "legacy".
    let legacy_app = build_router(
        state_with(&[RouteGroup::Runtime, RouteGroup::ClusterLive])
            .with_runtime_flags(base_flags.clone()),
    );
    let (status, headers, body) = call(legacy_app.clone(), request("/api/web/bootstrap")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).unwrap(),
        "application/json; charset=utf-8"
    );
    assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
    assert_eq!(headers.get(header::VARY).unwrap(), "Authorization, Cookie");
    assert_security_headers(&headers);

    let payload = json(&body);
    assert_eq!(payload["github_enabled"], true);
    assert_eq!(payload["github_username"], Value::Null);
    assert_eq!(payload["github_bound"], false);
    assert_eq!(payload["installer_origin"], "https://proofmesh.atan2.cc");
    assert_eq!(payload["installer_channel"], "dev");
    assert_eq!(payload["version"], HOST_VERSION);
    assert_eq!(payload["commit"], commit);
    assert_eq!(payload["deployed_at"], "2026-12-20T08:27:35Z");
    assert_eq!(payload["remote_verifier"], true);
    assert_eq!(payload["tokenless_workbench"], false);
    assert_eq!(payload["metacognition"], true);
    assert_eq!(payload["project_api"], "legacy");
    assert_eq!(payload["task_tree_pages"], false);
    assert_eq!(payload["live_task_pages"], true);
    assert_eq!(payload["live_task_other_status"], true);
    assert_eq!(payload["public_dashboard"], true);
    assert_eq!(payload["open_registration"], true);
    assert_eq!(payload["capabilities"], json!(["live", "runtime"]));

    // HEAD is supported and POST is rejected with 404 route_not_taken_over.
    let mut head = request("/api/web/bootstrap");
    *head.method_mut() = axum::http::Method::HEAD;
    let (head_status, _, head_body) = call(legacy_app.clone(), head).await;
    assert_eq!(head_status, StatusCode::OK);
    assert!(head_body.is_empty());

    let (post_status, _, post_body) =
        call(legacy_app, post_json("/api/web/bootstrap", None, json!({}))).await;
    assert_eq!(post_status, StatusCode::NOT_FOUND);
    assert_eq!(json(&post_body)["error"], "route_not_taken_over");

    // With `projects` route group -> project_api == "v4".
    let v4_state =
        state_with(&[RouteGroup::Runtime, RouteGroup::Projects]).with_runtime_flags(base_flags);
    let v4_app = build_router(v4_state);
    let (status, _, body) = call(v4_app, request("/api/web/bootstrap")).await;
    assert_eq!(status, StatusCode::OK);
    let payload = json(&body);
    assert_eq!(payload["project_api"], "v4");
    assert_eq!(payload["live_task_other_status"], false);
    assert_eq!(payload["capabilities"], json!(["projects", "runtime"]));
}

#[tokio::test]
async fn web_bootstrap_resolves_github_session_and_ignores_stale_member_bearer() {
    let bound_cookie = session_cookie_for("bound");
    let unbound_cookie = session_cookie_for("unbound");
    let mut sessions = BTreeMap::new();
    sessions.insert(bound_cookie.clone(), ("octocat".into(), true));
    sessions.insert(unbound_cookie.clone(), ("newcomer".into(), false));

    let web = Arc::new(BootstrapWebFlow {
        origin: "https://proofmesh.atan2.cc",
        sessions,
    });
    let app = build_router(state_with(&[RouteGroup::Runtime]).with_github_web(Some(web)));

    // Bound cookie resolves username + bound=true.
    let req = Request::builder()
        .uri("/api/web/bootstrap")
        .header(
            header::COOKIE,
            format!("{}={bound_cookie}", crate::extract::SESSION_COOKIE),
        )
        .body(Body::empty())
        .unwrap();
    let (status, _, body) = call(app.clone(), req).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json(&body)["github_username"], "octocat");
    assert_eq!(json(&body)["github_bound"], true);

    // Unbound cookie with a stale non-web Bearer token still resolves the GitHub cookie
    // so the SPA can clear the leftover member token and show the join prompt.
    let req = Request::builder()
        .uri("/api/web/bootstrap")
        .header(header::AUTHORIZATION, "Bearer pm-stale-member-token")
        .header(
            header::COOKIE,
            format!("{}={unbound_cookie}", crate::extract::SESSION_COOKIE),
        )
        .body(Body::empty())
        .unwrap();
    let (status, _, body) = call(app.clone(), req).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json(&body)["github_username"], "newcomer");
    assert_eq!(json(&body)["github_bound"], false);

    // Explicit `pm_web_` Bearer token resolves its session directly.
    let req = Request::builder()
        .uri("/api/web/bootstrap")
        .header(header::AUTHORIZATION, format!("Bearer {bound_cookie}"))
        .body(Body::empty())
        .unwrap();
    let (status, _, body) = call(app, req).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json(&body)["github_username"], "octocat");
    assert_eq!(json(&body)["github_bound"], true);
}

#[tokio::test]
async fn web_bootstrap_stays_readable_when_public_dashboard_or_github_is_disabled() {
    let mut private_info = runtime_info();
    private_info.public_dashboard = false;
    private_info.github_login = false;
    private_info.auth_required = false;
    private_info.verifier_mode = "local".into();

    let bound_cookie = session_cookie_for("bound");
    let mut sessions = BTreeMap::new();
    sessions.insert(bound_cookie.clone(), ("octocat".into(), true));

    let web = Arc::new(BootstrapWebFlow {
        origin: "https://proofmesh.atan2.cc",
        sessions,
    });
    let app = build_router(
        state_with_runtime(private_info, &[RouteGroup::Runtime]).with_github_web(Some(web)),
    );

    // `/api/runtime` rejects anonymous callers when `public_dashboard` is false.
    assert_eq!(
        call(app.clone(), request("/api/runtime")).await.0,
        StatusCode::UNAUTHORIZED
    );

    // `/api/web/bootstrap` stays anonymous-readable so the login screen knows
    // `github_enabled: false` and ignores cookies while GitHub login is off.
    let req = Request::builder()
        .uri("/api/web/bootstrap")
        .header(
            header::COOKIE,
            format!("{}={bound_cookie}", crate::extract::SESSION_COOKIE),
        )
        .body(Body::empty())
        .unwrap();
    let (status, _, body) = call(app, req).await;
    assert_eq!(status, StatusCode::OK);
    let payload = json(&body);
    assert_eq!(payload["github_enabled"], false);
    assert_eq!(payload["github_username"], Value::Null);
    assert_eq!(payload["github_bound"], false);
    assert_eq!(payload["public_dashboard"], false);
    assert_eq!(payload["remote_verifier"], false);
    assert_eq!(payload["tokenless_workbench"], true);
}

#[tokio::test]
async fn project_writes_keep_unbound_cookie_401_and_enforce_same_origin_for_bound_cookie() {
    let web = Arc::new(BootstrapWebFlow {
        origin: "https://proofmesh.atan2.cc",
        sessions: BTreeMap::new(),
    });
    let app = build_router(
        state_with_runtime(runtime_info(), &[RouteGroup::Projects]).with_github_web(Some(web)),
    );

    let unbound_cookie = format!(
        "{}={}",
        crate::extract::SESSION_COOKIE,
        session_cookie_for("unbound")
    );
    let unbound_req = Request::builder()
        .method(axum::http::Method::POST)
        .uri("/api/v4/projects")
        .header(header::COOKIE, unbound_cookie)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from("{}"))
        .unwrap();
    assert_eq!(
        call(app.clone(), unbound_req).await.0,
        StatusCode::UNAUTHORIZED
    );

    let bound_cookie = format!(
        "{}={}",
        crate::extract::SESSION_COOKIE,
        session_cookie_for("member")
    );
    let no_origin_req = Request::builder()
        .method(axum::http::Method::POST)
        .uri("/api/v4/projects")
        .header(header::COOKIE, &bound_cookie)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from("{}"))
        .unwrap();
    let (status, _, body) = call(app.clone(), no_origin_req).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(json(&body)["error"], "same-origin request required");

    let cross_origin_req = Request::builder()
        .method(axum::http::Method::POST)
        .uri("/api/v4/projects")
        .header(header::COOKIE, &bound_cookie)
        .header(header::ORIGIN, "https://evil.example")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from("{}"))
        .unwrap();
    let (status, _, body) = call(app.clone(), cross_origin_req).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(json(&body)["error"], "same-origin request required");

    let same_origin_req = Request::builder()
        .method(axum::http::Method::POST)
        .uri("/api/v4/projects")
        .header(header::COOKIE, &bound_cookie)
        .header(header::ORIGIN, "https://proofmesh.atan2.cc")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from("{}"))
        .unwrap();
    assert_eq!(
        call(app, same_origin_req).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
}

#[tokio::test]
async fn web_bootstrap_embeds_health_when_authenticated_and_omits_for_anonymous() {
    let app = build_router(state_with(&[RouteGroup::Runtime, RouteGroup::Health]));

    let (anon_status, _, anon_body) = call(app.clone(), request("/api/web/bootstrap")).await;
    assert_eq!(anon_status, StatusCode::OK);
    assert!(json(&anon_body).get("health").is_none());

    let auth_req = Request::builder()
        .uri("/api/web/bootstrap")
        .header(header::AUTHORIZATION, "Bearer member")
        .body(Body::empty())
        .unwrap();
    let (auth_status, _, auth_body) = call(app, auth_req).await;
    assert_eq!(auth_status, StatusCode::OK);
    let payload = json(&auth_body);
    assert!(payload["health"].is_object());
    assert_eq!(payload["health"]["ok"], true);
}

#[tokio::test]
async fn site_notices_model_tiers_and_leaderboard_queries_support_etag_limit_and_member() {
    let app = build_router(state_with(&[
        RouteGroup::SiteNotices,
        RouteGroup::ModelsTiers,
        RouteGroup::ClusterLive,
    ]));

    for uri in ["/api/site-notices", "/api/models/tiers"] {
        let (st1, h1, _) = call(app.clone(), request(uri)).await;
        assert_eq!(st1, StatusCode::OK, "{uri}");
        let etag = header_text(&h1, "etag");
        assert!(etag.starts_with("W/\""), "{uri} missing weak etag");
        assert_eq!(header_text(&h1, "cache-control"), "private, no-cache");

        let cond = Request::builder()
            .uri(uri)
            .header(header::IF_NONE_MATCH, &etag)
            .body(Body::empty())
            .unwrap();
        let (st2, _, b2) = call(app.clone(), cond).await;
        assert_eq!(st2, StatusCode::NOT_MODIFIED, "{uri} expected 304");
        assert!(b2.is_empty());
    }

    // Leaderboard limit & season member lookup.
    let lb_limit_req = Request::builder()
        .uri("/api/leaderboard?limit=1")
        .header(header::AUTHORIZATION, "Bearer member")
        .body(Body::empty())
        .unwrap();
    let (st, _, body) = call(app.clone(), lb_limit_req).await;
    assert_eq!(st, StatusCode::OK);
    let payload = json(&body);
    assert!(payload["members"].as_array().unwrap().len() <= 1);
    assert!(payload["members_total"].is_u64());

    let lb_bad_limit = Request::builder()
        .uri("/api/leaderboard?limit=0")
        .header(header::AUTHORIZATION, "Bearer member")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        call(app.clone(), lb_bad_limit).await.0,
        StatusCode::BAD_REQUEST
    );

    let lb_member_req = Request::builder()
        .uri("/api/leaderboard?member=nobody")
        .header(header::AUTHORIZATION, "Bearer member")
        .body(Body::empty())
        .unwrap();
    let (st, _, body) = call(app, lb_member_req).await;
    assert_eq!(st, StatusCode::OK);
    let payload = json(&body);
    assert!(payload.get("member_summary").is_some());
    assert!(payload.get("members").is_none());
}
