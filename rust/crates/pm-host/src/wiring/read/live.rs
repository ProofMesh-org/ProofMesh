use super::*;

impl<R, S> RegistryService<R, S>
where
    R: Clone + AuthRepository + TaskRepository + ClusterRepository + Send + Sync + 'static,
    S: SystemRepository + Send + Sync + 'static,
{
    pub(super) async fn cached_leaderboard(
        &self,
        now: f64,
        online_window_seconds: f64,
    ) -> Result<Value, DomainError> {
        let started = std::time::Instant::now();
        let (revision, load) = self
            .registry
            .live
            .prepare_leaderboard(
                now,
                online_window_seconds,
                !self.leaderboard_cache.ttl.is_zero(),
            )
            .await?;
        let (payload, hit) = self.leaderboard_cache.get_or_load(revision, load).await?;
        emit_live_cache_checkpoint(
            started,
            hit,
            self.leaderboard_cache.ttl.as_secs_f64(),
            "leaderboard_cache",
        );
        Ok(payload)
    }

    pub(super) async fn cached_cluster_live(
        &self,
        auth: &AuthContext,
        now: f64,
        public: bool,
        host_started_at: Option<f64>,
        online_window_seconds: f64,
        sections: pm_service::live::LiveSections,
    ) -> Result<LiveResponse, DomainError> {
        // Authorization MUST run before any cache or singleflight lookup so
        // unauthenticated, forbidden, or instance-scoped credentials fail
        // immediately without waiting on or reading another caller's flight.
        let route = if public {
            ReadRoute::PublicLive
        } else {
            ReadRoute::PrivateLive
        };
        if !auth.authenticated() && !self.registry.live.runtime()?.public_dashboard {
            return Err(DomainError::Unauthorized("bearer token required".into()));
        }
        auth.authorize(route)?;

        // Anonymous variants must never share a validator or a cached body.
        let index = live_sections_index(sections);
        let started = std::time::Instant::now();
        if !auth.authenticated() {
            let registry = Arc::clone(&self.registry);
            let auth_owned = auth.clone();
            let load = async move {
                registry
                    .live
                    .cluster_live_sections(
                        &auth_owned,
                        now,
                        public,
                        host_started_at,
                        online_window_seconds,
                        sections,
                    )
                    .await
            };
            let cache = &self.public_live_cache[index];
            let (snapshot, hit) = cache.get_or_load(load).await?;
            emit_live_cache_checkpoint(started, hit, cache.ttl.as_secs_f64(), "public_cache");
            return Ok(snapshot);
        }

        // Authenticated requests use singleflight coalescing with optional short
        // TTL + bounded SWR, partitioned by sections, active tier digest, and
        // privacy scope (#890).
        let public_effective = public || auth.verifier_only();
        let tier_snapshot = self.registry.live.tier_snapshot();
        let scope = if public_effective {
            PrivateScope::Public
        } else if auth.is_host_admin() {
            PrivateScope::Admin
        } else if let Some(member_id) = auth.member_id.as_deref() {
            if self
                .member_overrides
                .has_personal_override(&tier_snapshot, member_id)
            {
                PrivateScope::PersonalMember(member_id.to_owned())
            } else {
                PrivateScope::SharedMember
            }
        } else {
            PrivateScope::SharedMember
        };
        // For `SharedMember` flights, project with a member-less, non-admin
        // `AuthContext` (`prover`, never `planner` which is host-admin when
        // `member_id` is `None`) so a concurrent `reload_model_tiers` adding a
        // personal override for the flight leader mid-I/O can never leak that
        // override into coalesced followers.
        let load_auth = if matches!(scope, PrivateScope::SharedMember) {
            AuthContext {
                member_id: None,
                roles: BTreeSet::from(["prover".to_string()]),
                primary_role: Some("prover".to_string()),
                ..Default::default()
            }
        } else {
            auth.clone()
        };
        let registry = Arc::clone(&self.registry);
        let load = async move {
            registry
                .live
                .cluster_live_sections(
                    &load_auth,
                    now,
                    public,
                    host_started_at,
                    online_window_seconds,
                    sections,
                )
                .await
        };
        let key = LiveCoalesceKey {
            sections_index: index as u8,
            tier_digest: tier_snapshot.digest.clone(),
            scope,
            online_window_bits: online_window_seconds.to_bits(),
            host_started_bits: host_started_at.map(f64::to_bits),
        };
        let (snapshot, hit) = self.live_coalescer.get_or_load(key, load).await?;
        let ttl_secs = self.live_coalescer.ttl.as_secs_f64();
        let mode = if ttl_secs > 0.0 {
            "private_cache"
        } else {
            "singleflight"
        };
        emit_live_cache_checkpoint(started, hit, ttl_secs, mode);
        Ok(snapshot)
    }
}
