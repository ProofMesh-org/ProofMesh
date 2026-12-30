//! `online.provers` Working / Connected projection and `LiveSections::Online` view (#1093).
//!
//! Prover membership is driven strictly by:
//! - `L`: unexpired `LEASED` leases (`raw.active_leases`),
//! - `S_W`: recent successful Prover substantive work (`resolved.target` whitelist
//!   plus post-execute `is_successful_work_payload`, with `is_prover = true`)
//!   recorded in the shared in-memory tracker within the work window, and
//! - `H`: recent Prover liveness (`last_prover_seen_at` within TTL, snapshot
//!   `prover_connected`) in the tracker.
//!
//! Planner/admin activity refreshes only the tracker's general `last_seen_at`
//! (and display metadata), so it neither refreshes `H`/`S_W` nor enters `provers`
//! unless the member has a lease, `S_W` or `H` of their own.
//!
//! `raw.presence` (PG `member_presence`) only supplies display metadata for those
//! members, never membership itself, so lingering `tools/list` rows cannot keep a
//! disconnected client in `connected` for 300s. `state` is `"working"` iff `L ∪ S_W`,
//! otherwise `"connected"` (`working` and `connected` are mutually exclusive).

mod provers;

pub(super) use provers::provers_with_context;

use super::snapshot::Window;
use super::*;
use pm_domain::MemberPresenceRecord;

impl<R, S> LiveService<R, S> {
    pub fn with_presence_tracker(mut self, tracker: Arc<crate::presence::PresenceTracker>) -> Self {
        self.presence = tracker;
        self
    }
}

/// Online member keys consistent with `online.total_nodes` and `online.provers`
/// without formatting the full `provers_summary` JSON payload.
pub(super) fn online_member_keys_for_presence(
    presence: &crate::presence::PresenceTracker,
    raw: &ClusterLiveRaw,
    now: f64,
) -> BTreeSet<String> {
    let mut prover_keys: BTreeSet<String> = BTreeSet::new();
    for lease in &raw.active_leases {
        if lease.lease_expires_at <= now {
            continue;
        }
        let Some(owner) = lease.claimed_by.as_deref().or(lease.member_key.as_deref()) else {
            continue;
        };
        let member = owner.split(':').next().unwrap_or(owner).trim();
        if !member.is_empty() {
            prover_keys.insert(member.to_string());
        }
    }
    for entry in presence.active(now) {
        if entry.work_recent || entry.prover_connected {
            prover_keys.insert(entry.member_key);
        }
    }
    online_member_union(raw, &prover_keys)
}

/// `admin` is a strict superset of `planner` everywhere in ProofMesh, so
/// `admin`-only online presence belongs in the planner/operator online bucket
/// rather than being silently omitted from `online.total_nodes` and leaderboards.
pub(super) fn is_planner_presence(p: &MemberPresenceRecord) -> bool {
    p.roles.iter().any(|r| r == "planner" || r == "admin")
        || (p.roles.is_empty() && matches!(p.role.as_str(), "planner" | "admin"))
}

/// Canonicalize exploration operators to member keys (matching `contribution.rs`
/// and active lease aggregation) so slotted/whitespace operators do not double-
/// count against `planners`/`provers` or miss leaderboard `online` lookups.
pub(super) fn canonical_researchers(raw: &ClusterLiveRaw) -> BTreeSet<String> {
    raw.researchers
        .iter()
        .map(|r| pm_domain::canonical_member(r))
        .filter(|r| !r.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Online member union consistent with full snapshot `online.total_nodes` and
/// `online.provers` (`planners ∪ provers ∪ researchers`).
pub(super) fn online_member_union(
    raw: &ClusterLiveRaw,
    prover_keys: &BTreeSet<String>,
) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for p in &raw.presence {
        if is_planner_presence(p) {
            out.insert(p.member_key.clone());
        }
    }
    out.extend(prover_keys.iter().cloned());
    out.extend(canonical_researchers(raw));
    out
}

#[cfg(test)]
pub(super) fn legacy_online_members(raw: &ClusterLiveRaw) -> BTreeSet<String> {
    let mut members: BTreeSet<String> = BTreeSet::new();
    for p in &raw.presence {
        if is_planner_presence(p)
            || p.roles.iter().any(|role| role == "prover")
            || (p.roles.is_empty() && p.role == "prover")
        {
            members.insert(p.member_key.clone());
        }
    }
    for lease in &raw.active_leases {
        if let Some(owner) = lease.claimed_by.as_deref().or(lease.member_key.as_deref()) {
            let member = pm_domain::canonical_member(owner);
            if !member.is_empty() {
                members.insert(member.to_string());
            }
        }
    }
    members.extend(canonical_researchers(raw));
    members
}

impl<R: ClusterRepository, S> LiveService<R, S> {
    /// Payload for `GET /api/cluster/live?view=online` (`LiveSections::Online`).
    pub(super) async fn online_section(
        &self,
        now: f64,
        online_window_seconds: f64,
        public: bool,
        auth: &AuthContext,
    ) -> Result<LiveSnapshot, DomainError> {
        let (raw, pool) = tokio::try_join!(
            self.repo.online_projection(now, online_window_seconds),
            async { Ok::<_, DataError>(self.fetch_verifier_pool().await) },
        )
        .map_err(DataError::into_domain)?;
        let window = Window {
            now,
            started: now,
            seconds: online_window_seconds,
            public,
            tasks_summary: false,
            leaderboards: false,
            viewer_member: auth.member_id.clone(),
            admin: auth.is_host_admin(),
        };
        let (provers, prover_keys) = provers_summary(self, &raw, &window);
        let verifier_count = pool.as_ref().map_or(0, |p| p.online_workers);
        let mut payload = json!({"online": {
            "total_nodes": online_member_union(&raw, &prover_keys).len() + verifier_count,
            "window_seconds": online_window_seconds,
            "provers": provers,
        }});
        super::redact(&mut payload, &self.secrets);
        let etag = snapshot_etag(&payload, public);
        Ok(LiveSnapshot { etag, payload })
    }
}

pub(super) fn provers_summary<R, S>(
    svc: &LiveService<R, S>,
    raw: &ClusterLiveRaw,
    window: &Window,
) -> (Value, BTreeSet<String>) {
    provers_with_tiers(svc, raw, window, &svc.tier_snapshot().config)
}

pub(super) fn provers_with_tiers<R, S>(
    svc: &LiveService<R, S>,
    raw: &ClusterLiveRaw,
    window: &Window,
    tiers: &super::TierConfig,
) -> (Value, BTreeSet<String>) {
    provers_with_context(&svc.presence, svc.secrets.as_ref(), raw, window, tiers)
}

#[cfg(test)]
mod tests;
