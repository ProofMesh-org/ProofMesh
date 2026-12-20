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

/// Runtime flags and non-sensitive release metadata configured on the Host.
///
/// The Rust Host cannot infer these before the service layer exposes them, so
/// they are configured explicitly instead of being hard-coded.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RuntimeFlags {
    pub metacognition: bool,
    pub client_artifacts_hosted: bool,
    /// None means that GitHub sessions are not supported by this Host.
    pub open_registration: Option<bool>,
    /// Origin serving `/install.sh`, `/install.ps1` and `/client.pyz`, if any.
    pub installer_origin: Option<String>,
    /// Non-sensitive build/release git commit SHA exposed by `/api/runtime`.
    pub build_commit: Option<String>,
    /// Non-sensitive UTC deployment timestamp exposed by `/api/runtime`.
    pub deployed_at: Option<String>,
}

/// Architectural classification of a [`RouteGroup`], separating core host
/// surfaces from security-restricted account/admin controls, optional
/// platform modules, and topic adapters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RouteCategory {
    /// Safe read-only core endpoints enabled by default when no capability
    /// list is configured.
    CoreRead,
    /// Standard host control-plane endpoints (`metrics`, `verifiers`, `mcp`,
    /// `planner`), included in the `core` capability bundle.
    CoreControl,
    /// Security-restricted account, invitation, agent-slot, and admin
    /// surfaces; always explicit opt-in and never implied by `core`.
    AccountAdminOptIn,
    /// Optional platform business modules (`projects`, `patrol`); explicit
    /// opt-in.
    OptionalBusiness,
    /// Topic-specific read-only status adapters (`sync-health`,
    /// `reflux-congestion`, `task-breaker`); explicit opt-in via
    /// `goldbach-ops` or individual tokens until externalized.
    TopicAdapter,
}

/// Selectable capability route groups mounted by the ProofMesh Rust Host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RouteGroup {
    Health,
    Runtime,
    ClusterLive,
    ModelsTiers,
    SiteNotices,
    Tasks,
    /// Opt-in account route: `POST /api/invites/redeem`.
    Invites,
    /// Opt-in account route: `/api/me/agents` and sub-routes.
    ProverAgents,
    /// Opt-in admin control plane: `/api/admin/{invites,tokens,notices,maintenance,settings}`.
    AdminControl,
    /// Opt-in GitHub device flow (#416 E): `/auth/github/device/*`.
    GitHubDevice,
    /// Opt-in result patrol slice (#642): `/api/patrol/*` queue, digest and the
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
    /// Safe read-only core route groups enabled by default when neither
    /// `PROOFMESH_CAPABILITIES` nor legacy `PROOFMESH_RUST_ROUTES` is set.
    /// Write, admin, optional business, and topic-adapter routes stay explicit
    /// opt-in so a bare startup never exposes write surfaces unintentionally.
    pub const CORE_READ: [Self; 6] = [
        Self::Health,
        Self::Runtime,
        Self::ClusterLive,
        Self::ModelsTiers,
        Self::SiteNotices,
        Self::Tasks,
    ];

    /// Legacy alias for [`Self::CORE_READ`] kept for internal and test
    /// callers during route-config convergence.
    pub const PHASE_ONE: [Self; 6] = Self::CORE_READ;

    /// Standard host capability bundle (`PROOFMESH_CAPABILITIES=core`):
    /// core read routes plus the four core control-plane groups
    /// (`metrics`, `verifiers`, `mcp`, `planner`). Excludes security-restricted
    /// account/admin groups, optional modules (`projects`, `patrol`), and
    /// topic adapters.
    pub const STANDARD_CORE: [Self; 10] = [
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
    ];

    /// Security-restricted account and admin route groups; always explicit
    /// opt-in and never implied by `core`.
    pub const ACCOUNT_ADMIN_OPT_IN: [Self; 4] = [
        Self::Invites,
        Self::ProverAgents,
        Self::AdminControl,
        Self::GitHubDevice,
    ];

    /// Optional platform business modules; always explicit opt-in.
    pub const OPTIONAL_BUSINESS: [Self; 2] = [Self::Projects, Self::Patrol];

    /// Topic-specific Goldbach operational read routes (`goldbach-ops` bundle);
    /// explicit opt-in until externalized by the adapter boundary (#877).
    pub const GOLDBACH_OPS: [Self; 3] =
        [Self::SyncHealth, Self::RefluxCongestion, Self::TaskBreaker];

    /// Every route group wired in this build.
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

    /// Returns the architectural [`RouteCategory`] for this route group.
    pub const fn category(self) -> RouteCategory {
        match self {
            Self::Health
            | Self::Runtime
            | Self::ClusterLive
            | Self::ModelsTiers
            | Self::SiteNotices
            | Self::Tasks => RouteCategory::CoreRead,
            Self::Metrics | Self::Verifiers | Self::Mcp | Self::Planner => {
                RouteCategory::CoreControl
            }
            Self::Invites | Self::ProverAgents | Self::AdminControl | Self::GitHubDevice => {
                RouteCategory::AccountAdminOptIn
            }
            Self::Projects | Self::Patrol => RouteCategory::OptionalBusiness,
            Self::SyncHealth | Self::RefluxCongestion | Self::TaskBreaker => {
                RouteCategory::TopicAdapter
            }
        }
    }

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

    /// Canonical capability token for this route group.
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

    /// Parses a single route group token.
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

    /// Expands a `PROOFMESH_CAPABILITIES` token (either a named capability
    /// bundle such as `core`, `core-read`, or `goldbach-ops`, or an individual
    /// [`RouteGroup`] token) into its constituent route groups.
    pub fn expand_capability_token(value: &str) -> Result<Vec<Self>, String> {
        match value.trim() {
            "core" => Ok(Self::STANDARD_CORE.to_vec()),
            "core-read" => Ok(Self::CORE_READ.to_vec()),
            "goldbach-ops" => Ok(Self::GOLDBACH_OPS.to_vec()),
            other => Self::parse(other)
                .map(|group| vec![group])
                .map_err(|_| format!("unknown capability or route group {other:?}")),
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
