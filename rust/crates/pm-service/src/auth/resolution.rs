use super::*;
use crate::account::constant_time_eq;
use pm_domain::{CheckpointEvent, CheckpointOutcome, CHECKPOINT_TARGET};
use serde_json::json;

impl<R: AuthRepository> AuthService<R> {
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

    pub(super) fn static_identity(&self, hash: &str) -> Result<Option<AuthContext>, DomainError> {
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

    pub(super) async fn instance(
        &self,
        hash: &str,
        now: f64,
    ) -> Result<Option<AuthContext>, DomainError> {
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

    pub(super) async fn resolve_identity_inner(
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
