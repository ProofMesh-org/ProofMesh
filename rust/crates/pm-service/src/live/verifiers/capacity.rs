//! Per-lane telemetry from the deduplicated worker snapshot and, when present,
//! complete upstream per-lane summaries (#1383 / PMEV #30).
//! `capacity_by_lane` remains an optional Host-compatible extension; PMEV #45's
//! `lanes[]` is a queue/lease summary and is never read as lane capacity here.
//! This projection grants no permissions, never mutates `pool.workers`, and
//! does not select workers or feed import evidence / job admission.

mod summary;

use super::worker::non_empty_worker_id;
use super::ExternalVerifierPoolSnapshot;
use crate::verifier::lanes::{capacity_lane_for_capability, CAPACITY_LANES as LANES};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;

pub(super) use summary::LaneSummaryObservation;

/// Full-pool per-lane summary from the optional `capacity_by_lane` extension.
/// Unlike a worker detail sample, these figures are not bounded by upstream
/// detail row/byte cutoffs unless flagged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LaneSummary {
    pub reported: bool,
    pub workers: Option<i64>,
    pub free_slots: i64,
    pub partial: bool,
    pub queue_reported: bool,
    pub queued: i64,
}

pub(super) struct ProjectArgs<'a> {
    pub pool: Option<&'a ExternalVerifierPoolSnapshot>,
    pub pool_configured: bool,
    /// Configured source count, used when `pool` is `None` (total source outage).
    pub sources_total: usize,
    pub now: f64,
}

fn shared_draft_marker(worker: &Value) -> bool {
    worker
        .get("participant_shared_drafts")
        .and_then(Value::as_bool)
        .or_else(|| {
            worker
                .pointer("/capabilities/participant_shared_drafts")
                .and_then(Value::as_bool)
        })
        .unwrap_or(false)
}

/// Positive mathlib evidence consistent with `import_evidence` mathlib flag
/// semantics: explicit `mathlib` boolean wins (so `mathlib: false` never counts,
/// even if `verified_modules` lists Mathlib); when `mathlib` is missing or
/// non-boolean, `verified_modules` must explicitly contain `"Mathlib"`.
fn has_positive_mathlib_evidence(worker: &Value) -> bool {
    if let Some(flag) = worker.get("mathlib").and_then(Value::as_bool) {
        return flag;
    }
    worker
        .get("verified_modules")
        .and_then(Value::as_array)
        .is_some_and(|mods| {
            mods.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .any(|m| m == "Mathlib")
        })
}

/// Single-row capability rule: explicit `effective_kinds` (top-level or nested)
/// takes precedence, including over `mathlib` and `capability`. PMEV #45 publishes
/// `mathlib: false` (PMEV does not attest host Mathlib imports) alongside explicit
/// `effective_kinds` containing `L1_MATHLIB`: capacity lanes follow `effective_kinds`
/// while `pool.workers` keeps `mathlib: false` for `import_evidence` admission.
fn supports(worker: &Value, lane: &str) -> bool {
    let draft_lane = matches!(lane, "L1" | "L1_MATHLIB");
    if !draft_lane && worker["trusted"] != true {
        return false;
    }
    if let Some(kinds) = worker
        .get("effective_kinds")
        .or_else(|| worker.pointer("/capabilities/effective_kinds"))
    {
        return kinds
            .as_array()
            .is_some_and(|kinds| kinds.iter().any(|kind| kind == lane));
    }
    if let Some(capability) = worker.get("capability") {
        let Some(capability) = capability.as_str() else {
            // Explicit `capability: null` or non-string is authoritative and
            // never falls back to the shared draft marker (only absence does).
            return false;
        };
        if let Some(mapped) = capacity_lane_for_capability(capability) {
            if mapped == lane {
                return true;
            }
        }
        // Shared draft marker is not short-circuited by an explicit capability,
        // but L1_MATHLIB extension is allowed ONLY for canonical `lean4:l1`
        // (never `lean4:l1-glue` or non-L1 owning capabilities) with positive
        // mathlib evidence. Missing mathlib evidence stays unknown (false).
        return lane == "L1_MATHLIB"
            && capability == "lean4:l1"
            && shared_draft_marker(worker)
            && has_positive_mathlib_evidence(worker);
    }
    draft_lane && shared_draft_marker(worker)
}

fn contributes(worker: &Value, now: f64) -> bool {
    if worker["status"] != "ONLINE" || worker["ready"] == false || worker["probe_pending"] == true {
        return false;
    }
    // An explicitly expired capacity lease never contributes free capacity,
    // even if a lagging upstream row still carries ready=true or non-zero slots.
    if let Some(expires_at) = worker["capacity_expires_at"].as_f64() {
        if expires_at <= now {
            return false;
        }
    }
    if let Some(cooldown_until) = worker["cooldown_until"].as_f64() {
        if cooldown_until > now {
            return false;
        }
    }
    true
}

/// Secondary observations may lend explicit `effective_kinds` to a lane view
/// ONLY while online, ready, non-probing, non-expired, non-cooldown and not
/// quarantined. Offline/quarantined/expired/stale source capabilities never mix
/// into a healthy row's slots.
fn capability_source_eligible(row: &Value, now: f64) -> bool {
    row["quarantined"] != true && row["status"] != "QUARANTINED" && contributes(row, now)
}

/// Build the per-row supported lane set for capacity projection ONLY.
/// Pure function over `p.workers` and the side observation map: `p.workers` is
/// never mutated, so `import_evidence` and MCP/admin worker rows are unaffected.
fn lane_kinds_for_row(
    row: &Value,
    pool: &ExternalVerifierPoolSnapshot,
    now: f64,
) -> BTreeSet<String> {
    let mut set: BTreeSet<String> = LANES
        .iter()
        .filter(|lane| supports(row, lane))
        .map(|lane| (*lane).to_string())
        .collect();

    // Explicit empty / null / non-array `effective_kinds` on the primary row is
    // an authoritative statement and must never be overridden by other sources.
    let explicit_kinds_blocks_merge = row
        .get("effective_kinds")
        .or_else(|| row.pointer("/capabilities/effective_kinds"))
        .is_some_and(|v| v.as_array().is_none_or(|arr| arr.is_empty()));
    if explicit_kinds_blocks_merge {
        return set;
    }

    if let Some(wid) = non_empty_worker_id(row) {
        if let Some(observations) = pool.capacity_capability_rows.get(wid) {
            let mathlib_disabled = row.get("mathlib").and_then(Value::as_bool) == Some(false);
            for obs in observations {
                if !capability_source_eligible(obs, now) {
                    continue;
                }
                let kinds = obs
                    .get("effective_kinds")
                    .or_else(|| obs.pointer("/capabilities/effective_kinds"))
                    .and_then(Value::as_array);
                if let Some(kinds) = kinds {
                    for kind in kinds.iter().filter_map(Value::as_str) {
                        // Side-map borrowing must never bypass `supports`'s
                        // non-draft trust gate on the primary row (including
                        // the primary row's own observation in this map).
                        if !matches!(kind, "L1" | "L1_MATHLIB") && row["trusted"] != true {
                            continue;
                        }
                        // Never resurrect an explicit `mathlib: false` on the
                        // primary row from a secondary source's claim.
                        if kind == "L1_MATHLIB" && mathlib_disabled {
                            continue;
                        }
                        set.insert(kind.to_string());
                    }
                }
            }
        }
    }
    set
}

/// Returns `(free_slots, from_explicit_upstream_field)`.
/// `from_explicit_upstream_field` is true iff the figure came from an explicit
/// numeric `available_trusted_slots` / `available_draft_slots` (for L1_MATHLIB) or
/// `available_slots`, never from a `max_concurrency - active_jobs` estimate.
pub(super) fn worker_free_slots(row: &Value, lane: &str) -> (i64, bool) {
    let slots = row["max_concurrency"].as_i64().unwrap_or(0).max(0);
    let active = row["active_jobs"].as_i64().unwrap_or(slots).max(0);
    let remaining = (slots - active).max(0);
    let max_reported = row
        .get("max_concurrency_reported")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| row.get("max_concurrency").and_then(Value::as_i64).is_some());
    // The server has already deducted live leases from all availability
    // fields. Older servers may only report the shared count or the ceiling.
    let field = if lane == "L1_MATHLIB" {
        "available_draft_slots"
    } else {
        "available_trusted_slots"
    };
    if max_reported {
        let shared = row["available_slots"]
            .as_i64()
            .unwrap_or(remaining)
            .clamp(0, remaining);
        if let Some(v) = row[field].as_i64() {
            return (v.clamp(0, shared), true);
        }
        if row["available_slots"].as_i64().is_some() {
            return (shared, true);
        }
        return (remaining, false);
    }
    // Upstream omitted `max_concurrency` (row carries wire default 1): explicit
    // availability is NOT clamped to the synthetic 1-slot physical ceiling.
    if let Some(v) = row[field].as_i64() {
        return (v.max(0), true);
    }
    if let Some(shared) = row["available_slots"].as_i64() {
        return (shared.max(0), true);
    }
    (remaining, false)
}

pub(super) fn lane_entry(
    reported: bool,
    workers: i64,
    free_slots: i64,
    partial: bool,
    slots_explicit: bool,
) -> Value {
    let free_slots_reported = reported && !partial && slots_explicit;
    json!({
        "reported": reported, "workers": workers, "free_slots": free_slots,
        "queue_reported": false, "queued": 0,
        "partial": partial, "free_slots_reported": free_slots_reported,
    })
}

/// Sum each shared worker once per queue. Per-capability totals overlap,
/// and legacy ceilings cannot tell us whether formal work is admissible.
/// Returns `None` (so `/api/verifiers` omits `available_*`) whenever telemetry is
/// incomplete: partial source failure, detail truncation, telemetry partiality,
/// PMEV `capacity_partial`, or missing/contradictory per-worker slot fields.
pub(super) fn available_by_queue(pool: &ExternalVerifierPoolSnapshot) -> Option<(i64, i64)> {
    if pool.sources_unavailable > 0
        || pool.details_truncated
        || pool.telemetry_partial
        || pool.capacity_partial
    {
        return None;
    }
    // Probing workers are included in the server's online count but cannot
    // take jobs. Check the inventory before selecting dispatchable rows.
    if pool.workers.is_empty() || pool.workers.len() < pool.total_workers.max(pool.online_workers) {
        return None;
    }
    let mut trusted = 0i64;
    let mut draft = 0i64;
    for row in &pool.workers {
        if row["status"] != "ONLINE"
            || row["quarantined"] == true
            || row["ready"] == false
            || row["probe_pending"] == true
        {
            continue;
        }
        if row["worker_id"].as_str()?.is_empty()
            || row["available_trusted_slots"].as_i64()? < 0
            || row["available_draft_slots"].as_i64()? < 0
        {
            return None;
        }
        if row["trusted"] == true && row["trusted_dispatch"] != false {
            trusted = trusted.checked_add(worker_free_slots(row, "L1").0)?;
        }
        draft = draft.checked_add(worker_free_slots(row, "L1_MATHLIB").0)?;
    }
    Some((trusted, draft))
}

/// Build `(capacity, capacity_status)` shared by `/api/verifiers` and
/// `/api/cluster/live`'s `online.verifiers` (and admin overview's mirror).
/// `capacity` keeps its existing five compatibility fields per lane (`reported`,
/// `workers`, `free_slots`, `queue_reported`, `queued`, numbers never become
/// null) plus `partial` and `free_slots_reported`. Pool-level completeness and
/// source availability flags live in the sibling `capacity_status` object.
pub(super) fn project(args: ProjectArgs<'_>) -> (Value, Value) {
    let pool_unconfigured = args.pool.is_none() && !args.pool_configured;
    let pool_unavailable = if pool_unconfigured {
        false
    } else {
        match args.pool {
            None => args.pool_configured,
            Some(p) => p.sources_total > 0 && p.sources_reported == 0,
        }
    };

    // Defensive per-worker dedup using the SAME identity rule as upstream:
    // non-empty `worker_id` deduplicated (first row wins), missing/empty
    // `worker_id` rows never deduplicated against each other and retained in
    // `pool.workers` (lane capacity below still skips anonymous rows).
    let mut seen_ids = BTreeSet::new();
    let mut rows: Vec<&Value> = Vec::new();
    if let Some(p) = args.pool {
        for row in &p.workers {
            match non_empty_worker_id(row) {
                Some(wid) => {
                    if seen_ids.insert(wid.to_string()) {
                        rows.push(row);
                    }
                }
                None => rows.push(row),
            }
        }
    }

    let merged_kinds: Vec<BTreeSet<String>> = match args.pool {
        Some(p) => rows
            .iter()
            .map(|row| lane_kinds_for_row(row, p, args.now))
            .collect(),
        None => rows.iter().map(|_| BTreeSet::new()).collect(),
    };

    let mut capacity = Map::new();
    let mut any_lane_partial = false;
    for lane in LANES {
        let entry = if pool_unavailable || pool_unconfigured {
            lane_entry(false, 0, 0, false, false)
        } else if let Some(p) = args.pool {
            let mut reported = false;
            let mut row_workers = 0i64;
            let mut row_free_slots = 0i64;
            let mut all_counted_explicit = true;
            for (idx, row) in rows.iter().enumerate() {
                // Baseline lane rule: anonymous rows stay in `pool.workers` but
                // never set `reported` or contribute lane workers/slots.
                if non_empty_worker_id(row).is_none()
                    || row["quarantined"] == true
                    || row["status"] == "QUARANTINED"
                    || !merged_kinds[idx].contains(lane)
                {
                    continue;
                }
                reported = true;
                if !contributes(row, args.now) {
                    continue;
                }
                let (slots, explicit) = worker_free_slots(row, lane);
                row_workers += 1;
                row_free_slots = row_free_slots.saturating_add(slots);
                all_counted_explicit = all_counted_explicit && explicit;
            }

            if let Some(observations) = p.lane_summaries.get(lane).filter(|s| !s.is_empty()) {
                summary::project_summary_lane(p, observations, row_workers)
            } else {
                let partial = p.details_truncated
                    || p.sources_unavailable > 0
                    || p.telemetry_partial
                    || p.capacity_partial;
                // Only complete rows with explicit upstream slot evidence for
                // every counted worker are `free_slots_reported` (real 0 allowed).
                let slots_explicit = row_workers > 0 && all_counted_explicit;
                lane_entry(
                    reported,
                    row_workers,
                    row_free_slots,
                    partial,
                    slots_explicit,
                )
            }
        } else {
            lane_entry(false, 0, 0, false, false)
        };
        if entry["partial"] == true {
            any_lane_partial = true;
        }
        capacity.insert(lane.into(), entry);
    }

    let (sources_total, sources_reported) = match args.pool {
        Some(p)
            if p.sources_total == 0 && p.sources_reported == 0 && p.sources_unavailable == 0 =>
        {
            // Hand-built snapshot without per-source counters: keep 0/0/0 so
            // invariants hold without fabricating unavailable sources.
            (0usize, 0usize)
        }
        Some(p) => {
            let configured_extra = if args.pool_configured {
                args.sources_total
            } else {
                0
            };
            let total = p
                .sources_total
                .max(p.sources_reported)
                .max(configured_extra);
            let reported = p.sources_reported.min(total);
            (total, reported)
        }
        None => (args.sources_total, 0),
    };
    let sources_unavailable = sources_total.saturating_sub(sources_reported);
    let telemetry_partial =
        !pool_unavailable && !pool_unconfigured && args.pool.is_some_and(|p| p.telemetry_partial);
    let capacity_partial =
        !pool_unavailable && !pool_unconfigured && args.pool.is_some_and(|p| p.capacity_partial);
    let details_truncated =
        !pool_unavailable && !pool_unconfigured && args.pool.is_some_and(|p| p.details_truncated);
    let partial = !pool_unavailable
        && !pool_unconfigured
        && (any_lane_partial || sources_unavailable > 0 || telemetry_partial || capacity_partial);
    let complete = !pool_unavailable && !pool_unconfigured && !partial;
    let status = json!({
        "complete": complete,
        "partial": partial,
        "unavailable": pool_unavailable,
        "sources_total": sources_total,
        "sources_reported": sources_reported,
        "sources_unavailable": sources_unavailable,
        "details_truncated": details_truncated,
    });
    (Value::Object(capacity), status)
}

#[cfg(test)]
pub(super) fn lanes_only(pool: Option<&ExternalVerifierPoolSnapshot>) -> Value {
    project(ProjectArgs {
        pool_configured: pool.is_some(),
        pool,
        sources_total: 0,
        now: 1_700_000_000.0,
    })
    .0
}
