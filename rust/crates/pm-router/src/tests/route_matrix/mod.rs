//! Comprehensive route classification, disabled-module, role-access, and
//! maintenance-mode matrix tests covering all 12 [`RouteGroup`] entries (#880, #1016, #1017, #1018, #1019).

use super::*;
use std::sync::atomic::Ordering;

mod access;
mod maintenance;
mod node_attribution;
mod security_hardening;

fn full_wired_state(routes: &[RouteGroup]) -> AppState {
    state_with(routes)
        .with_metrics_service(Some(Arc::new(StubMetrics)))
        .with_mcp_service(Some(Arc::new(StubMcp)))
        .with_planner_service(Some(Arc::new(StubPlanner)))
}

#[derive(Default)]
struct MaintenanceAccount {
    enabled: std::sync::atomic::AtomicBool,
    last_quarantined_member: std::sync::Mutex<Option<String>>,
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

// Keep the test entry points here so their fully qualified names stay stable.
#[tokio::test]
async fn role_access_matrix_across_anonymous_member_planner_and_admin() {
    access::check_roles().await;
}

#[tokio::test]
async fn maintenance_mode_matrix_blocks_every_group_except_admin_toggle() {
    maintenance::check_admin_toggle().await;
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
    access::check_verifiers_and_admin_overview().await;
}

#[tokio::test]
async fn retired_workbench_routes_and_runtime_metadata_match_v4_contract() {
    let app = build_router(full_wired_state(&RouteGroup::ALL));

    for path in [
        "/api/tasks/L-test/merged",
        "/api/tasks/L-test/verifications",
        "/api/tasks/L-test/explorations",
        "/api/admin/explorations",
        "/api/admin/explorations/exp-1",
    ] {
        let (status, _, body) = call(app.clone(), request_with_token(path, "admin")).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        let payload = json(&body);
        assert_eq!(payload["error"], "route_retired", "{path}");
        assert!(
            !payload["message"].as_str().unwrap_or("").is_empty(),
            "retired route {path} must explain migration replacement"
        );
    }

    let (status, _, body) = call(app, request("/api/runtime")).await;
    assert_eq!(status, StatusCode::OK);
    let payload = json(&body);
    assert!(
        payload["endpoints"].get("metrics").is_none(),
        "/api/runtime must not advertise internal-only /metrics in public endpoints"
    );
    assert_eq!(
        payload["recommended_client_version"],
        pm_domain::RECOMMENDED_CLIENT_VERSION
    );
}
