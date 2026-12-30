//! Component-identity-aware aggregation of optional `capacity_by_lane` summaries.
//! Maintainer P0 fix (#1384 review): never flatten summaries across all sources
//! and fold by value equality. Within one connected merge component summaries
//! deduplicate (or conservatively conflict -> partial); across components that are
//! PROVEN independent (pairwise disjoint non-empty explicit `pool_id` sets) figures
//! are summed with `saturating_add`; when independence cannot be confirmed we
//! never report complete and conservatively use `partial` + `free_slots_reported=false`.

use super::{lane_entry, LaneSummary};
use crate::live::verifiers::ExternalVerifierPoolSnapshot;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

/// One distinct source's parsed lane summary observation, tagged with the
/// connected source component it belongs to and that component's explicit
/// `pool_id` set. Constructed only by `client::merge` (never deserialized).
#[derive(Debug, Clone)]
pub(crate) struct LaneSummaryObservation {
    pub component: usize,
    pub pool_ids: BTreeSet<String>,
    pub summary: LaneSummary,
}

struct CompSummary {
    pool_ids: BTreeSet<String>,
    reported: bool,
    workers: Option<i64>,
    free_slots: i64,
    partial: bool,
    queue_reported: bool,
    queued: i64,
}

fn collapse_component(obs: &[&LaneSummaryObservation]) -> CompSummary {
    let mut pool_ids = BTreeSet::new();
    for o in obs {
        pool_ids.extend(o.pool_ids.iter().cloned());
    }
    // Deduplicate identical capacity summaries inside one overlap component by
    // capacity figures only (queue fields merge leniently so volatile queue
    // numbers never manufacture a false conflict between overlapping views).
    let mut candidates: Vec<LaneSummary> = Vec::new();
    for o in obs {
        let s = &o.summary;
        if let Some(existing) = candidates.iter_mut().find(|c| {
            c.reported == s.reported
                && c.workers == s.workers
                && c.free_slots == s.free_slots
                && c.partial == s.partial
        }) {
            existing.queue_reported = existing.queue_reported && s.queue_reported;
            existing.queued = existing.queued.max(s.queued);
        } else {
            candidates.push(s.clone());
        }
    }
    if candidates.len() == 1 {
        let c = &candidates[0];
        CompSummary {
            pool_ids,
            reported: c.reported,
            workers: c.workers,
            free_slots: c.free_slots.max(0),
            partial: c.partial,
            queue_reported: c.queue_reported,
            queued: c.queued,
        }
    } else {
        // Sources inside the SAME overlap component disagree on this lane's
        // summary: never sum them, conservatively take max with partial=true.
        let reported = candidates.iter().any(|c| c.reported);
        let workers = candidates.iter().filter_map(|c| c.workers).max();
        let free_slots = candidates
            .iter()
            .map(|c| c.free_slots)
            .max()
            .unwrap_or(0)
            .max(0);
        CompSummary {
            pool_ids,
            reported,
            workers,
            free_slots,
            partial: true,
            queue_reported: false,
            queued: 0,
        }
    }
}

fn sets_pairwise_independent(pool_id_sets: &[&BTreeSet<String>]) -> bool {
    for (i, a) in pool_id_sets.iter().enumerate() {
        if a.is_empty() {
            return false;
        }
        for b in pool_id_sets.iter().skip(i + 1) {
            if !a.is_disjoint(b) {
                return false;
            }
        }
    }
    true
}

pub(super) fn project_summary_lane(
    p: &ExternalVerifierPoolSnapshot,
    observations: &[LaneSummaryObservation],
    row_workers: i64,
) -> Value {
    let mut by_component: BTreeMap<usize, Vec<&LaneSummaryObservation>> = BTreeMap::new();
    for obs in observations {
        by_component.entry(obs.component).or_default().push(obs);
    }
    let comp_summaries: Vec<CompSummary> = by_component
        .into_values()
        .map(|obs| collapse_component(&obs))
        .collect();

    // Coverage is incomplete if any distinct responding source omitted an
    // unparseable/lane-missing summary while another source reported it, or if
    // any merge component contributed no summary for this lane.
    let coverage_incomplete = (p.distinct_sources_reported > 0
        && observations.len() < p.distinct_sources_reported)
        || (p.merge_component_count > 0 && comp_summaries.len() < p.merge_component_count);
    let pool_partial = p.sources_unavailable > 0 || p.telemetry_partial || p.capacity_partial;

    if comp_summaries.len() == 1 {
        let cs = &comp_summaries[0];
        let partial = cs.partial || pool_partial || coverage_incomplete;
        let mut entry = if cs.reported {
            // Missing `workers` in summary never drags complete summary
            // `free_slots` into partial; and truncated sample `workers` is never
            // mixed into a `partial: false` complete row.
            let w = match cs.workers {
                Some(w) => w.max(0),
                None if !p.details_truncated && !pool_partial => row_workers.max(0),
                None => 0,
            };
            lane_entry(true, w, cs.free_slots.max(0), partial, true)
        } else {
            lane_entry(false, 0, 0, partial, false)
        };
        entry["queue_reported"] = json!(cs.queue_reported);
        entry["queued"] = json!(if cs.queue_reported { cs.queued } else { 0 });
        return entry;
    }

    let pool_id_refs: Vec<&BTreeSet<String>> =
        comp_summaries.iter().map(|cs| &cs.pool_ids).collect();
    let all_independent = sets_pairwise_independent(&pool_id_refs);

    if all_independent {
        // Proven independent components: SUM saturating across components.
        let partial =
            comp_summaries.iter().any(|cs| cs.partial) || pool_partial || coverage_incomplete;
        let any_reported = comp_summaries.iter().any(|cs| cs.reported);
        if !any_reported {
            return lane_entry(false, 0, 0, partial, false);
        }
        let reported_comps: Vec<&CompSummary> =
            comp_summaries.iter().filter(|cs| cs.reported).collect();
        let free_sum = reported_comps
            .iter()
            .fold(0i64, |acc, cs| acc.saturating_add(cs.free_slots.max(0)));
        let summed_workers: Option<i64> = reported_comps.iter().try_fold(0i64, |acc, cs| {
            cs.workers.map(|w| acc.saturating_add(w.max(0)))
        });
        let w = match summed_workers {
            Some(w) => w.max(0),
            None if !p.details_truncated && !pool_partial => row_workers.max(0),
            None => 0,
        };
        let mut entry = lane_entry(true, w, free_sum, partial, true);
        let queue_reported = comp_summaries.iter().all(|cs| cs.queue_reported);
        let queued = if queue_reported {
            reported_comps
                .iter()
                .filter(|cs| cs.queue_reported)
                .fold(0i64, |acc, cs| acc.saturating_add(cs.queued.max(0)))
        } else {
            0
        };
        entry["queue_reported"] = json!(queue_reported);
        entry["queued"] = json!(queued);
        entry
    } else {
        // Independence between components cannot be confirmed: NEVER complete.
        // Conservative max (never sum) with partial=true and free_slots_reported=false.
        let any_reported = comp_summaries.iter().any(|cs| cs.reported);
        if !any_reported {
            return lane_entry(false, 0, 0, true, false);
        }
        let reported_comps: Vec<&CompSummary> =
            comp_summaries.iter().filter(|cs| cs.reported).collect();
        let w = reported_comps
            .iter()
            .filter_map(|cs| cs.workers)
            .max()
            .unwrap_or(if !p.details_truncated { row_workers } else { 0 })
            .max(0);
        let free = reported_comps
            .iter()
            .map(|cs| cs.free_slots)
            .max()
            .unwrap_or(0)
            .max(0);
        let mut entry = lane_entry(true, w, free, true, false);
        entry["queue_reported"] = json!(false);
        entry["queued"] = json!(0);
        entry
    }
}
