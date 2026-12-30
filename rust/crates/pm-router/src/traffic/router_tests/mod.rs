mod mcp;
mod reads;

use super::{TrafficConfig, TrafficMode};
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use mcp::{call_mcp, exhaust_member, mcp_app, CountingMcp};
use pm_service::auth::AuthContext;
use reads::{
    call_router, call_router_json, public_app, public_read, read_app, CountingProjectApi,
    CountingReadService, LIVE,
};
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tower::ServiceExt;

fn member_context(member: &str, role: &str) -> AuthContext {
    AuthContext {
        member_id: Some(member.into()),
        roles: [role.into()].into_iter().collect(),
        primary_role: Some(role.into()),
        ..Default::default()
    }
}

fn traffic_test_config(mode: TrafficMode) -> TrafficConfig {
    TrafficConfig {
        mode,
        member_bytes_per_sec: 1024 * 1024,
        global_bytes_per_sec: 1024 * 1024,
        requests_per_sec: 1,
        burst_seconds: 1,
        daily_bytes: 0,
    }
}

#[tokio::test]
async fn enforce_preflight_blocks_targeted_reads_before_service() {
    for (uri, token, routes) in [
        (
            "/api/cluster/live?public=1",
            None,
            vec![crate::RouteGroup::ClusterLive],
        ),
        (
            "/api/leaderboard",
            Some("member"),
            vec![crate::RouteGroup::ClusterLive],
        ),
        (
            "/api/verifiers",
            Some("member"),
            vec![crate::RouteGroup::ClusterLive],
        ),
        (
            "/api/dispatch/queue",
            Some("member"),
            vec![crate::RouteGroup::ClusterLive],
        ),
        ("/api/tasks", Some("member"), vec![crate::RouteGroup::Tasks]),
        (
            "/api/tasks/T-1/tree",
            Some("member"),
            vec![crate::RouteGroup::Tasks],
        ),
        (
            "/api/tasks/T-1/nodes?parent_node_id=p",
            Some("member"),
            vec![crate::RouteGroup::Tasks],
        ),
        (
            "/api/tasks/T-1/nodes?q=lemma",
            Some("member"),
            vec![crate::RouteGroup::Tasks],
        ),
        (
            "/api/tasks/T-1/nodes/n/path",
            Some("member"),
            vec![crate::RouteGroup::Tasks],
        ),
        (
            "/api/tasks/T-1",
            Some("member"),
            vec![crate::RouteGroup::Tasks],
        ),
    ] {
        let (app, calls) = read_app(&routes, TrafficMode::Enforce);
        let (status, _) = call_router(&app, uri, token).await;
        assert_eq!(status, StatusCode::OK, "first request {uri}");
        let (status, headers) = call_router(&app, uri, token).await;
        assert_eq!(
            status,
            StatusCode::TOO_MANY_REQUESTS,
            "second request {uri}"
        );
        assert!(headers.contains_key(header::RETRY_AFTER));
        assert!(!headers
            .get(header::CACHE_CONTROL)
            .is_some_and(|value| value.as_bytes().starts_with(b"public")));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "backend called twice for {uri}"
        );
    }
}

#[tokio::test]
async fn managed_only_forbidden_precedes_preflight() {
    let calls = Arc::new(AtomicUsize::new(0));
    let service: Arc<dyn crate::ReadService> = Arc::new(CountingReadService {
        calls: calls.clone(),
    });
    let state = crate::AppState::new(service)
        .with_routes([crate::RouteGroup::Tasks].into_iter().collect())
        .with_traffic(traffic_test_config(TrafficMode::Enforce));
    let traffic = state.traffic.clone();
    let app = crate::build_router(state);

    let (status, _) = call_router(&app, "/api/tasks", Some("member")).await;
    assert_eq!(status, StatusCode::OK);
    let (status, payload) =
        call_router_json(&app, "/api/tasks?managed_only=true", Some("member")).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(payload["error"], "planner role required");
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let mut metrics = String::new();
    traffic.append_metrics(&mut metrics);
    assert!(metrics.contains(
        "proofmesh_query_rejected_total{kind=\"member\",member=\"Ada\",route=\"tasks\"} 0"
    ));
}

#[tokio::test]
async fn enforce_preflight_blocks_project_reads_before_service() {
    let calls = Arc::new(AtomicUsize::new(0));
    let service: Arc<dyn crate::ReadService> = Arc::new(CountingReadService {
        calls: Arc::new(AtomicUsize::new(0)),
    });
    let state = crate::AppState::new(service)
        .with_projects(Some(Arc::new(CountingProjectApi {
            calls: calls.clone(),
        })))
        .with_routes([crate::RouteGroup::Projects].into_iter().collect())
        .with_traffic(traffic_test_config(TrafficMode::Enforce));
    let app = crate::build_router(state);
    let (status, _) = call_router(&app, "/api/v4/projects", Some("member")).await;
    assert_eq!(status, StatusCode::OK);
    let (status, headers) = call_router(&app, "/api/v4/projects", Some("member")).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(headers.contains_key(header::RETRY_AFTER));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn enforce_preflight_blocks_read_only_mcp_before_dispatch() {
    let calls = Arc::new(AtomicUsize::new(0));
    let service: Arc<dyn crate::ReadService> = Arc::new(CountingReadService {
        calls: Arc::new(AtomicUsize::new(0)),
    });
    let state = crate::AppState::new(service)
        .with_mcp_service(Some(Arc::new(CountingMcp {
            calls: calls.clone(),
        })))
        .with_routes([crate::RouteGroup::Mcp].into_iter().collect())
        .with_traffic(traffic_test_config(TrafficMode::Enforce));
    let app = crate::build_router(state);
    let request = || {
        Request::builder()
            .method("POST")
            .uri("/mcp")
            .header(header::AUTHORIZATION, "Bearer planner")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"list_work","arguments":{"view":"tasks"}}}"#,
            ))
            .unwrap()
    };
    let first = app.clone().oneshot(request()).await.unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    let second = app.oneshot(request()).await.unwrap();
    assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(second.headers().contains_key(header::RETRY_AFTER));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn mcp_rbac_precedes_preflight_for_provers_but_planners_are_rate_limited() {
    let (prover_app, prover_calls, prover_traffic) = mcp_app();
    exhaust_member(&prover_traffic, &member_context("Ada", "prover"));
    let (status, payload) =
        call_mcp(&prover_app, "member", "list_work", json!({"view": "tasks"})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["error"]["code"], -32003);
    assert_eq!(payload["error"]["message"], "planner role required");
    assert_eq!(prover_calls.load(Ordering::SeqCst), 1);
    let mut metrics = String::new();
    prover_traffic.append_metrics(&mut metrics);
    assert!(metrics.contains(
        "proofmesh_query_rejected_total{kind=\"member\",member=\"Ada\",route=\"tasks\"} 0"
    ));

    let (planner_app, planner_calls, planner_traffic) = mcp_app();
    exhaust_member(&planner_traffic, &member_context("PlanA", "planner"));
    let (status, _) = call_mcp(
        &planner_app,
        "planner",
        "list_work",
        json!({"view": "tasks"}),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(planner_calls.load(Ordering::SeqCst), 0);

    let (status, payload) =
        call_mcp(&planner_app, "planner", "list_work", json!(["malformed"])).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["error"]["code"], -32602);
    assert_eq!(planner_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn observe_mode_keeps_invoking_exhausted_reads() {
    let (app, calls) = read_app(&[crate::RouteGroup::Tasks], TrafficMode::Observe);
    let (status, _) = call_router(&app, "/api/tasks", Some("member")).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call_router(&app, "/api/tasks", Some("member")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn auth_errors_precede_preflight_for_private_reads() {
    let (app, _) = read_app(
        &[crate::RouteGroup::ClusterLive, crate::RouteGroup::Tasks],
        TrafficMode::Enforce,
    );
    let (status, _) = call_router(&app, "/api/cluster/live?public=1", None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call_router(&app, "/api/tasks", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (app, _) = read_app(
        &[crate::RouteGroup::ClusterLive, crate::RouteGroup::Tasks],
        TrafficMode::Enforce,
    );
    let (status, _) = call_router(&app, "/api/verifiers", Some("verifier")).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call_router(&app, "/api/tasks", Some("verifier")).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn anonymous_live_and_project_reads_share_only_the_same_client_budget() {
    let (app, calls) = public_app(0);
    let a = "192.0.2.1:1000";
    let b = "192.0.2.2:2000";
    let projects = "/api/v4/projects";
    assert_eq!(public_read(&app, LIVE, a, &[]).await, StatusCode::OK);
    assert_eq!(
        public_read(&app, LIVE, a, &[]).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(public_read(&app, LIVE, b, &[]).await, StatusCode::OK);
    assert_eq!(
        public_read(&app, projects, a, &[]).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        public_read(&app, projects, "192.0.2.3:3000", &[]).await,
        StatusCode::OK
    );
    assert_eq!(
        public_read(&app, LIVE, "[::ffff:192.0.2.3]:3333", &[]).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(calls.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn changing_xff_cannot_rotate_a_direct_or_untrusted_peer_budget() {
    for (hops, peer) in [
        (0, "192.0.2.1:80"),
        (0, "127.0.0.1:80"),
        (1, "192.0.2.1:80"),
    ] {
        let (app, calls) = public_app(hops);
        assert_eq!(
            public_read(&app, LIVE, peer, &["203.0.113.1"]).await,
            StatusCode::OK
        );
        assert_eq!(
            public_read(&app, LIVE, peer, &["203.0.113.2"]).await,
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn trusted_loopback_proxy_isolates_clients_and_direct_collector() {
    let (app, calls) = public_app(1);
    let proxy = "127.0.0.1:9000";
    for (xff, expected) in [
        (vec!["192.0.2.1"], StatusCode::OK),
        (
            vec!["203.0.113.1", "192.0.2.1"],
            StatusCode::TOO_MANY_REQUESTS,
        ),
        (vec!["192.0.2.2"], StatusCode::OK),
        (vec!["bad"], StatusCode::OK),
        (vec!["127.0.0.1"], StatusCode::TOO_MANY_REQUESTS),
        (vec![], StatusCode::OK),
    ] {
        assert_eq!(
            public_read(&app, LIVE, proxy, &xff).await,
            expected,
            "{xff:?}"
        );
    }
    assert_eq!(
        public_read(&app, LIVE, "[::1]:8000", &[]).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(calls.load(Ordering::SeqCst), 4);
}

#[tokio::test]
async fn proxy_hops_count_from_right_across_multiple_xff_headers() {
    let (app, _) = public_app(2);
    let proxy = "[::1]:9000";
    let chain = &["203.0.113.9, ::ffff:192.0.2.10", "192.0.2.11"];
    assert_eq!(public_read(&app, LIVE, proxy, chain).await, StatusCode::OK);
    assert_eq!(
        public_read(&app, LIVE, "192.0.2.10:9001", &[]).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        public_read(&app, LIVE, proxy, &["192.0.2.10"]).await,
        StatusCode::OK
    );
    assert_eq!(
        public_read(&app, LIVE, proxy, &["192.0.2.11"]).await,
        StatusCode::TOO_MANY_REQUESTS
    );
}
