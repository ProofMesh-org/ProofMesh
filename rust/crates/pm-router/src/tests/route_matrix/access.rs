use super::*;

pub(super) async fn check_roles() {
    let app = build_router(full_wired_state(&RouteGroup::ALL));

    // CoreRead: public dashboard endpoints vs authenticated read endpoints.
    for public_path in [
        "/api/runtime",
        "/api/web/bootstrap",
        "/api/cluster/live?public=1",
        "/api/models/tiers",
        "/api/site-notices",
    ] {
        assert_eq!(
            call(app.clone(), request(public_path)).await.0,
            StatusCode::OK,
            "anonymous public read {public_path}"
        );
        assert_eq!(
            call(app.clone(), request_with_token(public_path, "member"))
                .await
                .0,
            StatusCode::OK,
            "member read {public_path}"
        );
    }

    for auth_read_path in ["/api/health", "/api/tasks", "/api/tasks/demo/credits"] {
        assert_eq!(
            call(app.clone(), request(auth_read_path)).await.0,
            StatusCode::UNAUTHORIZED,
            "anonymous denied on {auth_read_path}"
        );
        assert_eq!(
            call(app.clone(), request_with_token(auth_read_path, "member"))
                .await
                .0,
            StatusCode::OK,
            "member allowed on {auth_read_path}"
        );
        assert_eq!(
            call(
                app.clone(),
                request_with_token(auth_read_path, "named-planner")
            )
            .await
            .0,
            StatusCode::OK,
            "planner allowed on {auth_read_path}"
        );
        assert_eq!(
            call(app.clone(), request_with_token(auth_read_path, "admin"))
                .await
                .0,
            StatusCode::OK,
            "admin allowed on {auth_read_path}"
        );
    }

    // CoreControl: Metrics (admin-only).
    assert_eq!(
        call(app.clone(), request("/metrics")).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(app.clone(), request_with_token("/metrics", "member"))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(app.clone(), request_with_token("/metrics", "named-planner"))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(app.clone(), request_with_token("/metrics", "admin"))
            .await
            .0,
        StatusCode::OK
    );

    // CoreControl: MCP (anonymous 401, verifier-only 403).
    assert_eq!(
        call(app.clone(), post_json("/mcp", None, json!({})))
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(app.clone(), post_json("/mcp", Some("verifier"), json!({})))
            .await
            .0,
        StatusCode::FORBIDDEN
    );

    // CoreControl: Planner writes (planner/admin only).
    assert_eq!(
        call(app.clone(), post_json("/api/tasks", None, json!({})))
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(
            app.clone(),
            post_json("/api/tasks", Some("member"), json!({}))
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(
            app.clone(),
            post_json("/api/tasks", Some("named-planner"), json!({}))
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        call(
            app.clone(),
            post_json("/api/tasks", Some("admin"), json!({}))
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );

    // OptionalBusiness: Projects write requires auth (anonymous 401; unwired
    // service returns 503 after authentication rather than leaking 404).
    assert_eq!(
        call(app.clone(), post_json("/api/v4/projects", None, json!({})))
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(
            app.clone(),
            post_json("/api/v4/projects", Some("member"), json!({}))
        )
        .await
        .0,
        StatusCode::SERVICE_UNAVAILABLE
    );

    // AccountAdminOptIn: AdminControl rejects anonymous (401), member (403),
    // and named planner (403); host token (`planner`) and named `admin` pass auth
    // and reach the account service.
    assert_eq!(
        call(app.clone(), request("/api/admin/tokens")).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(
            app.clone(),
            request_with_token("/api/admin/tokens", "member")
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(
            app.clone(),
            request_with_token("/api/admin/tokens", "named-planner")
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(
            app.clone(),
            request_with_token("/api/admin/tokens", "admin")
        )
        .await
        .0,
        StatusCode::SERVICE_UNAVAILABLE
    );

    // AccountAdminOptIn: ProverAgents rejects anonymous (401) and accepts member.
    assert_eq!(
        call(app.clone(), request("/api/me/agents")).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(app.clone(), request_with_token("/api/me/agents", "member"))
            .await
            .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    // Self-service PAT endpoints (/api/me/tokens) reject anon (401),
    // prover-instance / verifier-only / unnamed host token (403), and accept member.
    assert_eq!(
        call(app.clone(), request("/api/me/tokens")).await.0,
        StatusCode::UNAUTHORIZED
    );
    for forbidden in ["prover-instance", "verifier", "planner"] {
        assert_eq!(
            call(app.clone(), request_with_token("/api/me/tokens", forbidden))
                .await
                .0,
            StatusCode::FORBIDDEN,
            "GET /api/me/tokens must forbid {forbidden}"
        );
    }
    assert_eq!(
        call(app.clone(), request_with_token("/api/me/tokens", "member"))
            .await
            .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    // POST /api/me/tokens/{token_id}/revoke additionally permits named verifier-only
    // PATs to revoke themselves during reinstall / --reauthorize.
    assert_eq!(
        call(
            app.clone(),
            post_json("/api/me/tokens/pat_1/revoke", None, json!({}))
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    for forbidden in ["prover-instance", "planner"] {
        assert_eq!(
            call(
                app.clone(),
                post_json("/api/me/tokens/pat_1/revoke", Some(forbidden), json!({}))
            )
            .await
            .0,
            StatusCode::FORBIDDEN,
            "POST /api/me/tokens/{{id}}/revoke must forbid {forbidden}"
        );
    }
    for allowed in ["member", "verifier"] {
        assert_eq!(
            call(
                app.clone(),
                post_json("/api/me/tokens/pat_1/revoke", Some(allowed), json!({}))
            )
            .await
            .0,
            StatusCode::SERVICE_UNAVAILABLE,
            "POST /api/me/tokens/{{id}}/revoke must admit {allowed}"
        );
    }
}

pub(super) async fn check_verifiers_and_admin_overview() {
    // 1. Toggle isolation: /api/verifiers lives under ClusterLive (in CORE_READ),
    // while /api/admin/overview is hidden outside AdminControl.
    let core_read_app = build_router(full_wired_state(&RouteGroup::CORE_READ));
    let (status, _, _) = call(
        core_read_app.clone(),
        request_with_token("/api/verifiers", "member"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, body) = call(
        core_read_app,
        request_with_token("/api/admin/overview", "admin"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(json(&body)["error"], "route_not_taken_over");

    // Enabling only ClusterLive exposes GET /api/verifiers but keeps /api/admin/overview 404.
    let cluster_live_only = build_router(full_wired_state(&[RouteGroup::ClusterLive]));
    let (status, _, _) = call(
        cluster_live_only.clone(),
        request_with_token("/api/verifiers", "member"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = call(
        cluster_live_only,
        request_with_token("/api/admin/overview", "admin"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Enabling only AdminControl exposes GET /api/admin/overview but keeps /api/verifiers 404.
    let admin_only = build_router(full_wired_state(&[RouteGroup::AdminControl]));
    let (status, _, _) = call(
        admin_only.clone(),
        request_with_token("/api/verifiers", "member"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = call(
        admin_only,
        request_with_token("/api/admin/overview", "admin"),
    )
    .await;
    assert_ne!(status, StatusCode::NOT_FOUND);

    // 2. Role matrix on full router.
    let app = build_router(full_wired_state(&RouteGroup::ALL));

    // GET /api/verifiers: anonymous -> 401, prover-instance -> 403,
    // authenticated member / verifier / named-planner / host-planner / admin -> 200.
    assert_eq!(
        call(app.clone(), request("/api/verifiers")).await.0,
        StatusCode::UNAUTHORIZED
    );
    let (status, _, _) = call(
        app.clone(),
        request_with_token("/api/verifiers", "prover-instance"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    for token in ["member", "verifier", "named-planner", "planner", "admin"] {
        let (status, headers, body) =
            call(app.clone(), request_with_token("/api/verifiers", token)).await;
        assert_eq!(status, StatusCode::OK, "GET /api/verifiers for {token}");
        assert_eq!(json(&body)["verifier_mode"], "remote");
        let etag = headers
            .get(header::ETAG)
            .and_then(|v| v.to_str().ok())
            .expect("ETag header on GET /api/verifiers")
            .to_owned();
        assert_eq!(
            headers.get(header::VARY).and_then(|v| v.to_str().ok()),
            Some("Authorization, Cookie")
        );

        // Conditional request hits 304 Not Modified.
        let conditional = Request::builder()
            .method("GET")
            .uri("/api/verifiers")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::IF_NONE_MATCH, etag)
            .body(Body::empty())
            .unwrap();
        let (status_304, _, body_304) = call(app.clone(), conditional).await;
        assert_eq!(status_304, StatusCode::NOT_MODIFIED);
        assert!(body_304.is_empty());
    }

    // GET /api/admin/overview: anonymous -> 401; prover-instance, member, verifier,
    // named-planner -> 403; host token ("planner") and named "admin" pass auth and
    // reach the account service (503 when unwired).
    assert_eq!(
        call(app.clone(), request("/api/admin/overview")).await.0,
        StatusCode::UNAUTHORIZED
    );
    for token in ["prover-instance", "member", "verifier", "named-planner"] {
        let (status, _, _) = call(
            app.clone(),
            request_with_token("/api/admin/overview", token),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "GET /api/admin/overview must forbid {token}"
        );
    }
    for token in ["planner", "admin"] {
        let (status, _, _) = call(
            app.clone(),
            request_with_token("/api/admin/overview", token),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::SERVICE_UNAVAILABLE,
            "GET /api/admin/overview must authorize {token}"
        );
    }
}
