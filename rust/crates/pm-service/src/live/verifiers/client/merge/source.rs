//! Per-source reply types and pure per-source metric/flag extraction (#1383, #45).
//! Every extension field is read leniently (`Option<Value>`): non-boolean or
//! wrongly typed extension values NEVER reject the whole source; contradictions
//! are surfaced as conservative partiality / unsafe split flags.

use super::super::super::capacity::LaneSummary;
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default, Deserialize)]
pub(super) struct UpstreamPoolReply {
    #[serde(default)]
    pub online_workers: usize,
    #[serde(default)]
    pub total_workers: Option<usize>,
    #[serde(default)]
    pub ready_workers: Option<usize>,
    #[serde(default)]
    pub busy_workers: Option<i64>,
    #[serde(default)]
    pub busy_slots: Option<i64>,
    #[serde(default)]
    pub total_slots: Option<i64>,
    #[serde(default)]
    pub queued_trusted_jobs: Option<i64>,
    #[serde(default)]
    pub queued_draft_jobs: Option<i64>,
    #[serde(default)]
    pub queued_jobs: Option<i64>,
    #[serde(default)]
    pub leased_jobs: Option<i64>,
    #[serde(default)]
    pub done_jobs: Option<i64>,
    #[serde(default)]
    pub failed_jobs: Option<i64>,
    #[serde(default)]
    pub jobs: BTreeMap<String, i64>,
    #[serde(default)]
    pub workers: Vec<Value>,
    #[serde(default)]
    pub attempt_classes: BTreeMap<String, i64>,
    #[serde(default)]
    pub queue_metrics: Option<Value>,
    #[serde(default)]
    pub queued: Option<Value>,
    #[serde(default)]
    pub queue_wait_ms: Option<Value>,
    #[serde(default)]
    pub worker_attempt_ms: Option<Value>,
    #[serde(default)]
    pub peak_rss_mb: Option<Value>,
    /// Optional Host-compatible full-pool per-lane capacity summary map.
    /// STILL UNPUBLISHED by PMEV #45; PMEV's `lanes[]` is NOT this map.
    #[serde(default)]
    pub capacity_by_lane: Option<Value>,
    /// Published by PMEV #45 (`ba581fae`), read leniently.
    #[serde(default)]
    pub workers_truncated: Option<Value>,
    /// Published by PMEV #45 (currently always `false` on PMEV), read leniently.
    #[serde(default)]
    pub jobs_reported: Option<Value>,
    /// Published by PMEV #45 (`"uncollected"`). Non-string values never reject.
    #[serde(default)]
    pub historical_counters: Option<Value>,
    /// Published by PMEV #45: pool-wide ready-worker capacity partiality.
    #[serde(default)]
    pub capacity_partial: Option<Value>,
    #[serde(default)]
    pub worker_details_total: Option<Value>,
    #[serde(default)]
    pub worker_details_returned: Option<Value>,
    #[serde(default)]
    pub worker_details_truncated: Option<Value>,
    #[serde(default)]
    pub worker_details_truncation_reason: Option<Value>,
    /// Published by PMEV #45: all-lane queue/lease summary (`lane_id`,
    /// `formal_queued`, `formal_leased`, `draft_queued`, `draft_leased`,
    /// `active_jobs`). Used ONLY for queue cross-check / same-pool evidence,
    /// NEVER as per-capacity-lane slot totals.
    #[serde(default)]
    pub lanes: Option<Value>,
}

/// Per-source job and queue counters derived once, independent of peer order.
pub(super) struct SourceMetrics {
    pub reported_online: i64,
    pub reported_total: i64,
    pub busy_reported: i64,
    pub slots_reported: i64,
    pub queued: i64,
    pub claimed: i64,
    pub done: i64,
    pub failed: i64,
    pub failed_env: i64,
    pub extra_jobs: BTreeMap<String, i64>,
    pub attempt_classes: BTreeMap<String, i64>,
    pub queue_by_worker: BTreeMap<String, BTreeMap<String, i64>>,
    pub queue_by_member: BTreeMap<String, BTreeMap<String, i64>>,
}

#[derive(Default)]
pub(super) struct RowTotals {
    pub online: i64,
    pub total: i64,
    pub busy: i64,
    pub slots: i64,
    pub done: i64,
    pub failed: i64,
    pub non_env_failed: i64,
    pub env_faults: i64,
}

/// Accumulate per-row totals over an already-deduplicated set of normalized rows.
pub(super) fn row_totals<'a>(rows: impl Iterator<Item = &'a Value>) -> RowTotals {
    let mut t = RowTotals::default();
    for row in rows {
        t.total += 1;
        t.done = t.done.saturating_add(
            row.get("jobs_completed")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                .max(0),
        );
        t.env_faults = t.env_faults.saturating_add(
            row.get("environment_faults")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                .max(0),
        );
        t.failed = t.failed.saturating_add(
            row.get("jobs_failed")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                .max(0),
        );
        if row.get("status").and_then(Value::as_str) == Some("ONLINE") {
            t.online += 1;
            t.slots = t.slots.saturating_add(
                row.get("max_concurrency")
                    .and_then(Value::as_i64)
                    .unwrap_or(1)
                    .max(1),
            );
            t.busy = t.busy.saturating_add(
                row.get("active_jobs")
                    .and_then(Value::as_i64)
                    .unwrap_or(0)
                    .max(0),
            );
        }
    }
    t.non_env_failed = t.failed.saturating_sub(t.env_faults).max(0);
    t
}

/// Per-source queue evaluation (#1404 `Option` semantics distinguish missing
/// classification from an explicit 0).
pub(super) struct SourceQueue {
    /// Numeric compatibility pool queue candidate for this source.
    pub queued: i64,
    /// Validated `(trusted, draft)` candidate where `t + d` matches all reported
    /// total queue fields (`queued_jobs`, `jobs.QUEUED`, `queued.count`) and
    /// consistent `lanes[]` sums when present.
    pub split: Option<(i64, i64)>,
    /// Explicit contradictions / negative numbers / `lanes[]` mismatches.
    pub malformed_queue: bool,
}

fn lanes_queue_sums(lanes: &Option<Value>) -> (Option<(i64, i64)>, bool) {
    let Some(value) = lanes.as_ref() else {
        return (None, false);
    };
    if value.is_null() {
        return (None, false);
    }
    let Some(arr) = value.as_array() else {
        return (None, true);
    };
    if arr.is_empty() {
        return (None, false);
    }
    let mut formal = 0i64;
    let mut draft = 0i64;
    for entry in arr {
        let Some(obj) = entry.as_object() else {
            return (None, true);
        };
        let lane_id_ok = obj
            .get("lane_id")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        let fq = obj.get("formal_queued").and_then(Value::as_i64);
        let dq = obj.get("draft_queued").and_then(Value::as_i64);
        let (Some(fq), Some(dq)) = (fq, dq) else {
            return (None, true);
        };
        if !lane_id_ok || fq < 0 || dq < 0 {
            return (None, true);
        }
        let (Some(nf), Some(nd)) = (formal.checked_add(fq), draft.checked_add(dq)) else {
            return (None, true);
        };
        formal = nf;
        draft = nd;
    }
    (Some((formal, draft)), false)
}

pub(super) fn source_queue(r: &UpstreamPoolReply) -> SourceQueue {
    let t_opt = r.queued_trusted_jobs;
    let d_opt = r.queued_draft_jobs;
    let qj_opt = r.queued_jobs;
    let jobs_q = r.jobs.get("QUEUED").copied();
    let queued_obj_q = r
        .queued
        .as_ref()
        .and_then(|q| q.get("count"))
        .and_then(Value::as_i64);

    let draft = d_opt.unwrap_or_default().max(0);
    let reported = qj_opt.unwrap_or_default().max(0);
    let queued = match t_opt {
        Some(t) => t.max(0).saturating_add(draft).max(reported),
        None => draft.saturating_add(reported),
    }
    .max(jobs_q.unwrap_or(0))
    .max(0);

    let (lanes_sum, lanes_malformed) = lanes_queue_sums(&r.lanes);
    let mut lanes_conflict = lanes_malformed;
    if let Some((lf, ld)) = lanes_sum {
        let lanes_total = lf.saturating_add(ld);
        if qj_opt.is_some_and(|n| n != lanes_total) || jobs_q.is_some_and(|n| n != lanes_total) {
            lanes_conflict = true;
        }
        if (t_opt.is_some() || d_opt.is_some()) && (t_opt != Some(lf) || d_opt != Some(ld)) {
            lanes_conflict = true;
        }
    }

    let mut split = (|| {
        let t = t_opt?;
        let d = d_opt?;
        if t < 0 || d < 0 {
            return None;
        }
        let total = t.checked_add(d)?;
        if qj_opt.is_some_and(|n| n != total)
            || jobs_q.is_some_and(|n| n != total)
            || queued_obj_q.is_some_and(|n| n != total)
        {
            return None;
        }
        Some((t, d))
    })();
    if lanes_conflict {
        split = None;
    }

    // Contradiction is distinct from simply omitting classification: omitted
    // `t`/`d` on legacy bridges is normal, but negative numbers or mismatched
    // `t + d` vs explicit totals are numeric contradictions.
    let negative_reported = t_opt.is_some_and(|n| n < 0)
        || d_opt.is_some_and(|n| n < 0)
        || qj_opt.is_some_and(|n| n < 0)
        || jobs_q.is_some_and(|n| n < 0)
        || queued_obj_q.is_some_and(|n| n < 0);
    let mismatch_reported = match (t_opt, d_opt) {
        (Some(t), Some(d)) if t >= 0 && d >= 0 => match t.checked_add(d) {
            Some(total) => {
                qj_opt.is_some_and(|n| n != total)
                    || jobs_q.is_some_and(|n| n != total)
                    || queued_obj_q.is_some_and(|n| n != total)
            }
            None => true,
        },
        _ => false,
    };
    let malformed_queue = negative_reported || mismatch_reported || lanes_conflict;

    SourceQueue {
        queued,
        split,
        malformed_queue,
    }
}

pub(super) fn source_metrics(r: &UpstreamPoolReply, rt: &RowTotals, queued: i64) -> SourceMetrics {
    let busy_reported = r.busy_slots.or(r.busy_workers).unwrap_or(rt.busy).max(0);
    let claimed = r
        .leased_jobs
        .or_else(|| r.jobs.get("CLAIMED").copied())
        .unwrap_or(busy_reported)
        .max(busy_reported)
        .max(0);
    let done = r
        .done_jobs
        .or_else(|| r.jobs.get("DONE").copied())
        .unwrap_or(rt.done)
        .max(rt.done)
        .max(0);
    let upstream_failed_env = r.jobs.get("FAILED_ENV").copied().unwrap_or(0).max(0);
    let failed_env = upstream_failed_env.max(rt.env_faults);
    let failed = r
        .failed_jobs
        .or_else(|| r.jobs.get("FAILED").copied())
        .unwrap_or(rt.non_env_failed)
        .max(rt.non_env_failed)
        .max(0);
    let mut extra_jobs = BTreeMap::new();
    for (status, count) in &r.jobs {
        if !matches!(
            status.as_str(),
            "QUEUED" | "CLAIMED" | "DONE" | "FAILED" | "FAILED_ENV"
        ) {
            extra_jobs.insert(status.clone(), (*count).max(0));
        }
    }
    let mut queue_by_worker = BTreeMap::new();
    let mut queue_by_member = BTreeMap::new();
    if let Some(qm) = r.queue_metrics.as_ref().and_then(Value::as_object) {
        for (field, target) in [
            ("by_worker", &mut queue_by_worker),
            ("by_member", &mut queue_by_member),
        ] {
            if let Some(map) = qm.get(field).and_then(Value::as_object) {
                for (entity, classes) in map {
                    if let Some(cls_map) = classes.as_object() {
                        let dst: &mut BTreeMap<String, i64> =
                            target.entry(entity.clone()).or_default();
                        for (cls, v) in cls_map {
                            if let Some(n) = v.as_i64() {
                                dst.insert(cls.clone(), n.max(0));
                            }
                        }
                    }
                }
            }
        }
    }
    SourceMetrics {
        reported_online: r.online_workers as i64,
        reported_total: r
            .total_workers
            .unwrap_or(r.online_workers)
            .max(r.online_workers) as i64,
        busy_reported,
        slots_reported: r
            .total_slots
            .or_else(|| r.ready_workers.map(|n| n as i64))
            .unwrap_or(r.online_workers as i64)
            .max(0),
        queued,
        claimed,
        done,
        failed,
        failed_env,
        extra_jobs,
        attempt_classes: r
            .attempt_classes
            .iter()
            .map(|(k, v)| (k.clone(), (*v).max(0)))
            .collect(),
        queue_by_worker,
        queue_by_member,
    }
}

fn flag_state(v: &Option<Value>) -> (Option<bool>, bool) {
    let Some(v) = v.as_ref() else {
        return (None, false);
    };
    if v.is_null() {
        return (None, false);
    }
    match v.as_bool() {
        Some(b) => (Some(b), false),
        None => (None, true),
    }
}

pub(super) fn flag_malformed(v: &Option<Value>) -> bool {
    flag_state(v).1
}

fn non_neg_count(v: &Option<Value>) -> (Option<u64>, bool) {
    let Some(v) = v.as_ref() else {
        return (None, false);
    };
    if v.is_null() {
        return (None, false);
    }
    match v.as_u64() {
        Some(n) => (Some(n), false),
        None => (None, true),
    }
}

pub(super) struct SourceFlags {
    pub detail_truncated: bool,
    pub inconsistent_totals: bool,
    pub capacity_partial: bool,
    pub malformed_extension: bool,
}

/// Lenient per-source detail truncation and extension flag validation.
/// Reads published PMEV #45 `workers_truncated`, `worker_details_*`, and
/// `capacity_partial`; contradictions mark partial/truncated conservatively
/// without ever rejecting the source or clearing `import_evidence`.
pub(super) fn source_flags(r: &UpstreamPoolReply) -> SourceFlags {
    let (wt_bool, wt_bad) = flag_state(&r.workers_truncated);
    let (wdt_bool, wdt_bad) = flag_state(&r.worker_details_truncated);
    let (cp_bool, cp_bad) = flag_state(&r.capacity_partial);
    let (wdt_total, wdt_total_bad) = non_neg_count(&r.worker_details_total);
    let (wdt_returned, wdt_ret_bad) = non_neg_count(&r.worker_details_returned);
    let reason_bad = r
        .worker_details_truncation_reason
        .as_ref()
        .is_some_and(|v| !v.is_null() && !v.is_string());

    let actual_rows = r.workers.len() as u64;
    let rt_total = r.total_workers.map(|t| t as u64);
    let effective_total = rt_total.or(wdt_total);

    let mut details_contradiction = false;
    if wdt_total.is_some() && rt_total.is_some() && wdt_total != rt_total {
        details_contradiction = true;
    }
    if wdt_returned.is_some_and(|ret| ret != actual_rows) {
        details_contradiction = true;
    }
    if wdt_total.is_some_and(|tot| tot < actual_rows) {
        details_contradiction = true;
    }
    if matches!(
        (wt_bool, wdt_bool),
        (Some(true), Some(false)) | (Some(false), Some(true))
    ) {
        details_contradiction = true;
    }
    // Explicit `false` truncation flag contradicted by explicit total > rows.
    if wt_bool != Some(true)
        && wdt_bool != Some(true)
        && (wt_bool == Some(false) || wdt_bool == Some(false))
        && effective_total.is_some_and(|tot| tot > actual_rows)
    {
        details_contradiction = true;
    }

    let detail_truncated = details_contradiction
        || wt_bool == Some(true)
        || wdt_bool == Some(true)
        || effective_total.is_some_and(|tot| tot > actual_rows);

    let inconsistent_totals = r.total_workers.is_some_and(|t| t < r.workers.len());

    SourceFlags {
        detail_truncated,
        inconsistent_totals,
        capacity_partial: cp_bool == Some(true),
        malformed_extension: wt_bad
            || wdt_bad
            || cp_bad
            || wdt_total_bad
            || wdt_ret_bad
            || reason_bad
            || details_contradiction
            || flag_malformed(&r.jobs_reported),
    }
}

/// Pool-level historical job counters are only complete when DONE and FAILED
/// are reported as a pair (or an explicit boolean `jobs_reported` says so, or
/// complete untruncated rows all carry both counters), and NEVER when
/// `historical_counters == "uncollected"` (PMEV #45).
pub(super) fn source_jobs_reported(
    r: &UpstreamPoolReply,
    detail_truncated: bool,
    inconsistent: bool,
) -> bool {
    if r.historical_counters.as_ref().and_then(Value::as_str) == Some("uncollected") {
        return false;
    }
    if flag_malformed(&r.jobs_reported) {
        return false;
    }
    if let Some(flag) = r.jobs_reported.as_ref().and_then(Value::as_bool) {
        return flag;
    }
    let has_done = r.done_jobs.is_some() || r.jobs.contains_key("DONE");
    let has_failed = r.failed_jobs.is_some() || r.jobs.contains_key("FAILED");
    if has_done && has_failed {
        return true;
    }
    if !detail_truncated && !inconsistent && !r.workers.is_empty() {
        return r.workers.iter().all(|w| {
            w.get("jobs_reported")
                .and_then(Value::as_bool)
                .unwrap_or(true)
                && w.get("historical_counters").and_then(Value::as_str) != Some("uncollected")
                && w.get("jobs_completed").and_then(Value::as_i64).is_some()
                && w.get("jobs_failed").and_then(Value::as_i64).is_some()
        });
    }
    false
}

pub(super) fn parse_lane_summary(value: &Value, lane: &str) -> Option<LaneSummary> {
    let obj = value.as_object()?;
    let reported = obj.get("reported").and_then(Value::as_bool).unwrap_or(true);
    let field = if lane == "L1_MATHLIB" {
        "available_draft_slots"
    } else {
        "available_trusted_slots"
    };
    // An explicitly unreported lane does not need free_slots. A reported lane
    // summary must carry an explicit full-pool slot figure (never an estimate).
    let free_slots = if reported {
        obj.get("free_slots")
            .and_then(Value::as_i64)
            .or_else(|| obj.get(field).and_then(Value::as_i64))
            .or_else(|| obj.get("available_slots").and_then(Value::as_i64))?
            .max(0)
    } else {
        obj.get("free_slots")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .max(0)
    };
    let workers = obj
        .get("workers")
        .or_else(|| obj.get("online_workers"))
        .and_then(Value::as_i64)
        .map(|w| w.max(0));
    let partial = obj.get("partial").and_then(Value::as_bool).unwrap_or(false)
        || obj.get("complete").and_then(Value::as_bool) == Some(false);
    let queue_reported = obj.get("queue_reported").and_then(Value::as_bool) == Some(true)
        && obj.get("queued").and_then(Value::as_i64).is_some();
    let queued = obj
        .get("queued")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    Some(LaneSummary {
        reported,
        workers,
        free_slots,
        partial,
        queue_reported,
        queued,
    })
}
