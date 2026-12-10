//! Service boundary consumed by the router.
//!
//! `pm-router` must stay free of storage drivers and HTTP clients, so every
//! Phase 1 read route is expressed here as an object-safe trait implemented in
//! the composition root (`pm-host`).

use async_trait::async_trait;
use pm_domain::{DomainError, RuntimeInfo, TaskQuery};
use pm_service::auth::{AuthContext, Credentials, ReadRoute};
use pm_service::live::LiveSnapshot;
use serde_json::Value;

/// Read-only service surface behind the Phase 1 routes.
#[async_trait]
pub trait ReadService: Send + Sync {
    /// Runtime metadata, used by `GET /api/runtime`.
    fn runtime(&self) -> Result<RuntimeInfo, DomainError>;

    /// Resolves credentials and enforces the route's access policy.
    async fn authorize(
        &self,
        credentials: Credentials<'_>,
        route: ReadRoute,
        now: f64,
    ) -> Result<AuthContext, DomainError>;

    /// Authenticated health payload for `GET /api/health`.
    async fn health(&self, auth: &AuthContext) -> Result<Value, DomainError>;

    /// Model tier catalogue for `GET /api/models/tiers`.
    fn model_tiers(&self, auth: &AuthContext, model_id: Option<&str>)
        -> Result<Value, DomainError>;

    /// Dashboard snapshot for `GET /api/cluster/live`.
    async fn cluster_live(
        &self,
        auth: &AuthContext,
        now: f64,
        public: bool,
        host_started_at: Option<f64>,
        online_window_seconds: f64,
    ) -> Result<LiveSnapshot, DomainError>;

    /// Broadcast feed for `GET /api/site-notices`.
    async fn site_notices(
        &self,
        auth: &AuthContext,
        now: f64,
        after_id: Option<&str>,
        unread: Option<&str>,
    ) -> Result<Value, DomainError>;

    /// Task catalogue for `GET /api/tasks`.
    async fn list_tasks(
        &self,
        auth: &AuthContext,
        now: f64,
        query: TaskQuery,
    ) -> Result<Vec<Value>, DomainError>;
}
