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
pub(crate) mod tests;
