//! Pure per-component and uncertain-group counter combination (#1383).
//! Within one component overlapping sources never have shared counters summed;
//! only across proven-independent components/groups are totals summed.

use super::source::{row_totals, RowTotals, SourceMetrics};
use super::DistinctSource;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default, Clone)]
pub(super) struct ComponentTotals {
    pub online: i64,
    pub total: i64,
    pub busy: i64,
    pub slots: i64,
    pub queued: i64,
    pub leased: i64,
    pub done: i64,
    pub failed: i64,
    pub failed_env: i64,
    pub extra_jobs: BTreeMap<String, i64>,
    pub attempt_classes: BTreeMap<String, i64>,
    pub queue_by_worker: BTreeMap<String, BTreeMap<String, i64>>,
    pub queue_by_member: BTreeMap<String, BTreeMap<String, i64>>,
}

pub(super) struct ComponentResult {
    pub ct: ComponentTotals,
    pub queue_split: Option<(i64, i64)>,
    pub queue_unsafe: bool,
    pub pool_ids: BTreeSet<String>,
    pub has_stats: bool,
    pub member_indices: Vec<usize>,
}

pub(super) fn merge_max_map(dst: &mut BTreeMap<String, i64>, src: &BTreeMap<String, i64>) {
    for (k, v) in src {
        let e = dst.entry(k.clone()).or_insert(0);
        *e = (*e).max(*v);
    }
}

fn merge_max_nested(
    dst: &mut BTreeMap<String, BTreeMap<String, i64>>,
    src: &BTreeMap<String, BTreeMap<String, i64>>,
) {
    for (entity, classes) in src {
        merge_max_map(dst.entry(entity.clone()).or_default(), classes);
    }
}

pub(super) fn sum_map(dst: &mut BTreeMap<String, i64>, src: &BTreeMap<String, i64>) {
    for (k, v) in src {
        let e = dst.entry(k.clone()).or_insert(0);
        *e = e.saturating_add(*v);
    }
}

pub(super) fn sum_nested(
    dst: &mut BTreeMap<String, BTreeMap<String, i64>>,
    src: &BTreeMap<String, BTreeMap<String, i64>>,
) {
    for (entity, classes) in src {
        let target = dst.entry(entity.clone()).or_default();
        for (cls, v) in classes {
            let e = target.entry(cls.clone()).or_insert(0);
            *e = e.saturating_add(*v);
        }
    }
}

pub(super) fn max_merge_maps(ct: &mut ComponentTotals, m: &SourceMetrics) {
    merge_max_map(&mut ct.extra_jobs, &m.extra_jobs);
    merge_max_map(&mut ct.attempt_classes, &m.attempt_classes);
    merge_max_nested(&mut ct.queue_by_worker, &m.queue_by_worker);
    merge_max_nested(&mut ct.queue_by_member, &m.queue_by_member);
}

/// Deduplicated rows inside a slice of sources (non-empty `worker_id` dedups by
/// first configured priority, anonymous rows each kept once).
pub(super) fn dedup_rows_across_sources(
    source_indices: impl Iterator<Item = usize>,
    distinct: &[DistinctSource],
) -> Vec<&Value> {
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut rows: Vec<&Value> = Vec::new();
    for i in source_indices {
        for row in &distinct[i].norm_rows {
            match super::super::super::worker::non_empty_worker_id(row) {
                Some(wid) => {
                    if seen.insert(wid) {
                        rows.push(row);
                    }
                }
                None => rows.push(row),
            }
        }
    }
    rows
}

pub(super) fn aggregate_component(
    c_indices: &[usize],
    distinct: &[DistinctSource],
    telemetry_partial: &mut bool,
) -> ComponentResult {
    let overlap = c_indices.len() > 1;
    let any_truncated = c_indices
        .iter()
        .any(|&i| distinct[i].flags.detail_truncated || distinct[i].flags.inconsistent_totals);
    if overlap && any_truncated {
        *telemetry_partial = true;
    }

    let comp_rows = dedup_rows_across_sources(c_indices.iter().copied(), distinct);
    let d_rt = row_totals(comp_rows.into_iter());
    let ms: Vec<&SourceMetrics> = c_indices.iter().map(|&i| &distinct[i].metrics).collect();

    let mut ct = ComponentTotals::default();
    if !overlap && !any_truncated {
        // Non-overlapping clean source: baseline reported pool counters.
        let m = ms[0];
        ct.online = m.reported_online.max(0);
        ct.total = m.reported_total.max(0).max(ct.online);
        ct.busy = m.busy_reported;
        ct.slots = m.slots_reported;
        ct.queued = m.queued;
        ct.leased = m.claimed;
        ct.done = m.done;
        ct.failed = m.failed;
        ct.failed_env = m.failed_env;
        ct.extra_jobs = m.extra_jobs.clone();
        ct.attempt_classes = m.attempt_classes.clone();
        ct.queue_by_worker = m.queue_by_worker.clone();
        ct.queue_by_member = m.queue_by_member.clone();
    } else if !any_truncated {
        // Complete, self-consistent overlapping details: the union of
        // deduplicated worker rows gives exact pool worker/slot/busy counters,
        // identical under any source permutation.
        ct.online = d_rt.online.max(0);
        ct.total = d_rt.total.max(ct.online).max(0);
        ct.busy = d_rt.busy.max(0);
        ct.slots = d_rt.slots.max(0);
        for m in &ms {
            ct.queued = ct.queued.max(m.queued);
            ct.leased = ct.leased.max(m.claimed);
            ct.done = ct.done.max(m.done);
            ct.failed = ct.failed.max(m.failed);
            ct.failed_env = ct.failed_env.max(m.failed_env);
            max_merge_maps(&mut ct, m);
        }
        ct.leased = ct.leased.max(ct.busy);
        ct.done = ct.done.max(d_rt.done);
        ct.failed = ct.failed.max(d_rt.non_env_failed);
        ct.failed_env = ct.failed_env.max(d_rt.env_faults);
    } else {
        // Truncated or self-inconsistent source(s) (single or overlap):
        // conservative max of reported totals and deduplicated visible row sums,
        // never summing overlapping full-window totals.
        for m in &ms {
            ct.online = ct.online.max(m.reported_online);
            ct.total = ct.total.max(m.reported_total);
            ct.busy = ct.busy.max(m.busy_reported);
            ct.slots = ct.slots.max(m.slots_reported);
            ct.queued = ct.queued.max(m.queued);
            ct.leased = ct.leased.max(m.claimed);
            ct.done = ct.done.max(m.done);
            ct.failed = ct.failed.max(m.failed);
            ct.failed_env = ct.failed_env.max(m.failed_env);
            max_merge_maps(&mut ct, m);
        }
        ct.online = ct.online.max(d_rt.online).max(0);
        ct.total = ct.total.max(d_rt.total).max(ct.online).max(0);
        ct.busy = ct.busy.max(d_rt.busy).max(0);
        ct.slots = ct.slots.max(d_rt.slots).max(0);
        ct.leased = ct.leased.max(ct.busy);
        ct.done = ct.done.max(d_rt.done).max(0);
        ct.failed = ct.failed.max(d_rt.non_env_failed).max(0);
        ct.failed_env = ct.failed_env.max(d_rt.env_faults).max(0);
    }

    let any_malformed_queue = c_indices.iter().any(|&i| distinct[i].queue.malformed_queue);
    let mut queue_unsafe = any_malformed_queue;
    let splits: Vec<Option<(i64, i64)>> =
        c_indices.iter().map(|&i| distinct[i].queue.split).collect();
    let mut queue_split = if !overlap {
        splits[0]
    } else if splits.iter().all(Option::is_some) {
        let first = splits[0].unwrap();
        if splits.iter().all(|s| *s == Some(first)) {
            // Identical queue classification across overlapping views of one
            // component deduplicates to that single classification (never sums).
            Some(first)
        } else {
            // Disagreeing queue classifications inside an overlap component:
            // never pair one source's `max(queued)` with summed splits.
            queue_unsafe = true;
            *telemetry_partial = true;
            None
        }
    } else {
        // At least one source omits a classification dimension: omit the split
        // on the merged pool rather than fabricating 0. Omission alone is not
        // malformed telemetry (`multi_source_order_*` stays complete).
        None
    };
    if queue_unsafe {
        queue_split = None;
    }
    if let Some((t, d)) = queue_split {
        if t < 0 || d < 0 || t.checked_add(d) != Some(ct.queued) {
            queue_split = None;
            queue_unsafe = true;
        }
    }

    let pool_ids = c_indices
        .iter()
        .filter_map(|&i| distinct[i].pool_id.clone())
        .collect();
    let has_stats = c_indices.iter().any(|&i| distinct[i].is_stats_source);
    ComponentResult {
        ct,
        queue_split,
        queue_unsafe,
        pool_ids,
        has_stats,
        member_indices: c_indices.to_vec(),
    }
}

/// Combine multiple merge components whose mutual independence is NOT proven
/// (e.g. multiple `/v1/stats` lane URLs without distinct explicit `pool_id`):
/// conservative max of component metrics and group-wide deduplicated row floors,
/// never summing pool-wide `busy_slots`/`total_slots`/`queued` across URLs.
pub(super) fn aggregate_uncertain_group(
    comps: &[&ComponentResult],
    distinct: &[DistinctSource],
) -> ComponentResult {
    let mut source_indices = Vec::new();
    for c in comps {
        source_indices.extend(c.member_indices.iter().copied());
    }
    let group_rows = dedup_rows_across_sources(source_indices.iter().copied(), distinct);
    let g_rt: RowTotals = row_totals(group_rows.into_iter());

    let mut ct = ComponentTotals::default();
    for c in comps {
        let t = &c.ct;
        ct.online = ct.online.max(t.online);
        ct.total = ct.total.max(t.total);
        ct.busy = ct.busy.max(t.busy);
        ct.slots = ct.slots.max(t.slots);
        ct.queued = ct.queued.max(t.queued);
        ct.leased = ct.leased.max(t.leased);
        ct.done = ct.done.max(t.done);
        ct.failed = ct.failed.max(t.failed);
        ct.failed_env = ct.failed_env.max(t.failed_env);
        merge_max_map(&mut ct.extra_jobs, &t.extra_jobs);
        merge_max_map(&mut ct.attempt_classes, &t.attempt_classes);
        merge_max_nested(&mut ct.queue_by_worker, &t.queue_by_worker);
        merge_max_nested(&mut ct.queue_by_member, &t.queue_by_member);
    }
    ct.online = ct.online.max(g_rt.online).max(0);
    ct.total = ct.total.max(g_rt.total).max(ct.online).max(0);
    ct.busy = ct.busy.max(g_rt.busy).max(0);
    ct.slots = ct.slots.max(g_rt.slots).max(0);
    ct.leased = ct.leased.max(ct.busy);
    ct.done = ct.done.max(g_rt.done).max(0);
    ct.failed = ct.failed.max(g_rt.non_env_failed).max(0);
    ct.failed_env = ct.failed_env.max(g_rt.env_faults).max(0);

    let mut pool_ids = BTreeSet::new();
    for c in comps {
        pool_ids.extend(c.pool_ids.iter().cloned());
    }
    let queue_unsafe = true;
    ComponentResult {
        ct,
        queue_split: None,
        queue_unsafe,
        pool_ids,
        has_stats: true,
        member_indices: source_indices,
    }
}
