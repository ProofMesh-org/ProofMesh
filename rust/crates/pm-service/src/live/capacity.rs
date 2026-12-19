use pm_domain::{DomainError, LiveCapacityRaw, VerifierWorkerRecord, WorkerDispatchRecord};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

const LANES: [&str; 7] = [
    "L1",
    "L2",
    "AXIOMS",
    "L1_MATHLIB",
    "BUILD_L1",
    "BUILD_L2",
    "CERTIFICATE",
];

#[derive(Default)]
struct Lane {
    workers: i64,
    free_slots: i64,
    queued: i64,
}

pub(super) struct Capacity<'a> {
    raw: &'a LiveCapacityRaw,
    lanes: BTreeMap<&'static str, Lane>,
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
        Value::Number(n) => n.as_f64() != Some(0.0),
    }
}

fn check_json(text: Option<&str>) -> Result<Value, DomainError> {
    match text.filter(|v| !v.is_empty()) {
        None => Ok(Value::Null),
        Some(text) => serde_json::from_str(text)
            .map_err(|_| DomainError::Internal("invalid worker self-check".into())),
    }
}

fn status(legacy: bool, check: &Value, now: f64) -> &'static str {
    if legacy {
        return "LEGACY";
    }
    match check.get("ok") {
        None => "SELFCHECK_PENDING",
        Some(ok) if !truthy(ok) => "SELFCHECK_FAILED",
        Some(_) if check["due_at"].as_f64().unwrap_or(0.0) <= now => "SELFCHECK_STALE",
        Some(_) => "HEALTHY",
    }
}

pub(super) fn module_count(caps: &Value, field: &str) -> usize {
    let count_key = if field == "l2_modules" {
        pm_domain::LIVE_L2_MODULE_COUNT_KEY
    } else {
        pm_domain::LIVE_MODULE_COUNT_KEY
    };
    caps[count_key]
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or_else(|| caps[field].as_array().map_or(0, Vec::len))
}

fn shared_ready(caps: &Value, field: &str) -> bool {
    caps["toolchain"]
        .as_str()
        .is_some_and(|s| !s.trim().is_empty())
        && module_count(caps, field) > 0
}

// Older Lean workers only implement the L2 protocol. The version must be a full release.
fn supports_l1(worker: &VerifierWorkerRecord, caps: &Value) -> bool {
    if worker.backend != "lean" || !caps["protocol_version"].is_null() {
        return true;
    }
    let mut parts = worker
        .worker_version
        .strip_prefix('v')
        .unwrap_or(&worker.worker_version)
        .split('.');
    let mut version = [0_u64; 3];
    for n in &mut version {
        let Some(part) = parts.next() else {
            return false;
        };
        if part.is_empty()
            || !part.bytes().all(|b| b.is_ascii_digit())
            || (part.len() > 1 && part.starts_with('0'))
        {
            return false;
        }
        *n = part.parse().unwrap_or(u64::MAX);
    }
    parts.next().is_none() && version >= [2, 10, 0]
}

impl<'a> Capacity<'a> {
    pub(super) fn new(raw: &'a LiveCapacityRaw) -> Self {
        Self {
            raw,
            lanes: LANES
                .into_iter()
                .map(|key| {
                    (
                        key,
                        Lane {
                            queued: raw.queued.get(key).copied().unwrap_or_default(),
                            ..Default::default()
                        },
                    )
                })
                .collect(),
        }
    }
    fn add(&mut self, kind: &'static str, free: i64) {
        let lane = self.lanes.get_mut(kind).expect("known capacity lane");
        lane.workers += 1;
        lane.free_slots += free;
    }
    pub(super) fn worker(
        &mut self,
        w: &VerifierWorkerRecord,
        caps: &Value,
        backend: &str,
        now: f64,
        online: bool,
        private: bool,
    ) -> Result<Map<String, Value>, DomainError> {
        let default = WorkerDispatchRecord::default();
        let d = self.raw.workers.get(&w.worker_id).unwrap_or(&default);
        let manual = w.manual_cooldown_until.unwrap_or_default();
        let cooldown = w.cooldown_until.unwrap_or_default();
        let effective = cooldown
            .max(manual)
            .max(d.principal_until.unwrap_or_default());
        let dispatchable = online && effective <= now && w.backend == backend;
        let free = (i64::from(w.max_concurrency) - i64::from(w.active_jobs).max(d.leased)).max(0);
        let reserved_free = (free - i64::from(truthy(&caps["reserve_short_slot"]))).max(0);
        let participant = caps["participant_shared_drafts"] == true;
        let own = (!w.trusted && !participant) || truthy(&caps["only_own"]);
        let checks = check_json(d.selfcheck_state.as_deref())?;
        let legacy = d.selfcheck_interval.is_none();
        let health = |path: &str| status(legacy, &checks[path], now);
        let ready = |path: &str| matches!(health(path), "HEALTHY" | "LEGACY");
        let dispatchable =
            dispatchable && (!participant || (!legacy && ready("L1") && ready("L1_MATHLIB")));
        let mut paths = BTreeMap::new();
        let l1_ok = supports_l1(w, caps);
        for kind in ["L1", "L2", "AXIOMS"] {
            let declared = caps["kinds"]
                .as_array()
                .map_or(kind != "L2", |k| k.iter().any(|v| v == kind));
            if !declared || (kind != "L2" && !l1_ok) {
                continue;
            }
            let (path, field, build) = if kind == "L2" {
                ("L2", "l2_modules", "BUILD_L2")
            } else {
                ("L1", "modules", "BUILD_L1")
            };
            paths.insert(path, health(path));
            if !dispatchable || !ready(path) {
                continue;
            }
            if backend == "mock"
                || own
                || (participant && kind != "L2")
                || shared_ready(caps, field)
            {
                self.add(kind, free);
            }
            let long = caps["classes"]
                .as_array()
                .map_or(caps.get("classes").is_none(), |a| {
                    a.iter().any(|v| v == "LONG")
                });
            if kind != "AXIOMS"
                && caps["build"] == true
                && !own
                && truthy(&caps[format!("{field}_baseline_id")])
                && long
            {
                self.add(build, reserved_free);
            }
        }
        if checks.get("L1_MATHLIB").is_some() {
            paths.insert("L1_MATHLIB", health("L1_MATHLIB"));
        }
        if d.advanced || truthy(&caps["selfcheck_certificate"]) {
            paths.insert("CERTIFICATE", health("CERTIFICATE"));
        }
        if dispatchable && d.advanced && ready("CERTIFICATE") {
            self.add("CERTIFICATE", reserved_free);
        }
        let mathlib_ready = paths.get("L1_MATHLIB") == Some(&"HEALTHY")
            || (legacy && (truthy(&caps["mathlib_available"]) || truthy(&caps["mathlib_rev"])));
        if dispatchable
            && backend == "lean"
            && paths.contains_key("L1")
            && mathlib_ready
            && (own || participant || shared_ready(caps, "modules"))
        {
            self.add("L1_MATHLIB", free);
        }
        let mut result = Map::new();
        if private {
            let challenge = check_json(d.selfcheck_challenge.as_deref())?;
            let pending = challenge["expires_at"].as_f64().is_some_and(|t| t > now)
                && (truthy(&challenge["running"])
                    || paths.values().any(|&v| v == "SELFCHECK_PENDING"));
            let mut reason = d.cooldown_reason.as_deref();
            let mut note = d.cooldown_note.as_deref();
            let mut until = w.cooldown_until;
            if effective > now {
                until = Some(effective);
                if effective == manual {
                    reason = Some("MANUAL");
                } else if effective > cooldown {
                    reason = Some("PRINCIPAL");
                    note = None;
                }
            }
            let last_check = match d.selfcheck_result.as_deref().filter(|s| !s.is_empty()) {
                Some(s) => json!({"at":d.selfcheck_at,"checks":check_json(Some(s))?}),
                None => Value::Null,
            };
            result.insert(
                "health_status".into(),
                json!(if effective > now {
                    "COOLDOWN"
                } else {
                    health("L1")
                }),
            );
            result.insert("capability_health".into(), json!(paths));
            result.insert("last_selfcheck".into(), last_check);
            result.insert("selfcheck_due_at".into(), json!(d.selfcheck_due_at));
            result.insert("probe_pending".into(), json!(pending));
            result.insert("cooldown_until".into(), json!(until));
            result.insert(
                "cooldown_reason".into(),
                json!(reason
                    .filter(|s| !s.is_empty())
                    .or_else(|| until.filter(|x| *x != 0.).map(|_| "LEASE_EXPIRY"))),
            );
            result.insert("cooldown_note".into(), json!(note));
        }
        Ok(result)
    }
    pub(super) fn finish(self) -> (Value, Vec<Value>) {
        let mut capacity = Map::new();
        let mut alerts = Vec::new();
        for kind in LANES {
            let lane = &self.lanes[kind];
            capacity.insert(
                kind.into(),
                json!({"workers":lane.workers,"free_slots":lane.free_slots,"queued":lane.queued}),
            );
            if lane.queued > 0 && lane.free_slots == 0 {
                alerts.push(
                    json!({"capability":kind,"queued":lane.queued,"reason":"NO_DISPATCH_CAPACITY"}),
                );
            }
        }
        for (kind, count) in &self.raw.deferred {
            if *count > 0 {
                alerts.push(
                    json!({"capability":kind,"queued":count,"reason":"ENV_FAULT_RETRY_DEFERRED"}),
                );
            }
        }
        (Value::Object(capacity), alerts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dispatch_accounts_for_leases_inventory_and_reserved_slots() {
        let mut raw = LiveCapacityRaw::default();
        let w = VerifierWorkerRecord {
            backend: "lean".into(),
            trusted: true,
            max_concurrency: 4,
            active_jobs: 1,
            ..Default::default()
        };
        let d = WorkerDispatchRecord {
            leased: 2,
            advanced: true,
            ..Default::default()
        };
        raw.workers.insert(w.worker_id.clone(), d);
        let caps = json!({"protocol_version":1,"kinds":["L1","L2","AXIOMS"],"toolchain":"lean","modules":["Mathlib"],"mathlib_available":true,"modules_baseline_id":"base","l2_modules_baseline_id":"base2","build":true,"reserve_short_slot":true});
        let mut lanes = Capacity::new(&raw);
        let private = lanes.worker(&w, &caps, "lean", 100., true, false).unwrap();
        assert!(private.is_empty());
        let (capacity, alerts) = lanes.finish();
        assert!(alerts.is_empty());
        for kind in ["L1", "L1_MATHLIB", "AXIOMS"] {
            assert_eq!(
                capacity[kind],
                json!({"workers":1,"free_slots":2,"queued":0})
            );
        }
        assert_eq!(capacity["L2"]["workers"], 0);
        for kind in ["BUILD_L1", "BUILD_L2", "CERTIFICATE"] {
            assert_eq!(capacity[kind]["free_slots"], 1);
        }
    }

    #[test]
    fn principal_cooldown_suppresses_dispatch_and_hides_other_worker_note() {
        let mut raw = LiveCapacityRaw {
            queued: BTreeMap::from([("L1".into(), 2)]),
            deferred: BTreeMap::from([("L1".into(), 1)]),
            ..Default::default()
        };
        let w = VerifierWorkerRecord {
            backend: "mock".into(),
            max_concurrency: 4,
            cooldown_until: Some(110.),
            ..Default::default()
        };
        let d = WorkerDispatchRecord {
            principal_until: Some(120.),
            cooldown_note: Some("other".into()),
            selfcheck_interval: Some(30.),
            selfcheck_state: Some(
                json!({"L1":{"ok":true,"due_at":100.},"L2":{"ok":false}}).to_string(),
            ),
            selfcheck_challenge: Some(json!({"expires_at":101.,"running":true}).to_string()),
            ..Default::default()
        };
        raw.workers.insert(w.worker_id.clone(), d);
        let mut lanes = Capacity::new(&raw);
        let row = lanes
            .worker(&w, &json!({"kinds":["L1","L2"]}), "mock", 100., true, true)
            .unwrap();
        assert_eq!(row["health_status"], "COOLDOWN");
        assert_eq!(
            row["capability_health"],
            json!({"L1":"SELFCHECK_STALE","L2":"SELFCHECK_FAILED"})
        );
        assert_eq!(row["cooldown_reason"], "PRINCIPAL");
        assert_eq!(row["cooldown_until"], 120.);
        assert!(row["cooldown_note"].is_null());
        assert_eq!(row["probe_pending"], true);
        let (capacity, alerts) = lanes.finish();
        assert_eq!(capacity["L1"]["workers"], 0);
        assert_eq!(
            alerts,
            vec![
                json!({"capability":"L1","queued":2,"reason":"NO_DISPATCH_CAPACITY"}),
                json!({"capability":"L1","queued":1,"reason":"ENV_FAULT_RETRY_DEFERRED"})
            ]
        );
    }

    #[test]
    fn legacy_versions_keep_l2_and_untrusted_workers_contribute_own_slots() {
        let raw = LiveCapacityRaw::default();
        let mut lanes = Capacity::new(&raw);
        let w = VerifierWorkerRecord {
            backend: "lean".into(),
            worker_version: "v2.9.9".into(),
            max_concurrency: 1,
            ..Default::default()
        };
        let caps = json!({"kinds":["L1","L2"],"build":true,"l2_modules_baseline_id":"id"});
        lanes.worker(&w, &caps, "lean", 100., true, false).unwrap();
        let (capacity, _) = lanes.finish();
        assert_eq!(capacity["L2"]["free_slots"], 1);
        assert_eq!(capacity["L1"]["workers"], 0);
        assert_eq!(capacity["BUILD_L2"]["workers"], 0);
    }
}
