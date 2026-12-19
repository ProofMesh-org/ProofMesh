use super::*;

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
        axum::routing::get(routes::github::session).post(routes::auth::account),
    );
    if state.flags.open_registration.is_some() {
        app = app.route(
            "/api/github/join",
            axum::routing::get(routes::account::join_policy).post(routes::account::join_github),
        );
    }
    if routes.contains(&RouteGroup::Health) {
        app = app.route(
            RouteGroup::Health.path(),
            read_route!(routes::health::handler),
        );
    }
    if routes.contains(&RouteGroup::Runtime) {
        app = app.route(
            RouteGroup::Runtime.path(),
            read_route!(routes::runtime::handler),
        );
    }
    if routes.contains(&RouteGroup::ClusterLive) {
        app = app
            .route(
                RouteGroup::ClusterLive.path(),
                read_route!(routes::live::cluster_live),
            )
            .route("/api/leaderboard", read_route!(routes::live::leaderboard))
            .route("/api/dispatch/queue", read_route!(routes::dispatch::queue));
    }
    if routes.contains(&RouteGroup::Patrol) {
        app = app
            .route(
                "/api/patrol/candidates",
                read_route!(routes::patrol::candidates),
            )
            .route("/api/patrol/digest", read_route!(routes::patrol::digest))
            .route(
                "/api/patrol/candidates/review",
                post_route!(routes::patrol::review),
            )
            .route("/api/patrol/run", post_route!(routes::patrol::run));
    }
    if routes.contains(&RouteGroup::SyncHealth) {
        app = app.route(
            "/api/goldbach/sync-health",
            read_route!(routes::sync::health),
        );
    }
    if routes.contains(&RouteGroup::RefluxCongestion) {
        app = app.route(
            "/api/goldbach/reflux-congestion",
            read_route!(routes::reflux::congestion),
        );
    }
    if routes.contains(&RouteGroup::TaskBreaker) {
        app = app.route(
            "/api/goldbach/task-breaker",
            read_route!(routes::task_breaker::snapshot),
        );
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
                        crate::fallback::proxy(state, request).await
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
    if routes.contains(&RouteGroup::Verifiers) {
        app = app
            .route(
                "/api/verifiers/heartbeat",
                post_route!(routes::verifiers::heartbeat),
            )
            .route(
                "/api/verifiers/jobs/claim",
                post_route!(routes::verifiers::claim_job),
            )
            .route(
                "/api/verifiers/jobs/{job_id}/heartbeat",
                post_route_with_path!(routes::verifiers::heartbeat_job),
            )
            .route(
                "/api/verifiers/jobs/{job_id}/complete",
                post_route_with_path!(routes::verifiers::complete_job),
            )
            .route(
                "/api/verifiers/builds/claim",
                post_route!(routes::verifiers::claim_build),
            )
            .route(
                "/api/verifiers/builds/{build_key}/heartbeat",
                post_route_with_path!(routes::verifiers::heartbeat_build),
            )
            .route(
                "/api/verifiers/builds/{build_key}/complete",
                post_route_with_path!(routes::verifiers::complete_build),
            )
            .route(
                "/api/verifiers/certificates/claim",
                post_route!(routes::verifiers::claim_certificate),
            )
            .route(
                "/api/verifiers/certificates/{task_id}/heartbeat",
                post_route_with_path!(routes::verifiers::heartbeat_certificate),
            )
            .route(
                "/api/verifiers/certificates/{task_id}/complete",
                post_route_with_path!(routes::verifiers::complete_certificate),
            )
            .route(
                "/api/admin/verifiers/cooldown",
                post_route!(routes::verifiers::set_cooldown),
            )
            .route(
                "/api/admin/verifiers/health-events",
                read_route!(routes::verifiers::list_health_events),
            );
    }
    if routes.contains(&RouteGroup::Mcp) {
        app = app
            .route("/mcp", any(routes::mcp::mcp_handler))
            .route(
                "/.well-known/oauth-protected-resource",
                axum::routing::get(routes::oauth::protected_resource),
            )
            .route(
                "/.well-known/oauth-protected-resource/mcp",
                axum::routing::get(routes::oauth::protected_resource),
            )
            .route(
                "/.well-known/oauth-authorization-server",
                axum::routing::get(routes::oauth::authorization_server),
            )
            .route(
                "/oauth/register",
                axum::routing::post(routes::oauth::register),
            )
            .route(
                "/oauth/authorize",
                axum::routing::get(routes::oauth::authorize).post(routes::oauth::authorize_post),
            )
            .route("/oauth/token", axum::routing::post(routes::oauth::token))
            .route("/oauth/revoke", axum::routing::post(routes::oauth::revoke))
            .route(
                "/api/me/oauth-tokens",
                axum::routing::get(routes::oauth::list_tokens),
            )
            .route(
                "/api/me/oauth-tokens/{id}",
                axum::routing::delete(routes::oauth::delete_token),
            )
            .route(
                "/api/verification-jobs",
                post_route!(routes::mcp::enqueue_verification_job),
            )
            .route(
                "/api/verification-jobs/{job_id}",
                read_route_with_path!(routes::mcp::get_verification_job),
            )
            .route(
                "/api/toolkit/search",
                read_route!(routes::mcp::toolkit_search),
            );
    }
    if has_planner {
        app = app
            .route(
                "/api/tasks/{task_id}/policy",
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
                "/api/admin/goldbach/catalogue",
                any(|state: axum::extract::State<AppState>, request: axum::extract::Request| async move {
                    match *request.method() {
                        axum::http::Method::GET => routes::planner::catalogue_get(state, request).await,
                        axum::http::Method::POST => routes::planner::catalogue_create(state, request).await,
                        _ => crate::fallback::proxy(state, request).await,
                    }
                }),
            )
            .route(
                "/api/admin/goldbach/catalogue/{task_id}",
                post_route_with_path!(routes::planner::catalogue_policy),
            )
            .route(
                "/api/admin/goldbach",
                read_route!(routes::planner::gateway_plan),
            )
            .route(
                "/api/admin/goldbach/{gap}",
                read_route_with_path!(routes::planner::gateway_gap),
            )
            .route(
                "/api/admin/goldbach/report",
                post_route!(routes::planner::gateway_report),
            )
            .route(
                "/api/tasks/{task_id}/credits",
                read_route_with_path!(routes::planner::task_credits),
            )
            .route(
                "/api/tasks/{task_id}/certificate",
                read_route_with_path!(routes::planner::task_certificate),
            );
    }
    if routes.contains(&RouteGroup::Invites) {
        app = app.route("/api/invites/redeem", any(routes::account::redeem_invite));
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
                axum::routing::post(routes::auth::manage),
            )
            .route("/api/admin/invites", any(routes::account::admin_invites))
            .route(
                "/api/admin/invites/{invite_id}/revoke",
                any(routes::account::admin_invite_revoke),
            )
            .route(
                "/api/admin/github/promote-verifier",
                any(routes::account::promote_github_verifier),
            )
            .route("/api/admin/tokens", any(routes::account::admin_tokens))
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
            .route("/api/admin/settings", any(routes::account::admin_settings));
    }
    if routes.contains(&RouteGroup::GitHubDevice) {
        app = app
            .route(
                "/auth/github/device/start",
                post_route!(routes::auth::device_start),
            )
            .route(
                "/auth/github/device/poll",
                post_route!(routes::auth::device_poll),
            )
            .route(
                "/auth/github/device/activate",
                post_route!(routes::auth::device_activate),
            );
    }

    let middleware_state = state.clone();
    app.fallback(fallback::proxy)
        .layer(from_fn_with_state(
            middleware_state,
            middleware::request_context,
        ))
        .with_state(state)
}
