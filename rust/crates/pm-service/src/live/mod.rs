//! Dashboard snapshots, model catalogue and broadcast feeds.
mod capacity;
mod contribution;
pub use contribution::settlement_weights;
mod snapshot;
pub mod tiers;
use crate::{
    auth::{AuthContext, ReadRoute, StaticTokenConfig},
    DefaultHostService, HostService,
};
use pm_data::{ClusterRepository, DataError, SystemRepository};
use pm_domain::{DomainError, HealthStatus, RuntimeInfo, SchedulePolicyRecord};
use serde_json::{json, Value};
pub use snapshot::{snapshot_etag, LiveSnapshot};
use tiers::{tier_catalog_payload, TierConfig};

pub struct LiveService<R, S> {
    pub(crate) evidence: std::sync::Arc<dyn crate::workbench::ImportEvidence>,
    repo: R,
    system: DefaultHostService<S>,
    tiers: TierConfig,
    secrets: Vec<String>,
    public_dashboard: bool,
    pub worker_stale_seconds: f64,
    tier_summary: Value,
}
impl<R, S> LiveService<R, S> {
    pub fn new(repo: R, system: S, config: &StaticTokenConfig, tiers: TierConfig) -> Self {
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
            system: DefaultHostService::new(system),
            tier_summary: tiers::summary(&tiers.tier_overrides),
            tiers,
            secrets,
            public_dashboard: config.public_dashboard,
            worker_stale_seconds: 90.0,
        }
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
        let rules = self
            .tiers
            .rules(auth.member_id.as_deref().filter(|_| auth.authenticated()));
        let mut value = tier_catalog_payload(&rules);
        if let Some(id) = model_id {
            let normalized = tiers::normalize_model_id(id)?;
            if scrub(id, &self.secrets) != id {
                return Err(DomainError::BadRequest("invalid model_id".into()));
            }
            value["classification"] = tiers::classify_model(&normalized, &rules);
        }
        redact(&mut value, &self.secrets);
        Ok(value)
    }
}
impl<R, S: SystemRepository> LiveService<R, S> {
    pub fn health(&self) -> HealthStatus {
        self.system.health()
    }
    pub fn runtime(&self) -> Result<RuntimeInfo, DomainError> {
        self.system.runtime()
    }
}
impl<R: ClusterRepository, S> LiveService<R, S> {
    pub fn contains_configured_credential(&self, text: &str) -> bool {
        self.secrets.iter().any(|secret| text.contains(secret))
    }

    pub async fn site_notices(
        &self,
        auth: &AuthContext,
        now: f64,
        site_only: bool,
        audience_filter: Option<&str>,
    ) -> Result<Value, DomainError> {
        self.authorize(
            auth,
            if site_only {
                ReadRoute::SiteNotices
            } else {
                ReadRoute::Notices
            },
        )?;
        let audience = if site_only { "human" } else { "agent" };
        if audience_filter.is_some_and(|a| a != audience) {
            return Err(DomainError::BadRequest(
                "invalid audience for notice feed".into(),
            ));
        }
        self.notice_page(auth, now, site_only, None, None).await
    }

    pub async fn notice_page(
        &self,
        auth: &AuthContext,
        now: f64,
        site_only: bool,
        after_id: Option<&str>,
        unread: Option<&str>,
    ) -> Result<Value, DomainError> {
        self.authorize(
            auth,
            if site_only {
                ReadRoute::SiteNotices
            } else {
                ReadRoute::Notices
            },
        )?;
        let unread_only = match unread.unwrap_or("0") {
            "1" => true,
            "0" => false,
            _ => return Err(DomainError::BadRequest("unread must be 0 or 1".into())),
        };
        let cursor = after_id
            .unwrap_or("0")
            .parse::<i64>()
            .ok()
            .filter(|v| *v >= 0)
            .ok_or_else(|| DomainError::BadRequest("invalid cursor".into()))?;
        let audience = if site_only { "human" } else { "agent" };
        self.notice_feed(
            now,
            pm_domain::NoticeFeedQuery {
                audience: audience.into(),
                public_only: !auth.authenticated(),
                latest: site_only && after_id.is_none(),
                after_id: cursor,
                unread_only,
                member: auth.member_id.clone(),
            },
        )
        .await
    }

    pub async fn prover_broadcasts(&self, agent_id: &str, now: f64) -> Result<Value, DomainError> {
        self.notice_feed(
            now,
            pm_domain::NoticeFeedQuery {
                audience: "agent".into(),
                public_only: false,
                latest: true,
                after_id: 0,
                unread_only: true,
                member: Some(agent_id.into()),
            },
        )
        .await
    }

    async fn notice_feed(
        &self,
        now: f64,
        query: pm_domain::NoticeFeedQuery,
    ) -> Result<Value, DomainError> {
        let site_only = query.audience == "human";
        let mut entries = self
            .repo
            .notice_feed(now, &query)
            .await
            .map_err(DataError::into_domain)?;
        let cursor = entries.iter().map(|n| n.id).max().unwrap_or(query.after_id);
        if !site_only {
            entries.sort_by_key(|n| n.id)
        }
        let notices: Vec<_> = entries
            .into_iter()
            .map(|n| {
                json!({
                    "id": n.id, "body": n.body, "level": n.level, "action": n.action,
                    "task_id": n.task_id, "starts_at": n.starts_at, "expires_at": n.expires_at,
                    "deadline": n.deadline,
                })
            })
            .collect();
        let mut result = json!({"notices":notices,"next_cursor":cursor});
        if !site_only {
            result["schedule"] = schedule(
                &self
                    .repo
                    .schedule_policy(now)
                    .await
                    .map_err(DataError::into_domain)?,
            );
        }
        redact(&mut result, &self.secrets);
        Ok(result)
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
        Ok(
            json!({"ok":true, "version":r.version, "api_mode":r.api_mode, "database_backend":r.database_backend, "backend":r.backend,"verifier_mode":r.verifier_mode,"roles":auth.roles,"role":auth.primary_role,"member_id":auth.member_id}),
        )
    }
    pub async fn cluster_live(
        &self,
        auth: &AuthContext,
        now: f64,
        public: bool,
        host_started_at: Option<f64>,
        online_window_seconds: f64,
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
        let raw = self
            .repo
            .live_projection(now, online_window_seconds, !public)
            .await
            .map_err(DataError::into_domain)?;
        let mut tasks = Vec::with_capacity(raw.tasks.len());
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
                crate::workbench::summary(task.clone(), nodes, self.evidence.as_ref(), failures);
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
        let mut value = snapshot::project(
            self,
            raw,
            tasks,
            snapshot::Window {
                now,
                started: host_started_at.unwrap_or(now),
                seconds: online_window_seconds,
                public,
                viewer_member: auth.member_id.clone(),
                admin: auth.is_host_admin(),
            },
        )?;
        redact(&mut value, &self.secrets);
        Ok(LiveSnapshot {
            etag: snapshot_etag(&value, public),
            payload: value,
        })
    }
}

fn schedule(policy: &SchedulePolicyRecord) -> Value {
    if policy.generation == 0 {
        json!({"generation":0,"mode":"normal","task_id":null,"deadline":null})
    } else {
        json!(policy)
    }
}

pub(crate) fn scrub(text: &str, secrets: &[String]) -> String {
    let mut rest = text;
    let mut out = String::new();
    while !rest.is_empty() {
        let matched = secrets
            .iter()
            .find(|key| rest.starts_with(key.as_str()))
            .map(String::len)
            .or_else(|| {
                [
                    "pmi_",
                    "pm_device_",
                    "pm_dev_",
                    "pm_setup_",
                    "pm_recovery_",
                    "pm_web_",
                    "pm_inst_",
                    "pm_agent_",
                    "pmx_",
                    "pm_",
                ]
                .iter()
                .find_map(|prefix| {
                    let len = if *prefix == "pmi_" { 24 } else { 43 };
                    let suffix = rest.strip_prefix(prefix)?.as_bytes().get(..len)?;
                    suffix
                        .iter()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                        .then_some(prefix.len() + len)
                })
            });
        if let Some(len) = matched {
            out.push_str("[redacted]");
            rest = &rest[len..]
        } else {
            let c = rest.chars().next().expect("nonempty remainder");
            out.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    out
}
fn redact(value: &mut Value, secrets: &[String]) {
    match value {
        Value::String(s) => *s = scrub(s, secrets),
        Value::Array(a) => a.iter_mut().for_each(|v| redact(v, secrets)),
        Value::Object(o) => o.values_mut().for_each(|v| redact(v, secrets)),
        _ => (),
    }
}

// Decimal formatting rounds the original binary float, matching Python round(x, n).
fn decimal_round(value: f64, places: usize) -> f64 {
    format!("{value:.places$}")
        .parse()
        .expect("formatted float")
}
