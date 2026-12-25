//! In-memory Prover presence TTL tracker and substantive-work target whitelist (#1093).
//!
//! Heartbeats refresh only this pure-memory TTL map: they never write PostgreSQL
//! and never touch node leases or `lease_epoch`. Expired entries are reclaimed
//! lazily on heartbeat writes (amortized at most once per TTL window) and on
//! snapshot reads, with no background task. All timestamps (`now`) are supplied
//! by the caller (`dispatch` / `cluster_live`) so tests inject time without sleeps.
//! General liveness (`last_seen_at` / `connected`) tracks any authenticated
//! activity; Prover liveness (`last_prover_seen_at` / `prover_connected`) and
//! `last_work_at` advance only on `is_prover = true` observations.

use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

/// Default lifetime of a `connected` presence entry after its last heartbeat.
pub const DEFAULT_PRESENCE_TTL_SECONDS: f64 = 180.0;

/// Default window in which a substantive work target counts as `working`.
pub const DEFAULT_WORK_WINDOW_SECONDS: f64 = 300.0;

/// Hard upper bound on physically stored presence entries (`C-048`).
pub const MAX_TRACKED_MEMBERS: usize = 4_096;

const MAX_TRACKED_ACTION_CHARS: usize = 64;

/// Candidate substantive proof-work targets (#1093), matched uniformly on the
/// orthogonal-resolved native `target` for both canonical tools and legacy
/// aliases (so `manage_lease(action="renew")` -> `renew_lease` and legacy
/// `renew_lease` share one classification, while `manage_lease` `status`/`list`,
/// `get_verification_job`, `tools/list`, `initialize`, `ping` and
/// `report_presence` are not substantive).
///
/// Membership in this whitelist is necessary but NOT sufficient for `working`:
/// `last_work_at` is refreshed only AFTER `execute_native_tool` returns `Ok` and
/// [`is_successful_work_payload`] accepts the payload.
pub const SUBSTANTIVE_WORK_TARGETS: &[&str] = &[
    "claim_node",
    "claim_next_node",
    "submit_proof",
    "verify_draft",
    "submit_skeleton",
    "submit_refinement",
    "save_checkpoint",
    "report_failure",
    "search_verified_lemmas",
    "renew_lease",
];

/// Returns `true` iff `target` is a candidate substantive native target; actual
/// `working` credit additionally requires [`is_successful_work_payload`].
pub fn is_substantive_work_target(target: &str) -> bool {
    SUBSTANTIVE_WORK_TARGETS.contains(&target)
}

/// Post-execution success rule for `last_work_at` (#1093). `payload` is `None`
/// when `execute_native_tool` failed with `NativeToolError` (surfaced as a
/// JSON-RPC `error` or `isError: true` tool result). Also excluded:
/// - `payload["ok"] == false` (which `tool_ok` surfaces as `isError: true`), such
///   as `submit_skeleton`/`submit_refinement` glue `Rejected` payloads (those
///   carry an existing `"ok": false`; `Committed` outcomes have no `ok: false`);
/// - `claimed: false` on `claim_next_node` (and `claim_node` if ever returned):
///   an empty claim poll is liveness only, not work.
///
/// Successful `search_knowledge` -> `search_verified_lemmas` (even with an empty
/// result set) and a successful `report_failure` call DO count as work.
pub fn is_successful_work_payload(target: &str, payload: Option<&Value>) -> bool {
    if !is_substantive_work_target(target) {
        return false;
    }
    let Some(payload) = payload else {
        return false;
    };
    if payload.get("ok").and_then(Value::as_bool) == Some(false) {
        return false;
    }
    if matches!(target, "claim_node" | "claim_next_node")
        && payload.get("claimed").and_then(Value::as_bool) == Some(false)
    {
        return false;
    }
    true
}

/// One authenticated MCP activity observation for a member.
#[derive(Debug, Clone, Default)]
pub struct PresenceActivity<'a> {
    /// Protocol method or requested tool name for display (bounded on storage).
    pub action: &'a str,
    /// Whether this observation comes from a Prover session (mirrors `roles`
    /// computation in `note_mcp_activity`). Per-observation flag, never stored
    /// as a sticky role: only `is_prover = true` refreshes `last_prover_seen_at`
    /// and `last_work_at`.
    pub is_prover: bool,
    /// Precomputed `is_substantive_work_target` classification of `resolved.target`,
    /// set only after execution succeeded (`is_successful_work_payload`); `false`
    /// for pre-execute liveness (`target = None`). Credit also requires `is_prover`.
    pub substantive_work: bool,
    /// Optional self-reported harness (ignored when absent/empty/`unknown`).
    pub harness: Option<&'a str>,
    /// Optional self-reported model_id (ignored when absent/empty/`unknown`).
    pub model_id: Option<&'a str>,
}

#[derive(Debug, Clone)]
struct TrackedEntry {
    last_seen_at: f64,
    last_prover_seen_at: Option<f64>,
    last_work_at: Option<f64>,
    last_action: String,
    harness: Option<String>,
    model_id: Option<String>,
}

/// Read-side snapshot of one live tracked member at `now`.
#[derive(Debug, Clone, PartialEq)]
pub struct PresenceSnapshot {
    pub member_key: String,
    pub last_seen_at: f64,
    pub last_work_at: Option<f64>,
    pub last_action: String,
    pub harness: Option<String>,
    pub model_id: Option<String>,
    /// `last_seen_at` is within `ttl_seconds` (any authenticated activity).
    pub connected: bool,
    /// `last_prover_seen_at` is within `ttl_seconds` (Prover activity only).
    pub prover_connected: bool,
    /// `last_work_at` is within `work_window_seconds` (Prover substantive work).
    pub work_recent: bool,
}

struct Inner {
    entries: BTreeMap<String, TrackedEntry>,
    last_sweep_at: f64,
}

/// Pure-memory TTL presence map keyed by canonical `member_id`.
pub struct PresenceTracker {
    ttl_seconds: f64,
    work_window_seconds: f64,
    inner: Mutex<Inner>,
}

impl std::fmt::Debug for PresenceTracker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PresenceTracker")
            .field("ttl_seconds", &self.ttl_seconds)
            .field("work_window_seconds", &self.work_window_seconds)
            .field("stored_entries", &self.stored_len())
            .finish()
    }
}

impl Default for PresenceTracker {
    fn default() -> Self {
        Self::new(DEFAULT_PRESENCE_TTL_SECONDS)
    }
}

fn sanitize_window(value: f64, fallback: f64) -> f64 {
    if value.is_finite() && value > 0.0 {
        value
    } else {
        fallback
    }
}

/// Within window iff `now - ts < window` (finite inputs; small backward clock
/// steps keep entries live rather than dropping them mid-session).
fn within_past(ts: f64, now: f64, window: f64) -> bool {
    let age = now - ts;
    now.is_finite() && ts.is_finite() && age.is_finite() && age < window
}

fn entry_connected(entry: &TrackedEntry, now: f64, ttl_seconds: f64) -> bool {
    within_past(entry.last_seen_at, now, ttl_seconds)
}

fn entry_prover_connected(entry: &TrackedEntry, now: f64, ttl_seconds: f64) -> bool {
    entry
        .last_prover_seen_at
        .is_some_and(|ts| within_past(ts, now, ttl_seconds))
}

fn entry_work_recent(entry: &TrackedEntry, now: f64, work_window_seconds: f64) -> bool {
    entry
        .last_work_at
        .is_some_and(|ts| within_past(ts, now, work_window_seconds))
}

impl PresenceTracker {
    /// Create a tracker with `ttl_seconds` for `connected` and the default 300s
    /// window for `work_recent`. Non-positive or non-finite TTL falls back to 180s.
    pub fn new(ttl_seconds: f64) -> Self {
        Self::with_windows(ttl_seconds, DEFAULT_WORK_WINDOW_SECONDS)
    }

    /// Create a tracker with explicit `connected` TTL and `work` windows.
    pub fn with_windows(ttl_seconds: f64, work_window_seconds: f64) -> Self {
        Self {
            ttl_seconds: sanitize_window(ttl_seconds, DEFAULT_PRESENCE_TTL_SECONDS),
            work_window_seconds: sanitize_window(work_window_seconds, DEFAULT_WORK_WINDOW_SECONDS),
            inner: Mutex::new(Inner {
                entries: BTreeMap::new(),
                last_sweep_at: 0.0,
            }),
        }
    }

    pub fn ttl_seconds(&self) -> f64 {
        self.ttl_seconds
    }

    pub fn work_window_seconds(&self) -> f64 {
        self.work_window_seconds
    }

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Record an authenticated MCP activity at `now`. Memory-only (mutex never
    /// held across an `.await`). Out-of-order timestamps never regress
    /// `last_seen_at`, `last_prover_seen_at`, `last_action`, `last_work_at` or
    /// metadata. Planner/admin activity refreshes only general liveness/display;
    /// `last_prover_seen_at` and `last_work_at` advance only on `is_prover = true`.
    ///
    /// Heartbeats/pre-execute activity pass `harness: None, model_id: None`;
    /// validated identity is applied separately via [`Self::record_metadata`].
    pub fn record(&self, member_key: &str, activity: &PresenceActivity<'_>, now: f64) {
        if member_key.is_empty() || !now.is_finite() {
            return;
        }
        let mut inner = self.lock_inner();
        let ttl = self.ttl_seconds;
        let work_window = self.work_window_seconds;
        if !inner.entries.contains_key(member_key) && inner.entries.len() >= MAX_TRACKED_MEMBERS {
            inner
                .entries
                .retain(|_, e| is_live_entry(e, now, ttl, work_window));
            if now >= inner.last_sweep_at {
                inner.last_sweep_at = now;
            }
            while inner.entries.len() >= MAX_TRACKED_MEMBERS {
                let oldest_key = inner
                    .entries
                    .iter()
                    .min_by(|(ka, a), (kb, b)| {
                        a.last_seen_at
                            .total_cmp(&b.last_seen_at)
                            .then_with(|| ka.cmp(kb))
                    })
                    .map(|(k, _)| k.clone());
                let Some(oldest_key) = oldest_key else {
                    break;
                };
                inner.entries.remove(&oldest_key);
            }
        }
        let entry = inner
            .entries
            .entry(member_key.to_owned())
            .or_insert_with(|| TrackedEntry {
                last_seen_at: now,
                last_prover_seen_at: None,
                last_work_at: None,
                last_action: String::new(),
                harness: None,
                model_id: None,
            });
        let is_latest = now >= entry.last_seen_at;
        if is_latest {
            entry.last_seen_at = now;
            // Do not churn display `last_action` to "ping" on heartbeats (ETag stability).
            if activity.action != "ping" {
                entry.last_action = activity
                    .action
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(MAX_TRACKED_ACTION_CHARS)
                    .collect();
            } else if entry.last_action.is_empty() {
                entry.last_action = "ping".to_string();
            }
        }
        if activity.is_prover && entry.last_prover_seen_at.is_none_or(|ts| now >= ts) {
            entry.last_prover_seen_at = Some(now);
        }
        if activity.is_prover
            && activity.substantive_work
            && entry.last_work_at.is_none_or(|ts| now >= ts)
        {
            entry.last_work_at = Some(now);
        }
        apply_tracked_metadata(entry, activity.harness, activity.model_id, is_latest);

        if now >= inner.last_sweep_at && now - inner.last_sweep_at >= ttl {
            inner
                .entries
                .retain(|_, e| is_live_entry(e, now, ttl, work_window));
            inner.last_sweep_at = now;
        }
    }

    /// Apply validated identity metadata (`harness` / `model_id`) to an existing
    /// live entry without refreshing `last_seen_at`, `last_prover_seen_at`,
    /// `last_action` or `last_work_at`. Never creates entries, so heartbeats and
    /// failed calls cannot introduce or overwrite identity through this path.
    pub fn record_metadata(
        &self,
        member_key: &str,
        harness: Option<&str>,
        model_id: Option<&str>,
        now: f64,
    ) {
        if member_key.is_empty() || !now.is_finite() {
            return;
        }
        let mut inner = self.lock_inner();
        let Some(entry) = inner.entries.get_mut(member_key) else {
            return;
        };
        let is_latest = now >= entry.last_seen_at;
        apply_tracked_metadata(entry, harness, model_id, is_latest);
    }

    /// Reclaim expired entries and return the currently live entries sorted by
    /// `member_key`. Entries with neither live `connected` nor `work_recent` are
    /// physically removed from the map.
    pub fn active(&self, now: f64) -> Vec<PresenceSnapshot> {
        if !now.is_finite() {
            return Vec::new();
        }
        let mut inner = self.lock_inner();
        let ttl = self.ttl_seconds;
        let work_window = self.work_window_seconds;
        let mut out = Vec::with_capacity(inner.entries.len().min(64));
        inner.entries.retain(|member, e| {
            let connected = entry_connected(e, now, ttl);
            let prover_connected = entry_prover_connected(e, now, ttl);
            let work_recent = entry_work_recent(e, now, work_window);
            let keep = connected || work_recent;
            if keep {
                out.push(PresenceSnapshot {
                    member_key: member.clone(),
                    last_seen_at: e.last_seen_at,
                    last_work_at: e.last_work_at,
                    last_action: e.last_action.clone(),
                    harness: e.harness.clone(),
                    model_id: e.model_id.clone(),
                    connected,
                    prover_connected,
                    work_recent,
                });
            }
            keep
        });
        if now >= inner.last_sweep_at {
            inner.last_sweep_at = now;
        }
        out
    }

    /// Number of entries physically stored in the map (test/diagnostic helper).
    pub fn stored_len(&self) -> usize {
        self.lock_inner().entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.stored_len() == 0
    }
}

fn apply_tracked_metadata(
    entry: &mut TrackedEntry,
    harness: Option<&str>,
    model_id: Option<&str>,
    is_latest: bool,
) {
    if let Some(harness) = harness
        .map(str::trim)
        .filter(|h| !h.is_empty() && *h != "unknown")
    {
        if is_latest || entry.harness.is_none() {
            entry.harness = Some(harness.chars().take(64).collect());
        }
    }
    if let Some(model_id) = model_id
        .map(str::trim)
        .filter(|m| !m.is_empty() && *m != "unknown")
    {
        if is_latest || entry.model_id.is_none() {
            entry.model_id = Some(model_id.chars().take(128).collect());
        }
    }
}

fn is_live_entry(
    entry: &TrackedEntry,
    now: f64,
    ttl_seconds: f64,
    work_window_seconds: f64,
) -> bool {
    entry_connected(entry, now, ttl_seconds) || entry_work_recent(entry, now, work_window_seconds)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn activity(action: &str, prover: bool, work: bool) -> PresenceActivity<'_> {
        PresenceActivity {
            action,
            is_prover: prover,
            substantive_work: work,
            harness: None,
            model_id: None,
        }
    }

    #[test]
    fn substantive_target_whitelist_matches_core_and_excludes_status_and_handshakes() {
        for target in [
            "claim_node",
            "claim_next_node",
            "submit_proof",
            "verify_draft",
            "submit_skeleton",
            "submit_refinement",
            "save_checkpoint",
            "report_failure",
            "search_verified_lemmas",
            "renew_lease",
        ] {
            assert!(
                is_substantive_work_target(target),
                "{target} must be substantive"
            );
        }
        for non_work in [
            "manage_lease",
            "get_lease_status",
            "list_active_leases",
            "report_presence",
            "get_verification_job",
            "initialize",
            "tools/list",
            "ping",
            "search_knowledge",
            "list_open_nodes",
            "post_note",
        ] {
            assert!(
                !is_substantive_work_target(non_work),
                "{non_work} must not be a substantive native target"
            );
        }
    }

    #[test]
    fn default_ttl_is_180s_and_invalid_ttl_falls_back() {
        assert_eq!(PresenceTracker::default().ttl_seconds(), 180.0);
        assert_eq!(PresenceTracker::new(0.0).ttl_seconds(), 180.0);
        assert_eq!(PresenceTracker::new(f64::NAN).ttl_seconds(), 180.0);
        assert_eq!(PresenceTracker::new(45.0).ttl_seconds(), 45.0);
    }

    #[test]
    fn connected_expires_within_one_ttl_without_sleeping() {
        let tracker = PresenceTracker::default();
        let t0 = 10_000.0;
        tracker.record("Ada", &activity("ping", true, false), t0);
        let live = tracker.active(t0 + 179.999);
        assert_eq!(live.len(), 1);
        assert!(live[0].connected);
        assert!(live[0].prover_connected);
        assert!(!live[0].work_recent);
        assert_eq!(live[0].last_action, "ping");

        // At exactly one TTL period the entry is expired and physically removed.
        assert!(tracker.active(t0 + 180.0).is_empty());
        assert_eq!(tracker.stored_len(), 0);
    }

    #[test]
    fn ping_does_not_change_display_last_action() {
        let tracker = PresenceTracker::default();
        tracker.record("Ada", &activity("tools/list", true, false), 100.0);
        tracker.record("Ada", &activity("ping", true, false), 120.0);
        tracker.record("Ada", &activity("ping", true, false), 130.0);
        let live = tracker.active(140.0);
        assert_eq!(live[0].last_action, "tools/list");
        assert_eq!(live[0].last_seen_at, 130.0);
    }

    #[test]
    fn work_recent_survives_connected_ttl_and_evicts_after_work_window() {
        let tracker = PresenceTracker::default();
        let t0 = 10_000.0;
        tracker.record("Ada", &activity("claim_node", true, true), t0);
        let at_200 = tracker.active(t0 + 200.0);
        assert_eq!(at_200.len(), 1);
        assert!(!at_200[0].connected);
        assert!(!at_200[0].prover_connected);
        assert!(at_200[0].work_recent);
        assert_eq!(tracker.active(t0 + 299.0).len(), 1);
        assert!(tracker.active(t0 + 300.0).is_empty());
        assert_eq!(tracker.stored_len(), 0);
    }

    #[test]
    fn five_hundred_idle_connections_bounded_memory_and_cleanup() {
        let tracker = PresenceTracker::default();
        let t0 = 1_000_000.0;
        // 500 idle clients heartbeat every 60s (well inside 180s TTL) for 30 rounds.
        for round in 0..30u32 {
            let now = t0 + f64::from(round) * 60.0;
            for i in 0..500 {
                let member = format!("member-{i:03}");
                tracker.record(&member, &activity("ping", true, false), now);
            }
            assert_eq!(tracker.stored_len(), 500);
            assert_eq!(tracker.active(now).len(), 500);
        }

        // Members 0..250 stop after `last_disconnect_round` (t0 + 1740); 250..500 keep
        // heartbeating. After one 180s TTL from t0+1740 (= t0+1920) the quiet 250 are
        // removed from both `active` output and physical map storage.
        let last_quiet_ping = t0 + 29.0 * 60.0;
        assert_eq!(tracker.active(last_quiet_ping + 179.0).len(), 500);
        let now = last_quiet_ping + 180.0;
        for i in 250..500 {
            tracker.record(
                &format!("member-{i:03}"),
                &activity("ping", true, false),
                now,
            );
        }
        assert_eq!(tracker.active(now).len(), 250);
        assert_eq!(tracker.stored_len(), 250);

        // Everyone stops: after 1 TTL period the map is completely empty.
        assert!(tracker.active(now + 180.0).is_empty());
        assert!(tracker.is_empty());
    }

    #[test]
    fn write_side_sweep_reclaims_expired_entries_even_without_reads() {
        let tracker = PresenceTracker::new(30.0);
        let t0 = 5_000.0;
        for i in 0..100u32 {
            let m = format!("m-{i}");
            tracker.record(&m, &activity("ping", true, false), t0 + f64::from(i) * 0.1);
        }
        assert_eq!(tracker.stored_len(), 100);
        tracker.record("new", &activity("ping", true, false), t0 + 40.0);
        assert_eq!(tracker.stored_len(), 1);
    }

    #[test]
    fn non_prover_sessions_and_non_finite_clock_are_ignored_or_flagged() {
        let tracker = PresenceTracker::default();
        tracker.record("Plan", &activity("tools/\u{0}list", false, false), 100.0);
        let snap = tracker.active(110.0);
        assert_eq!(snap.len(), 1);
        assert!(snap[0].connected);
        assert!(!snap[0].prover_connected);
        assert!(!snap[0].work_recent);
        assert_eq!(snap[0].last_action, "tools/list");
        tracker.record("Plan", &activity("ping", true, true), f64::NAN);
        assert_eq!(tracker.stored_len(), 1);
    }

    #[test]
    fn successful_work_payload_covers_errors_flags_empty_polls_and_rejected() {
        use serde_json::json;
        for target in SUBSTANTIVE_WORK_TARGETS {
            // NativeToolError (no Ok payload) never counts as work.
            assert!(!is_successful_work_payload(target, None), "{target}");
            // ok:false (which tool_ok surfaces as isError:true) never counts.
            assert!(
                !is_successful_work_payload(target, Some(&json!({"ok": false}))),
                "{target}"
            );
            // A normal Ok object payload without failure markers counts.
            assert!(
                is_successful_work_payload(target, Some(&json!({"status": "LEASED"}))),
                "{target}"
            );
        }
        // Non-substantive targets never count even with an Ok payload.
        for non_work in [
            "get_lease_status",
            "list_active_leases",
            "report_presence",
            "ping",
        ] {
            assert!(!is_successful_work_payload(
                non_work,
                Some(&json!({"ok": true, "claimed": true}))
            ));
        }
        // Empty claim polls return isError:false but claimed:false -> NOT working.
        let empty_poll = json!({"node_id": null, "claimed": false, "dispatched": false});
        assert!(!is_successful_work_payload(
            "claim_next_node",
            Some(&empty_poll)
        ));
        assert!(!is_successful_work_payload("claim_node", Some(&empty_poll)));
        assert!(is_successful_work_payload(
            "claim_next_node",
            Some(&json!({"node_id": "n1", "status": "LEASED"}))
        ));
        // Decomposition Rejected payload carries "ok": false, "verified": false.
        let rejected = json!({"ok": false, "verified": false, "error": "glue verification failed"});
        assert!(!is_successful_work_payload(
            "submit_skeleton",
            Some(&rejected)
        ));
        assert!(!is_successful_work_payload(
            "submit_refinement",
            Some(&rejected)
        ));
        // Empty search results are still a successful substantive research call.
        let empty_search =
            json!({"query": "ring", "total_matches": 0, "returned": 0, "results": []});
        assert!(is_successful_work_payload(
            "search_verified_lemmas",
            Some(&empty_search)
        ));
        assert!(is_successful_work_payload(
            "report_failure",
            Some(&json!({"failure_id": 7, "status": "FAILED_FALSE"}))
        ));
    }

    #[test]
    fn planner_activity_only_refreshes_general_liveness_not_prover_fields() {
        let tracker = PresenceTracker::default();
        // Prover substantive work at t=1000 sets both S_W and prover liveness.
        tracker.record("Ada", &activity("claim_node", true, true), 1000.0);
        // Same member's planner-only activity refreshes general `last_seen_at`
        // only, never `last_prover_seen_at` or `last_work_at` (even if work=true).
        tracker.record("Ada", &activity("ping", false, false), 1010.0);
        tracker.record("Ada", &activity("claim_node", false, true), 1020.0);
        {
            let inner = tracker.lock_inner();
            let e = &inner.entries["Ada"];
            assert_eq!(e.last_seen_at, 1020.0);
            assert_eq!(e.last_prover_seen_at, Some(1000.0));
            assert_eq!(e.last_work_at, Some(1000.0));
        }

        // Out-of-order Prover activity also never pulls last_prover_seen_at back.
        tracker.record("Ada", &activity("ping", true, false), 950.0);
        assert_eq!(
            tracker.lock_inner().entries["Ada"].last_prover_seen_at,
            Some(1000.0)
        );

        // At t=1180 prover TTL (180s from 1000) has lapsed while general liveness
        // and S_W (300s) are still alive.
        tracker.record("Ada", &activity("ping", false, false), 1175.0);
        let snap = tracker.active(1180.0);
        assert_eq!(snap.len(), 1);
        assert!(snap[0].connected);
        assert!(!snap[0].prover_connected);
        assert!(snap[0].work_recent);

        // Pure planner-only entry: connected in tracker, never prover_connected.
        tracker.record("Plan", &activity("ping", false, false), 1181.0);
        let plan = tracker
            .active(1182.0)
            .into_iter()
            .find(|e| e.member_key == "Plan")
            .unwrap();
        assert!(plan.connected);
        assert!(!plan.prover_connected);
        assert!(!plan.work_recent);
        assert_eq!(plan.last_work_at, None);
    }

    #[test]
    fn prover_ping_after_planner_only_refreshes_prover_connected_without_work() {
        let tracker = PresenceTracker::default();
        tracker.record("Ada", &activity("ping", true, false), 1000.0);
        // Only planner pings after t=1000: prover TTL lapses at t=1180.
        for t in [1060.0, 1120.0, 1180.0] {
            tracker.record("Ada", &activity("ping", false, false), t);
        }
        let at_1181 = &tracker.active(1181.0)[0];
        assert!(at_1181.connected && !at_1181.prover_connected && !at_1181.work_recent);

        // One Prover ping restores prover_connected but never last_work_at.
        tracker.record("Ada", &activity("ping", true, false), 1185.0);
        let reconnected = &tracker.active(1186.0)[0];
        assert!(reconnected.prover_connected && reconnected.connected);
        assert!(!reconnected.work_recent);
        assert_eq!(reconnected.last_work_at, None);

        // Stale Prover ping at t=1100 cannot pull last_prover_seen_at (1185) back:
        // at t=1350 age from 1185 is 165s (<180), age from 1100 would be 250s.
        tracker.record("Ada", &activity("ping", true, false), 1100.0);
        assert!(tracker.active(1350.0)[0].prover_connected);
        assert!(tracker.active(1185.0 + 180.0).is_empty());
    }

    #[test]
    fn out_of_order_now_does_not_regress_fields_or_sweep_or_panic() {
        let tracker = PresenceTracker::default();
        let mut first = activity("claim_node", true, true);
        first.harness = Some("cli");
        first.model_id = Some("model-a");
        tracker.record("Ada", &first, 10_000.0);
        // Establish a sweep watermark via active() at t=10_020.
        assert_eq!(tracker.active(10_020.0).len(), 1);
        assert_eq!(tracker.lock_inner().last_sweep_at, 10_020.0);

        // Late-arriving older request (t=9_900 < last_seen=10_000 and < last_sweep):
        // must not regress last_seen_at / last_action / last_work_at / metadata.
        let mut stale = activity("tools/list", false, true);
        stale.harness = Some("other");
        stale.model_id = Some("model-b");
        tracker.record("Ada", &stale, 9_900.0);
        let snap = tracker.active(10_020.0);
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].last_seen_at, 10_000.0);
        assert_eq!(snap[0].last_action, "claim_node");
        assert_eq!(snap[0].last_work_at, Some(10_000.0));
        assert!(snap[0].connected && snap[0].prover_connected);
        assert_eq!(
            tracker.lock_inner().entries["Ada"].last_prover_seen_at,
            Some(10_000.0)
        );
        assert_eq!(snap[0].harness.as_deref(), Some("cli"));
        assert_eq!(snap[0].model_id.as_deref(), Some("model-a"));

        // Older non-work call after a newer work call cannot pull last_work_at back.
        tracker.record(
            "Ada",
            &activity("search_verified_lemmas", true, true),
            9_950.0,
        );
        assert_eq!(tracker.active(10_020.0)[0].last_work_at, Some(10_000.0));
        assert_eq!(
            tracker.lock_inner().entries["Ada"].last_prover_seen_at,
            Some(10_000.0)
        );

        // `now < last_sweep_at` on write and read must not sweep away newer entries
        // nor move `last_sweep_at` backwards.
        tracker.record("Bob", &activity("ping", true, false), 9_800.0);
        assert_eq!(tracker.lock_inner().last_sweep_at, 10_020.0);
        let at_old_read = tracker.active(9_800.0);
        assert!(at_old_read.iter().any(|e| e.member_key == "Ada"));
        assert_eq!(tracker.lock_inner().last_sweep_at, 10_020.0);
        assert!(tracker
            .active(10_020.0)
            .iter()
            .any(|e| e.member_key == "Ada"));
    }

    #[test]
    fn hard_cap_sweeps_expired_then_evicts_oldest_last_seen_at() {
        let tracker = PresenceTracker::new(180.0);
        let base = 50_000.0;
        for i in 0..MAX_TRACKED_MEMBERS {
            tracker.record(
                &format!("m-{i:04}"),
                &activity("ping", true, false),
                base + (i as f64) * 0.01,
            );
        }
        assert_eq!(tracker.stored_len(), MAX_TRACKED_MEMBERS);

        // Updating an existing member at cap must not evict anyone.
        tracker.record("m-0000", &activity("ping", true, false), base + 50.0);
        assert_eq!(tracker.stored_len(), MAX_TRACKED_MEMBERS);

        // Inserting a brand-new member while all entries are live evicts the
        // oldest `last_seen_at` (`m-0001`, since `m-0000` was refreshed).
        tracker.record("m-new", &activity("ping", true, false), base + 51.0);
        assert_eq!(tracker.stored_len(), MAX_TRACKED_MEMBERS);
        let keys: std::collections::BTreeSet<String> = tracker
            .active(base + 51.0)
            .into_iter()
            .map(|s| s.member_key)
            .collect();
        assert!(keys.contains("m-0000"));
        assert!(keys.contains("m-new"));
        assert!(!keys.contains("m-0001"));

        // Once expired, a single new write sweeps all expired entries first.
        tracker.record("m-fresh", &activity("ping", true, false), base + 500.0);
        assert_eq!(tracker.stored_len(), 1);
    }
}
