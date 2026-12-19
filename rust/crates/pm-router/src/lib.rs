//! HTTP/MCP router layer (`pm-router`) for the ProofMesh Rust Host.
//!
//! Strictly forbidden from depending on `pm-data`, `sqlx`, or `reqwest`; every
//! request flows through `pm_service` (directly or via the [`ReadService`]
//! boundary), and disabled or unknown routes answer `404 route_not_taken_over`.

mod error;
mod extract;
mod live_response;
mod middleware;
mod routes;
mod service;
mod traffic;
pub use traffic::{TrafficConfig, TrafficMode};

pub use error::ApiError;
pub use extract::{
    bearer_token, cookie_value, credentials, etag_matches, if_none_match, now_seconds, parse_pairs,
    query_value, query_value_first, session_cookie, weak_etag,
};
pub use live_response::LiveResponse;
pub use middleware::RouterTelemetry;
pub use pm_service::oauth::OAuthManager;
pub use routes::endpoint_directory;
pub use service::{
    AccountControlService, DeviceFlowControlService, McpControlService, MetricsService,
    PlannerControlService, ReadService, SettingsControlService, UnwiredAccountControlService,
    UnwiredDeviceFlowService, VerifierControlService,
};

use std::collections::BTreeSet;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use axum::middleware::from_fn_with_state;
use axum::routing::any;
use axum::Router;

/// Deadline applied to every request unless the host overrides it.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Default presence window used by the live dashboard.
///
/// Mirrors Python `service.get_cluster_live(online_window_seconds=300)`; the
/// `90s` figure is the worker-stale threshold and must not drive presence.
pub const DEFAULT_ONLINE_WINDOW_SECONDS: f64 = 300.0;

/// Runtime flags the Python Host derives from its own configuration.
///
/// The Rust Host cannot infer these before the service layer exposes them, so
/// they are configured explicitly instead of being hard-coded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RuntimeFlags {
    pub metacognition: bool,
    pub client_artifacts_hosted: bool,
    /// None means that GitHub sessions are not supported by this Host.
    pub open_registration: Option<bool>,
}

/// Route groups the Rust Host can take over from the Python Host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RouteGroup {
    Health,
    Runtime,
    ClusterLive,
    ModelsTiers,
    SiteNotices,
    Tasks,
    /// Phase 4 opt-in: `POST /api/invites/redeem`.
    Invites,
    /// Phase 4 opt-in: `/api/me/agents` and sub-routes.
    ProverAgents,
    /// Phase 4 opt-in: `/api/admin/{invites,tokens,notices,maintenance,settings}`.
    AdminControl,
    /// Phase 4 opt-in (#416 E): GitHub device flow — `/auth/github/device/*`.
    GitHubDevice,
    /// Result patrol slice (#642): `/api/patrol/*` queue, digest and the
    /// planner-gated review/run writes.
    Patrol,
    /// Goldbach sync-health slice (#726): `GET /api/goldbach/sync-health`,
    /// the read-only discovery snapshot written by the background loop.
    SyncHealth,
    /// Goldbach reflux congestion slice (#726):
    /// `GET /api/goldbach/reflux-congestion`, the read-only takeover list
    /// written by the background congestion loop.
    RefluxCongestion,
    /// Goldbach task-breaker slice (#726):
    /// `GET /api/goldbach/task-breaker`, the read-only breaker snapshot and
    /// paused-population view.
    TaskBreaker,
    Metrics,
    Verifiers,
    Mcp,
    Planner,
    /// Project-scoped collaboration pilot, opt-in only.
    Projects,
}

impl RouteGroup {
    /// Phase 1 read-only route groups enabled by default when `PROOFMESH_RUST_ROUTES`
    /// is unset. Phase 2-4 write routes stay opt-in for staged cutover.
    pub const PHASE_ONE: [Self; 6] = [
        Self::Health,
        Self::Runtime,
        Self::ClusterLive,
        Self::ModelsTiers,
        Self::SiteNotices,
        Self::Tasks,
    ];

    /// Every route group wired in this build (Phase 1 reads, Phase 2 `/metrics` &
    /// verifiers, Phase 3 `/mcp` & verification jobs, Phase 4 Planner writes,
    /// the #642 patrol slice, the #726 sync-health slice and the project pilot).
    pub const ALL: [Self; 19] = [
        Self::Health,
        Self::Runtime,
        Self::ClusterLive,
        Self::ModelsTiers,
        Self::SiteNotices,
        Self::Tasks,
        Self::Metrics,
        Self::Verifiers,
        Self::Mcp,
        Self::Planner,
        Self::Invites,
        Self::ProverAgents,
        Self::AdminControl,
        Self::GitHubDevice,
        Self::Patrol,
        Self::SyncHealth,
        Self::RefluxCongestion,
        Self::TaskBreaker,
        Self::Projects,
    ];

    pub const PHASE_FOUR: [Self; 3] = [Self::Invites, Self::ProverAgents, Self::AdminControl];

    /// Primary path owned by this route group.
    pub fn path(self) -> &'static str {
        match self {
            Self::Health => "/api/health",
            Self::Runtime => "/api/runtime",
            Self::ClusterLive => "/api/cluster/live",
            Self::ModelsTiers => "/api/models/tiers",
            Self::SiteNotices => "/api/site-notices",
            Self::Tasks => "/api/tasks",
            Self::Invites => "/api/invites/redeem",
            Self::ProverAgents => "/api/me/agents",
            Self::AdminControl => "/api/admin/invites",
            Self::GitHubDevice => "/auth/github/device/start",
            Self::Patrol => "/api/patrol/candidates",
            Self::SyncHealth => "/api/goldbach/sync-health",
            Self::RefluxCongestion => "/api/goldbach/reflux-congestion",
            Self::TaskBreaker => "/api/goldbach/task-breaker",
            Self::Metrics => "/metrics",
            Self::Verifiers => "/api/verifiers/heartbeat",
            Self::Mcp => "/mcp",
            Self::Planner => "/api/tasks",
            Self::Projects => "/api/v4/projects",
        }
    }

    /// Configuration token for this route group, matching
    /// `PROOFMESH_RUST_ROUTES`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Health => "health",
            Self::Runtime => "runtime",
            Self::ClusterLive => "live",
            Self::ModelsTiers => "tiers",
            Self::SiteNotices => "notices",
            Self::Tasks => "tasks",
            Self::Invites => "invites",
            Self::ProverAgents => "agents",
            Self::AdminControl => "admin-control",
            Self::GitHubDevice => "github-device",
            Self::Patrol => "patrol",
            Self::SyncHealth => "sync-health",
            Self::RefluxCongestion => "reflux-congestion",
            Self::TaskBreaker => "task-breaker",
            Self::Metrics => "metrics",
            Self::Verifiers => "verifiers",
            Self::Mcp => "mcp",
            Self::Planner => "planner",
            Self::Projects => "projects",
        }
    }

    /// Parses a configuration token.
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim() {
            "health" => Ok(Self::Health),
            "runtime" => Ok(Self::Runtime),
            "live" => Ok(Self::ClusterLive),
            "tiers" | "models-tiers" => Ok(Self::ModelsTiers),
            "notices" | "site-notices" => Ok(Self::SiteNotices),
            "tasks" => Ok(Self::Tasks),
            "invites" => Ok(Self::Invites),
            "agents" | "me-agents" => Ok(Self::ProverAgents),
            "admin-control" | "admin" => Ok(Self::AdminControl),
            "github-device" | "auth-device" | "device" => Ok(Self::GitHubDevice),
            "patrol" => Ok(Self::Patrol),
            "sync-health" | "goldbach-sync" => Ok(Self::SyncHealth),
            "reflux-congestion" | "goldbach-reflux" => Ok(Self::RefluxCongestion),
            "task-breaker" | "goldbach-breaker" => Ok(Self::TaskBreaker),
            "metrics" => Ok(Self::Metrics),
            "verifiers" => Ok(Self::Verifiers),
            "mcp" => Ok(Self::Mcp),
            "planner" => Ok(Self::Planner),
            "projects" => Ok(Self::Projects),
            other => Err(format!("unknown route group {other:?}")),
        }
    }
}

impl std::str::FromStr for RouteGroup {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

impl std::fmt::Display for RouteGroup {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Route groups that have a real handler in this build.
///
/// Single source of truth shared by `build_router` and the `pm-host`
/// configuration check, so a group cannot be "declared but unwired".
pub const WIRED_GROUPS: [RouteGroup; 19] = RouteGroup::ALL;

mod state;
pub use state::AppState;

pub(crate) fn route_not_taken_over() -> axum::response::Response {
    axum::response::IntoResponse::into_response(ApiError::not_found("route_not_taken_over"))
}

/// Registered read routes answer `404 route_not_taken_over` for unregistered methods
/// rather than Axum's `405` before entering the router fallback.
macro_rules! read_route {
    ($handler:path) => {
        any(
            move |state: axum::extract::State<AppState>,
                  request: axum::extract::Request| async move {
                if request.method() == axum::http::Method::GET
                    || request.method() == axum::http::Method::HEAD
                {
                    $handler(state, request).await
                } else {
                    crate::route_not_taken_over()
                }
            },
        )
    };
}

/// Registered write routes answer `404 route_not_taken_over` for non-`POST` methods
/// rather than Axum's `405` before entering the router fallback.
macro_rules! post_route {
    ($handler:path) => {
        any(
            move |state: axum::extract::State<AppState>,
                  request: axum::extract::Request| async move {
                if request.method() == axum::http::Method::POST {
                    $handler(state, request).await
                } else {
                    crate::route_not_taken_over()
                }
            },
        )
    };
}

macro_rules! post_route_with_path {
    ($handler:path) => {
        any(
            move |state: axum::extract::State<AppState>,
                  path: axum::extract::Path<String>,
                  request: axum::extract::Request| async move {
                if request.method() == axum::http::Method::POST {
                    $handler(state, path, request).await
                } else {
                    crate::route_not_taken_over()
                }
            },
        )
    };
}

macro_rules! read_route_with_path {
    ($handler:path) => {
        any(
            move |state: axum::extract::State<AppState>,
                  path: axum::extract::Path<String>,
                  request: axum::extract::Request| async move {
                if request.method() == axum::http::Method::GET
                    || request.method() == axum::http::Method::HEAD
                {
                    $handler(state, path, request).await
                } else {
                    crate::route_not_taken_over()
                }
            },
        )
    };
}

macro_rules! post_route_with_pair {
    ($handler:path) => {
        any(
            move |state: axum::extract::State<AppState>,
                  path: axum::extract::Path<(String, String)>,
                  request: axum::extract::Request| async move {
                if request.method() == axum::http::Method::POST {
                    $handler(state, path, request).await
                } else {
                    crate::route_not_taken_over()
                }
            },
        )
    };
}

mod registration;
pub use registration::build_router;

#[cfg(test)]
mod tests;
