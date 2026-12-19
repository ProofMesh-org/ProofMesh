//! Worker self-check wire protocol and health transitions.

use pm_data::{DataError, HeartbeatTransition, SelfcheckSnapshot, SelfcheckUpdate};
use pm_domain::{DomainError, NewHealthEvent, WorkerControlRecord};
use regex_automata::meta::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::sync::LazyLock;

const PATHS: [&str; 4] = ["L1", "L1_MATHLIB", "L2", "CERTIFICATE"];
const CHALLENGE_SECONDS: f64 = 180.0;
const START_WINDOW_SECONDS: f64 = 150.0;
const CONFIRM_SECONDS: f64 = 60.0;
const GRACE_SECONDS: f64 = 1200.0;

static LEAN_VERSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A[0-9]+\.[0-9]+\.[0-9]+(?:[-+][0-9A-Za-z.+-]+)?\z").unwrap());

pub(super) fn valid_id(id: &str) -> bool {
    id.len() == 32 && lowercase_hex(id)
}

pub(super) fn instance_can_claim(
    worker: &WorkerControlRecord,
    instance: Option<&str>,
) -> Result<bool, DomainError> {
    if instance.is_some_and(|id| !valid_id(id)) {
        return Err(DomainError::BadRequest(
            "invalid self-check instance ID".into(),
        ));
    }
    let caps: Value = serde_json::from_str(&worker.capabilities_json).unwrap_or(Value::Null);
    let active = worker
        .selfcheck_interval
        .and_then(|_| caps["selfcheck_instance"].as_str());
    Ok(active == instance)
}

fn lowercase_hex(value: &str) -> bool {
    value
        .bytes()
        .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

fn optional_text(value: &Value, validate: impl FnOnce(&str) -> bool) -> bool {
    value.is_null() || value.as_str().is_some_and(validate)
}

fn text_in(value: &str, max: usize, extra: &[u8]) -> bool {
    !value.is_empty()
        && value.len() <= max
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || extra.contains(&c))
}

fn exact_fields<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a Map<String, Value>> {
    value
        .as_object()
        .filter(|obj| obj.len() == keys.len() && keys.iter().all(|key| obj.contains_key(*key)))
}

fn validate_measurement(check: &Value) -> bool {
    if exact_fields(
        check,
        &[
            "ok",
            "execution_class",
            "duration_ms",
            "local_environment_id",
            "lean_version",
            "reported_toolchain",
        ],
    )
    .is_none()
        || !check["duration_ms"].as_i64().is_some_and(|n| n >= 0)
        || !optional_text(&check["local_environment_id"], |id| {
            id.strip_prefix("sha256:")
                .is_some_and(|hex| hex.len() == 64 && lowercase_hex(hex))
        })
        || !optional_text(&check["lean_version"], |text| text_in(text, 80, b".+-"))
        || !optional_text(&check["reported_toolchain"], |text| {
            text_in(text, 120, b".+/:_-")
        })
    {
        return false;
    }
    match check["ok"].as_bool() {
        Some(true) => check["execution_class"].is_null(),
        Some(false) => matches!(
            check["execution_class"].as_str(),
            Some("ENV_FAULT" | "RESOURCE_LIMIT" | "TRANSPORT")
        ),
        None => false,
    }
}

#[derive(Debug, Clone)]
pub(super) struct ProbeBaseline {
    id: String,
    toolchain: String,
    imports: BTreeSet<String>,
}

impl ProbeBaseline {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let policy: Value = serde_json::from_str(raw).map_err(|err| err.to_string())?;
        let invalid = || "invalid verifier baseline policy".to_string();
        let baseline = &policy["baseline"];
        let toolchain = baseline["lean_toolchain"].as_str().ok_or_else(invalid)?;
        let probes = policy["probes"].as_object().ok_or_else(invalid)?;
        let mut imports = BTreeSet::new();
        for probe in probes.values() {
            let modules = probe
                .as_array()
                .filter(|items| !items.is_empty())
                .ok_or_else(invalid)?;
            for module in modules {
                imports.insert(module.as_str().ok_or_else(invalid)?.to_owned());
            }
        }
        if probes.is_empty() {
            imports.insert("Mathlib".into());
        }
        // Match AdmissionPolicy.baseline_id so the same policy file identifies
        // the same environment on both sides of the heartbeat.
        let identity = super::canonicalize_json(&json!({"baseline": baseline, "probes": probes}));
        Ok(Self {
            id: hex::encode(Sha256::digest(identity.to_string())),
            toolchain: toolchain.into(),
            imports,
        })
    }
}

pub(super) struct Selfcheck {
    pub instance: Option<String>,
    interval: Option<f64>,
    result: Option<Value>,
    starting: bool,
    running: Option<String>,
}

impl Selfcheck {
    pub fn parse(caps: &mut Map<String, Value>) -> Result<Self, DomainError> {
        let invalid = || DomainError::BadRequest("invalid verifier self-check".into());
        let (interval, result) = match caps.remove("selfcheck") {
            None => (None, None),
            Some(report) => {
                let report =
                    exact_fields(&report, &["interval_seconds", "result"]).ok_or_else(invalid)?;
                let interval = report["interval_seconds"]
                    .as_f64()
                    .filter(|n| *n > 0.0 && *n <= 86_400.0)
                    .ok_or_else(invalid)?;
                let result = &report["result"];
                if !result.is_null() {
                    let result = exact_fields(result, &["id", "checks"]).ok_or_else(invalid)?;
                    if !result["id"].as_str().is_some_and(valid_id)
                        || !result["checks"].as_object().is_some_and(|checks| {
                            !checks.is_empty()
                                && checks.iter().all(|(path, check)| {
                                    PATHS.contains(&path.as_str()) && validate_measurement(check)
                                })
                        })
                    {
                        return Err(invalid());
                    }
                }
                (Some(interval), (!result.is_null()).then(|| result.clone()))
            }
        };
        let starting = caps
            .remove("selfcheck_start")
            .map_or(Ok(false), |value| value.as_bool().ok_or_else(invalid))?;
        let running = caps.remove("selfcheck_running").unwrap_or(Value::Null);
        let instance = caps.get("selfcheck_instance").unwrap_or(&Value::Null);
        if (starting && interval.is_none())
            || !optional_text(&running, valid_id)
            || !optional_text(instance, valid_id)
        {
            return Err(invalid());
        }
        Ok(Self {
            instance: interval.and(instance.as_str().map(str::to_owned)),
            interval,
            result,
            starting,
            running: running.as_str().map(str::to_owned),
        })
    }

    pub fn transition(
        &self,
        prior: SelfcheckSnapshot,
        environments: Value,
        worker_id: &str,
        now: f64,
        stale_seconds: f64,
    ) -> Result<HeartbeatTransition, DataError> {
        let mut change = HeartbeatTransition::default();
        let mut generation = prior.current_instance.as_ref().map(|(_, gen)| *gen);
        let same_instance =
            prior.current_instance.as_ref().map(|(id, _)| id.as_str()) == self.instance.as_deref();
        if prior.is_retired(self.instance.as_deref()) {
            change.retired = true;
            change
                .response
                .insert("selfcheck_generation".into(), json!(generation));
            change
                .response
                .insert("selfcheck_retired".into(), json!(true));
            return Ok(change);
        }
        let handoff = prior.incumbent.as_ref().filter(|worker| {
            self.instance.is_some()
                && prior.current_instance.is_none()
                && environments["L1"]["backend"] == worker.backend
                && worker.worker_version != "unknown"
                && (worker.last_heartbeat_at > now - stale_seconds
                    || prior.handoff_challenge.is_some())
        });

        let Some(interval) = self.interval.or(prior.interval) else {
            return Ok(change);
        };
        let saved = |raw: Option<String>| -> Value {
            raw.filter(|_| same_instance)
                .and_then(|raw| serde_json::from_str(&raw).ok())
                .unwrap_or(Value::Null)
        };
        let state = saved(prior.state);
        let mut challenge = if handoff.is_some() {
            prior
                .handoff_challenge
                .as_deref()
                .and_then(|raw| serde_json::from_str(raw).ok())
                .unwrap_or(Value::Null)
        } else {
            saved(prior.challenge)
        };
        if challenge["environments"] != environments
            || !challenge["expires_at"]
                .as_f64()
                .is_some_and(|expiry| expiry > now)
        {
            challenge = Value::Null;
        }
        if self
            .running
            .as_deref()
            .is_some_and(|id| challenge["id"] == id)
        {
            challenge["running"] = json!(true);
        }
        let plan = environments.as_object().expect("probe plan is an object");
        let accepted = self.result.as_ref().filter(|result| {
            !challenge.is_null()
                && result["id"] == challenge["id"]
                && result["checks"].as_object().is_some_and(|checks| {
                    checks.len() == plan.len()
                        && plan.iter().all(|(path, env)| {
                            checks
                                .get(path)
                                .is_some_and(|check| matches_measurement(check, env))
                        })
                })
        });
        if accepted.is_some() {
            challenge = Value::Null;
        }
        if self.interval.is_some()
            && (challenge.is_null()
                || (self.starting
                    && challenge["expires_at"].as_f64().unwrap_or(now) - now
                        < START_WINDOW_SECONDS))
        {
            let mut bytes = [0; 16];
            getrandom::getrandom(&mut bytes).map_err(|err| {
                DataError::Unavailable(format!("self-check nonce generation failed: {err}"))
            })?;
            challenge = json!({"id": hex::encode(bytes), "expires_at": now + CHALLENGE_SECONDS,
                "environments": environments});
        }
        if self.starting {
            challenge["running"] = json!(true);
        }
        if let Some(worker) = handoff {
            if !accepted.is_some_and(|result| handoff_passed(worker, plan, result)) {
                change
                    .response
                    .insert("selfcheck_challenge".into(), challenge.clone());
                change
                    .response
                    .insert("selfcheck_confirmed".into(), Value::Null);
                change.handoff_challenge = Some(challenge);
                return Ok(change);
            }
        }

        if let Some(instance) = &self.instance {
            if !same_instance {
                let next = generation
                    .unwrap_or(0)
                    .checked_add(1)
                    .ok_or_else(|| DataError::Query("self-check generation exhausted".into()))?;
                change.register_instance = Some((instance.clone(), next));
                generation = Some(next);
            }
            change
                .response
                .insert("selfcheck_generation".into(), json!(generation));
        }

        let mut entries = Map::new();
        let mut measurements = Map::new();
        let mut events = Vec::new();
        for (path, env) in plan {
            let mut entry = if state[path]["environment"] == *env {
                state[path].clone()
            } else {
                json!({"environment": env})
            };
            if let Some(result) = accepted {
                let check = &result["checks"][path];
                let previous_ok = entry["ok"].as_bool();
                let previous_due = entry["due_at"].as_f64().unwrap_or(0.0);
                let (ok, due_at) = if check["ok"] == true {
                    (true, now + interval + GRACE_SECONDS)
                } else if previous_ok == Some(true)
                    && previous_due > now
                    && entry["last"]["ok"] == true
                {
                    (true, previous_due.min(now + CONFIRM_SECONDS))
                } else {
                    (false, now)
                };
                if previous_ok != Some(ok) && (!ok || previous_ok == Some(false)) {
                    let event = if ok {
                        "SELFCHECK_RECOVERED"
                    } else {
                        "SELFCHECK_FAILED"
                    };
                    events.push(NewHealthEvent {
                        worker_id: worker_id.into(),
                        at: now,
                        event: event.into(),
                        payload_json: json!({"worker_id": worker_id, "at": now, "event": event,
                            "reason": event, "capability": path})
                        .to_string(),
                    });
                }
                entry = json!({"environment": env, "ok": ok, "due_at": due_at, "at": now, "last": check});
            }
            if let Some(last) = entry.get("last") {
                measurements.insert(path.clone(), last.clone());
            }
            entries.insert(path.clone(), entry);
        }
        let accepted_id = accepted.and_then(|result| result["id"].as_str());
        let confirmed = if measurements.len() == plan.len()
            && entries.values().all(|entry| {
                entry["ok"] == false || entry["due_at"].as_f64().is_some_and(|due| due > now)
            }) {
            accepted_id
                .map(str::to_owned)
                .or_else(|| prior.confirmed.filter(|_| same_instance))
        } else {
            None
        };
        if self.interval.is_some() {
            change
                .response
                .insert("selfcheck_challenge".into(), challenge.clone());
            change
                .response
                .insert("selfcheck_confirmed".into(), json!(confirmed));
        }
        if let Some(id) = accepted_id {
            change
                .response
                .insert("selfcheck_accepted".into(), json!(id));
        }
        change.update = Some(SelfcheckUpdate {
            interval,
            state: Value::Object(entries),
            challenge: (!challenge.is_null()).then_some(challenge),
            confirmed,
            events,
            measurements,
        });
        Ok(change)
    }
}

/// Validate the worker self-check request/result fields before persistence or
/// claim validation, without consuming them from the caller's map.
pub(super) fn validate_wire(caps: &Map<String, Value>) -> Result<(), DomainError> {
    let mut probe = Map::new();
    for key in [
        "selfcheck",
        "selfcheck_start",
        "selfcheck_running",
        "selfcheck_instance",
    ] {
        if let Some(value) = caps.get(key) {
            probe.insert(key.to_string(), value.clone());
        }
    }
    Selfcheck::parse(&mut probe).map(|_| ())
}

fn handoff_passed(worker: &WorkerControlRecord, plan: &Map<String, Value>, result: &Value) -> bool {
    let caps: Value = serde_json::from_str(&worker.capabilities_json).unwrap_or_default();
    let kinds = caps["kinds"].as_array().map(|kinds| {
        kinds
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect::<Vec<_>>()
    });
    let protocol_version = caps["protocol_version"].as_u64();
    let previous_kinds = super::effective_worker_kinds(
        &worker.backend,
        &worker.worker_version,
        kinds.as_deref(),
        protocol_version,
    );
    let requires_mathlib = caps["mathlib_available"] == true
        || caps["mathlib_rev"]
            .as_str()
            .is_some_and(|rev| !rev.is_empty());
    let checks = &result["checks"];
    checks["L1"]["ok"] == true
        && (!plan.contains_key("L1_MATHLIB")
            || !requires_mathlib
            || checks["L1_MATHLIB"]["ok"] == true)
        && (!plan.contains_key("L2")
            || !previous_kinds.iter().any(|kind| kind == "L2")
            || checks["L2"]["ok"] == true)
}

pub(super) fn probe_plan(
    caps: &Map<String, Value>,
    backend: &str,
    policy: Option<&ProbeBaseline>,
) -> Value {
    let cap = |key| caps.get(key).unwrap_or(&Value::Null);
    let sandbox = match cap("selfcheck_sandbox").as_str() {
        Some("bwrap") => "bwrap",
        _ => "none",
    };
    let contains = |value: &Value, item: &str| {
        value
            .as_array()
            .is_some_and(|items| items.iter().any(|v| v == item))
    };
    let mut plan = Map::new();
    for path in PATHS {
        let l2 = path == "L2";
        if (l2 && !contains(cap("kinds"), "L2"))
            || (path == "CERTIFICATE" && cap("selfcheck_certificate") != true)
        {
            continue;
        }
        let (modules, baseline, toolchain, mathlib, mathlib_available) = if l2 {
            (
                "l2_modules",
                "l2_modules_baseline_id",
                "selfcheck_l2_toolchain",
                "selfcheck_l2_mathlib_rev",
                "selfcheck_l2_mathlib_available",
            )
        } else {
            (
                "modules",
                "modules_baseline_id",
                "toolchain",
                "mathlib_rev",
                "mathlib_available",
            )
        };
        let mut imports = BTreeSet::new();
        if cap(mathlib).as_str().is_some_and(|rev| !rev.is_empty())
            || cap(mathlib_available) == true
        {
            imports.insert("Mathlib");
        }
        if contains(cap(modules), "Batteries") {
            imports.insert("Batteries");
        }
        let baseline = cap(baseline).as_str();
        let mut toolchain = cap(toolchain).as_str();
        if let Some(policy) = policy.filter(|policy| baseline == Some(policy.id.as_str())) {
            toolchain = Some(&policy.toolchain);
            imports.extend(policy.imports.iter().map(String::as_str));
        }
        imports.remove("Lean");
        if path == "L1_MATHLIB" && (backend != "lean" || !imports.contains("Mathlib")) {
            continue;
        }
        if path == "L1" {
            imports.clear();
        }
        plan.insert(path.into(), json!({
            "backend": backend, "instance": cap("selfcheck_instance").as_str(), "sandbox": sandbox,
            "environment_id": cap("local_environment_id").as_str(), "toolchain": toolchain,
            "mathlib_rev": cap(mathlib).as_str(), "baseline": baseline,
            "imports": std::iter::once("Lean").chain(imports).collect::<Vec<_>>(),
        }));
    }
    Value::Object(plan)
}

fn matches_measurement(check: &Value, env: &Value) -> bool {
    let identity = &check["local_environment_id"];
    if check["ok"] == false {
        return identity.is_null() || *identity == env["environment_id"];
    }
    let Some(actual) = check["lean_version"]
        .as_str()
        .filter(|version| LEAN_VERSION.is_match(version))
    else {
        return false;
    };
    let pinned = env["toolchain"]
        .as_str()
        .and_then(|toolchain| toolchain.rsplit(':').next())
        .and_then(|toolchain| toolchain.strip_prefix('v'))
        .filter(|version| LEAN_VERSION.is_match(version));
    *identity == env["environment_id"]
        && (check["reported_toolchain"].is_null()
            || check["reported_toolchain"] == env["toolchain"])
        && pinned.is_none_or(|pinned| pinned == actual)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matching_policy_overrides_reported_toolchain_and_adds_probes() {
        let policy = ProbeBaseline::parse(r#"{
            "baseline": {
                "lean_toolchain": "leanprover/lean4:v4.36.0",
                "lake_manifest_sha256": "1111111111111111111111111111111111111111111111111111111111111111",
                "project_revision": "2222222222222222222222222222222222222222"
            },
            "probes": {
                "custom": [
                    "Mathlib",
                    "Lean",
                    "Custom.Probe"
                ]
            }
        }"#).unwrap();
        // Produced by Python AdmissionPolicy for the same policy.
        assert_eq!(
            policy.id,
            "452f3210ac3e5939432944928edfb613b99e9507994a37561d936346fdd6a337"
        );
        let mut caps = json!({
            "kinds": ["L1", "L2"],
            "selfcheck_certificate": true,
            "modules_baseline_id": policy.id,
            "l2_modules_baseline_id": "different-baseline",
            "toolchain": "leanprover/lean4:v4.35.0",
            "selfcheck_l2_toolchain": "leanprover/lean4:v4.34.0",
            "modules": ["Batteries"]
        });
        let plan = probe_plan(caps.as_object().unwrap(), "lean", Some(&policy));
        assert_eq!(plan["L1"]["toolchain"], "leanprover/lean4:v4.36.0");
        assert_eq!(plan["L1"]["imports"], json!(["Lean"]));
        for path in ["L1_MATHLIB", "CERTIFICATE"] {
            assert_eq!(plan[path]["toolchain"], "leanprover/lean4:v4.36.0");
            assert_eq!(
                plan[path]["imports"],
                json!(["Lean", "Batteries", "Custom.Probe", "Mathlib"])
            );
        }
        assert_eq!(plan["L2"]["toolchain"], "leanprover/lean4:v4.34.0");
        assert_eq!(plan["L2"]["imports"], json!(["Lean"]));
        caps["l2_modules_baseline_id"] = json!(policy.id);
        let plan = probe_plan(caps.as_object().unwrap(), "lean", Some(&policy));
        assert_eq!(plan["L2"]["toolchain"], "leanprover/lean4:v4.36.0");
        assert_eq!(
            plan["L2"]["imports"],
            json!(["Lean", "Custom.Probe", "Mathlib"])
        );

        let wrong = json!({"ok": true, "reported_toolchain": "leanprover/lean4:v4.35.0", "lean_version": "4.35.0"});
        let right = json!({"ok": true, "reported_toolchain": "leanprover/lean4:v4.36.0", "lean_version": "4.36.0"});
        assert!(!matches_measurement(&wrong, &plan["L1"]));
        assert!(matches_measurement(&right, &plan["L1"]));
    }
}
