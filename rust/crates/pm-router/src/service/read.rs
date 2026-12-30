use crate::LiveResponse;
use async_trait::async_trait;
use pm_domain::{DomainError, RuntimeInfo, TaskQuery};
use pm_service::auth::{AuthContext, Credentials, ReadRoute};
use serde_json::Value;

/// Read-only service surface behind the Phase 1 routes and `/metrics` authorization.
#[async_trait]
pub trait ReadService: Send + Sync {
    /// Apply the Host's final public redaction pass to an already validated
    /// response assembled by the router.
    fn redact_value(&self, _value: &mut Value) {}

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
        sections: pm_service::live::LiveSections,
    ) -> Result<LiveResponse, DomainError>;

    /// Cross-task leaderboard for `GET /api/leaderboard` (#416 E).
    async fn leaderboard(&self, now: f64, online_window_seconds: f64)
        -> Result<Value, DomainError>;

    /// Verifier pool health summary for `GET /api/verifiers` (#1003).
    async fn cluster_verifiers(
        &self,
        _auth: &AuthContext,
        _now: f64,
    ) -> Result<LiveResponse, DomainError> {
        Err(DomainError::ServiceUnavailable(
            "verifiers pool service is not wired".into(),
        ))
    }

    /// Broadcast feed for `GET /api/site-notices`.
    async fn site_notices(
        &self,
        auth: &AuthContext,
        now: f64,
        after_id: Option<&str>,
        unread: Option<&str>,
    ) -> Result<Value, DomainError>;

    /// Agent broadcast feed for `GET /api/notices`.
    async fn agent_notices(
        &self,
        _auth: &AuthContext,
        _now: f64,
        _after_id: Option<&str>,
        _unread: Option<&str>,
    ) -> Result<Value, DomainError> {
        Err(DomainError::ServiceUnavailable(
            "agent notices service is not wired".into(),
        ))
    }

    /// Current agent broadcast feed attached to Worker claim and heartbeat replies.
    async fn worker_broadcasts(
        &self,
        _recipient: Option<&str>,
        _now: f64,
    ) -> Result<Option<Value>, DomainError> {
        Ok(None)
    }

    async fn task_switcher(
        &self,
        _auth: &AuthContext,
        _now: f64,
    ) -> Result<Vec<Value>, DomainError> {
        Err(DomainError::ServiceUnavailable(
            "task switcher unavailable".into(),
        ))
    }

    async fn task_catalog(
        &self,
        _auth: &AuthContext,
        _now: f64,
        _query: pm_domain::CatalogQuery,
    ) -> Result<Value, DomainError> {
        Err(DomainError::ServiceUnavailable(
            "task catalog unavailable".into(),
        ))
    }

    /// Task catalogue for `GET /api/tasks`.
    async fn list_tasks(
        &self,
        auth: &AuthContext,
        now: f64,
        query: TaskQuery,
    ) -> Result<Vec<Value>, DomainError>;

    async fn task_tree(
        &self,
        _auth: &AuthContext,
        _now: f64,
        _task_id: &str,
        _query: &pm_domain::TaskTreeQuery,
    ) -> Result<Value, DomainError> {
        Err(DomainError::ServiceUnavailable(
            "task tree service is not wired".into(),
        ))
    }

    async fn node_detail(
        &self,
        _auth: &AuthContext,
        _task_id: &str,
        _node_id: &str,
    ) -> Result<Value, DomainError> {
        Err(DomainError::ServiceUnavailable(
            "node detail service is not wired".into(),
        ))
    }

    /// Single task overview for `GET /api/tasks/{task_id}`.
    async fn task_overview(
        &self,
        _auth: &AuthContext,
        _now: f64,
        _task_id: &str,
    ) -> Result<Value, DomainError> {
        Err(DomainError::ServiceUnavailable(
            "task overview service is not wired".into(),
        ))
    }

    /// Single task overview honoring `include_proofs` without serializing
    /// heavy proof/pruned-node payloads when `include_proofs` is false.
    async fn task_overview_with_options(
        &self,
        auth: &AuthContext,
        now: f64,
        task_id: &str,
        include_proofs: bool,
    ) -> Result<Value, DomainError> {
        let mut payload = self.task_overview(auth, now, task_id).await?;
        if !include_proofs {
            if let Some(task) = payload.as_object_mut() {
                task.remove("merged_source");
                let pruned =
                    if let Some(nodes) = task.get_mut("nodes").and_then(Value::as_array_mut) {
                        let before = nodes.len();
                        nodes.retain(|n| n.get("status").and_then(Value::as_str) != Some("PRUNED"));
                        Some(before - nodes.len())
                    } else {
                        None
                    };
                if let Some(count) = pruned {
                    task.insert("pruned_nodes_count".into(), serde_json::json!(count));
                }
            }
        }
        Ok(payload)
    }

    /// Task note feed for `GET /api/tasks/{task_id}/notes` (#416 E).
    async fn task_notes(
        &self,
        _auth: &AuthContext,
        _now: f64,
        _task_id: &str,
        _query: &pm_domain::TaskNoteQuery,
    ) -> Result<Value, DomainError> {
        Err(DomainError::ServiceUnavailable(
            "task notes service is not wired".into(),
        ))
    }

    /// Cross-task dispatch queue for `GET /api/dispatch/queue` (#416 E).
    async fn dispatch_queue(
        &self,
        _auth: &AuthContext,
        _now: f64,
        _query: &pm_service::dispatch::DispatchQuery,
    ) -> Result<Value, DomainError> {
        Err(DomainError::ServiceUnavailable(
            "dispatch queue service is not wired".into(),
        ))
    }
}

/// Prometheus metrics exposition boundary consumed by `GET /metrics`.
#[async_trait]
pub trait MetricsService: Send + Sync {
    async fn render_metrics(&self, now: f64) -> Result<String, DomainError>;
}
