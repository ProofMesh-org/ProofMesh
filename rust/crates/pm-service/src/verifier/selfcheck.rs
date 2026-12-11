//! Worker self-check wire protocol and health transitions.

use pm_data::{DataError, HeartbeatTransition, SelfcheckSnapshot, SelfcheckUpdate};
use pm_domain::{DomainError, NewHealthEvent, WorkerControlRecord};
use regex_automata::meta::Regex;
use serde_json::{json, Map, Value};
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

pub(super) struct Selfcheck {
    pub instance: Option<String>,
    interval: Option<f64>,
    result: Option<Value>,
    starting: bool,
    running: Option<String>,
    plan: Value,
}

impl Selfcheck {
    pub fn parse(caps: &mut Map<String, Value>, backend: &str) -> Result<Self, DomainError> {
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
            plan: probe_plan(caps, backend),
        })
    }

    pub fn transition(
        &self,
        prior: SelfcheckSnapshot,
        worker_id: &str,
        now: f64,
    ) -> Result<HeartbeatTransition, DataError> {
        let mut change = HeartbeatTransition::default();
        let mut generation = prior.current_instance.as_ref().map(|(_, gen)| *gen);
        let same_instance =
            prior.current_instance.as_ref().map(|(id, _)| id.as_str()) == self.instance.as_deref();
        if !same_instance
            && (prior.known_instance || (self.instance.is_none() && prior.interval.is_some()))
        {
            change.retired = true;
            change
                .response
                .insert("selfcheck_generation".into(), json!(generation));
            change
                .response
                .insert("selfcheck_retired".into(), json!(true));
            return Ok(change);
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

        let Some(interval) = self.interval.or(prior.interval) else {
            return Ok(change);
        };
        let saved = |raw: Option<String>| -> Value {
            raw.filter(|_| same_instance)
                .and_then(|raw| serde_json::from_str(&raw).ok())
                .unwrap_or(Value::Null)
        };
        let state = saved(prior.state);
        let mut challenge = saved(prior.challenge);
        if challenge["environments"] != self.plan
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
        let plan = self.plan.as_object().expect("probe plan is an object");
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
                "environments": self.plan});
        }
        if self.starting {
            challenge["running"] = json!(true);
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

fn probe_plan(caps: &Map<String, Value>, backend: &str) -> Value {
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
        if path == "L1_MATHLIB" && (backend != "lean" || !imports.contains("Mathlib")) {
            continue;
        }
        if path == "L1" {
            imports.clear();
        }
        plan.insert(path.into(), json!({
            "backend": backend, "instance": cap("selfcheck_instance").as_str(), "sandbox": sandbox,
            "environment_id": cap("local_environment_id").as_str(), "toolchain": cap(toolchain).as_str(),
            "mathlib_rev": cap(mathlib).as_str(), "baseline": cap(baseline).as_str(),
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
