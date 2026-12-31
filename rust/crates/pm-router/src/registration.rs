use super::*;
use axum::extract::Request;
use axum::http::{header, HeaderValue, Method, Uri, Version};
use axum::response::{IntoResponse, Response};

mod retired_worker;

const RETIRED_ADAPTER_ROUTE_MESSAGE: &str = "This route has retired from pm-host. Use the standalone ProofMesh-Adapter-Goldbach service instead.";

async fn missing_route(request: Request) -> Response {
    let mut response = missing_route_error(request.method().clone(), request.uri()).into_response();
    if request.version() == Version::HTTP_11
        && request.method() == Method::POST
        && matches!(
            request.uri().path(),
            "/api/verifiers/heartbeat" | "/api/verifiers/jobs/claim"
        )
        && !retired_worker::finish_request(request.into_body()).await
    {
        response
            .headers_mut()
            .insert(header::CONNECTION, HeaderValue::from_static("close"));
    }
    response
}

/// Keep the existing 404 contract. The decision never depends on credentials,
/// query parameters or the contents of the discarded request.
fn missing_route_error(method: Method, uri: &Uri) -> ApiError {
    let message = match (method, uri.path()) {
        (Method::GET | Method::POST, "/api/github/join")
        | (Method::POST, "/api/invites/redeem") => {
            "Invite enrollment has retired. Sign in with GitHub at /account or use the v4 installer. Contact an administrator for role access."
        }
        (Method::POST, "/api/verifiers/heartbeat")
        | (Method::GET | Method::POST, "/api/verifiers/admission") => {
            "The built-in verifier has retired. Use the v4 installer for volunteer drafts or configure the independent ProofMesh-Verifier service for trusted workers."
        }
        (
            Method::GET | Method::HEAD,
            "/api/goldbach/sync-health"
            | "/api/goldbach/reflux-congestion"
            | "/api/goldbach/task-breaker",
        ) => RETIRED_ADAPTER_ROUTE_MESSAGE,
        (_, path) if path == "/api/admin/goldbach" || path.starts_with("/api/admin/goldbach/") => {
            RETIRED_ADAPTER_ROUTE_MESSAGE
        }
        (Method::GET | Method::HEAD, path)
            if path
                .strip_prefix("/api/tasks/")
                .and_then(|rest| rest.strip_suffix("/certificate"))
                .is_some_and(|task_id| !task_id.is_empty() && !task_id.contains('/')) =>
        {
            "Task certificate routes have retired from pm-host. Use the standalone ProofMesh-Adapter-Goldbach service instead."
        }
        (Method::GET | Method::HEAD, path)
            if path
                .strip_prefix("/api/tasks/")
                .and_then(|rest| rest.strip_suffix("/merged"))
                .is_some_and(|task_id| !task_id.is_empty() && !task_id.contains('/')) =>
        {
            "Task /merged route has retired. Use GET /api/tasks/{task_id}?include_proofs=1 (planner/admin) or MCP inspect_task(view='merged')."
        }
        (Method::GET | Method::HEAD, path)
            if path
                .strip_prefix("/api/tasks/")
                .and_then(|rest| rest.strip_suffix("/verifications"))
                .is_some_and(|task_id| !task_id.is_empty() && !task_id.contains('/')) =>
        {
            "Task /verifications route has retired. Use GET /api/tasks/{task_id}/credits or GET /api/cluster/live instead."
        }
        (Method::GET | Method::HEAD | Method::POST, path)
            if path
                .strip_prefix("/api/tasks/")
                .and_then(|rest| rest.strip_suffix("/explorations"))
                .is_some_and(|task_id| !task_id.is_empty() && !task_id.contains('/'))
                || path == "/api/admin/explorations"
                || path.starts_with("/api/admin/explorations/") =>
        {
            "Exploration routes have retired in v4. Use /api/projects research workbenches instead."
        }
        _ => return ApiError::not_found("route_not_taken_over"),
    };
    ApiError::not_found("route_retired").with_message(message)
}

/// Builds the router for the configured route set.
pub fn build_router(state: AppState) -> Router {
    let routes = state.routes().clone();
    let mut app = Router::new()
        .nest(
            RouteGroup::Projects.path(),
            routes::projects::router(routes.contains(&RouteGroup::Projects)),
        )
        .route(
            "/auth/github/start",
            axum::routing::get(routes::github::start),
        )
        .route(
            "/auth/github/callback",
            axum::routing::get(routes::github::callback),
        )
        .route(
            "/auth/github/session",
            axum::routing::get(routes::github::session),
        )
        .route(
            "/auth/github/logout",
            axum::routing::post(routes::github::logout),
        );
    app = app.route(
        "/auth/github/account",
        axum::routing::get(routes::github::account_get).post(routes::github::account),
    );
    if state.web.is_some() {
        app = app
            .route(
                "/auth/github/device/start",
                axum::routing::post(routes::github::device_start),
            )
            .route(
                "/auth/github/device/poll",
                axum::routing::post(routes::github::device_poll),
            );
    }
    if routes.contains(&RouteGroup::Runtime) {
        for (path, target) in [
            ("/install.sh", "/client/v3/install.sh"),
            ("/install.ps1", "/client/v3/install.ps1"),
        ] {
            app = app.route(
                path,
                axum::routing::get(
                    move || async move { axum::response::Redirect::temporary(target) },
                ),
            );
        }
    }
    if routes.contains(&RouteGroup::Health) {
        app = app.route(
            RouteGroup::Health.path(),
            read_route!(routes::health::handler),
        );
    }
    if routes.contains(&RouteGroup::Runtime) {
        app = app
            .route(
                RouteGroup::Runtime.path(),
                read_route!(routes::runtime::handler),
            )
            .route(
                "/api/web/bootstrap",
                read_route!(routes::runtime::web_bootstrap),
            )
            .route(
                "/api/rewards/incentive-policy",
                read_route!(routes::runtime::incentive_policy),
            );
    }
    if routes.contains(&RouteGroup::ClusterLive) {
        app = app
            .route(
                RouteGroup::ClusterLive.path(),
                read_route!(routes::live::cluster_live),
            )
            .route("/api/leaderboard", read_route!(routes::live::leaderboard))
            .route("/api/verifiers", read_route!(routes::live::verifiers_pool))
            .route("/api/dispatch/queue", read_route!(routes::dispatch::queue));
    }
    if routes.contains(&RouteGroup::ModelsTiers) {
        app = app.route(
            RouteGroup::ModelsTiers.path(),
            read_route!(routes::live::models_tiers),
        );
    }
    if routes.contains(&RouteGroup::SiteNotices) {
        app = app
            .route(
                RouteGroup::SiteNotices.path(),
                read_route!(routes::live::site_notices),
            )
            .route("/api/notices", read_route!(routes::live::agent_notices));
    }
    let has_tasks_read = routes.contains(&RouteGroup::Tasks);
    let has_planner = routes.contains(&RouteGroup::Planner);
    if has_tasks_read && has_planner {
        app = app.route(
            "/api/tasks",
            any(
                |state: axum::extract::State<AppState>, request: axum::extract::Request| async move {
                    if request.method() == axum::http::Method::GET
                        || request.method() == axum::http::Method::HEAD
                    {
                        routes::tasks::handler(state, request).await
                    } else if request.method() == axum::http::Method::POST {
                        routes::planner::create_task(state, request).await
                    } else {
                        crate::route_not_taken_over()
                    }
                },
            ),
        );
    } else if has_tasks_read {
        app = app.route("/api/tasks", read_route!(routes::tasks::handler));
    } else if has_planner {
        app = app.route("/api/tasks", post_route!(routes::planner::create_task));
    }
    if has_tasks_read {
        app = app
            .route(
                "/api/tasks/{task_id}",
                read_route_with_path!(routes::tasks::overview),
            )
            .route(
                "/api/tasks/{task_id}/tree",
                read_route_with_path!(routes::tasks::tree),
            )
            .route(
                "/api/tasks/{task_id}/nodes",
                read_route_with_path!(routes::tasks::nodes),
            )
            .route(
                "/api/tasks/{task_id}/nodes/{node_id}/path",
                axum::routing::get(routes::tasks::node_path),
            )
            .route(
                "/api/tasks/{task_id}/nodes/{node_id}",
                axum::routing::get(routes::tasks::node_detail),
            )
            .route(
                "/api/tasks/{task_id}/notes",
                read_route_with_path!(routes::tasks::notes),
            );
    }
    if routes.contains(&RouteGroup::Metrics) {
        app = app.route(
            RouteGroup::Metrics.path(),
            read_route!(routes::metrics::handler),
        );
    }
    if routes.contains(&RouteGroup::Mcp) {
        app = app
            .route("/mcp", any(routes::mcp::mcp_handler))
            .route(
                "/api/verification-jobs",
                post_route!(routes::mcp::enqueue_verification_job),
            )
            .route(
                "/api/verification-jobs/{job_id}",
                read_route_with_path!(routes::mcp::get_verification_job),
            );
    }
    if has_planner {
        app = app
            .route(
                "/api/tasks/{task_id}/policy",
                post_route_with_path!(routes::planner::update_task_policy),
            )
            .route(
                "/api/v4/tasks/{task_id}/policy",
                post_route_with_path!(routes::planner::update_task_policy),
            )
            .route(
                "/api/tasks/{task_id}/nodes/{node_id}/guidance",
                post_route_with_pair!(routes::planner::set_node_guidance),
            )
            .route(
                "/api/tasks/{task_id}/nodes/{node_id}/routing",
                post_route_with_pair!(routes::planner::set_node_routing),
            )
            .route(
                "/api/tasks/{task_id}/nodes/{node_id}/release",
                post_route_with_pair!(routes::planner::force_release_node),
            )
            .route(
                "/api/tasks/{task_id}/nodes/{node_id}/review-count-counterexample",
                post_route_with_pair!(routes::planner::review_count_counterexample),
            )
            .route(
                "/api/tasks/{task_id}/proposals",
                read_route_with_path!(routes::proposals::list),
            )
            .route(
                "/api/tasks/{task_id}/proposals/{proposal_id}/review",
                post_route_with_pair!(routes::proposals::review),
            )
            .route(
                "/api/tasks/{task_id}/credits",
                read_route_with_path!(routes::planner::task_credits),
            );
    }
    if routes.contains(&RouteGroup::ProverAgents) || state.web.is_some() {
        app = app
            .route("/api/me/tokens", any(routes::account::me_tokens))
            .route(
                "/api/me/tokens/{token_id}/revoke",
                any(routes::account::me_token_revoke),
            );
    }
    if routes.contains(&RouteGroup::ProverAgents) {
        app = app
            .route("/api/me/agents", any(routes::account::me_agents))
            .route(
                "/api/me/agents/attach",
                any(routes::account::me_agents_attach),
            )
            .route(
                "/api/me/agents/revoke",
                any(routes::account::me_agents_revoke),
            )
            .route(
                "/api/me/agents/heartbeat",
                any(routes::account::me_agents_heartbeat),
            )
            .route(
                "/api/me/agents/disconnect",
                any(routes::account::me_agents_disconnect),
            );
    }
    if routes.contains(&RouteGroup::AdminControl) {
        app = app
            .route(
                "/api/admin/github",
                axum::routing::post(routes::github::manage),
            )
            .route("/api/admin/tokens", any(routes::account::admin_tokens))
            .route(
                "/api/admin/nodes/{node_id}",
                any(routes::account::admin_node),
            )
            .route(
                "/api/admin/nodes/{node_id}/contributor",
                any(routes::account::admin_node_contributor),
            )
            .route(
                "/api/admin/tokens/{token_id}/revoke",
                any(routes::account::admin_token_revoke),
            )
            .route(
                "/api/admin/tokens/{token_id}/trust",
                any(routes::account::admin_token_trust),
            )
            .route("/api/admin/notices", any(routes::account::admin_notices))
            .route(
                "/api/admin/notices/revoke",
                any(routes::account::admin_notices_revoke),
            )
            .route(
                "/api/admin/maintenance",
                any(routes::account::admin_maintenance),
            )
            .route(
                "/api/admin/overview",
                read_route!(routes::account::admin_overview),
            )
            .route("/api/admin/settings", any(routes::account::admin_settings))
            .route(
                "/api/admin/model-tiers",
                read_route!(routes::model_tiers::admin_model_tiers),
            )
            .route(
                "/api/admin/model-tiers/{model_id}",
                any(routes::model_tiers::admin_model_tier),
            );
    }
    if state.points().and_then(|rt| rt.pmev_token()).is_some() {
        app = app.route(
            "/internal/verifiers/settle-window",
            post_route!(routes::settlement::settle_window),
        );
    }
    if state.verifier_quarantine_token().is_some() {
        app = app.route(
            "/internal/verifiers/quarantine",
            post_route!(routes::account::internal_verifier_quarantine),
        );
        if state.formal_compute.is_some() {
            app = app
                .route(
                    "/api/internal/verifiers/formal/permit",
                    post_route!(routes::formal_compute::permit),
                )
                .route(
                    "/api/internal/verifiers/formal/decide",
                    post_route!(routes::formal_compute::decide),
                );
        }
    }
    if state.multi_merge().is_some() {
        app = app
            .route(
                "/internal/multi-merge/tasks",
                read_route!(routes::multi_merge::list_tasks),
            )
            .route(
                "/internal/multi-merge/tasks/{task_id}/export",
                read_route_with_path!(routes::multi_merge::export_task),
            )
            .route(
                "/internal/multi-merge/tasks/{task_id}/settle",
                post_route_with_path!(routes::multi_merge::settle_task),
            );
    }

    let middleware_state = state.clone();
    app.fallback(missing_route)
        .layer(from_fn_with_state(
            middleware_state,
            middleware::request_context,
        ))
        .with_state(state)
}
