//! Dashboard snapshots, model catalogue and broadcast feeds.
mod contribution;
pub use contribution::settlement_weights;
use contribution::{aggregate, Boards};
mod presence;
mod snapshot;
pub mod tiers;
mod verifiers;
use crate::{
    auth::{AuthContext, ReadRoute, StaticTokenConfig},
    DefaultHostService, HostService,
};
use pm_data::{ClusterRepository, DataError, SystemRepository};
use pm_domain::{ClusterLiveRaw, DomainError, HealthStatus, RuntimeInfo, SchedulePolicyRecord};
use serde_json::{json, Value};
pub use snapshot::{snapshot_etag, LiveSnapshot};
use std::collections::BTreeSet;
use std::sync::Arc;
use tiers::{tier_catalog_payload, TierConfig};
pub use verifiers::{verifiers_etag, ExternalVerifierPoolClient, ExternalVerifierPoolConfig};

/// Optional sections of the live dashboard. The default wire view includes both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveSections {
    Online,
    Dashboard {
        tasks_summary: bool,
        leaderboards: bool,
    },
}

/// The HTTP and MCP readers share the host's rules and redaction inputs.
#[derive(Clone, Default)]
pub struct ModelTierCatalog {
    pub(crate) tiers: Arc<TierConfig>,
    secrets: Arc<[String]>,
}

impl std::fmt::Debug for ModelTierCatalog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModelTierCatalog")
            .field("tier_overrides_len", &self.tiers.tier_overrides.len())
            .field(
                "member_tier_overrides_len",
                &self.tiers.member_tier_overrides.len(),
            )
            .finish()
    }
}

pub struct LiveService<R, S> {
    pub(crate) evidence: std::sync::Arc<dyn crate::workbench::ImportEvidence>,
    repo: R,
    system: DefaultHostService<S>,
    tiers: Arc<TierConfig>,
    secrets: Arc<[String]>,
    public_dashboard: bool,
    tier_summary: Value,
    verifier_pool_summary: Option<ExternalVerifierPoolConfig>,
    verifier_pool_trusted: Vec<(String, String)>,
    verifier_pool: Option<Arc<verifiers::ExternalVerifierPoolClient>>,
    presence: Arc<crate::presence::PresenceTracker>,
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
            tiers: Arc::new(tiers),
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
            tiers: self.tiers.clone(),
            secrets: self.secrets.clone(),
        }
    }
}

impl ModelTierCatalog {
    /// A nonempty list is essential: the repository interprets an empty
    /// list as unrestricted. U and C share the minimum rank.
    pub(crate) fn eligible_minima(
        &self,
        auth: &AuthContext,
        model_id: &str,
    ) -> Result<Vec<String>, DomainError> {
        let model = self.checked_model(model_id)?;
        let tier = self.tiers.tier_for(
            &model,
            auth.member_id.as_deref().filter(|_| auth.authenticated()),
        );
        Ok(["C", "B", "A", "S"]
            .into_iter()
            .filter(|minimum| tiers::tier_rank(minimum) <= tiers::tier_rank(&tier))
            .map(str::to_owned)
            .collect())
    }

    fn checked_model(&self, id: &str) -> Result<String, DomainError> {
        let normalized = tiers::normalize_model_id(id)?;
        if self.contains_credential(id) {
            return Err(DomainError::BadRequest("invalid model_id".into()));
        }
        Ok(normalized)
    }

    pub(crate) fn contains_credential(&self, text: &str) -> bool {
        scrub(text, &self.secrets) != text
    }

    // Each transport authorizes the caller separately. Prover instances may
    // use the MCP tool even though they cannot access dashboard routes.
    pub(crate) fn query(
        &self,
        auth: &AuthContext,
        model_id: Option<&str>,
    ) -> Result<Value, DomainError> {
        let rules = self
            .tiers
            .rules(auth.member_id.as_deref().filter(|_| auth.authenticated()));
        let mut value = tier_catalog_payload(&rules);
        if let Some(id) = model_id {
            let normalized = self.checked_model(id)?;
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

    pub fn redact_value(&self, value: &mut Value) {
        redact(value, &self.secrets);
    }

    pub async fn maintenance_state(&self) -> Result<pm_domain::MaintenanceState, DomainError> {
        self.repo
            .maintenance()
            .await
            .map_err(DataError::into_domain)
    }

    pub async fn broadcasts_overview(&self, now: f64) -> Result<Value, DomainError> {
        let raw = self
            .repo
            .broadcasts_overview(now)
            .await
            .map_err(DataError::into_domain)?;
        Ok(verifiers::project_broadcasts_overview(raw, &self.secrets))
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

/// Planner MCP shares the exact leaderboard projection without constructing
/// the HTTP-facing LiveService, whose system adapter is unrelated to MCP.
pub(crate) async fn leaderboard_for_repo<R: ClusterRepository>(
    repo: &R,
    now: f64,
) -> Result<Value, DomainError> {
    let raw = repo
        .leaderboard_projection(now, 90.0)
        .await
        .map_err(DataError::into_domain)?;
    let report = aggregate(
        &raw.contributions,
        &presence::legacy_online_members(&raw),
        &[],
        Boards::Full,
    )?;
    let boards = report.leaderboards;
    let members = boards.get("members").cloned().unwrap_or_else(|| json!([]));
    Ok(json!({
        "tasks_total": raw.tasks.len(),
        "tasks_merged": raw.totals.tasks_merged,
        "members": members,
        "models": boards.get("models").cloned().unwrap_or_else(|| json!([])),
        "harnesses": boards.get("harnesses").cloned().unwrap_or_else(|| json!([])),
        "scoring_formula": boards.get("scoring_formula").cloned().unwrap_or(Value::Null),
        "leaderboard_markdown": leaderboard_markdown(&members),
    }))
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
            payload["planner_can_approve_replan"] = json!(true);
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
        let raw = self
            .repo
            .live_projection_with_details(now, online_window_seconds, !public, tasks_summary)
            .await
            .map_err(DataError::into_domain)?;
        let mut tasks = Vec::new();
        if tasks_summary {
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
                let entry = crate::workbench::summary(
                    task.clone(),
                    nodes,
                    self.evidence.as_ref(),
                    failures,
                );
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
        let verifier_pool = self.fetch_verifier_pool().await;
        let mut value = snapshot::project(
            self,
            raw,
            tasks,
            snapshot::Window {
                now,
                started: host_started_at.unwrap_or(now),
                seconds: online_window_seconds,
                public,
                tasks_summary,
                leaderboards,
                viewer_member: auth.member_id.clone(),
                admin: auth.is_host_admin(),
            },
            verifier_pool.as_ref(),
        )?;
        redact(&mut value, &self.secrets);
        Ok(LiveSnapshot {
            etag: snapshot_etag(&value, public),
            payload: value,
        })
    }

    /// Cross-task leaderboard for `GET /api/leaderboard` (#416 E).
    ///
    /// The retired readable surface of `service.get_leaderboard`: task counts,
    /// the live member/model/harness breakdowns and the acknowledgment Markdown,
    /// built from the same contribution projection the dashboard uses. The
    /// route layer gates authentication; the payload itself is role-independent.
    pub async fn leaderboard(
        &self,
        now: f64,
        online_window_seconds: f64,
    ) -> Result<Value, DomainError> {
        let raw = self
            .repo
            .leaderboard_projection(now, online_window_seconds)
            .await
            .map_err(DataError::into_domain)?;
        let report = aggregate(
            &raw.contributions,
            &self.online_member_keys(&raw, now, online_window_seconds),
            &self.tiers.tier_overrides,
            Boards::Full,
        )?;
        let leaderboards = report.leaderboards;
        let members = leaderboards
            .get("members")
            .cloned()
            .unwrap_or_else(|| json!([]));
        let mut value = json!({
            "tasks_total": raw.tasks.len(),
            "tasks_merged": raw.totals.tasks_merged,
            "members": members,
            "models": leaderboards.get("models").cloned().unwrap_or_else(|| json!([])),
            "harnesses": leaderboards.get("harnesses").cloned().unwrap_or_else(|| json!([])),
            "scoring_formula": leaderboards.get("scoring_formula").cloned().unwrap_or(Value::Null),
            "leaderboard_markdown": leaderboard_markdown(&members),
        });
        redact(&mut value, &self.secrets);
        Ok(value)
    }

    /// Bounded verifier pool health summary for `GET /api/verifiers` (#1003).
    pub async fn cluster_verifiers(
        &self,
        auth: &AuthContext,
        _now: f64,
    ) -> Result<LiveSnapshot, DomainError> {
        self.authorize(auth, ReadRoute::Verifiers)?;
        let pool = self.fetch_verifier_pool().await;
        verifiers::project_verifier_pool(self, pool.as_ref())
    }

    /// Admin overview live summary (`AdminOverview.live`, #1003).
    /// Intentionally excludes worker hardware fields from `live.workers`.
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
        let snapshot = self
            .cluster_live_sections(
                auth,
                now,
                false,
                host_started_at,
                online_window_seconds,
                LiveSections::Dashboard {
                    tasks_summary: false,
                    leaderboards: true,
                },
            )
            .await?;
        let verifier_mode = snapshot.payload["online"]["verifiers"]["verifier_mode"]
            .as_str()
            .unwrap_or("remote");
        let mut summary = verifiers::project_admin_live(&snapshot.payload, verifier_mode);
        redact(&mut summary, &self.secrets);
        Ok(summary)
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
                    "pmt_",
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

/// Retired `service.member_markdown` + `get_leaderboard` assembly, verbatim:
/// the board header plus one indented line per member, or the empty-board line.
fn leaderboard_markdown(members: &Value) -> String {
    let mut lines: Vec<String> = Vec::new();
    if let Some(rows) = members.as_array() {
        for row in rows {
            let Some(name) = row.get("member").and_then(Value::as_str) else {
                continue;
            };
            let float_of = |key: &str| row.get(key).and_then(Value::as_f64).unwrap_or(0.0);
            // Token totals can exceed u64. Preserve the exact integer from the
            // aggregate instead of silently rendering it as zero.
            let int_of = |key: &str| {
                row.get(key)
                    .filter(|v| v.is_number())
                    .map_or_else(|| "0".into(), Value::to_string)
            };
            lines.push(format!(
                "    {} | {:.2} pts ({:.1}%) | {} leaves, {} decompositions, {} handoffs, {} replan triggers | {} exploration events ({} exploration tokens) | {:.2} active min [SERVER-MEASURED] | {} tokens [SELF-REPORTED]",
                collapse_whitespace(&pm_domain::clean_peer_text(name)),
                float_of("total_score"),
                float_of("share_pct"),
                int_of("verified_leaves"),
                int_of("accepted_decompositions"),
                int_of("assisted_handoffs"),
                int_of("useful_replan_triggers"),
                int_of("research_events"),
                int_of("research_self_reported_tokens"),
                float_of("active_minutes"),
                int_of("self_reported_tokens"),
            ));
        }
    }
    if lines.is_empty() {
        lines.push("No contributions yet.".to_string());
    }
    let mut board = vec!["### ProofMesh leaderboard".to_string(), String::new()];
    board.extend(lines);
    board.join("\n")
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod leaderboard_tests {
    use super::*;

    fn member_row(member: &str, total: f64, share: f64) -> Value {
        json!({
            "member": member,
            "total_score": total,
            "share_pct": share,
            "verified_leaves": 3,
            "accepted_decompositions": 1,
            "assisted_handoffs": 2,
            "useful_replan_triggers": 0,
            "research_events": 4,
            "research_self_reported_tokens": 1000,
            "active_minutes": 12.5,
            "self_reported_tokens": 20000,
        })
    }

    #[test]
    fn board_renders_the_retired_member_line() {
        let members = json!([member_row("Ada", 14.0, 87.5)]);
        let board = leaderboard_markdown(&members);
        assert!(board.starts_with("### ProofMesh leaderboard\n\n"));
        assert!(board.contains(
            "    Ada | 14.00 pts (87.5%) | 3 leaves, 1 decompositions, 2 handoffs, 0 replan triggers | 4 exploration events (1000 exploration tokens) | 12.50 active min [SERVER-MEASURED] | 20000 tokens [SELF-REPORTED]"
        ));
    }

    #[test]
    fn markdown_matches_wide_json_counts() {
        let amount = (1u128 << 64) + 7;
        let mut member = member_row("Ada", 14., 100.);
        member["self_reported_tokens"] = json!(amount);
        member["research_self_reported_tokens"] = json!(amount - 1);
        let board = leaderboard_markdown(&json!([member]));
        assert!(board.contains(&format!("{amount} tokens [SELF-REPORTED]")));
        assert!(board.contains(&format!("{} exploration tokens", amount - 1)));
    }

    #[test]
    fn empty_board_says_so() {
        assert_eq!(
            leaderboard_markdown(&json!([])),
            "### ProofMesh leaderboard\n\nNo contributions yet."
        );
        assert!(leaderboard_markdown(&Value::Null).contains("No contributions yet."));
    }

    #[test]
    fn member_names_get_the_legacy_whitespace_treatment() {
        let members = json!([member_row("  Ada   Lovelace ", 1.0, 1.0)]);
        assert!(leaderboard_markdown(&members).contains("    Ada Lovelace |"));
    }

    struct StubClusterRepo;

    #[async_trait::async_trait]
    impl ClusterRepository for StubClusterRepo {
        async fn health_check(&self) -> Result<(), DataError> {
            Ok(())
        }
        async fn maintenance(&self) -> Result<pm_domain::MaintenanceState, DataError> {
            Ok(pm_domain::MaintenanceState::default())
        }
        async fn schedule_policy(&self, _now: f64) -> Result<SchedulePolicyRecord, DataError> {
            Ok(SchedulePolicyRecord::default())
        }
        async fn notice_feed(
            &self,
            _now: f64,
            _query: &pm_domain::NoticeFeedQuery,
        ) -> Result<Vec<pm_domain::SiteNoticeRecord>, DataError> {
            Ok(Vec::new())
        }
        async fn cluster_live_snapshot(
            &self,
            _now: f64,
            _online_window_seconds: f64,
        ) -> Result<ClusterLiveRaw, DataError> {
            Ok(ClusterLiveRaw::default())
        }
        async fn live_projection_with_details(
            &self,
            _now: f64,
            _online_window_seconds: f64,
            _private: bool,
            _task_details: bool,
        ) -> Result<ClusterLiveRaw, DataError> {
            let mut raw = ClusterLiveRaw::default();
            raw.contributions.nodes.push(pm_domain::ContributionNode {
                node_id: "leaf".into(),
                contributor: Some("PrivateHandle".into()),
                difficulty: "hard".into(),
                status: "VERIFIED".into(),
                ..Default::default()
            });
            Ok(raw)
        }
        async fn dispatch_tasks(
            &self,
            _backend: &str,
        ) -> Result<Vec<pm_domain::DispatchTaskRow>, DataError> {
            Ok(Vec::new())
        }
        async fn dispatch_nodes(
            &self,
            _task_id: &str,
            _now: f64,
        ) -> Result<Vec<pm_domain::DispatchNodeRow>, DataError> {
            Ok(Vec::new())
        }
        async fn negative_cache_families(
            &self,
            _task_id: &str,
        ) -> Result<Vec<(String, String)>, DataError> {
            Ok(Vec::new())
        }
        async fn skeleton_holes(
            &self,
            _task_id: &str,
        ) -> Result<Vec<pm_domain::SkeletonHoleReceipt>, DataError> {
            Ok(Vec::new())
        }
        async fn broadcasts_overview(
            &self,
            _now: f64,
        ) -> Result<pm_domain::BroadcastOverviewRaw, DataError> {
            Ok(pm_domain::BroadcastOverviewRaw {
                schedule: SchedulePolicyRecord::default(),
                notices: Vec::new(),
                leases: Vec::new(),
            })
        }
    }

    #[tokio::test]
    async fn live_service_surfaces_external_verifiers_with_privacy_boundary() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let body = r#"{"online_workers":1,"ready_workers":1,"busy_workers":0,"queued_jobs":2,"workers":[{"worker_id":"draft-abc123","display_name":"home-lean-01","member_id":"Crescent12138","ready":true,"busy":false,"jobs_completed":4,"last_seen":1700000110}]}"#;
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let info = RuntimeInfo {
            service: pm_domain::SERVICE_NAME.to_string(),
            version: pm_domain::HOST_VERSION.to_string(),
            api_mode: "headless".to_string(),
            database_backend: "postgresql".to_string(),
            backend: "lean".to_string(),
            verifier_mode: "remote".to_string(),
            public_dashboard: true,
            auth_required: true,
            github_login: false,
            endpoints: pm_domain::RuntimeEndpoints::default(),
        };
        let cfg = StaticTokenConfig {
            public_dashboard: true,
            ..Default::default()
        };
        let svc = LiveService::new(
            StubClusterRepo,
            pm_data::MockSystemRepository::new(info),
            &cfg,
            TierConfig::default(),
        )
        .with_verifier_pool(ExternalVerifierPoolConfig {
            url: format!("http://{addr}"),
            token: Some("draft-pool-secret-0123456789abcdef".into()),
        });

        let anon = AuthContext::default();
        let admin = AuthContext {
            member_id: Some("Ops".into()),
            roles: BTreeSet::from(["admin".into()]),
            primary_role: Some("admin".into()),
            ..Default::default()
        };

        let online_only = svc
            .cluster_live_sections(
                &anon,
                1700000120.0,
                true,
                Some(1700000000.0),
                300.0,
                LiveSections::Online,
            )
            .await
            .unwrap();
        assert_eq!(online_only.payload["online"]["total_nodes"], 1);

        let public_snap = svc
            .cluster_live(&anon, 1700000120.0, true, Some(1700000000.0), 300.0)
            .await
            .unwrap();
        assert_eq!(public_snap.payload["online"]["total_nodes"], 1);
        assert_eq!(public_snap.payload["online"]["role_counts"]["verifier"], 1);
        assert_eq!(
            public_snap.payload["online"]["verifiers"]["online_workers"],
            1
        );
        assert_eq!(
            public_snap.payload["online"]["verifiers"]["jobs"]["QUEUED"],
            2
        );
        assert_eq!(public_snap.payload["leaderboards"]["verifiers"], json!([]));
        assert_eq!(public_snap.payload["leaderboards"]["members"], json!([]));
        let private = svc
            .cluster_live(&admin, 1700000120.0, false, None, 300.0)
            .await
            .unwrap();
        let rows = &private.payload["leaderboards"]["members"];
        assert_eq!(rows[0]["member"], "PrivateHandle");
        assert_ne!(public_snap.etag, private.etag);
        let public_json = public_snap.payload.to_string();
        assert!(!public_json.contains("draft-abc123"));
        assert!(!public_json.contains("home-lean-01"));
        assert!(!public_json.contains("Crescent12138"));

        let admin_live = svc
            .admin_live_summary(&admin, 1700000120.0, Some(1700000000.0), 300.0)
            .await
            .unwrap();
        let admin_workers = admin_live["workers"].as_array().unwrap();
        assert_eq!(admin_workers.len(), 1);
        assert_eq!(admin_workers[0]["worker_id"], "draft-abc123");
        assert_eq!(admin_workers[0]["display_name"], "home-lean-01");
        assert_eq!(admin_workers[0]["member_id"], "Crescent12138");
        assert!(admin_workers[0].get("hardware").is_none());

        let pool = svc.cluster_verifiers(&admin, 1700000120.0).await.unwrap();
        assert_eq!(pool.payload["jobs"]["QUEUED"], 2);
        let workers = pool.payload["workers"].as_array().unwrap();
        assert_eq!(workers.len(), 1);
        assert_eq!(workers[0]["worker_id"], "draft-abc123");
        assert_eq!(workers[0]["display_name"], "home-lean-01");
        assert_eq!(workers[0]["member_id"], "Crescent12138");
        assert_eq!(workers[0]["jobs_completed"], 4);

        let own = svc.member_verifiers("crescent12138").await;
        assert_eq!(own.len(), 1);
        assert_eq!(own[0]["worker_id"], "draft-abc123");
        assert_eq!(own[0]["display_name"], "home-lean-01");
        assert!(own[0].get("hardware").is_none());
        assert!(svc.member_verifiers("someone-else").await.is_empty());
    }
}
