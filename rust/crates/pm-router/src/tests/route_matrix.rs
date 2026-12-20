//! Comprehensive route classification, disabled-module, role-access, and
//! maintenance-mode matrix tests covering all 19 [`RouteGroup`] entries (#880).

use super::*;
use std::sync::atomic::Ordering;

fn full_wired_state(routes: &[RouteGroup]) -> AppState {
    state_with(routes)
        .with_metrics_service(Some(Arc::new(StubMetrics)))
        .with_verifier_service(Some(Arc::new(StubVerifier)))
        .with_mcp_service(Some(Arc::new(StubMcp)))
        .with_planner_service(Some(Arc::new(StubPlanner)))
        .with_device_flow_service(Arc::new(StubDeviceFlow::ok()))
}

fn probe_request(group: RouteGroup) -> Request<Body> {
    match group {
        RouteGroup::Health => request_with_token("/api/health", "member"),
        RouteGroup::Runtime => request("/api/runtime"),
        RouteGroup::ClusterLive => request("/api/cluster/live?public=1"),
        RouteGroup::ModelsTiers => request("/api/models/tiers"),
        RouteGroup::SiteNotices => request("/api/site-notices"),
        RouteGroup::Tasks => request_with_token("/api/tasks", "member"),
        RouteGroup::Metrics => request_with_token("/metrics", "admin"),
        RouteGroup::Verifiers => post_json("/api/verifiers/heartbeat", Some("verifier"), json!({})),
        RouteGroup::Mcp => post_json("/mcp", Some("member"), json!({})),
        RouteGroup::Planner => post_json("/api/tasks", Some("named-planner"), json!({})),
        RouteGroup::Invites => post_json("/api/invites/redeem", None, json!({})),
        RouteGroup::ProverAgents => request_with_token("/api/me/agents", "member"),
        RouteGroup::AdminControl => request_with_token("/api/admin/tokens", "admin"),
        RouteGroup::GitHubDevice => post_json("/auth/github/device/start", None, json!({})),
        RouteGroup::Patrol => request_with_token("/api/patrol/candidates", "member"),
        RouteGroup::Projects => request_with_token("/api/v4/projects", "member"),
        RouteGroup::SyncHealth => request_with_token("/api/goldbach/sync-health", "member"),
        RouteGroup::RefluxCongestion => {
            request_with_token("/api/goldbach/reflux-congestion", "member")
        }
        RouteGroup::TaskBreaker => request_with_token("/api/goldbach/task-breaker", "member"),
    }
}

#[test]
fn route_group_categories_and_bundles_partition_all_19_groups() {
    let all: BTreeSet<RouteGroup> = RouteGroup::ALL.into_iter().collect();
    assert_eq!(all.len(), 19, "RouteGroup::ALL must list 19 unique groups");
    assert_eq!(WIRED_GROUPS.len(), all.len());

    let core_read: BTreeSet<RouteGroup> = RouteGroup::CORE_READ.into_iter().collect();
    let standard_core: BTreeSet<RouteGroup> = RouteGroup::STANDARD_CORE.into_iter().collect();
    let account_admin: BTreeSet<RouteGroup> =
        RouteGroup::ACCOUNT_ADMIN_OPT_IN.into_iter().collect();
    let optional_biz: BTreeSet<RouteGroup> = RouteGroup::OPTIONAL_BUSINESS.into_iter().collect();
    let goldbach_ops: BTreeSet<RouteGroup> = RouteGroup::GOLDBACH_OPS.into_iter().collect();

    assert_eq!(core_read, RouteGroup::PHASE_ONE.into_iter().collect());
    assert!(core_read.is_subset(&standard_core));
    assert_eq!(core_read.len(), 6);
    assert_eq!(standard_core.len(), 10);
    assert_eq!(account_admin.len(), 4);
    assert_eq!(optional_biz.len(), 2);
    assert_eq!(goldbach_ops.len(), 3);

    // Bundles outside STANDARD_CORE must be pairwise disjoint and never
    // accidentally included in the `core` capability preset.
    assert!(standard_core.is_disjoint(&account_admin));
    assert!(standard_core.is_disjoint(&optional_biz));
    assert!(standard_core.is_disjoint(&goldbach_ops));
    assert!(account_admin.is_disjoint(&optional_biz));
    assert!(account_admin.is_disjoint(&goldbach_ops));
    assert!(optional_biz.is_disjoint(&goldbach_ops));

    let union: BTreeSet<RouteGroup> = standard_core
        .iter()
        .chain(account_admin.iter())
        .chain(optional_biz.iter())
        .chain(goldbach_ops.iter())
        .copied()
        .collect();
    assert_eq!(union, all);

    // Verify category classification for every single group.
    for group in RouteGroup::ALL {
        match group.category() {
            RouteCategory::CoreRead => assert!(core_read.contains(&group), "{group}"),
            RouteCategory::CoreControl => {
                assert!(
                    standard_core.contains(&group) && !core_read.contains(&group),
                    "{group}"
                )
            }
            RouteCategory::AccountAdminOptIn => assert!(account_admin.contains(&group), "{group}"),
            RouteCategory::OptionalBusiness => assert!(optional_biz.contains(&group), "{group}"),
            RouteCategory::TopicAdapter => assert!(goldbach_ops.contains(&group), "{group}"),
        }
        assert_eq!(
            RouteGroup::expand_capability_token(group.as_str()).unwrap(),
            vec![group]
        );
    }

    assert_eq!(
        RouteGroup::expand_capability_token("core")
            .unwrap()
            .into_iter()
            .collect::<BTreeSet<_>>(),
        standard_core
    );
    assert_eq!(
        RouteGroup::expand_capability_token("core-read")
            .unwrap()
            .into_iter()
            .collect::<BTreeSet<_>>(),
        core_read
    );
    assert_eq!(
        RouteGroup::expand_capability_token("goldbach-ops")
            .unwrap()
            .into_iter()
            .collect::<BTreeSet<_>>(),
        goldbach_ops
    );
    assert!(RouteGroup::expand_capability_token("unknown-capability").is_err());
}

#[tokio::test]
async fn disabled_module_matrix_keeps_opt_in_and_write_routes_closed() {
    // 1. `none` disables all 19 selectable route groups.
    let none_app = build_router(full_wired_state(&[]));
    for group in RouteGroup::ALL {
        let (status, _, body) = call(none_app.clone(), probe_request(group)).await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "none must disable {group} ({})",
            group.path()
        );
        let expected_err = if group == RouteGroup::Projects {
            "project_route_not_found"
        } else {
            "route_not_taken_over"
        };
        assert_eq!(json(&body)["error"], expected_err, "{group}");
    }
    let (status, _, body) = call(none_app, request("/api/web/bootstrap")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(json(&body)["error"], "route_not_taken_over");

    // 2. Default `AppState::new` enables only `CORE_READ` (6 read-only groups);
    //    all 13 write, control-plane, admin, optional, and topic routes stay 404.
    let default_state = state()
        .with_metrics_service(Some(Arc::new(StubMetrics)))
        .with_verifier_service(Some(Arc::new(StubVerifier)))
        .with_mcp_service(Some(Arc::new(StubMcp)))
        .with_planner_service(Some(Arc::new(StubPlanner)))
        .with_device_flow_service(Arc::new(StubDeviceFlow::ok()));
    let default_app = build_router(default_state);
    for group in RouteGroup::ALL {
        let (status, _, _) = call(default_app.clone(), probe_request(group)).await;
        if group.category() == RouteCategory::CoreRead {
            assert_ne!(
                status,
                StatusCode::NOT_FOUND,
                "default CORE_READ must wire {group}"
            );
        } else {
            assert_eq!(
                status,
                StatusCode::NOT_FOUND,
                "default CORE_READ must not expose {group}"
            );
        }
    }

    // 3. `STANDARD_CORE` (`core` bundle = 10 groups) exposes core read + core
    //    control routes, while keeping account/admin, optional business, and
    //    topic adapter routes closed (404).
    let core_app = build_router(full_wired_state(&RouteGroup::STANDARD_CORE));
    for group in RouteGroup::ALL {
        let (status, _, _) = call(core_app.clone(), probe_request(group)).await;
        match group.category() {
            RouteCategory::CoreRead | RouteCategory::CoreControl => {
                assert_ne!(status, StatusCode::NOT_FOUND, "core must wire {group}");
            }
            RouteCategory::AccountAdminOptIn
            | RouteCategory::OptionalBusiness
            | RouteCategory::TopicAdapter => {
                assert_eq!(
                    status,
                    StatusCode::NOT_FOUND,
                    "core must never auto-expose opt-in group {group}"
                );
            }
        }
    }
}

#[tokio::test]
async fn role_access_matrix_across_anonymous_member_planner_and_admin() {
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

    for auth_read_path in [
        "/api/health",
        "/api/tasks",
        "/api/patrol/candidates",
        "/api/goldbach/sync-health",
        "/api/goldbach/reflux-congestion",
        "/api/goldbach/task-breaker",
    ] {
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

    // CoreControl: Verifiers (worker vs admin endpoints).
    assert_eq!(
        call(
            app.clone(),
            post_json("/api/verifiers/heartbeat", None, json!({}))
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(
            app.clone(),
            post_json("/api/verifiers/heartbeat", Some("member"), json!({}))
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(
            app.clone(),
            request_with_token("/api/admin/verifiers/health-events", "verifier")
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(
            app.clone(),
            request_with_token("/api/admin/verifiers/health-events", "admin")
        )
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

    // CoreControl: Planner writes & gateway reads (planner/admin only).
    assert_eq!(
        call(app.clone(), request("/api/admin/goldbach")).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(
            app.clone(),
            request_with_token("/api/admin/goldbach", "member")
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(
            app.clone(),
            request_with_token("/api/admin/goldbach", "named-planner")
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        call(
            app.clone(),
            request_with_token("/api/admin/goldbach", "admin")
        )
        .await
        .0,
        StatusCode::OK
    );

    // OptionalBusiness: Patrol writes (planner/admin only).
    assert_eq!(
        call(app.clone(), post_json("/api/patrol/run", None, json!({})))
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(
            app.clone(),
            post_json("/api/patrol/run", Some("member"), json!({}))
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(
            app.clone(),
            post_json("/api/patrol/run", Some("named-planner"), json!({}))
        )
        .await
        .0,
        StatusCode::OK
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
}

#[tokio::test]
async fn maintenance_mode_matrix_blocks_every_group_except_admin_toggle() {
    let account = Arc::new(maintenance::MaintenanceAccount::default());
    let mut app_state = full_wired_state(&RouteGroup::ALL).with_account_service(account.clone());
    app_state.maintenance_gate = Arc::new(middleware::MaintenanceGate::with_ttl(
        std::time::Duration::from_secs(30),
    ));
    let app = build_router(app_state);

    // Enable maintenance via the exempt admin POST toggle.
    let (status, _, _) = call(
        app.clone(),
        post_json(
            "/api/admin/maintenance",
            Some("admin"),
            json!({"enabled": true}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(account.enabled.load(Ordering::SeqCst));

    // Every route group (including public reads, admin reads, MCP, verifiers,
    // projects, patrol, topic adapters, and non-POST /api/admin/maintenance)
    // must return 503 host_maintenance.
    let blocked_requests = [
        (
            "GET /api/health",
            request_with_token("/api/health", "admin"),
        ),
        ("GET /api/runtime", request("/api/runtime")),
        ("GET /api/web/bootstrap", request("/api/web/bootstrap")),
        (
            "GET /api/cluster/live",
            request("/api/cluster/live?public=1"),
        ),
        ("GET /api/tasks", request_with_token("/api/tasks", "member")),
        ("GET /metrics", request_with_token("/metrics", "admin")),
        (
            "POST /api/verifiers/heartbeat",
            post_json("/api/verifiers/heartbeat", Some("verifier"), json!({})),
        ),
        ("POST /mcp", post_json("/mcp", Some("member"), json!({}))),
        (
            "POST /api/tasks",
            post_json("/api/tasks", Some("named-planner"), json!({})),
        ),
        (
            "GET /api/v4/projects",
            request_with_token("/api/v4/projects", "member"),
        ),
        (
            "GET /api/patrol/candidates",
            request_with_token("/api/patrol/candidates", "member"),
        ),
        (
            "GET /api/goldbach/sync-health",
            request_with_token("/api/goldbach/sync-health", "member"),
        ),
        (
            "GET /api/admin/tokens",
            request_with_token("/api/admin/tokens", "admin"),
        ),
        (
            "GET /api/admin/maintenance",
            request_with_token("/api/admin/maintenance", "admin"),
        ),
    ];
    for (label, req) in blocked_requests {
        let (status, _, body) = call(app.clone(), req).await;
        assert_eq!(
            status,
            StatusCode::SERVICE_UNAVAILABLE,
            "maintenance must block {label}"
        );
        assert_eq!(json(&body)["error"], "host_maintenance", "{label}");
    }

    // Non-admin callers still cannot toggle maintenance off.
    let (status, _, _) = call(
        app.clone(),
        post_json(
            "/api/admin/maintenance",
            Some("member"),
            json!({"enabled": false}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Admin disables maintenance -> normal routes recover immediately.
    let (status, _, _) = call(
        app.clone(),
        post_json(
            "/api/admin/maintenance",
            Some("admin"),
            json!({"enabled": false}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!account.enabled.load(Ordering::SeqCst));

    let (status, _, _) = call(app, request_with_token("/api/health", "member")).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn retired_oauth21_routes_are_not_mounted() {
    let app = build_router(full_wired_state(&RouteGroup::ALL));
    for req in [
        request("/.well-known/oauth-protected-resource"),
        request("/.well-known/oauth-protected-resource/mcp"),
        request("/.well-known/oauth-authorization-server"),
        post_json("/oauth/register", None, json!({})),
        request("/oauth/authorize"),
        post_json("/oauth/token", None, json!({})),
        post_json("/oauth/revoke", None, json!({})),
        request_with_token("/api/me/oauth-tokens", "member"),
    ] {
        let (status, _, body) = call(app.clone(), req).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(json(&body)["error"], "route_not_taken_over");
    }
}
