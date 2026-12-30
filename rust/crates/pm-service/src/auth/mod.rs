//! Read-only credential resolution. Transport adapters select the route before authorization.
mod negative_cache;
mod resolution;

pub use negative_cache::{
    AuthCacheKind, NegativeAuthCache, DEFAULT_INSTANCE_NEGATIVE_CACHE_TTL,
    DEFAULT_NEGATIVE_CACHE_CAPACITY, DEFAULT_NEGATIVE_CACHE_TTL,
};

use pm_data::{AuthRepository, DataError, MemberTokenLookup};
use pm_domain::{normalize_role_token, DomainError};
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
}

#[cfg(test)]
mod negative_cache_tests;

#[cfg(test)]
mod instance_role_tests;
