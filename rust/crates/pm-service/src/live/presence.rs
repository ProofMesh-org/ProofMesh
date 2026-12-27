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

use super::snapshot::{clip_snapshot_text, Window};
use super::*;
use pm_domain::{ActiveLeaseRecord, MemberPresenceRecord};
use std::collections::BTreeMap;

const LAST_ACTION_MAX_BYTES: usize = 64;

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

pub(super) fn provers_with_context(
    presence: &crate::presence::PresenceTracker,
    secrets: &[String],
    raw: &ClusterLiveRaw,
    window: &Window,
    tiers: &super::TierConfig,
) -> (Value, BTreeSet<String>) {
    let now = window.now;
    let public = window.public;

    // Display metadata from PG `member_presence` only (never a membership driver).
    let pg_by_member: BTreeMap<&str, &MemberPresenceRecord> = raw
        .presence
        .iter()
        .map(|p| (p.member_key.as_str(), p))
        .collect();

    // Aggregate unexpired LEASED leases per member. Keep legacy `leased_nodes`
    // row count while `active_leased_nodes` counts distinct `node_id`s.
    let mut lease_rows: BTreeMap<String, i64> = BTreeMap::new();
    let mut lease_nodes: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    // Display fallback only (first lease row per member) for action/model/harness.
    let mut lease_fallback: BTreeMap<String, &ActiveLeaseRecord> = BTreeMap::new();
    // Max `last_seen_at` across ALL unexpired leases of a member, independent of
    // row/node_id order (a leading NULL lease must not mask later timestamps).
    let mut lease_last_seen: BTreeMap<String, f64> = BTreeMap::new();
    for lease in &raw.active_leases {
        if lease.lease_expires_at <= now {
            continue;
        }
        let Some(owner) = lease.claimed_by.as_deref().or(lease.member_key.as_deref()) else {
            continue;
        };
        let member = owner.split(':').next().unwrap_or(owner).trim();
        if member.is_empty() {
            continue;
        }
        *lease_rows.entry(member.to_string()).or_insert(0) += 1;
        lease_nodes
            .entry(member.to_string())
            .or_default()
            .insert(lease.node_id.clone());
        lease_fallback.entry(member.to_string()).or_insert(lease);
        if let Some(ts) = lease.last_seen_at {
            let slot = lease_last_seen.entry(member.to_string()).or_insert(ts);
            *slot = (*slot).max(ts);
        }
    }

    // S_W (recent Prover substantive work) and H (recent Prover liveness). A member
    // without an unexpired lease is included only when `work_recent || prover_connected`:
    // planner-only heartbeats keep general tracker liveness without entering provers.
    let mut tracked: BTreeMap<String, crate::presence::PresenceSnapshot> = BTreeMap::new();
    let mut work_members: BTreeSet<String> = BTreeSet::new();
    for entry in presence.active(now) {
        let is_lease_holder = lease_rows.contains_key(&entry.member_key);
        if !is_lease_holder && !entry.work_recent && !entry.prover_connected {
            continue;
        }
        if entry.work_recent {
            work_members.insert(entry.member_key.clone());
        }
        tracked.insert(entry.member_key.clone(), entry);
    }

    let mut member_keys: BTreeSet<String> = lease_rows.keys().cloned().collect();
    member_keys.extend(tracked.keys().cloned());

    let mut provers: BTreeMap<String, Value> = BTreeMap::new();
    let mut working_count = 0usize;
    let mut connected_count = 0usize;

    for member in &member_keys {
        let is_lease_holder = lease_rows.contains_key(member);
        let is_working = is_lease_holder || work_members.contains(member);
        if is_working {
            working_count += 1;
        } else {
            connected_count += 1;
        }

        let pg = pg_by_member.get(member.as_str()).copied();
        let tr = tracked.get(member);
        let lease = lease_fallback.get(member).copied();

        // Preserve legacy null when every source lacks a timestamp (never fake `now`).
        // Lease contribution is the max across all of the member's unexpired leases,
        // not just the first fallback row.
        let last_seen_at = [
            pg.map(|p| p.last_seen_at),
            tr.map(|t| t.last_seen_at),
            lease_last_seen.get(member).copied(),
        ]
        .into_iter()
        .flatten()
        .fold(None::<f64>, |acc, ts| {
            Some(acc.map_or(ts, |prev| prev.max(ts)))
        });

        // Display action priority: PG `member_presence` first; then a real tracker
        // tool action; a tracker-only `ping` yields to a non-empty lease action so
        // lease-only heartbeat pings do not churn `last_action` or the ETag. A pure
        // connected `ping` without a lease action still displays `ping`.
        let lease_action = lease
            .map(|l| l.last_action.as_str())
            .filter(|a| !a.trim().is_empty());
        let tracker_action = tr.map(|t| t.last_action.as_str()).filter(|a| !a.is_empty());
        let fallback_action = match (tracker_action, lease_action) {
            (Some("ping"), Some(lease_act)) => Some(lease_act),
            (Some(tr_act), _) => Some(tr_act),
            (None, lease_act) => lease_act,
        };
        let last_action_raw = pg
            .map(|p| p.last_action.as_str())
            .or(fallback_action)
            .unwrap_or("unknown");
        let harness_raw = pg
            .map(|p| p.harness.as_str())
            .or_else(|| tr.and_then(|t| t.harness.as_deref()))
            .or_else(|| lease.and_then(|l| l.harness.as_deref()))
            .unwrap_or("unknown");
        let model_id_raw = pg
            .map(|p| p.model_id.as_str())
            .or_else(|| tr.and_then(|t| t.model_id.as_deref()))
            .or_else(|| lease.map(|l| l.model_id.as_str()))
            .unwrap_or("unknown");

        let model_id = clip_snapshot_text(model_id_raw, super::tiers::MAX_MODEL_ID_BYTES, secrets);
        // Public snapshots are shared. A member exception is visible only
        // to its owner and administrators on the private dashboard.
        let personal = !public && (window.admin || window.viewer_member.as_ref() == Some(member));
        let model_tier = tiers.tier_for(&model_id, personal.then_some(member.as_str()));
        let leased_nodes = lease_rows.get(member).copied().unwrap_or(0);
        let active_leased_nodes = lease_nodes.get(member).map_or(0, BTreeSet::len);

        provers.insert(
            member.clone(),
            json!({
                "member": member,
                "last_seen_at": last_seen_at,
                "last_action": clip_snapshot_text(last_action_raw, LAST_ACTION_MAX_BYTES, secrets),
                "harness": clip_snapshot_text(harness_raw, super::tiers::MAX_HARNESS_BYTES, secrets),
                "model_id": model_id,
                "leased_nodes": leased_nodes,
                "model_tier": model_tier,
                "state": if is_working { "working" } else { "connected" },
                "active_leased_nodes": active_leased_nodes,
            }),
        );
    }

    let prover_keys: BTreeSet<String> = provers.keys().cloned().collect();
    let summary = json!({
        "count": provers.len(),
        "members": provers.into_values().collect::<Vec<_>>(),
        "active_leased_nodes": raw.active_leases.len(),
        "working_count": working_count,
        "connected_count": connected_count,
    });
    (summary, prover_keys)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::StaticTokenConfig;
    use crate::live::tiers::TierConfig;
    use crate::presence::{PresenceActivity, PresenceTracker};
    use std::sync::Arc;

    fn win(now: f64) -> Window {
        Window {
            now,
            started: now,
            seconds: 300.0,
            public: true,
            tasks_summary: false,
            leaderboards: false,
            viewer_member: None,
            admin: false,
        }
    }

    fn svc_with(tracker: Arc<PresenceTracker>) -> LiveService<(), ()> {
        LiveService::new(
            (),
            (),
            &StaticTokenConfig {
                public_dashboard: true,
                ..Default::default()
            },
            TierConfig::default(),
        )
        .with_presence_tracker(tracker)
    }

    fn act(action: &str, prover: bool, work: bool) -> PresenceActivity<'_> {
        PresenceActivity {
            action,
            is_prover: prover,
            substantive_work: work,
            harness: None,
            model_id: None,
        }
    }

    fn row<'a>(summary: &'a Value, member: &str) -> Option<&'a Value> {
        summary["members"]
            .as_array()?
            .iter()
            .find(|m| m["member"].as_str() == Some(member))
    }

    fn lease(node_id: &str, member: &str, last_seen: Option<f64>, exp: f64) -> ActiveLeaseRecord {
        ActiveLeaseRecord {
            node_id: node_id.into(),
            task_id: "t1".into(),
            claimed_by: Some(format!("{member}:1")),
            model_id: "m".into(),
            model_family: None,
            harness: Some("cli".into()),
            lease_expires_at: exp,
            lease_epoch: 1,
            member_key: Some(member.into()),
            last_seen_at: last_seen,
            last_action: "claim_node".into(),
        }
    }

    #[test]
    fn s_w_only_projection_working_between_ttl_and_w_removed_at_w() {
        let tracker = Arc::new(PresenceTracker::default());
        let t0 = 10_000.0;
        tracker.record("Solo", &act("claim_node", true, true), t0);
        let svc = svc_with(tracker);
        let raw = ClusterLiveRaw::default();

        for now in [t0 + 180.0, t0 + 181.0, t0 + 299.999] {
            let (summary, keys) = provers_summary(&svc, &raw, &win(now));
            assert_eq!(summary["count"], 1, "now={now}");
            assert_eq!(summary["working_count"], 1, "now={now}");
            assert_eq!(summary["connected_count"], 0, "now={now}");
            assert_eq!(keys.len(), 1);
            let r = row(&summary, "Solo").expect("Solo in S_W-only");
            assert_eq!(r["state"], "working");
            assert_eq!(r["last_seen_at"], t0);
            assert_eq!(r["active_leased_nodes"], 0);
            assert_eq!(r["leased_nodes"], 0);
        }

        // Exact W boundary (t0 + 300): S_W expires, no lease and no H -> removed.
        let (summary, keys) = provers_summary(&svc, &raw, &win(t0 + 300.0));
        assert_eq!(summary["count"], 0);
        assert_eq!(summary["working_count"], 0);
        assert_eq!(summary["connected_count"], 0);
        assert_eq!(summary["members"], json!([]));
        assert!(keys.is_empty());
    }

    #[test]
    fn last_seen_at_null_only_when_all_sources_none_and_lease_counts_dedup() {
        let tracker = Arc::new(PresenceTracker::default());
        let now = 20_000.0;
        tracker.record("PingOnly", &act("ping", true, false), now - 10.0);
        let svc = svc_with(tracker);
        let raw = ClusterLiveRaw {
            active_leases: vec![
                lease("n-ghost", "Ghost", None, now + 600.0),
                lease("n-a", "Dup", Some(now - 20.0), now + 600.0),
                lease("n-a", "Dup", None, now + 600.0),
                lease("n-b", "Dup", None, now + 600.0),
            ],
            ..Default::default()
        };

        let (summary, _) = provers_summary(&svc, &raw, &win(now));
        assert_eq!(summary["count"], 3);
        assert_eq!(summary["working_count"], 2);
        assert_eq!(summary["connected_count"], 1);

        // All three sources (PG member_presence, tracker, lease) have no timestamp -> null.
        let ghost = row(&summary, "Ghost").expect("Ghost lease member");
        assert_eq!(ghost["state"], "working");
        assert!(ghost["last_seen_at"].is_null(), "expected null: {ghost}");

        // Pure tracker ping member keeps numeric last_seen_at and connected.
        let ping_only = row(&summary, "PingOnly").expect("PingOnly");
        assert_eq!(ping_only["state"], "connected");
        assert_eq!(ping_only["last_seen_at"], now - 10.0);

        // Duplicate node_id: legacy `leased_nodes` counts rows (3), while
        // member `active_leased_nodes` dedups by node_id (2); lease timestamp used.
        let dup = row(&summary, "Dup").expect("Dup member");
        assert_eq!(dup["leased_nodes"], 3);
        assert_eq!(dup["active_leased_nodes"], 2);
        assert_eq!(dup["last_seen_at"], now - 20.0);
        // Top-level summary `active_leased_nodes` keeps legacy total row count (4).
        assert_eq!(summary["active_leased_nodes"], 4);
    }

    #[test]
    fn planner_only_ping_does_not_hide_prover_s_w_and_out_of_order_now_safe() {
        let tracker = Arc::new(PresenceTracker::default());
        let t0 = 30_000.0;
        tracker.record("Ada", &act("claim_node", true, true), t0);
        let svc = svc_with(tracker);

        // Same member's planner-only session pings later: inclusion for non-lease
        // members is `work_recent || prover_connected`, so her `S_W` is not hidden.
        svc.presence
            .record("Ada", &act("ping", false, false), t0 + 5.0);
        // A pure planner-only other member stays excluded from provers.
        svc.presence
            .record("PlanOnly", &act("ping", false, false), t0 + 5.0);

        let raw = ClusterLiveRaw::default();
        let (summary, _) = provers_summary(&svc, &raw, &win(t0 + 10.0));
        assert_eq!(summary["count"], 1);
        assert_eq!(summary["working_count"], 1);
        assert_eq!(summary["connected_count"], 0);
        assert_eq!(row(&summary, "Ada").unwrap()["state"], "working");
        assert!(row(&summary, "PlanOnly").is_none());

        // Out-of-order `now` < last_sweep_at / last_seen_at must not panic or evict Ada.
        let (older, _) = provers_summary(&svc, &raw, &win(t0 - 50.0));
        assert_eq!(row(&older, "Ada").unwrap()["state"], "working");
        // Still present after reading at older now, with unregressed last_work_at.
        let (after, _) = provers_summary(&svc, &raw, &win(t0 + 100.0));
        assert_eq!(row(&after, "Ada").unwrap()["state"], "working");
        let snap = svc
            .presence
            .active(t0 + 100.0)
            .into_iter()
            .find(|e| e.member_key == "Ada")
            .unwrap();
        assert_eq!(snap.last_work_at, Some(t0));
        assert_eq!(snap.last_seen_at, t0 + 5.0);
    }

    #[test]
    fn planner_heartbeats_expire_from_provers_after_w_then_prover_ping_reconnects() {
        let tracker = Arc::new(PresenceTracker::default());
        let t0 = 60_000.0;
        tracker.record("Ada", &act("search_verified_lemmas", true, true), t0);
        let svc = svc_with(tracker.clone());
        let raw = ClusterLiveRaw::default();

        // Only planner-only heartbeats after the initial Prover work.
        for offset in [60.0, 150.0, 240.0] {
            tracker.record("Ada", &act("ping", false, false), t0 + offset);
        }
        // Within W (300s): still `working` even though Prover TTL (180s) lapsed.
        let (in_w, _) = provers_summary(&svc, &raw, &win(t0 + 250.0));
        assert_eq!(in_w["count"], 1);
        assert_eq!(in_w["working_count"], 1);
        assert_eq!(in_w["connected_count"], 0);
        assert_eq!(row(&in_w, "Ada").unwrap()["state"], "working");

        // Past W with continued planner-only heartbeats: general tracker entry
        // stays alive (`connected = true`), yet neither S_W nor H holds -> removed.
        tracker.record("Ada", &act("ping", false, false), t0 + 290.0);
        tracker.record("Ada", &act("ping", false, false), t0 + 320.0);
        let tracked = tracker.active(t0 + 330.0);
        assert_eq!(tracked.len(), 1);
        assert!(tracked[0].connected);
        assert!(!tracked[0].work_recent);
        assert!(!tracked[0].prover_connected);
        let (past_w, keys) = provers_summary(&svc, &raw, &win(t0 + 330.0));
        assert_eq!(past_w["count"], 0);
        assert_eq!(past_w["working_count"], 0);
        assert_eq!(past_w["connected_count"], 0);
        assert_eq!(past_w["members"], json!([]));
        assert!(keys.is_empty());

        // A single Prover ping restores `connected` (not `working`).
        tracker.record("Ada", &act("ping", true, false), t0 + 340.0);
        let (reconnected, _) = provers_summary(&svc, &raw, &win(t0 + 341.0));
        assert_eq!(reconnected["count"], 1);
        assert_eq!(reconnected["connected_count"], 1);
        assert_eq!(reconnected["working_count"], 0);
        assert_eq!(row(&reconnected, "Ada").unwrap()["state"], "connected");

        // Pure planner-only member is never in provers even while planner-pinging.
        tracker.record("PlanOnly", &act("ping", false, false), t0 + 341.0);
        let (with_plan, _) = provers_summary(&svc, &raw, &win(t0 + 342.0));
        assert_eq!(with_plan["count"], 1);
        assert!(row(&with_plan, "PlanOnly").is_none());
    }

    #[test]
    fn lease_only_ping_keeps_lease_last_action_and_etag_with_working_counts() {
        let tracker = Arc::new(PresenceTracker::default());
        let t0 = 40_000.0;
        let svc = svc_with(tracker.clone());
        let raw = ClusterLiveRaw {
            active_leases: vec![lease("n-lease", "Ada", None, t0 + 1_800.0)],
            ..Default::default()
        };

        // Lease-only baseline: no PG presence row, no live tracker entry.
        let (before, keys_before) = provers_summary(&svc, &raw, &win(t0 + 310.0));
        assert_eq!(before["count"], 1);
        assert_eq!(before["working_count"], 1);
        assert_eq!(before["connected_count"], 0);
        assert_eq!(keys_before.len(), 1);
        assert_eq!(row(&before, "Ada").unwrap()["last_action"], "claim_node");
        assert_eq!(row(&before, "Ada").unwrap()["state"], "working");
        let etag_of = |summary: &Value| {
            crate::live::snapshot_etag(&json!({"online": {"provers": summary}}), true)
        };
        let etag_before = etag_of(&before);

        // Fresh tracker entry created ONLY by a heartbeat ping.
        tracker.record("Ada", &act("ping", true, false), t0 + 320.0);
        assert_eq!(tracker.active(t0 + 320.0)[0].last_action, "ping");

        let (after, keys_after) = provers_summary(&svc, &raw, &win(t0 + 321.0));
        assert_eq!(after["count"], 1);
        assert_eq!(after["working_count"], 1);
        assert_eq!(after["connected_count"], 0);
        assert_eq!(keys_after, keys_before);
        let r = row(&after, "Ada").unwrap();
        assert_eq!(r["last_action"], "claim_node");
        assert_eq!(r["state"], "working");
        assert_eq!(r["last_seen_at"], t0 + 320.0);
        assert_eq!(r["active_leased_nodes"], 1);
        assert_eq!(etag_of(&after), etag_before);
    }

    #[test]
    fn last_action_priority_pg_then_tracker_tool_then_lease_then_ping() {
        let tracker = Arc::new(PresenceTracker::default());
        let now = 50_000.0;
        tracker.record("ToolAct", &act("renew_lease", true, true), now - 5.0);
        tracker.record("PingLease", &act("ping", true, false), now - 5.0);
        tracker.record("PingEmptyLease", &act("ping", true, false), now - 5.0);
        tracker.record("PingNoLease", &act("ping", true, false), now - 5.0);
        tracker.record("PgFirst", &act("renew_lease", true, true), now - 5.0);
        let svc = svc_with(tracker);

        let pg_row = MemberPresenceRecord {
            member_key: "PgFirst".into(),
            role: "prover".into(),
            roles: vec!["prover".into()],
            harness: "cli".into(),
            model_id: "m".into(),
            last_seen_at: now - 1.0,
            last_action: "tools/list".into(),
        };
        let mut empty_lease = lease("n-e", "PingEmptyLease", None, now + 600.0);
        empty_lease.last_action = String::new();
        let raw = ClusterLiveRaw {
            presence: vec![pg_row],
            active_leases: vec![
                lease("n-t", "ToolAct", None, now + 600.0),
                lease("n-p", "PingLease", None, now + 600.0),
                empty_lease,
                lease("n-g", "PgFirst", None, now + 600.0),
            ],
            ..Default::default()
        };
        let (summary, _) = provers_summary(&svc, &raw, &win(now));
        assert_eq!(
            row(&summary, "PgFirst").unwrap()["last_action"],
            "tools/list"
        );
        assert_eq!(
            row(&summary, "ToolAct").unwrap()["last_action"],
            "renew_lease"
        );
        assert_eq!(
            row(&summary, "PingLease").unwrap()["last_action"],
            "claim_node"
        );
        assert_eq!(
            row(&summary, "PingEmptyLease").unwrap()["last_action"],
            "ping"
        );
        assert_eq!(row(&summary, "PingNoLease").unwrap()["last_action"], "ping");
    }

    #[test]
    fn lease_last_seen_aggregates_max_across_all_unexpired_leases_in_any_order() {
        let now = 200.0;
        let svc = svc_with(Arc::new(PresenceTracker::default()));

        // Leading NULL lease must not mask another lease's timestamp; swapping
        // [a,b] / [b,a] must yield the same member last_seen_at = 120.
        let order_cases = [
            vec![
                lease("a", "Swap", None, now + 600.0),
                lease("b", "Swap", Some(120.0), now + 600.0),
            ],
            vec![
                lease("b", "Swap", Some(120.0), now + 600.0),
                lease("a", "Swap", None, now + 600.0),
            ],
        ];
        for leases in order_cases {
            let raw = ClusterLiveRaw {
                active_leases: leases,
                ..Default::default()
            };
            let (summary, _) = provers_summary(&svc, &raw, &win(now));
            let r = row(&summary, "Swap").expect("Swap lease member");
            assert_eq!(r["last_seen_at"], 120.0, "{r}");
            assert_eq!(r["last_action"], "claim_node");
            assert_eq!(r["state"], "working");
        }

        // Larger / None mix, with an expired lease that must be ignored.
        let mixed = |rev: bool| {
            let mut leases = vec![
                lease("a", "Mix", None, now + 600.0),
                lease("b", "Mix", Some(80.0), now + 600.0),
                lease("c", "Mix", Some(150.0), now + 600.0),
                lease("d", "Mix", None, now + 600.0),
                lease("e", "Mix", Some(120.0), now + 600.0),
                lease("z-exp", "Mix", Some(999.0), now - 1.0),
            ];
            if rev {
                leases.reverse();
            }
            leases
        };
        for rev in [false, true] {
            let raw = ClusterLiveRaw {
                active_leases: mixed(rev),
                ..Default::default()
            };
            let (summary, _) = provers_summary(&svc, &raw, &win(now));
            let r = row(&summary, "Mix").expect("Mix lease member");
            assert_eq!(r["last_seen_at"], 150.0, "rev={rev}: {r}");
        }

        // Only None timestamps across all sources -> null preserved.
        let raw = ClusterLiveRaw {
            active_leases: vec![
                lease("a", "NoneSeen", None, now + 600.0),
                lease("b", "NoneSeen", None, now + 600.0),
            ],
            ..Default::default()
        };
        let (summary, _) = provers_summary(&svc, &raw, &win(now));
        let r = row(&summary, "NoneSeen").expect("NoneSeen lease member");
        assert!(r["last_seen_at"].is_null(), "{r}");
    }
}
