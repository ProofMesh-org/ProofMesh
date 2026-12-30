//! Dashboard snapshots, model catalogue and broadcast feeds.
mod contribution;
mod import_evidence;
mod leaderboard;
mod notices;
mod presence;
mod redact;
mod snapshot;
mod tier_catalog;
mod tier_resolver;
pub mod tiers;
mod verifiers;

pub use contribution::settlement_weights;
pub use import_evidence::{LivePoolImportEvidence, WorkerImportState};
pub(crate) use leaderboard::leaderboard_with_context;
pub use leaderboard::{LeaderboardContext, LeaderboardRevision};
pub(crate) use redact::scrub;
pub use snapshot::{snapshot_etag, LiveSnapshot};
pub use tier_catalog::ModelTierCatalog;
pub use tier_resolver::{ModelTierResolver, TierSnapshot};
pub use verifiers::{verifiers_etag, ExternalVerifierPoolClient, ExternalVerifierPoolConfig};

use crate::{
    auth::{AuthContext, ReadRoute, StaticTokenConfig},
    DefaultHostService, HostService,
};
use notices::schedule;
use pm_data::{ClusterRepository, DataError, SystemRepository};
use pm_domain::{ClusterLiveRaw, DomainError, RuntimeInfo};
use redact::{decimal_round, redact};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::Arc;
use tiers::TierConfig;

/// Optional sections of the live dashboard. The default wire view includes both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveSections {
    Online,
    Dashboard {
        tasks_summary: bool,
        leaderboards: bool,
    },
}

pub struct LiveService<R, S> {
    pub(crate) evidence: std::sync::Arc<dyn crate::workbench::ImportEvidence>,
    repo: R,
    scores: Arc<leaderboard::ScoreCache>,
    system: DefaultHostService<S>,
    tier_resolver: Arc<ModelTierResolver>,
    secrets: Arc<[String]>,
    public_dashboard: bool,
    verifier_pool_summary: Option<ExternalVerifierPoolConfig>,
    verifier_pool_trusted: Vec<(String, String)>,
    verifier_pool: Option<Arc<verifiers::ExternalVerifierPoolClient>>,
    presence: Arc<crate::presence::PresenceTracker>,
}
impl<R, S> LiveService<R, S> {
    pub fn new(repo: R, system: S, config: &StaticTokenConfig, tiers: TierConfig) -> Self {
        Self::new_with_resolver(
            repo,
            system,
            config,
            Arc::new(ModelTierResolver::new(tiers)),
        )
    }

    pub(crate) fn new_with_resolver(
        repo: R,
        system: S,
        config: &StaticTokenConfig,
        tier_resolver: Arc<ModelTierResolver>,
    ) -> Self {
        let mut secrets: Vec<_> = config
            .members
            .keys()
            .chain(config.host_token.iter())
            .filter(|s| !s.is_empty())
            .cloned()
            .collect();
        secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
        Self {
            evidence: std::sync::Arc::new(crate::workbench::BaseImportsOnly),
            repo,
            scores: Default::default(),
            system: DefaultHostService::new(system),
            tier_resolver,
            secrets: secrets.into(),
            public_dashboard: config.public_dashboard,
            verifier_pool_summary: None,
            verifier_pool_trusted: Vec::new(),
            verifier_pool: None,
            presence: Arc::new(crate::presence::PresenceTracker::default()),
        }
    }

    fn push_secret(&mut self, token: &str) {
        if token.is_empty() {
            return;
        }
        let mut secrets = self.secrets.to_vec();
        secrets.push(token.to_owned());
        secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
        self.secrets = secrets.into();
    }

    fn rebuild_verifier_pool(&mut self) {
        self.verifier_pool = verifiers::ExternalVerifierPoolClient::new(
            self.verifier_pool_summary.clone(),
            self.verifier_pool_trusted.clone(),
        )
        .map(Arc::new);
    }

    pub fn with_verifier_pool(mut self, config: ExternalVerifierPoolConfig) -> Self {
        if let Some(tok) = config.token.as_deref() {
            self.push_secret(tok);
        }
        self.verifier_pool_summary = Some(config);
        self.rebuild_verifier_pool();
        self
    }

    pub fn with_trusted_verifier_stats(mut self, url: String, token: String) -> Self {
        self.push_secret(&token);
        self.verifier_pool_trusted.push((url, token));
        self.rebuild_verifier_pool();
        self
    }

    pub fn verifier_pool_client(&self) -> Option<Arc<verifiers::ExternalVerifierPoolClient>> {
        self.verifier_pool.clone()
    }

    async fn fetch_verifier_pool(&self) -> Option<verifiers::ExternalVerifierPoolSnapshot> {
        match &self.verifier_pool {
            Some(client) => client.fetch().await,
            None => None,
        }
    }

    pub(crate) fn verifier_pool_source_meta(&self) -> (bool, usize) {
        self.verifier_pool
            .as_ref()
            .map_or((false, 0), |client| (true, client.sources_total()))
    }

    /// Return live external verifier workers belonging to `member_id` for
    /// personal account views (`POST /auth/github/account`), scrubbed and
    /// stripped of hardware fields.
    pub async fn member_verifiers(&self, member_id: &str) -> Vec<Value> {
        let Some(pool) = self.fetch_verifier_pool().await else {
            return Vec::new();
        };
        let mut workers = verifiers::project_member_workers(&pool, member_id);
        for row in &mut workers {
            redact(row, &self.secrets);
        }
        workers
    }
    fn authorize(&self, auth: &AuthContext, route: ReadRoute) -> Result<(), DomainError> {
        if !self.public_dashboard && !auth.authenticated() {
            return Err(DomainError::Unauthorized("bearer token required".into()));
        }
        auth.authorize(route)
    }
    pub fn model_tiers(&self, auth: &AuthContext) -> Result<Value, DomainError> {
        self.model_tiers_for(auth, None)
    }

    /// The optional model_id query adds a classification using the same member rules.
    pub fn model_tiers_for(
        &self,
        auth: &AuthContext,
        model_id: Option<&str>,
    ) -> Result<Value, DomainError> {
        self.authorize(auth, ReadRoute::ModelTiers)?;
        self.model_tier_catalog().query(auth, model_id)
    }

    pub fn model_tier_catalog(&self) -> ModelTierCatalog {
        ModelTierCatalog {
            resolver: self.tier_resolver.clone(),
            secrets: self.secrets.clone(),
        }
    }

    pub fn tier_snapshot(&self) -> Arc<TierSnapshot> {
        self.tier_resolver.snapshot()
    }
}

impl<R, S: SystemRepository> LiveService<R, S> {
    pub fn runtime(&self) -> Result<RuntimeInfo, DomainError> {
        self.system.runtime()
    }
}
impl<R: ClusterRepository, S> LiveService<R, S> {
    pub fn contains_configured_credential(&self, text: &str) -> bool {
        self.secrets.iter().any(|secret| text.contains(secret))
    }

    pub fn redact_value(&self, value: &mut Value) {
        redact(value, &self.secrets);
    }

    pub async fn maintenance_state(&self) -> Result<pm_domain::MaintenanceState, DomainError> {
        self.repo
            .maintenance()
            .await
            .map_err(DataError::into_domain)
    }
}

impl<R: ClusterRepository, S: SystemRepository> LiveService<R, S> {
    /// Authenticated health response for the Phase 1 adapter. A dead pool is a service error.
    pub async fn health_for(&self, auth: &AuthContext) -> Result<Value, DomainError> {
        self.authorize(auth, ReadRoute::Health)?;
        self.repo
            .health_check()
            .await
            .map_err(DataError::into_domain)?;
        let r = self.runtime()?;
        let mut payload = json!({"ok":true, "version":r.version, "api_mode":r.api_mode, "database_backend":r.database_backend, "backend":r.backend,"verifier_mode":r.verifier_mode,"roles":auth.roles,"role":auth.primary_role,"member_id":auth.member_id});
        if auth.planner() {
            // Fixed human-in-the-loop replan approval policy (DEC-33 / C-020):
            // HTTP Web Console planners can approve replan proposals, while MCP
            // agent sessions never approve replans (`allow_agent_approve_replan = false`).
            payload["planner_can_approve_replan"] = json!(true);
            payload["allow_agent_approve_replan"] = json!(false);
        }
        Ok(payload)
    }
    pub async fn cluster_live(
        &self,
        auth: &AuthContext,
        now: f64,
        public: bool,
        host_started_at: Option<f64>,
        online_window_seconds: f64,
    ) -> Result<LiveSnapshot, DomainError> {
        self.cluster_live_sections(
            auth,
            now,
            public,
            host_started_at,
            online_window_seconds,
            LiveSections::Dashboard {
                tasks_summary: true,
                leaderboards: true,
            },
        )
        .await
    }

    pub async fn cluster_live_sections(
        &self,
        auth: &AuthContext,
        now: f64,
        public: bool,
        host_started_at: Option<f64>,
        online_window_seconds: f64,
        sections: LiveSections,
    ) -> Result<LiveSnapshot, DomainError> {
        self.authorize(
            auth,
            if public {
                ReadRoute::PublicLive
            } else {
                ReadRoute::PrivateLive
            },
        )?;
        let public = public || auth.verifier_only();
        let LiveSections::Dashboard {
            tasks_summary,
            leaderboards,
        } = sections
        else {
            return self
                .online_section(now, online_window_seconds, public, auth)
                .await;
        };
        // Run the PostgreSQL live snapshot transaction and external verifier
        // pool HTTP telemetry fetch concurrently; short-circuit immediately on
        // repository error while preserving identical response semantics.
        let (raw, verifier_pool) = tokio::try_join!(
            self.repo
                .live_projection_compact(now, online_window_seconds, !public, tasks_summary),
            async { Ok::<_, DataError>(self.fetch_verifier_pool().await) },
        )
        .map_err(DataError::into_domain)?;
        let (verifier_pool_configured, verifier_pool_sources_total) =
            self.verifier_pool_source_meta();
        let ctx = snapshot::ProjectContext {
            tier_snapshot: self.tier_snapshot(),
            runtime: self.runtime()?,
            secrets: Arc::clone(&self.secrets),
            presence: Arc::clone(&self.presence),
            verifier_pool_configured,
            verifier_pool_sources_total,
        };
        let evidence = Arc::clone(&self.evidence);
        let has_verifier_pool = self.verifier_pool.is_some();
        let window = snapshot::Window {
            now,
            started: host_started_at.unwrap_or(now),
            seconds: online_window_seconds,
            public,
            tasks_summary,
            leaderboards,
            viewer_member: auth.member_id.clone(),
            admin: auth.is_host_admin(),
        };
        // Offload synchronous contribution folding, task solvability projection,
        // recursive redaction, ETag hashing, and raw buffer drops off Tokio's
        // async worker threads so concurrent `/api/health`, `/mcp`, and heartbeats
        // never stall.
        tokio::task::spawn_blocking(move || {
            let mut tasks = Vec::new();
            if tasks_summary {
                // A different reader may already be retrying a failed sample. Keep
                // every row on the same observation as this response's pool totals.
                let sample = has_verifier_pool.then(|| {
                    evidence.for_pool_sample(
                        verifier_pool.as_ref().map(|pool| pool.workers.as_slice()),
                    )
                });
                let evidence_ref = sample
                    .as_ref()
                    .and_then(|s| s.as_deref())
                    .unwrap_or(evidence.as_ref());
                for task in &raw.tasks {
                    let nodes = raw
                        .task_nodes
                        .get(&task.task_id)
                        .map(Vec::as_slice)
                        .unwrap_or_default();
                    let failures = (!public).then(|| {
                        raw.task_failures
                            .get(&task.task_id)
                            .map(Vec::as_slice)
                            .unwrap_or_default()
                    });
                    let entry =
                        crate::workbench::summary(task.clone(), nodes, evidence_ref, failures);
                    let t = &entry.task;
                    let row = json!({
                        "task_id":t.task_id, "module_name":t.module_name, "status":t.status,
                        "owner_planner":t.owner_planner, "priority":t.priority,
                        "tags":if public { &[][..] } else { &t.tags[..] },
                        "dispatch_enabled":t.dispatch_enabled, "catalogue_paused":entry.catalogue_paused,
                        "open_nodes":t.open_nodes, "leased_nodes":t.leased_nodes,
                        "verified_leaves":t.verified_leaves, "total_leaves":t.total_leaves,
                        "needs_replan_nodes":t.needs_replan_nodes, "paused_count":t.paused_count,
                        "solvability": entry.solvability, "solvability_tags":entry.solvability_tags,
                    });
                    tasks.push(row);
                }
            }
            let mut value =
                snapshot::project_with_context(&ctx, raw, tasks, window, verifier_pool.as_ref())?;
            redact(&mut value, &ctx.secrets);
            let etag = snapshot_etag(&value, public);
            Ok(LiveSnapshot {
                etag,
                payload: value,
            })
        })
        .await
        .map_err(|_| DomainError::Internal("live snapshot projection interrupted".into()))?
    }

    /// Bounded verifier pool health summary for `GET /api/verifiers` (#1003).
    pub async fn cluster_verifiers(
        &self,
        auth: &AuthContext,
        now: f64,
    ) -> Result<LiveSnapshot, DomainError> {
        self.authorize(auth, ReadRoute::Verifiers)?;
        let pool = self.fetch_verifier_pool().await;
        let (pool_configured, pool_sources_total) = self.verifier_pool_source_meta();
        verifiers::project_verifier_pool(
            self,
            pool.as_ref(),
            pool_configured,
            pool_sources_total,
            now,
        )
    }

    /// Admin overview live summary (`AdminOverview.live`, #1003).
    /// Intentionally excludes worker hardware fields from `live.workers`.
    /// Skips leaderboard ranking (`proof_impact`), `recent_notes`, and ETag
    /// hashing because `AdminOverview.live` only exposes runtime, outcomes,
    /// alerts, online counts, and verifier worker metadata.
    pub async fn admin_live_summary(
        &self,
        auth: &AuthContext,
        now: f64,
        host_started_at: Option<f64>,
        online_window_seconds: f64,
    ) -> Result<Value, DomainError> {
        if !auth.is_host_admin() {
            return Err(DomainError::Forbidden("admin role required".into()));
        }
        let (raw, verifier_pool) = tokio::try_join!(
            self.repo
                .live_projection_compact(now, online_window_seconds, false, false),
            async { Ok::<_, DataError>(self.fetch_verifier_pool().await) },
        )
        .map_err(DataError::into_domain)?;
        let (verifier_pool_configured, verifier_pool_sources_total) =
            self.verifier_pool_source_meta();
        let ctx = snapshot::ProjectContext {
            tier_snapshot: self.tier_snapshot(),
            runtime: self.runtime()?,
            secrets: Arc::clone(&self.secrets),
            presence: Arc::clone(&self.presence),
            verifier_pool_configured,
            verifier_pool_sources_total,
        };
        let window = snapshot::Window {
            now,
            started: host_started_at.unwrap_or(now),
            seconds: online_window_seconds,
            public: false,
            tasks_summary: false,
            leaderboards: false,
            viewer_member: auth.member_id.clone(),
            admin: true,
        };
        tokio::task::spawn_blocking(move || {
            let payload = snapshot::project_with_context(
                &ctx,
                raw,
                Vec::new(),
                window,
                verifier_pool.as_ref(),
            )?;
            let verifier_mode = payload["online"]["verifiers"]["verifier_mode"]
                .as_str()
                .unwrap_or("remote");
            let mut summary = verifiers::project_admin_live_with_workers(
                &payload,
                verifier_mode,
                verifier_pool.as_ref().map(|p| p.workers.as_slice()),
            );
            redact(&mut summary, &ctx.secrets);
            Ok(summary)
        })
        .await
        .map_err(|_| DomainError::Internal("admin live projection interrupted".into()))?
    }
}

#[cfg(test)]
mod tests;
