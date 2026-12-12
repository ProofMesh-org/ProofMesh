//! Absence is evaluated only after collecting all matching v1 evidence.
use super::anomaly_catalog::rule;
use super::flaps::StateFlaps;
use super::stage_stats::safe_flag;
use pm_domain::CHECKPOINT_SCHEMA;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
const MAX_EVIDENCE: usize = 8192;
const MAX_SHOWN: usize = 100;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Hop {
    Enqueued,
    Claimed,
    Completed,
    Outbox,
}
impl Hop {
    fn metadata(self) -> (&'static str, &'static str, &'static str, &'static str) {
        match self {
            Self::Enqueued => (
                "enqueue_without_worker_claim",
                "prover",
                "P0",
                "vjob.claim.host",
            ),
            Self::Claimed => (
                "claim_without_worker_execution",
                "verifier",
                "P1",
                "worker.slot.complete|vjob.complete.host",
            ),
            Self::Completed => (
                "worker_complete_without_host_ack",
                "verifier",
                "P1",
                "vjob.complete.host",
            ),
            Self::Outbox => (
                "outbox_unsettled_inflight",
                "goldbach",
                "P1",
                "gb.outbox.transition(RECONCILED|FAILED_TERMINAL)",
            ),
        }
    }
}
struct Evidence {
    stage: &'static str,
    at: u64,
    job: Option<String>,
    node: Option<String>,
    epoch: Option<u64>,
    worker: Option<String>,
    task: Option<String>,
    outbox: Option<String>,
    verification: bool,
    ok: bool,
    queued: bool,
    unsettled: bool,
}
#[derive(Default)]
pub(super) struct Anomalies {
    v1: u64,
    v2: u64,
    flags: BTreeMap<&'static str, u64>,
    sql: BTreeMap<&'static str, u64>,
    events: Vec<Evidence>,
    overflow: u64,
    flaps: Option<StateFlaps>,
}
impl Anomalies {
    pub(super) fn observe(&mut self, raw: &Value, norm: &Value) {
        if raw["schema"] != CHECKPOINT_SCHEMA {
            self.v2 += 1;
            return;
        }
        self.v1 += 1;
        self.flaps
            .get_or_insert_with(|| StateFlaps::bounded(MAX_EVIDENCE as u64))
            .observe(raw, norm);
        for f in raw["anomaly_flags"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            *self.flags.entry(safe_flag(f)).or_default() += 1;
        }
        if let Some(code) = raw["pg_code"].as_str().filter(|s| !s.is_empty()) {
            let label = match code {
                "40P01" => "40P01",
                "23505" => "23505",
                "57014" => "57014",
                "22P02" => "22P02",
                _ => "other",
            };
            *self.sql.entry(label).or_default() += 1;
        }
        let stage = match raw["stage"].as_str() {
            Some("mcp.enqueue.done") => "mcp.enqueue.done",
            Some("vjob.claim.host") => "vjob.claim.host",
            Some("vjob.complete.host") => "vjob.complete.host",
            Some("worker.slot.claim") => "worker.slot.claim",
            Some("worker.slot.complete") => "worker.slot.complete",
            Some("gb.outbox.dispatch") => "gb.outbox.dispatch",
            Some("gb.outbox.transition") => "gb.outbox.transition",
            _ => return,
        };
        if self.events.len() == MAX_EVIDENCE {
            self.overflow += 1;
            return;
        }
        let id = |key: &str| norm[key].as_str().map(str::to_owned);
        self.events.push(Evidence {
            stage,
            at: norm["source_ms"].as_u64().unwrap(),
            job: id("job_id"),
            node: id("node_id"),
            epoch: raw["lease_epoch"].as_u64(),
            worker: id("worker_id"),
            task: id("task_id"),
            outbox: id("outbox_key"),
            verification: raw["detail"]["queue"] == "verification",
            ok: raw["outcome"] == "ok",
            queued: raw["after_state"] == "QUEUED" && raw["detail"]["replayed"] != true,
            unsettled: matches!(
                raw["after_state"].as_str(),
                Some("DISPATCHING" | "REMOTE_ACCEPTED")
            ),
        });
    }
    pub(super) fn finish(mut self, readable_window: bool) -> Value {
        let mut findings = Vec::new();
        let flaps = self.flaps.take().unwrap_or_default();
        let omitted_transitions = flaps.omitted;
        let flap_count = if omitted_transitions == 0 {
            Some(flaps.finish().0.as_array().unwrap().len())
        } else {
            None
        };
        let mut critical = flap_count.is_some_and(|n| n > 0);
        let mut flags: Vec<_> = self.flags.iter().collect();
        flags.sort_by_key(|(_, count)| std::cmp::Reverse(**count));
        for (&flag, &count) in flags {
            if flag == "slow_stage" {
                continue;
            }
            let (role, check_id, severity, title) = rule(flag).unwrap_or((
                "sre-pg",
                "CP-ANOM-OTHER",
                "P2",
                "Unclassified checkpoint anomaly flag",
            ));
            critical |= matches!(severity, "P0" | "P1");
            findings.push(json!({"flag":flag,"count":count,"role":role,"check_id":check_id,"severity":severity,"title":title}));
        }
        self.events.sort_by_key(|e| e.at);
        let complete = self.v1 > 0 && self.overflow == 0 && readable_window;
        let broken = if complete {
            missing_hops(&self.events)
        } else {
            Vec::new()
        };
        let count = broken.len();
        critical |= count > 0;
        let mut samples = Vec::new();
        for (kind, event) in broken.into_iter().take(MAX_SHOWN) {
            let (tag, role, severity, missing) = kind.metadata();
            let id = if kind == Hop::Outbox {
                &event.outbox
            } else {
                &event.job
            };
            let mut row = json!({"kind":tag,"role":role,"severity":severity,"entity_id":id,"from_stage":event.stage,"missing_stage":missing,"ts_ms":event.at});
            match kind {
                Hop::Enqueued => row["node_id"] = json!(event.node),
                Hop::Outbox => row["task_id"] = json!(event.task),
                _ => row["worker_id"] = json!(event.worker),
            }
            samples.push(row);
        }
        let verdict = if critical {
            Some(true)
        } else if !complete || flap_count.is_none() {
            None
        } else {
            Some(false)
        };
        json!({
            "has_critical":verdict, "findings":findings, "anomaly_counts":self.flags,
            "pg_codes":self.sql, "broken_hops":samples, "broken_hops_total":complete.then_some(count),
            "broken_hops_complete":complete, "omitted_hops":count.saturating_sub(MAX_SHOWN),
            "untracked_evidence_rows":self.overflow, "v1_rows":self.v1, "normalized_v2_rows_excluded":self.v2,
            "state_flaps_total":flap_count, "untracked_transitions":omitted_transitions,
        })
    }
}
fn missing_hops(events: &[Evidence]) -> Vec<(Hop, &Evidence)> {
    let mut claimed = BTreeSet::new();
    let mut nodes = BTreeSet::new();
    let mut seen = BTreeSet::new();
    let mut completed = BTreeSet::new();
    let mut outbox = BTreeMap::new();
    for e in events {
        if e.stage == "vjob.claim.host" {
            claimed.extend(e.job.as_deref());
            if let Some(node) = e.node.as_deref() {
                nodes.insert((node, e.epoch));
            }
        }
        if matches!(
            e.stage,
            "worker.slot.claim" | "worker.slot.complete" | "vjob.complete.host"
        ) {
            seen.extend(e.job.as_deref());
        }
        if e.stage == "vjob.complete.host" {
            completed.extend(e.job.as_deref());
        }
        if matches!(e.stage, "gb.outbox.dispatch" | "gb.outbox.transition") {
            if let Some(key) = e.outbox.as_deref() {
                outbox.insert(key, e);
            }
        }
    }
    let mut missing = Vec::new();
    for e in events {
        let Some(job) = e.job.as_deref() else {
            continue;
        };
        let kind = match e.stage {
            "mcp.enqueue.done"
                if e.queued
                    && !claimed.contains(job)
                    && !e
                        .node
                        .as_deref()
                        .is_some_and(|n| nodes.contains(&(n, e.epoch))) =>
            {
                Hop::Enqueued
            }
            "vjob.claim.host" if e.verification && !seen.contains(job) => Hop::Claimed,
            "worker.slot.complete" if e.ok && e.verification && !completed.contains(job) => {
                Hop::Completed
            }
            _ => continue,
        };
        missing.push((kind, e));
    }
    for e in outbox.into_values().filter(|e| e.unsettled) {
        missing.push((Hop::Outbox, e));
    }
    missing.sort_by_key(|(k, e)| (*k, e.at));
    missing
}
