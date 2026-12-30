//! Pure cross-source merge of external verifier pool replies (#1383, #1384 rework).
//! Replica collapse compares full raw JSON (including unknown identity fields);
//! connected components combine counters without double counting shared queues,
//! jobs, or overlapping truncated full-window totals. Cross-component combination
//! only sums proven-independent components (disjoint non-empty explicit `pool_id`)
//! or baseline legacy summary-bridge domains; `/v1/stats` components without proven
//! independence (e.g. multiple lane URLs of one PMEV #45 pool lacking `pool_id`)
//! merge via conservative max + deduplicated row floors and mark partial so global
//! `busy_slots`/`total_slots`/`QUEUED` never scale with lane URL count.
//! No network I/O lives here.

mod component;
mod source;

use self::component::{
    aggregate_component, aggregate_uncertain_group, sum_map, sum_nested, ComponentResult,
    ComponentTotals,
};
use self::source::{
    parse_lane_summary, row_totals, source_flags, source_jobs_reported, source_metrics,
    source_queue, SourceFlags, SourceMetrics, SourceQueue, UpstreamPoolReply,
};
use super::super::capacity::LaneSummaryObservation;
use super::super::worker::non_empty_worker_id;
use super::super::{normalize_worker_row, ExternalVerifierPoolSnapshot};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};

pub(super) struct FetchedPoolReply {
    reply: UpstreamPoolReply,
    raw: Value,
}

impl FetchedPoolReply {
    /// Parse full raw JSON (preserving unknown identity fields for replica
    /// comparison) and lenient typed fields. Non-object JSON is rejected.
    pub(super) fn from_json_value(raw: Value) -> Option<Self> {
        if !raw.is_object() {
            return None;
        }
        let reply: UpstreamPoolReply = serde_json::from_value(raw.clone()).ok()?;
        Some(Self { reply, raw })
    }
}

struct GroupMerge {
    ct: ComponentTotals,
    queue_split: Option<(i64, i64)>,
    queue_unsafe: bool,
}

struct DistinctSource {
    reply: UpstreamPoolReply,
    norm_rows: Vec<Value>,
    pool_id: Option<String>,
    /// True for configured `/v1/stats` endpoints, false for legacy summary bridge.
    is_stats_source: bool,
    queue: SourceQueue,
    metrics: SourceMetrics,
    flags: SourceFlags,
    jobs_reported: bool,
}

fn replica_key(raw: &Value) -> Value {
    let mut root: Map<String, Value> = raw.as_object().cloned().unwrap_or_default();
    root.remove("queue_wait_ms");
    if let Some(queued) = root.get_mut("queued").and_then(Value::as_object_mut) {
        queued.remove("max_wait_ms");
    }
    if let Some(workers) = root.get_mut("workers").and_then(Value::as_array_mut) {
        for w in workers.iter_mut().filter_map(Value::as_object_mut) {
            w.remove("last_seen");
            w.remove("last_heartbeat_at");
            w.remove("seen_at_ms");
        }
    }
    Value::Object(root)
}

fn explicit_pool_id(raw: &Value) -> Option<String> {
    let v = raw.get("pool_id")?;
    if let Some(s) = v.as_str() {
        return (!s.is_empty()).then(|| s.to_string());
    }
    if let Some(n) = v.as_i64() {
        return Some(n.to_string());
    }
    v.as_u64().map(|n| n.to_string())
}

fn find(parent: &mut [usize], mut x: usize) -> usize {
    while parent[x] != x {
        parent[x] = parent[parent[x]];
        x = parent[x];
    }
    x
}

fn union(parent: &mut [usize], a: usize, b: usize) {
    let (ra, rb) = (find(parent, a), find(parent, b));
    if ra != rb {
        parent[ra] = rb;
    }
}

fn pools_proven_independent(a: &BTreeSet<String>, b: &BTreeSet<String>) -> bool {
    !a.is_empty() && !b.is_empty() && a.is_disjoint(b)
}

/// Merge non-empty successful replies keyed by configured priority index
/// (trusted index order first, summary bridge at `usize::MAX`) into one pool
/// snapshot. Caller handles the empty-replies outage case by returning `None`.
pub(super) fn merge_replies(
    replies: BTreeMap<usize, (FetchedPoolReply, bool)>,
    configured_sources: usize,
) -> ExternalVerifierPoolSnapshot {
    let reported_sources = replies.len();

    // Collapse replica observations (byte-identical OR identical after removing
    // volatile timing fields, comparing all raw fields including unknown identity
    // fields) BEFORE pool aggregation. Replicas still count in `sources_reported`.
    let mut distinct: Vec<DistinctSource> = Vec::new();
    let mut replica_keys: Vec<Value> = Vec::new();
    let mut queued_max_wait_ms: Option<i64> = None;
    for (fetched, default_trusted) in replies.into_values() {
        if let Some(wait) = fetched
            .reply
            .queued
            .as_ref()
            .and_then(|q| q.get("max_wait_ms"))
            .and_then(Value::as_i64)
        {
            queued_max_wait_ms = Some(queued_max_wait_ms.map_or(wait, |w: i64| w.max(wait)));
        }
        let key = replica_key(&fetched.raw);
        if replica_keys.contains(&key) {
            continue;
        }
        replica_keys.push(key);
        let pool_id = explicit_pool_id(&fetched.raw);
        let r = fetched.reply;
        let norm_rows: Vec<Value> = r
            .workers
            .iter()
            .map(|w| normalize_worker_row(w, default_trusted))
            .collect();
        let rt = row_totals(norm_rows.iter());
        let queue = source_queue(&r);
        let metrics = source_metrics(&r, &rt, queue.queued);
        let flags = source_flags(&r);
        let jobs_reported =
            source_jobs_reported(&r, flags.detail_truncated, flags.inconsistent_totals);
        distinct.push(DistinctSource {
            reply: r,
            norm_rows,
            pool_id,
            is_stats_source: default_trusted,
            queue,
            metrics,
            flags,
            jobs_reported,
        });
    }

    let mut snap = ExternalVerifierPoolSnapshot::default();
    let mut row_index_by_id: BTreeMap<String, usize> = BTreeMap::new();
    for d in &distinct {
        for normalized in &d.norm_rows {
            if let Some(wid) = non_empty_worker_id(normalized) {
                snap.capacity_capability_rows
                    .entry(wid.to_string())
                    .or_default()
                    .push(normalized.clone());
                if row_index_by_id.contains_key(wid) {
                    // Configured-priority first row is kept verbatim: never
                    // merge capabilities into shared `pool.workers` rows.
                    continue;
                }
                row_index_by_id.insert(wid.to_string(), snap.workers.len());
            }
            // Missing or empty `worker_id` rows are never deduplicated against
            // each other, consistent with `capacity::project`.
            snap.workers.push(normalized.clone());
        }
    }

    // Connected components of distinct sources sharing at least one non-empty
    // `worker_id` or an identical explicit `pool_id`. Graph connectivity is
    // order-independent, so components never depend on source arrival order.
    let n = distinct.len();
    let mut source_parent: Vec<usize> = (0..n).collect();
    let id_sets: Vec<BTreeSet<&str>> = distinct
        .iter()
        .map(|d| d.norm_rows.iter().filter_map(non_empty_worker_id).collect())
        .collect();
    for i in 0..n {
        for j in (i + 1)..n {
            let shared_worker = id_sets[i].iter().any(|id| id_sets[j].contains(id));
            let shared_p = matches!(
                (&distinct[i].pool_id, &distinct[j].pool_id),
                (Some(a), Some(b)) if a == b
            );
            if shared_worker || shared_p {
                union(&mut source_parent, i, j);
            }
        }
    }
    let mut grouped: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for i in 0..n {
        let root = find(&mut source_parent, i);
        grouped.entry(root).or_default().push(i);
    }
    let components: Vec<Vec<usize>> = grouped.into_values().collect();
    let comp_count = components.len();
    let mut comp_idx_of_source = vec![0usize; n];
    for (ci, members) in components.iter().enumerate() {
        for &i in members {
            comp_idx_of_source[i] = ci;
        }
    }

    let mut details_truncated = false;
    let mut capacity_partial = false;
    let mut telemetry_partial = false;
    let mut all_jobs_reported = !distinct.is_empty();
    for (i, d) in distinct.iter().enumerate() {
        details_truncated = details_truncated || d.flags.detail_truncated;
        capacity_partial = capacity_partial || d.flags.capacity_partial;
        telemetry_partial = telemetry_partial
            || d.flags.inconsistent_totals
            || d.flags.malformed_extension
            || d.queue.malformed_queue;
        all_jobs_reported = all_jobs_reported && d.jobs_reported;

        if let Some(raw_cbl) = d.reply.capacity_by_lane.as_ref() {
            if !raw_cbl.is_null() {
                if let Some(map) = raw_cbl.as_object() {
                    let comp_id = comp_idx_of_source[i];
                    for lane in crate::verifier::lanes::CAPACITY_LANES {
                        if let Some(entry) = map.get(lane) {
                            if let Some(summary) = parse_lane_summary(entry, lane) {
                                let pool_ids: BTreeSet<String> = components[comp_id]
                                    .iter()
                                    .filter_map(|&m| distinct[m].pool_id.clone())
                                    .collect();
                                snap.lane_summaries
                                    .entry(lane.to_string())
                                    .or_default()
                                    .push(LaneSummaryObservation {
                                        component: comp_id,
                                        pool_ids,
                                        summary,
                                    });
                            } else {
                                // Malformed `capacity_by_lane[lane]` extension entry:
                                // never drop source, conservatively flag partial.
                                telemetry_partial = true;
                            }
                        }
                    }
                } else {
                    telemetry_partial = true;
                }
            }
        }

        if snap.queue_wait_ms.is_none()
            && d.reply
                .queue_wait_ms
                .as_ref()
                .and_then(|v| v.get("max"))
                .is_some_and(|v| !v.is_null())
        {
            snap.queue_wait_ms = d.reply.queue_wait_ms.clone();
        }
        if snap.worker_attempt_ms.is_none()
            && d.reply
                .worker_attempt_ms
                .as_ref()
                .and_then(|v| v.get("samples"))
                .and_then(Value::as_u64)
                .unwrap_or(0)
                > 0
        {
            snap.worker_attempt_ms = d.reply.worker_attempt_ms.clone();
        }
        if snap.peak_rss_mb.is_none()
            && d.reply
                .peak_rss_mb
                .as_ref()
                .and_then(|v| v.get("samples"))
                .and_then(Value::as_u64)
                .unwrap_or(0)
                > 0
        {
            snap.peak_rss_mb = d.reply.peak_rss_mb.clone();
        }
    }
    snap.queued_max_wait_ms = queued_max_wait_ms;
    snap.details_truncated = details_truncated;
    snap.capacity_partial = capacity_partial;
    snap.distinct_sources_reported = distinct.len();
    snap.merge_component_count = comp_count;

    let comp_results: Vec<ComponentResult> = components
        .iter()
        .map(|c| aggregate_component(c, &distinct, &mut telemetry_partial))
        .collect();

    // Second-level grouping for GLOBAL POOL counters:
    // - Two `/v1/stats` components with different explicit non-empty `pool_id`
    //   sets (proven independent) stay separate groups and are SUMMED.
    // - Two `/v1/stats` components lacking proven independence (e.g. no `pool_id`
    //   on multi-lane PMEV URLs, where `workers` are lane-owned and disjoint while
    //   `busy_slots`/`total_slots`/`queued` are pool-wide repeated) merge into one
    //   uncertain group via conservative max + row floors (never summed).
    // - Pure legacy summary-bridge components (`has_stats == false`) stay in their
    //   own groups and are summed across the legacy bridge domain as in baseline.
    let mut group_parent: Vec<usize> = (0..comp_count).collect();
    for i in 0..comp_count {
        for j in (i + 1)..comp_count {
            let independent =
                pools_proven_independent(&comp_results[i].pool_ids, &comp_results[j].pool_ids);
            if !independent && comp_results[i].has_stats && comp_results[j].has_stats {
                union(&mut group_parent, i, j);
            }
        }
    }
    let mut comp_groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for ci in 0..comp_count {
        let root = find(&mut group_parent, ci);
        comp_groups.entry(root).or_default().push(ci);
    }

    let has_overlap_component = comp_results.iter().any(|c| c.member_indices.len() > 1);
    let mut uncertain_stats_group_seen = false;
    let mut group_cts: Vec<GroupMerge> = Vec::new();
    for group_comp_ids in comp_groups.into_values() {
        if group_comp_ids.len() == 1 {
            let c = &comp_results[group_comp_ids[0]];
            group_cts.push(GroupMerge {
                ct: c.ct.clone(),
                queue_split: c.queue_split,
                queue_unsafe: c.queue_unsafe,
            });
        } else {
            uncertain_stats_group_seen = true;
            telemetry_partial = true;
            let refs: Vec<&ComponentResult> =
                group_comp_ids.iter().map(|&ci| &comp_results[ci]).collect();
            let merged = aggregate_uncertain_group(&refs, &distinct);
            group_cts.push(GroupMerge {
                ct: merged.ct,
                queue_split: None,
                queue_unsafe: true,
            });
        }
    }

    let mut total_done = 0i64;
    let mut total_failed = 0i64;
    let mut total_failed_env = 0i64;
    let mut t_sum = 0i64;
    let mut d_sum = 0i64;
    let mut all_groups_split = true;
    let mut any_queue_unsafe = false;
    let mut split_overflow = false;

    for group in &group_cts {
        let ct = &group.ct;
        snap.online_workers = snap
            .online_workers
            .saturating_add(ct.online.max(0) as usize);
        snap.total_workers = snap.total_workers.saturating_add(ct.total.max(0) as usize);
        snap.busy_slots = snap.busy_slots.saturating_add(ct.busy);
        snap.total_slots = snap.total_slots.saturating_add(ct.slots);
        snap.queued_jobs = snap.queued_jobs.saturating_add(ct.queued);
        snap.leased_jobs = snap.leased_jobs.saturating_add(ct.leased);
        total_done = total_done.saturating_add(ct.done);
        total_failed = total_failed.saturating_add(ct.failed);
        total_failed_env = total_failed_env.saturating_add(ct.failed_env);
        sum_map(&mut snap.job_counts, &ct.extra_jobs);
        sum_map(&mut snap.attempt_classes, &ct.attempt_classes);
        sum_nested(&mut snap.queue_metrics_by_worker, &ct.queue_by_worker);
        sum_nested(&mut snap.queue_metrics_by_member, &ct.queue_by_member);

        any_queue_unsafe = any_queue_unsafe || group.queue_unsafe;
        match group.queue_split {
            Some((t, d)) => match (t_sum.checked_add(t), d_sum.checked_add(d)) {
                (Some(nt), Some(nd)) => {
                    t_sum = nt;
                    d_sum = nd;
                }
                _ => split_overflow = true,
            },
            None => all_groups_split = false,
        }
    }

    snap.job_counts.insert("DONE".into(), total_done.max(0));
    snap.job_counts.insert("FAILED".into(), total_failed.max(0));
    snap.job_counts
        .insert("FAILED_ENV".into(), total_failed_env.max(0));

    snap.sources_total = configured_sources.max(reported_sources);
    snap.sources_reported = reported_sources.min(snap.sources_total);
    snap.sources_unavailable = snap.sources_total.saturating_sub(snap.sources_reported);

    snap.queue_split_unsafe = any_queue_unsafe || split_overflow;
    if all_groups_split
        && !any_queue_unsafe
        && !split_overflow
        && snap.sources_unavailable == 0
        && t_sum >= 0
        && d_sum >= 0
        && t_sum.checked_add(d_sum) == Some(snap.queued_jobs)
    {
        snap.queue_split = Some((t_sum, d_sum));
    } else {
        snap.queue_split = None;
    }

    snap.telemetry_partial = telemetry_partial;
    // Conservative pool history completeness (S1): partial source outage,
    // malformed/contradictory telemetry, uncertain multi-source stats merges,
    // or overlapping non-identical source merging all mean historical
    // DONE/FAILED counters are not a proven complete measurement.
    snap.jobs_reported = reported_sources > 0
        && snap.sources_unavailable == 0
        && !has_overlap_component
        && !uncertain_stats_group_seen
        && !snap.telemetry_partial
        && all_jobs_reported;
    snap
}
