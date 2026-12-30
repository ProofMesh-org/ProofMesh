use crate::live::snapshot::{clip_snapshot_text, Window};
use pm_domain::{ActiveLeaseRecord, ClusterLiveRaw, MemberPresenceRecord};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

const LAST_ACTION_MAX_BYTES: usize = 64;

pub(in crate::live) fn provers_with_context(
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
