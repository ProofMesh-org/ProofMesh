//! Wave 2 (`PR-W2-04` / `PR-W2-05`) router contract tests:
//! - Retired `GET /api/tasks/{id}/certificate` -> `404 route_retired`
//! - `GET /api/admin/goldbach/{gap}?submit_format=kproof` -> `400` after auth
//! - `POST /mcp` emits `X-ProofMesh-Tools-Hash` header
//! - `GET /api/v4/projects/{project}/roster` requires host admin (`SEAM-05`)
//! - `POST /api/v4/projects/{project}/settlements` requires host admin + CSRF and returns `no-store`

use super::*;
use pm_domain::projects::{ProjectAction, ProjectPage};
use pm_service::projects::ProjectApi;
use std::sync::Arc;

struct StubProjects;

#[async_trait::async_trait]
impl ProjectApi for StubProjects {
    async fn list_projects(
        &self,
        _auth: &AuthContext,
        _page: ProjectPage,
    ) -> Result<Value, DomainError> {
        Ok(json!({"projects": []}))
    }

    async fn execute(
        &self,
        _auth: &AuthContext,
        project: &str,
        action: ProjectAction,
    ) -> Result<Value, DomainError> {
        if project == "missing" {
            return Err(DomainError::NotFound("project_resource_not_found".into()));
        }
        match action {
            ProjectAction::Roster => Ok(json!({
                "project_id": project,
                "members": [{"member_id": "Ada", "github_id": 42, "login": "ada"}]
            })),
            ProjectAction::RecordSettlement(ev) => Ok(json!({
                "event_id": ev.event_id,
                "idempotency_key": ev.idempotency_key,
                "deduplicated": false
            })),
            _ => Ok(json!({"ok": true})),
        }
    }
}

fn app_with_all_w2_surfaces() -> Router {
    let mut routes = RouteGroup::STANDARD_CORE
        .into_iter()
        .collect::<BTreeSet<_>>();
    routes.insert(RouteGroup::AdminControl);
    routes.insert(RouteGroup::Projects);
    let state = AppState::new(Arc::new(StubService {
        runtime_result: Ok(runtime_info()),
        live_error: None,
    }))
    .with_routes(routes)
    .with_mcp_service(Some(Arc::new(StubMcp)))
    .with_planner_service(Some(Arc::new(StubPlanner)))
    .with_projects(Some(Arc::new(StubProjects)));
    build_router(state)
}

#[tokio::test]
async fn retired_certificate_and_goldbach_admin_routes_return_404_route_retired() {
    let app = app_with_all_w2_surfaces();

    // GET /api/tasks/{id}/certificate -> 404 route_retired (Cutover-2B)
    let (status, _, bytes) = call(
        app.clone(),
        Request::builder()
            .uri("/api/tasks/L-demo/certificate")
            .header(header::AUTHORIZATION, "Bearer admin")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let body = json(&bytes);
    assert_eq!(body["error"], "route_retired");
    assert!(body["message"]
        .as_str()
        .unwrap_or_default()
        .contains("ProofMesh-Adapter-Goldbach"));

    // Legacy /api/admin/goldbach/* routes are also retired in Cutover-2B without inspecting credentials/queries.
    for req in [
        Request::builder()
            .uri("/api/admin/goldbach/L-demo?submit_format=kproof")
            .body(Body::empty())
            .unwrap(),
        Request::builder()
            .uri("/api/admin/goldbach/L-demo?submit_format=kproof")
            .header(header::AUTHORIZATION, "Bearer admin")
            .body(Body::empty())
            .unwrap(),
    ] {
        let (status, _, bytes) = call(app.clone(), req).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let body = json(&bytes);
        assert_eq!(body["error"], "route_retired");
        assert!(body["message"]
            .as_str()
            .unwrap_or_default()
            .contains("ProofMesh-Adapter-Goldbach"));
    }
}

#[tokio::test]
async fn mcp_responses_emit_x_proofmesh_tools_hash_header() {
    let app = app_with_all_w2_surfaces();
    let expected_hash =
        pm_service::mcp::McpSession::from_auth(context(Some("Ada"), "prover")).tools_hash();

    // Standard JSON-RPC call.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::AUTHORIZATION, "Bearer member")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        header_text(resp.headers(), "x-proofmesh-version"),
        HOST_VERSION
    );
    assert_eq!(
        header_text(resp.headers(), "x-proofmesh-tools-hash"),
        expected_hash
    );

    // Notification (202 Accepted) also carries X-ProofMesh-Tools-Hash.
    let notif = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::AUTHORIZATION, "Bearer member")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"jsonrpc":"2.0","method":"notifications/initialized"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(notif.status(), StatusCode::ACCEPTED);
    assert_eq!(
        header_text(notif.headers(), "x-proofmesh-tools-hash"),
        expected_hash
    );

    // Parse error (400) for authenticated session also carries X-ProofMesh-Tools-Hash.
    let bad = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::AUTHORIZATION, "Bearer member")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{not-json"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        header_text(bad.headers(), "x-proofmesh-tools-hash"),
        expected_hash
    );
}

#[tokio::test]
async fn project_roster_and_settlements_enforce_auth_and_no_store_headers() {
    let app = app_with_all_w2_surfaces();

    // Anonymous roster request is rejected (never leaks GitHub IDs/logins).
    let anon = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v4/projects/demo/roster")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(anon.status(), StatusCode::UNAUTHORIZED);

    // Non-admin member & non-admin named planner receive `403 admin_required` on roster.
    for token in ["member", "named-planner"] {
        let (status, _, bytes) = call(
            app.clone(),
            Request::builder()
                .uri("/api/v4/projects/demo/roster")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "token {token} must be forbidden on roster"
        );
        assert_eq!(json(&bytes)["error"], "admin_required");
    }

    // Instance-scoped token is rejected (403) on roster.
    let (inst_status, _, _) = call(
        app.clone(),
        Request::builder()
            .uri("/api/v4/projects/demo/roster")
            .header(header::AUTHORIZATION, "Bearer prover-instance")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(inst_status, StatusCode::FORBIDDEN);

    // Query parameters are rejected on roster even for host admins.
    let bad_query = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v4/projects/demo/roster?extra=1")
                .header(header::AUTHORIZATION, "Bearer admin")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_query.status(), StatusCode::BAD_REQUEST);

    // Unknown project returns 404 for host admin.
    let missing_roster = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v4/projects/missing/roster")
                .header(header::AUTHORIZATION, "Bearer admin")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing_roster.status(), StatusCode::NOT_FOUND);

    // Both named host admin (`admin`) and unnamed host-admin token (`planner`)
    // succeed with `Cache-Control: no-store` & `Vary: Authorization, Cookie`.
    for token in ["admin", "planner"] {
        let ok_roster = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v4/projects/demo/roster")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            ok_roster.status(),
            StatusCode::OK,
            "host admin token {token} must succeed on roster"
        );
        assert_eq!(
            header_text(ok_roster.headers(), "cache-control"),
            "no-store"
        );
        assert_eq!(
            header_text(ok_roster.headers(), "vary"),
            "Authorization, Cookie"
        );
    }

    // POST /settlements rejects anonymous, non-admin members/planners, instance
    // tokens, cross-origin CSRF, and query parameters; accepts host admins.
    let ev = json!({
        "event_id": "evt-1",
        "source": "problem_pass",
        "member_id": "Ada",
        "subject": "goldbach:L-demo",
        "points": 10.0,
        "reversal_of": null,
        "idempotency_key": "goldbach:sub-1:settle:Ada",
        "created_at": 100.0
    });
    let anon_settle = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v4/projects/demo/settlements")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(ev.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(anon_settle.status(), StatusCode::UNAUTHORIZED);

    for token in ["member", "named-planner"] {
        let (status, _, bytes) = call(
            app.clone(),
            Request::builder()
                .method("POST")
                .uri("/api/v4/projects/demo/settlements")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(ev.to_string()))
                .unwrap(),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "token {token} must be forbidden on settlements"
        );
        assert_eq!(json(&bytes)["error"], "admin_required");
    }

    let (inst_settle_status, _, _) = call(
        app.clone(),
        Request::builder()
            .method("POST")
            .uri("/api/v4/projects/demo/settlements")
            .header(header::AUTHORIZATION, "Bearer prover-instance")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(ev.to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(inst_settle_status, StatusCode::FORBIDDEN);

    let (csrf_status, _, _) = call(
        app.clone(),
        Request::builder()
            .method("POST")
            .uri("/api/v4/projects/demo/settlements")
            .header(header::AUTHORIZATION, "Bearer admin")
            .header(header::ORIGIN, "https://evil.example")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(ev.to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(csrf_status, StatusCode::FORBIDDEN);

    let (bad_settle_query, _, _) = call(
        app.clone(),
        Request::builder()
            .method("POST")
            .uri("/api/v4/projects/demo/settlements?extra=1")
            .header(header::AUTHORIZATION, "Bearer admin")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(ev.to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(bad_settle_query, StatusCode::BAD_REQUEST);

    for token in ["admin", "planner"] {
        let (ok_status, ok_headers, ok_bytes) = call(
            app.clone(),
            Request::builder()
                .method("POST")
                .uri("/api/v4/projects/demo/settlements")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(ev.to_string()))
                .unwrap(),
        )
        .await;
        assert_eq!(
            ok_status,
            StatusCode::OK,
            "host admin token {token} must succeed on settlements"
        );
        assert_eq!(header_text(&ok_headers, "cache-control"), "no-store");
        let settle_body = json(&ok_bytes);
        assert_eq!(settle_body["event_id"], "evt-1");
        assert_eq!(settle_body["deduplicated"], false);
    }
}
