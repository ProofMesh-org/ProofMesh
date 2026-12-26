//! Read-only credential resolution. Transport adapters select the route before authorization.
mod negative_cache;

pub use negative_cache::{
    AuthCacheKind, NegativeAuthCache, DEFAULT_INSTANCE_NEGATIVE_CACHE_TTL,
    DEFAULT_NEGATIVE_CACHE_CAPACITY, DEFAULT_NEGATIVE_CACHE_TTL,
};

use crate::account::constant_time_eq;
use pm_data::{AuthRepository, DataError, MemberTokenLookup};
use pm_domain::{
    normalize_role_token, CheckpointEvent, CheckpointOutcome, DomainError, CHECKPOINT_TARGET,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

pub const VERIFIER_ROLES: &[&str] = &["verifier", "draft_verifier", "trusted_verifier"];

#[derive(Clone, Default)]
pub struct StaticTokenConfig {
    pub host_token: Option<String>,
    pub members: BTreeMap<String, StaticMember>,
    pub public_dashboard: bool,
    pub github_login: bool,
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
    pub via_pat: bool,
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
    /// Cross-task leaderboard (`GET /api/leaderboard`, #416 E).
    Leaderboard,
    /// Cross-task dispatch queue (`GET /api/dispatch/queue`, #416 E).
    DispatchQueue,
    /// Verifier pool health summary (`GET /api/verifiers`, #1003).
    Verifiers,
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
    /// True when the caller is a named admin or the authenticated Host token
    /// `("planner", None)`.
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
                    | ReadRoute::Notices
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
/// Computes the canonical lowercase hex SHA-256 digest of a bearer credential.
pub fn sha256_bearer(secret: &str) -> String {
    digest(secret)
}

fn identity(member: Option<String>, grants: &[String]) -> Result<AuthContext, DomainError> {
    let roles: BTreeSet<String> = grants
        .iter()
        .map(|r| {
            let norm = normalize_role_token(r.as_str());
            if norm == "verifier" {
                "draft_verifier".to_string()
            } else {
                norm.to_string()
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
    host_hash: Option<String>,
    members: BTreeMap<String, StaticMember>,
    negative_cache: NegativeAuthCache,
    instance_negative_ttl: Duration,
}

impl<R: AuthRepository> AuthService<R> {
    pub fn new(repo: R, config: StaticTokenConfig) -> Self {
        for member in config.members.values() {
            if member.roles.iter().any(|r| r == "verifier") {
                tracing::warn!(
                    member_id = %member.member_id,
                    "static roster role \"verifier\" is treated as draft_verifier; \
                     use \"trusted_verifier\" to keep trusted verification"
                );
            }
        }
        Self {
            repo,
            public_dashboard: config.public_dashboard,
            github_login: config.github_login,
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
            negative_cache: NegativeAuthCache::default(),
            instance_negative_ttl: DEFAULT_INSTANCE_NEGATIVE_CACHE_TTL,
        }
    }

    /// Override the negative-cache capacity and default TTL (primarily for tests
    /// and tuning). Missing `prover_instances` rows use `min(ttl, 15s)`.
    pub fn with_negative_cache(mut self, capacity: usize, ttl: Duration) -> Self {
        self.negative_cache = NegativeAuthCache::new(capacity, ttl);
        self.instance_negative_ttl = ttl.min(DEFAULT_INSTANCE_NEGATIVE_CACHE_TTL);
        self
    }

    async fn lookup_member_token(
        &self,
        hash: &str,
        now: f64,
    ) -> Result<Option<pm_domain::MemberTokenRecord>, DomainError> {
        if self
            .negative_cache
            .contains(AuthCacheKind::MemberToken, hash, now)
        {
            return Ok(None);
        }
        match self
            .repo
            .member_token_lookup(hash, now)
            .await
            .map_err(DataError::into_domain)?
        {
            MemberTokenLookup::Active(record) => Ok(Some(record)),
            MemberTokenLookup::PermanentlyInvalid => {
                self.negative_cache
                    .insert(AuthCacheKind::MemberToken, hash, now);
                Ok(None)
            }
            // Temporarily disabled members may be re-enabled by an admin at any
            // time; never negative-cache so role restoration takes effect at 0ms.
            MemberTokenLookup::MemberDisabled => Ok(None),
        }
    }

    fn static_identity(&self, hash: &str) -> Result<Option<AuthContext>, DomainError> {
        if self
            .host_hash
            .as_deref()
            .is_some_and(|host| constant_time_eq(host, hash))
        {
            let mut ctx = identity(None, &["planner".into()])?;
            ctx.trusted_verifier = true;
            return Ok(Some(ctx));
        }
        // Compare against every configured digest so the lookup time does not
        // depend on where (or whether) the credential matches.
        let mut found = None;
        for (digest, member) in &self.members {
            if constant_time_eq(digest, hash) {
                found = Some(member);
            }
        }
        found
            .map(|member| {
                // A bare static "verifier" is normalized to "draft_verifier" like
                // every other credential path (#1031); trust requires an explicit
                // "trusted_verifier" role (or admin).
                let mut ctx = identity(Some(member.member_id.clone()), &member.roles)?;
                ctx.trusted_verifier |= ctx.roles.contains("admin");
                Ok(ctx)
            })
            .transpose()
    }

    async fn web_session(
        &self,
        hash: &str,
        now: f64,
    ) -> Result<Option<Option<AuthContext>>, DomainError> {
        if self
            .negative_cache
            .contains(AuthCacheKind::WebSession, hash, now)
        {
            return Ok(None);
        }
        let Some(session) = self
            .repo
            .github_session(hash, now)
            .await
            .map_err(DataError::into_domain)?
        else {
            self.negative_cache
                .insert(AuthCacheKind::WebSession, hash, now);
            return Ok(None);
        };
        let bound = match session.member {
            // Disabled member may be re-enabled immediately; never negative-cache.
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

    async fn instance(&self, hash: &str, now: f64) -> Result<Option<AuthContext>, DomainError> {
        if self
            .negative_cache
            .contains(AuthCacheKind::ProverInstance, hash, now)
        {
            return Ok(None);
        }
        let Some(slot) = self
            .repo
            .prover_instance(hash)
            .await
            .map_err(DataError::into_domain)?
        else {
            self.negative_cache.insert_with_ttl(
                AuthCacheKind::ProverInstance,
                hash,
                now,
                self.instance_negative_ttl,
            );
            return Ok(None);
        };
        let Some(parent) = slot
            .issuer_hash
            .filter(|_| slot.last_seen_at.is_some_and(|seen| seen > now - 60.0))
        else {
            return Ok(None);
        };
        let participant = |ctx: &AuthContext| {
            ctx.member_id.as_ref() == Some(&slot.member_id)
                && (ctx.planner() || ctx.roles.contains("prover"))
        };
        let web_ok = self.github_login
            && self
                .web(&parent, now)
                .await?
                .as_ref()
                .is_some_and(participant);
        if !web_ok
            && !self
                .static_identity(&parent)?
                .as_ref()
                .is_some_and(participant)
        {
            let issuer = self.lookup_member_token(&parent, now).await?;
            if issuer.as_ref().map(|m| &m.member_id) != Some(&slot.member_id) {
                return Ok(None);
            }
            let issuer_has_prover = issuer.as_ref().is_some_and(|m| {
                m.roles.iter().any(|r| {
                    matches!(
                        normalize_role_token(r.as_str()),
                        "prover" | "planner" | "admin"
                    )
                })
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

    /// Resolve a credential for MCP (`POST /mcp`) and verification-job endpoints.
    pub async fn authenticate_mcp(
        &self,
        credentials: Credentials<'_>,
        now: f64,
    ) -> Result<AuthContext, DomainError> {
        let ctx = self.resolve_identity(credentials, now).await?;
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
        if let Some(ctx) = self.static_identity(&hash)? {
            return Ok(ctx);
        }
        if secret.starts_with("pm_web_") && self.github_login {
            return match self.web_session(&hash, now).await? {
                Some(Some(ctx)) => Ok(ctx),
                Some(None) if allow_unbound_web => Ok(AuthContext::default()),
                _ => Err(unauthorized()),
            };
        }
        if secret.starts_with("pm_inst_") || secret.starts_with("pm_agent_") {
            return self.instance(&hash, now).await?.ok_or_else(unauthorized);
        }
        if let Some(m) = self.lookup_member_token(&hash, now).await? {
            if m.last_used_at.is_none_or(|prev| now - prev >= 60.0) {
                let _ = self
                    .repo
                    .touch_member_token_last_used(&hash, now, 60.0)
                    .await;
            }
            let mut ctx = identity(Some(m.member_id), &m.roles)?;
            ctx.trusted_verifier |= ctx.roles.contains("admin");
            ctx.via_pat = secret.starts_with(pm_domain::PAT_PREFIX);
            return Ok(ctx);
        }
        Err(unauthorized())
    }
}

#[cfg(test)]
mod negative_cache_tests;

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
            _now: f64,
        ) -> Result<Option<MemberTokenRecord>, DataError> {
            Ok(Some(MemberTokenRecord {
                token_id: "tok".into(),
                member_id: "m1".into(),
                role: self.issuer_roles.first().cloned().unwrap_or_default(),
                roles: self.issuer_roles.clone(),
                label: String::new(),
                created_at: 0.0,
                expires_at: None,
                last_used_at: None,
            }))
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

    #[tokio::test]
    async fn verifier_only_dynamic_issuer_cannot_back_prover_instance() {
        let svc = service(&["verifier", "trusted_verifier"]);
        let ctx = svc.instance("sess", 100.0).await.unwrap();
        assert!(
            ctx.is_none(),
            "verifier-only issuer escalated to a prover session"
        );
    }

    #[tokio::test]
    async fn prover_capable_dynamic_issuer_backs_prover_instance() {
        let svc = service(&["member"]);
        let ctx = svc
            .instance("sess", 100.0)
            .await
            .unwrap()
            .expect("prover-capable issuer should resolve");
        assert_eq!(ctx.member_id.as_deref(), Some("m1"));
        assert!(ctx.roles.contains("prover"));
        assert_eq!(ctx.agent_id.as_deref(), Some("agent-1"));
        assert_eq!(ctx.instance_enabled, Some(true));
    }
    // #1031: a static roster "verifier" carries the same trust as the dynamic
    // credential paths (identity() -> draft_verifier, untrusted); trust needs an
    // explicit "trusted_verifier" (or admin) role.
    #[test]
    fn static_verifier_role_matches_dynamic_identity_semantics() {
        let roster = [
            ("k-verifier", vec!["verifier"], false),
            ("k-draft", vec!["draft_verifier"], false),
            ("k-trusted", vec!["trusted_verifier"], true),
            ("k-prover-verifier", vec!["prover", "verifier"], false),
            ("k-admin", vec!["admin"], true),
        ];
        let config = StaticTokenConfig {
            host_token: Some("k-host".into()),
            members: roster
                .iter()
                .map(|(key, roles, _)| {
                    (
                        (*key).to_string(),
                        StaticMember {
                            member_id: format!("m-{key}"),
                            roles: roles.iter().map(|r| r.to_string()).collect(),
                        },
                    )
                })
                .collect(),
            ..Default::default()
        };
        let svc = AuthService::new(
            FakeAuthRepo {
                issuer_roles: vec![],
            },
            config,
        );
        for (key, roles, trusted) in roster {
            let grants: Vec<String> = roles.iter().map(|r| r.to_string()).collect();
            let ctx = svc
                .static_identity(&digest(key))
                .unwrap()
                .unwrap_or_else(|| panic!("{key} should resolve"));
            let dynamic = identity(Some(format!("m-{key}")), &grants).unwrap();
            assert_eq!(ctx.roles, dynamic.roles, "{key}");
            assert!(!ctx.roles.contains("verifier"), "{key}");
            assert_eq!(ctx.trusted_verifier, trusted, "{key}");
        }
        let host = svc.static_identity(&digest("k-host")).unwrap().unwrap();
        assert!(host.trusted_verifier && host.member_id.is_none());
        assert!(svc.static_identity(&digest("unknown")).unwrap().is_none());
    }

    #[tokio::test]
    async fn web_backed_prover_instance_rejected_when_github_login_disabled() {
        struct WebOnlyRepo;
        #[async_trait]
        impl AuthRepository for WebOnlyRepo {
            async fn member_token(
                &self,
                _token_hash: &str,
                _now: f64,
            ) -> Result<Option<MemberTokenRecord>, DataError> {
                Ok(None)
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
                Ok(Some(GitHubSessionRecord {
                    github_id: 7,
                    login: "octo".into(),
                    expires_at: 999.0,
                    member: Some(GitHubMemberRecord {
                        github_id: 7,
                        login: "octo".into(),
                        member_id: "m1".into(),
                        roles: vec!["prover".into()],
                        joined_at: 1.0,
                    }),
                }))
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
                    issuer_hash: Some("web-hash".into()),
                    last_seen_at: Some(100.0),
                }))
            }
        }
        let disabled = AuthService::new(
            WebOnlyRepo,
            StaticTokenConfig {
                github_login: false,
                ..Default::default()
            },
        );
        assert!(disabled.instance("sess", 100.0).await.unwrap().is_none());
        let enabled = AuthService::new(
            WebOnlyRepo,
            StaticTokenConfig {
                github_login: true,
                ..Default::default()
            },
        );
        assert!(enabled.instance("sess", 100.0).await.unwrap().is_some());
    }

    #[test]
    fn verifier_only_credentials_are_forbidden_on_notices_but_allowed_on_site_notices() {
        for roles in [
            vec!["verifier".to_string()],
            vec!["draft_verifier".to_string()],
            vec!["trusted_verifier".to_string()],
        ] {
            let ctx = identity(Some("v1".into()), &roles).unwrap();
            assert!(ctx.verifier_only(), "{roles:?}");
            assert!(
                matches!(
                    ctx.authorize(ReadRoute::Notices),
                    Err(DomainError::Forbidden(_))
                ),
                "{roles:?} must be forbidden on ReadRoute::Notices"
            );
            assert!(
                ctx.authorize(ReadRoute::SiteNotices).is_ok(),
                "{roles:?} should remain allowed on ReadRoute::SiteNotices"
            );
        }

        for roles in [
            vec!["prover".to_string()],
            vec!["planner".to_string()],
            vec!["admin".to_string()],
            vec!["prover".to_string(), "verifier".to_string()],
        ] {
            let ctx = identity(Some("m1".into()), &roles).unwrap();
            assert!(!ctx.verifier_only(), "{roles:?}");
            assert!(
                ctx.authorize(ReadRoute::Notices).is_ok(),
                "{roles:?} should be allowed on ReadRoute::Notices"
            );
        }

        let anon = AuthContext::default();
        assert!(matches!(
            anon.authorize(ReadRoute::Notices),
            Err(DomainError::Unauthorized(_))
        ));
        assert!(anon.authorize(ReadRoute::SiteNotices).is_ok());
    }
}
