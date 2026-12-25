//! Comprehensive route classification, disabled-module, role-access, and
//! maintenance-mode matrix tests covering all 12 [`RouteGroup`] entries (#880, #1016, #1017, #1018, #1019).

use super::*;
use std::sync::atomic::Ordering;

mod node_attribution;

fn full_wired_state(routes: &[RouteGroup]) -> AppState {
    state_with(routes)
        .with_metrics_service(Some(Arc::new(StubMetrics)))
        .with_mcp_service(Some(Arc::new(StubMcp)))
        .with_planner_service(Some(Arc::new(StubPlanner)))
}

#[derive(Default)]
struct MaintenanceAccount {
    enabled: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl AccountControlService for MaintenanceAccount {
    async fn prover_snapshot(
        &self,
        _auth: &AuthContext,
        _activity: bool,
        _now: f64,
    ) -> Result<pm_domain::ProverInstancesSnapshot, DomainError> {
        Err(DomainError::ServiceUnavailable("unwired".into()))
    }

    async fn prover_configure(
        &self,
        _auth: &AuthContext,
        _cmd: pm_domain::ProverConfigureCommand,
        _now: f64,
    ) -> Result<pm_domain::ProverInstancesSnapshot, DomainError> {
        Err(DomainError::ServiceUnavailable("unwired".into()))
    }

    async fn prover_attach(
        &self,
        _auth: &AuthContext,
        _issuer_token: &str,
        _slot: i32,
        _now: f64,
    ) -> Result<pm_domain::ProverAttachResult, DomainError> {
        Err(DomainError::ServiceUnavailable("unwired".into()))
    }

    async fn prover_revoke(
        &self,
        _auth: &AuthContext,
        _agent_id: &str,
        _access_id: &str,
        _now: f64,
    ) -> Result<pm_domain::ProverInstancesSnapshot, DomainError> {
        Err(DomainError::ServiceUnavailable("unwired".into()))
    }

    async fn prover_pulse(
        &self,
        _session_token: &str,
        _disconnect: bool,
        _now: f64,
    ) -> Result<pm_domain::ProverPulseResult, DomainError> {
        Err(DomainError::ServiceUnavailable("unwired".into()))
    }

    async fn list_member_tokens(
        &self,
        _auth: &AuthContext,
        _now: f64,
    ) -> Result<Vec<pm_domain::AdminMemberTokenRecord>, DomainError> {
        Err(DomainError::ServiceUnavailable("unwired".into()))
    }

    async fn revoke_member_token(
        &self,
        _auth: &AuthContext,
        _token_id: &str,
        _now: f64,
    ) -> Result<pm_domain::AdminMemberTokenRecord, DomainError> {
        Err(DomainError::ServiceUnavailable("unwired".into()))
    }

    async fn set_member_token_trusted(
        &self,
        _auth: &AuthContext,
        _token_id: &str,
        _trusted: bool,
        _now: f64,
    ) -> Result<pm_domain::AdminMemberTokenRecord, DomainError> {
        Err(DomainError::ServiceUnavailable("unwired".into()))
    }

    async fn publish_notice(
        &self,
        _auth: &AuthContext,
        _input: pm_domain::PublishNoticeInput,
        _now: f64,
    ) -> Result<pm_domain::SiteNoticeRecord, DomainError> {
        Err(DomainError::ServiceUnavailable("unwired".into()))
    }

    async fn revoke_notice(
        &self,
        _auth: &AuthContext,
        _notice_id: i64,
        _now: f64,
    ) -> Result<i64, DomainError> {
        Err(DomainError::ServiceUnavailable("unwired".into()))
    }

    async fn set_maintenance(
        &self,
        _auth: &AuthContext,
        enabled: bool,
        now: f64,
    ) -> Result<pm_domain::MaintenanceState, DomainError> {
        self.enabled.store(enabled, Ordering::SeqCst);
        Ok(pm_domain::MaintenanceState {
            enabled,
            updated_at: now,
        })
    }

    async fn maintenance_enabled(&self) -> Result<bool, DomainError> {
        Ok(self.enabled.load(Ordering::SeqCst))
    }

    async fn quarantine_verifier_worker(
        &self,
        _worker_id: &str,
        _reason: &str,
        _now: f64,
    ) -> Result<usize, DomainError> {
        Ok(1)
    }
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
        RouteGroup::Mcp => post_json("/mcp", Some("member"), json!({})),
        RouteGroup::Planner => post_json("/api/tasks", Some("named-planner"), json!({})),
        RouteGroup::ProverAgents => request_with_token("/api/me/agents", "member"),
        RouteGroup::AdminControl => request_with_token("/api/admin/tokens", "admin"),
        RouteGroup::Projects => request_with_token("/api/v4/projects", "member"),
    }
}

#[test]
fn route_group_categories_and_bundles_partition_all_12_groups() {
    let all: BTreeSet<RouteGroup> = RouteGroup::ALL.into_iter().collect();
    assert_eq!(all.len(), 12, "RouteGroup::ALL must list 12 unique groups");
    assert_eq!(WIRED_GROUPS.len(), all.len());

    let core_read: BTreeSet<RouteGroup> = RouteGroup::CORE_READ.into_iter().collect();
    let standard_core: BTreeSet<RouteGroup> = RouteGroup::STANDARD_CORE.into_iter().collect();
    let account_admin: BTreeSet<RouteGroup> =
        RouteGroup::ACCOUNT_ADMIN_OPT_IN.into_iter().collect();
    let optional_biz: BTreeSet<RouteGroup> = RouteGroup::OPTIONAL_BUSINESS.into_iter().collect();

    assert_eq!(core_read, RouteGroup::PHASE_ONE.into_iter().collect());
    assert!(core_read.is_subset(&standard_core));
    assert_eq!(core_read.len(), 6);
    assert_eq!(standard_core.len(), 9);
    assert_eq!(account_admin.len(), 2);
    assert_eq!(optional_biz.len(), 1);

    // Bundles outside STANDARD_CORE must be pairwise disjoint and never
    // accidentally included in the `core` capability preset.
    assert!(standard_core.is_disjoint(&account_admin));
    assert!(standard_core.is_disjoint(&optional_biz));
    assert!(account_admin.is_disjoint(&optional_biz));

    let union: BTreeSet<RouteGroup> = standard_core
        .iter()
        .chain(account_admin.iter())
        .chain(optional_biz.iter())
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
    assert!(RouteGroup::expand_capability_token("goldbach-ops").is_err());
    assert!(RouteGroup::expand_capability_token("unknown-capability").is_err());
}

#[tokio::test]
async fn disabled_module_matrix_keeps_opt_in_and_write_routes_closed() {
    // 1. `none` disables all 12 selectable route groups.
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
    //    all 6 write, control-plane, admin, and optional routes stay 404.
    let default_state = state()
        .with_metrics_service(Some(Arc::new(StubMetrics)))
        .with_mcp_service(Some(Arc::new(StubMcp)))
        .with_planner_service(Some(Arc::new(StubPlanner)));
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

    // 3. `STANDARD_CORE` (`core` bundle = 9 groups) exposes core read + core
    //    control routes, while keeping account/admin and optional business
    //    routes closed (404).
    let core_app = build_router(full_wired_state(&RouteGroup::STANDARD_CORE));
    for group in RouteGroup::ALL {
        let (status, _, _) = call(core_app.clone(), probe_request(group)).await;
        match group.category() {
            RouteCategory::CoreRead | RouteCategory::CoreControl => {
                assert_ne!(status, StatusCode::NOT_FOUND, "core must wire {group}");
            }
            RouteCategory::AccountAdminOptIn | RouteCategory::OptionalBusiness => {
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

#[tokio::test]
async fn maintenance_mode_matrix_blocks_every_group_except_admin_toggle() {
    let account = Arc::new(MaintenanceAccount::default());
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
    // projects, topic adapters, and non-POST /api/admin/maintenance)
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
            "GET /api/verifiers",
            request_with_token("/api/verifiers", "member"),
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
            "GET /api/tasks/demo/credits",
            request_with_token("/api/tasks/demo/credits", "member"),
        ),
        (
            "GET /api/admin/tokens",
            request_with_token("/api/admin/tokens", "admin"),
        ),
        (
            "GET /api/admin/overview",
            request_with_token("/api/admin/overview", "admin"),
        ),
        (
            "GET /api/admin/nodes/n",
            request_with_token("/api/admin/nodes/n", "admin"),
        ),
        (
            "POST /api/admin/nodes/n/contributor",
            post_json("/api/admin/nodes/n/contributor", Some("admin"), json!({})),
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
async fn retired_endpoints_give_static_migration_guidance_without_accepting_writes() {
    let app = build_router(full_wired_state(&RouteGroup::ALL));
    for (req, hint) in [
        (request("/api/github/join"), "/account"),
        (post_json("/api/github/join", None, json!({})), "/account"),
        (
            post_json(
                "/api/invites/redeem?code=test-marker",
                None,
                json!({"code":"test-marker"}),
            ),
            "/account",
        ),
        (request("/api/verifiers/admission"), "ProofMesh-Verifier"),
        (
            post_json("/api/verifiers/admission", None, json!({})),
            "ProofMesh-Verifier",
        ),
        (
            post_json("/api/verifiers/heartbeat", Some("test-marker"), json!({})),
            "ProofMesh-Verifier",
        ),
        (
            request_with_token("/api/goldbach/sync-health", "member"),
            "ProofMesh-Adapter-Goldbach",
        ),
        (
            request_with_token("/api/goldbach/reflux-congestion", "member"),
            "ProofMesh-Adapter-Goldbach",
        ),
        (
            request_with_token("/api/goldbach/task-breaker", "member"),
            "ProofMesh-Adapter-Goldbach",
        ),
        (
            request_with_token("/api/admin/goldbach", "admin"),
            "ProofMesh-Adapter-Goldbach",
        ),
        (
            request_with_token("/api/admin/goldbach/catalogue", "admin"),
            "ProofMesh-Adapter-Goldbach",
        ),
        (
            post_json("/api/admin/goldbach/catalogue", Some("admin"), json!({})),
            "ProofMesh-Adapter-Goldbach",
        ),
        (
            post_json("/api/admin/goldbach/catalogue/t1", Some("admin"), json!({})),
            "ProofMesh-Adapter-Goldbach",
        ),
        (
            request_with_token("/api/admin/goldbach/G-1", "admin"),
            "ProofMesh-Adapter-Goldbach",
        ),
        (
            post_json("/api/admin/goldbach/report", Some("admin"), json!({})),
            "ProofMesh-Adapter-Goldbach",
        ),
        (
            request_with_token("/api/tasks/t1/certificate", "member"),
            "ProofMesh-Adapter-Goldbach",
        ),
    ] {
        let (status, _, body) = call(app.clone(), req).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let payload = json(&body);
        assert_eq!(payload["error"], "route_retired");
        assert!(payload["message"].as_str().unwrap().contains(hint));
        assert!(!payload.to_string().contains("test-marker"));
    }

    for req in [
        request("/api/verifiers/heartbeat"),
        request("/api/invites/redeem"),
        request("/api/github/join/other"),
        post_json("/api/goldbach/sync-health", Some("member"), json!({})),
        post_json("/api/tasks/t1/certificate", Some("member"), json!({})),
        request("/api/tasks/a/b/certificate"),
        request("/api/tasks//certificate"),
    ] {
        let (status, _, body) = call(app.clone(), req).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(json(&body)["error"], "route_not_taken_over");
    }
}

#[tokio::test]
async fn retired_oauth21_and_cutover_1e_routes_are_not_mounted() {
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
        request_with_token("/api/admin/invites", "admin"),
        post_json("/api/admin/invites", Some("admin"), json!({})),
        post_json(
            "/api/admin/github/promote-verifier",
            Some("admin"),
            json!({}),
        ),
        // No GitHub provider configured on this test router.
        post_json(
            "/auth/github/device/start",
            None,
            json!({"roles":["prover"]}),
        ),
        post_json(
            "/auth/github/device/poll",
            None,
            json!({"device_code":"unknown"}),
        ),
        post_json("/auth/github/device/activate", None, json!({})),
    ] {
        let (status, _, body) = call(app.clone(), req).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(json(&body)["error"], "route_not_taken_over");
    }
}

#[tokio::test]
async fn retired_verifier_routes_are_not_mounted() {
    let app = build_router(full_wired_state(&RouteGroup::ALL));
    for req in [
        post_json("/api/verifiers/jobs/claim", Some("verifier"), json!({})),
        post_json(
            "/api/verifiers/jobs/vj_001/heartbeat",
            Some("verifier"),
            json!({}),
        ),
        post_json(
            "/api/verifiers/jobs/vj_001/complete",
            Some("verifier"),
            json!({}),
        ),
        post_json("/api/verifiers/builds/claim", Some("verifier"), json!({})),
        post_json(
            "/api/verifiers/certificates/claim",
            Some("verifier"),
            json!({}),
        ),
        post_json("/api/admin/verifiers/cooldown", Some("admin"), json!({})),
        request_with_token("/api/admin/verifiers/health-events", "admin"),
        request_with_token("/api/patrol/candidates", "member"),
        request_with_token("/api/patrol/digest", "member"),
        post_json("/api/patrol/candidates/review", Some("admin"), json!({})),
        post_json("/api/patrol/run", Some("admin"), json!({})),
        request_with_token("/api/toolkit/search?query=kit", "member"),
    ] {
        let (status, _, body) = call(app.clone(), req).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(json(&body)["error"], "route_not_taken_over");
    }
}

#[tokio::test]
async fn verifiers_and_admin_overview_route_matrix_covers_switches_roles_and_etag() {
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

#[tokio::test]
async fn internal_verifier_quarantine_requires_configured_token_and_demotes() {
    let secret = "quarantine-secret-0123456789abcdef01";
    let unwired = build_router(state_with(&RouteGroup::CORE_READ));
    let req = Request::builder()
        .method("POST")
        .uri("/internal/verifiers/quarantine")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"worker_id":"draft-1234567890ab"}"#))
        .unwrap();
    assert_eq!(call(unwired, req).await.0, StatusCode::NOT_FOUND);

    let app = build_router(
        state_with(&RouteGroup::CORE_READ)
            .with_account_service(Arc::new(MaintenanceAccount::default()))
            .with_verifier_quarantine_token(Some(secret.to_string())),
    );
    let post = |auth: Option<&str>, body: &'static str| {
        let mut b = Request::builder()
            .method("POST")
            .uri("/internal/verifiers/quarantine")
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(tok) = auth {
            b = b.header(header::AUTHORIZATION, format!("Bearer {tok}"));
        }
        b.body(Body::from(body)).unwrap()
    };
    assert_eq!(
        call(
            app.clone(),
            post(None, r#"{"worker_id":"draft-1234567890ab"}"#)
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(
            app.clone(),
            post(Some("wrong-token"), r#"{"worker_id":"draft-1234567890ab"}"#)
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(
            app.clone(),
            post(Some(secret), r#"{"worker_id":"../escape"}"#)
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    let (status, _, body) = call(
        app,
        post(
            Some(secret),
            r#"{"worker_id":"draft-1234567890ab","reason":"CANARY_FALSE_PASS"}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["demoted"], 1);
    assert_eq!(parsed["worker_id"], "draft-1234567890ab");
}
