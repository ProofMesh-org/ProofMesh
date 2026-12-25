use super::*;
use axum::extract::ConnectInfo;
use std::net::SocketAddr;

fn with_peer(mut req: Request<Body>, addr: SocketAddr) -> Request<Body> {
    req.extensions_mut().insert(ConnectInfo(addr));
    req
}

#[tokio::test]
async fn internal_verifier_quarantine_enforces_loopback_proxy_headers_maintenance_and_member_id() {
    let secret = "quarantine-secret-0123456789abcdef01";
    let loopback = SocketAddr::from(([127, 0, 0, 1], 45678));
    let remote = SocketAddr::from(([198, 51, 100, 10], 45678));

    let unwired = build_router(state_with(&RouteGroup::CORE_READ));
    let req = with_peer(
        Request::builder()
            .method("POST")
            .uri("/internal/verifiers/quarantine")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"worker_id":"draft-1234567890ab"}"#))
            .unwrap(),
        loopback,
    );
    assert_eq!(call(unwired, req).await.0, StatusCode::NOT_FOUND);

    let account = Arc::new(MaintenanceAccount::default());
    let mut app_state = full_wired_state(&RouteGroup::ALL)
        .with_account_service(account.clone())
        .with_verifier_quarantine_token(Some(secret.to_string()));
    app_state.maintenance_gate = Arc::new(middleware::MaintenanceGate::with_ttl(
        std::time::Duration::from_secs(30),
    ));
    let app = build_router(app_state);

    let build_post = |auth: Option<&str>, body: &'static str, peer: Option<SocketAddr>| {
        let mut b = Request::builder()
            .method("POST")
            .uri("/internal/verifiers/quarantine")
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(tok) = auth {
            b = b.header(header::AUTHORIZATION, format!("Bearer {tok}"));
        }
        let mut req = b.body(Body::from(body)).unwrap();
        if let Some(addr) = peer {
            req.extensions_mut().insert(ConnectInfo(addr));
        }
        req
    };

    // Missing ConnectInfo or non-loopback peer fails closed with 403 before bearer check.
    assert_eq!(
        call(
            app.clone(),
            build_post(Some(secret), r#"{"worker_id":"draft-1234567890ab"}"#, None)
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(
            app.clone(),
            build_post(
                Some(secret),
                r#"{"worker_id":"draft-1234567890ab"}"#,
                Some(remote)
            )
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );

    // All 3 proxy forwarding headers fail closed with 403 even from 127.0.0.1.
    for (hdr, val) in [
        ("x-forwarded-for", "127.0.0.1"),
        ("forwarded", "for=127.0.0.1"),
        ("x-real-ip", "127.0.0.1"),
    ] {
        let mut req = build_post(
            Some(secret),
            r#"{"worker_id":"draft-1234567890ab"}"#,
            Some(loopback),
        );
        req.headers_mut().insert(
            axum::http::HeaderName::from_static(hdr),
            axum::http::HeaderValue::from_static(val),
        );
        assert_eq!(
            call(app.clone(), req).await.0,
            StatusCode::FORBIDDEN,
            "proxy header {hdr} must be rejected"
        );
    }

    // Auth and input validation on direct loopback.
    assert_eq!(
        call(
            app.clone(),
            build_post(
                None,
                r#"{"worker_id":"draft-1234567890ab"}"#,
                Some(loopback)
            )
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(
            app.clone(),
            build_post(
                Some("wrong-token"),
                r#"{"worker_id":"draft-1234567890ab"}"#,
                Some(loopback)
            )
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(
            app.clone(),
            build_post(Some(secret), r#"{"worker_id":"../escape"}"#, Some(loopback))
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        call(
            app.clone(),
            build_post(
                Some(secret),
                r#"{"worker_id":"draft-1234567890ab","member_id":"bad member\n"}"#,
                Some(loopback)
            )
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );

    // Quarantine stays reachable while host_maintenance=true and threads member_id.
    account.enabled.store(true, Ordering::SeqCst);
    let (status, headers, body) = call(
        app,
        build_post(
            Some(secret),
            r#"{"worker_id":"draft-1234567890ab","member_id":"Alice","reason":"CANARY_FALSE_PASS"}"#,
            Some(loopback),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["demoted"], 1);
    assert_eq!(parsed["worker_id"], "draft-1234567890ab");
    assert_eq!(
        account
            .last_quarantined_member
            .lock()
            .expect("quarantine test lock")
            .as_deref(),
        Some("Alice")
    );
}

#[tokio::test]
async fn goldbach_admin_routes_require_admin_control_and_admin_rbac_without_preauth_oracle() {
    // 1. STANDARD_CORE must not mount any /api/admin/goldbach* route (all 404).
    let core_app = build_router(full_wired_state(&RouteGroup::STANDARD_CORE));
    for req in [
        request_with_token("/api/admin/goldbach", "admin"),
        request_with_token("/api/admin/goldbach/L-test", "admin"),
        request_with_token("/api/admin/goldbach/catalogue", "admin"),
        post_json("/api/admin/goldbach/catalogue", Some("admin"), json!({})),
        post_json(
            "/api/admin/goldbach/catalogue/L-test",
            Some("admin"),
            json!({"catalogue_paused": true}),
        ),
        post_json("/api/admin/goldbach/report", Some("admin"), json!({})),
    ] {
        assert_eq!(call(core_app.clone(), req).await.0, StatusCode::NOT_FOUND);
    }

    // 2. AdminControl mounts all 5 routes, rejects named planners with 403, and
    //    authenticates before parsing gap/query on GET /api/admin/goldbach/{gap}.
    let admin_app = build_router(full_wired_state(&[RouteGroup::AdminControl]));
    assert_eq!(
        call(
            admin_app.clone(),
            request("/api/admin/goldbach/not-a-gap?bogus=1")
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED,
        "anonymous malformed gateway_gap must return 401, not 400"
    );
    assert_eq!(
        call(
            admin_app.clone(),
            request_with_token("/api/admin/goldbach/not-a-gap?bogus=1", "named-planner")
        )
        .await
        .0,
        StatusCode::FORBIDDEN,
        "named planner on malformed gateway_gap must return 403, not 400"
    );
    for req in [
        request_with_token("/api/admin/goldbach", "named-planner"),
        request_with_token("/api/admin/goldbach/L-test", "named-planner"),
        request_with_token("/api/admin/goldbach/catalogue", "named-planner"),
        post_json(
            "/api/admin/goldbach/catalogue",
            Some("named-planner"),
            json!({}),
        ),
        post_json(
            "/api/admin/goldbach/catalogue/L-test",
            Some("named-planner"),
            json!({"catalogue_paused": true}),
        ),
        post_json(
            "/api/admin/goldbach/report",
            Some("named-planner"),
            json!({}),
        ),
    ] {
        assert_eq!(
            call(admin_app.clone(), req).await.0,
            StatusCode::FORBIDDEN,
            "named planner must be forbidden on /api/admin/goldbach*"
        );
    }

    // Host token ("planner", member_id=None) and named admin remain authorized.
    assert_eq!(
        call(
            admin_app.clone(),
            request_with_token("/api/admin/goldbach", "planner")
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        call(
            admin_app.clone(),
            request_with_token("/api/admin/goldbach/catalogue", "admin")
        )
        .await
        .0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn csrf_same_origin_and_no_store_and_server_time_etag_hardening() {
    let account = Arc::new(MaintenanceAccount::default());
    let app = build_router(full_wired_state(&RouteGroup::ALL).with_account_service(account));

    // Cross-origin POSTs on /api/verification-jobs and /api/admin/goldbach/report are blocked.
    for (path, token) in [
        ("/api/verification-jobs", "member"),
        ("/api/admin/goldbach/report", "admin"),
    ] {
        let mut req = post_json(path, Some(token), json!({}));
        req.headers_mut()
            .insert(header::ORIGIN, "https://evil.example".parse().unwrap());
        assert_eq!(
            call(app.clone(), req).await.0,
            StatusCode::FORBIDDEN,
            "cross-origin POST {path} must return 403"
        );
    }

    // Account/admin ok_json responses must include Cache-Control: no-store.
    let (status, headers, _) = call(
        app,
        post_json(
            "/api/admin/maintenance",
            Some("admin"),
            json!({"enabled": false}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );

    // ETag ignores volatile server_time while preserving server_time in body.
    let p1 = json!({"task_id": "T-1", "nodes": [], "server_time": 1000.0});
    let p2 = json!({"task_id": "T-1", "nodes": [], "server_time": 1005.5});
    let empty_headers = HeaderMap::new();
    let resp1 = crate::routes::validated_json_response_ignoring_fields(
        &p1,
        &["server_time"],
        &empty_headers,
    );
    assert_eq!(resp1.status(), StatusCode::OK);
    let etag = resp1
        .headers()
        .get(header::ETAG)
        .and_then(|v| v.to_str().ok())
        .expect("weak etag")
        .to_owned();
    let mut cond_headers = HeaderMap::new();
    cond_headers.insert(header::IF_NONE_MATCH, etag.parse().unwrap());
    let resp2 = crate::routes::validated_json_response_ignoring_fields(
        &p2,
        &["server_time"],
        &cond_headers,
    );
    assert_eq!(resp2.status(), StatusCode::NOT_MODIFIED);
}

#[derive(Default)]
struct StubProjectForceRelease {
    last_reason: std::sync::Mutex<Option<String>>,
}

#[async_trait::async_trait]
impl pm_service::projects::ProjectApi for StubProjectForceRelease {
    async fn list_projects(
        &self,
        _auth: &AuthContext,
        _page: pm_domain::projects::ProjectPage,
    ) -> Result<Value, DomainError> {
        Ok(json!({"items": [], "next_after": null}))
    }

    async fn execute(
        &self,
        _auth: &AuthContext,
        _project: &str,
        action: pm_domain::projects::ProjectAction,
    ) -> Result<Value, DomainError> {
        match action {
            pm_domain::projects::ProjectAction::ForceReleaseDispatchGuard {
                guard_id,
                reason,
                ..
            } => {
                *self.last_reason.lock().unwrap() = Some(reason.clone());
                Ok(json!({
                    "guard_id": guard_id.unwrap_or_else(|| "00112233-4455-4677-8899-aabbccddeeff".into()),
                    "active": false,
                    "release_reason": "admin_force_released",
                    "release_note": reason,
                }))
            }
            _ => Err(DomainError::NotFound("unused".into())),
        }
    }
}

#[tokio::test]
async fn dispatch_guard_force_release_requires_admin_enforces_csrf_and_bypasses_maintenance() {
    let account = Arc::new(MaintenanceAccount::default());
    account
        .enabled
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let projects = Arc::new(StubProjectForceRelease::default());
    let mut state = full_wired_state(&RouteGroup::ALL)
        .with_account_service(account)
        .with_projects(Some(projects.clone()));
    state.maintenance_gate = Arc::new(middleware::MaintenanceGate::with_ttl(
        std::time::Duration::from_secs(30),
    ));
    let app = build_router(state);
    let path = "/api/v4/projects/alpha/work/w1/dispatch-guard/force-release";

    // Ordinary project route is blocked by maintenance (503).
    assert_eq!(
        call(
            app.clone(),
            request_with_token("/api/v4/projects/alpha", "admin")
        )
        .await
        .0,
        StatusCode::SERVICE_UNAVAILABLE
    );

    // Non-admin, named planner, verifier, and prover-instance tokens are forbidden (403).
    for token in ["member", "named-planner", "verifier", "prover-instance"] {
        assert_eq!(
            call(
                app.clone(),
                post_json(path, Some(token), json!({"reason": "stuck"}))
            )
            .await
            .0,
            StatusCode::FORBIDDEN,
            "token {token} must be forbidden on force-release"
        );
    }

    // Cross-origin CSRF is rejected (403).
    let mut csrf = post_json(path, Some("admin"), json!({"reason": "stuck"}));
    csrf.headers_mut()
        .insert(header::ORIGIN, "https://evil.example".parse().unwrap());
    assert_eq!(call(app.clone(), csrf).await.0, StatusCode::FORBIDDEN);

    // Named admin and unnamed Host token ("planner") succeed even under maintenance, with no-store.
    for token in ["admin", "planner"] {
        let (status, headers, body) = call(
            app.clone(),
            post_json(path, Some(token), json!({"reason": "adapter lost db"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "admin token {token} must succeed");
        assert_eq!(
            headers
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["release_reason"], "admin_force_released");
        assert_eq!(parsed["release_note"], "adapter lost db");
    }
    assert_eq!(
        projects.last_reason.lock().unwrap().as_deref(),
        Some("adapter lost db")
    );
}
