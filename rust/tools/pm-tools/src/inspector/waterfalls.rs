use super::{
    flaps::safe_state,
    stage_stats::{safe_flag, safe_stage},
};
use pm_domain::CHECKPOINT_SCHEMA;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

const TRACKED: usize = 128;
const SHOWN: usize = 10;
const HOPS: usize = 32;
const FLAGS: usize = 16;

#[derive(Default)]
struct Group {
    hops: BTreeMap<(u64, u64), Value>,
    end: u64,
    count: u64,
    error: bool,
    flags: BTreeSet<&'static str>,
}
impl Group {
    fn start(&self) -> u64 {
        let ((at, _), _) = self.hops.first_key_value().expect("group contains a hop");
        *at
    }
}

pub(super) struct Waterfalls {
    key: String,
    groups: BTreeMap<String, Group>,
    v1: u64,
    v2: u64,
    no_key: u64,
    overflow: u64,
}
impl Waterfalls {
    pub(super) fn new(key: String) -> Self {
        Self {
            key,
            groups: BTreeMap::new(),
            v1: 0,
            v2: 0,
            no_key: 0,
            overflow: 0,
        }
    }
    pub(super) fn observe(&mut self, raw: &Value, normalized: &Value) {
        if raw["schema"] != CHECKPOINT_SCHEMA {
            self.v2 += 1;
            return;
        }
        self.v1 += 1;
        let Some(id) = normalized[&self.key].as_str() else {
            self.no_key += 1;
            return;
        };
        if self.groups.len() == TRACKED && !self.groups.contains_key(id) {
            self.overflow += 1;
            return;
        }
        let g = self.groups.entry(id.to_owned()).or_default();
        let at = normalized["source_ms"].as_u64().expect("normalized time");
        let order = (at, g.count);
        g.count += 1;
        g.end = g.end.max(at);
        g.error |= !matches!(raw["outcome"].as_str(), Some("ok" | "fallback"));
        let flags = raw["anomaly_flags"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(safe_flag);
        let mut hop_flags = Vec::new();
        let mut omitted_flags = 0;
        for flag in flags {
            g.flags.insert(flag);
            if hop_flags.len() < FLAGS {
                hop_flags.push(flag);
            } else {
                omitted_flags += 1;
            }
        }
        if g.hops.len() == HOPS
            && g.hops
                .last_key_value()
                .is_some_and(|(last, _)| order >= *last)
        {
            return;
        }
        let elapsed = match raw.get("elapsed_ms") {
            None => Some(0.),
            Some(v) => v.as_f64().filter(|n| n.is_finite() && *n >= 0.),
        };
        let hop = json!({
            "ts_ms": at,
            "service": normalized["service"],
            "stage": safe_stage(raw["stage"].as_str().unwrap_or_default()),
            "outcome": normalized["detail"]["outcome"],
            "elapsed_ms": elapsed,
            "before_state": raw["before_state"].as_str().map(safe_state),
            "after_state": raw["after_state"].as_str().map(safe_state),
            "anomaly_flags": hop_flags,
            "omitted_flags": omitted_flags,
        });
        g.hops.insert(order, hop);
        if g.hops.len() > HOPS {
            g.hops.pop_last();
        }
    }
    pub(super) fn finish(self, only_anomalies: bool) -> (Value, Value) {
        let tracked = self.groups.len();
        let mut groups: Vec<_> = self
            .groups
            .into_iter()
            .filter(|(_, g)| !only_anomalies || g.error || !g.flags.is_empty())
            .collect();
        groups.sort_by(|(left_id, left), (right_id, right)| {
            (left.start(), left_id).cmp(&(right.start(), right_id))
        });
        let eligible = groups.len();
        let mut result = Vec::new();
        for (id, group) in groups.into_iter().take(SHOWN) {
            let start = group.start();
            let hops: Vec<_> = group
                .hops
                .into_iter()
                .map(|((at, _), mut hop)| {
                    hop["offset_ms"] = json!(at - start);
                    hop
                })
                .collect();
            result.push(json!({
                "trace_by": self.key,
                "trace_id": id,
                "start_ts_ms": start,
                "end_ts_ms": group.end,
                "span_ms": group.end - start,
                "hop_count": group.count,
                "has_error": group.error,
                "anomaly_flags": group.flags,
                "omitted_hops": group.count - hops.len() as u64,
                "hops": hops,
            }));
        }
        (
            json!(result),
            json!({"v1_rows":self.v1,"normalized_v2_rows_excluded":self.v2,"without_key":self.no_key,"tracked_groups":tracked,"untracked_rows":self.overflow,"eligible_tracked_groups":eligible,"undisplayed_groups":eligible.saturating_sub(SHOWN)}),
        )
    }
}
