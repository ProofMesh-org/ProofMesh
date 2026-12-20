//! Read-only credential resolution. Transport adapters select the route before authorization.
use crate::oauth::OAuthManager;
use pm_data::{AuthRepository, DataError};
use pm_domain::{
    CheckpointEvent, CheckpointOutcome, DomainError, GitHubMemberRecord, GitHubPolicyRecord,
    CHECKPOINT_TARGET,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

pub const VERIFIER_ROLES: &[&str] = &["verifier", "draft_verifier", "trusted_verifier"];

#[derive(Clone, Default)]
pub struct StaticTokenConfig {
    pub host_token: Option<String>,
    pub members: BTreeMap<String, StaticMember>,
    pub public_dashboard: bool,
    pub github_login: bool,
    pub github_enforced: bool,
}

#[derive(Clone)]
pub struct StaticMember {
    pub member_id: String,
    pub roles: Vec<String>,
}

pub enum Credentials<'a> {
    Anonymous,
    Bearer(&'a str),
}

#[derive(Clone, Debug, Default)]
pub struct AuthContext {
    pub member_id: Option<String>,
    pub roles: BTreeSet<String>,
    pub primary_role: Option<String>,
    pub trusted_verifier: bool,
    pub instance_enabled: Option<bool>,
    pub agent_id: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ReadRoute {
    Health,
    Runtime,
    PublicLive,
    PrivateLive,
    ModelTiers,
    SiteNotices,
    Notices,
    Tasks,
    /// Public and member read-only browsing on `/api/v4/projects` (#969).
    ProjectsRead,
    /// Member-level toolkit catalog search (`GET /api/toolkit/search`, #416 E).
    ToolkitSearch,
    /// Cross-task leaderboard (`GET /api/leaderboard`, #416 E).
    Leaderboard,
    /// Cross-task dispatch queue (`GET /api/dispatch/queue`, #416 E).
    DispatchQueue,
    /// Result patrol queue and digest (`GET /api/patrol/candidates`,
    /// `GET /api/patrol/digest`, #642). Any authenticated role reads, the
    /// same retired dispatch convention as [`ReadRoute::DispatchQueue`];
    /// the write routes (`/api/patrol/candidates/review`, `/api/patrol/run`)
    /// gate planner/admin themselves on top of this read authorization.
    PatrolQueue,
    /// Goldbach sync health (`GET /api/goldbach/sync-health`, #726). Any
    /// authenticated role reads the discovery snapshot, mirroring the patrol
    /// read convention; the route never mutates state.
    SyncHealth,
    /// Goldbach reflux congestion takeover list (`GET /api/goldbach/reflux-congestion`,
    /// #726). Any authenticated role reads the congestion snapshot, mirroring
    /// the sync-health convention; the route never mutates state.
    RefluxCongestion,
    /// Goldbach task breaker snapshot and paused population
    /// (`GET /api/goldbach/task-breaker`, #726). Any authenticated role
    /// reads it, mirroring the sync-health convention; the route never
    /// mutates state.
    TaskBreaker,
    Metrics,
}

impl ReadRoute {
    fn public_dashboard(self) -> bool {
        matches!(
            self,
            Self::PublicLive | Self::Runtime | Self::SiteNotices | Self::ModelTiers
        )
    }
}

impl AuthContext {
    pub fn authenticated(&self) -> bool {
        self.primary_role.is_some()
    }
    pub fn planner(&self) -> bool {
        self.roles.contains("planner") || self.roles.contains("admin")
    }
    pub fn verifier_only(&self) -> bool {
        self.authenticated()
            && self
                .roles
                .iter()
                .all(|r| VERIFIER_ROLES.contains(&r.as_str()))
    }
    pub fn to_worker_caller(&self) -> pm_domain::WorkerCaller {
        pm_domain::WorkerCaller {
            member_id: self.member_id.clone(),
            trusted_verifier: self.trusted_verifier,
            roles: self.roles.iter().cloned().collect(),
        }
    }
    /// True when the caller is a named admin or the authenticated Host token
    /// `("planner", None)`, matching `proofmesh/server.py:504`.
    pub fn is_host_admin(&self) -> bool {
        self.primary_role.as_deref() == Some("admin")
            || (self.primary_role.as_deref() == Some("planner") && self.member_id.is_none())
    }
    /// Derives a [`pm_domain::PlannerActor`] for Planner write routes, enforcing
    /// authentication, non-instance scope, and `planner`/`admin` role.
    pub fn to_planner_actor(&self) -> Result<pm_domain::PlannerActor, DomainError> {
        if !self.authenticated() {
            return Err(unauthorized());
        }
        if self.instance_enabled.is_some() {
            return Err(DomainError::Forbidden(
                "instance credential is limited to its Prover session".into(),
            ));
        }
        let Some(role) = self
            .primary_role
            .as_deref()
            .filter(|r| matches!(*r, "planner" | "admin"))
        else {
            return Err(DomainError::Forbidden("planner role required".into()));
        };
        Ok(pm_domain::PlannerActor {
            role: role.to_string(),
            member_id: self.member_id.clone(),
        })
    }
    pub fn authorize(&self, route: ReadRoute) -> Result<(), DomainError> {
        if route == ReadRoute::Metrics {
            if !self.authenticated() {
                return Err(DomainError::Unauthorized(
                    "metrics require an authenticated admin credential".into(),
                ));
            }
            if self.instance_enabled.is_some() {
                return Err(DomainError::Forbidden(
                    "instance credential is limited to its Prover session".into(),
                ));
            }
            if self.primary_role.as_deref() != Some("admin") {
                return Err(DomainError::Forbidden(
                    "metrics require an authenticated admin credential".into(),
                ));
            }
            return Ok(());
        }
        if !self.authenticated() && !route.public_dashboard() && route != ReadRoute::ProjectsRead {
            return Err(unauthorized());
        }
        if self.instance_enabled.is_some() {
            return Err(DomainError::Forbidden(
                "instance credential is limited to its Prover session".into(),
            ));
        }
        if self.verifier_only()
            && matches!(
                route,
                ReadRoute::Tasks
                    | ReadRoute::ProjectsRead
                    | ReadRoute::Runtime
                    | ReadRoute::ToolkitSearch
                    | ReadRoute::PatrolQueue
                    | ReadRoute::SyncHealth
                    | ReadRoute::RefluxCongestion
                    | ReadRoute::TaskBreaker
            )
        {
            return Err(DomainError::Forbidden(
                "verifier role restricted to worker endpoints".into(),
            ));
        }
        if route == ReadRoute::ProjectsRead
            && self.authenticated()
            && self.member_id.as_deref().is_none_or(str::is_empty)
        {
            return Err(DomainError::Forbidden("named_member_required".into()));
        }
        Ok(())
    }
}

fn unauthorized() -> DomainError {
    DomainError::Unauthorized("bearer token required".into())
}
fn digest(secret: &str) -> String {
    hex::encode(Sha256::digest(secret.as_bytes()))
}
/// Computes the canonical lowercase hex SHA-256 digest of a bearer credential
/// (matching `proofmesh/invites.py::digest`).
pub fn sha256_bearer(secret: &str) -> String {
    digest(secret)
}

fn identity(member: Option<String>, grants: &[String]) -> Result<AuthContext, DomainError> {
    let roles: BTreeSet<_> = grants
        .iter()
        .map(|r| {
            if r == "verifier" {
                "draft_verifier".into()
            } else {
                r.clone()
            }
        })
        .collect();
    let mut primary = roles
        .iter()
        .filter(|r| !VERIFIER_ROLES.contains(&r.as_str()));
    let first = primary.next();
    if roles.is_empty()
        || primary.next().is_some()
        || first.is_some_and(|r| !matches!(r.as_str(), "prover" | "planner" | "admin"))
        || roles.len() - usize::from(first.is_some()) > 1
    {
        return Err(DomainError::Internal("invalid member roles".into()));
    }
    let primary_role = first.or(roles.first()).cloned();
    Ok(AuthContext {
        trusted_verifier: roles.contains("trusted_verifier"),
        roles,
        primary_role,
        member_id: member,
        ..Default::default()
    })
}

pub struct AuthService<R> {
    repo: R,
    public_dashboard: bool,
    github_login: bool,
    github_enforced: bool,
    host_hash: Option<String>,
    members: BTreeMap<String, StaticMember>,
    oauth: Arc<OAuthManager>,
}
impl<R: AuthRepository> AuthService<R> {
    pub fn new(repo: R, config: StaticTokenConfig) -> Self {
        Self {
            repo,
            public_dashboard: config.public_dashboard,
            github_login: config.github_login,
            github_enforced: config.github_enforced,
            host_hash: config
                .host_token
                .filter(|s| !s.is_empty())
                .map(|s| digest(&s)),
            members: config
                .members
                .into_iter()
                .filter(|(s, _)| !s.is_empty())
                .map(|(s, m)| (digest(&s), m))
                .collect(),
            oauth: Arc::new(OAuthManager::new()),
        }
    }

    pub fn with_oauth(mut self, oauth: Arc<OAuthManager>) -> Self {
        self.oauth = oauth;
        self
    }

    fn static_identity(&self, hash: &str) -> Result<Option<AuthContext>, DomainError> {
        if self.host_hash.as_deref() == Some(hash) {
            let mut ctx = identity(None, &["planner".into()])?;
            ctx.trusted_verifier = true;
            return Ok(Some(ctx));
        }
        self.members
            .get(hash)
            .map(|member| {
                let mut ctx = identity(Some(member.member_id.clone()), &member.roles)?;
                ctx.trusted_verifier |=
                    ctx.roles.contains("admin") || member.roles.iter().any(|r| r == "verifier");
                Ok(ctx)
            })
            .transpose()
    }

    async fn legacy_allowed(
        &self,
        policy: &GitHubPolicyRecord,
        member: Option<&str>,
        now: f64,
    ) -> Result<bool, DomainError> {
        if policy.legacy_deadline.is_some_and(|end| end <= now) {
            return Ok(false);
        }
        match member {
            Some(m) => Ok(!self
                .repo
                .github_member(m)
                .await
                .map_err(DataError::into_domain)?
                .is_some_and(|m| m.legacy_blocked)),
            None => Ok(true),
        }
    }

    async fn web_session(
        &self,
        hash: &str,
        now: f64,
    ) -> Result<Option<Option<AuthContext>>, DomainError> {
        let Some(session) = self
            .repo
            .github_session(hash, now)
            .await
            .map_err(DataError::into_domain)?
        else {
            return Ok(None);
        };
        let bound = match session.member {
            Some(m) if m.roles.is_empty() => return Ok(None),
            Some(m) => {
                let mut ctx = identity(Some(m.member_id), &m.roles)?;
                ctx.trusted_verifier |= ctx.roles.contains("admin");
                Some(ctx)
            }
            None => None,
        };
        Ok(Some(bound))
    }

    async fn web(&self, hash: &str, now: f64) -> Result<Option<AuthContext>, DomainError> {
        Ok(self.web_session(hash, now).await?.flatten())
    }
    async fn device(&self, hash: &str) -> Result<Option<AuthContext>, DomainError> {
        let Some(d) = self
            .repo
            .github_device(hash)
            .await
            .map_err(DataError::into_domain)?
        else {
            return Ok(None);
        };
        let Some(GitHubMemberRecord {
            member_id, roles, ..
        }) = d.member
        else {
            return Ok(None);
        };
        let permitted = pm_domain::available_roles(&roles).contains(&d.role);
        permitted
            .then(|| identity(Some(member_id), &[d.role]))
            .transpose()
    }

    async fn instance(
        &self,
        hash: &str,
        now: f64,
        policy: &GitHubPolicyRecord,
    ) -> Result<Option<AuthContext>, DomainError> {
        let Some(slot) = self
            .repo
            .prover_instance(hash)
            .await
            .map_err(DataError::into_domain)?
        else {
            return Ok(None);
        };
        let Some(parent) = slot
            .issuer_hash
            .filter(|_| slot.last_seen_at.is_some_and(|seen| seen > now - 60.0))
        else {
            return Ok(None);
        };
        let github = match self.web(&parent, now).await? {
            Some(ctx) => Some(ctx),
            None => self.device(&parent).await?,
        };
        let participant = |ctx: &AuthContext| {
            ctx.member_id.as_ref() == Some(&slot.member_id)
                && (ctx.planner() || ctx.roles.contains("prover"))
        };
        if !github.as_ref().is_some_and(participant) {
            if !self
                .legacy_allowed(policy, Some(&slot.member_id), now)
                .await?
            {
                return Ok(None);
            }
            if !self
                .static_identity(&parent)?
                .as_ref()
                .is_some_and(participant)
            {
                let issuer = self
                    .repo
                    .member_token(&parent)
                    .await
                    .map_err(DataError::into_domain)?;
                if issuer.as_ref().map(|m| &m.member_id) != Some(&slot.member_id) {
                    return Ok(None);
                }
                // A dynamic member token only backs a Prover instance when the issuer
                // itself holds a Prover-capable role; a verifier-only issuer must not
                // escalate into a prover session.
                let issuer_has_prover = issuer.as_ref().is_some_and(|m| {
                    m.roles
                        .iter()
                        .any(|r| matches!(r.as_str(), "prover" | "planner" | "admin"))
                });
                if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO)
                    && !issuer_has_prover
                {
                    let ev = CheckpointEvent::new("service", "account_auth", "auth.resolve.done")
                        .outcome(CheckpointOutcome::Ok)
                        .member_id(Some(slot.member_id.as_str()))
                        .anomaly("instance_non_prover_issuer")
                        .detail_kv("auth_kind", json!("prover_instance"))
                        .detail_kv("agent_id", json!(slot.agent_id))
                        .detail_kv("issuer_roles", json!(issuer.as_ref().map(|m| &m.roles)));
                    tracing::info!(
                        target: CHECKPOINT_TARGET,
                        checkpoint_json = %ev.to_json_line()
                    );
                }
                if !issuer_has_prover {
                    return Ok(None);
                }
            }
        }
        let mut ctx = identity(Some(slot.member_id), &["prover".into()])?;
        ctx.instance_enabled = Some(slot.enabled);
        ctx.agent_id = Some(slot.agent_id);
        Ok(Some(ctx))
    }
    /// Resolve a read route in one step. A public dashboard reader with an
    /// unrecognized credential receives the same view as an anonymous reader.
    pub async fn authorize(
        &self,
        credentials: Credentials<'_>,
        route: ReadRoute,
        now: f64,
    ) -> Result<AuthContext, DomainError> {
        let allow_unbound_web = route == ReadRoute::ProjectsRead;
        let resolved = self
            .resolve_identity_inner(credentials, now, allow_unbound_web)
            .await;
        let ctx = match resolved {
            Err(DomainError::Unauthorized(_))
                if self.public_dashboard && route.public_dashboard() =>
            {
                AuthContext::default()
            }
            result => result?,
        };
        ctx.authorize(route)?;
        Ok(ctx)
    }

    /// Resolve a credential for MCP (`POST /mcp`) and verification-job endpoints
    /// (`POST /api/verification-jobs`, `GET /api/verification-jobs/{id}`).
    ///
    /// Unlike [`Self::authenticate_strict`], Prover instance credentials
    /// (`pm_inst_*` / `pm_agent_*`) are permitted, while anonymous callers receive
    /// `401` and verifier-only tokens receive `403`.
    pub async fn authenticate_mcp(
        &self,
        credentials: Credentials<'_>,
        now: f64,
    ) -> Result<AuthContext, DomainError> {
        let ctx = match credentials {
            Credentials::Bearer(secret) if secret.starts_with("pmo_") => {
                let (member_id, granted) = self.oauth.access(secret, now).await?;
                let member = self
                    .repo
                    .github_member(&member_id)
                    .await
                    .map_err(DataError::into_domain)?
                    .ok_or_else(unauthorized)?;
                let roles: Vec<_> = member
                    .roles
                    .into_iter()
                    .filter(|r| granted.contains(r))
                    .collect();
                if roles.is_empty() {
                    return Err(DomainError::Forbidden(
                        "OAuth grant no longer permits any current role".into(),
                    ));
                }
                identity(Some(member_id), &roles)?
            }
            _ => self.resolve_identity(credentials, now).await?,
        };
        if !ctx.authenticated() {
            return Err(unauthorized());
        }
        if ctx.verifier_only() {
            return Err(DomainError::Forbidden(
                "verifier role restricted to worker endpoints".into(),
            ));
        }
        Ok(ctx)
    }

    /// Resolve a credential for private write/control routes (such as `/api/verifiers/*`
    /// and `/api/admin/*`). Rejects anonymous callers with `401` and Prover instance
    /// credentials with `403`.
    pub async fn authenticate_strict(
        &self,
        credentials: Credentials<'_>,
        now: f64,
    ) -> Result<AuthContext, DomainError> {
        let ctx = self.resolve_identity(credentials, now).await?;
        if !ctx.authenticated() {
            return Err(unauthorized());
        }
        if ctx.instance_enabled.is_some() {
            return Err(DomainError::Forbidden(
                "instance credential is limited to its Prover session".into(),
            ));
        }
        Ok(ctx)
    }

    pub async fn resolve_identity(
        &self,
        credentials: Credentials<'_>,
        now: f64,
    ) -> Result<AuthContext, DomainError> {
        self.resolve_identity_inner(credentials, now, false).await
    }

    async fn resolve_identity_inner(
        &self,
        credentials: Credentials<'_>,
        now: f64,
        allow_unbound_web: bool,
    ) -> Result<AuthContext, DomainError> {
        let Credentials::Bearer(secret) = credentials else {
            return if self.public_dashboard || allow_unbound_web {
                Ok(AuthContext::default())
            } else {
                Err(unauthorized())
            };
        };
        let hash = digest(secret);
        if secret.starts_with("pmx_")
            && !self.members.contains_key(&hash)
            && self.host_hash.as_ref() != Some(&hash)
        {
            if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
                let ev = CheckpointEvent::new("service", "account_auth", "auth.resolve.done")
                    .outcome(CheckpointOutcome::Dropped)
                    .error_code(Some("pmx_restricted_to_mcp"))
                    .anomaly("pmx_non_mcp_rejected")
                    .detail_kv("auth_kind", json!("pmx_delegation"));
                tracing::info!(
                    target: CHECKPOINT_TARGET,
                    checkpoint_json = %ev.to_json_line()
                );
            }
            return Err(DomainError::Forbidden(
                "research credential restricted to MCP".into(),
            ));
        }
        let policy = self
            .repo
            .github_policy()
            .await
            .map_err(DataError::into_domain)?;
        let enforced = self.github_enforced || policy.enforced;
        let legacy_open = !enforced || !policy.legacy_deadline.is_some_and(|end| end <= now);
        let mut legacy = if legacy_open {
            self.static_identity(&hash)?
        } else {
            None
        };
        if legacy.is_none() {
            if secret.starts_with("pm_web_") && self.github_login {
                return match self.web_session(&hash, now).await? {
                    Some(Some(ctx)) => Ok(ctx),
                    Some(None) if allow_unbound_web => Ok(AuthContext::default()),
                    _ => Err(unauthorized()),
                };
            }
            if secret.starts_with("pm_recovery_") && enforced {
                return self.web(&hash, now).await?.ok_or_else(unauthorized);
            }
            if self.github_login
                && (secret.starts_with("pm_dev_") || secret.starts_with("pm_device_"))
            {
                return self.device(&hash).await?.ok_or_else(unauthorized);
            }
            if secret.starts_with("pm_inst_") || secret.starts_with("pm_agent_") {
                return self
                    .instance(&hash, now, &policy)
                    .await?
                    .ok_or_else(unauthorized);
            }
            if legacy_open {
                if let Some(m) = self
                    .repo
                    .member_token(&hash)
                    .await
                    .map_err(DataError::into_domain)?
                {
                    legacy = Some(identity(Some(m.member_id), &m.roles)?);
                }
            }
        }
        let ctx = legacy.ok_or_else(unauthorized)?;
        if enforced
            && !self
                .legacy_allowed(&policy, ctx.member_id.as_deref(), now)
                .await?
        {
            return Err(unauthorized());
        }
        Ok(ctx)
    }
}

#[cfg(test)]
mod instance_role_tests {
    use super::*;
    use async_trait::async_trait;
    use pm_domain::*;

    struct FakeAuthRepo {
        issuer_roles: Vec<String>,
    }

    #[async_trait]
    impl AuthRepository for FakeAuthRepo {
        async fn member_token(
            &self,
            _token_hash: &str,
        ) -> Result<Option<MemberTokenRecord>, DataError> {
            Ok(Some(MemberTokenRecord {
                token_id: "tok".into(),
                member_id: "m1".into(),
                role: self.issuer_roles.first().cloned().unwrap_or_default(),
                roles: self.issuer_roles.clone(),
                created_at: 0.0,
                last_used_at: None,
            }))
        }
        async fn github_policy(&self) -> Result<GitHubPolicyRecord, DataError> {
            Ok(GitHubPolicyRecord::default())
        }
        async fn github_member(
            &self,
            _member_id: &str,
        ) -> Result<Option<GitHubMemberRecord>, DataError> {
            Ok(None)
        }
        async fn github_session(
            &self,
            _session_hash: &str,
            _now: f64,
        ) -> Result<Option<GitHubSessionRecord>, DataError> {
            Ok(None)
        }
        async fn github_device(
            &self,
            _token_hash: &str,
        ) -> Result<Option<GitHubDeviceRecord>, DataError> {
            Ok(None)
        }
        async fn prover_instance(
            &self,
            _session_hash: &str,
        ) -> Result<Option<ProverInstanceRecord>, DataError> {
            Ok(Some(ProverInstanceRecord {
                member_id: "m1".into(),
                slot: 1,
                agent_id: "agent-1".into(),
                enabled: true,
                issuer_hash: Some("issuer".into()),
                last_seen_at: Some(100.0),
            }))
        }
    }

    fn service(issuer_roles: &[&str]) -> AuthService<FakeAuthRepo> {
        AuthService::new(
            FakeAuthRepo {
                issuer_roles: issuer_roles.iter().map(|r| r.to_string()).collect(),
            },
            StaticTokenConfig::default(),
        )
    }

    // #410 §3: a dynamic member token must only back a Prover instance when the
    // issuer itself holds a Prover-capable role; a verifier-only issuer must not
    // escalate into a prover session.
    #[tokio::test]
    async fn verifier_only_dynamic_issuer_cannot_back_prover_instance() {
        let svc = service(&["verifier", "trusted_verifier"]);
        let ctx = svc
            .instance("sess", 100.0, &GitHubPolicyRecord::default())
            .await
            .unwrap();
        assert!(
            ctx.is_none(),
            "verifier-only issuer escalated to a prover session"
        );
    }

    #[tokio::test]
    async fn prover_capable_dynamic_issuer_backs_prover_instance() {
        let svc = service(&["prover"]);
        let ctx = svc
            .instance("sess", 100.0, &GitHubPolicyRecord::default())
            .await
            .unwrap()
            .expect("prover-capable issuer should resolve");
        assert_eq!(ctx.member_id.as_deref(), Some("m1"));
        assert!(ctx.roles.contains("prover"));
        assert_eq!(ctx.agent_id.as_deref(), Some("agent-1"));
        assert_eq!(ctx.instance_enabled, Some(true));
    }
}
